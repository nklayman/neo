import 'package:flr/src/error.dart';
import 'package:flr/src/hardware_var.dart';
import 'package:flr/src/util.dart';
import 'package:flr_parser/flr_parser.dart';
import 'package:rohd/rohd.dart';

typedef HardwareScope = Map<String, HardwareVar>;

(List<FlrError>?, InstantiatedModule) instantiateModule(
    ParsedModule parsedModule, Map<String, int> parameters) {
  var mod = InstantiatedModule._(parsedModule, parameters);
  var errors = mod._flrBuild();
  return (errors == null) ? (null, mod) : (errors, mod);
}

class InstantiatedModule extends Module {
  final HardwareScope _modScope = {};
  final HardwareScope io = {};
  final ParsedModule parsedModule;
  final errors = <FlrError>[];

  InstantiatedModule._(this.parsedModule, parameters)
      : super(name: parsedModule.name, definitionName: parsedModule.name);

  List<FlrError>? _flrBuild() {
    for (var statement in parsedModule.statements) {
      _resolveTopLevelStatement(statement);
    }
    return errors.isEmpty ? null : errors;
  }

  @override
  Future<void> build() async {
    if (errors.isNotEmpty) {
      throw "Cannot build when module has errors";
    }
    await super.build();
  }

  HardwareVar? _getFromScope(HardwareScope scope, IdentifierExpression name) {
    if (scope.containsKey(name.value)) {
      return scope[name.value];
    } else {
      errors.add(UnknownIdentifier(name));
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

  HardwareVar? resolveType(TypeExpression type, String name) {
    switch (type.name) {
      case "int":
        if (type.width == null) {
          errors.add(MissingWidth(type));
          return null;
        }
        return Int(type.width!, name: name);
      case "bits":
        if (type.width == null) {
          errors.add(MissingWidth(type));
          return null;
        }
        return Bits(type.width!, name: name);
      case "clock":
        return Clock(name: name);
      case _:
        errors.add(UnknownType(type));
        return null;
    }
  }

  void _resolveTopLevelStatement(Statement statement) {
    switch (statement) {
      case DeclarationStatement():
        final newWire = resolveType(statement.type, statement.name);
        if (newWire != null) {
          switch (statement.varClass) {
            case VarClass.input:
              // Expose inputs so they can be connected by other modules
              if (statement.value != null) {
                errors.add(InputWithValue(statement));
              }

              if (tryInput(newWire.name!) != null) {
                errors.add(DuplicateInput(statement));
              } else {
                _modScope[statement.name] = newWire.makeInput(this);
                io[statement.name] = newWire;
              }
            case VarClass.output:
              if (tryOutput(newWire.name!) != null) {
                errors.add(DuplicateOutput(statement));
              } else {
                _modScope[statement.name] = newWire.makeOutput(this);
                if (statement.value != null) {
                  final value =
                      _resolveBasicExpression(_modScope, statement.value!);
                  attemptAssign(newWire, value, statement);
                }
                // Expose outputs so they can be connected by other modules
                io[statement.name] = _modScope[statement.name]!;
              }
            case VarClass.logic:
              if (statement.value != null) {
                final value =
                    _resolveBasicExpression(_modScope, statement.value!);
                attemptAssign(newWire, value, statement);
              }
              _modScope[statement.name] = newWire;
          }
        }

      case LogicStatement():
        final Expression exp;
        if (statement.exp is BlockExpression) {
          exp = statement.exp;
        } else {
          // Treat the expression as a statement to ignore the return value
          exp = BlockExpression(statement.exp.span,
              [ExpressionStatement(statement.exp.span, statement.exp)], null);
        }
        switch (statement.type) {
          case LogicType.staticAssign:
            var assignments = _computeExpressionAssignments(_modScope, exp);
            for (final entry in assignments.entries) {
              final name = entry.key;
              final value = entry.value.$1;
              final references = entry.value.$2;
              final target = _modScope[name];
              if (target == null) {
                for (final ref in references) {
                  errors.add(UnknownIdentifier(ref));
                }
              } else {
                attemptAssign(target, value, statement);
              }
            }
          case LogicType.comb || LogicType.sequential:
            final assignments =
                _computeConditionalAssignments(_modScope, exp, null);
            if (statement.type == LogicType.comb) {
              Combinational([assignments]);
            } else {
              assert(statement.type == LogicType.sequential); // Unreachable
              if (statement.clock != null) {
                final clock = _getFromScope(_modScope, statement.clock!);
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

      case ExpressionStatement():
        errors.add(TopLevelExpression(statement));
    }
  }

  Map<String, (HardwareVar, List<IdentifierExpression>)>
      _computeExpressionAssignments(HardwareScope logicScope, Expression exp,
          {IdentifierExpression? returnTarget}) {
    Map<String, (HardwareVar, List<IdentifierExpression>)> assignments = {};
    if (exp is IfExpression) {
      assignments = _parseAssignmentIf(logicScope, exp, returnTarget);
    } else if (exp is BlockExpression) {
      for (var statement in exp.statements) {
        switch (statement) {
          case ExpressionStatement():
            var subAssignments =
                _computeExpressionAssignments(logicScope, statement.expression);
            assignments.addAll(subAssignments);
          case LogicStatement():
            errors.add(NestedLogicBlock(statement));
          case DeclarationStatement():
            throw "Declaration statements not yet supported in a block";
        }
      }
      if (exp.returnExpression != null) {
        var subAssignments = _computeExpressionAssignments(
            logicScope, exp.returnExpression!,
            returnTarget: returnTarget);
        assignments.addAll(subAssignments);
      }
    } else if (exp is AssignmentExpression) {
      var subAssignments = _computeExpressionAssignments(logicScope, exp.value,
          returnTarget: exp.target);
      final ret = subAssignments["__return"];
      if (ret != null) {
        assignments[exp.target.value] = ret;
        subAssignments.remove("__return");
      }
      assignments.addAll(subAssignments);
    } else {
      var value = _resolveBasicExpression(logicScope, exp);
      assignments["__return"] =
          (value, returnTarget == null ? [] : [returnTarget]);
    }
    if (returnTarget != null && !assignments.containsKey("__return")) {
      errors.add(MissingReturn(exp));
    } else if (returnTarget == null && assignments.containsKey("__return")) {
      errors.add(UnexpectedReturn(exp));
      assignments.remove("__return");
    }
    return assignments;
  }

  Map<String, (HardwareVar, List<IdentifierExpression>)> _parseAssignmentIf(
      HardwareScope logicScope,
      IfExpression exp,
      IdentifierExpression? returnTarget) {
    var trueAssignments =
        _computeExpressionAssignments(logicScope, exp.trueBranch);
    var falseAssignments = exp.falseBranch != null
        ? _computeExpressionAssignments(logicScope, exp.falseBranch!)
        : {};

    // Compile a list of all the assignments made in both branches
    var pairedAssignments = <String,
        (
      (HardwareVar, List<IdentifierExpression>)?,
      (HardwareVar, List<IdentifierExpression>)?
    )>{};

    for (var key in trueAssignments.keys) {
      pairedAssignments[key] = (trueAssignments[key], falseAssignments[key]);
      falseAssignments.remove(key);
    }
    for (var key in falseAssignments.keys) {
      pairedAssignments[key] = (null, falseAssignments[key]);
    }

    var muxedAssignments =
        <String, (HardwareVar, List<IdentifierExpression>)>{};
    // Create a mux for each assignment
    for (var MapEntry(key: key, value: (trueValue, falseValue))
        in pairedAssignments.entries) {
      if (trueValue == null || falseValue == null) {
        errors.add(UnassignedWireInBranch(exp));
      } else {
        final condition = Bits(1);
        final conditionVal = _resolveBasicExpression(logicScope, exp.condition);
        if (!condition.assignFrom(conditionVal)) {
          errors.add(IncorrectType(
              exp.condition, "bits{1}", conditionVal.typeString()));
        } else if (trueValue is Invalid || falseValue is Invalid) {
          // Just skip it
        } else if (trueValue.$1.typeString() != falseValue.$1.typeString()) {
          errors.add(DifferentTypeMux(
              exp, trueValue.$1.typeString(), falseValue.$1.typeString()));
        } else {
          var value =
              mux(condition.logic, trueValue.$1.logic, falseValue.$1.logic);
          muxedAssignments[key] = (
            trueValue.$1.cloneTypeWithLogic(value),
            [...trueValue.$2, ...falseValue.$2]
          );
        }
      }
    }
    return muxedAssignments;
  }

  Conditional _computeConditionalAssignments(
      HardwareScope logicScope, Expression exp, HardwareVar? ret) {
    switch (exp) {
      case AssignmentExpression():
        final target = _getFromScope(logicScope, exp.target);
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
                exp, ret.typeString(), val.typeString()));
            return ConditionalGroup([]);
          } else {
            return cAssign;
          }
        }
    }
  }

  HardwareVar _resolveBasicExpression(
      HardwareScope logicScope, Expression exp) {
    switch (exp) {
      case NumberExpression():
        final logic = Const(exp.value,
            width: (exp.width == -1 ? log2Ceil(exp.value) : exp.width));
        return Int.fromLogic(logic);
      case BitStringExpression():
        final logic = Const(LogicValue.ofString(exp.value));
        return Int.fromLogic(logic);
      case IdentifierExpression():
        return _getFromScope(logicScope, exp) ?? Invalid();
      case OperatorExpression():
        final op = exp.operator;
        final left = _resolveBasicExpression(logicScope, exp.left);
        final right = _resolveBasicExpression(logicScope, exp.right);
        // TODO: Unary operators
        HardwareVar? opResult =
            left.operation(op, right) ?? right.operation(op, left);

        if (opResult != null) {
          return opResult;
        } else {
          errors.add(UnsupportedOperator(exp, operatorSymbols[exp.operator]!,
              left.typeString(), right.typeString()));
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
