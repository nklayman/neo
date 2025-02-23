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

  SolverContext() {
    baseScope = {
      "Bits": NativeFunctionEntity(
          [("width", NatType())],
          LTType(),
          (_, exp, args) =>
              LogicBitsTypeEntity(exp, (args[0] as NatEntity).z3Expr),
          name: "Bits"),
      "Int": NativeFunctionEntity(
          [("width", NatType())],
          LTType(),
          (_, exp, args) =>
              LogicIntTypeEntity(exp, (args[0] as NatEntity).z3Expr),
          name: "Int"),
    };
  }

  bool exprValidity(Expr expr) {
    s.push();
    // Invert the expression and check for unsat, which is equivalent to validity
    s.add(not(expr));
    final ret = !s.check()!;
    s.pop();
    return ret;
  }

  void setAsCurrent() {
    _solverContext = this;
    // Zone.current[#z3_context] = this;
  }
}
