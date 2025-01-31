import 'package:fixed_z3/z3.dart';
import 'package:neo/src/sym/entity.dart';
import 'package:neo_parser/neo_parser.dart';

typedef FileScope = Map<String, Entity?>;

LogicValEntity? resolveLogicExpression(
    /* List<NeoError> errors,  */ Scope scope,
    Expression exp,
    LogicTypeEntity expectedLogicType) {
  return resolveBasicExpression<LogicValEntity>(scope, exp,
      expectedLogicType: expectedLogicType);
}

Expected? resolveBasicExpression<Expected extends Entity>(
    Scope scope, Expression exp,
    {LogicTypeEntity? expectedLogicType}) {
  final ret = _resolveBasicExpressionUntyped(scope, exp);
  if (ret is Expected &&
      (ret != LogicValEntity ||
          expectedLogicType == null ||
          (ret as LogicValEntity).logicType == expectedLogicType)) {
    return ret;
  } else {
    throw UnimplementedError();
    // if (ret != null) {
    //   var expected = expectedType?.typeString ??
    //       // This generally works alright, but might deserve improvement eventually
    //       Expected.toString().replaceAll(RegExp(r"Val$"), "");
    //   errors.add(IncorrectType(exp, expected, ret.typeString));
    // }
    // return null;
  }
}

Entity? _resolveBasicExpressionUntyped(Scope scope, Expression exp) {
  switch (exp) {
    case NumberExpression():
      final num = IntNumeral.from(exp.value);
      return NatEntity(num);
    case IdentifierExpression():
      if (scope.containsKey(exp.value)) {
        return scope[exp.value];
      } else {
        throw UnimplementedError();
        // errors.add(UnknownIdentifier(exp));
        // return null;
      }
    case FunctionCallExpression():
      final fn = resolveBasicExpression<FunctionEntity>(scope, exp.fn);
      final args = exp.args
          .map((arg) =>
              resolveBasicExpression(scope, arg) ??
              (throw UnimplementedError()))
          .toList();
      return fn?.call(args);
    case OperatorExpression():
      final left = resolveBasicExpression(scope, exp.left);
      final right = resolveBasicExpression(scope, exp.right);
      if (left is NatEntity && right is NatEntity) {
        switch (exp.operator) {
          case Operator.plus:
            final addResult = left.z3Expr + right.z3Expr;
            return NatEntity(addResult);
          default:
            throw UnimplementedError();
        }
      } else {
        throw UnimplementedError();
      }
    default:
      throw UnimplementedError();
  }
}
