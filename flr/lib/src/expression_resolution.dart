import 'package:collection/collection.dart';
import 'package:flr/src/error.dart';
import 'package:flr/src/std/meta_types.dart';
import 'package:flr/src/std/values.dart';
import 'package:flr_parser/flr_parser.dart';
import 'package:rohd/rohd.dart';

LogicVal? resolveLogicExpression(List<FlrError> errors, VariableScope scope,
    Expression exp, LTVal expectedType) {
  return resolveBasicExpression<LogicVal>(errors, scope, exp,
      expectedType: LogicValType(expectedType));
}

Expected? resolveBasicExpression<Expected extends Val>(
    List<FlrError> errors, VariableScope scope, Expression exp,
    {MetaType? expectedType}) {
  // The infer hint is for union construction which is parsed as a function
  // call, in which the fn var may be an inferred union type.
  // TODO: should we indicate that we are looking for a fn, not the actual type?
  final ret = _resolveBasicExpressionUntyped(errors, scope, exp,
      typeHint: expectedType);
  if (ret is Expected && (expectedType == null || ret.type == expectedType)) {
    return ret;
  } else {
    if (ret != null) {
      var expected = expectedType?.typeString ??
          // This generally works alright, but might deserve improvement eventually
          Expected.toString().replaceAll(RegExp(r"Val$"), "");
      errors.add(IncorrectType(exp, expected, ret.typeString));
    }
    return null;
  }
}

