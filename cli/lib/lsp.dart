import 'dart:io';

import 'package:flr/flr.dart';
import 'package:lsp_server/lsp_server.dart';

final compilers = <Uri, FlrCompiler>{};

void runLsp(Connection connection) async {
  connection.onInitialize((params) async {
    // Initialize a compiler for each workspace if it has a main.flr file
    if (params.workspaceFolders != null) {
      for (final workspace in params.workspaceFolders!) {
        var mainUri = Uri.file("${workspace.uri.toFilePath()}/src/main.flr");
        if (File(mainUri.toFilePath()).existsSync()) {
          compilers[workspace.uri] = FlrCompiler(mainUri);
        }
      }
    }

    return InitializeResult(
      capabilities: ServerCapabilities(
        textDocumentSync: const Either2.t1(TextDocumentSyncKind.Full),
      ),
    );
  });

  // Register a listener for when the client sends a notification when a text
  // document was opened.
  connection.onDidOpenTextDocument((params) async {
    // Our custom validation logic
    var diagnostics = await _validateTextDocument(
      params.textDocument.uri,
      params.textDocument.text,
    );

    // Send back an event notifying the client of issues we want them to render.
    // To clear issues the server is responsible for sending an empty list.
    connection.sendDiagnostics(
      PublishDiagnosticsParams(
        diagnostics: diagnostics,
        uri: params.textDocument.uri,
      ),
    );
  });

  // Register a listener for when the client sends a notification when a text
  // document was changed.
  connection.onDidChangeTextDocument((params) async {
    // We extract the document changes.
    var contentChanges = params.contentChanges
        .map((e) => TextDocumentContentChangeEvent2.fromJson(
            e.toJson() as Map<String, dynamic>))
        .toList();

    // Our custom validation logic
    var diagnostics = await _validateTextDocument(
      params.textDocument.uri,
      contentChanges.last.text,
    );

    // Send back an event notifying the client of issues we want them to render.
    // To clear issues the server is responsible for sending an empty list.
    connection.sendDiagnostics(
      PublishDiagnosticsParams(
        diagnostics: diagnostics,
        uri: params.textDocument.uri,
      ),
    );
  });

  stderr.writeln("Listening for LSP connections");

  await connection.listen();
}

/// Gets the compiler from the workspace which most directly contains the given uri
FlrCompiler? _getWorkspaceCompiler(Uri uri) {
  var bestDepth = -1;
  FlrCompiler? best;
  for (final MapEntry(key: workspace, value: compiler) in compilers.entries) {
    if (uri.toString().startsWith(workspace.toString())) {
      final depth = workspace.pathSegments.length;
      if (depth > bestDepth) {
        bestDepth = depth;
        best = compiler;
      }
    }
  }
  return best;
}

Future<List<Diagnostic>> _validateTextDocument(Uri uri, String content) async {
  try {
    final diagnostics = <Diagnostic>[];

    // Use the workspace compiler if it exists, otherwise create a new one for just that file
    final compiler = _getWorkspaceCompiler(uri) ?? FlrCompiler(uri);

    compiler.overrideFileContents(uri, content);

    var (parseErrors, instantiationErrors, _) = await compiler.run();

    parseErrors = parseErrors.where((e) => e.location.file.url == uri).toList();
    instantiationErrors = instantiationErrors
        .where((e) => e.rootNode.span.file.url == uri)
        .toList();

    if (parseErrors.isNotEmpty) {
      diagnostics
          .addAll(parseErrors.map(_convertParseErrorToDiagnostic).toList());
    }

    if (instantiationErrors.isNotEmpty) {
      diagnostics.addAll(instantiationErrors
          .map(_convertInstantiationErrorToDiagnostic)
          .toList());
    }
    return diagnostics;
  } catch (e) {
    // Report the error to the ide instead of crashing for easier debugging
    return [
      Diagnostic(
          message: e.toString(),
          range: Range(
              start: Position(line: 0, character: 0),
              end: Position(line: 0, character: 0)),
          severity: DiagnosticSeverity.Error)
    ];
  }
}

Diagnostic _convertParseErrorToDiagnostic(ParseError error) {
  return Diagnostic(
    range: Range(
      start: Position(
        line: error.location.start.line,
        character: error.location.start.column,
      ),
      end: Position(
        line: error.location.end.line,
        character: error.location.end.column,
      ),
    ),
    message: error.message,
    severity: DiagnosticSeverity.Error,
  );
}

Diagnostic _convertInstantiationErrorToDiagnostic(FlrError error) {
  return Diagnostic(
    range: Range(
      start: Position(
        line: error.rootNode.span.start.line,
        character: error.rootNode.span.start.column,
      ),
      end: Position(
        line: error.rootNode.span.end.line,
        character: error.rootNode.span.end.column,
      ),
    ),
    message: error.message,
    severity: DiagnosticSeverity(error.severity),
  );
}
