import 'package:fixed_z3/z3.dart';
import 'package:neo/src/sym/entity.dart';
import 'package:neo/src/sym/error.dart';
import 'package:neo/src/sym/init_solver.dart';
import 'package:neo/src/sym/types.dart';
import 'package:neo/src/sym/validators/validator.dart';
import 'package:neo_parser/neo_parser.dart';
import 'package:collection/collection.dart';

typedef FileScope = Map<String, Entity?>;

Expected? resolveBasicExpression<Expected extends Entity>(
    List<NeoSymError> errors, Scope scope, Expression exp, String? targetName,
    {LogicTypeEntity? logicTypeHint}) {
  // TODO: Do we want to pass the type hint through somehow?
  final ret = _resolveBasicExpressionUntyped(
      errors, scope, exp, targetName, null,
      logicTypeHint: logicTypeHint);
  if (ret is Expected) {
    return ret;
  } else {
    if (ret != null) {
      final expectedTypeString = getGenericTypeName<Expected>();
      errors.add(IncorrectMetaType(exp, expectedTypeString, ret.typeString));
    }
    return null;
  }
}

Entity? resolveBasicExpressionDynType(List<NeoSymError> errors, Scope scope,
    Expression exp, String? targetName, MetaType expectedType,
    {LogicTypeEntity? logicTypeHint}) {
  final ret = _resolveBasicExpressionUntyped(
      errors, scope, exp, targetName, expectedType,
      logicTypeHint: logicTypeHint);
  if (ret == null || ret.type == expectedType) {
    return ret;
  } else {
    errors.add(IncorrectMetaType(exp, expectedType.typeString, ret.typeString));
    return null;
  }
}

LogicValEntity? resolveLogicExpression(List<NeoSymError> errors, Scope scope,
    Expression exp, String? targetName, LogicTypeEntity? expected) {
  final ret = resolveBasicExpressionDynType(
      errors, scope, exp, targetName, LogicValType(),
      logicTypeHint: expected) as LogicValEntity?;
  if (ret == null) {
    return null;
  }
  if (expected == null ||
      checkLogictypeMatch(errors, expected, ret.logicType, exp)) {
    return ret;
  } else {
    return null;
  }
}

