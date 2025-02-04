import 'package:neo/src/sym/init_solver.dart';
import 'package:neo/src/sym/types.dart';
import 'package:fixed_z3/z3.dart';
import 'package:neo_parser/neo_parser.dart';

typedef Scope = Map<String, Entity?>;

sealed class Entity {
  MetaType get type;
  AST get z3Ast;
  SyntaxNode? rootNode;

  String get typeString => type.typeString;

  Entity(this.rootNode);

  Entity? operation(OperatorExpression exp, Entity other) {
    return null;
  }

  Entity? unaryOperation(Operator op) {
    return null;
  }

  Entity? getField(String name) {
    return null;
  }
}

class ArgumentInvariantException {
  final int i;
  final String msg;
  ArgumentInvariantException(this.i, this.msg);
}

class FunctionEntity extends Entity {
  final String name;
  @override
  final FnType type;
  final FuncDecl fn;
  @override
  get z3Ast => fn;

  FunctionEntity(super.rootNode, this.name, this.type, this.fn);

  // We assume type checking has been done prior to calling this
  Entity? call(SyntaxNode rootNode, List<Entity> args) =>
      type.returnType.instantiate(rootNode, fn.call(args.map((e) => e.z3Ast)));
}

class NatEntity extends Entity {
  final Expr z3Expr;
  @override
  get z3Ast => z3Expr;
  @override
  final MetaType type = NatType();

  NatEntity(super.rootNode, this.z3Expr);

  @override
  NatEntity? operation(OperatorExpression exp, Entity other) {
    if (other is NatEntity) {
      switch (exp.operator) {
        case Operator.plus:
          return NatEntity(exp, z3Expr + other.z3Expr);
        case Operator.minus:
          return NatEntity(exp, z3Expr - other.z3Expr);
        case Operator.multiply:
          return NatEntity(exp, z3Expr * other.z3Expr);
        case Operator.divide:
          return NatEntity(exp, z3Expr / other.z3Expr);
        case Operator.modulo:
          return NatEntity(exp, z3Expr % other.z3Expr);
        case Operator.lessThan:
          return NatEntity(exp, z3Expr < other.z3Expr);
        case Operator.lessThanOrEqual:
          return NatEntity(exp, z3Expr <= other.z3Expr);
        case Operator.greaterThan:
          return NatEntity(exp, z3Expr > other.z3Expr);
        case Operator.greaterThanOrEqual:
          return NatEntity(exp, z3Expr >= other.z3Expr);
        case Operator.equal:
          return NatEntity(exp, z3Expr.eq(other.z3Expr));
        case Operator.notEqual:
          return NatEntity(exp, z3Expr.notEq(other.z3Expr));
        default:
          return null;
      }
    }
    return null;
  }
}

// class ModuleReferenceEntity extends Entity {
//   final List<Entity> parameters;
//   @override
//   final MetaType type = ModuleReferenceType([]);

//   ModuleReferenceEntity(this.parameters);
// }

class LogicTypeEntity extends Entity {
  @override
  final MetaType type = LTType();

  final Expr logicType;
  @override
  get z3Ast => logicType;

  String logicTypeString() {
    // TODO: Make this match language syntax
    return simplify(logicType).toString();
  }

  LogicTypeEntity(super.rootNode, this.logicType);

  bool eq(LogicTypeEntity other) {
    // TODO: Decide if we should do forall parameters or this
    return neoContext.exprValidity(logicType.eq(other.logicType));
    // final s = neoContext.s;
    // s.push();
    // // s.add(forall(parameters, logicType.eq(other.logicType)));
    // // TODO: When can this return null?
    // final ret = !(s.check()!);
    // print(s);
    // s.pop();
    // return ret;
  }
}

class LogicValEntity extends Entity {
  final LogicTypeEntity logicType;
  final String? name;
  @override
  final MetaType type = LogicValType();
  late final Expr z3Expr;
  @override
  get z3Ast => throw UnimplementedError();

  LogicValEntity.named(
      super.rootNode, this.logicType, String this.name, bool assignable) {
    z3Expr = ConstVar(Sym(name!), neoContext.logicValDt.sort);
    neoContext.s
        .add(z3Expr.eq(neoContext.logicValDt.constructors[0].constructor.call([
      logicType.logicType,
      // Assignable:
      assignable ? trueExpr : falseExpr,
      // Assigned:
      assignable ? ConstVar(Sym('__${name}_assigned'), BoolSort()) : falseExpr,
    ])));
  }

  bool assignable() {
    return neoContext.exprValidity(
        neoContext.logicValDt.constructors[0].accessors[1].call([z3Expr]));
  }

  bool isAssigned() {
    return neoContext.exprValidity(
        neoContext.logicValDt.constructors[0].accessors[2].call([z3Expr]));
  }
}
