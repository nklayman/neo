import 'dart:math';

import 'package:flr/flr.dart';
import 'package:flr_parser/flr_parser.dart';
import 'package:rohd/rohd.dart';

enum IndexFailureReason {
  notArray,
  outOfBounds,
}

// Represents any "variable" that can be targeted by an identifier
sealed class IdentifierTarget {}

class ModuleReferenceVar extends IdentifierTarget {
  ModuleReferenceVar(this.module, this.fileScope);

  final ParsedModule module;
  final VariableScope fileScope;

  // In the future this function will take the module parameters as arguments
  (List<FlrError>, ModuleInstance) instantiate() {
    return ModuleInstance.fromParsed(module, fileScope);
  }

  @override
  String toString() => "module '${module.name}'";
}

class ModuleInstanceVar extends IdentifierTarget {
  ModuleInstanceVar(this.module, this.instantiationStatement);

  final ModuleInstance module;
  final ModuleInstantiationStatement instantiationStatement;

  @override
  String toString() => "instance of module '${module.name}'";
}

class EnumReferenceVar extends IdentifierTarget {
  final int width;
  final ParsedEnum enumNode;

  EnumReferenceVar(this.enumNode)
      : width = enumNode.values.isEmpty
            ? 0
            : enumNode.values.values.reduce(max).bitLength;

  @override
  String toString() => "enum '${enumNode.name}'";
}

class StructReferenceVar extends IdentifierTarget {
  final ParsedStruct structNode;
  final Map<String, (int, HardwareVar)> fields;

  StructReferenceVar._(this.structNode, this.fields);

  static (List<FlrError>, StructReferenceVar?) fromParsed(
      ParsedStruct structNode, Map<String, IdentifierTarget> fileScope) {
    final fields = <String, (int, HardwareVar)>{};
    for (final (i, field) in structNode.fields.entries.indexed) {
      final (errors, fieldTarget) = resolveType(field.value, null, fileScope);
      if (errors.isNotEmpty) {
        return (errors, null);
      }
      fields[field.key] = (i, fieldTarget!);
    }
    return ([], StructReferenceVar._(structNode, fields));
  }

  @override
  String toString() => "struct '${structNode.name}'";
}

sealed class HardwareVar extends IdentifierTarget {
  HardwareVar._(this.logic);

  final Logic logic;
  String? get name => logic.name;

  int get width => logic.width;

  String typeString();
  HardwareVar cloneTypeWithLogic(Logic logic);

  Logic makeUnconnectedLogic({String? name}) {
    return Logic(width: width, name: name);
  }

  HardwareVar makeInput(Module mod, String name) {
    // This takes a separate name so that the actual wire used can be named something else
    // ignore: invalid_use_of_protected_member
    final baseLogic = mod.addInput(name, logic, width: width);
    return cloneTypeWithLogic(baseLogic);
  }

  HardwareVar makeOutput(Module mod) {
    // ignore: invalid_use_of_protected_member
    final baseLogic = mod.addOutput(name!, width: width);
    return cloneTypeWithLogic(baseLogic);
  }

  bool canAssignFrom(HardwareVar other);

  bool assignFrom(HardwareVar other) {
    if (other is Invalid) {
      return true;
    }
    if (canAssignFrom(other)) {
      logic <= other.logic;
      return true;
    }
    return false;
  }

  Conditional? conditionalAssignFrom(HardwareVar other) {
    if (canAssignFrom(other)) {
      if (other is Invalid) {
        return ConditionalGroup([]);
      }
      return logic < other.logic;
    }
    return null;
  }

  HardwareVar? operation(Operator op, HardwareVar other);
  HardwareVar? unaryOperation(Operator op);

  HardwareVar index(int i) {
    throw IndexFailureReason.notArray;
  }

  HardwareVar? castTo(HardwareVar desired) {
    if (desired.width == width) {
      return desired.cloneTypeWithLogic(logic);
    } else {
      return null;
    }
  }
}

