import 'package:flr/src/util.dart';
import 'package:flr_parser/flr_parser.dart';
import 'package:rohd/rohd.dart';

class InstantiatedModule extends Module {
  final modScope = <String, Logic>{};
  final Map<String, Logic> _inputs;
  final bool autoInputs;

  InstantiatedModule(ParsedModule parsedModule, parameters, this._inputs,
      {this.autoInputs = false})
      : super(name: parsedModule.name) {
    for (var statement in parsedModule.statements) {
      _resolveTopLevelStatement(statement);
    }
  }

  void _resolveTopLevelStatement(Statement statement) {
    switch (statement) {
      case DeclarationStatement():
        var width = statement.type.width;
        final Logic baseLogic;
        if (width != null) {
          baseLogic = Logic(name: statement.name, width: width);
        } else {
          baseLogic = Logic(name: statement.name);
        }
        switch (statement.varClass) {
          case VarClass.input:
            if (!_inputs.containsKey(statement.name)) {
              if (autoInputs) {
                _inputs[statement.name] = baseLogic;
              } else {
                throw "Input ${statement.name} not found";
              }
            }
            // Inputs shouldn't have a value
            assert(statement.value == null);
            assert(width == _inputs[statement.name]!.width);
            modScope[statement.name] = addInput(
                statement.name, _inputs[statement.name]!,
                width: width!);
          case VarClass.output:
            if (width != null) {
              modScope[statement.name] =
                  addOutput(statement.name, width: width);
            } else {
              modScope[statement.name] = addOutput(statement.name);
            }
            if (statement.value != null) {
              modScope[statement.name]! <=
                  _resolveBasicExpression(statement.value!);
            }
          case VarClass.logic:
            Logic value;
            if (statement.value != null) {
              value = _resolveBasicExpression(statement.value!);
              baseLogic <= value;
            }
            modScope[statement.name] = baseLogic;
        }

      case LogicStatement():
        final Expression exp;
        if (statement.exp is BlockExpression) {
          exp = statement.exp;
        } else {
          // Treat the expression as a statement to ignore the return value
          exp = BlockExpression([ExpressionStatement(statement.exp)], null);
        }
        switch (statement.type) {
          case LogicType.assign:
            var assignments = _computeExpressionAssignments(modScope, exp);
            for (var MapEntry(key: key, value: value) in assignments.entries) {
              if (key == "__return") {
                throw "Assignment returned an unexpected value";
              } else {
                modScope[key]! <= value;
              }
            }
          case LogicType.comb || LogicType.sequential:
            final assignments =
                _computeConditionalAssignments(modScope, exp, null);
            if (statement.type == LogicType.comb) {
              Combinational(assignments);
            } else {
              Sequential(modScope[statement.clock!]!, assignments);
            }
        }

      case ExpressionStatement():
        throw "Expression statements not supported in the top-level";
    }
  }

  Map<String, Logic> _computeExpressionAssignments(
      Map<String, Logic> logicScope, Expression exp) {
    var assignments = <String, Logic>{};
    if (exp is IfExpression) {
      assignments = _parseAssignmentIf(logicScope, exp, null);
    } else if (exp is BlockExpression) {
      for (var statement in exp.statementsWithReturn()) {
        switch (statement) {
          case ExpressionStatement():
            var subAssignments =
                _computeExpressionAssignments(logicScope, statement.expression);
            assignments.addAll(subAssignments);
          case LogicStatement():
            throw "Logic blocks can't be nested";
          case DeclarationStatement():
            throw "Declaration statements not supported";
        }
      }
    } else if (exp is AssignmentExpression) {
      var subAssignments = _computeExpressionAssignments(logicScope, exp.value);
      final ret = subAssignments["__return"];
      if (ret != null) {
        assignments[exp.target] = ret;
        subAssignments.remove("__return");
      }
      assignments.addAll(subAssignments);
    } else {
      var value = _resolveBasicExpression(exp);
      assignments["__return"] = value;
    }
    return assignments;
  }

  Map<String, Logic> _parseAssignmentIf(
      Map<String, Logic> logicScope, IfExpression exp, Logic? ret) {
    var trueAssignments =
        _computeExpressionAssignments(logicScope, exp.trueBranch);
    var falseAssignments = exp.falseBranch != null
        ? _computeExpressionAssignments(logicScope, exp.falseBranch!)
        : {};

    // Compile a list of all the assignments made in both branches
    var pairedAssignments = <String, (Logic?, Logic?)>{};

    for (var key in trueAssignments.keys) {
      pairedAssignments[key] = (trueAssignments[key], falseAssignments[key]);
      falseAssignments.remove(key);
    }
    for (var key in falseAssignments.keys) {
      pairedAssignments[key] = (null, falseAssignments[key]);
    }

    var muxedAssignments = <String, Logic>{};
    // Create a mux for each assignment
    for (var MapEntry(key: key, value: (trueValue, falseValue))
        in pairedAssignments.entries) {
      if (trueValue == null) {
        print("Warning: $key is not assigned in true branch");
        trueValue = Logic();
      }
      if (falseValue == null) {
        print("Warning: $key is not assigned in false branch");
        falseValue = Logic();
      }
      // TODO: Should this be limited to a basic expression?
      var value =
          mux(_resolveBasicExpression(exp.condition), trueValue, falseValue);
      muxedAssignments[key] = value;
    }
    return muxedAssignments;
  }

