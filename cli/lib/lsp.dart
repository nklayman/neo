import 'dart:io';

import 'package:flr/flr.dart';
import 'package:flr_parser/flr_parser.dart';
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
    var diagnostics = _validateTextDocument(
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
    var diagnostics = _validateTextDocument(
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

List<Diagnostic> _validateTextDocument(String text, String sourcePath) {
  final diagnostics = <Diagnostic>[];

  var (errors, modules) = parseFile(text, sourcePath);

  if (errors.isNotEmpty) {
    diagnostics.addAll(errors.map(_convertParseErrorToDiagnostic).toList());
  }

  if (modules.isNotEmpty) {
    diagnostics.addAll(modules
        .map(
          (mod) => _convertModToDiagnostics(mod),
        )
        .reduce((aggregate, diagnostics) => [...aggregate, ...diagnostics]));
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

Iterable<Diagnostic> _convertModToDiagnostics(ParsedModule module) {
  final diagnostics = <Diagnostic>[];

  var (errors, _) = instantiateModule(module, {});

  if (errors != null) {
    for (var error in errors) {
      diagnostics.add(
        Diagnostic(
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
        ),
      );
    }
  }

  return diagnostics;
}