(List<FlrError>, HardwareVar?) resolveType(
    TypeExpression type, String? name, Map<String, IdentifierTarget> scope) {
  final HardwareVar base;
  switch (type.name) {
    case "int":
      if (type.width == null) {
        return ([MissingWidth(type)], null);
      }
      base = Int(type.width!, name: name);
    case "bits":
      if (type.width == null) {
        return ([MissingWidth(type)], null);
      }
      base = Bits(type.width!, name: name);
    case "clock":
      base = Clock(name: name);
    default:
      final customType = scope[type.name];
      if (customType == null) {
        return ([UnknownType(type)], null);
      }
      switch (customType) {
        case EnumReferenceVar():
          base = EnumVal(customType, name: name);
        case StructReferenceVar():
          base = StructInstance(customType, name: name);
        default:
          return ([NotAType(type)], null);
      }
  }
  if (type.arrayLength != null) {
    return ([], Array(base, type.arrayLength!, name: name));
  } else {
    return ([], base);
  }
}

class Bits extends HardwareVar {
  Bits(int width, {String? name}) : super._(Logic(width: width, name: name));
  Bits.fromLogic(Logic logic) : super._(logic);

  @override
  String typeString() => 'bits{$width}';
  @override
  Bits cloneTypeWithLogic(Logic logic) {
    return Bits.fromLogic(logic);
  }

  @override
  bool canAssignFrom(HardwareVar other) {
    if (other is Bits) {
      return other.width == width;
    }
    return other is Invalid;
  }

  final _operations = <Operator, Function(Logic, Logic)>{
    Operator.and: (a, b) => a & b, // Limited to 1 bit only (see below)
    Operator.or: (a, b) => a | b, // Limited to 1 bit only (see below)
    Operator.bitAnd: (a, b) => a & b,
    Operator.bitOr: (a, b) => a | b,
    Operator.bitXor: (a, b) => a ^ b,
    Operator.bitNot: (a, b) => ~a,
    Operator.leftShift: (a, b) => a << b,
    Operator.rightShift: (a, b) => a >>> b,
    Operator.rightShiftArithmetic: (a, b) => a >> b,
    Operator.equal: (a, b) => a.eq(b),
    Operator.notEqual: (a, b) => a.neq(b),
    Operator.cat: (a, b) => [a, b].swizzle(),
  };
  static const _variableWidthOperations = {
    Operator.cat,
    Operator.leftShift,
    Operator.rightShift,
    Operator.rightShiftArithmetic,
  };

  @override
  Bits? operation(Operator op, HardwareVar other) {
    if (other is Bits) {
      if (!_variableWidthOperations.contains(op) && other.width != width) {
        return null;
      }
      if ((op == Operator.and || op == Operator.or) && width != 1) {
        return null;
      }
      if (!_operations.containsKey(op)) {
        return null;
      }
      final result = _operations[op]!(logic, other.logic);
      return Bits.fromLogic(result);
    }
    return null;
  }

  final _unaryOperations = <Operator, Function(Logic)>{
    Operator.bitNot: (a) => ~a,
    Operator.not: (a) => ~a.or(),
    Operator.bitAnd: (a) => a.and(),
    Operator.bitOr: (a) => a.or(),
    Operator.bitXor: (a) => a.xor(),
  };

  @override
  Bits? unaryOperation(Operator op) {
    if (_unaryOperations.containsKey(op)) {
      final result = _unaryOperations[op]!(logic);
      return Bits.fromLogic(result);
    }
    return null;
  }
}

class Int extends Bits {
  Int(int width, {String? name}) : super(width, name: name);
  Int.fromLogic(Logic logic) : super.fromLogic(logic);

  @override
  String typeString() => 'int{$width}';
  @override
  Int cloneTypeWithLogic(Logic logic) {
    return Int.fromLogic(logic);
  }

  @override
  bool canAssignFrom(HardwareVar other) {
    if (other is Int) {
      return other.width == width;
    }
    return other is Invalid;
  }

  final _intOperations = <Operator, Function(Logic, Logic)>{
    Operator.plus: (a, b) => a + b,
    Operator.minus: (a, b) => a - b,
    Operator.multiply: (a, b) => a * b,
    Operator.divide: (a, b) => a / b,
    Operator.modulo: (a, b) => a % b,
    Operator.lessThan: (a, b) => a.lt(b),
    Operator.lessThanOrEqual: (a, b) => a.lte(b),
    Operator.greaterThan: (a, b) => a > b,
    Operator.greaterThanOrEqual: (a, b) => a >= b,
  };

