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

    unawaited(runLsp(serverConn));
    unawaited(clientConn.listen());

    addTearDown(() async {
      await clientConn.close();
      await serverConn.close();
      await diagnosticsQueue.close();
    });

    await clientConn.sendRequest(
      'initialize',
      InitializeParams(
        capabilities: ClientCapabilities(),
        workspaceFolders: [
          WorkspaceFolder(name: workspaceName, uri: workspace.uri),
        ],
      ).toJson(),
    );

    clientConn.sendNotification(
      'initialized',
      InitializedParams().toJson(),
    );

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

  test('LSP publishes neo.toml errors at position 0:0', () async {
    final lsp = await _LspTestHarness.start(
      'neo_lsp_manifest_',
      {
        'neo.toml': '[project]\nroot = 123\n',
        'src/main.neo': _passThrough('Top', top: true),
      },
      workspaceName: 'manifest',
    );

    final broken = await lsp.latestDiagnosticsFor('neo.toml');
    expect(broken.diagnostics, hasLength(1));
    expect(broken.diagnostics.single.severity, DiagnosticSeverity.Error);
    expect(broken.diagnostics.single.message, contains('"root" must be'));
    expect(broken.diagnostics.single.range.start.line, 0);
    expect(broken.diagnostics.single.range.start.character, 0);
  });
}