  List<Conditional> _computeConditionalAssignments(
      Map<String, Logic> logicScope, Expression exp, Logic? ret) {
    List<Conditional> assignments = [];
    for (var statement in exp.blockify().statementsWithReturn()) {
      switch (statement) {
        case ExpressionStatement():
          switch (statement.expression.runtimeType) {
            case AssignmentExpression:
              var expression = statement.expression as AssignmentExpression;
              final target = expression.target == "__return"
                  ? ret!
                  : logicScope[expression.target]!;

              // Complicated expressions require recursion
              switch (expression.value.runtimeType) {
                case BlockExpression:
                  assignments.addAll(_computeConditionalAssignments(
                      logicScope, expression.value, target));
                case IfExpression:
                  var ifExp = expression.value as IfExpression;
                  assignments.add(If(_resolveBasicExpression(ifExp.condition),
                      then: _computeConditionalAssignments(
                          logicScope, ifExp.trueBranch, target),
                      orElse: ifExp.falseBranch != null
                          ? _computeConditionalAssignments(
                              logicScope, ifExp.falseBranch!, target)
                          : null));
                case CaseExpression:
                  final exp = expression.value as CaseExpression;
                  final cases = exp.cases
                      .map((c) => CaseItem(
                          Const(c.$1),
                          _computeConditionalAssignments(
                              logicScope, c.$2, target)))
                      .toList();

                  assignments
                      .add(Case(_resolveBasicExpression(exp.exp), cases));
                case _:
                  // Simple expressions can just be resolved to a logic value
                  assignments
                      .add(target < _resolveBasicExpression(expression.value));
              }
            case BlockExpression:
              assignments.addAll(_computeConditionalAssignments(
                  logicScope, statement.expression, ret));
            case _:
              throw "Only assignment expressions and if statements supported in a conditional block";
          }
        case LogicStatement():
          throw "Logic blocks can't be nested";
        case DeclarationStatement():
          throw "Declaration statements not yet supported";
      }
    }
    return assignments;
  }

  Logic _resolveBasicExpression(Expression exp) {
    switch (exp) {
      case NumberExpression():
        return Const(exp.value,
            width: (exp.width == -1 ? log2Ceil(exp.value) : exp.width));
      case BitStringExpression():
        return Const(LogicValue.ofString(exp.value));
      case IdentifierExpression():
        return modScope[exp.value]!;
      case OperatorExpression():
        // TODO: Should this be limited to a basic expression?
        var left = _resolveBasicExpression(exp.left);
        var right = _resolveBasicExpression(exp.right);
        switch (exp.operator) {
          case Operator.plus:
            return left + right;
          case Operator.minus:
            return left - right;
          case Operator.multiply:
            return left * right;
          case Operator.divide:
            return left / right;
          case Operator.modulo:
            return left % right;
          case Operator.bitAnd:
            return left & right;
          case Operator.bitOr:
            return left | right;
          case Operator.bitXor:
            return left ^ right;
          case Operator.leftShift:
            return left << right;
          case Operator.rightShift:
            return left >> right;
          case Operator.equal:
            return left.eq(right);
          case Operator.notEqual:
            return left.neq(right);
          case Operator.lessThan:
            return left.lt(right);
          case Operator.lessThanOrEqual:
            return left.lte(right);
          case Operator.greaterThan:
            return left.gt(right);
          case Operator.greaterThanOrEqual:
            return left.gte(right);
          default:
            throw Exception('Unknown operator ${exp.operator}');
        }
      case SelectExpression():
        final value = _resolveBasicExpression(exp.value);
        final toSwizzle = exp.selections
            .map((r) => r.$2 != null ? value.slice(r.$1, r.$2!) : value[r.$1])
            .toList();
        return toSwizzle.swizzle();
      case AssignmentExpression():
        throw Exception('Assignment expressions not supported');
      case BlockExpression():
        throw Exception('Block expressions not supported');
      case IfExpression():
        throw Exception('If expressions not supported');
      case CaseExpression():
        throw Exception('Case expressions not supported');
    }
  }
}
