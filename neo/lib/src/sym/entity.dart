import 'dart:math';

import 'package:collection/collection.dart';
import 'package:neo/src/sym/expression_resolution.dart';
import 'package:neo/src/sym/error.dart';
import 'package:neo/src/sym/init_solver.dart';
import 'package:neo/src/sym/timing.dart';
import 'package:neo/src/sym/validators/module.dart';
import 'package:neo/src/sym/types.dart';
import 'package:fixed_z3/z3.dart';
import 'package:neo_parser/neo_parser.dart';

class Scope {
  final Map<String, Entity?> _map;

  Entity? operator [](String key) => _map[key];
  void operator []=(String key, Entity? value) {
    _map[key] = value;
  }

  bool containsKey(String key) => _map.containsKey(key);
  void addAll(Map<String, Entity?> values) => _map.addAll(values);

  Scope() : _map = {} {
    _map.addAll({
      "Bits": NativeFunctionEntity(
          [("width", NatType())],
          LTType(),
          (errors, exp, args, name) =>
              LogicBitsTypeEntity(exp, (args[0] as NatEntity).z3Expr),
          name: "Bits"),
      "Int": NativeFunctionEntity(
          [("width", NatType())],
          LTType(),
          (errors, exp, args, name) =>
              LogicIntTypeEntity(exp, (args[0] as NatEntity).z3Expr),
          name: "Int"),
      "Array": NativeFunctionEntity(
          [("element_type", LTType()), ("length", NatType())],
          LTType(),
          (errors, exp, args, name) => LogicArrayTypeEntity(
              exp, args[0] as LogicTypeEntity, (args[1] as NatEntity).z3Expr),
          name: "Array"),
      "Reg": NativeFunctionEntity([("value", LogicValType())], LogicValType(),
          (errors, exp, args, name) {
        final val = args[0] as LogicValEntity;
        final type = val.logicType;
        final timing = val.timing?.addCycles(IntNumeral.one);

        if (name != null) {
          return type.instantiateNamed(exp, timing, name, false);
        } else {
          return type.instantiateUnnamed(exp, timing);
        }
      }, name: "Reg"),
      "Timing": NativeFunctionEntity([], LogicTimingType(),
          (errors, exp, args, name) {
        return LogicTimingEntity(
            exp,
            SingleCycleTiming(
                TimingTrigger(name ?? "unnamed_trigger"), IntNumeral.zero));
      }, name: "Timing"),
      "clog2": NativeFunctionEntity([("value", NatType())], NatType(),
          (errors, exp, args, name) {
        return (args[0] as NatEntity).clog2(exp, name);
      }, name: "clog2"),
    });
  }

  Scope._from(Scope other) : _map = Map.from(other._map);

  Scope clone() {
    return Scope._from(this);
  }

  Scope cloneWithSymbolicParameters(
      List<NeoSymError> errors,
      List<(ParameterDeclaration, MetaType?)> parameters,
      List<InvariantDeclaration> invariants) {
    final scope = clone();
    for (final (paramExpr, type) in parameters) {
      final Entity? param = switch (type) {
        null => null,
        NatType() => NatEntity.named(paramExpr, paramExpr.name.value),
        LTType() => scope[paramExpr.name.value] =
            GenericLogicTypeEntity(paramExpr.name, paramExpr.name.value),
        LogicTimingType() => LogicTimingEntity(
            paramExpr,
            SingleCycleTiming(
                TimingTrigger(paramExpr.name.value), IntNumeral.zero)),
        _ => throw UnimplementedError(),
      };
      scope[paramExpr.name.value] = param;
    }

    for (final inv in invariants) {
      for (final cond in inv.conditions) {
        final value =
            resolveBasicExpression<BoolEntity>(errors, scope, cond, null);
        if (value != null) {
          neoContext.s.add(value.z3Expr);
        }
      }
    }

    return scope;
  }
}

sealed class Assignability {
  bool assignable();
}

class Unassignable extends Assignability {
  @override
  bool assignable() => false;
}

sealed class Assignable extends Assignability {
  void setAssigned();
}

class SingleAssignment extends Assignable {
  bool assigned = false;

  SingleAssignment(String name);

  @override
  bool assignable() => !assigned;

  @override
  void setAssigned() {
    assigned = true;
  }

  // For when we have conditionals...
  // final Expr assigned;

  // Assignable(String name)
  //     : assigned = ConstVar(Sym("_${name}_assigned"), boolSort);

  // @override
  // // This needs to check if the variable has been set to true under any condition
  // // Because as a free var it could always be true
  // bool assignable() => neoContext.exprValidity(not(assigned));

  // void setAssigned() {
  //   neoContext.s.add(assigned.eq(true));
  // }
}

class ArrayAssignment {
  final assignments = <Expr>[];

  bool assignable(Expr idx) {
    for (final assignment in assignments) {
      if (!(neoContext.exprValidity(idx.notEq(assignment)))) {
        return false;
      }
    }
    return true;
  }

  void setAssigned(Expr idx) {
    assignments.add(idx);
  }
}

class ArrayElementAssignment extends Assignable {
  final ArrayAssignment assignment;
  final Expr index;

  ArrayElementAssignment(this.assignment, this.index);

  @override
  bool assignable() => assignment.assignable(index);

  @override
  void setAssigned() {
    assignment.setAssigned(index);
  }
}

sealed class Entity {
  MetaType get type;
  final SyntaxNode? rootNode;
  final String? name;
  final Assignability assignability;

  String get typeString => type.typeString;

  Entity(this.rootNode, this.assignability, this.name);
  Entity.assignable(SyntaxNode this.rootNode, String this.name)
      : assignability = SingleAssignment(name);
  Entity.unassignable(this.rootNode, {this.name})
      : assignability = Unassignable();

  Entity? operation(OperatorExpression exp, Entity other) {
    return null;
  }

  Entity? unaryOperation(UnaryOperatorExpression exp) {
    return null;
  }

  Entity? getField(FieldAccessExpression exp) {
    return null;
  }

  // This should be commutative, but ints/bits behave weird currently
  bool eq(Entity other);
}

