import 'dart:math';

import 'package:collection/collection.dart';
import 'package:neo/src/error.dart';
import 'package:neo/src/expression_resolution.dart';
import 'package:neo_parser/neo_parser.dart';
import 'package:rohd/rohd.dart';

import 'meta_types.dart';

part "module.dart";

typedef VariableScope = Map<String, Val?>;

enum IndexFailureReason {
  notArray,
  outOfBounds,
}

sealed class Val {
  MetaType get type;

  String get typeString => type.typeString;

  bool isTypeEquivalent(Val other) {
    return type == other.type;
  }

  Val index(int i) {
    throw IndexFailureReason.notArray;
  }

  Val? operation(Operator op, Val other);
  Val? unaryOperation(Operator op);
  Val? getField(String name);
}

sealed class LTVal extends Val {
  @override
  final type = LTType();

  String get logicTypeString;

  int get width;

  LogicVal instantiate(String? name);
  LogicVal instantiateFromLogic(Logic logic);
  ({LogicVal extern, LogicVal intern}) instantiateInput(
      Module mod, String name) {
    final extern = instantiate(null);
    // ignore: invalid_use_of_protected_member
    final logic = mod.addInput(name, extern.logic, width: width);
    final intern = instantiateFromLogic(logic);
    return (extern: extern, intern: intern);
  }

  ({LogicVal extern, LogicVal intern}) instantiateOutput(
      Module mod, String name) {
    // ignore: invalid_use_of_protected_member
    final logic = mod.addOutput(name, width: width);
    final val = instantiateFromLogic(logic);
    // Intern and extern can be the same since they are simple logic values
    return (extern: val, intern: val);
  }

  @override
  Val? getField(String name) {
    return switch (name) {
      "width" => NatVal(width),
      _ => null,
    };
  }

  @override
  String toString() => logicTypeString;
}

class ArgumentInvariantFailure {
  final int i;
  final String msg;
  ArgumentInvariantFailure(this.i, this.msg);
}

abstract class FnVal extends Val {
  @override
  final FnType type;
  final List<String> argNames;

  FnVal(List<(String, MetaType?)> args, MetaType? returnType,
      {MetaType? restType})
      : argNames = args.map((e) => e.$1).toList(),
        type = FnType(args.map((e) => e.$2).toList(), returnType,
            restType: restType);
  FnVal._(this.argNames, this.type);

  // We assume type checking took place before calling this
  Val? call(List<NeoError> errors, List<Val> args);

  @override
  Val? operation(Operator op, Val other) {
    return null;
  }

  @override
  Val? unaryOperation(Operator op) {
    return null;
  }

  @override
  Val? getField(String name) {
    return null;
  }

  @override
  String toString() {
    final argString = argNames
        .mapIndexed((i, e) => "$e: ${type.args[i] ?? "any"}")
        .join(", ");
    return "fn($argString) -> ${type.returnType ?? "any"}";
  }
}

class UserFnVal extends FnVal {
  final Expression body;
  final VariableScope capturedScope;

  UserFnVal(super.args, super.returnType, this.body, this.capturedScope);

  @override
  Val? call(List<NeoError> errors, List<Val> args) {
    // TODO: we need to support more than just basic expressions, and we need to support file scope
    return resolveBasicExpression<Val>(errors, _makeScope(args), body,
        expectedType: type.returnType);
  }

  VariableScope _makeScope(List<Val> args) {
    final VariableScope scope = Map.of(capturedScope);
    for (final (i, arg) in args.indexed) {
      scope[argNames[i]] = arg;
    }
    return scope;
  }

  LogicVal? callExpectingLogic(
      List<NeoError> errors, List<Val> args, LTVal expected) {
    return resolveLogicExpression(errors, _makeScope(args), body, expected);
  }
}

class NativeFnVal extends FnVal {
  final Val? Function(List<NeoError>, List<Val>) _fn;

  NativeFnVal(super.args, super.returnType, this._fn, {super.restType});

  @override
  Val? call(List<NeoError> errors, List<Val> args) {
    return _fn(errors, args);
  }
}

// TODO: this hashcode/equality might be wrong, but in theory this won't be
// necessary at all since sym does type checking
class ListWithEqualityCompare {
  final List<Val> _list;

  ListWithEqualityCompare(this._list);

  @override
  bool operator ==(Object other) {
    if (other is ListWithEqualityCompare) {
      return ListEquality().equals(_list, other._list);
    }
    return false;
  }

  @override
  int get hashCode => ListEquality().hash(_list);
}

class MemoizedFnVal extends FnVal {
  final Val Function(List<NeoError>, List<Val>) compute;
  // This cache isn't for performance, it's so that every generic type
  // instantiation with the same parameters is the same object. This means logic
  // type equality is just object identicality.
  final Map<ListWithEqualityCompare, Val?> _cache = {};

  MemoizedFnVal(super.parameters, super.returnType, this.compute);

  @override
  Val? call(List<NeoError> errors, List<Val> args) {
    final cacheArgs = ListWithEqualityCompare(args);
    if (_cache.containsKey(cacheArgs)) {
      return _cache[cacheArgs];
    } else {
      final result = compute(errors, args);
      _cache[cacheArgs] = result;
      return result;
    }
  }
}

class LogicFunctionVal extends Val {
  @override
  final type = LogicFunctionType();
  final LogicFunctionExpression decl;
  final VariableScope capturedScope;

  LogicFunctionVal(this.decl, VariableScope capturedScope)
      : capturedScope = VariableScope.of(capturedScope);

  LTVal? getReturnType() {
    if (decl.returnType != null) {
      // TODO: ideally we would avoid computing the return type in advance and
      // computeConditionAssignments would be able to return whatever
      // That probably can't happen until logic types are removed from the generator
      final typeExp = (decl.returnType as LogicIO).type;
      final errors = <NeoError>[];
      final type =
          resolveBasicExpression<LTVal>(errors, capturedScope, typeExp)!;
      assert(errors.isEmpty);
      return type;
    } else {
      return null;
    }
  }

