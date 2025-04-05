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

  // This function doesn't have a definition, because Z3 cannot handle logarithms well
  // In cases where the value is not symbolic, clog2 should be calculated instead of using this
  // Not defining this is fine most of the time, for known values it doesn't get
  // used and for symbolic values, as long as we're comparing 2 clog2s checking
  // for input equality is adequate
  final clog2 = Func(Sym("clog2"), [IntSort()], IntSort());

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
