import 'package:flr/src/error.dart';
import 'package:flr/src/util.dart';
import 'package:flr_parser/flr_parser.dart';
import 'package:rohd/rohd.dart';

(List<FlrError>?, InstantiatedModule) instantiateModule(
    ParsedModule parsedModule, Map<String, int> parameters) {
  var mod = InstantiatedModule._(parsedModule, parameters);
  var errors = mod._flrBuild();
  return (errors == null) ? (null, mod) : (errors, mod);
}

class InstantiatedModule extends Module {
  final _modScope = <String, Logic>{};
  final io = <String, Logic>{};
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
            // Expose inputs so they can be connected by other modules
            io[statement.name] = baseLogic;
            // Inputs shouldn't have a value
            assert(statement.value == null);
            _modScope[statement.name] =
                addInput(statement.name, io[statement.name]!, width: width!);
          case VarClass.output:
            if (width != null) {
              _modScope[statement.name] =
                  addOutput(statement.name, width: width);
            } else {
              _modScope[statement.name] = addOutput(statement.name);
            }
            if (statement.value != null) {
              _modScope[statement.name]! <=
                  _resolveBasicExpression(statement.value!,
                      expectedWidth: width);
            }
            // Expose outputs so they can be connected by other modules
            io[statement.name] = _modScope[statement.name]!;
          case VarClass.logic:
            Logic value;
            if (statement.value != null) {
              value = _resolveBasicExpression(statement.value!,
                  expectedWidth: width);
              baseLogic <= value;
            }
            _modScope[statement.name] = baseLogic;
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
            for (var MapEntry(key: key, value: value) in assignments.entries) {
              _modScope[key]! <= value;
            }
          case LogicType.comb || LogicType.sequential:
            final assignments =
                _computeConditionalAssignments(_modScope, exp, null);
            if (statement.type == LogicType.comb) {
              Combinational([assignments]);
            } else {
              assert(statement.type == LogicType.sequential); // Unreachable
              Sequential(_modScope[statement.clock!]!, [assignments]);
            }
        }

      case ExpressionStatement():
        errors.add(TopLevelExpression(statement));
    }
  }

  Map<String, Logic> _computeExpressionAssignments(
      Map<String, Logic> logicScope, Expression exp,
      {int? returnWidth}) {
    var assignments = <String, Logic>{};
    if (exp is IfExpression) {
      assignments = _parseAssignmentIf(logicScope, exp, null);
    } else if (exp is BlockExpression) {
      for (var (statement, isReturn) in exp.statementsWithReturn()) {
        switch (statement) {
          case ExpressionStatement():
            var subAssignments = _computeExpressionAssignments(
                logicScope, statement.expression,
                returnWidth: isReturn ? returnWidth : null);
            assignments.addAll(subAssignments);
          case LogicStatement():
            errors.add(NestedLogicBlock(statement));
          case DeclarationStatement():
            throw "Declaration statements not yet supported in a block";
        }
      }
    } else if (exp is AssignmentExpression) {
      final expectedWidth = exp.target == "__return"
          ? returnWidth
          : logicScope[exp.target]!.width;
      var subAssignments = _computeExpressionAssignments(logicScope, exp.value,
          returnWidth: expectedWidth);
      final ret = subAssignments["__return"];
      if (ret != null) {
        assignments[exp.target] = ret;
        subAssignments.remove("__return");
      }
      assignments.addAll(subAssignments);
    } else {
      var value = _resolveBasicExpression(exp, expectedWidth: returnWidth);
      assignments["__return"] = value;
    }
    if (returnWidth != null && !assignments.containsKey("__return")) {
      errors.add(MissingReturn(exp));
    } else if (returnWidth == null && assignments.containsKey("__return")) {
      errors.add(UnexpectedReturn(exp));
      assignments.remove("__return");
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
        errors.add(UnassignedWireInBranch(exp));
        trueValue = Logic(width: falseValue!.width);
      }
      if (falseValue == null) {
        errors.add(UnassignedWireInBranch(exp));
        falseValue = Logic(width: trueValue.width);
      }
      // TODO: Should this be limited to a basic expression?
      var value = mux(_resolveBasicExpression(exp.condition, expectedWidth: 1),
          trueValue, falseValue);
      muxedAssignments[key] = value;
    }
    return muxedAssignments;
  }

  Conditional _computeConditionalAssignments(
      Map<String, Logic> logicScope, Expression exp, Logic? ret) {
    switch (exp) {
      case AssignmentExpression():
        final target = logicScope[exp.target]!;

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
        return If(_resolveBasicExpression(exp.condition, expectedWidth: 1),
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
        var switchExp = _resolveBasicExpression(exp.exp);
        final cases = exp.cases
            .map((c) => CaseItem(Const(c.$1, width: switchExp.width),
                [_computeConditionalAssignments(logicScope, c.$2, ret)]))
            .toList();

        return Case(switchExp, cases);
      case _:
        if (ret == null) {
          errors.add(UnexpectedReturn(exp));
          return ConditionalGroup([]);
        } else {
          // Simple expressions can just be resolved to a logic value
          return ret < _resolveBasicExpression(exp, expectedWidth: ret.width);
        }
    }
  }

  Logic _resolveBasicExpression(Expression exp, {int? expectedWidth}) {
    final Logic ret;
    switch (exp) {
      case NumberExpression():
        ret = Const(exp.value,
            width: (exp.width == -1 ? log2Ceil(exp.value) : exp.width));
      case BitStringExpression():
        ret = Const(LogicValue.ofString(exp.value));
      case IdentifierExpression():
        ret = _modScope[exp.value]!;
      case OperatorExpression():
        var left = _resolveBasicExpression(exp.left);
        var right = _resolveBasicExpression(exp.right);
        Logic? checkWidth() {
          if (left.width != right.width) {
            errors.add(OperatorWidthMismatch(exp, left.width, right.width));
            return Logic(width: expectedWidth ?? left.width);
          }
          return null;
        }
        switch (exp.operator) {
          case Operator.plus:
            ret = checkWidth() ?? left + right;
          case Operator.minus:
            ret = checkWidth() ?? left - right;
          case Operator.multiply:
            ret = checkWidth() ?? left * right;
          case Operator.divide:
            ret = checkWidth() ?? left / right;
          case Operator.modulo:
            ret = checkWidth() ?? left % right;
          case Operator.and:
            throw Exception('Boolean and not supported');
          case Operator.or:
            throw Exception('Boolean or not supported');
          case Operator.not:
            throw Exception('Boolean not not supported');
          case Operator.bitNot:
            ret = ~left;
          case Operator.bitAnd:
            ret = checkWidth() ?? left & right;
          case Operator.bitOr:
            ret = checkWidth() ?? left | right;
          case Operator.bitXor:
            ret = checkWidth() ?? left ^ right;
          case Operator.leftShift:
            ret = left << right;
          case Operator.rightShift:
            ret = left >> right;
          case Operator.equal:
            ret = checkWidth() ?? left.eq(right);
          case Operator.notEqual:
            ret = checkWidth() ?? left.neq(right);
          case Operator.lessThan:
            ret = checkWidth() ?? left.lt(right);
          case Operator.lessThanOrEqual:
            ret = checkWidth() ?? left.lte(right);
          case Operator.greaterThan:
            ret = checkWidth() ?? left.gt(right);
          case Operator.greaterThanOrEqual:
            ret = checkWidth() ?? left.gte(right);
          case Operator.cat:
            ret = [left, right].swizzle();
        }
      case SelectExpression():
        final value = _resolveBasicExpression(exp.value);
        final toSwizzle = exp.selections
            .map((r) => r.$2 != null ? value.slice(r.$1, r.$2!) : value[r.$1])
            .toList();
        ret = toSwizzle.swizzle();
      case TernaryExpression():
        final condition =
            _resolveBasicExpression(exp.condition, expectedWidth: 1);
        final trueValue = _resolveBasicExpression(exp.trueValue,
            expectedWidth: expectedWidth);
        final falseValue = _resolveBasicExpression(exp.falseValue,
            expectedWidth: trueValue.width);
        ret = mux(condition, trueValue, falseValue);
      case AssignmentExpression() ||
            IfExpression() ||
            CaseExpression() ||
            BlockExpression():
        errors.add(IllegalComplexExpression(exp));
        ret = Logic();
      case InvalidExpression():
        // We don't need to create an error here as the parser has done that for us
        // Instead we just return something that will keep rohd from throwing an error
        ret = Logic(width: expectedWidth ?? 1);
    }
    if (expectedWidth != null && ret.width != expectedWidth) {
      errors.add(WidthMismatch(exp, expectedWidth, ret.width));
      // So ROHD won't error out and we can continue to find other errors
      return Logic(width: expectedWidth);
    }
    return ret;
  }
}
