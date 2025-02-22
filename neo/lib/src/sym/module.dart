import 'package:neo/src/sym/error.dart';
import 'package:neo/src/sym/expression_resolution.dart';
import 'package:neo/src/sym/entity.dart';
import 'package:neo/src/sym/init_solver.dart';
import 'package:neo/src/sym/types.dart';
import 'package:neo_parser/neo_parser.dart';

class ModuleHeader {
  final ParsedModule module;
  final List<(ParameterDeclaration, MetaType)> parameters;

  ModuleHeader(Scope fileScope, this.module) : parameters = [] {
    for (final param in module.parameters) {
      final MetaType type = switch (param.type.value) {
        'Nat' => NatType(),
        'LogicType' => LTType(),
        _ => throw UnimplementedError(),
      };
      parameters.add((param, type));
    }
  }
}

class ModuleSolver {
  final Scope _modScope;
  final ModuleHeader header;
  final List<NeoSymError> errors = [];

  ModuleSolver(Scope fileScope, this.header)
      : _modScope = Scope.from(fileScope);

  void validateModule() {
    neoContext.s.push();

    try {
      for (final (paramExpr, type) in header.parameters) {
        final Entity param = switch (type) {
          NatType() => NatEntity.named(paramExpr, paramExpr.name.value),
          LTType() => _modScope[paramExpr.name.value] =
              GenericLogicTypeEntity(paramExpr.name, paramExpr.name.value),
          _ => throw UnimplementedError(),
        };
        _modScope[paramExpr.name.value] = param;
      }

      for (final io in header.module.io) {
        switch (io) {
          case LogicIO():
            final type = resolveBasicExpression<LogicTypeEntity>(
                errors, _modScope, io.type, null);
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

      for (final statement in header.module.statements) {
        switch (statement) {
          case LogicDeclarationStatement():
            final type = resolveBasicExpression<LogicTypeEntity>(
                errors, _modScope, statement.type, null);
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
                    errors, _modScope, statement.value!, statement.name);
                if (value != null) {
                  checkAndMakeLogicAssignment(
                      newWire, value, statement, statement.value!);
                  // TODO: still check target for assignability and set assigned in the case the value fails to resolve
                }
              }
              _modScope[statement.name] = newWire;
            }
          case LogicStatement():
            switch (statement.type) {
              case LogicType.staticAssign:
                // TODO: We could support block assignments
                if (statement.exp is! AssignmentExpression) {
                  errors.add(NonAssignmentExpression(statement.exp));
                } else {
                  final exp = statement.exp as AssignmentExpression;
                  final target = resolveBasicExpression<LogicValEntity>(
                      errors, _modScope, exp.target, null);
                  final value = resolveBasicExpression<LogicValEntity>(
                      errors, _modScope, exp.value, null);
                  if (target != null && value != null) {
                    checkAndMakeLogicAssignment(target, value, exp, exp.value);
                  }
                }
              case _:
                throw UnimplementedError();
            }
          case ModuleInstantiationStatement():
            final mod = resolveBasicExpression<ModuleInstanceEntity>(
                errors, _modScope, statement.instantiation, statement.name);
            _modScope[statement.name] = mod;
          case _:
            throw UnimplementedError();
        }
      }
    } finally {
      neoContext.s.pop();
    }
  }

  bool checkAssignability(LogicValEntity target, SyntaxNode rootNode) {
    if (!target.assignable) {
      errors.add(NonAssignable(rootNode, target.name));
      return false;
    } else if (target.assigned) {
      errors.add(MultiAssignment(rootNode));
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
      SyntaxNode rootNode, SyntaxNode valueNode) {
    checkLogictypeMatch(target.logicType, value.logicType, valueNode);
    if (checkAssignability(target, rootNode)) {
      target.setAssigned();
    }
  }
}