mixin UserDefinedType on Entity {
  @override
  String get name;
  List<(String, Entity)> get parameters;

  String get nameWithParameters => parameters.isEmpty
      ? name
      : "$name(${parameters.map((e) => "${e.$1} = ${e.$2}").join(", ")})";
}

class ArgumentInvariantException {
  final int i;
  final String msg;
  ArgumentInvariantException(this.i, this.msg);
}

sealed class FunctionEntity extends Entity {
  @override
  final FnType type;
  final List<String> argNames;

  FunctionEntity(
      super.rootNode, List<(String, MetaType)> args, MetaType returnType,
      {MetaType? restType, super.name})
      : argNames = args.map((e) => e.$1).toList(),
        type = FnType(args.map((e) => e.$2).toList(), returnType,
            restType: restType),
        super.unassignable();

  // We assume type checking took place before calling this
  Entity? call(List<NeoSymError> errors, FunctionCallExpression rootNode,
      List<Entity> args, String? targetName);

  @override
  String toString() {
    final argString =
        argNames.mapIndexed((i, e) => "$e: ${type.args[i]}").join(", ");
    return "fn($argString) -> ${type.returnType}";
  }

  @override
  bool eq(Entity other) {
    return this == other;
  }
}

class NativeFunctionEntity extends FunctionEntity {
  final Entity? Function(
      List<NeoSymError>, FunctionCallExpression, List<Entity>, String?) _fn;

  NativeFunctionEntity(
    List<(String, MetaType)> args,
    MetaType returnType,
    this._fn, {
    MetaType? restType,
    String? name,
  }) : super(null, args, returnType, restType: restType, name: name);

  @override
  Entity? call(List<NeoSymError> errors, FunctionCallExpression rootNode,
      List<Entity> args, String? targetName) {
    return _fn(errors, rootNode, args, targetName);
  }
}

// This handles invariant checking and creating a scope from arg values
sealed class UserFunctionEntity extends FunctionEntity {
  final Scope capturedScope;
  final List<InvariantDeclaration> invariants;

  UserFunctionEntity(
    super.rootNode,
    String name,
    super.args,
    super.returnType,
    this.capturedScope,
    this.invariants,
  ) : super(name: name);

  @override
  Entity? call(List<NeoSymError> errors, FunctionCallExpression rootNode,
      List<Entity> args, String? targetName) {
    final scope = capturedScope.clone();
    for (final (i, arg) in args.indexed) {
      final name = argNames[i];
      scope[name] = arg;
    }

    for (final inv in invariants) {
      for (final cond in inv.conditions) {
        final value =
            resolveBasicExpression<BoolEntity>(errors, scope, cond, null)!;
        if (!neoContext.exprValidity(value.z3Expr)) {
          final idx = argNames.indexWhere((e) => e == inv.target.value);
          throw [
            ArgumentInvariantException(idx, "Invariant condition failed: $cond")
          ];
        }
      }
    }

    return _call(errors, rootNode, scope, targetName);
  }

  Entity? _call(List<NeoSymError> errors, FunctionCallExpression rootNode,
      Scope scope, String? targetName);
}

// This has to exist for the hashmap to work with deep equality
class FunctionArgumentList {
  final List<Entity> _list;

  FunctionArgumentList(this._list);

  @override
  bool operator ==(Object other) {
    if (other is FunctionArgumentList) {
      if (_list.length != other._list.length) {
        return false;
      } else {
        for (final [a, b] in IterableZip([_list, other._list])) {
          if (!a.eq(b)) {
            return false;
          }
        }
        return true;
      }
    }
    return false;
  }

  @override
  // TODO: generate a better hash?
  int get hashCode => 0;
}

class MemoizedFunctionEntity extends UserFunctionEntity {
  final Entity Function(Scope) compute;
  // This cache isn't for performance, it's so that every generic type
  // instantiation with the same parameters is the same object. This means
  // parameterized logic type equality is just object identicality.
  final Map<FunctionArgumentList, Entity?> _cache = {};

  MemoizedFunctionEntity(super.rootNode, super.name, super.args,
      super.returnType, super.capturedScope, super.invariants, this.compute);

  @override
  Entity? call(List<NeoSymError> errors, FunctionCallExpression rootNode,
      List<Entity> args, String? targetName) {
    final cacheArgs = FunctionArgumentList(args);
    if (_cache.containsKey(cacheArgs)) {
      return _cache[cacheArgs];
    } else {
      final result = super.call(errors, rootNode, args, targetName);
      _cache[cacheArgs] = result;
      return result;
    }
  }

  @override
  Entity? _call(List<NeoSymError> errors, FunctionCallExpression rootNode,
      Scope scope, String? targetName) {
    return compute(scope);
  }
}

class LogicFunctionSignature {
  final bool hasAssignments;
  final List<ResolvedIO> args;
  final ({LogicTimingEntity? timing, LogicTypeEntity type})? retVal;

  LogicFunctionSignature(this.hasAssignments, this.args, this.retVal);

  bool eq(LogicFunctionSignature expected, {bool requireAnyReturn = false}) {
    if (hasAssignments && !expected.hasAssignments) {
      return false;
    }
    if (args.length != expected.args.length) {
      return false;
    }
    for (final [arg, expectedArg] in IterableZip([args, expected.args])) {
      switch (arg) {
        case ResolvedLogicIO():
          if (expectedArg is! ResolvedLogicIO) {
            return false;
          } else {
            if (arg.isInput != expectedArg.isInput ||
                !arg.type.eq(expectedArg.type) ||
                (expectedArg.timing != null &&
                    arg.timing != null &&
                    !expectedArg.timing!.eq(arg.timing!))) {
              return false;
            }
          }
        case ResolvedInterfaceIO():
          if (expectedArg is! ResolvedInterfaceIO) {
            return false;
          } else if (arg.isConsumer != expectedArg.isConsumer ||
              !arg.interface.eq(expectedArg.interface)) {
            return false;
          }
      }
    }

    if (requireAnyReturn) {
      if (retVal == null) {
        return false;
      }
    } else {
      if (retVal == null) {
        if (expected.retVal != null) {
          return false;
        }
      } else if (expected.retVal == null) {
        return false;
      } else if (!retVal!.type.eq(expected.retVal!.type)) {
        return false;
      }
    }

    return true;
  }
}

