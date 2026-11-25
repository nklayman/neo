import 'dart:async';
import 'dart:io';

import 'package:lsp_server/lsp_server.dart';
import 'package:neo_cli/lsp.dart';
import 'package:test/test.dart';

const _pubPair = '''
pub struct Pair {
  a: Int(32),
  b: Int(32),
}
''';

const _privatePair = '''
struct Pair {
  a: Int(32),
  b: Int(32),
}
''';

String _pairConsumer(String importPath, {String moduleName = 'Top'}) => '''
import $importPath;

@top
module $moduleName(t: Timing) {
  input p(t): Pair,
  output out(t): Int(32),
} {
  assign out = p.a + p.b;
}
''';

String _passThrough(String moduleName, {bool top = false}) => '''
${top ? '@top\n' : ''}module $moduleName(t: Timing) {
  input x(t): Int(32),
  output y(t): Int(32),
} {
  assign y = x;
}
''';

class _LspTestHarness {
  final Directory workspace;
  final Connection _clientConn;
  final StreamController<PublishDiagnosticsParams> _diagnosticsQueue;
  final List<PublishDiagnosticsParams> published = [];

  _LspTestHarness._(
    this.workspace,
    this._clientConn,
    this._diagnosticsQueue,
  );

  static Future<_LspTestHarness> start(
    String tempPrefix,
    Map<String, String> files, {
    String workspaceName = 'test',
    bool dynamicWatchedFiles = false,
    List<RegistrationParams>? registeredCapabilitiesOut,
    Duration? debounce,
  }) async {
    final workspace = Directory.systemTemp.createTempSync(tempPrefix);
    addTearDown(() => workspace.deleteSync(recursive: true));

    for (final entry in files.entries) {
      final file = File('${workspace.path}/${entry.key}');
      file.parent.createSync(recursive: true);
      file.writeAsStringSync(entry.value);
    }

    final clientToServer = StreamController<List<int>>();
    final serverToClient = StreamController<List<int>>();
    final serverConn = Connection(clientToServer.stream, serverToClient.sink);
    final clientConn = Connection(serverToClient.stream, clientToServer.sink);
    final diagnosticsQueue =
        StreamController<PublishDiagnosticsParams>.broadcast();

    final harness = _LspTestHarness._(
      workspace,
      clientConn,
      diagnosticsQueue,
    );

    clientConn.onNotification('textDocument/publishDiagnostics',
        (params) async {
      final parsed = PublishDiagnosticsParams.fromJson(
          params.value as Map<String, dynamic>);
      harness.published.add(parsed);
      diagnosticsQueue.add(parsed);
    });

    final registrationCompleter = Completer<void>();
    if (dynamicWatchedFiles) {
      await clientConn.onRequest('client/registerCapability', (params) async {
        registeredCapabilitiesOut?.add(
          RegistrationParams.fromJson(params.value as Map<String, dynamic>),
        );
        if (!registrationCompleter.isCompleted) {
          registrationCompleter.complete();
        }
        return null;
      });
    }

    unawaited(debounce == null
        ? runLsp(serverConn)
        : runLsp(serverConn, debounce: debounce));
    unawaited(clientConn.listen());

    addTearDown(() async {
      await clientConn.close();
      await serverConn.close();
      await diagnosticsQueue.close();
    });

    await clientConn.sendRequest(
      'initialize',
      InitializeParams(
        capabilities: ClientCapabilities(
          workspace: dynamicWatchedFiles
              ? WorkspaceClientCapabilities(
                  didChangeWatchedFiles:
                      DidChangeWatchedFilesClientCapabilities(
                    dynamicRegistration: true,
                  ),
                )
              : null,
        ),
        workspaceFolders: [
          WorkspaceFolder(name: workspaceName, uri: workspace.uri),
        ],
      ).toJson(),
    );

    clientConn.sendNotification(
      'initialized',
      InitializedParams().toJson(),
    );
    if (dynamicWatchedFiles) {
      await registrationCompleter.future;
    }

    return harness;
  }

