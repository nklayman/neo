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
  // TODO: these should have helpers
  late final DatatypeInfo logicTypeDt;
  late final DatatypeInfo logicValDt;
  late final Scope baseScope;

  SolverContext() {
    logicTypeDt = s.context.declareDatatype(Sym("LogicType"), [
      Constructor(Sym("Bits"), Sym("Bits"), {Sym("width"): IntSort()}),
      Constructor(Sym("Int"), Sym("Int"), {Sym("width"): IntSort()})
    ]);

    logicValDt = s.context.declareDatatype(Sym("LogicValue"), [
      Constructor(Sym("cons"), Sym("cons"), {
        Sym("type"): logicTypeDt.sort,
        Sym("assignable"): boolSort,
        Sym("assigned"): boolSort,
      })
    ]);

    baseScope = {
      "Bits": FunctionEntity(null, "Bits", FnType([NatType()], LTType()),
          logicTypeDt.constructors[0].constructor),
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