// TODO: potential to merge with ModuleInstanceEntity
// A logic function is really just an inline module with scope capture
class LogicFunctionEntity extends Entity {
  @override
  final type = LogicFunctionType();

  final Scope capturedScope;
  final LogicFunctionSignature signature;
  final Set<LogicValEntity> assignments;
  final Expression body;

  LogicFunctionEntity(super.rootNode, this.capturedScope, this.signature,
      this.assignments, this.body,
      {super.name})
      : super.unassignable();

  @override
  bool eq(Entity other) {
    // TODO: can non-identical functions be equal
    return this == other;
  }
}

class UnionVariantConstructor extends FunctionEntity {
  final LogicUnionTypeEntity base;
  final LogicTypeEntity? dataType;

  UnionVariantConstructor(SyntaxNode? rootNode, this.base, this.dataType)
      : super(rootNode, [if (dataType != null) ("data", LogicValType())],
            LogicValType());

  @override
  Entity? call(List<NeoSymError> errors, FunctionCallExpression rootNode,
      List<Entity> args, String? targetName) {
    if (dataType != null) {
      final data = args[0] as LogicValEntity;
      if (!dataType!.eq(data.logicType)) {
        throw [
          ArgumentInvariantException(0,
              'Unexpected logic type "${data.logicType.logicTypeString()}", expected "${dataType!.logicTypeString()}".')
        ];
      }
    }
    if (targetName != null) {
      return base.instantiateNamed(
          rootNode,
          (args.elementAtOrNull(0) as LogicValEntity?)?.timing,
          targetName,
          false);
    } else {
      return base.instantiateUnnamed(
          rootNode, (args.elementAtOrNull(0) as LogicValEntity?)?.timing);
    }
  }
}

// TODO: UserFunctionEntity

class ModuleReferenceEntity extends UserFunctionEntity {
  final ModuleHeader header;

  ModuleReferenceEntity(this.header, Scope fileScope)
      : super(
            header.module,
            header.module.name,
            // TODO: once functions are refactored to support null (invalid) types in args, we can remove the ! here
            header.parameters.map((e) => (e.$1.name.value, e.$2!)).toList(),
            ModuleInstanceType(),
            fileScope,
            header.invariants);

  @override
  ModuleInstanceEntity? _call(List<NeoSymError> errors,
      FunctionCallExpression rootNode, Scope scope, String? targetName) {
    if (targetName == null) {
      errors.add(UnboundModule(rootNode));
      return null;
    }
    return ModuleInstanceEntity(errors, rootNode, header, scope, targetName);
  }
}

class InterfaceReferenceEntity extends Entity with UserDefinedType {
  @override
  final MetaType type = InterfaceReferenceType();
  @override
  String get name => super.name!;
  @override
  final List<(String, Entity)> parameters;
  @override
  // This is a bit of a lie as there is one interface type, not one for each
  // interface. However, to users it appears that each one is its own type.
  String get typeString => "interface $nameWithParameters";

  final Map<String,
      ({LogicTypeEntity type, LogicTimingEntity? timing, bool isOut})> fields;

  InterfaceReferenceEntity(
    super.rootNode,
    this.parameters,
    String name,
    this.fields,
  ) : super.unassignable(name: name);

  InterfaceInstanceEntity instantiate(InterfaceIO declaration,
      {String namePrefix = "", bool isForInstantiatedMod = false}) {
    return InterfaceInstanceEntity(declaration, this,
        namePrefix: namePrefix, isForInstantiatedMod: isForInstantiatedMod);
  }

  @override
  bool eq(Entity other) {
    return this == other;
  }
}

class InterfaceInstanceEntity extends Entity {
  @override
  final type = InterfaceInstanceType();
  final bool isConsumer;
  final Map<String, ({bool isOut, LogicValEntity logic})> fields;
  final InterfaceReferenceEntity ref;

  InterfaceInstanceEntity(InterfaceIO super.declaration, this.ref,
      {String namePrefix = "", bool isForInstantiatedMod = false})
      : isConsumer = declaration.isConsumer,
        fields = ref.fields.map((k, v) => MapEntry(k, (
              isOut: v.isOut,
              logic: v.type.instantiateNamed(
                declaration,
                v.timing,
                "$namePrefix${declaration.name}_$k",
                v.isOut ^ declaration.isConsumer ^ isForInstantiatedMod,
              )
            ))),
        super.unassignable(name: declaration.name);

  @override
  Entity? getField(FieldAccessExpression exp) {
    return fields[exp.field]?.logic;
  }

  @override
  bool eq(Entity other) => this == other;

  void connectTo(
      ModuleValidator mod, InterfaceInstanceEntity other, SyntaxNode exp) {
    for (final MapEntry(key: name, value: v) in fields.entries) {
      final otherV = other.fields[name]!;
      // TODO: is this really a sane way to determine connection direction?
      if (v.logic.assignability is Unassignable) {
        mod.checkAssignmentValidityAndAssign(otherV.logic, v.logic, exp, exp);
      } else {
        mod.checkAssignmentValidityAndAssign(v.logic, otherV.logic, exp, exp);
      }
    }
  }

  static NativeFunctionEntity makeConnectFn(ModuleValidator mod) {
    return NativeFunctionEntity(
        [("a", InterfaceInstanceType()), ("b", InterfaceInstanceType())],
        VoidType(), (errors, exp, args, name) {
      // (src/dst interchangable)
      final src = args[0] as InterfaceInstanceEntity;
      final dst = args[1] as InterfaceInstanceEntity;
      if (src == dst) {
        throw [
          ArgumentInvariantException(1, "Cannot connect interface to itself")
        ];
      }
      if (src.ref != dst.ref) {
        throw [
          ArgumentInvariantException(
              1, "Only identical interfaces can be connected")
        ];
      }
      src.connectTo(mod, dst, exp);
      return null;
    });
  }
}