  File file(String relativePath) => File('${workspace.path}/$relativePath');
  Uri uri(String relativePath) => file(relativePath).uri;

  Future<PublishDiagnosticsParams> latestDiagnosticsFor(String relativePath) {
    final targetUri = uri(relativePath);
    final existing = published.where((d) => d.uri == targetUri).lastOrNull;
    return existing != null
        ? Future.value(existing)
        : nextDiagnosticsFor(relativePath);
  }

  Future<PublishDiagnosticsParams> nextDiagnosticsFor(String relativePath) {
    final targetUri = uri(relativePath);
    return _diagnosticsQueue.stream.firstWhere((d) => d.uri == targetUri);
  }

  void open(String relativePath, {String? text, int version = 1}) {
    final target = file(relativePath);
    _clientConn.sendNotification(
      'textDocument/didOpen',
      DidOpenTextDocumentParams(
        textDocument: TextDocumentItem(
          languageId: 'neo',
          text: text ?? target.readAsStringSync(),
          uri: target.uri,
          version: version,
        ),
      ).toJson(),
    );
  }

  void change(String relativePath, String text, {required int version}) {
    _clientConn.sendNotification(
      'textDocument/didChange',
      DidChangeTextDocumentParams(
        contentChanges: [
          Either2.t2(TextDocumentContentChangeEvent2(text: text)),
        ],
        textDocument: VersionedTextDocumentIdentifier(
          uri: uri(relativePath),
          version: version,
        ),
      ).toJson(),
    );
  }

  void sendEmptyChange(String relativePath, {required int version}) {
    _clientConn.sendNotification(
      'textDocument/didChange',
      DidChangeTextDocumentParams(
        contentChanges: const [],
        textDocument: VersionedTextDocumentIdentifier(
          uri: uri(relativePath),
          version: version,
        ),
      ).toJson(),
    );
  }

  void close(String relativePath) {
    _clientConn.sendNotification(
      'textDocument/didClose',
      DidCloseTextDocumentParams(
        textDocument: TextDocumentIdentifier(uri: uri(relativePath)),
      ).toJson(),
    );
  }

  void notifyWatchedFiles(
      List<(String relativePath, FileChangeType type)> events) {
    _clientConn.sendNotification(
      'workspace/didChangeWatchedFiles',
      DidChangeWatchedFilesParams(
        changes: [
          for (final (path, type) in events)
            FileEvent(uri: uri(path), type: type),
        ],
      ).toJson(),
    );
  }
}

