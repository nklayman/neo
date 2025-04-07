import 'package:collection/collection.dart';
import 'package:neo/src/sym/error.dart';
import 'package:neo/src/sym/expression_resolution.dart';
import 'package:neo/src/sym/entity.dart';
import 'package:neo/src/sym/init_solver.dart';
import 'package:neo/src/sym/timing.dart';
import 'package:neo/src/sym/types.dart';
import 'package:neo_parser/neo_parser.dart';

class ModuleHeader {
  final ParsedModule module;
  late final List<(ParameterDeclaration, MetaType?)> parameters;
  final List<InvariantDeclaration> invariants;
  // TODO: invalid parameters won't appear in the parameters list, which means
  // instantitations could have lots of unecessary errors. It'd be better to
  // have null entries in the list so valid parameters aren't moved around
  late final bool hasInvalidParameter;

  ModuleHeader(List<NeoSymError> errors, Scope fileScope, this.module)
      : invariants = module.parameters.invariants {
    parameters = resolveParams(errors, module.parameters.parameters);
  }
}

class ModuleValidator {
  final Scope fileScope;
  final ModuleHeader header;
  final List<NeoSymError> errors = [];

  ModuleValidator(this.fileScope, this.header);

  void validateModule() {
    neoContext.s.push();

    try {
      final modScope = fileScope.cloneWithSymbolicParameters(
          errors, header.parameters, header.invariants);
      modScope["connect"] = InterfaceInstanceEntity.makeConnectFn(this);

      for (final io in header.module.io) {
        switch (io) {
          case LogicIO():
            final type = resolveBasicExpression<LogicTypeEntity>(
                errors, modScope, io.type, null);

            final timing = resolveTiming(errors, modScope, io.timing);
            if (modScope.containsKey(io.name)) {
              errors.add(DuplicateIO(io, modScope[io.name]!.rootNode));
            } else if (type == null || timing == null) {
              // This prevents additional errors
              modScope[io.name] = null;
            } else {
              final newWire =
                  type.instantiateNamed(io, timing, io.name, !io.isInput);
              modScope[io.name] = newWire;
            }
          case InterfaceIO():
            final interfaceInstantiationFn =
                resolveBasicExpression<InterfaceReferenceEntity>(
                    errors, modScope, io.type, null);
            if (interfaceInstantiationFn != null) {
              final interfaceInstance =
                  interfaceInstantiationFn.instantiate(io);
              modScope[io.name] = interfaceInstance;
            }
        }
      }

      for (final statement in header.module.statements) {
        switch (statement) {
          case LogicDeclarationStatement():
            final newLogic = _handleLogicDeclaration(modScope, statement);
            if (newLogic != null && statement.value != null) {
              final value = resolveBasicExpression<LogicValEntity>(
                  errors, modScope, statement.value!, statement.name,
                  logicTypeHint: newLogic.logicType);
              if (value != null) {
                checkAssignmentValidityAndAssign(
                    newLogic, value, statement, statement.value!);
                // TODO: still check target for assignability and set assigned in the case the value fails to resolve
              }
            }
          case LogicStatement():
            switch (statement.type) {
              case LogicType.assign:
                // TODO: We could support block assignments
                if (statement.exp is! AssignmentExpression) {
                  errors.add(NonAssignmentExpression(statement.exp));
                } else {
                  final exp = statement.exp as AssignmentExpression;
                  final target = resolveBasicExpression<LogicValEntity>(
                      errors, modScope, exp.target, null);
                  final value = resolveBasicExpression<LogicValEntity>(
                      errors, modScope, exp.value, null);
                  if (target != null && value != null) {
                    checkAssignmentValidityAndAssign(
                        target, value, exp, exp.value);
                  }
                }
              case LogicType.comb || LogicType.seq:
                final Clock? clock;
                if (statement.type == LogicType.comb) {
                  clock = null;
                } else {
                  if (statement.clock != null) {
                    throw UnimplementedError();
                    // clock = resolveBasicExpression<ClockEntity>(
                    //         errors, modScope, statement.clock!, null) ??
                    //     // TODO: how do we handle an invalid custom clock?
                    //     neoContext.defaultClock;
                  } else {
                    clock = neoContext.defaultClock;
                  }
                }
                final assignments = _checkConditionalAssignments(
                    modScope, statement.exp, clock, null);
                for (final assignment in assignments) {
                  // _checkConditionalAssignments shouldn't return any illegal assignments
                  (assignment.assignability as Assignable).setAssigned();
                }
            }
          case ModuleInstantiationStatement():
            final mod = resolveBasicExpression<ModuleInstanceEntity>(
                errors, modScope, statement.instantiation, statement.name);
            modScope[statement.name] = mod;
          case ExpressionStatement():
            if (statement.expression is FunctionCallExpression) {
              resolveBasicExpression(
                  errors, modScope, statement.expression, null);
            } else {
              errors.add(InvalidTopLevelExpression(statement));
            }
          case LetStatement():
            modScope[statement.ident.value] = resolveBasicExpression(
                errors, modScope, statement.value, statement.ident.value);
        }
      }
    } finally {
      neoContext.s.pop();
    }
  }

