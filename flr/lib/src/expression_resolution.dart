import 'package:flr/src/error.dart';
import 'package:flr/src/variables.dart';
import 'package:flr/src/util.dart';
import 'package:flr_parser/flr_parser.dart';
import 'package:rohd/rohd.dart';

typedef VariableScope = Map<String, IdentifierTarget>;

Var getVarFromScope(
    List<FlrError> errors, VariableScope scope, Expression exp) {
  final toRet = getFromScope(errors, scope, exp);
  if (toRet is Var) {
    return toRet;
  } else {
    errors.add(UnexpectedNonValue(exp, toRet.toString()));
    return Invalid();
  }
}

HardwareVar getLogicFromScope(
    List<FlrError> errors, VariableScope scope, Expression exp) {
  final toRet = getFromScope(errors, scope, exp);
  if (toRet is HardwareVar) {
    return toRet;
  } else {
    errors.add(UnexpectedNonLogic(exp, toRet.toString()));
    return Invalid();
  }
}

IdentifierTarget getFromScope(
    List<FlrError> errors, VariableScope scope, Expression exp) {
  switch (exp) {
    case IdentifierExpression():
      if (scope.containsKey(exp.value)) {
        return scope[exp.value]!;
      } else {
        errors.add(UnknownIdentifier(exp));
        return Invalid();
      }
    case IndexExpression():
      // TODO: this needs to be getVarFrom scope when we support meta arrays
      final base = getLogicFromScope(errors, scope, exp.base);

      // TODO: support dynamic indexing with meta vars
      // not with logic values though, as that becomes expensive in hardware
      // A function could be used to generate the muxes for that when necessary
      final index = exp.index;
      if (index is! NumberExpression) {
        errors.add(NonConstIndex(exp));
        return Invalid();
      }

      if (base is Invalid) {
        return Invalid();
      } else {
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
      }
    case FieldAccessExpression():
      final base = getFromScope(errors, scope, exp.base);
      // TODO: this would make more sense as a polymorphic class method
      // same might apply to index as well.
      switch (base) {
        case Invalid():
          return Invalid();
        case ModuleInstanceVar():
          final ret = base.module.io[exp.field];
          if (ret == null) {
            errors.add(UnknownPort(exp));
            return Invalid();
          }
          return ret;
        case EnumReferenceVar():
          final val = base.enumNode.values[exp.field];
          if (val == null) {
            errors.add(UnknownEnumValue(exp));
            return Invalid();
          }
          return EnumVal.makeInstance(base, val);
        case StructInstance():
          final field = base.structRef.fields[exp.field];
          if (field == null) {
            errors.add(UnknownField(exp));
            return Invalid();
          }
          final val = base.logic.elements[field.$1];
          return field.$2.cloneTypeWithLogic(val);
        case InterfaceInstance():
          final field = base.fields[exp.field];
          if (field == null) {
            errors.add(UnknownField(exp));
            return Invalid();
          }
          return field.logic;
        default:
          errors.add(FieldAccessNotSupported(exp));
          return Invalid();
      }
    default:
      errors.add(UnexpectedNonIdentifier(exp));
      return Invalid();
  }
}

Var resolveBasicExpression(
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
        return Int.fromLogic(logic);
      } else if (exp.value == 0 || exp.value == 1) {
        // 0 and 1 don't require width specifier to be a hardware value, so we
        // don't immediately know if it's a hardware value or a meta value
        return AmbiguousZeroOrOne(exp.value);
      } else {
        return Nat(exp.value);
      }
    case BitStringExpression():
      final logic = Const(LogicValue.ofString(exp.value));
      return Int.fromLogic(logic);
    case IdentifierExpression() || IndexExpression() || FieldAccessExpression():
      return getVarFromScope(errors, scope, exp);
    case CastExpression():
      final value = resolveBasicExpression(errors, scope, exp.exp);
      final desiredType = resolveType(errors, exp.type, "", scope);
      if (desiredType == null) {
        return Invalid();
      } else {
        final casted = value.castTo(desiredType);
        if (casted == null) {
          errors
              .add(InvalidCast(exp, value.typeString, desiredType.typeString));
          return Invalid();
        } else {
          return casted;
        }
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
          return left.cloneTypeWithLogic(left.logic.replicate(right.value));
        } else {
          errors.add(UnsupportedOperator(exp, "#*", left.typeString, null));
          return Invalid();
        }
      }

      final right = resolveBasicExpression(errors, scope, exp.right);
      Var? opResult = left.operation(op, right) ?? right.operation(op, left);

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

        if (value is Int) {
          return Int.fromLogic(toSwizzle.swizzle());
        } else {
          return Bits.fromLogic(toSwizzle.swizzle());
        }
      } else {
        errors.add(SelectNotSupported(exp, value.typeString));
        return Invalid();
      }

    case TernaryExpression():
      final condition = Bits(1);
      final conditionVal = resolveBasicExpression(errors, scope, exp.condition);
      final trueValue = resolveBasicExpression(errors, scope, exp.trueValue);
      final falseValue = resolveBasicExpression(errors, scope, exp.falseValue);

      if (conditionVal is HardwareVar) {
        if (!condition.assignFrom(conditionVal)) {
          errors.add(
              IncorrectType(exp.condition, "bits{1}", conditionVal.typeString));
          return Invalid();
        } else if (trueValue is Invalid || falseValue is Invalid) {
          return Invalid();
        } else if (trueValue is! HardwareVar) {
          errors.add(UnexpectedNonLogic(exp.trueValue, trueValue.typeString));
          return Invalid();
        } else if (falseValue is! HardwareVar) {
          errors.add(UnexpectedNonLogic(exp.falseValue, falseValue.typeString));
          return Invalid();
        } else if (trueValue.typeString != falseValue.typeString) {
          errors.add(DifferentTypeMux(
              exp, trueValue.typeString, falseValue.typeString));
          return Invalid();
        } else {
          final muxed = mux(condition.logic, trueValue.logic, falseValue.logic);
          return trueValue.cloneTypeWithLogic(muxed);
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
