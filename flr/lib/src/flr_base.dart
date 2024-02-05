import 'dart:io';

import 'package:flr/src/error.dart';
import 'package:flr/src/variables.dart';
import 'package:flr/src/util.dart';
import 'package:flr_parser/flr_parser.dart';
import 'package:rohd/rohd.dart';

typedef ModuleScope = Map<String, ModuleIdentifierTarget>;

class FlrCompiler {
  final Uri entryUri;

  FlrCompiler(this.entryUri);

  Future<(List<ParseError>, List<FlrError>, List<InstantiatedModule>)>
      run() async {
    final entryFile = File(entryUri.toFilePath());
    final entryContents = entryFile.readAsStringSync();

    final instantiationErrors = <FlrError>[];
    final topModules = <InstantiatedModule>[];

    final (parseErrors, parsedModules) = parseFile(entryContents, entryUri);
    for (final parsedModule in parsedModules.values) {
      if (parsedModule.isTop) {
        final (instantiateErrors, mod) =
            _instantiateModule(parsedModule, {}, parsedModules);

        instantiationErrors.addAll(instantiateErrors);

        if (instantiateErrors.isEmpty) {
          await mod.build();
          topModules.add(mod);
        }
      }
    }

    return (parseErrors, instantiationErrors, topModules);
  }
}

(List<FlrError>, InstantiatedModule) _instantiateModule(
    ParsedModule parsedModule,
    Map<String, int> parameters,
    Map<String, ParsedModule> fileScope) {
  var mod = InstantiatedModule._(parsedModule, parameters);
  var errors = mod._flrBuild(fileScope);
  return (errors, mod);
}

class InstantiatedModule extends Module {
  final ModuleScope _modScope = {};
  final Map<String, HardwareVar> io = {};
  final ParsedModule parsedModule;
  final errors = <FlrError>[];

  InstantiatedModule._(this.parsedModule, parameters)
      : super(name: parsedModule.name, definitionName: parsedModule.name);

  List<FlrError> _flrBuild(Map<String, ParsedModule> fileScope) {
    for (var statement in parsedModule.statements) {
      _resolveTopLevelStatement(statement, fileScope);
    }

    // Check for instantiated modules with unconnected inputs
    // TODO: extend to detect any undriven wires
    for (final val in _modScope.values) {
      if (val is InstantiatedModuleVar) {
        for (final input in val.module.inputs.values) {
          // The connection is nested because of the intermediate unnamed wire
          if (input.srcConnection?.srcConnection == null) {
            errors.add(
                UnconnectedModuleInput(val.instantiationStatement, input.name));
          }
        }
      }
    }
    return errors;
  }

  @override
  Future<void> build() async {
    if (errors.isNotEmpty) {
      throw "Cannot build when module has errors";
    }
    await super.build();
  }

  HardwareVar? _getLogicFromScope(ModuleScope scope, Expression exp) {
    final toRet = _getFromScope(scope, exp);
    switch (toRet) {
      case HardwareVar():
        return toRet;
      case InstantiatedModuleVar():
        errors.add(UnexpectedModule(exp));
        return null;
      case null:
        return null;
    }
  }

// TODO: this should return Invalid instead of null in some cases (ie indexing) to prevent double error messages
// Really, I should probably settle on a single failure return type to make error handling easier when using this
  ModuleIdentifierTarget? _getFromScope(ModuleScope scope, Expression exp) {
    switch (exp) {
      case IdentifierExpression():
        if (scope.containsKey(exp.value)) {
          return scope[exp.value]!;
        } else {
          errors.add(UnknownIdentifier(exp));
          return null;
        }
      case IndexExpression():
        final base = _getLogicFromScope(scope, exp.base);

        final index = exp.index;
        if (index is! NumberExpression) {
          errors.add(NonConstIndex(exp));
          return null;
        }

        if (base == null || base is Invalid) {
          return null;
        } else {
          try {
            return base.index(index.value);
          } on IndexFailureReason catch (reason) {
            switch (reason) {
              case IndexFailureReason.notArray:
                errors.add(IndexNotSupported(exp, base.typeString()));
              case IndexFailureReason.outOfBounds:
                errors.add(IndexOutOfBounds(exp, index.value));
            }
            return null;
          }
        }
      case FieldAccessExpression():
        final base = _getFromScope(scope, exp.base);
        if (base == null || base is Invalid) {
          return null;
        } else if (base is InstantiatedModuleVar) {
          final ret = base.module.io[exp.field];
          if (ret == null) {
            errors.add(UnknownPort(exp));
          }
          return ret;
        } else {
          // TODO: this isn't the right error message, but this logic will change when adding structs anyways
          errors.add(UnexpectedNonIdentifier(exp));
          return null;
        }
      default:
        errors.add(UnexpectedNonIdentifier(exp));
        return null;
    }
  }