  @override
  Bits? operation(Operator op, HardwareVar other) {
    if (other is Int &&
        other.width == width &&
        _intOperations.containsKey(op)) {
      final result = _intOperations[op]!(logic, other.logic);
      if (result.width == 1) {
        // Comparisons return a single bit, which shouldn't be an int
        return Bits.fromLogic(result);
      } else {
        return Int.fromLogic(result);
      }
    }

    // An Int supports all the operations that Bits supports
    final superResult = super.operation(op, other);
    if (superResult == null) {
      return null;
    } else if (superResult.width > 1 && other is Int) {
      // Operations with other Ints that don't resolve to a bool should be an Int
      return Int.fromLogic(superResult.logic);
    } else {
      return superResult;
    }
  }
}

class EnumVal extends HardwareVar {
  final EnumReferenceVar enumRef;

  EnumVal(this.enumRef, {String? name})
      : super._(Logic(name: name, width: enumRef.width));

  EnumVal.fromLogic(this.enumRef, Logic logic) : super._(logic);

  EnumVal.makeInstance(EnumReferenceVar enumRef, int value, {String? name})
      : this.fromLogic(
            enumRef, Const(LogicValue.of(value, width: enumRef.width)));

  @override
  String typeString() => 'enum ${enumRef.enumNode.name}';

  @override
  EnumVal cloneTypeWithLogic(Logic logic) {
    return EnumVal.fromLogic(enumRef, logic);
  }

  @override
  bool canAssignFrom(HardwareVar other) {
    if (other is EnumVal) {
      return other.enumRef.enumNode == enumRef.enumNode;
    }
    return other is Invalid;
  }

  @override
  Bits? operation(Operator op, HardwareVar other) {
    if (other is EnumVal && other.enumRef.enumNode == enumRef.enumNode) {
      if (op == Operator.equal) {
        return Bits.fromLogic(logic.eq(other.logic));
      } else if (op == Operator.notEqual) {
        return Bits.fromLogic(logic.neq(other.logic));
      }
    }
    return null;
  }

  @override
  EnumVal? unaryOperation(Operator op) {
    return null;
  }
}

class Clock extends HardwareVar {
  Clock({String? name}) : super._(Logic(name: name, width: 1));
  Clock.fromLogic(Logic logic) : super._(logic) {
    assert(width == 1);
  }

  @override
  String typeString() => 'clock';
  @override
  Clock cloneTypeWithLogic(Logic logic) {
    return Clock.fromLogic(logic);
  }

  @override
  bool canAssignFrom(HardwareVar other) {
    return other is Clock || other is Invalid;
  }

  @override
  Clock? operation(Operator op, HardwareVar other) {
    return null;
  }

  @override
  Clock? unaryOperation(Operator op) {
    return null;
  }
}

class Array extends HardwareVar {
  @override
  LogicArray get logic => super.logic as LogicArray;

  Array(this.innerType, this.len, {String? name})
      : super._(LogicArray([len], innerType.width, name: name));

  Array.fromLogic(LogicArray logic, this.innerType)
      : len = logic.dimensions[0],
        super._(logic);

  final int len;
  final HardwareVar innerType;

  @override
  bool canAssignFrom(HardwareVar other) {
    if (other is Array) {
      return len == other.len && innerType.canAssignFrom(other.innerType);
    }
    return other is Invalid;
  }

  @override
  Array makeInput(Module mod, String name) {
    // ignore: invalid_use_of_protected_member
    final baseLogic = mod.addInputArray(name, logic,
        dimensions: [len], elementWidth: innerType.width);
    return cloneTypeWithLogic(baseLogic);
  }

  @override
  Array makeOutput(Module mod) {
    // ignore: invalid_use_of_protected_member
    final baseLogic = mod.addOutputArray(name!,
        dimensions: [len], elementWidth: innerType.width);
    return cloneTypeWithLogic(baseLogic);
  }

  @override
  String typeString() => '[${innerType.typeString()}; $len]';

  @override
  Array cloneTypeWithLogic(Logic logic) {
    return Array.fromLogic(logic as LogicArray, innerType);
  }

