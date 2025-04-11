import 'package:collection/collection.dart';
import 'package:meta/meta.dart';
import 'package:neo/src/sym/entity.dart';
import 'package:neo/src/sym/error.dart';
import 'package:neo_parser/neo_parser.dart';

String getGenericTypeName<T extends Entity>() {
  final typeMap = {
    NatEntity: 'Nat',
    LogicTypeEntity: 'LogicType',
    LogicValEntity: 'LogicVal',
    FunctionEntity: 'Function',
    ModuleInstanceEntity: 'ModuleInstance',
    LogicTimingEntity: 'LogicTiming',
    InterfaceReferenceEntity: 'InterfaceReference',
    InterfaceInstanceEntity: 'InterfaceInstance',
  };

  return typeMap[T]!;
}

sealed class MetaType {
  String get typeString;

  @mustBeOverridden
  @override
  bool operator ==(Object other);

  @mustBeOverridden
  @override
  int get hashCode;
}

class FnType implements MetaType {
  final List<MetaType> args;
  // If provided, the function accepts any number (inlcuding 0) of extra args
  // Currently only used for Tuples
  final MetaType? restType;
  final MetaType returnType;

  FnType(this.args, this.returnType, {this.restType});

  @override
  String get typeString =>
      '(${args.map((e) => e.typeString).join(', ')}${restType == null ? "" : ", ...${restType!.typeString}"}) -> ${returnType.typeString}';

  // TODO: Need to figure out how function type equality should work, this isn't great
  @override
  bool operator ==(Object other) =>
      other is FnType &&
      (restType == other.restType) &&
      (returnType == other.returnType) &&
      ListEquality().equals(args, other.args);

  @override
  int get hashCode => args.hashCode ^ returnType.hashCode;
}

class ModuleReferenceType extends FnType {
  ModuleReferenceType(List<MetaType> parameters)
      : super(parameters, ModuleInstanceType());

  // @override
  // List<MetaType> get args => super.args.map((e) => e).toList();

  @override
  String get typeString =>
      'module(${args.map((e) => e.typeString).join(', ')})';

  @override
  bool operator ==(Object other) =>
      other is ModuleReferenceType &&
      ListEquality().equals(args, other.args) &&
      other.returnType == returnType;

  @override
  int get hashCode => args.hashCode ^ returnType.hashCode;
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
  int get hashCode => 0;
}

class InterfaceReferenceType extends MetaType {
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

class InterfaceInstanceType extends MetaType {
  @override
  String get typeString => "InterfaceInstance";

  @override
  // We rely on arg invariants to ensure that the fields are the same
  bool operator ==(Object other) => other is InterfaceInstanceType;

  @override
  int get hashCode => 0;
}

class NatType implements MetaType {
  @override
  String get typeString => 'Nat';

  @override
  bool operator ==(Object other) => other is NatType;

  @override
  int get hashCode => 0;
}

class BoolType implements MetaType {
  @override
  String get typeString => 'Bool';

  @override
  bool operator ==(Object other) => other is BoolType;

  @override
  int get hashCode => 0;
}

class ClockType implements MetaType {
  @override
  String get typeString => 'Clock';

  @override
  bool operator ==(Object other) => other is ClockType;

  @override
  int get hashCode => 0;
}

class LogicTimingType implements MetaType {
  @override
  String get typeString => 'Timing';

  @override
  bool operator ==(Object other) => other is LogicTimingType;

  @override
  int get hashCode => 0;
}

class LTType extends MetaType {
  @override
  String get typeString => 'LogicType';

  @override
  bool operator ==(Object other) => other is LTType;

  @override
  int get hashCode => 0;
}

class LogicValType extends MetaType {
  @override
  String get typeString => 'LogicVal';

  @override
  bool operator ==(Object other) => other is LogicValType;

  @override
  int get hashCode => 0;
}

class LogicFunctionType extends MetaType {
  @override
  String get typeString => 'LogicFunction';

  @override
  bool operator ==(Object other) => other is LogicFunctionType;

  @override
  int get hashCode => 0;
}

class VoidType implements MetaType {
  @override
  String get typeString => 'Void';

  @override
  bool operator ==(Object other) => other is VoidType;

  @override
  int get hashCode => 0;
}

List<(ParameterDeclaration, MetaType?)> resolveParams(
    List<NeoSymError> errors, List<ParameterDeclaration> parameters) {
  final List<(ParameterDeclaration, MetaType?)> resolved = [];
  for (final param in parameters) {
    final MetaType? type = switch (param.type.value) {
      'Nat' => NatType(),
      'LogicType' => LTType(),
      'Timing' => LogicTimingType(),
      _ => null,
    };
    if (type == null) {
      errors.add(UnknownType(param.type));
    }
    resolved.add((param, type));
  }
  return resolved;
}
