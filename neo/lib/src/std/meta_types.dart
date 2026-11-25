import 'package:collection/collection.dart';
import 'package:neo/src/error.dart';
import 'package:neo/src/std/values.dart';
import 'package:neo_parser/neo_parser.dart';
import 'package:meta/meta.dart';

sealed class MetaType {
  String get typeString;

  @mustBeOverridden
  @override
  bool operator ==(Object other);

  @mustBeOverridden
  @override
  int get hashCode;
}

class FnType extends MetaType {
  final List<MetaType?> args;
  // If provided, the function accepts any number (inlcuding 0) of extra args
  // Currently only used for Tuples
  final MetaType? restType;
  final MetaType? returnType;

  FnType(this.args, this.returnType, {this.restType});

  @override
  String get typeString =>
      '(${args.map((e) => e?.typeString ?? "any").join(', ')}${restType == null ? "" : ", ...${restType!.typeString}"}) -> ${returnType?.typeString ?? "any"}';

  @override
  bool operator ==(Object other) =>
      other is FnType &&
      other.runtimeType == runtimeType &&
      // TODO: check rest type here?
      (returnType == null || returnType == other.returnType) &&
      args.length == other.args.length &&
      args.indexed.every((e) => e.$2 == null || e.$2 == other.args[e.$1]);

  @override
  int get hashCode => args.length.hashCode;
}

class ModuleReferenceType extends FnType {
  ModuleReferenceType(List<MetaType> parameters)
      : super(parameters, ModuleInstanceType());

  @override
  List<MetaType> get args => super.args.map((e) => e!).toList();

  @override
  String get typeString =>
      'module(${args.map((e) => e.typeString).join(', ')})';

  @override
  bool operator ==(Object other) =>
      other is ModuleReferenceType &&
      const ListEquality().equals(other.args, args) &&
      other.returnType == returnType;

  @override
  int get hashCode => Object.hash(Object.hashAll(args), returnType);
}

class InterfaceReferenceType extends MetaType {
  InterfaceReferenceType();

  @override
  String get typeString => 'Interface';

  // We want to check based on identity as parameterized interfaces are created
  // by a memoized function, so all instances with the same parameters are the
  // same object
  @override
  bool operator ==(Object other) => identical(this, other);

  @override
  int get hashCode => identityHashCode(this);
}

class BoolType implements MetaType {
  @override
  String get typeString => 'Bool';

  @override
  bool operator ==(Object other) => other is BoolType;

  @override
  int get hashCode => runtimeType.hashCode;
}

class NatType implements MetaType {
  @override
  String get typeString => 'Nat';

  @override
  bool operator ==(Object other) => other is NatType;

  @override
  int get hashCode => runtimeType.hashCode;
}

class LTType extends MetaType {
  @override
  String get typeString => 'LogicType';

  @override
  bool operator ==(Object other) => other is LTType;

  @override
  int get hashCode => runtimeType.hashCode;
}

class LogicValType extends MetaType {
  final LTVal? logicType;

  LogicValType(this.logicType);

  @override
  String get typeString =>
      // TODO: This formatting could probably be better
      // Will refine when syntax for declaring logic types is decided
      'Logic${logicType != null ? "(${logicType!.logicTypeString})" : ""}';

  @override
  bool operator ==(Object other) =>
      other is LogicValType &&
      (other.logicType == null || logicType == other.logicType);

  @override
  int get hashCode => runtimeType.hashCode;
}

class ModuleInstanceType extends MetaType {
  // TODO: what information do we need to store here?
  // For now we can just treat all module instances as the same type, but in the
  // future we want to be able to require implementation of a certain interface

  @override
  String get typeString => "ModuleInstance";

  @override
  bool operator ==(Object other) => other is ModuleInstanceType;

  @override
  int get hashCode => runtimeType.hashCode;
}

class InterfaceInstanceType extends MetaType {
  @override
  String get typeString => "InterfaceInstance";

  @override
  // We rely on arg invariants to ensure that the fields are the same
  bool operator ==(Object other) => other is InterfaceInstanceType;

  @override
  int get hashCode => runtimeType.hashCode;
}

class LogicTimingType implements MetaType {
  @override
  String get typeString => 'Timing';

  @override
  bool operator ==(Object other) => other is LogicTimingType;

  @override
  int get hashCode => runtimeType.hashCode;
}

class LogicFunctionType extends MetaType {
  @override
  String get typeString => 'LogicFunction';

  @override
  bool operator ==(Object other) => other is LogicFunctionType;

  @override
  int get hashCode => runtimeType.hashCode;
}

class VoidType extends MetaType {
  @override
  String get typeString => "Void";

  @override
  bool operator ==(Object other) => other is VoidType;

  @override
  int get hashCode => runtimeType.hashCode;
}

(List<(String, MetaType)>, bool) resolveParams(
    List<NeoError> errors, List<ParameterDeclaration> parameters) {
  final List<(String, MetaType)> resolved = [];
  bool hasInvalidParameter = false;
  for (final param in parameters) {
    final resolvedType = resolveMetaType(errors, param.type);
    if (resolvedType == null) {
      hasInvalidParameter = true;
    } else {
      resolved.add((param.name.value, resolvedType));
    }
  }
  return (resolved, hasInvalidParameter);
}

MetaType? resolveMetaType(List<NeoError> errors, IdentifierExpression exp) {
  switch (exp.value) {
    case 'Nat':
      return NatType();
    case 'LogicType':
      return LTType();
    case 'Timing':
      return LogicTimingType();
    default:
      errors.add(UnknownType(exp));
      return null;
  }
}
