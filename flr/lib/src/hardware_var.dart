import 'package:flr_parser/flr_parser.dart';
import 'package:rohd/rohd.dart';

sealed class HardwareVar {
  HardwareVar._(this.logic) : name = logic.name;

  final Logic logic;
  final String? name;

  int get width => logic.width;

  String typeString();
  HardwareVar cloneTypeWithLogic(Logic logic);

  HardwareVar makeInput(Module mod) {
    // ignore: invalid_use_of_protected_member
    final baseLogic = mod.addInput(name!, logic, width: width);
    return cloneTypeWithLogic(baseLogic);
  }

  HardwareVar makeOutput(Module mod) {
    // ignore: invalid_use_of_protected_member
    final baseLogic = mod.addOutput(name!, width: width);
    return cloneTypeWithLogic(baseLogic);
  }

  bool canAssignFrom(HardwareVar other);

  bool assignFrom(HardwareVar other) {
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

  final _bitResultOperations = [
    Operator.equal,
    Operator.notEqual,
  ];

  @override
  Bits? operation(Operator op, HardwareVar other) {
    if (other is Bits) {
      if (op != Operator.cat && other.width != width) {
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

  @override
  get _operations => <Operator, Function(Logic, Logic)>{
        ...super._operations,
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
  get _bitResultOperations => [
        ...super._bitResultOperations,
        Operator.lessThan,
        Operator.lessThanOrEqual,
        Operator.greaterThan,
        Operator.greaterThanOrEqual,
      ];

  @override
  Int? operation(Operator op, HardwareVar other) {
    if (other is Int) {
      if (op != Operator.cat && other.width != width) {
        return null;
      }
      if (!_operations.containsKey(op)) {
        return null;
      }
      final result = _operations[op]!(logic, other.logic);
      return Int.fromLogic(result);
    }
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
  HardwareVar makeInput(Module mod) {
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
}
