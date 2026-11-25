import 'dart:async';
import 'dart:io';

import 'package:lsp_server/lsp_server.dart';
import 'package:neo/neo.dart';
import 'package:neo_cli/src/lsp/dependency_graph.dart';
import 'package:neo_cli/src/lsp/project_registry.dart';
import 'package:source_span/source_span.dart';

/// Runs the Neo language server on [connection].
///
/// Validation waits for [debounce] of quiet time after the last edit, so a
/// burst of keystrokes costs one Z3 run instead of one per keystroke.
Future<void> runLsp(
  Connection connection, {
  Duration debounce = const Duration(milliseconds: 150),
}) {
  return _NeoLspServer(connection, debounce: debounce).listen();
}

final _zeroRange = Range(
  start: Position(line: 0, character: 0),
  end: Position(line: 0, character: 0),
);

class _NeoLspServer {
  final Connection _connection;
  final _projects = ProjectRegistry();
  final _dependencies = DependencyGraph();
  final _openDocuments = <Uri, String>{};
  final _clientUris = <Uri, Uri>{};
  // Key: normalized file URI; value: client URI if triggered by didClose.
  final _pendingValidations = <Uri, Uri?>{};
  var _supportsDynamicWatchedFiles = false;
  var _isDraining = false;
  var _initialized = false;

  final Duration _debounce;

  /// Time since the most recent [_scheduleValidation] call.
  final _sinceLastSchedule = Stopwatch();

  /// Manifest problems last sent to the client, keyed by manifest URI.
  final _publishedManifestProblems = <Uri, List<ManifestProblem>>{};

  _NeoLspServer(this._connection, {required Duration debounce})
      : _debounce = debounce {
    _connection.onInitialize(_onInitialize);
    _connection.onInitialized(_onInitialized);
    _connection.onDidOpenTextDocument(_onDidOpen);
    _connection.onDidChangeTextDocument(_onDidChange);
    _connection.onDidCloseTextDocument(_onDidClose);
    _connection.onNotification('workspace/didChangeWatchedFiles',
        (params) async {
      final watchedParams = DidChangeWatchedFilesParams.fromJson(
        params.value as Map<String, dynamic>,
      );
      await _onDidChangeWatchedFiles(watchedParams);
    });
  }

  Future<void> listen() async {
    stderr.writeln("Listening for LSP connections");
    await _connection.listen();
  }

  Future<InitializeResult> _onInitialize(InitializeParams params) async {
    _supportsDynamicWatchedFiles =
        params.capabilities.workspace?.didChangeWatchedFiles
                ?.dynamicRegistration ??
            false;

    final folders = params.workspaceFolders;
    if (folders != null) {
      for (final workspace in folders) {
        _projects.registerWorkspaceFolder(workspace.uri);
      }
    }

    return InitializeResult(
      capabilities: ServerCapabilities(
        textDocumentSync: const Either2.t1(TextDocumentSyncKind.Full),
      ),
    );
  }

  /// Publishes file-level diagnostics (at position 0:0) for every `neo.toml`
  /// whose problems changed since the last call, and clears fixed ones.
  void _publishManifestDiagnostics() {
    if (!_initialized) {
      return;
    }
    final current = _projects.manifestProblems;
    final uris = {...current.keys, ..._publishedManifestProblems.keys};
    for (final manifestUri in uris) {
      final problems = current[manifestUri] ?? const <ManifestProblem>[];
      final published = _publishedManifestProblems[manifestUri] ?? const [];
      if (problems.length == published.length &&
          Iterable<int>.generate(problems.length)
              .every((i) => problems[i] == published[i])) {
        continue;
      }
      if (problems.isEmpty) {
        _publishedManifestProblems.remove(manifestUri);
      } else {
        _publishedManifestProblems[manifestUri] = problems;
      }
      _connection.sendDiagnostics(
        PublishDiagnosticsParams(
          uri: manifestUri,
          diagnostics: [
            for (final problem in problems)
              Diagnostic(
                range: _zeroRange,
                message: problem.message,
                severity: problem.isError
                    ? DiagnosticSeverity.Error
                    : DiagnosticSeverity.Warning,
                source: 'neo',
              ),
          ],
        ),
      );
    }
  }

