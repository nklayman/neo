import 'dart:io';

import 'package:fixed_z3/z3.dart';
import 'package:neo/src/sym/entity.dart';
import 'package:neo/src/sym/expression_resolution.dart';
import 'package:neo/src/sym/init_solver.dart';
import 'package:neo_parser/neo_parser.dart';

class NeoSolver {
  final Uri entryUri;

  // For LSP, we want to be able to pass in the contents of the file directly
  final _contentOverrides = <Uri, String>{};
  final solver = SolverContext();
  final _files = <Uri, Scope>{};

  NeoSolver(this.entryUri);

  (List<ParseError>, Scope) compileFile(Uri uri) {
    String contents;
    if (_contentOverrides.containsKey(uri)) {
      contents = _contentOverrides[uri]!;
    } else {
      contents = File(uri.toFilePath()).readAsStringSync();
    }

    // final instantiationErrors = <NeoError>[];
    final fileScope = Scope.from(solver.baseScope);

    final (parseErrors, parsedItems) = parseFile(contents, uri);
    for (final parsedItem in parsedItems.values) {
      switch (parsedItem) {
        // TODO: duplicate names
        // case ParsedEnum():
        //   fileScope[parsedItem.name] = LogicEnumValType(parsedItem);
        // case ParameterizableType():
        //   fileScope[parsedItem.name] = resolveParameterizableTypeDeclaration(
        //       instantiationErrors, fileScope, parsedItem);
        case ParsedModule():
          validateModule(fileScope, parsedItem);
        // final (parameters, hasInvalidParameter) =
        //     resolveParams(instantiationErrors, parsedItem.parameters);
        // fileScope[parsedItem.name] = hasInvalidParameter
        //     ? null
        //     : ModuleReferenceVal(parsedItem, fileScope, parameters);
        // case ParsedImportStatement():
        //   // TODO: absolute paths should resolve relative to entry
        //   final importUri = uri.resolve(parsedItem.path);
        //   if (!_files.containsKey(importUri)) {
        //     final (parseErrors_, instantiationErrors_, fileScope) =
        //         compileFile(importUri);

        //     // TODO: is this the best way to handle nested errors?
        //     // A class-level error list could be better.
        //     parseErrors.addAll(parseErrors_);
        //     instantiationErrors.addAll(instantiationErrors_);

        //     _files[importUri] = fileScope;
        //   }

        //   final availableImports = _files[importUri]!;

        //   for (final entry in parsedItem.imports.entries) {
        //     final import = entry.key;
        //     final alias = entry.value.value;
        //     if (fileScope.containsKey(alias)) {
        //       // TODO: duplicate names
        //     } else {
        //       final toImport = availableImports[import.value];
        //       if (toImport == null) {
        //         instantiationErrors
        //             .add(UnknownImport(import, importUri.toString()));
        //       } else {
        //         fileScope[alias] = toImport;
        //       }
        //     }
        //   }
        default:
          throw UnimplementedError();
      }
    }

    return (parseErrors, fileScope);
  }

  Future<(List<ParseError>,)> run() async {
    // Make sure that files get recompiled
    _files.clear();

    // Set the solver context
    solver.setAsCurrent();

    // final topModules = <ModuleInstanceVal>[];

    final (parseErrors, fileScope) = compileFile(entryUri);

    // We build the modules after scanning the whole file to allow for forward references
    // for (final parsedItem in fileScope.values) {
    //   if (parsedItem is ModuleReferenceVal) {
    //     if (parsedItem.module.isTop) {
    //       var mod = parsedItem.call(instantiationErrors, []);

    //       if (mod.errors.isEmpty) {
    //         await mod.build();
    //         topModules.add(mod);
    //       }
    //     }
    //   }
    // }

    return (parseErrors,);
  }

  validateModule(Scope fileScope, ParsedModule module) {
    final _modScope = Scope.from(fileScope);
    solver.s.push();

    try {
      for (final (name, type) in module.parameters) {
        final Entity param = switch (type) {
          IdentifierExpression(value: 'Nat') =>
            NatEntity(ConstVar(Sym(name), IntSort())),
          IdentifierExpression(value: 'LogicType') => _modScope[name] =
              LogicTypeEntity(ConstVar(Sym(name), solver.logicTypeDt.sort)),
          _ => throw UnimplementedError(),
        };
        _modScope[name] = param;
      }

      for (final statement in module.statements) {
        switch (statement) {
          case LogicDeclarationStatement():
            final type = resolveBasicExpression<LogicTypeEntity>(
                _modScope, statement.type);
            if (_modScope.containsKey(statement.name)) {
              throw UnimplementedError();
              // errors.add(DuplicateLogic(statement));
            } else if (type == null) {
              // This prevents additional errors
              _modScope[statement.name] = null;
            } else {
              final newWire = statement.varClass == VarClass.input
                  ? LogicValEntity.unassignable(type, statement.name)
                  : LogicValEntity.assignable(type, statement.name);
              if (statement.value != null) {
                final value =
                    resolveLogicExpression(_modScope, statement.value!, type);
                if (value != null) {
                  checkAndMakeAssignment(newWire, value, statement);
                  // TODO: still check target for assignability and set assigned in the case the value fails to resolve
                }
              }
              _modScope[statement.name] = newWire;
            }
          case _:
            throw UnimplementedError();
        }
      }
    } finally {
      solver.s.pop();
    }
  }

  bool checkAssignability(
      LogicValEntity target, LogicDeclarationStatement statement) {
    if (!target.assignable()) {
      throw UnimplementedError();
      // errors.add(NonAssignable(statement));
    } else if (target.isAssigned()) {
      throw UnimplementedError();
      // errors.add(Reassign(statement));
    } else {
      return true;
    }
  }

  bool checkTypeMatch(LogicTypeEntity a, LogicTypeEntity b, SyntaxNode expr) {
    if (!a.eq(b)) {
      throw UnimplementedError();
      // errors.add(TypeMismatch(expr));
      // return false;
    } else {
      return true;
    }
  }

  void checkAndMakeAssignment(LogicValEntity target, LogicValEntity value,
      LogicDeclarationStatement statement) {
    checkTypeMatch(target.logicType, value.logicType, statement.value!);
    if (checkAssignability(target, statement)) {
      setAssigned(target);
    }
  }

  void setAssigned(LogicValEntity target) {
    solver.s.add(solver.logicValDt.constructors[0].accessors[2]
        .call([target.z3Expr]).eq(trueExpr));
  }
}
