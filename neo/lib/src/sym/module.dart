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
          'Nat' => NatEntity.named(paramExpr, paramExpr.name.value),
          'LogicType' => _modScope[paramExpr.name.value] =
              GenericLogicTypeEntity(paramExpr.name, paramExpr.name.value),
          _ => throw UnimplementedError(),
        };
        _modScope[paramExpr.name.value] = param;
      }

      for (final io in module.io) {
        switch (io) {
          case LogicIO():
            final type = resolveBasicExpression<LogicTypeEntity>(
                errors, _modScope, io.type);
            if (_modScope.containsKey(io.name)) {
              errors.add(DuplicateIO(io, _modScope[io.name]!.rootNode));
            } else if (type == null) {
              // This prevents additional errors
              _modScope[io.name] = null;
            } else {
              final newWire = type.instantiateNamed(io, io.name, !io.isInput);
              _modScope[io.name] = newWire;
            }
          case InterfaceIO():
            throw UnimplementedError();
        }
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
              final newWire =
                  type.instantiateNamed(statement, statement.name, true);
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
    if (!target.assignable) {
      errors.add(NonAssignable(statement, statement.name));
      return false;
    } else if (target.assigned) {
      errors.add(MultiAssignment(statement));
      return false;
    } else {
      return true;
    }
  }

  bool checkLogictypeMatch(
      LogicTypeEntity expected, LogicTypeEntity actual, SyntaxNode expr) {
    if (!actual.eq(expected)) {
      errors.add(IncorrectLogicType(
          expr, expected.logicTypeString(), actual.logicTypeString()));
      return false;
    } else {
      return true;
    }
  }

  void checkAndMakeLogicAssignment(LogicValEntity target, LogicValEntity value,
      LogicDeclarationStatement statement) {
    checkLogictypeMatch(target.logicType, value.logicType, statement.value!);
    if (checkAssignability(target, statement)) {
      target.setAssigned();
    }
  }
}