void main() {
  test(
      'LSP updates importer diagnostics live on unsaved imported edits and reverts on close',
      () async {
    final lsp = await _LspTestHarness.start('neo_lsp_import_', {
      'src/types.neo': _pubPair,
      'src/main.neo': _pairConsumer('types::Pair'),
    });

    final mainOpenDiagFuture = lsp.nextDiagnosticsFor('src/main.neo');
    lsp.open('src/main.neo');
    expect((await mainOpenDiagFuture).diagnostics, isEmpty);

    // Unsaved edit removing `pub` -> main.neo gets PrivateImport
    final privateErrFuture = lsp.nextDiagnosticsFor('src/main.neo');
    lsp.open('src/types.neo', text: _privatePair);
    final privateDiag = await privateErrFuture;
    expect(privateDiag.diagnostics, isNotEmpty);
    expect(privateDiag.diagnostics.first.message, contains('Private import'));

    // Restore `pub` via didChange -> main.neo diagnostics clear
    final clearedFuture = lsp.nextDiagnosticsFor('src/main.neo');
    lsp.change('src/types.neo', _pubPair, version: 2);
    expect((await clearedFuture).diagnostics, isEmpty);

    // Break types.neo again, then close it -> reverts to disk and clears both
    final brokenAgainFuture = Future.wait([
      lsp.nextDiagnosticsFor('src/main.neo'),
      lsp.nextDiagnosticsFor('src/types.neo'),
    ]);
    lsp.change(
      'src/types.neo',
      'pub struct Pair {\n  a: Int(32),\n  bad syntax here\n}\n',
      version: 3,
    );
    final [brokenMainDiag, brokenTypesDiag] = await brokenAgainFuture;
    expect(brokenMainDiag.diagnostics, isNotEmpty);
    expect(brokenTypesDiag.diagnostics, isNotEmpty);

    final revertedFuture = Future.wait([
      lsp.nextDiagnosticsFor('src/main.neo'),
      lsp.nextDiagnosticsFor('src/types.neo'),
    ]);
    lsp.close('src/types.neo');
    final [revertedMainDiag, revertedTypesDiag] = await revertedFuture;
    expect(revertedMainDiag.diagnostics, isEmpty);
    expect(revertedTypesDiag.diagnostics, isEmpty);
  });

  test(
      'LSP only reruns diagnostics for open files that depend on the changed file',
      () async {
    final lsp = await _LspTestHarness.start('neo_lsp_deps_', {
      'src/types.neo': _pubPair,
      'src/main.neo': _pairConsumer('types::Pair'),
      'src/unrelated.neo': _passThrough('Standalone'),
    });

    final fMain = lsp.nextDiagnosticsFor('src/main.neo');
    lsp.open('src/main.neo');
    await fMain;

    final fUnrelated = lsp.nextDiagnosticsFor('src/unrelated.neo');
    lsp.open('src/unrelated.neo');
    await fUnrelated;

    final fTypesAndMain = Future.wait([
      lsp.nextDiagnosticsFor('src/types.neo'),
      lsp.nextDiagnosticsFor('src/main.neo'),
    ]);
    lsp.open('src/types.neo');
    await fTypesAndMain;

    lsp.published.clear();
    final mainUpdated = lsp.nextDiagnosticsFor('src/main.neo');
    lsp.change('src/types.neo', _privatePair, version: 2);
    expect((await mainUpdated).diagnostics, isNotEmpty);

    await Future<void>.delayed(const Duration(milliseconds: 50));
    expect(
      lsp.published.where((d) => d.uri == lsp.uri('src/unrelated.neo')),
      isEmpty,
    );

    lsp.published.clear();
    final unrelatedUpdated = lsp.nextDiagnosticsFor('src/unrelated.neo');
    lsp.change(
      'src/unrelated.neo',
      'module Standalone(t: Timing) {\n  input x(t): Int(32),\n  output y(t): Int(32),\n} {\n  assign y = x + 1#32;\n}\n',
      version: 2,
    );
    await unrelatedUpdated;
    await Future<void>.delayed(const Duration(milliseconds: 50));
    expect(
      lsp.published.where((d) => d.uri == lsp.uri('src/main.neo')),
      isEmpty,
    );
    expect(
      lsp.published.where((d) => d.uri == lsp.uri('src/types.neo')),
      isEmpty,
    );

    lsp.sendEmptyChange('src/unrelated.neo', version: 3);
    await Future<void>.delayed(const Duration(milliseconds: 50));
  });

  test(
      'LSP uses neo.toml custom root/entry and updates transitive multi-hop dependents',
      () async {
    final lsp = await _LspTestHarness.start(
      'neo_lsp_toml_',
      {
        'neo.toml': '[project]\nroot = "lib"\nentry = "lib/app.neo"\n',
        'lib/types.neo': _pubPair,
        'lib/reexport.neo': 'pub import types::Pair;\n',
        'lib/app.neo': _pairConsumer('reexport::Pair', moduleName: 'App'),
      },
      workspaceName: 'toml_test',
    );

    final appOpenFuture = lsp.nextDiagnosticsFor('lib/app.neo');
    lsp.open('lib/app.neo');
    expect((await appOpenFuture).diagnostics, isEmpty);

    // Edit types.neo (2 hops away from app.neo) to remove field `b`
    final appErrFuture = lsp.nextDiagnosticsFor('lib/app.neo');
    lsp.open('lib/types.neo', text: 'pub struct Pair {\n  a: Int(32),\n}\n');
    expect((await appErrFuture).diagnostics, isNotEmpty);
  });

  test(
      'LSP lazily discovers multiple and nested neo.toml projects in one workspace',
      () async {
    final lsp = await _LspTestHarness.start(
      'neo_lsp_multiproj_',
      {
        'src/main.neo': _passThrough('Outer', top: true),
        'projects/proj_a/neo.toml':
            '[project]\nroot = "lib"\nentry = "lib/main.neo"\n',
        'projects/proj_a/lib/types.neo': 'pub struct Word { v: Int(16) }\n',
        'projects/proj_a/lib/sub/helper.neo': '''
import types::Word;
pub module PassWord(t: Timing) {
  input x(t): Word,
  output y(t): Word,
} {
  assign y = x;
}
''',
        'projects/proj_a/lib/main.neo': '''
import types::Word;
import sub::helper::PassWord;
@top
module TopA(t: Timing) {
  input x(t): Word,
  output y(t): Word,
} {
  mod p = PassWord(t);
  assign p.x = x;
  assign y = p.y;
}
''',
        'projects/proj_b/neo.toml': '[project]\nroot = "src"\n',
        'projects/proj_b/src/defs.neo': 'pub enum Flag { Off = 0, On = 1 }\n',
        'projects/proj_b/src/alu/alu.neo': '''
import defs::Flag;
pub module FlagPass(t: Timing) {
  input f(t): Flag,
  output out(t): Flag,
} {
  assign out = f;
}
''',
      },
      workspaceName: 'monorepo',
    );

    final helperFuture =
        lsp.nextDiagnosticsFor('projects/proj_a/lib/sub/helper.neo');
    lsp.open('projects/proj_a/lib/sub/helper.neo');
    expect((await helperFuture).diagnostics, isEmpty);

    final mainAFuture = lsp.nextDiagnosticsFor('projects/proj_a/lib/main.neo');
    lsp.open('projects/proj_a/lib/main.neo');
    expect((await mainAFuture).diagnostics, isEmpty);

    final mainABroken = lsp.nextDiagnosticsFor('projects/proj_a/lib/main.neo');
    lsp.open(
      'projects/proj_a/lib/types.neo',
      text: 'struct Word { v: Int(16) }\n',
    );
    expect((await mainABroken).diagnostics, isNotEmpty);

    final aluBFuture =
        lsp.nextDiagnosticsFor('projects/proj_b/src/alu/alu.neo');
    lsp.open('projects/proj_b/src/alu/alu.neo');
    expect((await aluBFuture).diagnostics, isEmpty);
  });

  test(
      'LSP dynamically registers watched file patterns and reloads on neo.toml and external .neo changes',
      () async {
    final registrations = <RegistrationParams>[];
    final lsp = await _LspTestHarness.start(
      'neo_lsp_watch_',
      {
        'neo.toml': '[project]\nroot = "src"\n',
        'lib/types.neo': _pubPair,
        'lib/app.neo': _pairConsumer('types::Pair', moduleName: 'App'),
      },
      workspaceName: 'watch_test',
      dynamicWatchedFiles: true,
      registeredCapabilitiesOut: registrations,
    );

    expect(registrations, hasLength(1));
    final registration = registrations.single.registrations.single;
    expect(registration.method, 'workspace/didChangeWatchedFiles');
    final options = DidChangeWatchedFilesRegistrationOptions.fromJson(
      registration.registerOptions as Map<String, Object?>,
    );
    final globs = options.watchers
        .map((w) => w.globPattern.map((s) => s, (p) => p.pattern))
        .toList();
    expect(globs, containsAll(['**/neo.toml', '**/*.neo']));

    // Initially neo.toml points at `src`, so lib/app.neo fails to find types::Pair
    final initialDiagFuture = lsp.nextDiagnosticsFor('lib/app.neo');
    lsp.open('lib/app.neo');
    final initialDiag = await initialDiagFuture;
    expect(initialDiag.diagnostics, isNotEmpty);
    expect(initialDiag.diagnostics.first.message, contains('Module not found'));

    // Update neo.toml on disk to point at `lib` and notify watcher -> clears
    lsp
        .file('neo.toml')
        .writeAsStringSync('[project]\nroot = "lib"\nentry = "lib/app.neo"\n');
    final reloadedDiagFuture = lsp.nextDiagnosticsFor('lib/app.neo');
    lsp.notifyWatchedFiles([('neo.toml', FileChangeType.Changed)]);
    expect((await reloadedDiagFuture).diagnostics, isEmpty);

    // Modify unopened lib/types.neo on disk -> lib/app.neo gets PrivateImport
    lsp.file('lib/types.neo').writeAsStringSync(_privatePair);
    final externalEditFuture = lsp.nextDiagnosticsFor('lib/app.neo');
    lsp.notifyWatchedFiles([('lib/types.neo', FileChangeType.Changed)]);
    final externalEditDiag = await externalEditFuture;
    expect(externalEditDiag.diagnostics, isNotEmpty);
    expect(
        externalEditDiag.diagnostics.first.message, contains('Private import'));

    // Delete unopened lib/types.neo -> ImportNotFound, then recreate -> clears
    lsp.file('lib/types.neo').deleteSync();
    final deletedFuture = lsp.nextDiagnosticsFor('lib/app.neo');
    lsp.notifyWatchedFiles([('lib/types.neo', FileChangeType.Deleted)]);
    final deletedDiag = await deletedFuture;
    expect(deletedDiag.diagnostics, isNotEmpty);
    expect(deletedDiag.diagnostics.first.message, contains('Module not found'));

    lsp.file('lib/types.neo').writeAsStringSync(_pubPair);
    final recreatedFuture = lsp.nextDiagnosticsFor('lib/app.neo');
    lsp.notifyWatchedFiles([('lib/types.neo', FileChangeType.Created)]);
    expect((await recreatedFuture).diagnostics, isEmpty);
  });

  test('LSP publishes neo.toml problems at position 0:0 and clears when fixed',
      () async {
    final mainSource = _passThrough('Top', top: true);
    final lsp = await _LspTestHarness.start(
      'neo_lsp_manifest_',
      {
        'neo.toml': '[project]\nroot = 123\n',
        'src/main.neo': mainSource,
      },
      workspaceName: 'manifest',
      dynamicWatchedFiles: true,
    );

    // 1. Malformed manifest -> error diagnostic on neo.toml at 0:0.
    final broken = await lsp.latestDiagnosticsFor('neo.toml');
    expect(broken.diagnostics, hasLength(1));
    expect(broken.diagnostics.single.severity, DiagnosticSeverity.Error);
    expect(broken.diagnostics.single.message, contains('"root" must be'));
    expect(broken.diagnostics.single.range.start.line, 0);
    expect(broken.diagnostics.single.range.start.character, 0);

    // 2. Unknown key and missing entry -> warnings at 0:0.
    final warned = lsp.nextDiagnosticsFor('neo.toml');
    lsp.file('neo.toml').writeAsStringSync(
        '[project]\nroot = "src"\nentry = "src/top.neo"\nentrypoint = "x"\n');
    lsp.notifyWatchedFiles([('neo.toml', FileChangeType.Changed)]);
    final warnings = (await warned).diagnostics;
    expect(warnings, hasLength(2));
    expect(warnings.map((d) => d.severity),
        everyElement(DiagnosticSeverity.Warning));
    expect(warnings.map((d) => d.message),
        containsAll([contains('"entrypoint"'), contains('does not exist')]));
    expect(warnings.every((d) => d.range.start.line == 0), isTrue);

    // 3. Creating the configured entry reloads the project and clears that warning.
    final afterCreate = lsp.nextDiagnosticsFor('neo.toml');
    lsp.file('src/top.neo').writeAsStringSync(mainSource);
    lsp.notifyWatchedFiles([('src/top.neo', FileChangeType.Created)]);
    final remaining = (await afterCreate).diagnostics;
    expect(remaining, hasLength(1));
    expect(remaining.single.message, contains('"entrypoint"'));

    // 4. Fully fixed -> diagnostics cleared.
    final cleared = lsp.nextDiagnosticsFor('neo.toml');
    lsp
        .file('neo.toml')
        .writeAsStringSync('[project]\nroot = "src"\nentry = "src/top.neo"\n');
    lsp.notifyWatchedFiles([('neo.toml', FileChangeType.Changed)]);
    expect((await cleared).diagnostics, isEmpty);
  });

  test('LSP drops superseded queued document versions during rapid edits',
      () async {
    final lsp = await _LspTestHarness.start(
      'neo_lsp_coalesce_',
      {'src/main.neo': _passThrough('Top', top: true)},
      workspaceName: 'coalesce',
    );

    final initialFuture = lsp.nextDiagnosticsFor('src/main.neo');
    lsp.open('src/main.neo');
    expect((await initialFuture).diagnostics, isEmpty);

    lsp.published.clear();
    final finalDiagFuture = lsp.nextDiagnosticsFor('src/main.neo');
    for (var v = 2; v <= 4; v++) {
      lsp.change('src/main.neo', 'broken syntax $v', version: v);
    }
    lsp.change(
      'src/main.neo',
      '@top\nmodule Top(t: Timing) {\n  input x(t): Int(32),\n  output y(t): Int(32),\n} {\n  assign y = x + 1#32;\n}\n',
      version: 5,
    );

    expect((await finalDiagFuture).diagnostics, isEmpty);

    await Future<void>.delayed(const Duration(milliseconds: 50));
    expect(
      lsp.published.where((d) => d.uri == lsp.uri('src/main.neo')),
      hasLength(1),
    );
  });

  test(
      'LSP processes pending validations in LIFO order (most recently edited first)',
      () async {
    final lsp = await _LspTestHarness.start(
      'neo_lsp_lifo_',
      {
        'src/a.neo': _passThrough('ModA'),
        'src/b.neo': _passThrough('ModB'),
      },
      workspaceName: 'lifo',
    );

    final bothDone = Future.wait([
      lsp.nextDiagnosticsFor('src/a.neo'),
      lsp.nextDiagnosticsFor('src/b.neo'),
    ]);
    lsp.open('src/a.neo');
    lsp.open('src/b.neo');
    await bothDone;

    expect(
      lsp.published.map((d) => d.uri).toList(),
      [lsp.uri('src/b.neo'), lsp.uri('src/a.neo')],
    );
  });

  test('LSP debounces edits arriving within the quiet period into one solve',
      () async {
    final mainSource = _passThrough('Top', top: true);
    final lsp = await _LspTestHarness.start(
      'neo_lsp_debounce_',
      {'src/main.neo': mainSource},
      workspaceName: 'debounce',
      debounce: const Duration(milliseconds: 300),
    );

    final initial = lsp.nextDiagnosticsFor('src/main.neo');
    lsp.open('src/main.neo');
    expect((await initial).diagnostics, isEmpty);

    lsp.published.clear();
    final finalDiag = lsp.nextDiagnosticsFor('src/main.neo');
    for (var v = 2; v <= 4; v++) {
      lsp.change('src/main.neo', 'broken syntax $v', version: v);
      await Future<void>.delayed(const Duration(milliseconds: 50));
    }
    lsp.change('src/main.neo', mainSource, version: 5);
    expect((await finalDiag).diagnostics, isEmpty);

    await Future<void>.delayed(const Duration(milliseconds: 400));
    expect(
      lsp.published.where((d) => d.uri == lsp.uri('src/main.neo')),
      hasLength(1),
    );
  });
}