  Future<void> _onInitialized(InitializedParams params) async {
    _initialized = true;
    _publishManifestDiagnostics();
    if (!_supportsDynamicWatchedFiles) {
      return;
    }
    try {
      await _connection.sendRequest(
        'client/registerCapability',
        RegistrationParams(
          registrations: [
            Registration(
              id: 'neo-watched-files',
              method: 'workspace/didChangeWatchedFiles',
              registerOptions: DidChangeWatchedFilesRegistrationOptions(
                watchers: [
                  FileSystemWatcher(globPattern: Either2.t1('**/neo.toml')),
                  FileSystemWatcher(globPattern: Either2.t1('**/*.neo')),
                ],
              ).toJson(),
            ),
          ],
        ).toJson(),
      );
    } catch (e) {
      stderr.writeln('Failed to register file watchers: $e');
    }
  }

  Future<void> _onDidChangeWatchedFiles(
    DidChangeWatchedFilesParams params,
  ) async {
    var shouldReloadProjects = false;
    final changedNeoFiles = <Uri>{};

    for (final change in params.changes) {
      if (!isFileUri(change.uri, allowEmptyScheme: false)) {
        continue;
      }
      final normUri = normalizeFileUri(change.uri);
      final fileName =
          normUri.pathSegments.isNotEmpty ? normUri.pathSegments.last : '';

      if (fileName == neoProjectFileName) {
        shouldReloadProjects = true;
      } else if (fileName.endsWith('.neo')) {
        if (change.type != FileChangeType.Changed &&
            (fileName == 'main.neo' || _projects.isEntryUri(normUri))) {
          shouldReloadProjects = true;
        }
        if (!_openDocuments.containsKey(normUri)) {
          changedNeoFiles.add(normUri);
        }
      }
    }

    if (shouldReloadProjects) {
      _projects.reload();
      _dependencies.clear();
      for (final openUri in _openDocuments.keys) {
        _projects.ensureProjectDiscovered(openUri);
        _scheduleValidation(openUri);
      }
      _publishManifestDiagnostics();
      return;
    }

    for (final fileUri in changedNeoFiles) {
      _scheduleValidation(fileUri);
    }
  }

  Future<void> _onDidOpen(DidOpenTextDocumentParams params) async {
    final normUri = normalizeFileUri(params.textDocument.uri);
    _openDocuments[normUri] = params.textDocument.text;
    _clientUris[normUri] = params.textDocument.uri;
    _projects.ensureProjectDiscovered(normUri);
    _publishManifestDiagnostics();

    _scheduleValidation(normUri);
  }

  Future<void> _onDidChange(DidChangeTextDocumentParams params) async {
    final contentChanges = params.contentChanges
        .map((e) => TextDocumentContentChangeEvent2.fromJson(
            e.toJson() as Map<String, dynamic>))
        .toList();
    if (contentChanges.isEmpty) {
      return;
    }

    final normUri = normalizeFileUri(params.textDocument.uri);
    _openDocuments[normUri] = contentChanges.last.text;
    _clientUris[normUri] = params.textDocument.uri;

    _scheduleValidation(normUri);
  }

  Future<void> _onDidClose(DidCloseTextDocumentParams params) async {
    final normUri = normalizeFileUri(params.textDocument.uri);
    _openDocuments.remove(normUri);
    final closedClientUri =
        _clientUris.remove(normUri) ?? params.textDocument.uri;

    _projects.removeFileOverride(normUri);
    _scheduleValidation(normUri, closedClientUri: closedClientUri);
  }

  void _syncOverrides(NeoSolver solver) {
    for (final MapEntry(key: docUri, value: text) in _openDocuments.entries) {
      solver.overrideFileContents(docUri, text);
    }
  }

