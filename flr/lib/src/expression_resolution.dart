import 'package:flr/src/error.dart';
import 'package:flr/src/std/values.dart';
import 'package:flr/src/util.dart';
import 'package:flr_parser/flr_parser.dart';
import 'package:rohd/rohd.dart';

LogicVal? resolveLogicExpression(List<FlrError> errors, VariableScope scope,
    Expression exp, LTVal expectedType) {
  final ret = _resolveBasicExpressionUntyped(errors, scope, exp,
      expectedLogicType: expectedType);
  if (ret is Invalid) {
    return null;
  } else if (ret is LogicVal && ret.logicType == expectedType) {
    return ret;
  } else {
    errors
        .add(IncorrectType(exp, expectedType.logicTypeString, ret.typeString));
    return null;
  }
}

Expected? resolveBasicExpression<Expected extends Val>(
    List<FlrError> errors, VariableScope scope, Expression exp,
    {LTVal? inferHint}) {
  // The infer hint is for union construction which is parsed as a function
  // call, in which the fn var may be an inferred union type.
  // TODO: should we indicate that we are looking for a fn, not the actual type?
  final ret = _resolveBasicExpressionUntyped(errors, scope, exp,
      expectedLogicType: inferHint);
  if (ret is Expected) {
    return ret;
  } else {
    if (ret is! Invalid) {
      // This generally works alright, but might deserve improvement eventually
      var expectedType = Expected.toString().replaceAll(RegExp(r"Val$"), "");
      errors.add(IncorrectType(exp, expectedType, ret.typeString));
    }
    return null;
  }
}