  /// NOTE: this does not handle the assignment of the statement's value
  LogicValEntity? _handleLogicDeclaration(
      Scope scope, LogicDeclarationStatement statement) {
    final timing = resolveTiming(errors, scope, statement.timing);
    final type = resolveBasicExpression<LogicTypeEntity>(
        errors, scope, statement.type, null);
    if (scope.containsKey(statement.name)) {
      errors.add(DuplicateLogic(statement, scope[statement.name]!.rootNode));
      return null;
    } else if (timing == null || type == null) {
      // This prevents additional errors
      scope[statement.name] = null;
      return null;
    } else {
      final newWire =
          type.instantiateNamed(statement, timing, statement.name, true);
      scope[statement.name] = newWire;
      return newWire;
    }
  }

  Set<LogicValEntity> _checkConditionalAssignments(
      Scope scope, Expression exp, Clock? clock, LogicValEntity? ret) {
    switch (exp) {
      case AssignmentExpression():
        final target = resolveBasicExpression<LogicValEntity>(
            errors, scope, exp.target, null);

        if (target != null) {
          checkAssignability(errors, target, exp);
          // We recurse to support complex expressions like if&case returning a value
          return _checkConditionalAssignments(scope, exp.value, clock, target);
        }
        return {};
      case BlockExpression():
        final assignments = <LogicValEntity>{};
        final newScope = scope.clone();
        for (var statement in exp.statements) {
          switch (statement) {
            case ExpressionStatement():
              assignments.addAll(_checkConditionalAssignments(
                  newScope, statement.expression, clock, null));
            case LogicStatement():
              errors.add(NestedLogicBlock(statement));
            case ModuleInstantiationStatement():
              throw "Module instantiation not yet supported in a block";
            case LogicDeclarationStatement():
              // TODO: make sure we clean up z3 state after this block
              final newLogic = _handleLogicDeclaration(newScope, statement);
              if (newLogic != null && statement.value != null) {
                // TODO: do we want to check other assignments in the value
                // block if the target fails to resolve?
                assignments.addAll(_checkConditionalAssignments(
                    scope, statement.value!, clock, newLogic));
                // We don't want this assignment to be included in the returned
                // assignments since the target is local to this block
                assignments.remove(newLogic);
                (newLogic.assignability as Assignable).setAssigned();
              }
            case LetStatement():
              newScope[statement.ident.value] = resolveBasicExpression(
                  errors, newScope, statement.value, statement.ident.value);
          }
        }
        if (exp.returnExpression != null) {
          assignments.addAll(_checkConditionalAssignments(
              newScope, exp.returnExpression!, clock, ret));
        }
        return assignments;
      case IfExpression():
        final assignments = <(SyntaxNode, Set<LogicValEntity>)>[];
        // Ensure conditional is a 1-bit wide value
        resolveLogicExpression(
            errors, scope, exp.condition, null, LogicBitsTypeEntity.oneWide());

        assignments.add((
          exp.trueBranch,
          _checkConditionalAssignments(scope, exp.trueBranch, clock, ret)
        ));
        if (exp.falseBranch != null) {
          assignments.add((
            exp.falseBranch!,
            _checkConditionalAssignments(scope, exp.falseBranch!, clock, ret)
          ));
        }
        return _ensureConsistentAssignments(assignments);
      case CaseExpression():
        final assignments = <(SyntaxNode, Set<LogicValEntity>)>[];
        var switchExp = resolveBasicExpression<LogicValEntity>(
            errors, scope, exp.exp, null);

        if (switchExp != null) {
          for (final (match, body) in exp.cases) {
            // Ensure match expression is the same type as the switch value
            resolveLogicExpression(
                errors, scope, match, null, switchExp.logicType);
            assignments.add(
                (body, _checkConditionalAssignments(scope, body, clock, ret)));
          }
        }

        return _ensureConsistentAssignments(assignments);

      case MatchExpression():
        var switchVal = resolveBasicExpression<LogicUnionEntity>(
            errors, scope, exp.exp, null);
        if (switchVal == null) {
          // TODO: still attempt to validate cases?
          return {};
        }

        bool hasDefaultCase = false;

        (SyntaxNode, Set<LogicValEntity>)? caseMap(
            (IdentifierExpression, IdentifierExpression?, Expression) c) {
          final (matchExp, dataName, bodyExp) = c;
          final variantName = matchExp.value;

          if (variantName == "_") {
            if (hasDefaultCase) {
              errors.add(MultipleDefaultCases(matchExp));
              return null;
            } else {
              hasDefaultCase = true;
              return (
                bodyExp,
                _checkConditionalAssignments(scope, bodyExp, clock, ret)
              );
            }
          }

          final validVariant =
              switchVal.logicType.variants.containsKey(matchExp.value);
          if (!validVariant) {
            errors.add(UnknownUnionVariant(matchExp, switchVal));
          }

          Scope newScope = scope;
          if (dataName != null) {
            if (!validVariant) {
              newScope = scope.clone()..[dataName.value] = null;
            } else {
              final data = switchVal.logicType.variants[variantName];
              if (data == null) {
                errors.add(UnionVariantNoData(dataName, variantName));
              } else {
                newScope = scope.clone()
                  ..[dataName.value] = data.instantiateNamed(
                      dataName, switchVal.timing, dataName.value, false);
              }
            }
          }
          final assignments =
              _checkConditionalAssignments(newScope, bodyExp, clock, ret);
          return (bodyExp, assignments);
        }

        final cases = exp.cases.map(caseMap).nonNulls.toList();
        return _ensureConsistentAssignments(cases);
      case _:
        if (ret == null) {
          errors.add(UnexpectedReturn(exp));
          return {};
        } else {
          // Simple expressions can just be resolved to a logic value
          final value = resolveLogicExpression(
              errors, scope, exp, ret.name, ret.logicType);
          if (value != null) {
            // TODO: reimplement seq block clock checking
            /* final validTiming =  */ checkAssignmentTiming(
                errors, exp, ret, value,
                isClocked: clock != null);
            // if (validTiming && clock != null) {
            //   final assignmentClock = ret.timing?.clock ?? value.timing?.clock;
            //   if (assignmentClock != null && assignmentClock != clock) {
            //     errors.add(SeqBlockClockMismatch(exp, clock, assignmentClock));
            //   }
            // }
          }
          return {ret};
        }
    }
  }