  Conditional call(
      List<NeoError> errors, List<LogicVal> args, LogicVal? retVal) {
    final scope = VariableScope.of(capturedScope);
    for (final [decl, arg] in IterableZip([decl.args, args])) {
      decl as LogicIO;
      scope[decl.name] = arg as LogicVal;
    }
    return computeConditionalAssignments(errors, scope, decl.body, retVal);
  }

  @override
  Val? operation(Operator op, Val other) {
    return null;
  }

  @override
  Val? unaryOperation(Operator op) {
    return null;
  }

  @override
  Val? getField(String name) {
    return null;
  }
}

Val? resolveParameterizableTypeDeclaration(List<NeoError> errors,
    VariableScope fileScope, ParameterizableType declaration) {
  final parameters = declaration.parameters.parameters;

  Val instantiate(List<NeoError> instantiateErrors, List<Val> args) {
    final namedParameters =
        args.mapIndexed((i, v) => (parameters[i].name.value, v)).toList();
    final scope = Map.of(fileScope);
    for (final (i, arg) in args.indexed) {
      scope[parameters[i].name.value] = arg;
    }
    return switch (declaration) {
      ParsedUnion() => LogicUnionType.fromParsed(
          instantiateErrors, scope, declaration, namedParameters),
      ParsedStruct() => LogicStructType.fromParsed(
          instantiateErrors, scope, declaration, namedParameters),
      ParsedInterface() => InterfaceReferenceVal.fromParsed(
          instantiateErrors, scope, declaration, namedParameters),
    };
  }

  if (parameters.isEmpty) {
    // If there are no paraemeters, we just instantiate the type here and return it
    return instantiate(errors, []);
  } else {
    final (resolved, hasInvalidParameter) =
        resolveParams(errors, declaration.parameters.parameters);

    return hasInvalidParameter
        ? null
        : MemoizedFnVal(
            resolved,
            declaration is ParsedInterface
                ? InterfaceReferenceType()
                : LTType(),
            instantiate);
  }
}

mixin UserDefinedType on Val {
  String get name;
  List<(String, Val)> get parameters;

  String get nameWithParameters => parameters.isEmpty
      ? name
      : "$name(${parameters.map((e) => "${e.$1} = ${e.$2}").join(", ")})";
}

class NativeMethodVal extends NativeFnVal {
  final Val self;

  NativeMethodVal(this.self, List<(String, MetaType)> args, MetaType returnType,
      Val Function(Val, List<Val>) fn)
      : super(args, returnType, (_, args) => fn(self, args));
}

class UnionVarientVar extends FnVal {
  final LogicUnionType base;
  final int tagVal;
  final LTVal? dataType;

  UnionVarientVar(this.base, this.tagVal, this.dataType)
      : super([if (dataType != null) ("data", LogicValType(dataType))],
            LogicValType(base));

  @override
  Val? call(List<NeoError> errors, List<Val> args) {
    final tagLogic = Const(tagVal, width: base.tagWidth);

    final Logic dataLogic;
    // TODO: unused logic bits don't necessarily need to be driven to zero
    if (dataType == null) {
      dataLogic = Const(0, width: base.dataWidth);
    } else {
      final data = args[0] as LogicVal;
      if (data.logicType != dataType) {
        throw [
          ArgumentInvariantFailure(0,
              'Unexpected logic type "${data.typeString}", expected "${dataType!.logicTypeString}".')
        ];
      } else {
        dataLogic = data.logic.zeroExtend(base.dataWidth);
      }
    }
    return UnionInstance._fromParts(base, tagLogic, dataLogic);
  }
}

// TODO: this, and many other vals need proper toString overrides
class ModuleReferenceVal extends FnVal {
  final ParsedModule module;
  final VariableScope _fileScope;

  ModuleReferenceVal(
      this.module, this._fileScope, List<(String, MetaType)> parameters)
      : super._(parameters.map((e) => e.$1).toList(),
            ModuleReferenceType(parameters.map((e) => e.$2).toList()));

  @override
  ModuleInstanceVal call(List<NeoError> errors, List<Val> args) {
    final newScope = Map.of(_fileScope);

    for (final (i, parameter) in args.indexed) {
      final name = argNames[i];
      newScope[name] = parameter;
    }

    return ModuleInstanceVal(errors, module, newScope);
  }
}

typedef InterfaceFields = Map<String, ({bool isOut, LogicVal logic})>;

class InterfaceReferenceVal extends Val with UserDefinedType {
  @override
  final MetaType type = InterfaceReferenceType();
  @override
  final String name;
  @override
  final List<(String, Val)> parameters;
  @override
  // This is a bit of a lie as there is one interface type, not one for each
  // interface. However, to users it appears that each one is its own type.
  String get typeString => "interface $nameWithParameters";

  final Map<String, ({bool isOut, LTVal type})> fields;

  InterfaceReferenceVal(this.fields, this.name, this.parameters);

  factory InterfaceReferenceVal.fromParsed(
      List<NeoError> errors,
      VariableScope scope,
      ParsedInterface parsed,
      List<(String, Val)> parameters) {
    final fields = <String, ({bool isOut, LTVal type})>{};
    for (final field in parsed.fields) {
      final type = resolveBasicExpression<LTVal>(errors, scope, field.type);
      if (type != null) {
        fields[field.name] = (isOut: field.isOut, type: type);
      }
    }

    return InterfaceReferenceVal(fields, parsed.name, parameters);
  }

