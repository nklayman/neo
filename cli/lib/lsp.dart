import 'dart:io';

import 'package:flr/flr.dart';
import 'package:lsp_server/lsp_server.dart';

void runLsp(Connection connection) async {
  connection.onInitialize((params) async {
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
      params.textDocument.text,
      params.textDocument.uri.toString(),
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
      contentChanges.last.text,
      params.textDocument.uri.toString(),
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

Future<List<Diagnostic>> _validateTextDocument(
    String text, String sourcePath) async {
  final diagnostics = <Diagnostic>[];

  final uri = Uri.file(sourcePath.replaceAll("file://", ""));
  final compiler = FlrCompiler(uri);
  compiler.overrideFileContents(uri, text);

  var (parseErrors, instantiationErrors, _) = await compiler.run();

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
