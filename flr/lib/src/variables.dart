import 'dart:math';

import 'package:flr/flr.dart';
import 'package:flr/src/expression_resolution.dart';
import 'package:flr_parser/flr_parser.dart';
import 'package:rohd/rohd.dart';

enum IndexFailureReason {
  notArray,
  outOfBounds,
}

// Represents any "variable" that can be targeted by an identifier
sealed class IdentifierTarget {}

class ModuleReferenceVar extends IdentifierTarget {
  ModuleReferenceVar(List<FlrError> errors, this.module, this._fileScope) {
    final tmp = module.parameters
        .map((e) => (e.$1, resolveType(errors, e.$2, null, _fileScope)))
        // Dart can't figure out that the second tuple entry is non-null after this
        .where((v) => v.$2 != null)
        .toList();
    for (final (name, type) in tmp) {
      _resolvedParameters.add((name, type!));
    }
  }

  final ParsedModule module;
  final VariableScope _fileScope;
  final List<(String, Var)> _resolvedParameters = [];

  ModuleInstance? instantiate(List<FlrError> errors,
      ModuleInstantiationStatement? statement, List<Var> parameters) {
    // If no statement was provided, then it's a top-level initialization and shouldn't have parameters
    assert(statement != null || parameters.isEmpty);

    if (parameters.length != _resolvedParameters.length) {
      errors.add(ArgumentCountMistmatch(
          statement!, _resolvedParameters.length, parameters.length));
      return null;
    }

    final newScope = Map.of(_fileScope);

    for (final (i, parameter) in parameters.indexed) {
      final (name, expectedType) = _resolvedParameters[i];
      if (!parameter.isTypeEquivalent(expectedType)) {
        errors.add(IncorrectType(
            statement!, expectedType.typeString, parameter.typeString));
        newScope[name] = Invalid();
      } else {
        newScope[name] = parameter;
      }
    }

    return ModuleInstance(errors, module, newScope);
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

sealed class MaybeGenericType {}

class ConcreteType extends MaybeGenericType {
  // TODO: we should have an actual type variable that doesn't have an associated value
  final Var type;

  ConcreteType(this.type);
}

class GenericType extends MaybeGenericType {
  final String name;
  final int index;

  GenericType(this.name, this.index);
}

List<HardwareVar> _resolveHardwareGenerics(List<FlrError> errors,
    InterfaceInstantiationStatement statement, VariableScope scope) {
  final resoledGenerics = <HardwareVar>[];
  for (final typeArg in statement.type.children) {
    final resolved = resolveType(errors, typeArg, null, scope);
    if (resolved == null) {
      resoledGenerics.add(Invalid());
    } else {
      if (resolved is! HardwareVar) {
        errors.add(UnexpectedNonLogic(typeArg, resolved.typeString));
        resoledGenerics.add(Invalid());
      } else {
        resoledGenerics.add(resolved);
      }
    }
  }
  return resoledGenerics;
}

class StructReferenceVar extends IdentifierTarget {
  final ParsedStruct structNode;
  final Map<String, (int, HardwareVar)> fields;

  StructReferenceVar._(this.structNode, this.fields);

  // TODO: this could just be a private constructor, like interfaceReference
  static StructReferenceVar fromParsed(List<FlrError> errors,
      ParsedStruct structNode, Map<String, IdentifierTarget> fileScope) {
    final fields = <String, (int, HardwareVar)>{};
    for (final (i, field) in structNode.fields.entries.indexed) {
      var fieldTarget =
          resolveType(errors, field.value, null, fileScope) ?? Invalid();
      if (fieldTarget is! HardwareVar) {
        errors.add(UnexpectedNonLogic(field.value, fieldTarget.typeString));
        fieldTarget = Invalid();
      }
      fields[field.key] = (i, fieldTarget);
    }
    return StructReferenceVar._(structNode, fields);
  }

  @override
  String toString() => "struct '${structNode.name}'";
}

class InterfaceReferenceVar extends IdentifierTarget {
  final ParsedInterface interfaceNode;
  final fields = <String, ({bool isOut, MaybeGenericType type})>{};
  int get genericTypeCount => interfaceNode.genericTypeArgs.length;

  InterfaceReferenceVar(List<FlrError> errors, this.interfaceNode,
      Map<String, IdentifierTarget> fileScope) {
    for (final field in interfaceNode.fields.entries) {
      MaybeGenericType fieldType;

      final generic =
          interfaceNode.genericTypeArgs.indexOf(field.value.type.name);
      if (generic != -1) {
        fieldType = GenericType(field.key, generic);
      } else {
        var resolvedType =
            resolveType(errors, field.value.type, null, fileScope) ?? Invalid();
        if (resolvedType is! HardwareVar) {
          errors.add(
              UnexpectedNonLogic(field.value.type, resolvedType.typeString));
          resolvedType = Invalid();
        }
        fieldType = ConcreteType(resolvedType);
      }
      fields[field.key] = (isOut: field.value.isOut, type: fieldType);
    }
  }

  InterfaceInstance instantiate(
      List<FlrError> errors,
      InterfaceInstantiationStatement statement,
      Module owner,
      VariableScope scope) {
    return InterfaceInstance._(errors, this, statement, owner, scope);
  }

  @override
  String toString() => "interface '${interfaceNode.name}'";
}

class InterfaceInstance extends PairInterface implements Var {
  final InterfaceReferenceVar interfaceRef;
  final Module owner;
  final fields = <String, ({bool isOut, HardwareVar logic})>{};
  final InterfaceInstantiationStatement statement;
  String get name => statement.name;
  bool get isConsumer => statement.isConsumer;
  List<TypeExpression> get typeArgs => statement.type.children;

  InterfaceInstance._(List<FlrError> errors, this.interfaceRef, this.statement,
      this.owner, VariableScope scope) {
    if (typeArgs.length > interfaceRef.genericTypeCount) {
      errors.add(TooManyGenericTypeArgs(
          statement, interfaceRef.genericTypeCount, typeArgs.length));
    }

    List<HardwareVar> resoledGenerics =
        _resolveHardwareGenerics(errors, statement, scope);

    for (final field in interfaceRef.fields.entries) {
      final type = field.value.type;
      HardwareVar resolvedType;
      switch (type) {
        case ConcreteType():
          resolvedType = (type.type as HardwareVar); // This cast should be safe
        case GenericType():
          if (type.index >= resoledGenerics.length) {
            errors.add(MissingGenericTypeArg(statement, type.name));
            resolvedType = Invalid();
          } else {
            resolvedType = resoledGenerics[type.index];
          }
      }
      // TODO: do we need to do something if it is Invalid to prevent extra errors?
      if (resolvedType is! Invalid) {
        // TODO: cloning the value container is necessary as otherwise the
        // underlying Logic will be shared throughout all instances of the
        // interface. The better solution is to have a Type class that contains
        // no value to prevent this issue entirely.
        // TODO: should the name really be prefixed with the interface type name?
        // (note: the name has to match across all instances of the interface, otherwise pairConnectIO fails)
        resolvedType = resolvedType.clone(
            name: "${interfaceRef.interfaceNode.name}_${field.key}");

        if (tryPort(resolvedType.name!) != null) {
          errors.add(DuplicateInterfacePort(statement, resolvedType.name!));
        } else {
          setPorts([
            resolvedType.logic
          ], [
            field.value.isOut
                ? PairDirection.fromProvider
                : PairDirection.fromConsumer
          ]);
        }
      }

      fields[field.key] = (isOut: field.value.isOut, logic: resolvedType);
    }
  }

  bool connectTo(Module mod, InterfaceInstance other) {
    // Directionality should have been checked already
    if (!isTypeEquivalent(other)) {
      return false;
    }
    final parent = PairInterface.clone(this);

    // A connection statement shouldn't pairConnect for itself, the parent
    // module should do that when it connects the interfaces
    if (owner != mod) {
      pairConnectIO(
          owner, parent, isConsumer ? PairRole.consumer : PairRole.provider);
    }
    if (other.owner != mod) {
      other.pairConnectIO(other.owner, parent,
          !isConsumer ? PairRole.consumer : PairRole.provider);
    }
    return true;
  }

  @override
  String get typeString =>
      "Interface '${interfaceRef.interfaceNode.name}<${typeArgs.join(", ")}>'";

  @override
  bool isTypeEquivalent(Var other) {
    if (other is! InterfaceInstance) {
      return false;
    }
    if (other.interfaceRef.interfaceNode != interfaceRef.interfaceNode) {
      return false;
    }
    for (final entry in fields.entries) {
      final logic = entry.value.logic;
      if (!logic.isTypeEquivalent(other.fields[entry.key]!.logic)) {
        return false;
      }
    }
    return true;
  }

  @override
  Var? castTo(Var desired) {
    return null;
  }

  @override
  Var? operation(Operator op, Var other) {
    return null;
  }

  @override
  Var? unaryOperation(Operator op) {
    return null;
  }

  @override
  String toString() =>
      "instance of interface '${interfaceRef.interfaceNode.name}'";
}

sealed class Var extends IdentifierTarget {
  String get typeString;

  bool isTypeEquivalent(Var other);

  Var? castTo(Var desired);

  Var? operation(Operator op, Var other);
  Var? unaryOperation(Operator op);
}

/// While constants > 1 are guaranteed to be a meta val unless a width is given,
/// 0 and 1 are ambiguous and can be either a nat or a logic value
/// This class is used to represent that ambiguity, and can transform into either
/// when the desired type is known
class AmbiguousZeroOrOne extends Int implements Nat {
  // Should only be 0 or 1
  @override
  int value;

  AmbiguousZeroOrOne(this.value) : super(1);

  @override
  String get typeString => "Ambigious constant";

  @override
  bool isTypeEquivalent(Var other) {
    return other is Invalid;
  }

  @override
  Var? castTo(Var desired) {
    return this;
  }

  @override
  Var? operation(Operator op, Var other) {
    if (other is HardwareVar) {
      final asLogic = Int.fromLogic(Const(value, width: 1));
      return asLogic.operation(op, other);
    } else {
      final asNat = Nat(value);
      return asNat.operation(op, other);
    }
  }

  @override
  Var? unaryOperation(Operator op) {
    return null;
  }
}

sealed class MetaVar extends Var {
  // Todo: meta casts
  @override
  Var? castTo(Var desired) => null;
}

class Nat extends MetaVar {
  final int value;

  Nat(this.value);

  @override
  String get typeString => "nat";

  @override
  bool isTypeEquivalent(Var other) {
    return other is Nat || other is AmbiguousZeroOrOne || other is Invalid;
  }

  @override
  Var? operation(Operator op, Var other) {
    if (other is Nat) {
      switch (op) {
        case Operator.plus:
          return Nat(value + other.value);
        case Operator.minus:
          return Nat(value - other.value);
        case Operator.multiply:
          return Nat(value * other.value);
        case Operator.divide:
          return Nat(value ~/ other.value);
        case Operator.modulo:
          return Nat(value % other.value);
        case Operator.lessThan:
          return Nat(value < other.value ? 1 : 0);
        case Operator.lessThanOrEqual:
          return Nat(value <= other.value ? 1 : 0);
        case Operator.greaterThan:
          return Nat(value > other.value ? 1 : 0);
        case Operator.greaterThanOrEqual:
          return Nat(value >= other.value ? 1 : 0);
        case Operator.equal:
          return Nat(value == other.value ? 1 : 0);
        case Operator.notEqual:
          return Nat(value != other.value ? 1 : 0);
        default:
          return null;
      }
    }
    return null;
  }

  @override
  Var? unaryOperation(Operator op) {
    return null;
  }
}

sealed class HardwareVar extends Var {
  HardwareVar._(this.logic);

  final Logic logic;
  String? get name => logic.name;

  int get width => logic.width;

  HardwareVar cloneTypeWithLogic(Logic logic);
  HardwareVar clone({String? name}) =>
      cloneTypeWithLogic(Logic(name: name, width: width));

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

  bool assignFrom(Var other) {
    if (other is Invalid) {
      return true;
    }
    if (isTypeEquivalent(other)) {
      logic <= (other as HardwareVar).logic;
      return true;
    }
    return false;
  }

  Conditional? conditionalAssignFrom(HardwareVar other) {
    if (other is Invalid) {
      return ConditionalGroup([]);
    }
    if (isTypeEquivalent(other)) {
      return logic < other.logic;
    }
    return null;
  }

  HardwareVar index(int i) {
    throw IndexFailureReason.notArray;
  }

  @override
  Var? castTo(Var desired) {
    if (desired is HardwareVar && desired.width == width) {
      return desired.cloneTypeWithLogic(logic);
    } else {
      return null;
    }
  }
}

int? _resolveWidth(List<FlrError> errors, Map<String, IdentifierTarget> scope,
    TypeExpression type) {
  final width =
      resolveBasicExpression(errors, scope, type.width!, metaOnly: true);
  if (width is! Nat) {
    errors.add(
        IncorrectType(type.width!, "natural number (nat)", width.typeString));
    return null;
  } else {
    return width.value;
  }
}

int? _resolveArrayLength(List<FlrError> errors,
    Map<String, IdentifierTarget> scope, TypeExpression type) {
  final length =
      resolveBasicExpression(errors, scope, type.arrayLength!, metaOnly: true);
  if (length is! Nat) {
    errors.add(IncorrectType(
        type.arrayLength!, "natural number (nat)", length.typeString));
    return null;
  } else {
    return length.value;
  }
}

Var? resolveType(List<FlrError> errors, TypeExpression type, String? name,
    Map<String, IdentifierTarget> scope) {
  final Var base;
  switch (type.name) {
    case "int":
      if (type.width == null) {
        errors.add(MissingWidth(type));
        return null;
      }
      final width = _resolveWidth(errors, scope, type);
      if (width != null) {
        base = Int(width, name: name);
      } else {
        return null;
      }
    case "bits":
      if (type.width == null) {
        errors.add(MissingWidth(type));
        return null;
      }
      final width = _resolveWidth(errors, scope, type);
      if (width != null) {
        base = Bits(width, name: name);
      } else {
        return null;
      }
    case "clock":
      base = Clock(name: name);
    case "nat":
      base = Nat(0);
    default:
      final customType = scope[type.name];
      if (customType == null) {
        errors.add(UnknownType(type));
        return null;
      }
      switch (customType) {
        case EnumReferenceVar():
          base = EnumVal(customType, name: name);
        case StructReferenceVar():
          base = StructInstance(customType, name: name);
        default:
          errors.add(NotAType(type));
          return null;
      }
  }
  if (type.arrayLength != null) {
    if (base is! HardwareVar) {
      throw "Non-logic arrays not yet supported";
    }
    final arrayLength = _resolveArrayLength(errors, scope, type);
    if (arrayLength == null) {
      return null;
    }
    return Array(base, arrayLength, name: name);
  } else {
    return base;
  }
}

class Bits extends HardwareVar {
  Bits(int width, {String? name}) : super._(Logic(width: width, name: name));
  Bits.fromLogic(Logic logic) : super._(logic);

  @override
  String get typeString => 'bits{$width}';
  @override
  Bits cloneTypeWithLogic(Logic logic) {
    return Bits.fromLogic(logic);
  }

  @override
  bool isTypeEquivalent(Var other) {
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
  Var? operation(Operator op, Var other) {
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
  Var? unaryOperation(Operator op) {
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
  String get typeString => 'int{$width}';
  @override
  Int cloneTypeWithLogic(Logic logic) {
    return Int.fromLogic(logic);
  }

  @override
  bool isTypeEquivalent(Var other) {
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
  Var? operation(Operator op, Var other) {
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
    final superResult = super.operation(op, other) as Bits?;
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
  String get typeString => 'enum ${enumRef.enumNode.name}';

  @override
  EnumVal cloneTypeWithLogic(Logic logic) {
    return EnumVal.fromLogic(enumRef, logic);
  }

  @override
  bool isTypeEquivalent(Var other) {
    if (other is EnumVal) {
      return other.enumRef.enumNode == enumRef.enumNode;
    }
    return other is Invalid;
  }

  @override
  Bits? operation(Operator op, Var other) {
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
  String get typeString => 'clock';
  @override
  Clock cloneTypeWithLogic(Logic logic) {
    return Clock.fromLogic(logic);
  }

  @override
  bool isTypeEquivalent(Var other) {
    return other is Clock || other is Invalid;
  }

  @override
  Clock? operation(Operator op, Var other) {
    return null;
  }

  @override
  Clock? unaryOperation(Operator op) {
    return null;
  }
}

// TODO: should this implement HardwareVar instead of extending it?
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
  bool isTypeEquivalent(Var other) {
    if (other is Array) {
      return len == other.len && innerType.isTypeEquivalent(other.innerType);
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
  String get typeString => '[${innerType.typeString}; $len]';

  @override
  Array cloneTypeWithLogic(Logic logic) {
    return Array.fromLogic(logic as LogicArray, innerType);
  }

  @override
  HardwareVar clone({String? name}) =>
      cloneTypeWithLogic(logic.clone(name: name));

  @override
  Array? operation(Operator op, Var other) {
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

// TODO: should this implement HardwareVar instead of extending it?
class StructInstance extends HardwareVar {
  @override
  LogicStructure get logic => super.logic as LogicStructure;

  // TODO: we shouldn't retain this for two reasons:
  // a) we should just create HWValues pointing to the struct references at
  // construction instead of dynamically (see expression_resolution.dart:96ish)
  // b) once we implement generics, it won't contain the full type data anyways
  final StructReferenceVar structRef;

  StructInstance(this.structRef, {String? name})
      : super._(LogicStructure([
          for (final x in structRef.fields.entries)
            x.value.$2.makeUnconnectedLogic(name: "${name}_${x.key}")
        ], name: name));

  StructInstance.fromLogic(this.structRef, LogicStructure logic)
      : super._(logic);

  // TODO: include generic args once generic structs are supported
  @override
  String get typeString => 'struct ${structRef.structNode.name}';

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
  HardwareVar clone({String? name}) =>
      cloneTypeWithLogic(logic.clone(name: name));

  @override
  bool isTypeEquivalent(Var other) {
    if (other is StructInstance) {
      return other.structRef.structNode == structRef.structNode;
    }
    return other is Invalid;
  }

  @override
  Bits? operation(Operator op, Var other) {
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
// TODO: should this really implement HardwareVar? If so, it should probably also implement MetaVar
// There's no reason it should only implement HardwareVar, it's just that currently it's not used in
// any context where it would need to implement MetaVar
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
  HardwareVar clone({String? name}) =>
      cloneTypeWithLogic(Logic(name: name, width: width));

  @override
  Logic makeUnconnectedLogic({String? name}) {
    return Logic(width: 1, name: name);
  }

  @override
  String get typeString => 'invalid';

  @override
  bool isTypeEquivalent(Var other) {
    return true;
  }

  @override
  bool assignFrom(Var other) {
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
  Invalid operation(Operator op, Var other) {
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
  Invalid castTo(Var desired) {
    return this;
  }
}