  Future<Map<Uri, List<Diagnostic>>> _runSolver(NeoSolver solver) async {
    _syncOverrides(solver);
    await solver.run();

    for (final entry in solver.importsByFile.entries) {
      _dependencies.updateImports(entry.key, entry.value);
    }

    return {
      for (final MapEntry(key: fileUri, value: fileErrors)
          in solver.errorsByFile.entries)
        fileUri: [
          ...fileErrors.parseErrors.map(_convertParseErrorToDiagnostic),
          ...fileErrors.symErrors.map(_convertSymErrorToDiagnostic),
        ],
    };
  }

  bool _isTargetStale(Uri changedNormUri, Uri targetUri) {
    if (_pendingValidations.isEmpty) {
      return false;
    }
    if (_pendingValidations.containsKey(changedNormUri) ||
        _pendingValidations.containsKey(targetUri)) {
      return true;
    }
    return _dependencies
        .transitiveDependentsOfAll(_pendingValidations.keys)
        .contains(targetUri);
  }

  Future<void> _validateWorkspaceEntry(
    Uri changedNormUri,
    Set<Uri> affectedAll,
    Map<Uri, List<Diagnostic>> diagnosticsByUri,
  ) async {
    final workspaceCompiler = _projects.resolveProject(changedNormUri)?.compiler;
    if (workspaceCompiler == null) {
      return;
    }

    final entryUri = workspaceCompiler.entryUri;
    if (!_openDocuments.containsKey(entryUri) &&
        !File(entryUri.toFilePath()).existsSync()) {
      return;
    }

    final shouldRunWorkspace =
        !_dependencies.hasIndexed(entryUri) || affectedAll.contains(entryUri);
    if (!shouldRunWorkspace) {
      return;
    }

    try {
      diagnosticsByUri.addAll(await _runSolver(workspaceCompiler));
    } catch (e) {
      _dependencies.ensureIndexed(entryUri);
      diagnosticsByUri[entryUri] = [_internalErrorDiagnostic(e)];
    }
  }

  Future<void> _validateOpenTargets(
    Uri changedNormUri,
    Set<Uri> targetsToPublish,
    Map<Uri, List<Diagnostic>> diagnosticsByUri,
  ) async {
    for (final targetUri in targetsToPublish) {
      if (diagnosticsByUri.containsKey(targetUri) ||
          _isTargetStale(changedNormUri, targetUri)) {
        continue;
      }
      try {
        final rootUri = _projects.resolveProject(targetUri)?.rootUri;
        final fileSolver = NeoSolver(targetUri, rootUri: rootUri);
        final fileResults = await _runSolver(fileSolver);
        for (final entry in fileResults.entries) {
          if (entry.key == targetUri ||
              (rootUri != null &&
                  _projects.resolveProject(entry.key)?.rootUri == rootUri)) {
            diagnosticsByUri.putIfAbsent(entry.key, () => entry.value);
          }
        }
        diagnosticsByUri.putIfAbsent(targetUri, () => const []);
      } catch (e) {
        diagnosticsByUri[targetUri] = [_internalErrorDiagnostic(e)];
      }
    }
  }

  void _publishDiagnostics(
    Uri changedNormUri,
    Set<Uri> targetsToPublish,
    Map<Uri, List<Diagnostic>> diagnosticsByUri, {
    Uri? closedUri,
    Uri? closedClientUri,
  }) {
    for (final targetUri in targetsToPublish) {
      if (!_openDocuments.containsKey(targetUri) ||
          _isTargetStale(changedNormUri, targetUri)) {
        continue;
      }
      final diagnostics = diagnosticsByUri[targetUri];
      if (diagnostics != null) {
        _connection.sendDiagnostics(
          PublishDiagnosticsParams(
            diagnostics: diagnostics,
            uri: _clientUris[targetUri] ?? targetUri,
          ),
        );
      }
    }

    if (closedUri != null &&
        !_openDocuments.containsKey(closedUri) &&
        !_pendingValidations.containsKey(changedNormUri)) {
      _connection.sendDiagnostics(
        PublishDiagnosticsParams(
          diagnostics: diagnosticsByUri[closedUri] ?? const [],
          uri: closedClientUri ?? closedUri,
        ),
      );
    }
  }

