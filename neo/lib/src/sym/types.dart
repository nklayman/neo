import 'package:collection/collection.dart';
import 'package:fixed_z3/z3.dart';
import 'package:meta/meta.dart';
import 'package:neo/src/sym/entity.dart';
import 'package:neo_parser/neo_parser.dart';

String getGenericTypeName<T>() => switch (T.runtimeType) {
      NatEntity _ => 'Nat',
      LogicTypeEntity _ => 'LogicType',
      LogicValEntity _ => 'LogicVal',
      FunctionEntity _ => 'Function',
      _ => throw UnimplementedError(),
    };

sealed class MetaType {
  String get typeString;

  Entity instantiate(SyntaxNode? rootNode, AST ast);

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
  Entity instantiate(SyntaxNode? rootNode, AST ast) {
    throw UnimplementedError();
  }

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
  Entity instantiate(SyntaxNode? rootNode, AST ast) {
    throw UnimplementedError();
  }

  @override
  String get typeString => "ModuleInstance";

  @override
  bool operator ==(Object other) => other is ModuleInstanceType;

  @override
  int get hashCode => 0;
}

class NatType implements MetaType {
  @override
  NatEntity instantiate(SyntaxNode? rootNode, AST ast) {
    // TODO: check this cast?
    return NatEntity(rootNode, ast as Expr);
  }

  @override
  String get typeString => 'Nat';

  @override
  bool operator ==(Object other) => other is NatType;

  @override
  int get hashCode => 0;
}

class LTType extends MetaType {
  @override
  LogicTypeEntity instantiate(SyntaxNode? rootNode, AST ast) {
    // TODO: check this cast?
    return LogicTypeEntity(rootNode, ast as Expr);
  }

  @override
  String get typeString => 'LogicType';

  @override
  bool operator ==(Object other) => other is LTType;

  @override
  int get hashCode => 0;
}

class LogicValType extends MetaType {
  @override
  LogicValEntity instantiate(SyntaxNode? rootNode, AST ast) {
    throw UnimplementedError();
  }

  @override
  String get typeString => 'LogicVal';

  @override
  bool operator ==(Object other) => other is LogicValType;

  @override
  int get hashCode => 0;
}

// class VoidType implements MetaType {
//   @override
//   Entity instantiate(AST ast) {
//     throw UnimplementedError();
//   }

//   @override
//   String get typeString => 'Void';

//   @override
//   bool operator ==(Object other) => other is VoidType;

//   @override
//   int get hashCode => 0;
// }