  /// Ensures that all branches of a conditional have the same assignments
  Set<LogicValEntity> _ensureConsistentAssignments(
      List<(SyntaxNode, Set<LogicValEntity>)> assignmentGroups) {
    if (assignmentGroups.isEmpty) {
      return {};
    }
    final (_, first) = assignmentGroups.first;
    for (final (syntaxNode, assignments) in assignmentGroups.skip(1)) {
      if (!DeepCollectionEquality().equals(first, assignments)) {
        // TODO: We could highlight the specific assignments that are inconsistent
        // TODO: Should this just be a warning?
        errors.add(InconsistentConditionalAssignments(syntaxNode));
      }
    }
    return first;
  }

  void checkAssignmentValidity(LogicValEntity target, LogicValEntity value,
      SyntaxNode rootNode, SyntaxNode valueNode) {
    checkAssignmentTiming(errors, valueNode, target, value);
    checkLogictypeMatch(errors, target.logicType, value.logicType, valueNode);
    checkAssignability(errors, target, rootNode);
  }

  void checkAssignmentValidityAndAssign(LogicValEntity target,
      LogicValEntity value, SyntaxNode rootNode, SyntaxNode valueNode) {
    checkAssignmentTiming(errors, valueNode, target, value);
    checkLogictypeMatch(errors, target.logicType, value.logicType, valueNode);
    if (checkAssignability(errors, target, rootNode)) {
      (target.assignability as Assignable).setAssigned();
    }
  }
}