  Future<void> _validateAndPublish(
    Uri changedNormUri, {
    Uri? closedUri,
    Uri? closedClientUri,
  }) async {
    final diagnosticsByUri = <Uri, List<Diagnostic>>{};
    final affectedAll = _dependencies.transitiveDependents(changedNormUri);
    final affectedOpen = <Uri>{
      for (final uri in affectedAll)
        if (_openDocuments.containsKey(uri)) uri,
    };

    await _validateWorkspaceEntry(
        changedNormUri, affectedAll, diagnosticsByUri);
    if (_pendingValidations.containsKey(changedNormUri)) {
      return;
    }

    // Recompute affected open files in case priming the project compiler
    // discovered new dependency edges.
    final targetsToPublish = <Uri>{
      ...affectedOpen,
      for (final uri in _dependencies.transitiveDependents(changedNormUri))
        if (_openDocuments.containsKey(uri)) uri,
    };

    await _validateOpenTargets(
        changedNormUri, targetsToPublish, diagnosticsByUri);
    if (_pendingValidations.containsKey(changedNormUri)) {
      return;
    }

    _publishDiagnostics(
      changedNormUri,
      targetsToPublish,
      diagnosticsByUri,
      closedUri: closedUri,
      closedClientUri: closedClientUri,
    );
  }

  Future<void> _drainValidations() async {
    if (_isDraining) {
      return;
    }
    _isDraining = true;
    try {
      while (_pendingValidations.isNotEmpty) {
        // Wait for a quiet period so bursts of edits coalesce into one solve.
        // Always yield at least once so already-buffered notifications are seen.
        await Future<void>.delayed(Duration.zero);
        while (_sinceLastSchedule.elapsed < _debounce) {
          await Future<void>.delayed(_debounce - _sinceLastSchedule.elapsed);
        }
        if (_pendingValidations.isEmpty) {
          break;
        }
        final nextUri = _pendingValidations.keys.last;
        final closedClientUri = _pendingValidations.remove(nextUri);
        try {
          await _validateAndPublish(
            nextUri,
            closedUri: closedClientUri != null ? nextUri : null,
            closedClientUri: closedClientUri,
          );
        } catch (e) {
          stderr.writeln('LSP validation error: $e');
        }
      }
    } finally {
      _isDraining = false;
    }
  }

  void _scheduleValidation(Uri normUri, {Uri? closedClientUri}) {
    // Move to the top of the LinkedHashMap so _drainValidations pops LIFO.
    // Keep a pending "closed" marker if this re-schedule doesn't carry one
    // (e.g. a watched-file event for a file that was just closed).
    final previousClosedUri = _pendingValidations.remove(normUri);
    _pendingValidations[normUri] = closedClientUri ?? previousClosedUri;
    _sinceLastSchedule
      ..reset()
      ..start();
    unawaited(_drainValidations());
  }
}

Range _rangeOf(FileSpan span) => Range(
      start: Position(line: span.start.line, character: span.start.column),
      end: Position(line: span.end.line, character: span.end.column),
    );

Diagnostic _buildDiagnostic({
  required FileSpan span,
  required String title,
  required String message,
  required DiagnosticSeverity severity,
}) {
  return Diagnostic(
    range: _rangeOf(span),
    message: "$title\n$message",
    severity: severity,
  );
}

Diagnostic _internalErrorDiagnostic(Object error) {
  return Diagnostic(
    message: error.toString(),
    range: _zeroRange,
    severity: DiagnosticSeverity.Error,
  );
}

Diagnostic _convertParseErrorToDiagnostic(ParseError error) {
  return _buildDiagnostic(
    span: error.location,
    title: error.title,
    message: error.message,
    severity: DiagnosticSeverity.Error,
  );
}

Diagnostic _convertSymErrorToDiagnostic(NeoSymError error) {
  return _buildDiagnostic(
    span: error.rootNode.span,
    title: error.title,
    message: error.message,
    severity: DiagnosticSeverity(error.severity),
  );
}
