import 'package:neo/src/sym/init_solver.dart';
import 'package:neo/src/sym/types.dart';
import 'package:fixed_z3/z3.dart';

typedef Scope = Map<String, Entity?>;

sealed class Entity {
  MetaType get type;
  AST get z3Ast;

  String get typeString => type.typeString;
}

class FunctionEntity extends Entity {
  final String name;
  @override
  final FnType type;
  final FuncDecl fn;
  @override
  get z3Ast => fn;

  FunctionEntity(this.name, this.type, this.fn);

  // TODO: Type check args
  Entity? call(List<Entity> args) =>
      type.returnType.instantiate(fn.call(args.map((e) => e.z3Ast)));
}

class NatEntity extends Entity {
  final Expr z3Expr;
  @override
  get z3Ast => z3Expr;
  @override
  final MetaType type = NatType();

  NatEntity(this.z3Expr);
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
    throw UnimplementedError();
  }

  LogicTypeEntity(this.logicType);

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

  LogicValEntity.assignable(this.logicType, String this.name) {
    z3Expr = ConstVar(Sym(name!), neoContext.logicValDt.sort);
    neoContext.s
        .add(z3Expr.eq(neoContext.logicValDt.constructors[0].constructor.call([
      logicType.logicType,
      trueExpr,
      ConstVar(Sym('__${name}_assigned'), BoolSort()),
    ])));
  }

  LogicValEntity.unassignable(this.logicType, this.name) {
    z3Expr = ConstVar(Sym(name!), neoContext.logicValDt.sort);
    neoContext.s
        .add(z3Expr.eq(neoContext.logicValDt.constructors[0].constructor.call([
      logicType.logicType,
      falseExpr,
      falseExpr,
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
