import 'dart:collection';

import 'package:neo/src/import_resolution.dart';
import 'package:neo/src/sym/entity.dart';
import 'package:neo/src/sym/error.dart';
import 'package:neo/src/sym/init_solver.dart';
import 'package:neo/src/sym/validators/module.dart';
import 'package:neo/src/sym/validators/validator.dart';
import 'package:neo_parser/neo_parser.dart';

class NeoSolver extends NeoMultiFilePipeline<Entity, NeoSymError> {
  SolverContext solver = SolverContext();
  final _importsByFile = <Uri, Set<Uri>>{};

  NeoSolver(super.entryUri, {super.rootUri});

  Map<Uri, ({List<ParseError> parseErrors, List<NeoSymError> symErrors})>
      get errorsByFile {
    final allUris = <Uri>{
      ...parseErrorsByFile.keys,
      ...fileErrorsByFile.keys,
    };
    return {
      for (final uri in allUris)
        uri: (
          parseErrors: List.unmodifiable(parseErrorsByFile[uri] ?? const []),
          symErrors: List.unmodifiable(fileErrorsByFile[uri] ?? const []),
        ),
    };
  }

  Map<Uri, Set<Uri>> get importsByFile => {
        for (final entry in _importsByFile.entries)
          entry.key: Set.unmodifiable(entry.value),
      };

  (List<ParseError>, List<NeoSymError>, Scope) validateFile(Uri uri) {
    return solver.runScoped(() {
      final normalizedUri = normalizeFileUri(uri);
      return trackInProgress(normalizedUri, () {
        final contents = readFileContents(normalizedUri);
        final symErrors = <NeoSymError>[];
        final fileScope = Scope();
        final publicExports = <String, Entity?>{};
        final allDeclaredNames = <String>{};
        final boundNames = <String, SyntaxNode>{};
        // Everything in a fresh Scope is a built-in prelude name.
        final builtinNames = fileScope.keys.toSet();
        void onIssue(ScopeIssue issue) => symErrors.add(ScopeError(issue));

        final (parseErrors, parsedFile) = parseFile(contents, normalizedUri);
        final toValidate = Queue<ModuleHeader>();
        final directImports = <Uri>{};

        // Phase 1: Resolve imports.
        resolveImportsForFile(
          currentFileUri: normalizedUri,
          imports: parsedFile.imports,
          processFile: validateFile,
          boundNames: boundNames,
          builtinNames: builtinNames,
          bindInScope: (name, value) => fileScope[name] = value,
          publicExports: publicExports,
          allDeclaredNames: allDeclaredNames,
          onIssue: onIssue,
          directImportsOut: directImports,
        );

        // Phase 2: Register top-level declarations in this file.
        for (final parsedItem in parsedFile.declarations.values) {
          final name = parsedItem.name;
          if (!claimName(name, parsedItem,
              boundNames: boundNames,
              builtinNames: builtinNames,
              onIssue: onIssue)) {
            continue;
          }

          final Entity? entity;
          switch (parsedItem) {
            case ParsedEnum():
              entity = LogicEnumTypeEntity(parsedItem);
            case ParsedStruct():
              final structValidator = StructValidator(fileScope, parsedItem);
              structValidator.validate();
              symErrors.addAll(structValidator.errors);
              entity = structValidator.makeInstanceOf();
            case ParsedUnion():
              final unionValidator = UnionValidator(fileScope, parsedItem);
              unionValidator.validate();
              symErrors.addAll(unionValidator.errors);
              entity = unionValidator.makeInstanceOf();
            case ParsedInterface():
              final interfaceValidator =
                  InterfaceValidator(fileScope, parsedItem);
              interfaceValidator.validate();
              symErrors.addAll(interfaceValidator.errors);
              entity = interfaceValidator.makeInstanceOf();
            case ParsedModule():
              final header = ModuleHeader(symErrors, fileScope, parsedItem);
              entity = ModuleReferenceEntity(header, fileScope);
              toValidate.add(header);
          }

          fileScope[parsedItem.name] = entity;
          allDeclaredNames.add(parsedItem.name);
          if (parsedItem.isPublic) {
            publicExports[parsedItem.name] = entity;
          }
        }

        // Phase 3: Validate module bodies.
        while (toValidate.isNotEmpty) {
          final header = toValidate.removeFirst();
          final moduleSolver = ModuleValidator(fileScope, header);
          moduleSolver.validateModule();
          symErrors.addAll(moduleSolver.errors);
        }

        exports[normalizedUri] =
            FileExports<Entity>(publicExports, allDeclaredNames);
        parseErrorsByFile[normalizedUri] = parseErrors;
        fileErrorsByFile[normalizedUri] = symErrors;
        _importsByFile[normalizedUri] = directImports;

        return (parseErrors, symErrors, fileScope);
      });
    });
  }

  Future<(List<ParseError>, List<NeoSymError>)> run() async {
    // Make sure that files and Z3 solver state get revalidated cleanly.
    solver = SolverContext();
    resetPipelineState();
    _importsByFile.clear();

    validateFile(entryUri);

    return (collectParseErrors(), collectFileErrors());
  }
}