  (PairInterface, InterfaceFields) _instantiateFields(String instanceName) {
    final intf = PairInterface();
    final instantiatedFields = fields.map((k, v) => MapEntry(
        k, (isOut: v.isOut, logic: v.type.instantiate("${instanceName}_$k"))));
    for (final field in instantiatedFields.values) {
      // ignore: invalid_use_of_protected_member
      intf.setPorts([
        field.logic.logic
      ], [
        field.isOut ? PairDirection.fromProvider : PairDirection.fromConsumer
      ]);
    }
    return (intf, instantiatedFields);
  }

  (InterfaceInstanceVal, InterfaceInstanceVal) instantiatePair(
      Module mod, bool isConsumer, String instanceName) {
    // TODO: This works, but it creates duplicate wires. Ideally, there would be
    // a single external interface that both internal interfaces clone from,
    // instead of having two external interfaces that are just wired together
    final (external, externalFields) = _instantiateFields(instanceName);
    final (internal, internalFields) = _instantiateFields(instanceName);

    internal.pairConnectIO(
        mod, external, isConsumer ? PairRole.consumer : PairRole.provider);

    return (
      _instantiate(isConsumer, this, internalFields, internal),
      _instantiate(!isConsumer, this, externalFields, external)
    );
  }

  // This is a separate method so that DecoupledInterface can override it
  InterfaceInstanceVal _instantiate(bool isConsumer, InterfaceReferenceVal ref,
      InterfaceFields fields, PairInterface rohdInterface) {
    return InterfaceInstanceVal._(isConsumer, this, fields, rohdInterface);
  }

  @override
  Val? getField(String name) {
    return null;
  }

  @override
  Val? operation(Operator op, Val other) {
    return null;
  }

  @override
  Val? unaryOperation(Operator op) {
    return null;
  }
}

class InterfaceInstanceVal extends Val {
  @override
  final type = InterfaceInstanceType();
  final PairInterface interface;
  final bool isConsumer;
  final InterfaceFields fields;
  final InterfaceReferenceVal ref;

  InterfaceInstanceVal._(
      this.isConsumer, this.ref, this.fields, this.interface);

  @override
  Val? operation(Operator op, Val other) {
    return null;
  }

  @override
  Val? unaryOperation(Operator op) {
    return null;
  }

  @override
  Val? getField(String name) {
    return fields[name]?.logic;
  }

  void connectTo(Module mod, InterfaceInstanceVal other) {
    for (final field in fields.entries) {
      final a = field.value;
      final b = other.fields[field.key]!;
      if (a.isOut ^ !isConsumer) {
        b.logic.logic.gets(a.logic.logic);
      } else {
        a.logic.logic.gets(b.logic.logic);
      }
    }
  }

  static NativeFnVal makeConnectFn(Module mod) {
    return NativeFnVal(
        [("a", InterfaceInstanceType()), ("b", InterfaceInstanceType())],
        VoidType(), (_, List<Val> args) {
      // (src/dst interchangable)
      final src = args[0] as InterfaceInstanceVal;
      final dst = args[1] as InterfaceInstanceVal;
      // TODO: check that interface name is the same?
      if (!MapEquality().equals(src.ref.fields, dst.ref.fields)) {
        throw [
          ArgumentInvariantFailure(1, "interfaces must have the same fields")
        ];
      }
      src.connectTo(mod, dst);
      return null;
    });
  }
}

class NatVal extends Val {
  @override
  final type = NatType();
  final int value;

  NatVal(this.value);

  @override
  Val? operation(Operator op, Val other) {
    if (other is NatVal) {
      switch (op) {
        case Operator.plus:
          return NatVal(value + other.value);
        case Operator.minus:
          return NatVal(value - other.value);
        case Operator.multiply:
          return NatVal(value * other.value);
        case Operator.divide:
          return NatVal(value ~/ other.value);
        case Operator.modulo:
          return NatVal(value % other.value);
        case Operator.lessThan:
          return NatVal(value < other.value ? 1 : 0);
        case Operator.lessThanOrEqual:
          return NatVal(value <= other.value ? 1 : 0);
        case Operator.greaterThan:
          return NatVal(value > other.value ? 1 : 0);
        case Operator.greaterThanOrEqual:
          return NatVal(value >= other.value ? 1 : 0);
        case Operator.equal:
          return NatVal(value == other.value ? 1 : 0);
        case Operator.notEqual:
          return NatVal(value != other.value ? 1 : 0);
        default:
          return null;
      }
    }
    return null;
  }

  @override
  Val? unaryOperation(Operator op) {
    return null;
  }

  @override
  Val? getField(String name) {
    return switch (name) {
      "toBits" => NativeFnVal(
          [("width", NatType())],
          LogicValType(null),
          (_, args) =>
              Bits._fromLogic(Const(value, width: (args[0] as NatVal).value))),
      "toInt" => NativeFnVal(
          [("width", NatType())],
          LogicValType(null),
          (_, args) =>
              Int._fromLogic(Const(value, width: (args[0] as NatVal).value))),
      _ => null,
    };
  }

  @override
  operator ==(Object other) {
    return other is NatVal && other.value == value;
  }

  @override
  int get hashCode => value.hashCode;

  @override
  String toString() => value.toString();
}

// This is just a dummy value in the generator, the validator performs all timing checks
class LogicTimingVal extends Val {
  @override
  final type = LogicTimingType();

  LogicTimingVal();

  @override
  Val? operation(Operator op, Val other) {
    if (other is NatVal && op == Operator.plus) {
      return this;
    }
    return null;
  }

  @override
  Val? unaryOperation(Operator op) {
    return null;
  }

  @override
  Val? getField(String name) {
    return null;
  }
}

class BoolVal extends Val {
  final bool value;
  @override
  final type = BoolType();

  BoolVal(this.value);

  @override
  Val? operation(Operator op, Val other) {
    if (other is BoolVal) {
      switch (op) {
        case Operator.and:
          return BoolVal(value && other.value);
        case Operator.or:
          return BoolVal(value || other.value);
        case Operator.equal:
          return BoolVal(value == other.value);
        case Operator.notEqual:
          return BoolVal(value != other.value);
        default:
          return null;
      }
    }
    return null;
  }