class ModuleInstanceEntity extends Entity {
  @override
  final type = ModuleInstanceType();
  final Map<String, LogicValEntity?> io;
  final Map<String, InterfaceInstanceEntity> interfaces = {};
  final ModuleHeader header;

  ModuleInstanceEntity(List<NeoSymError> errors, super.rootNode, this.header,
      Scope scope, String instanceName)
      : io = {},
        super.unassignable() {
    // TODO: this will throw errors from the source mod at instantiation time
    for (final ioEntry in header.module.io) {
      switch (ioEntry) {
        case LogicIO():
          final timing = resolveTiming(errors, scope, ioEntry.timing);
          final type = resolveBasicExpression<LogicTypeEntity>(
              errors, scope, ioEntry.type, null);
          if (timing != null && type != null) {
            io[ioEntry.name] = type.instantiateNamed(ioEntry, timing,
                "${instanceName}_${ioEntry.name}", ioEntry.isInput);
          } else {
            // Mitigate future errors
            io[ioEntry.name] = null;
          }
        case InterfaceIO():
          final interfaceInstantiationFn =
              resolveBasicExpression<InterfaceReferenceEntity>(
                  errors, scope, ioEntry.type, null);
          if (interfaceInstantiationFn != null) {
            final interfaceInstance = interfaceInstantiationFn.instantiate(
                ioEntry,
                namePrefix: "${instanceName}_",
                isForInstantiatedMod: true);
            interfaces[ioEntry.name] = interfaceInstance;
          }
      }
    }
  }

  @override
  Entity? getField(FieldAccessExpression exp) {
    return io[exp.field] ?? interfaces[exp.field];
  }

  @override
  bool eq(Entity other) {
    return this == other;
  }
}

class NatEntity extends Entity {
  final Expr z3Expr;
  @override
  final MetaType type = NatType();

  NatEntity(super.rootNode, this.z3Expr) : super.unassignable();

  NatEntity.named(super.rootNode, super.name)
      : z3Expr = ConstVar(Sym(name), intSort),
        super.assignable() {
    // Nats are always >= 1, useful for ensuring valid widths
    neoContext.s.add(z3Expr >= IntNumeral.from(1));
  }

  @override
  Entity? operation(OperatorExpression exp, Entity other) {
    // TODO: add check to ensure value doesn't go below 1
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
          return BoolEntity(exp, z3Expr < other.z3Expr);
        case Operator.lessThanOrEqual:
          return BoolEntity(exp, z3Expr <= other.z3Expr);
        case Operator.greaterThan:
          return BoolEntity(exp, z3Expr > other.z3Expr);
        case Operator.greaterThanOrEqual:
          return BoolEntity(exp, z3Expr >= other.z3Expr);
        case Operator.equal:
          return BoolEntity(exp, z3Expr.eq(other.z3Expr));
        case Operator.notEqual:
          return BoolEntity(exp, z3Expr.notEq(other.z3Expr));
        default:
          return null;
      }
    }
    return null;
  }

  @override
  String toString() {
    return simplify(z3Expr).toString();
  }

  @override
  bool eq(Entity other) {
    return other is NatEntity &&
        neoContext.exprValidity(z3Expr.eq(other.z3Expr));
  }

  NatEntity clog2(SyntaxNode exp, String? name) {
    final simple = simplify(z3Expr);
    if (simple is IntNumeral) {
      final val = simple.value.toInt();
      assert(val > 0);
      return NatEntity(exp, IntNumeral.from((val - 1).bitLength));
    } else {
      return NatEntity(exp, neoContext.clog2.call(z3Expr));
    }
  }
}

class BoolEntity extends Entity {
  final Expr z3Expr;
  @override
  final MetaType type = BoolType();

  BoolEntity(super.rootNode, this.z3Expr) : super.unassignable();

  BoolEntity.named(super.rootNode, super.name)
      : z3Expr = ConstVar(Sym(name), boolSort),
        super.assignable();

  @override
  bool eq(Entity other) {
    return other is BoolEntity &&
        neoContext.exprValidity(z3Expr.eq(other.z3Expr));
  }

  @override
  String toString() {
    return simplify(z3Expr).toString();
  }

  @override
  BoolEntity? operation(OperatorExpression exp, Entity other) {
    if (other is BoolEntity) {
      switch (exp.operator) {
        case Operator.and:
          return BoolEntity(exp, and(z3Expr, other.z3Expr));
        case Operator.or:
          return BoolEntity(exp, or(z3Expr, other.z3Expr));
        case Operator.bitXor:
          return BoolEntity(exp, xor(z3Expr, other.z3Expr));
        case Operator.equal:
          return BoolEntity(exp, z3Expr.eq(other.z3Expr));
        case Operator.notEqual:
          return BoolEntity(exp, z3Expr.notEq(other.z3Expr));
        case _:
      }
    }
    return null;
  }

  @override
  BoolEntity? unaryOperation(UnaryOperatorExpression exp) {
    return switch (exp.operator) {
      Operator.bitNot => BoolEntity(exp, not(z3Expr)),
      _ => null,
    };
  }
}

sealed class LogicTypeEntity extends Entity {
  @override
  final MetaType type = LTType();

  LogicValEntity instantiateNamed(SyntaxNode rootNode,
      LogicTimingEntity? timing, String name, bool assignable) {
    return instantiateNamedAssignability(rootNode, timing, name,
        assignable ? SingleAssignment(name) : Unassignable());
  }

  LogicValEntity instantiateNamedAssignability(SyntaxNode rootNode,
      LogicTimingEntity? timing, String name, Assignability assignability);

  LogicValEntity instantiateUnnamed(
      SyntaxNode rootNode, LogicTimingEntity? timing);

  String logicTypeString();

  LogicTypeEntity(super.rootNode, {super.name}) : super.unassignable();
}

sealed class ConcreteLogicTypeEntity extends LogicTypeEntity {
  ConcreteLogicTypeEntity(super.rootNode, {super.name});
}