  void attemptAssign(HardwareVar target, HardwareVar value, SyntaxNode node) {
    if (target.logic.srcConnection != null) {
      errors.add(MultiAssignment(node));
    } else if (!target.assignFrom(value)) {
      errors.add(IncompatibleAssignment(
          node, value.typeString(), target.typeString()));
    }
  }

  HardwareVar? resolveType(TypeExpression type, String? name) {
    final HardwareVar base;
    switch (type.name) {
      case "int":
        if (type.width == null) {
          errors.add(MissingWidth(type));
          return null;
        }
        base = Int(type.width!, name: name);
      case "bits":
        if (type.width == null) {
          errors.add(MissingWidth(type));
          return null;
        }
        base = Bits(type.width!, name: name);
      case "clock":
        base = Clock(name: name);
      case _:
        errors.add(UnknownType(type));
        return null;
    }
    if (type.arrayLength != null) {
      return Array(base, type.arrayLength!, name: name);
    } else {
      return base;
    }
  }

  void _resolveTopLevelStatement(
      Statement statement, Map<String, ParsedModule> fileScope) {
    switch (statement) {
      case DeclarationStatement():
        final newWire = resolveType(
            statement.type,
            // Inputs shouldn't be named here as they generate another wire and we want the original to be transparent
            statement.varClass == VarClass.input ? null : statement.name);
        if (newWire != null) {
          switch (statement.varClass) {
            case VarClass.input:
              if (statement.value != null) {
                errors.add(InputWithValue(statement));
              }

              final name = Naming.chooseName(statement.name, null);
              if (tryInput(name) != null) {
                errors.add(DuplicateInput(statement));
              } else {
                _modScope[statement.name] = newWire.makeInput(this, name);
                io[statement.name] = newWire;
              }
            case VarClass.output:
              if (tryOutput(newWire.name!) != null) {
                errors.add(DuplicateOutput(statement));
              } else {
                final output = newWire.makeOutput(this);
                _modScope[statement.name] = output;
                if (statement.value != null) {
                  final value =
                      _resolveBasicExpression(_modScope, statement.value!);
                  attemptAssign(output, value, statement);
                }

                io[statement.name] = output;
              }
            case VarClass.logic:
              if (_modScope.containsKey(statement.name)) {
                errors.add(DuplicateLogic(statement));
              } else {
                if (statement.value != null) {
                  final value =
                      _resolveBasicExpression(_modScope, statement.value!);
                  attemptAssign(newWire, value, statement);
                }
                _modScope[statement.name] = newWire;
              }
          }
        }

      case LogicStatement():
        switch (statement.type) {
          case LogicType.staticAssign:
            // TODO: We could support block assignments
            if (statement.exp is! AssignmentExpression) {
              errors.add(NonAssignmentExpression(statement.exp));
            } else {
              final exp = statement.exp as AssignmentExpression;
              final target = _getLogicFromScope(_modScope, exp.target);
              final value = _resolveBasicExpression(_modScope, exp.value);
              if (target != null) {
                attemptAssign(target, value, statement);
              }
            }
          case LogicType.comb || LogicType.sequential:
            final assignments =
                _computeConditionalAssignments(_modScope, statement.exp, null);
            if (statement.type == LogicType.comb) {
              Combinational([assignments]);
            } else {
              assert(statement.type == LogicType.sequential); // Unreachable
              if (statement.clock != null) {
                final clock = _getLogicFromScope(_modScope, statement.clock!);
                if (clock != null) {
                  if (clock is Clock) {
                    Sequential(clock.logic, [assignments]);
                  } else {
                    errors.add(IncorrectType(
                        statement.clock!, "clock", clock.typeString()));
                  }
                }
              } else {
                errors.add(SequentialMissingClock(statement));
              }
            }
        }

      case ModuleInstantiationStatement():
        final toInstantiate = fileScope[statement.moduleName];
        if (toInstantiate == null) {
          errors.add(UnknownModule(statement));
        } else {
          // TODO: The fileScope should be attatched to toInstantiate in case it was in a diffirent file
          final (instantiateErrors, mod) =
              _instantiateModule(toInstantiate, {}, fileScope);
          errors.addAll(instantiateErrors);
          if (instantiateErrors.isEmpty) {
            _modScope[statement.name] = InstantiatedModuleVar(mod, statement);
          }
        }

      case ExpressionStatement():
        errors.add(TopLevelExpression(statement));
    }
  }

