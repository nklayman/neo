import 'package:fixed_z3/z3.dart';
import 'package:meta/meta.dart';
import 'package:neo/neo.dart';
import 'package:neo/src/sym/entity.dart';
import 'package:neo/src/sym/expression_resolution.dart';
import 'package:neo/src/sym/init_solver.dart';
import 'package:neo_parser/neo_parser.dart';

sealed class LogicTiming {
  bool eq(LogicTiming other);
  bool canAssignFrom(LogicTiming other);
  LogicTiming addCycles(Expr cycles);

  @override
  @mustBeOverridden
  // TODO: This needs to be improved for all children
  String toString();
}

class ConstantTiming extends LogicTiming {
  @override
  bool eq(LogicTiming other) {
    return other is ConstantTiming || other is InvalidTiming;
  }

  @override
  bool canAssignFrom(LogicTiming other) {
    return other is ConstantTiming || other is InvalidTiming;
  }

  @override
  LogicTiming addCycles(Expr cycles) {
    return this;
  }

  @override
  String toString() {
    return "const";
  }
}

class DynamicTiming extends LogicTiming {
  @override
  bool eq(LogicTiming other) {
    // TODO: are all dynamic timings equal?
    return other is DynamicTiming || other is InvalidTiming;
  }

  @override
  bool canAssignFrom(LogicTiming other) {
    // Dynamic timings can accept any timing
    return true;
  }

  @override
  LogicTiming addCycles(Expr cycles) {
    return this;
  }

  @override
  String toString() {
    return "dynamic";
  }
}

class TimingTrigger {
  final String name;
  TimingTrigger(this.name);

  @override
  String toString() {
    return name;
  }
}

class SingleCycleTiming extends LogicTiming {
  final TimingTrigger trigger;
  final Expr offset;

  SingleCycleTiming(this.trigger, this.offset);

  @override
  bool eq(LogicTiming other) {
    if (other is InvalidTiming) {
      return true;
    } else if (other is SingleCycleTiming && trigger == other.trigger) {
      return neoContext.exprValidity(offset.eq(other.offset));
    } else {
      return false;
    }
  }

  @override
  bool canAssignFrom(LogicTiming other) {
    return other is ConstantTiming || eq(other);
  }

  @override
  LogicTiming addCycles(Expr cycles) {
    return SingleCycleTiming(trigger, offset + cycles);
  }

  @override
  String toString() {
    return "single_cycle(${trigger.toString()} + ${simplify(offset).toString()})";
  }
}

class InvalidTiming extends LogicTiming {
  @override
  bool eq(LogicTiming other) {
    return true;
  }

  @override
  bool canAssignFrom(LogicTiming other) {
    return true;
  }

  @override
  LogicTiming addCycles(Expr cycles) {
    return this;
  }

  @override
  String toString() {
    return "invalid";
  }
}

// TODO: Dynamic and single cycle timing need to have an associated clock
class Clock {
  final String name;

  Clock(this.name);

  @override
  String toString() {
    return name;
  }
}

LogicTimingEntity? resolveTiming(
    List<NeoSymError> errors, Scope scope, TimingExpression timing) {
  return switch (timing) {
    ConstantTimingExpression() => LogicTimingEntity(timing, ConstantTiming()),
    DynamicTimingExpression() => LogicTimingEntity(timing, DynamicTiming()),
    SingleCycleTimingExpression() => resolveBasicExpression<LogicTimingEntity>(
        errors, scope, timing.timing, null),
  };
}