  @override
  Val? unaryOperation(Operator op) {
    if (op == Operator.not) {
      return BoolVal(!value);
    }
    return null;
  }

  @override
  Val? getField(String name) {
    return switch (name) {
      "toBits" => NativeMethodVal(
          this,
          [],
          LogicValType(LogicBitsType(1)),
          (self, _) => Bits._fromLogic(
              Const((self as BoolVal).value ? 1 : 0, width: 1))),
      _ => null,
    };
  }

  @override
  operator ==(Object other) {
    return other is BoolVal && other.value == value;
  }

  @override
  int get hashCode => value.hashCode;

  @override
  String toString() => value.toString();
}

class LogicBitsType extends LTVal {
  @override
  final int width;

  LogicBitsType(this.width);

  @override
  String get logicTypeString => 'Bits($width)';

  @override
  Bits instantiate(String? name) {
    return Bits._(this, name: name);
  }

  @override
  Bits instantiateFromLogic(Logic logic) {
    assert(logic.width == width);
    return Bits._fromLogic(logic, type: this);
  }

  @override
  Val? operation(Operator op, Val other) {
    return null;
  }

  @override
  Val? unaryOperation(Operator op) {
    return null;
  }

  @override
  operator ==(Object other) {
    // TODO: how to handle bits/int interop? Currently == is treated like 'is',
    // so int == bits is true but not vice versa. Seems like this is okay, but
    // == should probably be associative so operator overloading is probably a
    // bad choice.
    return other is LogicBitsType &&
        other is! LogicIntType &&
        other.width == width;
  }

  @override
  int get hashCode => width.hashCode;
}

class LogicIntType extends LogicBitsType {
  LogicIntType(super.width);

  @override
  String get logicTypeString => 'Int($width)';

  @override
  Int instantiate(String? name) {
    return Int._(this, name: name);
  }

  @override
  Int instantiateFromLogic(Logic logic) {
    assert(logic.width == width);
    return Int._fromLogic(logic, type: this);
  }

  @override
  operator ==(Object other) {
    return other is LogicBitsType && other.width == width;
  }

  @override
  int get hashCode => width.hashCode;
}

class LogicClockType extends LTVal {
  @override
  int get width => 1;

  @override
  String get logicTypeString => 'Clock';

  @override
  LogicVal instantiate(String? name) {
    return Clock._(this, name: name);
  }

  @override
  LogicVal instantiateFromLogic(Logic logic) {
    assert(logic.width == 1);
    return Clock._fromLogic(logic, type: this);
  }

  @override
  Val? operation(Operator op, Val other) {
    return null;
  }

  @override
  Val? unaryOperation(Operator op) {
    return null;
  }

  @override
  operator ==(Object other) {
    return other is LogicClockType;
  }

  @override
  int get hashCode => runtimeType.hashCode;
}

class LogicEnumValType extends LTVal {
  // An enum val's type is parameterized by the enum it refers to
  final ParsedEnum enumRef;

  @override
  final int width;

  @override
  String get logicTypeString => 'enum ${enumRef.name}';

  LogicEnumValType(this.enumRef)
      : width = enumRef.values.values.fold(0, max).bitLength;

  @override
  LogicVal instantiate(String? name) {
    return EnumVal._(this, name: name);
  }

  @override
  LogicVal instantiateFromLogic(Logic logic) {
    assert(logic.width == width);
    return EnumVal._fromLogic(this, logic);
  }

  @override
  Val? operation(Operator op, Val other) {
    return null;
  }

  @override
  Val? unaryOperation(Operator op) {
    return null;
  }

  @override
  Val? getField(String name) {
    final fromSuper = super.getField(name);
    if (fromSuper != null) {
      return fromSuper;
    }

    final enumVal = enumRef.values[name];
    if (enumVal != null) {
      return instantiateFromLogic(Const(enumVal, width: width));
    } else {
      return null;
    }
  }

  @override
  operator ==(Object other) {
    return other is LogicEnumValType && other.enumRef == enumRef;
  }

  @override
  int get hashCode => enumRef.hashCode;
}

class LogicUnionType extends LTVal with UserDefinedType {
  @override
  final String name;
  @override
  final List<(String, Val)> parameters;
  final Map<String, (int, LTVal?)> variants;
  final int dataWidth;
  final int tagWidth;
  final bool hasMultipleDataVariants;
  @override
  int get width => dataWidth + tagWidth;
  @override
  String get logicTypeString => 'union $nameWithParameters';

  LogicUnionType(this.name, this.variants, this.parameters)
      : dataWidth = variants.values.map((e) => e.$2?.width ?? 0).fold(0, max),
        // TODO: What happens when there's one variant?
        tagWidth = (variants.length - 1).bitLength,
        hasMultipleDataVariants =
            variants.values.where((e) => e.$2 != null).length > 1;

  factory LogicUnionType.fromParsed(List<NeoError> errors, VariableScope scope,
      ParsedUnion union, List<(String, Val)> parameters) {
    final Map<String, (int, LTVal?)> variants = {};
    for (final (i, (name, exp)) in union.variants.indexed) {
      LTVal? dataType;
      if (exp != null) {
        dataType = resolveBasicExpression<LTVal>(errors, scope, exp);
      }
      variants[name] = (i, dataType);
    }
    return LogicUnionType(union.name, variants, parameters);
  }

  @override
  UnionInstance instantiate(String? name) {
    return UnionInstance._(this, name: name);
  }

  @override
  UnionInstance instantiateFromLogic(Logic logic) {
    assert(width == logic.width);
    final tag = Logic(width: tagWidth, name: "tag")
      ..gets(logic.slice(tagWidth - 1, 0));
    final data = Logic(width: dataWidth, name: "data")
      ..gets(logic.slice(width - 1, tagWidth));
    return UnionInstance._fromParts(this, tag, data, name: logic.name);
  }

