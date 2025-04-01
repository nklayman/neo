import 'package:fixed_z3/z3.dart';
import 'package:neo/src/sym/timing.dart';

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

  // TODO: should this exist?
  final defaultClock = Clock("__default_clock");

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
