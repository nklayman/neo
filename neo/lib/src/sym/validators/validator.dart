import 'package:collection/collection.dart';
import 'package:neo/src/sym/entity.dart';
import 'package:neo/src/sym/error.dart';
import 'package:neo/src/sym/expression_resolution.dart';
import 'package:neo/src/sym/types.dart';
import 'package:neo_parser/neo_parser.dart';

Scope makeSymbolicParameters(
    List<(ParameterDeclaration, MetaType?)> parameters) {
  final scope = Scope();
  for (final (paramExpr, type) in parameters) {
    final Entity? param = switch (type) {
      null => null,
      NatType() => NatEntity.named(paramExpr, paramExpr.name.value),
      LTType() => scope[paramExpr.name.value] =
          GenericLogicTypeEntity(paramExpr.name, paramExpr.name.value),
      _ => throw UnimplementedError(),
    };
    scope[paramExpr.name.value] = param;
  }
  return scope;
}

// TODO: could ModuleValidator extend from this?
sealed class UserTypeValidator {
  final Scope fileScope;
  final List<NeoSymError> errors = [];
  late final List<(ParameterDeclaration, MetaType?)> parameters;

  UserTypeValidator(Scope fileScope, List<ParameterDeclaration> parameters)
      : fileScope = Scope.from(fileScope) {
    this.parameters = resolveParams(errors, parameters);
    fileScope.addAll(makeSymbolicParameters(this.parameters));
  }
  LogicStructTypeEntity _build(List<(String, Entity)> namedArgs, Scope scope);

  Entity makeFnOrInstantiate() {
    Entity instantiateFn(List<Entity> args) {
      final namedArgs =
          args.mapIndexed((i, v) => (parameters[i].$1.name.value, v)).toList();
      final scope = Map.of(fileScope);
      for (final (name, val) in namedArgs) {
        scope[name] = val;
      }
      return _build(namedArgs, scope);
    }

    if (parameters.isEmpty) {
      // If there are no paraemeters, we just instantiate the type here and return it
      return instantiateFn([]);
    } else {
      return MemoizedFnVal(
          // TODO: remove the ! once functions are refactored to support null (invalid) types in args
          parameters.map((e) => (e.$1.name.value, e.$2!)).toList(),
          LTType(),
          // declaration is ParsedInterface
          //     ? InterfaceReferenceType()
          //     : LTType(),
          instantiateFn);
    }
  }
}

class StructValidator extends UserTypeValidator {
  final ParsedStruct struct;
  // Fields that fail symbolic checking will be nullified in this map to prevent
  // errors upon instantiation
  final entries = <String, ({Expression? exp, bool isGetter})>{};

  StructValidator(Scope fileScope, this.struct)
      : super(fileScope, struct.parameters);

  // TODO: assert only called once?
  void validate() {
    // This is used for testing getters
    final resolvedFields = <String, LogicValEntity?>{};

    for (final MapEntry(key: name, value: typeExp) in struct.fields.entries) {
      final type = resolveBasicExpression<LogicTypeEntity>(
          errors, fileScope, typeExp, null);
      resolvedFields[name] = type?.instantiateUnnamed(struct, null);
      entries[name] = (exp: type != null ? typeExp : null, isGetter: false);
    }

    for (final MapEntry(key: name, value: (getter: getter, type: typeExp))
        in struct.getters.entries) {
      final type = resolveBasicExpression<LogicTypeEntity>(
          errors, fileScope, typeExp, null);
      entries[name] = (exp: type != null ? typeExp : null, isGetter: true);
      if (type != null) {
        // Make sure the getter exp matches that type, but we don't care about the actual result
        // TODO: make "this" available to the getter expressions?
        resolveLogicExpression(
            errors, {...fileScope, ...resolvedFields}, getter, null, type);
      }
    }
  }

  @override
  LogicStructTypeEntity _build(List<(String, Entity)> namedArgs, Scope scope) {
    final errors = <NeoSymError>[];
    final resolvedEntries = entries.map((key, value) {
      final type = resolveBasicExpression<LogicTypeEntity>(
          errors, scope, value.exp!, null);
      return MapEntry(key, (type: type, isGetter: value.isGetter));
    });
    // Symbolic validation should ensure that no entry fails to resolve
    assert(errors.isEmpty);
    return LogicStructTypeEntity(
        struct, namedArgs, struct.name, resolvedEntries);
  }
}