  // We have to override makeOutput so that we return a Union instead of a normal logic
  @override
  ({UnionInstance extern, UnionInstance intern}) instantiateOutput(
      Module mod, String name) {
    final newInstance = instantiate(name);
    // ignore: invalid_use_of_protected_member
    final outLogic = mod.addOutput(name, width: width);
    outLogic <= newInstance.logic;
    return (extern: instantiateFromLogic(outLogic), intern: newInstance);
  }

  @override
  Val? operation(Operator op, Val other) {
    return null;
  }

  @override
  Val? unaryOperation(Operator op) {
    return null;
  }

  @override
  UnionVarientVar? getField(String name) {
    final variant = variants[name];
    if (variant != null) {
      return UnionVarientVar(this, variant.$1, variant.$2);
    } else {
      return null;
    }
  }
}

class LogicStructType extends LTVal with UserDefinedType {
  @override
  final String name;
  @override
  final List<(String, Val)> parameters;
  final Map<String, LTVal> fields;
  final Map<String, Expression> getters;
  final VariableScope fileScope;

  @override
  String get logicTypeString => 'struct $nameWithParameters';

  LogicStructType.fromParsed(List<NeoError> errors, this.fileScope,
      ParsedStruct struct, this.parameters)
      : name = struct.name,
        fields = {},
        getters = {} {
    // TODO: make fields/getters accessible as invalid to prevent double errors?
    for (final e in struct.fields.entries) {
      final type = resolveBasicExpression<LTVal>(errors, fileScope, e.value);
      if (type != null) {
        fields[e.key] = type;
      }
    }

    // We create a test instance to check the getters
    final testInstance = instantiate(null);
    for (final e in struct.getters.entries) {
      final expectedType =
          resolveBasicExpression<LTVal>(errors, fileScope, e.value.type);
      if (expectedType != null) {
        final testResult = resolveLogicExpression(
            errors,
            {...fileScope, "this": testInstance, ...(testInstance).fields},
            e.value.getter,
            expectedType);
        if (testResult != null) {
          // If the type check passes, we can add the getter
          getters[e.key] = e.value.getter;
        }
      }
    }
  }

  @override
  int get width => fields.values.fold(0, (acc, e) => acc + e.width);

  @override
  StructInstance instantiate(String? name) {
    return StructInstance._(this, name: name);
  }

  @override
  StructInstance instantiateFromLogic(Logic logic, {bool nameWires = false}) {
    assert(logic.width == width);

    int currentWidth = 0;
    final Map<String, LogicVal> logicFields = fields.map((name, type) {
      var sliced = logic.slice(currentWidth + type.width - 1, currentWidth);
      final element = type.instantiate(nameWires ? "${logic.name}_$name" : null)
        ..logic.gets(sliced);
      currentWidth += type.width;
      return MapEntry(name, element);
    });
    return StructInstance._fromLogic(this, logicFields, logic);
  }

  // This override is so that the individual wires are named
  @override
  ({LogicVal extern, LogicVal intern}) instantiateInput(
      Module mod, String name) {
    final extern = instantiate(null);
    // ignore: invalid_use_of_protected_member
    final logic = mod.addInput(name, extern.logic, width: width);
    final intern = instantiateFromLogic(logic, nameWires: true);
    return (extern: extern, intern: intern);
  }

  // We have to override makeOutput so that we return a LogicStructure instead of a normal logic
  @override
  ({StructInstance extern, StructInstance intern}) instantiateOutput(
      Module mod, String name) {
    final newLogic = instantiate(name);
    // ignore: invalid_use_of_protected_member
    final outLogic = mod.addOutput(name, width: width);
    outLogic <= newLogic.logic;
    return (extern: instantiateFromLogic(outLogic), intern: newLogic);
  }

  @override
  Val? operation(Operator op, Val other) {
    return null;
  }

  @override
  Val? unaryOperation(Operator op) {
    return null;
  }
}

class LogicTupleType extends LTVal {
  final List<LTVal> elements;

  @override
  final int width;

  @override
  String get logicTypeString =>
      'Tuple(${elements.map((e) => e.logicTypeString).join(", ")})';

  LogicTupleType(this.elements)
      : width = elements.fold(0, (acc, e) => acc + e.width);

  @override
  Tuple instantiate(String? name) {
    return Tuple._(this, name: name);
  }

  @override
  Tuple instantiateFromLogic(Logic logic) {
    assert(logic.width == width);

    int currentWidth = 0;
    final List<LogicVal> logicElements = [];
    for (final element in elements) {
      final sliced =
          logic.slice(currentWidth + element.width - 1, currentWidth);
      final logicElement = element.instantiate("${logic.name}_$element")
        ..logic.gets(sliced);
      logicElements.add(logicElement);
      currentWidth += element.width;
    }
    return Tuple._fromFields(this, logicElements, logic.name);
  }

  // We have to override makeOutput so that we return a LogicStructure instead of a normal logic
  @override
  ({Tuple extern, Tuple intern}) instantiateOutput(Module mod, String name) {
    final newLogic = instantiate(name);
    // ignore: invalid_use_of_protected_member
    final outLogic = mod.addOutput(name, width: width);
    outLogic <= newLogic.logic;
    return (extern: instantiateFromLogic(outLogic), intern: newLogic);
  }

  @override
  Val? operation(Operator op, Val other) {
    return null;
  }

  @override
  Val? unaryOperation(Operator op) {
    return null;
  }

  @override
  operator ==(Object other) {
    return other is LogicTupleType &&
        ListEquality().equals(elements, other.elements);
  }

  @override
  int get hashCode => ListEquality().hash(elements);
}

class LogicArrayType extends LTVal {
  final LTVal elementType;
  final int length;

  LogicArrayType(this.elementType, this.length);