class LogicBitsTypeEntity extends ConcreteLogicTypeEntity {
  final Expr width;
  LogicBitsTypeEntity(super.rootNode, this.width);

  LogicBitsTypeEntity.oneWide()
      : width = IntNumeral.from(1),
        super(null);

  @override
  LogicBitsEntity instantiateNamedAssignability(SyntaxNode rootNode,
      LogicTimingEntity? timing, String name, Assignability assignability) {
    return LogicBitsEntity.named(rootNode, timing, assignability, name, this);
  }

  @override
  LogicBitsEntity instantiateUnnamed(
      SyntaxNode rootNode, LogicTimingEntity? timing) {
    return LogicBitsEntity.unnamed(rootNode, timing, this);
  }

  @override
  bool eq(Entity other) {
    // TODO: decide how to handle int/bits interop
    return other is LogicBitsTypeEntity &&
        neoContext.exprValidity(width.eq(other.width));
  }

  @override
  String logicTypeString() {
    return 'Bits(${simplify(width)})';
  }
}

class LogicIntTypeEntity extends LogicBitsTypeEntity {
  LogicIntTypeEntity(super.rootNode, super.width);

  @override
  LogicIntEntity instantiateNamedAssignability(SyntaxNode rootNode,
      LogicTimingEntity? timing, String name, Assignability assignability) {
    return LogicIntEntity.named(rootNode, timing, assignability, name, this);
  }

  @override
  LogicIntEntity instantiateUnnamed(
      SyntaxNode rootNode, LogicTimingEntity? timing) {
    return LogicIntEntity.unnamed(rootNode, timing, this);
  }

  @override
  bool eq(Entity other) {
    return other is LogicIntTypeEntity &&
        neoContext.exprValidity(width.eq(other.width));
  }

  @override
  String logicTypeString() {
    return 'Int(${simplify(width)})';
  }
}

class LogicEnumTypeEntity extends ConcreteLogicTypeEntity {
  ParsedEnum get enumRef => super.rootNode as ParsedEnum;

  final int width;

  @override
  String logicTypeString() => 'enum ${enumRef.name}';

  LogicEnumTypeEntity(ParsedEnum super.rootNode)
      : width = rootNode.values.values.fold(0, max).bitLength;

  @override
  LogicEnumEntity instantiateNamedAssignability(SyntaxNode rootNode,
      LogicTimingEntity? timing, String name, Assignability assignability) {
    return LogicEnumEntity.named(rootNode, timing, assignability, name, this);
  }

  @override
  LogicEnumEntity instantiateUnnamed(
      SyntaxNode rootNode, LogicTimingEntity? timing) {
    return LogicEnumEntity.unnamed(rootNode, timing, this);
  }

  @override
  Entity? getField(FieldAccessExpression exp) {
    final enumVal = enumRef.values[exp.field];
    if (enumVal != null) {
      return instantiateUnnamed(exp, null);
    } else {
      return null;
    }
  }

  @override
  bool eq(Entity other) {
    return other is LogicEnumTypeEntity && other.enumRef == enumRef;
  }
}

class LogicStructTypeEntity extends ConcreteLogicTypeEntity
    with UserDefinedType {
  @override
  String get name => super.name!;
  @override
  final List<(String, Entity)> parameters;
  final Map<String, ({LogicTypeEntity? type, bool isGetter})> entries;

  @override
  String logicTypeString() => 'struct $nameWithParameters';

  LogicStructTypeEntity(
      super.rootNode, this.parameters, String name, this.entries)
      : super(name: name);

  @override
  bool eq(Entity other) {
    // We rely on memoization of the construction function to ensure that all
    // instances with the same parameters are identical
    return this == other;
  }

  @override
  LogicStructEntity instantiateNamedAssignability(SyntaxNode rootNode,
      LogicTimingEntity? timing, String name, Assignability assignability) {
    return LogicStructEntity.named(rootNode, timing, assignability, name, this);
  }

  @override
  LogicStructEntity instantiateUnnamed(
      SyntaxNode rootNode, LogicTimingEntity? timing) {
    return LogicStructEntity.unnamed(rootNode, timing, this);
  }
}

class LogicArrayTypeEntity extends LogicTypeEntity {
  final LogicTypeEntity elementType;
  final Expr length;

  LogicArrayTypeEntity(super.rootNode, this.elementType, this.length);

  @override
  String logicTypeString() =>
      'Array(${elementType.logicTypeString()}, ${simplify(length)})';

  @override
  LogicArrayEntity instantiateNamedAssignability(SyntaxNode rootNode,
      LogicTimingEntity? timing, String name, Assignability assignability) {
    return LogicArrayEntity.named(rootNode, timing, assignability, name, this);
  }

  @override
  LogicArrayEntity instantiateUnnamed(
      SyntaxNode rootNode, LogicTimingEntity? timing) {
    return LogicArrayEntity.unnamed(rootNode, timing, this);
  }

  @override
  bool eq(Object other) {
    return other is LogicArrayTypeEntity &&
        neoContext.exprValidity(other.length.eq(length)) &&
        other.elementType.eq(elementType);
  }
}

class LogicUnionTypeEntity extends LogicTypeEntity with UserDefinedType {
  @override
  String get name => super.name!;
  @override
  final List<(String, Entity)> parameters;
  final Map<String, LogicTypeEntity?> variants;
  @override
  String logicTypeString() => 'union $nameWithParameters';

  LogicUnionTypeEntity(
      super.rootNode, this.parameters, String name, this.variants)
      : super(name: name);

  @override
  LogicUnionEntity instantiateNamedAssignability(SyntaxNode rootNode,
      LogicTimingEntity? timing, String name, Assignability assignability) {
    return LogicUnionEntity.named(rootNode, timing, assignability, name, this);
  }

  @override
  LogicUnionEntity instantiateUnnamed(
      SyntaxNode rootNode, LogicTimingEntity? timing) {
    return LogicUnionEntity.unnamed(rootNode, timing, this);
  }

  @override
  bool eq(Entity other) {
    return this == other;
  }

