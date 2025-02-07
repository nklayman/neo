import 'package:fixed_z3/z3.dart';
import 'package:neo/src/sym/entity.dart';
import 'package:neo/src/sym/error.dart';
import 'package:neo/src/sym/types.dart';
import 'package:neo_parser/neo_parser.dart';
import 'package:collection/collection.dart';

typedef FileScope = Map<String, Entity?>;

Expected? resolveBasicExpression<Expected extends Entity>(
    List<NeoSymError> errors, Scope scope, Expression exp) {
  final ret = _resolveBasicExpressionUntyped(errors, scope, exp);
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
    Expression exp, MetaType expectedType) {
  final ret = _resolveBasicExpressionUntyped(errors, scope, exp);
  if (ret == null || ret.type == expectedType) {
    return ret;
  } else {
    errors.add(IncorrectMetaType(exp, expectedType.typeString, ret.typeString));
    return null;
  }
}

Entity? _resolveBasicExpressionUntyped(
    List<NeoSymError> errors, Scope scope, Expression exp) {
  switch (exp) {
    case NumberExpression():
      final num = IntNumeral.from(exp.value);
      return NatEntity(exp, num);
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
        // // Inferring union variants
        // if (typeHint is LogicValType && typeHint.logicType is LogicUnionType) {
        //   final variant =
        //       (typeHint.logicType as LogicUnionType).variants[fnExp.field];
        //   if (variant == null) {
        //     errors.add(UnknownField(fnExp, typeHint.typeString));
        //     return null;
        //   } else {
        //     fn = UnionVarientVar(
        //         typeHint.logicType as LogicUnionType, variant.$1, variant.$2);
        //   }
        // } else {
        //   errors.add(CannotInfer(exp, "Union"));
        //   fn = null;
        // }
        throw UnimplementedError();
      } else {
        fn = resolveBasicExpression<FunctionEntity>(errors, scope, exp.fn);
      }
      if (fn == null) {
        return null;
      }
      final restType = fn.type.restType;
      // TODO: I think this will crash if not enough args are provided
      final args = exp.args
          .slice(0, fn.type.args.length)
          .mapIndexed((i, e) =>
              resolveBasicExpressionDynType(errors, scope, e, fn!.type.args[i]))
          .toList();
      final Iterable<Entity?> restArgs = restType == null
          ? Iterable.empty()
          : exp.args.slice(fn.type.args.length).mapIndexed((i, e) =>
              resolveBasicExpressionDynType(errors, scope, e, restType));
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
        return fn.call(errors, exp, args.nonNulls.toList());
      } on List<ArgumentInvariantException> catch (argErrors) {
        // Attach the invariant errors to the call site expression
        errors.addAll(
            argErrors.map((e) => ArgumentInvariantError(exp.args[e.i], e.msg)));
        return null;
      }
    case OperatorExpression():
      final left = _resolveBasicExpressionUntyped(errors, scope, exp.left);
      final right = _resolveBasicExpressionUntyped(errors, scope, exp.right);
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
    default:
      throw UnimplementedError();
  }
}