Entity? _resolveBasicExpressionUntyped(List<NeoSymError> errors, Scope scope,
    Expression exp, String? targetName, MetaType? typeHint,
    {LogicTypeEntity? logicTypeHint}) {
  switch (exp) {
    case NumberExpression():
      if (exp.width != null) {
        final width =
            resolveBasicExpression<NatEntity>(errors, scope, exp.width!, null);
        if (width == null) {
          return null;
        }
        final literalWidth = IntNumeral.from(exp.value.bitLength);
        if (!neoContext.exprValidity((literalWidth as Expr) <= width.z3Expr)) {
          errors.add(PossibleTruncatedConstant(exp));
        }
        return LogicIntTypeEntity(null, width.z3Expr)
            .instantiateUnnamed(exp, null);
      } else if (exp.value == 0 || exp.value == 1) {
        // 0 and 1 don't require width specifier to be a hardware value, so we
        // need to infer the type.
        if (typeHint is LogicValType) {
          return LogicBitsTypeEntity(null, IntNumeral.from(1))
              .instantiateUnnamed(exp, null);
        } else {
          // We default to a nat since the user can always force the type to be a bit
          return NatEntity(exp, IntNumeral.from(exp.value));
        }
      } else {
        return NatEntity(exp, IntNumeral.from(exp.value));
      }
    case IdentifierExpression():
      if (scope.containsKey(exp.value)) {
        return scope[exp.value];
      } else {
        errors.add(UnknownIdentifier(exp));
        return null;
      }
    case FunctionCallExpression():
      final fnExp = exp.fn;
      final FunctionEntity? fn;
      if (fnExp is FieldAccessExpression && fnExp.base == null) {
        // Inferring union variants
        if (logicTypeHint is LogicUnionTypeEntity) {
          fn = logicTypeHint.getField(fnExp);
          if (fn == null) {
            errors.add(UnknownField(fnExp, logicTypeHint.logicTypeString()));
            return null;
          }
        } else {
          errors.add(CannotInfer(exp, "Union"));
          fn = null;
        }
      } else {
        fn =
            resolveBasicExpression<FunctionEntity>(errors, scope, exp.fn, null);
      }
      if (fn == null) {
        return null;
      }
      final restType = fn.type.restType;
      // TODO: I think this will crash if not enough args are provided
      final args = exp.args
          .slice(0, fn.type.args.length)
          .mapIndexed((i, e) => resolveBasicExpressionDynType(
              errors, scope, e, null, fn!.type.args[i]))
          .toList();
      final Iterable<Entity?> restArgs = restType == null
          ? Iterable.empty()
          : exp.args.slice(fn.type.args.length).mapIndexed((i, e) =>
              resolveBasicExpressionDynType(errors, scope, e, null, restType));
      // TODO: It may make more sense to have restArgs be a separate argument
      args.addAll(restArgs);
      // TODO: this counting can be wrong with restTypes
      final validArgCount =
          (restType != null && args.length >= fn.type.args.length) ||
              (args.length == fn.type.args.length);
      if (!validArgCount) {
        errors.add(
            ArgumentCountMistmatch(exp, fn.type.args.length, exp.args.length));
        return null;
      }
      if (args.contains(null)) {
        return null;
      }
      try {
        return fn.call(errors, exp, args.nonNulls.toList(), targetName);
      } on List<ArgumentInvariantException> catch (argErrors) {
        // Attach the invariant errors to the call site expression
        errors.addAll(argErrors.map((e) {
          final rootNode = e.i == -1 ? exp : exp.args[e.i];
          return ArgumentInvariantError(rootNode, e.msg);
        }));
        return null;
      }
    case OperatorExpression():
      final left =
          _resolveBasicExpressionUntyped(errors, scope, exp.left, null, null);
      // TODO: do we want to attempt to resolve the type hint for the right side here?
      final right =
          _resolveBasicExpressionUntyped(errors, scope, exp.right, null, null);
      if (left == null || right == null) {
        return null;
      }
      Entity? opResult = left.operation(exp, right);

      if (opResult == null) {
        // TODO: This error message will be bad for logic values
        errors.add(UnsupportedOperator(exp, operatorSymbols[exp.operator]!,
            left.typeString, right.typeString));
      }
      return opResult;
    case UnaryOperatorExpression():
      final expVal =
          _resolveBasicExpressionUntyped(errors, scope, exp.exp, null, null);
      if (expVal == null) {
        return null;
      }
      final opResult = expVal.unaryOperation(exp);
      if (opResult != null) {
        return opResult;
      } else {
        errors.add(UnsupportedOperator(
            exp, operatorSymbols[exp.operator]!, expVal.typeString, null));
        return null;
      }
    case FieldAccessExpression():
      final Entity? base;
      if (exp.base != null) {
        base = _resolveBasicExpressionUntyped(
            errors, scope, exp.base!, null, null);
      } else {
        if (logicTypeHint is LogicEnumTypeEntity) {
          base = logicTypeHint;
        } else {
          errors.add(CannotInfer(exp, "Enum"));
          return null;
        }
      }
      if (base == null) {
        return null;
      }
      // TODO: differentiate invalid field from no field
      final ret = base.getField(exp);
      if (ret != null) {
        return ret;
      } else {
        errors.add(UnknownField(exp, base.typeString));
        return null;
      }
    case SelectExpression():
      final value = resolveBasicExpression<LogicValEntity>(
          errors, scope, exp.value, null);
      if (value == null) {
        return null;
      } else if (value is LogicBitsEntity) {
        if (exp.selections.isEmpty) {
          errors.add(SelectNoSelections(exp));
          return null;
        }
        final widths = <Expr>[];
        for (final r in exp.selections) {
          final start =
              resolveBasicExpression<NatEntity>(errors, scope, r.$1, null);
          if (start == null) {
            return null;
          }
          final NatEntity? end;
          if (r.$2 != null) {
            end = resolveBasicExpression<NatEntity>(errors, scope, r.$2!, null);
            if (end == null) {
              return null;
            }
          } else {
            end = null;
          }
          if (!neoContext.exprValidity(start.z3Expr < value.logicType.width)) {
            errors.add(SelectOutOfBounds(
                exp, start, simplify(value.logicType.width).toString()));
            return null;
          } else if (end != null &&
              !neoContext.exprValidity(end.z3Expr < value.logicType.width)) {
            errors.add(SelectOutOfBounds(
                exp, end, simplify(value.logicType.width).toString()));
            return null;
          } else if (end != null) {
            widths.add(abs(start.z3Expr - end.z3Expr) + 1);
          } else {
            widths.add($(1));
          }
        }
        final width = widths.reduce((a, b) => a + b);

        if (value is LogicIntEntity && neoContext.exprValidity(width > 1)) {
          // Multi-bit selections on an int should return an int
          return LogicIntTypeEntity(null, width)
              .instantiateUnnamed(exp, value.timing);
        } else {
          return LogicBitsTypeEntity(null, width)
              .instantiateUnnamed(exp, value.timing);
        }
      } else {
        errors.add(IncorrectLogicType(
            exp, "Bits(_)", value.logicType.logicTypeString()));
        return null;
      }
    case BitStringExpression():
      if (RegExp(r"[^01xz]").hasMatch(exp.value)) {
        errors.add(InvalidBitString(exp));
        return null;
      }
      return LogicBitsTypeEntity(null, $(exp.value.length))
          .instantiateUnnamed(exp, null);

    case StructInstantiationExpression():
      final LogicStructTypeEntity? struct;
      if (exp.struct != null) {
        struct = resolveBasicExpression<LogicStructTypeEntity>(
            errors, scope, exp.struct!, null);
      } else {
        if (logicTypeHint is LogicStructTypeEntity) {
          struct = logicTypeHint;
        } else {
          errors.add(CannotInfer(exp, "Struct"));
          return null;
        }
      }
      if (struct == null) {
        return null;
      }

      for (final (fieldName, valueExp) in exp.fields) {
        final field = struct.entries[fieldName.value];
        if (field == null || field.isGetter) {
          errors.add(UnknownField.staticInstantiation(
              fieldName, struct.logicTypeString()));
          return null;
        }
        // Just check that the type matches, we don't need the result
        resolveLogicExpression(
            errors, scope, valueExp ?? fieldName, null, field.type);
      }

      final missingFields = <String>[];
      for (final field in struct.entries.entries) {
        if (!field.value.isGetter &&
            !exp.fields.map((e) => e.$1.value).contains(field.key)) {
          missingFields.add(field.key);
        }
      }
      if (missingFields.isNotEmpty) {
        errors.add(StructLiteralMissingFields(exp, missingFields));
        return null;
      }

      final LogicStructEntity ret;
      // TODO: How do we determine/validate timing?
      if (targetName != null) {
        ret = struct.instantiateNamed(exp, null, targetName, false)
            as LogicStructEntity;
      } else {
        ret = struct.instantiateUnnamed(exp, null);
      }
      return ret;
    case IndexExpression():
      final base =
          _resolveBasicExpressionUntyped(errors, scope, exp.base, null, null);
      final index =
          resolveBasicExpression<NatEntity>(errors, scope, exp.index, null);
      if (index == null || base == null) {
        return null;
      }
      if (base is! Indexable) {
        errors.add(IndexNotSupported(exp, base.typeString));
        return null;
      } else {
        final ret = base.index(index, exp);
        if (ret == null) {
          errors.add(IndexOutOfBounds(exp, index));
        }
        return ret;
      }

    case LogicFunctionExpression():
      final validator = LogicFunctionValidator(scope, exp);
      validator.validate();
      errors.addAll(validator.errors);
      return validator.makeInstanceOf();

    default:
      throw UnimplementedError();
  }
}