  @override
  UnionVariantConstructor? getField(FieldAccessExpression exp) {
    if (variants.containsKey(exp.field)) {
      // TODO: include syntax node of variant declaration
      return UnionVariantConstructor(null, this, variants[exp.field]);
    } else {
      return null;
    }
  }
}

class GenericLogicTypeEntity extends LogicTypeEntity {
  GenericLogicTypeEntity(super.rootNode, String name) : super(name: name);

  @override
  GenericLogicEntity instantiateNamedAssignability(SyntaxNode rootNode,
      LogicTimingEntity? timing, String name, Assignability assignability) {
    return GenericLogicEntity.named(
        rootNode, timing, assignability, name, this);
  }

  @override
  GenericLogicEntity instantiateUnnamed(
      SyntaxNode rootNode, LogicTimingEntity? timing) {
    return GenericLogicEntity.unnamed(rootNode, timing, this);
  }

  @override
  bool eq(Entity other) {
    // Generic types are only created once
    return this == other;
  }

  @override
  String logicTypeString() {
    return name!;
  }
}

class LogicTimingEntity extends Entity {
  @override
  final MetaType type = LogicTimingType();

  final LogicTiming timing;

  LogicTimingEntity(super.rootNode, this.timing) : super.unassignable();

  @override
  String toString() {
    return timing.toString();
  }

  @override
  bool eq(Entity other) {
    if (other is! LogicTimingEntity) {
      return false;
    }

    return timing.eq(other.timing);
  }

  bool canAssignFrom(LogicTimingEntity other) {
    return timing.canAssignFrom(other.timing);
  }

  LogicTimingEntity addCycles(Expr cycles) {
    return LogicTimingEntity(null, timing.addCycles(cycles));
  }

  @override
  Entity? operation(OperatorExpression exp, Entity other) {
    if (exp.operator == Operator.plus && other is NatEntity) {
      return addCycles(other.z3Expr);
    } else {
      return null;
    }
  }
}

sealed class LogicValEntity extends Entity {
  @override
  final MetaType type = LogicValType();
  LogicTypeEntity get logicType;
  final LogicTimingEntity? timing;

  LogicValEntity.named(
      SyntaxNode super.rootNode, this.timing, super.assignability, super.name);

  LogicValEntity.unnamed(
    SyntaxNode super.rootNode,
    this.timing,
  ) : super.unassignable();

  // This is the actual operation logic, the public function also checks the cycle
  LogicValEntity? _operation(OperatorExpression exp, LogicValEntity other);

  @override
  LogicValEntity? operation(OperatorExpression exp, Entity other) {
    if (other is LogicValEntity &&
        // TODO: figure out how to report timing errors as something better than the invalid operands message
        (timing == null ||
            other.timing == null ||
            // If either one can be assigned to the other, it's valid to do the operation
            timing!.canAssignFrom(other.timing!) ||
            other.timing!.canAssignFrom(timing!))) {
      return _operation(exp, other);
    } else {
      return null;
    }
  }

  @override
  // This is not the function used for determining the == operator, it's used
  // internally for things like memoization. Hence the identicality check
  // instead of value equality
  bool eq(Entity other) {
    return this == other;
  }
}

// Describes the output type of bit/int operations
enum BitOpResWidth {
  // For && and ||, the result is a single bit
  oneBit,
  // For most operations, the result is same width as left input
  left,
  // For concatenate, the result should be bits with width the sum of the inputs' widths
  bitsSum,
}

class BitOp {
  final BitOpResWidth res;
  final bool variableWidth;

  BitOp(this.res, [this.variableWidth = false]);
}

class LogicBitsEntity extends LogicValEntity {
  @override
  final LogicBitsTypeEntity logicType;

  LogicBitsEntity.named(super.rootNode, super.timing, super.assignability,
      super.name, this.logicType)
      : super.named();
  LogicBitsEntity.unnamed(super.rootNode, super.timing, this.logicType)
      : super.unnamed();

  final _operations = <Operator, BitOp>{
    Operator.and:
        BitOp(BitOpResWidth.left), // Limited to 1 bit only (see below)
    Operator.or: BitOp(BitOpResWidth.left), // Limited to 1 bit only (see below)
    Operator.bitAnd: BitOp(BitOpResWidth.left),
    Operator.bitOr: BitOp(BitOpResWidth.left),
    Operator.bitXor: BitOp(BitOpResWidth.left),
    Operator.bitNot: BitOp(BitOpResWidth.left),
    Operator.leftShift: BitOp(BitOpResWidth.left, true),
    Operator.rightShift: BitOp(BitOpResWidth.left, true),
    Operator.rightShiftArithmetic: BitOp(BitOpResWidth.left, true),
    Operator.equal: BitOp(BitOpResWidth.oneBit),
    Operator.notEqual: BitOp(BitOpResWidth.oneBit),
    Operator.cat: BitOp(BitOpResWidth.bitsSum, true),
  };

  @override
  LogicValEntity? _operation(OperatorExpression exp, LogicValEntity other) {
    if (other is LogicBitsEntity) {
      final op = exp.operator;
      if ((op == Operator.and || op == Operator.or) &&
          neoContext.exprValidity(or(logicType.width.notEq(IntNumeral.from(1)),
              other.logicType.width.notEq(IntNumeral.from(1))))) {
        return null;
      }
      if (!_operations.containsKey(op)) {
        return null;
      }
      final opDef = _operations[op]!;
      if (!opDef.variableWidth &&
          !neoContext.exprValidity(
            logicType.width.eq(other.logicType.width),
          )) {
        return null;
      }
      switch (opDef.res) {
        case BitOpResWidth.oneBit:
          return LogicBitsEntity.unnamed(
              exp, timing ?? other.timing, LogicBitsTypeEntity.oneWide());
        case BitOpResWidth.left:
          return LogicBitsEntity.unnamed(
              exp, timing ?? other.timing, logicType);
        case BitOpResWidth.bitsSum:
          return LogicBitsEntity.unnamed(
              exp,
              timing ?? other.timing,
              LogicBitsTypeEntity(
                  exp, logicType.width + other.logicType.width));
      }
    }
    return null;
  }