  @override
  int get width => elementType.width * length;

  @override
  String get logicTypeString =>
      'Array(${elementType.logicTypeString}, $length)';

  @override
  Array instantiate(String? name) {
    return Array._(this, name: name);
  }

  @override
  Array instantiateFromLogic(Logic logic) {
    assert(logic.width == width);
    if (logic is LogicArray && logic.elementWidth == elementType.width) {
      return Array._fromLogic(this, logic);
    }
    final newLogic = instantiate(null);
    newLogic.logic <= logic;
    return newLogic;
  }

  @override
  ({Array extern, Array intern}) instantiateInput(Module mod, String name) {
    final extern = instantiate(null);
    // ignore: invalid_use_of_protected_member
    final baseLogic = mod.addInputArray(name, extern.logic,
        dimensions: [length], elementWidth: elementType.width);
    final intern = instantiateFromLogic(baseLogic);
    return (extern: extern, intern: intern);
  }

  @override
  ({Array extern, Array intern}) instantiateOutput(Module mod, String name) {
    // ignore: invalid_use_of_protected_member
    final baseLogic = mod.addOutputArray(name,
        dimensions: [length], elementWidth: elementType.width);
    final val = instantiateFromLogic(baseLogic);
    return (extern: val, intern: val);
  }

  @override
  Val? operation(Operator op, Val other) {
    return null;
  }

  @override
  Val? unaryOperation(Operator op) {
    return null;
  }

  @override
  operator ==(Object other) {
    return other is LogicArrayType &&
        other.length == length &&
        other.elementType == elementType;
  }

  @override
  int get hashCode => Object.hash(elementType, length);
}

sealed class LogicVal extends Val {
  LogicVal._(final LTVal logicType, this.logic)
      : type = LogicValType(logicType);

  @override
  final LogicValType type;

  LTVal get logicType => type.logicType!;

  final Logic logic;
  String? get name => logic.name;
  int get width => logic.width;

  @override
  bool isTypeEquivalent(Val other) {
    if (other is LogicVal) {
      return logicType == other.logicType;
    }
    return false;
  }

  bool assignFrom(LogicVal other) {
    if (other.isTypeEquivalent(this)) {
      logic <= other.logic;
      return true;
    }
    return false;
  }

  Conditional? conditionalAssignFrom(LogicVal other) {
    if (other.isTypeEquivalent(this)) {
      return logic < other.logic;
    }
    return null;
  }

  @override
  LogicVal index(int i) {
    throw IndexFailureReason.notArray;
  }

  @override
  Val? getField(String name) {
    return switch (name) {
      "castTo" => NativeMethodVal(
            this, [("desired", LTType())], LogicValType(null), (self, args) {
          final desired = args[0] as LTVal;
          if (desired.width == width) {
            return desired.instantiateFromLogic(logic);
          } else {
            throw [
              ArgumentInvariantFailure(0,
                  "width of desired type must equal width of current type (got ${desired.width}, expected $width)")
            ];
          }
        }),
      _ => null,
    };
  }
}

class Bits extends LogicVal {
  Bits._(LogicBitsType type, {String? name})
      : super._(type, Logic(width: type.width, name: name));
  Bits._fromLogic(Logic logic, {LogicBitsType? type})
      : super._(type ?? LogicBitsType(logic.width), logic);

  final _operations = <Operator, Function(Logic, Logic)>{
    Operator.and: (a, b) => a & b, // Limited to 1 bit only (see below)
    Operator.or: (a, b) => a | b, // Limited to 1 bit only (see below)
    Operator.bitAnd: (a, b) => a & b,
    Operator.bitOr: (a, b) => a | b,
    Operator.bitXor: (a, b) => a ^ b,
    Operator.bitNot: (a, b) => ~a,
    Operator.leftShift: (a, b) => a << b,
    Operator.rightShift: (a, b) => a >>> b,
    Operator.rightShiftArithmetic: (a, b) => a >> b,
    Operator.equal: (a, b) => a.eq(b),
    Operator.notEqual: (a, b) => a.neq(b),
    Operator.cat: (a, b) => [a, b].concat(),
  };
  static const _variableWidthOperations = {
    Operator.cat,
    Operator.leftShift,
    Operator.rightShift,
    Operator.rightShiftArithmetic,
  };

  @override
  Bits? operation(Operator op, Val other) {
    if (other is Bits) {
      if (!_variableWidthOperations.contains(op) && other.width != width) {
        return null;
      }
      if ((op == Operator.and || op == Operator.or) && width != 1) {
        return null;
      }
      if (!_operations.containsKey(op)) {
        return null;
      }
      final result = _operations[op]!(logic, other.logic);
      return Bits._fromLogic(result);
    }
    return null;
  }

  final _unaryOperations = <Operator, Function(Logic)>{
    Operator.bitNot: (a) => ~a,
    Operator.not: (a) => ~a.or(),
    Operator.bitAnd: (a) => a.and(),
    Operator.bitOr: (a) => a.or(),
    Operator.bitXor: (a) => a.xor(),
  };

  @override
  Bits? unaryOperation(Operator op) {
    if (_unaryOperations.containsKey(op)) {
      final result = _unaryOperations[op]!(logic);
      return Bits._fromLogic(result);
    }
    return null;
  }

  @override
  Val? getField(String name) {
    return super.getField(name) ??
        switch (name) {
          "repeat" => NativeMethodVal(
              this,
              [("count", NatType())],
              LogicValType(null),
              (self, args) => Bits._fromLogic(
                  (self as Bits).logic.replicate((args[0] as NatVal).value))),
          "zextend" => NativeMethodVal(
                this, [("width", NatType())], LogicValType(null), (self, args) {
              self as Bits;
              final desiredWidth = (args[0] as NatVal).value;
              if (desiredWidth < self.width) {
                throw [
                  ArgumentInvariantFailure(
                      0, "extended width can't be less than current width")
                ];
              }
              final newLogic = self.logic.zeroExtend(desiredWidth);
              return switch (this) {
                Int() => Int._fromLogic(newLogic),
                _ => Bits._fromLogic(newLogic),
              };
            }),
          "asInt" => NativeMethodVal(
              this,
              [],
              LogicValType(LogicIntType(width)),
              (self, args) => Int._fromLogic((self as Bits).logic)),
          _ => null,
        };
  }
}