  Conditional _computeConditionalAssignments(
      ModuleScope logicScope, Expression exp, HardwareVar? ret) {
    switch (exp) {
      case AssignmentExpression():
        final target = _getLogicFromScope(logicScope, exp.target);
        if (target == null) {
          // Still evaluate the expression to catch errors
          return _computeConditionalAssignments(
              logicScope, exp.value, Invalid());
        } else if (target.logic.srcConnection != null) {
          errors.add(MultiAssignment(exp));
          return ConditionalGroup([]);
        }

        // We recurse to support complex expressions like if&case returning a value
        return _computeConditionalAssignments(logicScope, exp.value, target);
      case BlockExpression():
        var assignments = <Conditional>[];
        for (var statement in exp.statements) {
          switch (statement) {
            case ExpressionStatement():
              assignments.add(_computeConditionalAssignments(
                  logicScope, statement.expression, null));
            case LogicStatement():
              errors.add(NestedLogicBlock(statement));
            case ModuleInstantiationStatement():
              throw "Module instantiation not yet supported in a block";
            case DeclarationStatement():
              throw "Declaration statements not yet supported in a block";
          }
        }
        if (exp.returnExpression != null) {
          assignments.add(_computeConditionalAssignments(
              logicScope, exp.returnExpression!, ret));
        }
        return ConditionalGroup(assignments);
      case IfExpression():
        final condition = Bits(1);
        final conditionVal = _resolveBasicExpression(logicScope, exp.condition);

        if (!condition.assignFrom(conditionVal)) {
          errors.add(IncorrectType(
              exp.condition, "bits{1}", conditionVal.typeString()));
        }
        return If(condition.logic,
            then: [
              _computeConditionalAssignments(logicScope, exp.trueBranch, ret)
            ],
            orElse: exp.falseBranch != null
                ? [
                    _computeConditionalAssignments(
                        logicScope, exp.falseBranch!, ret)
                  ]
                : null);
      case CaseExpression():
        var switchExp = _resolveBasicExpression(logicScope, exp.exp);
        if (switchExp is! Bits) {
          // TODO: We should support other types here eventually
          errors.add(IncorrectType(exp.exp, "bits", switchExp.typeString()));
          switchExp = Bits(1);
        }
        final cases = exp.cases
            .map((c) => CaseItem(Const(c.$1, width: switchExp.logic.width),
                [_computeConditionalAssignments(logicScope, c.$2, ret)]))
            .toList();

        return Case(switchExp.logic, cases);
      case _:
        if (ret == null) {
          errors.add(UnexpectedReturn(exp));
          return ConditionalGroup([]);
        } else {
          // Simple expressions can just be resolved to a logic value
          var val = _resolveBasicExpression(logicScope, exp);
          final cAssign = ret.conditionalAssignFrom(val);
          if (cAssign == null) {
            errors.add(IncompatibleAssignment(
                exp, val.typeString(), ret.typeString()));
            return ConditionalGroup([]);
          } else {
            return cAssign;
          }
        }
    }
  }

