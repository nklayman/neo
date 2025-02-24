import 'package:neo/src/sym/types.dart';
import 'package:neo/src/sym/entity.dart';
import 'package:fixed_z3/z3.dart';

enum Assignability {
  assignable,
  unassignable,
  assigned,
}

SolverContext get neoContext =>
    /* (Zone.current[#z3_context] as SolverContext?) ?? */ rootContext;

SolverContext get rootContext => _solverContext ??= SolverContext();
SolverContext? _solverContext;

class SolverContext {
  final Solver s = solver();
  late final Scope baseScope;

  final defaultClock = ClockEntity(null, "__default_clock");

  SolverContext() {
    baseScope = {
      "Bits": NativeFunctionEntity(
          [("width", NatType())],
          LTType(),
          (errors, exp, args, name) =>
              LogicBitsTypeEntity(exp, (args[0] as NatEntity).z3Expr),
          name: "Bits"),
      "Int": NativeFunctionEntity(
          [("width", NatType())],
          LTType(),
          (errors, exp, args, name) =>
              LogicIntTypeEntity(exp, (args[0] as NatEntity).z3Expr),
          name: "Int"),
      "Reg": NativeFunctionEntity([("value", LogicValType())], LogicValType(),
          (errors, exp, args, name) {
        final val = args[0] as LogicValEntity;
        final type = val.logicType;
        LogicTiming? timing;
        if (val.timing != null) {
          timing = LogicTiming(
              val.timing!.clock,
              NatEntity(null, val.timing!.open.z3Expr + IntNumeral.from(1)),
              null);
        }

        if (name != null) {
          return type.instantiateNamed(exp, timing, name, false);
        } else {
          return type.instantiateUnnamed(exp, timing);
        }
      }, name: "Reg"),
    };
  }

  bool exprValidity(Expr expr) {
    s.push();
    // Invert the expression and check for unsat, which is equivalent to validity
    s.add(not(expr));
    final ret = !s.check()!;
    s.pop();
    if (ret) {
      s.add(expr);
    }
    return ret;
  }

  void setAsCurrent() {
    _solverContext = this;
    // Zone.current[#z3_context] = this;
  }
}
