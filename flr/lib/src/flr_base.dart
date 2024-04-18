import 'dart:io';

import 'package:flr/src/error.dart';
import 'package:flr/src/std/default_scope.dart';
import 'package:flr/src/std/meta_types.dart';
import 'package:flr/src/std/values.dart';
import 'package:flr_parser/flr_parser.dart';

class FlrCompiler {
  final Uri entryUri;

  // For LSP, we want to be able to pass in the contents of the file directly
  final _contentOverrides = <Uri, String>{};
  final _files = <Uri, VariableScope>{};

  FlrCompiler(this.entryUri);

  void overrideFileContents(Uri uri, String contents) {
    _contentOverrides[uri] = contents;
  }

  (List<ParseError>, List<FlrError>, VariableScope) compileFile(Uri uri) {
    String contents;
    if (_contentOverrides.containsKey(uri)) {
      contents = _contentOverrides[uri]!;
    } else {
      contents = File(uri.toFilePath()).readAsStringSync();
    }

    final instantiationErrors = <FlrError>[];
    final fileScope = makeDefaultScope();

    final (parseErrors, parsedItems) = parseFile(contents, uri);
    for (final parsedItem in parsedItems.values) {
      switch (parsedItem) {
        case ParsedEnum():
          fileScope[parsedItem.name] = LogicEnumValType(parsedItem);
        case ParsedUnion():
          fileScope[parsedItem.name] = LogicUnionType.fromParsed(
              instantiationErrors, fileScope, parsedItem);
        case ParsedStruct():
          fileScope[parsedItem.name] = LogicStructType.fromParsed(
              instantiationErrors, fileScope, parsedItem);
        case ParsedInterface():
          fileScope[parsedItem.name] = InterfaceReferenceVal.fromParsed(
              instantiationErrors, fileScope, parsedItem);
        case ParsedModule():
          final List<(String, MetaType)> parameters = [];
          bool hasInvalidParameter = false;
          for (final (name, type) in parsedItem.parameters) {
            final resolvedType = resolveMetaType(instantiationErrors, type);
            if (resolvedType == null) {
              hasInvalidParameter = true;
            } else {
              parameters.add((name, resolvedType));
            }
          }
          // TODO: duplicate names
          fileScope[parsedItem.name] = hasInvalidParameter
              ? Invalid()
              : ModuleReferenceVal(parsedItem, fileScope, parameters);
        case ParsedImportStatement():
          // TODO: absolute paths should resolve relative to entry
          final importUri = uri.resolve(parsedItem.path);
          if (!_files.containsKey(importUri)) {
            final (parseErrors_, instantiationErrors_, fileScope) =
                compileFile(importUri);

            // TODO: is this the best way to handle nested errors?
            // A class-level error list could be better.
            parseErrors.addAll(parseErrors_);
            instantiationErrors.addAll(instantiationErrors_);

            _files[importUri] = fileScope;
          }

          final availableImports = _files[importUri]!;

          for (final entry in parsedItem.imports.entries) {
            final import = entry.key;
            final alias = entry.value.value;
            if (fileScope.containsKey(alias)) {
              // TODO: duplicate names
            } else {
              final toImport = availableImports[import.value];
              if (toImport == null) {
                instantiationErrors
                    .add(UnknownImport(import, importUri.toString()));
              } else {
                fileScope[alias] = toImport;
              }
            }
          }
      }
    }

    return (parseErrors, instantiationErrors, fileScope);
  }

  Future<(List<ParseError>, List<FlrError>, List<ModuleInstanceVal>)>
      run() async {
    // Make sure that files get recompiled
    _files.clear();

    final topModules = <ModuleInstanceVal>[];

    final (parseErrors, instantiationErrors, fileScope) = compileFile(entryUri);

    // We build the modules after scanning the whole file to allow for forward references
    for (final parsedItem in fileScope.values) {
      if (parsedItem is ModuleReferenceVal) {
        if (parsedItem.module.isTop) {
          var mod = parsedItem.callUnchecked(instantiationErrors, []);

          if (mod.errors.isEmpty) {
            await mod.build();
            topModules.add(mod);
          }
        }
      }
    }

    return (parseErrors, instantiationErrors, topModules);
  }
}