  @override
  LogicValEntity? unaryOperation(UnaryOperatorExpression exp) {
    return switch (exp.operator) {
      // Reductions, so result is one-wide
      Operator.not ||
      Operator.bitAnd ||
      Operator.bitOr ||
      Operator.bitXor =>
        LogicBitsTypeEntity.oneWide().instantiateUnnamed(exp, timing),
      // Inversion, so result is same width
      Operator.bitNot => logicType.instantiateUnnamed(exp, timing),
      _ => null,
    };
  }

  @override
  Entity? getField(FieldAccessExpression exp) {
    return super.getField(exp) ??
        switch (exp.field) {
          "repeat" => NativeFunctionEntity(
                [
                  ("count", NatType())
                ],
                LogicValType(),
                // TODO: this (and asInt) could use instantiateNamed when the targetName is provided
                (errors, exp, args, targetName) => LogicBitsTypeEntity(
                        null, (args[0] as NatEntity).z3Expr * logicType.width)
                    .instantiateUnnamed(exp, timing)),
          "zextend" =>
            NativeFunctionEntity([("width", NatType())], LogicValType(),
                (errors, exp, args, targetName) {
              final desiredWidth = (args[0] as NatEntity).z3Expr;
              if (!neoContext.exprValidity(desiredWidth >= logicType.width)) {
                throw [
                  ArgumentInvariantException(
                      0, "extended width can't be less than current width")
                ];
              }
              return switch (this) {
                LogicIntEntity() => LogicIntTypeEntity(null, desiredWidth)
                    .instantiateUnnamed(exp, timing),
                _ => LogicBitsTypeEntity(null, desiredWidth)
                    .instantiateUnnamed(exp, timing),
              };
            }),
          "asInt" => NativeFunctionEntity(
              [],
              LogicValType(),
              (errors, exp, args, targetName) =>
                  LogicIntTypeEntity(null, logicType.width)
                      .instantiateUnnamed(exp, timing)),
          _ => null,
        };
  }
}

class LogicIntEntity extends LogicBitsEntity {
  LogicIntEntity.named(
    super.rootNode,
    super.timing,
    super.assignability,
    super.name,
    LogicIntTypeEntity super.logicType,
  ) : super.named();

  LogicIntEntity.unnamed(super.rootNode, super.timing, super.logicType)
      : super.unnamed();

  final _intOperations = <Operator, BitOp>{
    Operator.plus: BitOp(BitOpResWidth.left),
    Operator.minus: BitOp(BitOpResWidth.left),
    Operator.multiply: BitOp(BitOpResWidth.left),
    Operator.divide: BitOp(BitOpResWidth.left),
    Operator.modulo: BitOp(BitOpResWidth.left),
    Operator.lessThan: BitOp(BitOpResWidth.oneBit),
    Operator.lessThanOrEqual: BitOp(BitOpResWidth.oneBit),
    Operator.greaterThan: BitOp(BitOpResWidth.oneBit),
    Operator.greaterThanOrEqual: BitOp(BitOpResWidth.oneBit),
  };

  @override
  LogicBitsEntity? _operation(OperatorExpression exp, LogicValEntity other) {
    BitOp? opDef;
    final op = exp.operator;
    if (other is LogicIntEntity &&
        _intOperations.containsKey(op) &&
        // All the int operations only work on identical inputs
        logicType.eq(other.logicType)) {
      opDef = _intOperations[op]!;
    }

    // An Int supports all the operations that Bits supports
    opDef ??= _operations[op];

    if (opDef != null) {
      switch (opDef.res) {
        case BitOpResWidth.oneBit:
          return LogicIntEntity.unnamed(
              exp, timing ?? other.timing, LogicBitsTypeEntity.oneWide());
        case BitOpResWidth.left:
          return LogicIntEntity.unnamed(exp, timing ?? other.timing, logicType);
        case BitOpResWidth.bitsSum:
          return LogicIntEntity.unnamed(
              exp,
              timing ?? other.timing,
              LogicIntTypeEntity(
                  null,
                  logicType.width +
                      (other.logicType as LogicBitsTypeEntity).width));
      }
    } else {
      return null;
    }
  }
}

class LogicEnumEntity extends LogicValEntity {
  @override
  final LogicEnumTypeEntity logicType;

  LogicEnumEntity.named(
    super.rootNode,
    super.timing,
    super.assignability,
    super.name,
    this.logicType,
  ) : super.named();

  LogicEnumEntity.unnamed(
    super.rootNode,
    super.timing,
    this.logicType,
  ) : super.unnamed();

  @override
  LogicBitsEntity? _operation(OperatorExpression exp, LogicValEntity other) {
    if (!logicType.eq(other.logicType)) {
      return null;
    }
    other as LogicEnumEntity;
    if (exp.operator == Operator.equal || exp.operator == Operator.notEqual) {
      return LogicBitsTypeEntity.oneWide().instantiateUnnamed(exp, timing);
    } else {
      return null;
    }
  }
}

class LogicStructEntity extends LogicValEntity {
  @override
  final LogicStructTypeEntity logicType;

  // This has both fields and results of getters
  final Map<String, LogicValEntity?> entries;

  LogicStructEntity.named(
    super.rootNode,
    super.timing,
    super.assignability,
    super.name,
    this.logicType,
  )   : entries = logicType.entries.map((fieldName, v) => MapEntry(
            fieldName,
            v.type?.instantiateNamed(rootNode, timing, "${name}_$fieldName",
                (assignability is Assignable) && !v.isGetter))),
        super.named();

  LogicStructEntity.unnamed(
    super.rootNode,
    super.timing,
    this.logicType,
  )   : entries = logicType.entries.map((name, v) =>
            MapEntry(name, v.type?.instantiateUnnamed(rootNode, timing))),
        super.unnamed();

  @override
  Entity? getField(FieldAccessExpression exp) {
    return entries[exp.field];
  }

  @override
  LogicValEntity? _operation(OperatorExpression exp, LogicValEntity other) {
    return null;
  }
}

mixin Indexable on Entity {
  // TODO: we need to be able to index 0, so nats don't work
  LogicValEntity? index(NatEntity i, IndexExpression exp);
}