class Int extends Bits {
  Int._(LogicIntType type, {String? name})
      : super._fromLogic(Logic(width: type.width, name: name), type: type);
  Int._fromLogic(super.logic, {LogicIntType? type})
      : super._fromLogic(type: type ?? LogicIntType(logic.width));

  final _intOperations = <Operator, Function(Logic, Logic)>{
    Operator.plus: (a, b) => a + b,
    Operator.minus: (a, b) => a - b,
    Operator.multiply: (a, b) => a * b,
    Operator.divide: (a, b) => a / b,
    Operator.modulo: (a, b) => a % b,
    Operator.lessThan: (a, b) => a.lt(b),
    Operator.lessThanOrEqual: (a, b) => a.lte(b),
    Operator.greaterThan: (a, b) => a > b,
    Operator.greaterThanOrEqual: (a, b) => a >= b,
  };

  @override
  Bits? operation(Operator op, Val other) {
    if (other is Int &&
        other.width == width &&
        _intOperations.containsKey(op)) {
      final result = _intOperations[op]!(logic, other.logic);
      if (result.width == 1) {
        // Comparisons return a single bit, which shouldn't be an int
        return Bits._fromLogic(result);
      } else {
        return Int._fromLogic(result);
      }
    }

    // An Int supports all the operations that Bits supports
    final superResult = super.operation(op, other);
    if (superResult == null) {
      return null;
    } else if (superResult.width > 1 && other is Int) {
      // Operations with other Ints that don't resolve to a bool should be an Int
      return Int._fromLogic(superResult.logic);
    } else {
      return superResult;
    }
  }

  @override
  Val? getField(String name) {
    NativeMethodVal signedCompare(Logic Function(Logic a, Logic b) comp) =>
        NativeMethodVal(this, [("other", LogicValType(LogicIntType(width)))],
            LogicValType(LogicBitsType(1)), (self, args) {
          final a = (self as LogicVal).logic;
          final b = (args[0] as LogicVal).logic;
          final sa = a.slice(width - 1, width - 1);
          final sb = b.slice(width - 1, width - 1);
          return Bits._fromLogic(comp(a, b) ^ sa ^ sb);
        });
    return switch (name) {
      "sextend" => NativeMethodVal(
            this, [("width", NatType())], LogicValType(null), (self, args) {
          self as Bits;
          final desiredWidth = (args[0] as NatVal).value;
          if (desiredWidth < self.width) {
            throw [
              ArgumentInvariantFailure(
                  0, "extended width can't be less than current width")
            ];
          }
          final newLogic = self.logic.signExtend(desiredWidth);
          return Int._fromLogic(newLogic);
        }),
      "slt" => signedCompare((a, b) => a.lt(b)),
      "slte" => signedCompare((a, b) => a.lte(b)),
      "sgt" => signedCompare((a, b) => a.gt(b)),
      "sgte" => signedCompare((a, b) => a.gte(b)),
      _ => super.getField(name),
    };
  }
}

class Clock extends LogicVal {
  Clock._(LogicClockType type, {String? name})
      : super._(type, Logic(width: type.width, name: name));
  Clock._fromLogic(Logic logic, {LogicClockType? type})
      : super._(type ?? LogicClockType(), logic);

  @override
  Clock? operation(Operator op, Val other) {
    return null;
  }

  @override
  Clock? unaryOperation(Operator op) {
    return null;
  }
}

class EnumVal extends LogicVal {
  @override
  LogicEnumValType get logicType => super.logicType as LogicEnumValType;

  EnumVal._(LogicEnumValType type, {String? name})
      : super._(type, Logic(width: type.width, name: name));
  EnumVal._fromLogic(LogicEnumValType super.type, super.logic) : super._();

  @override
  Bits? operation(Operator op, Val other) {
    if (!isTypeEquivalent(other)) {
      return null;
    }
    other as EnumVal;
    if (op == Operator.equal) {
      return Bits._fromLogic(logic.eq(other.logic));
    } else if (op == Operator.notEqual) {
      return Bits._fromLogic(logic.neq(other.logic));
    }
    return null;
  }

  @override
  EnumVal? unaryOperation(Operator op) {
    return null;
  }
}

class UnionInstance extends LogicVal {
  @override
  LogicUnionType get logicType => super.logicType as LogicUnionType;

  @override
  LogicStructure get logic => super.logic as LogicStructure;

  final Map<String, LogicVal> _dataVariants = {};

  Logic get tagLogic => logic.elements[0];

  UnionInstance._(LogicUnionType type, {String? name})
      : this._fromParts(
            type,
            Logic(
                width: type.tagWidth,
                name: name != null ? "tag" : null),
            Logic(
                width: type.dataWidth,
                name: name != null ? "data" : null),
            name: name);
  UnionInstance._fromParts(LogicUnionType type, Logic tag, Logic data,
      {String? name})
      : super._(type, LogicStructure([tag, data], name: name));

  LogicVal? getDataVariant(String name) {
    if (!_dataVariants.containsKey(name)) {
      final type = logicType.variants[name]?.$2;
      if (type != null) {
        final dataLogic = logic.elements[1];
        final LogicVal newLogic;
        final sliced = dataLogic.slice(type.width - 1, 0);
        if (logicType.hasMultipleDataVariants) {
          // If there are multiple ways of interpreting the data, we want a
          // named wire for each of them for readability in generated SV
          final baseName = logic.name != null ? "${logic.name}_${dataLogic.name}" : dataLogic.name;
          newLogic = type.instantiate("${baseName}__variant_$name")
            ..logic.gets(sliced);
        } else {
          newLogic = type.instantiateFromLogic(sliced);
        }
        _dataVariants[name] = newLogic;
      } else {
        return null;
      }
    }
    return _dataVariants[name]!;
  }

