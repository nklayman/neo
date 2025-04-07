import 'package:meta/meta.dart';
import 'package:neo/src/sym/entity.dart';
import 'package:neo/src/sym/error.dart';
import 'package:neo/src/sym/expression_resolution.dart';
import 'package:neo/src/sym/init_solver.dart';
import 'package:neo/src/sym/timing.dart';
import 'package:neo/src/sym/types.dart';
import 'package:neo_parser/neo_parser.dart';

// TODO: could ModuleValidator extend from this?
sealed class UserTypeValidator {
  final Scope fileScope;
  final List<NeoSymError> errors = [];
  late final List<(ParameterDeclaration, MetaType?)> parameters;
  final List<InvariantDeclaration> invariants;
  SyntaxNode get rootNode;
  String get name;

  UserTypeValidator(this.fileScope, ParameterBlock parameters)
      : invariants = parameters.invariants {
    this.parameters = resolveParams(errors, parameters.parameters);
  }

  @nonVirtual
  void validate() {
    neoContext.s.push();
    errors.clear();
    final symbolicParamScope =
        fileScope.cloneWithSymbolicParameters(errors, parameters, invariants);
    _validate(symbolicParamScope);
    neoContext.s.pop();
  }

  void _validate(Scope symbolicParamScope);

  Entity _build(List<(String, Entity)> namedParameters, Scope scope);

  MetaType get returnType => LTType();

  Entity makeFnOrInstantiate() {
    Entity instantiateFn(Scope scope) {
      // This list is used for printing the name of the instantiated type so that it includes parameters
      final namedParameters = parameters
          .map((v) => v.$1.name.value)
          .map((name) => (name, scope[name]!))
          .toList();
      return _build(namedParameters, scope);
    }

    if (parameters.isEmpty) {
      // If there are no parameters, we just instantiate the type here and return it
      // TODO: are there concerns with not cloning the scope? I don't think so
      return instantiateFn(fileScope);
    } else {
      return MemoizedFunctionEntity(
          rootNode,
          name,
          // TODO: remove the ! once functions are refactored to support null (invalid) types in args
          parameters.map((e) => (e.$1.name.value, e.$2!)).toList(),
          returnType,
          fileScope,
          invariants,
          instantiateFn);
    }
  }
}

class StructValidator extends UserTypeValidator {
  final ParsedStruct struct;
  @override
  SyntaxNode get rootNode => struct;
  @override
  String get name => struct.name;
  // Fields that fail symbolic checking will be nullified in this map to prevent
  // errors upon instantiation
  final entries = <String, ({Expression? exp, bool isGetter})>{};

  StructValidator(Scope fileScope, this.struct)
      : super(fileScope, struct.parameters);

  @override
  void _validate(Scope symbolicParamScope) {
    // This is used for testing getters
    final resolvedFields = <String, LogicValEntity?>{};

    for (final MapEntry(key: name, value: typeExp) in struct.fields.entries) {
      final type = resolveBasicExpression<LogicTypeEntity>(
          errors, symbolicParamScope, typeExp, null);
      resolvedFields[name] = type?.instantiateUnnamed(struct, null);
      entries[name] = (exp: type != null ? typeExp : null, isGetter: false);
    }

    for (final MapEntry(key: name, value: (getter: getter, type: typeExp))
        in struct.getters.entries) {
      final type = resolveBasicExpression<LogicTypeEntity>(
          errors, symbolicParamScope, typeExp, null);
      entries[name] = (exp: type != null ? typeExp : null, isGetter: true);
      if (type != null) {
        // Make sure the getter exp matches that type, but we don't care about the actual result
        // TODO: make "this" available to the getter expressions?
        final getterScope = symbolicParamScope.clone()..addAll(resolvedFields);
        resolveLogicExpression(errors, getterScope, getter, null, type);
      }
    }
  }

