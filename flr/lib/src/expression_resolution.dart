import 'package:flr/src/error.dart';
import 'package:flr/src/std/meta_types.dart';
import 'package:flr/src/std/values.dart';
import 'package:flr/src/util.dart';
import 'package:flr_parser/flr_parser.dart';
import 'package:rohd/rohd.dart';

Val _getFromScope(List<FlrError> errors, VariableScope scope, Expression exp) {
  switch (exp) {
    case IdentifierExpression():
      if (scope.containsKey(exp.value)) {
        return scope[exp.value]!;
      } else {
        errors.add(UnknownIdentifier(exp));
        return Invalid();
      }
    case IndexExpression():
      final base = _getFromScope(errors, scope, exp.base);

      // We don't support dynamic indexing with a logic val as that is
      // expensive. A dynamicIndex function that makes the necessary muxes would
      // be useful though.
      final index = resolveBasicExpression(errors, scope, exp.index);
      if (index is! NatVal) {
        errors.add(IncorrectType(exp, NatType().toString(), index.typeString));
        return Invalid();
      }

      if (base is Invalid) {
        return Invalid();
      } else {
        try {
          throw "unimplemented";
          // return base.index(index.value);
        } on IndexFailureReason catch (reason) {
          switch (reason) {
            case IndexFailureReason.notArray:
              errors.add(IndexNotSupported(exp, base.typeString));
            case IndexFailureReason.outOfBounds:
              errors.add(IndexOutOfBounds(exp, index.value));
          }
          return Invalid();
        }
      }
    case FieldAccessExpression():
      final base = _getFromScope(errors, scope, exp.base);
      // TODO: this would make more sense as a polymorphic class method, like index
      switch (base) {
        case Invalid():
          return Invalid();
        case ModuleInstanceVal():
          final ret = base.module.io[exp.field];
          if (ret == null) {
            errors.add(UnknownPort(exp));
            return Invalid();
          }
          return ret;
        // case EnumReferenceVar():
        //   final val = base.enumNode.values[exp.field];
        //   if (val == null) {
        //     errors.add(UnknownEnumValue(exp));
        //     return Invalid();
        //   }
        //   return EnumVal.makeInstance(base, val);
        // case StructInstance():
        //   final field = base.structRef.fields[exp.field];
        //   if (field == null) {
        //     errors.add(UnknownField(exp));
        //     return Invalid();
        //   }
        //   final val = base.logic.elements[field.$1];
        //   return field.$2.cloneTypeWithLogic(val);
        // case InterfaceInstance():
        //   final field = base.fields[exp.field];
        //   if (field == null) {
        //     errors.add(UnknownField(exp));
        //     return Invalid();
        //   }
        //   return field.logic;
        default:
          errors.add(FieldAccessNotSupported(exp));
          return Invalid();
      }
    default:
      errors.add(UnexpectedNonIdentifier(exp));
      return Invalid();
  }
}

Val resolveBasicExpression(
    List<FlrError> errors, VariableScope scope, Expression exp,
    {metaOnly = false}) {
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
      final logic = Const(LogicValue.ofString(exp.value));
      return LogicIntType(logic.width).instantiateFromLogic(logic);
    case IdentifierExpression() || IndexExpression() || FieldAccessExpression():
      return _getFromScope(errors, scope, exp);
    case FunctionCallExpression():
      final fn = _getFromScope(errors, scope, exp.fn);
      if (fn is Invalid) {
        return Invalid();
      }
      if (fn is FnVal) {
        final args = exp.args
            .map((e) => resolveBasicExpression(errors, scope, e))
            .toList();
        if (args.any((e) => e is Invalid)) {
          return Invalid();
        }
        return fn.call(errors, args, exp) ?? Invalid();
      } else {
        errors.add(IncorrectType(exp.fn, "Fn", fn.typeString));
        return Invalid();
      }
    case OperatorExpression():
      final op = exp.operator;
      final left = resolveBasicExpression(errors, scope, exp.left);

      // Repeat is special because rhs must be a constant expression
      if (op == Operator.repeat) {
        if (exp.right is! NumberExpression) {
          errors.add(NonConstRepeat(exp.right));
          return Invalid();
        }
        final right = exp.right as NumberExpression;
        if (left is Bits) {
          return LogicBitsType(right.value)
              .instantiateFromLogic(left.logic.replicate(right.value));
        } else {
          errors.add(UnsupportedOperator(exp, "#*", left.typeString, null));
          return Invalid();
        }
      }

      final right = resolveBasicExpression(errors, scope, exp.right);
      Val? opResult = left.operation(op, right) ?? right.operation(op, left);

      if (opResult != null) {
        return opResult;
      } else {
        errors.add(UnsupportedOperator(exp, operatorSymbols[exp.operator]!,
            left.typeString, right.typeString));
        return Invalid();
      }
    case UnaryOperatorExpression():
      final op = exp.operator;
      final expVal = resolveBasicExpression(errors, scope, exp.exp);
      final opResult = expVal.unaryOperation(op);
      if (opResult != null) {
        return opResult;
      } else {
        errors.add(UnsupportedOperator(
            exp, operatorSymbols[exp.operator]!, expVal.typeString, null));
        return Invalid();
      }
    case SelectExpression():
      final value = resolveBasicExpression(errors, scope, exp.value);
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
        if (value is Int) {
          return LogicIntType(swizzled.width).instantiateFromLogic(swizzled);
        } else {
          return LogicBitsType(swizzled.width).instantiateFromLogic(swizzled);
        }
      } else {
        errors.add(SelectNotSupported(exp, value.typeString));
        return Invalid();
      }

    case TernaryExpression():
      final condition = resolveBasicExpression(errors, scope, exp.condition);
      final trueValue = resolveBasicExpression(errors, scope, exp.trueValue);
      final falseValue = resolveBasicExpression(errors, scope, exp.falseValue);

      if (condition is LogicVal) {
        if (condition.logicType != LogicBitsType(1)) {
          errors.add(
              IncorrectType(exp.condition, "Bits(1)", condition.typeString));
          return Invalid();
        } else if (trueValue is Invalid || falseValue is Invalid) {
          return Invalid();
        } else if (trueValue is! LogicVal) {
          errors.add(UnexpectedNonLogic(exp.trueValue, trueValue.typeString));
          return Invalid();
        } else if (falseValue is! LogicVal) {
          errors.add(UnexpectedNonLogic(exp.falseValue, falseValue.typeString));
          return Invalid();
        } else if (!trueValue.isTypeEquivalent(falseValue)) {
          errors.add(IncorrectType(
              exp.falseValue, trueValue.typeString, falseValue.typeString));
          return Invalid();
        } else {
          final muxed = mux(condition.logic, trueValue.logic, falseValue.logic);
          return trueValue.logicType.instantiateFromLogic(muxed);
        }
      } else {
        throw "Meta ternaries not yet supported";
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