  HardwareVar _resolveBasicExpression(ModuleScope logicScope, Expression exp) {
    switch (exp) {
      case NumberExpression():
        final logic = Const(exp.value,
            width: (exp.width == -1 ? log2Ceil(exp.value) : exp.width));
        if (log2Ceil(exp.value) > logic.width) {
          errors.add(TruncatedConstant(exp, logic.width));
        }
        return Int.fromLogic(logic);
      case BitStringExpression():
        final logic = Const(LogicValue.ofString(exp.value));
        return Int.fromLogic(logic);
      case IdentifierExpression() ||
            IndexExpression() ||
            FieldAccessExpression():
        return _getLogicFromScope(logicScope, exp) ?? Invalid();
      case CastExpression():
        final value = _resolveBasicExpression(logicScope, exp.exp);
        final desiredType = resolveType(exp.type, "");
        if (desiredType == null) {
          return Invalid();
        } else {
          final casted = value.castTo(desiredType);
          if (casted == null) {
            errors.add(
                InvalidCast(exp, value.typeString(), desiredType.typeString()));
            return Invalid();
          } else {
            return casted;
          }
        }
      case OperatorExpression():
        final op = exp.operator;
        final left = _resolveBasicExpression(logicScope, exp.left);

        // Repeat is special because rhs must be a constant expression
        if (op == Operator.repeat) {
          if (exp.right is! NumberExpression) {
            errors.add(NonConstRepeat(exp.right));
            return Invalid();
          }
          final right = exp.right as NumberExpression;
          if (left is Bits) {
            return left.cloneTypeWithLogic(left.logic.replicate(right.value));
          } else {
            errors.add(UnsupportedOperator(exp, "#*", left.typeString(), null));
            return Invalid();
          }
        }

        final right = _resolveBasicExpression(logicScope, exp.right);
        HardwareVar? opResult =
            left.operation(op, right) ?? right.operation(op, left);

        if (opResult != null) {
          return opResult;
        } else {
          errors.add(UnsupportedOperator(exp, operatorSymbols[exp.operator]!,
              left.typeString(), right.typeString()));
          return Invalid();
        }
      case UnaryOperatorExpression():
        final op = exp.operator;
        final expVal = _resolveBasicExpression(logicScope, exp.exp);
        final opResult = expVal.unaryOperation(op);
        if (opResult != null) {
          return opResult;
        } else {
          errors.add(UnsupportedOperator(
              exp, operatorSymbols[exp.operator]!, expVal.typeString(), null));
          return Invalid();
        }
      case SelectExpression():
        final value = _resolveBasicExpression(logicScope, exp.value);
        if (value is Bits) {
          final toSwizzle = <Logic>[];
          for (final r in exp.selections) {
            if (r.$1 >= value.logic.width) {
              errors.add(SelectOutOfBounds(exp, r.$1, value.logic.width));
              return Invalid();
            } else if (r.$2 != null && r.$2! >= value.logic.width) {
              errors.add(SelectOutOfBounds(exp, r.$2!, value.logic.width));
              return Invalid();
            } else if (r.$2 != null) {
              toSwizzle.add(value.logic.slice(r.$1, r.$2!));
            } else {
              toSwizzle.add(value.logic[r.$1]);
            }
          }

          if (value is Int) {
            return Int.fromLogic(toSwizzle.swizzle());
          } else {
            return Bits.fromLogic(toSwizzle.swizzle());
          }
        } else {
          errors.add(SelectNotSupported(exp, value.typeString()));
          return Invalid();
        }

      case TernaryExpression():
        final condition = Bits(1);
        final conditionVal = _resolveBasicExpression(logicScope, exp.condition);
        final trueValue = _resolveBasicExpression(logicScope, exp.trueValue);
        final falseValue = _resolveBasicExpression(logicScope, exp.falseValue);
        if (!condition.assignFrom(conditionVal)) {
          errors.add(IncorrectType(
              exp.condition, "bits{1}", conditionVal.typeString()));
          return Invalid();
        } else if (trueValue is Invalid || falseValue is Invalid) {
          return Invalid();
        } else if (trueValue.typeString() != falseValue.typeString()) {
          errors.add(DifferentTypeMux(
              exp, trueValue.typeString(), falseValue.typeString()));
          return Invalid();
        } else {
          final muxed = mux(condition.logic, trueValue.logic, falseValue.logic);
          return trueValue.cloneTypeWithLogic(muxed);
        }
      case AssignmentExpression() ||
            IfExpression() ||
            CaseExpression() ||
            BlockExpression():
        errors.add(IllegalComplexExpression(exp));
        return Invalid();
      case InvalidExpression():
        return Invalid();
    }
  }
}