  @override
  LogicStructTypeEntity _build(
      List<(String, Entity)> namedParameters, Scope scope) {
    final errors = <NeoSymError>[];
    final resolvedEntries = entries.map((key, value) {
      final type = resolveBasicExpression<LogicTypeEntity>(
          errors, scope, value.exp!, null);
      return MapEntry(key, (type: type, isGetter: value.isGetter));
    });
    // Symbolic validation should ensure that no entry fails to resolve
    assert(errors.isEmpty);
    return LogicStructTypeEntity(
        struct, namedParameters, struct.name, resolvedEntries);
  }
}

class UnionValidator extends UserTypeValidator {
  final ParsedUnion union;
  @override
  SyntaxNode get rootNode => union;
  @override
  String get name => union.name;
  // Fields that fail symbolic checking will be nullified in this list to prevent
  // errors upon instantiation
  final entries = <(String, Expression?)>[];

  UnionValidator(Scope fileScope, this.union)
      : super(fileScope, union.parameters);

  @override
  void _validate(Scope symbolicParamScope) {
    entries.clear();
    entries.addAll(union.variants.map((e) {
      final (name, typeExp) = e;
      if (typeExp != null) {
        final type = resolveBasicExpression<LogicTypeEntity>(
            errors, symbolicParamScope, typeExp, null);
        // TODO: differentiate invalid type from no type
        return (name, type != null ? typeExp : null);
      } else {
        return (name, null);
      }
    }));
  }

  @override
  LogicUnionTypeEntity _build(
      List<(String, Entity)> namedParameters, Scope scope) {
    final errors = <NeoSymError>[];
    final resolvedEntries = Map.fromEntries(entries.map((e) {
      final (name, typeExp) = e;
      final type = typeExp == null
          ? null
          : resolveBasicExpression<LogicTypeEntity>(
              errors, scope, typeExp, null);
      return MapEntry(name, type);
    }));
    // Symbolic validation should ensure that no entry fails to resolve
    assert(errors.isEmpty);
    return LogicUnionTypeEntity(
        union, namedParameters, union.name, resolvedEntries);
  }
}

class InterfaceValidator extends UserTypeValidator {
  final ParsedInterface interface;
  @override
  SyntaxNode get rootNode => interface;
  @override
  String get name => interface.name;
  // Fields that fail symbolic checking will be excluded from this map to
  // prevent errors upon instantiation
  final entries = <String,
      ({Expression typeExp, TimingExpression? timingExp, bool isOut})>{};

  InterfaceValidator(Scope fileScope, this.interface)
      : super(fileScope, interface.parameters);

  @override
  MetaType get returnType => InterfaceReferenceType();

  @override
  void _validate(Scope symbolicParamScope) {
    for (final field in interface.fields) {
      final type = resolveBasicExpression<LogicTypeEntity>(
          errors, symbolicParamScope, field.type, null);
      final timing = resolveTiming(errors, symbolicParamScope, field.timing);
      // TODO: propagate null to reduce further errors instead of not adding
      if (type != null) {
        entries[field.name] = (
          typeExp: field.type,
          timingExp: timing != null ? field.timing : null,
          isOut: field.isOut
        );
      }
    }
  }

  @override
  InterfaceReferenceEntity _build(
      List<(String, Entity)> namedParameters, Scope scope) {
    final errors = <NeoSymError>[];
    final resolvedEntries = entries.map((key, value) {
      final type = resolveBasicExpression<LogicTypeEntity>(
          errors, scope, value.typeExp, null)!;
      final timing = value.timingExp == null
          ? null
          : resolveTiming(errors, scope, value.timingExp!);
      return MapEntry(key, (type: type, timing: timing, isOut: value.isOut));
    });
    // Symbolic validation should ensure that no entry fails to resolve
    assert(errors.isEmpty);
    return InterfaceReferenceEntity(
        interface, namedParameters, interface.name, resolvedEntries);
  }
}