// TODO: Should this be able to return invalid?
// I think returning null would work instead and would make Invalid's mocking of Val unnecessary
// Then invalid would only exist in scopes and struct/interface defs
Val _resolveBasicExpressionUntyped(
    List<FlrError> errors, VariableScope scope, Expression exp,
    {LTVal? expectedLogicType}) {
  switch (exp) {
    case NumberExpression():
      if (exp.width != null) {
        final logic = Const(exp.value,
            width: (exp.width == -1 ? log2Ceil(exp.value) : exp.width));
        if (log2Ceil(exp.value) > logic.width) {
          errors.add(TruncatedConstant(exp, logic.width));
        }
        return LogicIntType(logic.width).instantiateFromLogic(logic);
      } else if (exp.value == 0 || exp.value == 1) {
        // 0 and 1 don't require width specifier to be a hardware value, so we
        // don't immediately know if it's a hardware value or a meta value
        return AmbiguousZeroOrOne(exp.value == 1);
      } else {
        return NatVal(exp.value);
      }
    case BitStringExpression():
      if (RegExp(r"[^01xz]").hasMatch(exp.value)) {
        errors.add(InvalidBitString(exp));
        return Invalid();
      }
      final logic = Const(LogicValue.ofString(exp.value));
      return LogicIntType(logic.width).instantiateFromLogic(logic);
    case IdentifierExpression():
      if (scope.containsKey(exp.value)) {
        return scope[exp.value]!;
      } else {
        errors.add(UnknownIdentifier(exp));
        return Invalid();
      }
    case IndexExpression():
      final base = _resolveBasicExpressionUntyped(errors, scope, exp.base);

      // We don't support dynamic indexing with a logic val as that is
      // expensive. A dynamicIndex function that makes the necessary muxes would
      // be useful though.
      final index = resolveBasicExpression<NatVal>(errors, scope, exp.index);
      if (index == null) {
        return Invalid();
      }

      try {
        return base.index(index.value);
      } on IndexFailureReason catch (reason) {
        switch (reason) {
          case IndexFailureReason.notArray:
            errors.add(IndexNotSupported(exp, base.typeString));
          case IndexFailureReason.outOfBounds:
            errors.add(IndexOutOfBounds(exp, index.value));
        }
        return Invalid();
      }
    case FieldAccessExpression():
      final Val base;
      if (exp.base != null) {
        base = _resolveBasicExpressionUntyped(errors, scope, exp.base!);
      } else {
        if (expectedLogicType == null ||
            (expectedLogicType is! LogicEnumValType &&
                expectedLogicType is! LogicUnionType)) {
          errors.add(CannotInferEnum(exp));
          return Invalid();
        } else {
          base = expectedLogicType;
        }
      }
      final ret = base.getField(exp.field);
      if (ret != null) {
        return ret;
      } else {
        errors.add(UnknownField(exp, base.typeString));
        return Invalid();
      }
    case FunctionCallExpression():
      final fn = resolveBasicExpression<FnVal>(errors, scope, exp.fn,
          inferHint: expectedLogicType);
      if (fn == null) {
        return Invalid();
      }
      final args = exp.args
          .map((e) => _resolveBasicExpressionUntyped(errors, scope, e))
          .toList();
      if (args.any((e) => e is Invalid)) {
        return Invalid();
      }
      try {
        return fn.call(errors, args, exp) ?? Invalid();
      } on List<ArgumentInvariantFailure> catch (argErrors) {
        // Attach the invariant errors to the call site expression
        errors.addAll(
            argErrors.map((e) => ArgumentInvariantError(exp.args[e.i], e.msg)));
        return Invalid();
      }
    case StructInstantiationExpression():
      final LogicStructType? struct;
      if (exp.struct != null) {
        struct =
            resolveBasicExpression<LogicStructType>(errors, scope, exp.struct!);
      } else {
        if (expectedLogicType == null ||
            expectedLogicType is! LogicStructType) {
          errors.add(CannotInferStruct(exp));
          return Invalid();
        } else {
          struct = expectedLogicType;
        }
      }
      if (struct == null) {
        return Invalid();
      }
      final fields = <(String, LogicVal)>[];
      for (final (fieldName, valueExp) in exp.fields) {
        final field = struct.fields[fieldName.value];
        if (field == null) {
          errors.add(UnknownField.staticInstantiation(
              fieldName, struct.logicTypeString));
          return Invalid();
        }
        // If no value is provided, we use the field name as the value
        final value =
            resolveLogicExpression(errors, scope, valueExp ?? fieldName, field);
        if (value != null) {
          fields.add((fieldName.value, value));
        }
      }
      final ret = struct.instantiate(null);
      for (final (name, value) in fields) {
        ret.fields[name]!.logic <= value.logic;
      }
      return ret;
    case OperatorExpression():
      final op = exp.operator;
      final left = _resolveBasicExpressionUntyped(errors, scope, exp.left);
      final right = _resolveBasicExpressionUntyped(errors, scope, exp.right);
      Val? opResult = left.operation(op, right);

      if (opResult != null) {
        return opResult;
      } else {
        errors.add(UnsupportedOperator(exp, operatorSymbols[exp.operator]!,
            left.typeString, right.typeString));
        return Invalid();
      }
    case UnaryOperatorExpression():
      final op = exp.operator;
      final expVal = _resolveBasicExpressionUntyped(errors, scope, exp.exp);
      final opResult = expVal.unaryOperation(op);
      if (opResult != null) {
        return opResult;
      } else {
        errors.add(UnsupportedOperator(
            exp, operatorSymbols[exp.operator]!, expVal.typeString, null));
        return Invalid();
      }
    case SelectExpression():
      final value = _resolveBasicExpressionUntyped(errors, scope, exp.value);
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

        final swizzled = toSwizzle.swizzle();
        if (swizzled.width > 1 && value is Int) {
          return LogicIntType(swizzled.width).instantiateFromLogic(swizzled);
        } else {
          return LogicBitsType(swizzled.width).instantiateFromLogic(swizzled);
        }
      } else {
        errors.add(SelectNotSupported(exp, value.typeString));
        return Invalid();
      }

    // TODO: meta ternaries?
    case TernaryExpression():
      final condition = resolveLogicExpression(
          errors, scope, exp.condition, LogicBitsType(1));
      final trueValue =
          resolveBasicExpression<LogicVal>(errors, scope, exp.trueValue);
      final falseValue =
          resolveBasicExpression<LogicVal>(errors, scope, exp.falseValue);

      if (condition == null || trueValue == null || falseValue == null) {
        return Invalid();
      } else if (!trueValue.isTypeEquivalent(falseValue)) {
        // TODO: How to handle type heirarchy here?
        // If true is Bits and false is Int, this will error
        // This means number literals may need to be casted to bits manually
        errors.add(IncorrectType(
            exp.falseValue, trueValue.typeString, falseValue.typeString));
        return Invalid();
      } else {
        final muxed = mux(condition.logic, trueValue.logic, falseValue.logic);
        return trueValue.logicType.instantiateFromLogic(muxed);
      }
    case AssignmentExpression() ||
          IfExpression() ||
          CaseExpression() ||
          BlockExpression() ||
          MatchExpression():
      errors.add(IllegalComplexExpression(exp));
      return Invalid();
    case InvalidExpression():
      return Invalid();
  }
}
