import 'dart:io';

import 'package:neo/neo.dart';
import 'package:test/test.dart';

Directory _createTempProject(Map<String, String> files) {
  final root = Directory.systemTemp.createTempSync('neo_project_test_');
  for (final entry in files.entries) {
    final file = File('${root.path}/${entry.key}');
    file.parent.createSync(recursive: true);
    file.writeAsStringSync(entry.value);
  }
  return root;
}

void main() {
  group('neo.toml project discovery', () {
    test('discovers default src/ root and main.neo from empty neo.toml', () {
      final root = _createTempProject({
        'neo.toml': '',
        'src/main.neo': '',
        'src/alu/adder.neo': '',
      });
      addTearDown(() => root.deleteSync(recursive: true));

      final adderUri = File('${root.path}/src/alu/adder.neo').uri;
      final project = findNeoProject(adderUri);
      expect(project, isNotNull);
      expect(
        project!.rootUri,
        normalizeDirectoryUri(Directory('${root.path}/src').uri),
      );
      expect(
        project.entryUri,
        normalizeFileUri(File('${root.path}/src/main.neo').uri),
      );
    });

    test('supports custom [project] root and entry fields in neo.toml', () {
      final root = _createTempProject({
        'neo.toml': '''
[project]
root = "lib"
entry = "lib/app.neo"
''',
        'lib/app.neo': '',
        'lib/sub/mod.neo': '',
      });
      addTearDown(() => root.deleteSync(recursive: true));

      final modUri = File('${root.path}/lib/sub/mod.neo').uri;
      final project = findNeoProject(modUri);
      expect(project, isNotNull);
      expect(
        project!.rootUri,
        normalizeDirectoryUri(Directory('${root.path}/lib').uri),
      );
      expect(
        project.entryUri,
        normalizeFileUri(File('${root.path}/lib/app.neo').uri),
      );
    });

    test('throws NeoManifestException on malformed neo.toml', () {
      final badType = _createTempProject({
        'neo.toml': '[project]\nroot = 123\n',
      });
      addTearDown(() => badType.deleteSync(recursive: true));
      expect(() => loadNeoProject(badType.uri), throwsFormatException);

      final badSection = _createTempProject({
        'neo.toml': 'project = "not-a-table"\n',
      });
      addTearDown(() => badSection.deleteSync(recursive: true));
      expect(() => loadNeoProject(badSection.uri), throwsFormatException);

      final topLevelKeys = _createTempProject({
        'neo.toml': 'root = "src"\n',
      });
      addTearDown(() => topLevelKeys.deleteSync(recursive: true));
      expect(() => loadNeoProject(topLevelKeys.uri), throwsFormatException);

      final badSyntax = _createTempProject({
        'neo.toml': '[project]\nroot = [unclosed\n',
      });
      addTearDown(() => badSyntax.deleteSync(recursive: true));
      expect(
        () => loadNeoProject(badSyntax.uri),
        throwsA(isA<NeoManifestException>()
            .having((e) => e.manifestUri.path, 'manifestUri',
                endsWith('/neo.toml'))),
      );
    });

    test('reports unknown keys, missing root and missing entry as warnings', () {
      final root = _createTempProject({
        'neo.toml': '''
name = "demo"
[project]
root = "lib"
entry = "lib/app.neo"
entrypoint = "lib/app.neo"
''',
      });
      addTearDown(() => root.deleteSync(recursive: true));

      final project = loadNeoProject(root.uri)!;
      expect(project.entryUri,
          normalizeFileUri(File('${root.path}/lib/app.neo').uri));
      expect(project.entryExists, isFalse);
      expect(project.warnings, [
        contains('Unknown key "name"'),
        contains('Unknown key "entrypoint" in [project]'),
        contains('Source root "lib" does not exist'),
        contains('Entry file "lib/app.neo" does not exist'),
      ]);
    });

    test('rejects an entry outside the source root or without .neo', () {
      final outside = _createTempProject({
        'neo.toml': '[project]\nroot = "src"\nentry = "main.neo"\n',
        'main.neo': '',
      });
      addTearDown(() => outside.deleteSync(recursive: true));
      expect(
        () => loadNeoProject(outside.uri),
        throwsA(isA<NeoManifestException>()
            .having((e) => e.detail, 'detail',
                contains('must be inside the source root'))
            .having((e) => e.manifestUri.path, 'manifestUri',
                endsWith('/neo.toml'))),
      );

      final notNeo = _createTempProject({
        'neo.toml': '[project]\nentry = "src/main.txt"\n',
      });
      addTearDown(() => notNeo.deleteSync(recursive: true));
      expect(() => loadNeoProject(notNeo.uri), throwsFormatException);
    });

    test('findNeoProjectDir locates the manifest without parsing it', () {
      final root = _createTempProject({
        'neo.toml': '[project\n', // malformed on purpose
        'src/a/b.neo': '',
      });
      addTearDown(() => root.deleteSync(recursive: true));
      final dir = findNeoProjectDir(File('${root.path}/src/a/b.neo').uri);
      expect(dir, normalizeDirectoryUri(root.uri));
      expect(() => findNeoProject(File('${root.path}/src/a/b.neo').uri),
          throwsA(isA<NeoManifestException>()));
    });
  });
}