class LogicArrayEntity extends LogicValEntity with Indexable {
  LogicTypeEntity get elementType => logicType.elementType;
  ArrayAssignment? assignment;

  @override
  final LogicArrayTypeEntity logicType;

  LogicArrayEntity.named(
    super.rootNode,
    super.timing,
    super.assignability,
    super.name,
    this.logicType,
  )   : assignment = assignability is Assignable ? ArrayAssignment() : null,
        super.named();

  LogicArrayEntity.unnamed(
    super.rootNode,
    super.timing,
    this.logicType,
  ) : super.unnamed();

  @override
  LogicValEntity? index(NatEntity i, IndexExpression exp) {
    if (!neoContext.exprValidity(
        and(i.z3Expr >= IntNumeral.zero, i.z3Expr < logicType.length))) {
      return null;
    }
    if (name != null) {
      final Assignability assignability;
      if (assignment != null) {
        assignability = ArrayElementAssignment(assignment!, i.z3Expr);
      } else {
        assignability = Unassignable();
      }
      return elementType.instantiateNamedAssignability(
          exp, timing, "${name}_$i", assignability);
    } else {
      return elementType.instantiateUnnamed(exp, timing);
    }
  }

  @override
  LogicValEntity? _operation(OperatorExpression exp, LogicValEntity other) {
    return null;
  }

  @override
  Entity? getField(FieldAccessExpression exp) {
    return switch (exp.field) {
      "map" =>
        NativeFunctionEntity([("fn", LogicFunctionType())], LogicValType(),
            (errors, exp, args, targetName) {
          final fn = args[0] as LogicFunctionEntity;

          final functionMatch = fn.signature.eq(
              LogicFunctionSignature(
                  false,
                  [ResolvedLogicIO(true, "element", timing, elementType)],
                  null),
              requireAnyReturn: true);

          if (!functionMatch) {
            // TODO: this error message should have detail
            throw [ArgumentInvariantException(0, "Invalid mapping function")];
          }

          final newArrayType = LogicArrayTypeEntity(
              exp, fn.signature.retVal!.type, logicType.length);

          // We don't actually need to call the function as it's not allowed to have external assignments
          if (targetName != null) {
            return newArrayType.instantiateNamed(
                exp, timing, targetName, false);
          } else {
            return newArrayType.instantiateUnnamed(exp, timing);
          }
        }),
      "select" =>
        NativeFunctionEntity([("index", LogicValType())], LogicValType(),
            // Will result in cleaner SV generation
            (errors, exp, args, name) {
          final index = (args[0] as LogicValEntity);
          if (!index.logicType.eq(LogicBitsTypeEntity(rootNode,
              NatEntity(rootNode, logicType.length).clog2(exp, null).z3Expr))) {
            throw [
              ArgumentInvariantException(
                  0, "Index must be Bits(clog2(array len))")
            ];
          }
          if (index.timing != null && timing != null) {
            if (!(timing!.eq(index.timing!))) {
              throw [
                ArgumentInvariantException(
                    0, "Index and array must have same timing")
              ];
            }
          }
          if (name != null) {
            // TODO: assignable array elements
            return elementType.instantiateNamed(
                exp, timing, "${name}_$index", false);
          } else {
            return elementType.instantiateUnnamed(exp, timing);
          }
        }),
      _ => null,
    };
  }
}

class LogicUnionEntity extends LogicValEntity {
  @override
  final LogicUnionTypeEntity logicType;

  LogicUnionEntity.named(
    super.rootNode,
    super.timing,
    super.assignability,
    super.name,
    this.logicType,
  ) : super.named();

  LogicUnionEntity.unnamed(
    super.rootNode,
    super.timing,
    this.logicType,
  ) : super.unnamed();

  @override
  LogicValEntity? _operation(OperatorExpression exp, LogicValEntity other) {
    return null;
  }
}

class GenericLogicEntity extends LogicValEntity {
  @override
  final GenericLogicTypeEntity logicType;

  GenericLogicEntity.named(
    super.rootNode,
    super.timing,
    super.assignability,
    super.name,
    this.logicType,
  ) : super.named();

  GenericLogicEntity.unnamed(super.rootNode, super.timing, this.logicType)
      : super.unnamed();

  @override
  LogicValEntity? _operation(OperatorExpression exp, LogicValEntity other) {
    return null;
  }
}

bool checkAssignability(
    List<NeoSymError> errors, LogicValEntity target, SyntaxNode rootNode) {
  if (target.assignability is! Assignable) {
    errors.add(NonAssignable(rootNode, target.name));
    return false;
  } else if (!target.assignability.assignable()) {
    errors.add(MultiAssignment(rootNode, target.name));
    return false;
  } else {
    return true;
  }
}

bool checkLogictypeMatch(List<NeoSymError> errors, LogicTypeEntity expected,
    LogicTypeEntity actual, SyntaxNode expr) {
  if (!expected.eq(actual)) {
    errors.add(IncorrectLogicType(
        expr, expected.logicTypeString(), actual.logicTypeString()));
    return false;
  } else {
    return true;
  }
}

bool checkAssignmentTiming(List<NeoSymError> errors, SyntaxNode rootNode,
    LogicValEntity target, LogicValEntity value,
    {bool isClocked = false}) {
  if (target.timing == null && value.timing != null) {
    errors.add(InvalidLogicConstAssignment(target.rootNode!, value.rootNode!));
    return false;
  } else if (target.timing != null && value.timing != null) {
    final LogicTimingEntity valueTiming;
    if (isClocked) {
      // If it's a clocked assignment, the value should be one behind the target
      valueTiming = value.timing!.addCycles(IntNumeral.one);
    } else {
      valueTiming = value.timing!;
    }
    if (target.timing!.canAssignFrom(valueTiming)) {
      return true;
    } else {
      errors.add(InvalidTimingError(
          rootNode, target.timing!.toString(), valueTiming.toString()));
      return false;
    }
  } else {
    // If the the value is a const, the assignment is always valid timing-wise
    return true;
  }
}
