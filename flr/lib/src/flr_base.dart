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

      case AssignmentStatement():
        var assignments =
            _computeExpressionAssignments(modScope, statement.value);
        for (var MapEntry(key: key, value: value) in assignments.entries) {
          if (key == "__return") {
            if (statement.target == null) {
              throw "Assignment returned an unexpected value";
            } else {
              modScope[statement.target]! <= value;
            }
          } else {
            modScope[key]! <= value;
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
            var expression = statement.expression;
            if (expression is AssignmentExpression) {
              var subAssignments =
                  _computeExpressionAssignments(logicScope, expression.value);
              final ret = subAssignments["__return"];
              if (ret != null) {
                assignments[expression.target] = ret;
                subAssignments.remove("__return");
              }
              assignments.addAll(subAssignments);
            } else {
              throw "Only assignment expressions supported";
            }
          case AssignmentStatement():
            throw "The assignment keyword is only valid in the top-level";
          case DeclarationStatement():
            throw "Declaration statements not supported";
        }
      }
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

  Logic _resolveBasicExpression(Expression exp) {
    switch (exp) {
      case NumberExpression():
        return Const(exp.value);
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
    }
  }
}
