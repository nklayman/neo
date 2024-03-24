import 'package:flr/flr.dart';
import 'package:flr_parser/flr_parser.dart';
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
  final List<MetaType> args;
  final MetaType returnType;

  FnType(this.args, this.returnType);

  @override
  String get typeString =>
      '(${args.map((e) => e.typeString).join(', ')}) -> ${returnType.typeString}';

  @override
  bool operator ==(Object other) =>
      other is FnType && other.args == args && other.returnType == returnType;

  @override
  int get hashCode => args.hashCode ^ returnType.hashCode;
}

class ModuleReferenceType extends FnType {
  ModuleReferenceType(List<MetaType> parameters)
      : super(parameters, ModuleInstanceType());

  @override
  String get typeString =>
      'module(${args.map((e) => e.typeString).join(', ')})';

  @override
  bool operator ==(Object other) =>
      other is ModuleReferenceType &&
      other.args == args &&
      other.returnType == returnType;

  @override
  int get hashCode => args.hashCode ^ returnType.hashCode;
}

class NatType implements MetaType {
  @override
  String get typeString => 'Nat';

  @override
  bool operator ==(Object other) => other is NatType;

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
  String get typeString => 'LogicValue';

  @override
  bool operator ==(Object other) => other is LogicValType;

  @override
  int get hashCode => 0;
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

MetaType? resolveMetaType(List<FlrError> errors, IdentifierExpression exp) {
  if (exp.value == 'Nat') {
    return NatType();
  } else {
    errors.add(UnknownType(exp));
    return null;
  }
}