// This is sepearate from resolveBasicExpression because it's easier to short
// circuit by returning. It isn't used anywhere else
Val? _resolveBasicExpressionUntyped(
    List<FlrError> errors, VariableScope scope, Expression exp,
    {MetaType? typeHint}) {
  switch (exp) {
    case NumberExpression():
      if (exp.width != null) {
        final width = resolveBasicExpression<NatVal>(errors, scope, exp.width!);
        if (width == null) {
          return null;
        }
        final logic = Const(exp.value, width: width.value);
        if (exp.value.bitLength > logic.width) {
          errors.add(TruncatedConstant(exp, logic.width));
        }
        return LogicIntType(logic.width).instantiateFromLogic(logic);
      } else if (exp.value == 0 || exp.value == 1) {
        // 0 and 1 don't require width specifier to be a hardware value, so we
        // need to infer the type.
        if (typeHint is LogicValType) {
          return LogicBitsType(1).instantiateFromLogic(Const(exp.value));
        } else {
          // We default to a nat since the user can always force the type to be a bit
          return NatVal(exp.value);
        }
      } else {
        return NatVal(exp.value);
      }
    case BitStringExpression():
      if (RegExp(r"[^01xz]").hasMatch(exp.value)) {
        errors.add(InvalidBitString(exp));
        return null;
      }
      final logic = Const(LogicValue.ofString(exp.value));
      return LogicIntType(logic.width).instantiateFromLogic(logic);
    case IdentifierExpression():
      if (scope.containsKey(exp.value)) {
        return scope[exp.value];
      } else {
        errors.add(UnknownIdentifier(exp));
        return null;
      }
    case IndexExpression():
      final base = _resolveBasicExpressionUntyped(errors, scope, exp.base);

      // We don't support dynamic indexing with a logic val as that is
      // expensive. A dynamicIndex function that makes the necessary muxes would
      // be useful though.
      final index = resolveBasicExpression<NatVal>(errors, scope, exp.index);
      if (index == null || base == null) {
        return null;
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
        return null;
      }
    case FieldAccessExpression():
      final Val? base;
      if (exp.base != null) {
        base = _resolveBasicExpressionUntyped(errors, scope, exp.base!);
      } else {
        if (typeHint is LogicValType &&
            typeHint.logicType is LogicEnumValType) {
          base = typeHint.logicType!;
        } else {
          errors.add(CannotInfer(exp, "Enum"));
          return null;
        }
      }
      if (base == null) {
        return null;
      }
      final ret = base.getField(exp.field);
      if (ret != null) {
        return ret;
      } else {
        errors.add(UnknownField(exp, base.typeString));
        return null;
      }
    case FunctionCallExpression():
      final fnExp = exp.fn;
      final FnVal? fn;
      if (fnExp is FieldAccessExpression && fnExp.base == null) {
        // Inferring union variants
        if (typeHint is LogicValType && typeHint.logicType is LogicUnionType) {
          final variant =
              (typeHint.logicType as LogicUnionType).variants[fnExp.field];
          if (variant == null) {
            errors.add(UnknownField(fnExp, typeHint.typeString));
            return null;
          } else {
            fn = UnionVarientVar(
                typeHint.logicType as LogicUnionType, variant.$1, variant.$2);
          }
        } else {
          errors.add(CannotInfer(exp, "Union"));
          fn = null;
        }
      } else {
        fn = resolveBasicExpression<FnVal>(errors, scope, exp.fn);
      }
      if (fn == null) {
        return null;
      }
      final args = exp.args
          .mapIndexed((i, e) => resolveBasicExpression(errors, scope, e,
              expectedType: fn!.type.args.elementAtOrNull(i)))
          .toList();
      if (args.length != fn.type.args.length) {
        errors.add(
            ArgumentCountMistmatch(exp, fn.type.args.length, exp.args.length));
        return null;
      }
      if (args.contains(null)) {
        return null;
      }
      try {
        return fn.call(errors, args.nonNulls.toList());
      } on List<ArgumentInvariantFailure> catch (argErrors) {
        // Attach the invariant errors to the call site expression
        errors.addAll(
            argErrors.map((e) => ArgumentInvariantError(exp.args[e.i], e.msg)));
        return null;
      }
    case FunctionExpression():
      final types = typeHint is FnType ? typeHint.args : <MetaType?>[];
      final args = exp.parameters
          .mapIndexed((i, e) => (e, types.elementAtOrNull(i)))
          .toList();
      return UserFnVal(args, typeHint is FnType ? typeHint.returnType : null,
          exp.body, Map.of(scope));

    case StructInstantiationExpression():
      final LogicStructType? struct;
      if (exp.struct != null) {
        struct =
            resolveBasicExpression<LogicStructType>(errors, scope, exp.struct!);
      } else {
        if (typeHint is LogicValType && typeHint.logicType is LogicStructType) {
          struct = typeHint.logicType as LogicStructType;
        } else {
          errors.add(CannotInfer(exp, "Struct"));
          return null;
        }
      }
      if (struct == null) {
        return null;
      }
      final fields = <(String, LogicVal)>[];
      for (final (fieldName, valueExp) in exp.fields) {
        final field = struct.fields[fieldName.value];
        if (field == null) {
          errors.add(UnknownField.staticInstantiation(
              fieldName, struct.logicTypeString));
          return null;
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
    case TupleExpression():
      // Tuples are complicated because they can either be a value or a logic type
      // If functions ever support an arbitrary number of args a tuple function
      // should be used for declaring tuple logic types
      List<LTVal>? expectedLogicTypes;
      bool? isLogic;
      if (typeHint != null) {
        if (typeHint is LogicValType) {
          isLogic = true;
          final lt = typeHint.logicType;
          if (lt is LogicTupleType) {
            expectedLogicTypes = lt.elements;
          } else {
            // TODO: (here and below) should error message indicate more than just "tuple"
            errors.add(IncorrectType(exp, "Tuple", typeHint.typeString));
            return null;
          }
        } else {
          isLogic = false;
          if (typeHint is! LTType) {
            errors.add(IncorrectType(exp, "Tuple", typeHint.typeString));
            return null;
          }
        }
      }
      Iterable<Expression> inputIter = exp.values;
      Val? first;
      // If we don't have a type hint we have to go by the first element
      if (isLogic == null) {
        first = resolveBasicExpression(errors, scope, exp.values.first);
        isLogic = first is LogicVal;
        inputIter = inputIter.skip(1);
      }
      if (isLogic) {
        final values = <LogicVal?>[];
        if (typeHint == null) {
          values.add(first as LogicVal?);
        }
        values.addAll(inputIter.mapIndexed((i, e) => resolveBasicExpression(
            errors, scope, e,
            expectedType:
                LogicValType(expectedLogicTypes?.elementAtOrNull(i)))));
        if (values.contains(null)) {
          return null;
        }
        return Tuple(values.nonNulls.toList());
      } else {
        final elements = <LTVal?>[];
        if (typeHint == null) {
          elements.add(first as LTVal?);
        }
        elements.addAll(inputIter.mapIndexed((i, e) =>
            resolveBasicExpression(errors, scope, e, expectedType: LTType())));
        if (elements.contains(null)) {
          return null;
        }
        return LogicTupleType(elements.nonNulls.toList());
      }
    case OperatorExpression():
      final op = exp.operator;
      final left = _resolveBasicExpressionUntyped(errors, scope, exp.left);
      final right = _resolveBasicExpressionUntyped(errors, scope, exp.right);
      if (left == null || right == null) {
        return null;
      }
      Val? opResult = left.operation(op, right);

      if (opResult != null) {
        return opResult;
      } else {
        errors.add(UnsupportedOperator(exp, operatorSymbols[exp.operator]!,
            left.typeString, right.typeString));
        return null;
      }
    case UnaryOperatorExpression():
      final op = exp.operator;
      final expVal = _resolveBasicExpressionUntyped(errors, scope, exp.exp);
      if (expVal == null) {
        return null;
      }
      final opResult = expVal.unaryOperation(op);
      if (opResult != null) {
        return opResult;
      } else {
        errors.add(UnsupportedOperator(
            exp, operatorSymbols[exp.operator]!, expVal.typeString, null));
        return null;
      }
    case SelectExpression():
      final value = _resolveBasicExpressionUntyped(errors, scope, exp.value);
      if (value == null) {
        return null;
      } else if (value is Bits) {
        final toSwizzle = <Logic>[];
        for (final r in exp.selections) {
          if (r.$1 >= value.logic.width) {
            errors.add(SelectOutOfBounds(exp, r.$1, value.logic.width));
            return null;
          } else if (r.$2 != null && r.$2! >= value.logic.width) {
            errors.add(SelectOutOfBounds(exp, r.$2!, value.logic.width));
            return null;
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
        return null;
      }

    // TODO: meta ternaries?
    case TernaryExpression():
      final condition = resolveLogicExpression(
          errors, scope, exp.condition, LogicBitsType(1));
      final trueValue = resolveBasicExpression<LogicVal>(
          errors, scope, exp.trueValue,
          expectedType: typeHint);
      final falseValue = resolveBasicExpression<LogicVal>(
          errors, scope, exp.falseValue,
          expectedType: typeHint ?? trueValue?.type);

      if (condition == null || trueValue == null || falseValue == null) {
        return null;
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
      return null;
    case InvalidExpression():
      return null;
  }
}
