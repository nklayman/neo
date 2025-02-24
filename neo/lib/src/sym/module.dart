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

            final cycle = resolveBasicExpression<NatEntity>(
                errors, _modScope, io.cycle, null);
            if (_modScope.containsKey(io.name)) {
              errors.add(DuplicateIO(io, _modScope[io.name]!.rootNode));
            } else if (type == null || cycle == null) {
              // This prevents additional errors
              _modScope[io.name] = null;
            } else {
              final timing = LogicTiming(neoContext.defaultClock, cycle, null);
              final newWire =
                  type.instantiateNamed(io, timing, io.name, !io.isInput);
              _modScope[io.name] = newWire;
            }
          case InterfaceIO():
            throw UnimplementedError();
        }
      }

      for (final statement in header.module.statements) {
        switch (statement) {
          case LogicDeclarationStatement():
            final NatEntity? cycle;
            if (statement.cycle != null) {
              cycle = resolveBasicExpression<NatEntity>(
                  errors, _modScope, statement.cycle!, null);
            } else {
              cycle = null;
            }
            final type = resolveBasicExpression<LogicTypeEntity>(
                errors, _modScope, statement.type, null);
            if (_modScope.containsKey(statement.name)) {
              errors.add(DuplicateLogic(
                  statement, _modScope[statement.name]!.rootNode));
            } else if (cycle == null || type == null) {
              // This prevents additional errors
              _modScope[statement.name] = null;
            } else {
              final timing = LogicTiming(neoContext.defaultClock, cycle, null);
              final newWire = type.instantiateNamed(
                  statement, timing, statement.name, true);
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

  void checkAndMakeLogicAssignment(LogicValEntity target, LogicValEntity value,
      SyntaxNode rootNode, SyntaxNode valueNode) {
    if (target.timing == null && value.timing != null) {
      errors.add(InvalidLogicConstAssignment(rootNode, valueNode));
    } else if (target.timing != null && value.timing != null) {
      // TODO: check close cycle too
      if (!checkTiming(target.timing!, value.timing!)) {
        errors.add(InvalidTiming(
            rootNode, target.timing!.toString(), value.timing!.toString()));
      }
    } else {
      // If the the value is a const, the assignment is always valid timing-wise
    }
    checkLogictypeMatch(errors, target.logicType, value.logicType, valueNode);
    if (checkAssignability(errors, target, rootNode)) {
      target.setAssigned();
    }
  }
}