  @override
  Bits? operation(Operator op, Val other) {
    return null;
  }

  @override
  Bits? unaryOperation(Operator op) {
    return null;
  }
}

class StructInstance extends LogicVal {
  @override
  LogicStructType get logicType => super.logicType as LogicStructType;

  final Map<String, LogicVal> fields;
  final Map<String, LogicVal> _getterCache = {};

  factory StructInstance._(LogicStructType type, {String? name}) {
    final fields = type.fields.map((fieldName, value) => MapEntry(fieldName,
        value.instantiate(name != null ? fieldName : null)));
    return StructInstance._fromFields(type, fields, name: name);
  }
  StructInstance._fromFields(LogicStructType type, this.fields, {String? name})
      : super._(type,
            LogicStructure(fields.values.map((x) => x.logic), name: name));
  StructInstance._fromLogic(LogicStructType type, this.fields, Logic logic)
      : super._(type, logic);

  @override
  Val? getField(String name) {
    final ret = fields[name] ?? _getterCache[name];
    if (ret != null) {
      return ret;
    }
    final getter = logicType.getters[name];
    if (getter != null) {
      // We type checked the getter at creation, so we can be sure it's valid
      final List<NeoError> errors = [];
      var result = resolveBasicExpression<LogicVal>(
          errors, {...logicType.fileScope, "this": this, ...fields}, getter)!;
      assert(errors.isEmpty);
      // TODO: do we always want to name getters?
      final namedResult = result.logicType.instantiate("${logic.name}_$name")
        ..logic.gets(result.logic);
      _getterCache[name] = namedResult;
      return namedResult;
    } else {
      return null;
    }
  }

  @override
  Bits? operation(Operator op, Val other) {
    return null;
  }

  @override
  Bits? unaryOperation(Operator op) {
    return null;
  }

  @override
  bool assignFrom(LogicVal other) {
    if (other.isTypeEquivalent(this)) {
      for (final e in fields.entries) {
        e.value.assignFrom((other as StructInstance).fields[e.key]!);
      }
      return true;
    }
    return false;
  }

  @override
  Conditional? conditionalAssignFrom(LogicVal other) {
    if (other.isTypeEquivalent(this)) {
      return ConditionalGroup(fields.entries
          .map((e) => e.value
              .conditionalAssignFrom((other as StructInstance).fields[e.key]!)!)
          .toList());
    }
    return null;
  }
}

class Tuple extends LogicVal {
  @override
  LogicTupleType get logicType => super.logicType as LogicTupleType;

  final List<LogicVal> values;

  Tuple(List<LogicVal> values, {String? name})
      : this._fromFields(
            LogicTupleType(values.map((e) => e.logicType).toList()),
            values,
            name);

  factory Tuple._(LogicTupleType type, {String? name}) {
    final values = type.elements
        .mapIndexed((i, e) => e.instantiate(name != null ? "$i" : null))
        .toList();
    return Tuple._fromFields(type, values, name);
  }

  Tuple._fromFields(LogicTupleType type, this.values, String? name)
      : super._(type, LogicStructure(values.map((x) => x.logic), name: name));

  @override
  Val? getField(String name) {
    final index = int.tryParse(name);
    if (index != null && index >= 0 && index < values.length) {
      return values[index];
    }
    return super.getField(name);
  }

  @override
  Bits? operation(Operator op, Val other) {
    return null;
  }

  @override
  Bits? unaryOperation(Operator op) {
    return null;
  }
}

class Array extends LogicVal {
  @override
  LogicArrayType get logicType => super.logicType as LogicArrayType;
  int get len => logicType.length;
  LTVal get elementType => logicType.elementType;

  @override
  LogicArray get logic => super.logic as LogicArray;

  Array._(LogicArrayType type, {String? name})
      : super._(type,
            LogicArray([type.length], type.elementType.width, name: name));
  Array._fromLogic(LogicArrayType super.type, LogicArray super.logic)
      : super._();

  @override
  LogicVal index(int i) {
    if (i < 0 || i >= len) {
      throw IndexFailureReason.outOfBounds;
    }
    return elementType.instantiateFromLogic(logic.elements[i]);
  }

  @override
  LogicVal? operation(Operator op, Val other) {
    return null;
  }

  @override
  LogicVal? unaryOperation(Operator op) {
    return null;
  }

  @override
  Val? getField(String name) {
    return switch (name) {
      "map" => NativeFnVal([("fn", LogicFunctionType())], LogicValType(null),
            (errors, args) {
          final fn = args[0] as LogicFunctionVal;

          final retType = fn.getReturnType()!;
          final newType = LogicArrayType(retType, len);
          final mapped = newType.instantiate("${logic.name}_mapped");
          final assignments = <Conditional>[];
          for (var i = 0; i < len; i++) {
            final retVal =
                retType.instantiateFromLogic(mapped.logic.elements[i]);
            assignments.add(fn.call(errors, [index(i)], retVal));
          }
          // The validator enforces that the mapping function has no external
          // assignments so it can execute unconditionally
          Combinational(assignments, name: "${logic.name}.map()");
          return mapped;
        }),
      "select" => NativeFnVal(
          [("index", LogicValType(LogicBitsType((len - 1).bitLength)))],
          LogicValType(elementType),
          // Waiting on https://github.com/intel/rohd/issues/484
          // Will result in cleaner SV generation
          (_, args) => elementType.instantiateFromLogic(
              logic.elements.selectIndex((args[0] as Bits).logic))),
      _ => super.getField(name),
    };
  }
}