  @override
  Array? operation(Operator op, HardwareVar other) {
    return null;
  }

  @override
  Array? unaryOperation(Operator op) {
    return null;
  }

  @override
  HardwareVar index(int i) {
    if (i >= len) {
      throw IndexFailureReason.outOfBounds;
    }
    return innerType.cloneTypeWithLogic(logic.elements[i]);
  }
}

class StructInstance extends HardwareVar {
  @override
  LogicStructure get logic => super.logic as LogicStructure;

  final StructReferenceVar structRef;

  StructInstance(this.structRef, {String? name})
      : super._(LogicStructure([
          for (final x in structRef.fields.entries)
            x.value.$2.makeUnconnectedLogic(name: "${name}_${x.key}")
        ], name: name));

  StructInstance.fromLogic(this.structRef, LogicStructure logic)
      : super._(logic);

  @override
  String typeString() => 'enum ${structRef.structNode.name}';

  @override
  Logic makeUnconnectedLogic({String? name}) {
    return LogicStructure([
      for (final x in structRef.fields.entries)
        x.value.$2.makeUnconnectedLogic(name: "${name}_${x.key}")
    ], name: name);
  }

  // We have to override makeInput and makeOutput so that we return a struct instead of a packed logic
  @override
  HardwareVar makeInput(Module mod, String name) {
    // ignore: invalid_use_of_protected_member
    final baseLogic = mod.addInput(name, logic, width: width);
    final logicStruct = logic.clone();
    logicStruct <= baseLogic;
    return cloneTypeWithLogic(logicStruct);
  }

  @override
  HardwareVar makeOutput(Module mod) {
    // ignore: invalid_use_of_protected_member
    final baseLogic = mod.addOutput(name!, width: width);
    final logicStruct = logic.clone();
    baseLogic <= logicStruct;
    return cloneTypeWithLogic(logicStruct);
  }

  @override
  StructInstance cloneTypeWithLogic(Logic logic) {
    if (logic is! LogicStructure) {
      throw ArgumentError('Logic must be a LogicStructure');
    }
    return StructInstance.fromLogic(structRef, logic);
  }

  @override
  bool canAssignFrom(HardwareVar other) {
    if (other is StructInstance) {
      return other.structRef.structNode == structRef.structNode;
    }
    return other is Invalid;
  }

  @override
  Bits? operation(Operator op, HardwareVar other) {
    if (other is StructInstance &&
        other.structRef.structNode == structRef.structNode) {
      if (op == Operator.equal) {
        return Bits.fromLogic(logic.eq(other.logic));
      } else if (op == Operator.notEqual) {
        return Bits.fromLogic(logic.neq(other.logic));
      }
    }
    return null;
  }

  @override
  StructInstance? unaryOperation(Operator op) {
    return null;
  }
}

/// Represents the result of an invalid expression
/// It supports every operation, but does nothing
/// Whenever this is generated, there should be an error, therefore this will never be synthesized
class Invalid implements HardwareVar {
  @override
  final Logic logic = Logic();

  Invalid();

  @override
  String? get name => null;

  @override
  int get width => 1;

  @override
  Invalid cloneTypeWithLogic(Logic logic) {
    return Invalid();
  }

  @override
  Logic makeUnconnectedLogic({String? name}) {
    return Logic(width: 1, name: name);
  }

  @override
  String typeString() => 'invalid';

  @override
  bool canAssignFrom(HardwareVar other) {
    return true;
  }

  @override
  bool assignFrom(HardwareVar other) {
    return true;
  }

  @override
  Conditional? conditionalAssignFrom(HardwareVar other) {
    return ConditionalGroup([]);
  }

  @override
  HardwareVar makeInput(Module mod, String name) {
    // TODO: should we still make the input?
    return this;
  }

  @override
  HardwareVar makeOutput(Module mod) {
    // TODO: should we still make the output?
    return this;
  }

  @override
  Invalid operation(Operator op, HardwareVar other) {
    return this;
  }

  @override
  Invalid unaryOperation(Operator op) {
    return this;
  }

  @override
  Invalid index(int i) {
    return this;
  }

  @override
  HardwareVar castTo(HardwareVar desired) {
    return this;
  }
}
