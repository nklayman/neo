import 'package:fixed_z3/z3.dart';
import 'package:neo/src/sym/error.dart';
import 'package:neo/src/sym/expression_resolution.dart';
import 'package:neo/src/sym/entity.dart';
import 'package:neo/src/sym/init_solver.dart';
import 'package:neo_parser/neo_parser.dart';

class ModuleSolver {
  final Scope _modScope;
  final ParsedModule module;
  final List<NeoSymError> errors = [];

  ModuleSolver(Scope fileScope, this.module)
      : _modScope = Scope.from(fileScope);

  void validateModule() {
    neoContext.s.push();

    try {
      for (final paramExpr in module.parameters) {
        final Entity param = switch (paramExpr.type.value) {
          'Nat' => NatEntity(
              paramExpr.name, ConstVar(Sym(paramExpr.name.value), IntSort())),
          'LogicType' => _modScope[paramExpr.name.value] = LogicTypeEntity(
              paramExpr.name,
              ConstVar(Sym(paramExpr.name.value), neoContext.logicTypeDt.sort)),
          _ => throw UnimplementedError(),
        };
        _modScope[paramExpr.name.value] = param;
      }

      for (final statement in module.statements) {
        switch (statement) {
          case LogicDeclarationStatement():
            final type = resolveBasicExpression<LogicTypeEntity>(
                errors, _modScope, statement.type);
            if (_modScope.containsKey(statement.name)) {
              errors.add(DuplicateLogic(
                  statement, _modScope[statement.name]!.rootNode));
            } else if (type == null) {
              // This prevents additional errors
              _modScope[statement.name] = null;
            } else {
              final assignable = statement.varClass != VarClass.input;
              final newWire = LogicValEntity.named(
                  statement, type, statement.name, assignable);
              if (statement.value != null) {
                final value = resolveBasicExpression<LogicValEntity>(
                    errors, _modScope, statement.value!);
                if (value != null) {
                  checkAndMakeLogicAssignment(newWire, value, statement);
                  // TODO: still check target for assignability and set assigned in the case the value fails to resolve
                }
              }
              _modScope[statement.name] = newWire;
            }
          case _:
            throw UnimplementedError();
        }
      }
    } finally {
      neoContext.s.pop();
    }
  }

  bool checkAssignability(
      LogicValEntity target, LogicDeclarationStatement statement) {
    if (!target.assignable()) {
      errors.add(NonAssignable(statement, statement.name));
      return false;
    } else if (target.isAssigned()) {
      errors.add(MultiAssignment(statement));
      return false;
    } else {
      return true;
    }
  }

  bool checkLogictypeMatch(
      LogicTypeEntity expected, LogicTypeEntity actual, SyntaxNode expr) {
    if (!actual.eq(expected)) {
      // TODO: this error should print both names' expression string and the z3 simplified context
      errors.add(IncorrectLogicType(expr, expected.rootNode!, actual.rootNode!,
          expected.logicTypeString(), actual.logicTypeString()));
      return false;
    } else {
      return true;
    }
  }

  void checkAndMakeLogicAssignment(LogicValEntity target, LogicValEntity value,
      LogicDeclarationStatement statement) {
    checkLogictypeMatch(target.logicType, value.logicType, statement.value!);
    if (checkAssignability(target, statement)) {
      setAssigned(target);
    }
  }

  void setAssigned(LogicValEntity target) {
    neoContext.s.add(neoContext.logicValDt.constructors[0].accessors[2]
        .call([target.z3Expr]).eq(trueExpr));
  }
}
