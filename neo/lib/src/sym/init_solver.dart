import 'dart:async';

import 'package:fixed_z3/z3.dart';
import 'package:neo/src/sym/timing.dart';

enum Assignability {
  assignable,
  unassignable,
  assigned,
}

final Object _solverContextZoneKey = Object();

/// The [SolverContext] bound by the innermost [SolverContext.runScoped] call.
///
/// Throws a [StateError] when accessed outside a scoped run: silently falling
/// back to a shared global context would mix Z3 assertions between
/// independent solvers and produce wrong (rather than crashing) results.
SolverContext get neoContext {
  final context = currentSolverContextOrNull;
  if (context == null) {
    throw StateError('neoContext was accessed outside of '
        'SolverContext.runScoped(); wrap symbolic evaluation in '
        'solverContext.runScoped(() => ...).');
  }
  return context;
}

/// The [SolverContext] bound to the current [Zone], or `null` if none is.
SolverContext? get currentSolverContextOrNull =>
    Zone.current[_solverContextZoneKey] as SolverContext?;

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

  /// Runs [body] with this [SolverContext] bound as [neoContext] for the
  /// duration of the [Zone], avoiding global mutable state collisions.
  R runScoped<R>(R Function() body) {
    return runZoned(body, zoneValues: {_solverContextZoneKey: this});
  }
}
