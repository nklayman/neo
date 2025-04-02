import 'dart:collection';
import 'dart:io';

import 'package:neo/src/sym/error.dart';
import 'package:neo/src/sym/entity.dart';
import 'package:neo/src/sym/init_solver.dart';
import 'package:neo/src/sym/validators/module.dart';
import 'package:neo/src/sym/validators/validator.dart';
import 'package:neo_parser/neo_parser.dart';

class NeoSolver {
  final Uri entryUri;

  // For LSP, we want to be able to pass in the contents of the file directly
  final _contentOverrides = <Uri, String>{};
  final solver = SolverContext();
  final _files = <Uri, Scope>{};

  NeoSolver(this.entryUri);

  void overrideFileContents(Uri uri, String contents) {
    _contentOverrides[uri] = contents;
  }

  (List<ParseError>, List<NeoSymError>, Scope) validateFile(Uri uri) {
    // Set the solver context
    solver.setAsCurrent();

    String contents;
    if (_contentOverrides.containsKey(uri)) {
      contents = _contentOverrides[uri]!;
    } else {
      contents = File(uri.toFilePath()).readAsStringSync();
    }

    final symErrors = <NeoSymError>[];
    final fileScope = Scope();

    final (parseErrors, parsedItems) = parseFile(contents, uri);
    final toValidate = Queue<ModuleHeader>();

    for (final parsedItem in parsedItems.values) {
      switch (parsedItem) {
        // TODO: duplicate names
        case ParsedEnum():
          fileScope[parsedItem.name] = LogicEnumTypeEntity(parsedItem);
        case ParsedStruct():
          final structValidator = StructValidator(fileScope, parsedItem);
          structValidator.validate();
          symErrors.addAll(structValidator.errors);
          fileScope[parsedItem.name] = structValidator.makeFnOrInstantiate();
        case ParsedUnion():
          final unionValidator = UnionValidator(fileScope, parsedItem);
          unionValidator.validate();
          symErrors.addAll(unionValidator.errors);
          fileScope[parsedItem.name] = unionValidator.makeFnOrInstantiate();
        case ParsedInterface():
          final interfaceValidator = InterfaceValidator(fileScope, parsedItem);
          interfaceValidator.validate();
          symErrors.addAll(interfaceValidator.errors);
          fileScope[parsedItem.name] = interfaceValidator.makeFnOrInstantiate();
        case ParsedModule():
          final header = ModuleHeader(symErrors, fileScope, parsedItem);
          fileScope[parsedItem.name] = ModuleReferenceEntity(header, fileScope);
          toValidate.add(header);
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

    while (toValidate.isNotEmpty) {
      final header = toValidate.removeFirst();
      final moduleSolver = ModuleValidator(fileScope, header);
      moduleSolver.validateModule();
      symErrors.addAll(moduleSolver.errors);
    }

    return (parseErrors, symErrors, fileScope);
  }

  Future<(List<ParseError>, List<NeoSymError>)> run() async {
    // Make sure that files get recompiled
    _files.clear();

    final (parseErrors, symErrors, fileScope) = validateFile(entryUri);

    return (parseErrors, symErrors);
  }
}
