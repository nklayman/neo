import 'package:neo/src/error.dart';
import 'package:neo/src/import_resolution.dart';
import 'package:neo/src/std/default_scope.dart';
import 'package:neo/src/std/meta_types.dart';
import 'package:neo/src/std/values.dart';
import 'package:neo_parser/neo_parser.dart';

class NeoCompiler extends NeoMultiFilePipeline<Val, NeoError> {
  final _localDeclarations = <Uri, VariableScope>{};

  NeoCompiler(super.entryUri, {super.rootUri});

  /// Names provided by [makeDefaultScope]; these may not be redefined.
  static final _builtinNames = makeDefaultScope().keys.toSet();

  (List<ParseError>, List<NeoError>, VariableScope) compileFile(Uri uri) {
    final normalizedUri = normalizeFileUri(uri);
    return trackInProgress(normalizedUri, () {
      final contents = readFileContents(normalizedUri);
      final instantiationErrors = <NeoError>[];
      final fileScope = makeDefaultScope();
      final publicExports = <String, Val?>{};
      final allDeclaredNames = <String>{};
      final localDeclarations = <String, Val?>{};
      final boundNames = <String, SyntaxNode>{};
      void onIssue(ScopeIssue issue) =>
          instantiationErrors.add(ScopeError(issue));

      final (parseErrors, parsedFile) = parseFile(contents, normalizedUri);

      // Phase 1: Resolve imports.
      resolveImportsForFile(
        currentFileUri: normalizedUri,
        imports: parsedFile.imports,
        processFile: compileFile,
        boundNames: boundNames,
        builtinNames: _builtinNames,
        bindInScope: (name, value) => fileScope[name] = value,
        publicExports: publicExports,
        allDeclaredNames: allDeclaredNames,
        onIssue: onIssue,
      );

      // Phase 2: Register top-level declarations in this file.
      for (final parsedItem in parsedFile.declarations.values) {
        final name = parsedItem.name;
        if (!claimName(name, parsedItem,
            boundNames: boundNames,
            builtinNames: _builtinNames,
            onIssue: onIssue)) {
          continue;
        }

        final Val? val;
        switch (parsedItem) {
          case ParsedEnum():
            val = LogicEnumValType(parsedItem);
          case ParameterizableType():
            val = resolveParameterizableTypeDeclaration(
                instantiationErrors, fileScope, parsedItem);
          case ParsedModule():
            final (parameters, hasInvalidParameter) = resolveParams(
                instantiationErrors, parsedItem.parameters.parameters);
            val = hasInvalidParameter
                ? null
                : ModuleReferenceVal(parsedItem, fileScope, parameters);
        }

        fileScope[parsedItem.name] = val;
        localDeclarations[parsedItem.name] = val;
        allDeclaredNames.add(parsedItem.name);
        if (parsedItem.isPublic) {
          publicExports[parsedItem.name] = val;
        }
      }

      exports[normalizedUri] =
          FileExports<Val>(publicExports, allDeclaredNames);
      _localDeclarations[normalizedUri] = localDeclarations;
      parseErrorsByFile[normalizedUri] = parseErrors;
      fileErrorsByFile[normalizedUri] = instantiationErrors;

      return (parseErrors, instantiationErrors, fileScope);
    });
  }

  Future<(List<ParseError>, List<NeoError>, List<ModuleInstanceVal>)>
      run() async {
    // Make sure that files get recompiled cleanly.
    resetPipelineState();
    _localDeclarations.clear();

    final topModules = <ModuleInstanceVal>[];
    final topLevelErrors = <NeoError>[];

    compileFile(entryUri);

    final entryDeclarations = _localDeclarations[entryUri]!;

    // Only build @top modules declared in the entry file (not imported ones).
    for (final parsedItem in entryDeclarations.values) {
      if (parsedItem is ModuleReferenceVal && parsedItem.module.isTop) {
        // Top-level modules can have a single arg to serve as the root timing object.
        final args = <Val>[];
        if (parsedItem.type.args.firstOrNull == LogicTimingType()) {
          args.add(LogicTimingVal());
        }
        final mod = parsedItem.call(topLevelErrors, args);

        if (mod.errors.isEmpty) {
          await mod.build();
          topModules.add(mod);
        }
      }
    }

    return (
      collectParseErrors(),
      [...collectFileErrors(), ...topLevelErrors],
      topModules,
    );
  }
}
