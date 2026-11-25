import 'dart:io';

import 'package:neo/neo.dart';
import 'package:neo/src/error.dart' as gen_err;
import 'package:neo/src/sym/error.dart' as sym_err;
import 'package:neo/src/sym/init_solver.dart';
import 'package:test/test.dart';

Directory _createTempProject(Map<String, String> files) {
  final root = Directory.systemTemp.createTempSync('neo_import_test_');
  for (final entry in files.entries) {
    final file = File('${root.path}/${entry.key}');
    file.parent.createSync(recursive: true);
    file.writeAsStringSync(entry.value);
  }
  return root;
}

/// The [ScopeIssue]s of type [T] among compiler or solver [errors].
Iterable<T> _issues<T extends ScopeIssue>(Iterable<Object> errors) => errors
    .map((e) => switch (e) {
          sym_err.ScopeError(:final issue) => issue,
          gen_err.ScopeError(:final issue) => issue,
          _ => null,
        })
    .whereType<T>();

void main() {
  group('import_resolution', () {
    test('resolves root-relative, self, and super paths against entry root', () {
      final root = _createTempProject({
        'src/main.neo': '',
        'src/types.neo': '',
        'src/alu/adder.neo': '',
        'src/alu/helper.neo': '',
        'outside.neo': '',
      });
      addTearDown(() => root.deleteSync(recursive: true));

      final mainUri = normalizeFileUri(File('${root.path}/src/main.neo').uri);
      final adderUri =
          normalizeFileUri(File('${root.path}/src/alu/adder.neo').uri);
      final typesUri = normalizeFileUri(File('${root.path}/src/types.neo').uri);
      final helperUri =
          normalizeFileUri(File('${root.path}/src/alu/helper.neo').uri);

      final rootUri = mainUri.resolve('./');
      expect(rootUri, Directory('${root.path}/src').absolute.uri.normalizePath());

      expect(resolveModuleImportUri(mainUri, rootUri, ['types']), typesUri);
      expect(
        resolveModuleImportUri(mainUri, rootUri, ['alu', 'adder']),
        adderUri,
      );
      expect(
        resolveModuleImportUri(adderUri, rootUri, ['super', 'types']),
        typesUri,
      );
      expect(
        resolveModuleImportUri(adderUri, rootUri, ['self', 'helper']),
        helperUri,
      );

      // Escaping rootUri via super:: is rejected
      expect(
        resolveModuleImportUri(mainUri, rootUri, ['super', 'outside']),
        isNull,
      );
      expect(
        resolveModuleImportUri(adderUri, rootUri, ['super', 'super', 'outside']),
        isNull,
      );

      // Invalid module paths return null
      expect(resolveModuleImportUri(adderUri, rootUri, []), isNull);
      expect(resolveModuleImportUri(adderUri, rootUri, ['self']), isNull);
      expect(resolveModuleImportUri(adderUri, rootUri, ['super']), isNull);
      expect(
        resolveModuleImportUri(adderUri, rootUri, ['types', 'super']),
        isNull,
      );
      expect(
        resolveModuleImportUri(adderUri, rootUri, ['..', 'outside']),
        isNull,
      );
    });

    test('normalizes relative rootUri passed directly to resolveModuleImportUri', () {
      final resolved = resolveModuleImportUri(
        Uri.file('src/main.neo'),
        Uri.directory('src'),
        ['types'],
      );
      expect(resolved, isNotNull);
      expect(resolved!.scheme, 'file');
      expect(resolved.path, endsWith('/src/types.neo'));
    });

    test('isWithinRoot guards against sibling path prefix collisions without trailing slash', () {
      final rootWithoutSlash = Uri.parse('file:///workspace/proj');
      final siblingFile = Uri.parse('file:///workspace/proj2/main.neo');
      final insideFile = Uri.parse('file:///workspace/proj/main.neo');

      expect(isWithinRoot(siblingFile, rootWithoutSlash), isFalse);
      expect(isWithinRoot(insideFile, rootWithoutSlash), isTrue);
    });
  });

  group('Multi-file imports (NeoSolver + NeoCompiler)', () {
    test('resolves pub exports, aliases, chained re-exports, and diamond imports', () async {
      final root = _createTempProject({
        'src/types.neo': '''
pub struct Pair {
  a: Int(32),
  b: Int(32),
}

pub enum Op {
  Add = 0,
  Sub = 1,
}

struct PrivateHelper {
  x: Bits(1),
}
''',
        'src/reexport_mid.neo': '''
pub import types::Pair as MidPair;
''',
        'src/reexport.neo': '''
pub import reexport_mid::MidPair as ReexportedPair;
''',
        'src/alu/helper.neo': '''
pub module PassThrough(t: Timing) {
  input x(t): Int(32),
  output y(t): Int(32),
} {
  assign y = x;
}
''',
        'src/alu/adder.neo': '''
import super::types::{Pair, Op};
import self::helper::PassThrough;

pub module Alu(t: Timing) {
  input pair(t): Pair,
  input op(t): Op,
  output out(t): Int(32),
} {
  logic sum(t): Int(32);
  comb {
    sum = case op {
      Op.Add => pair.a + pair.b,
      Op.Sub => pair.a - pair.b,
    };
  }
  mod pass = PassThrough(t);
  assign pass.x = sum;
  assign out = pass.y;
}
''',
        'src/main.neo': '''
import types::Op as AluOp;
import reexport::ReexportedPair;
import alu::adder::Alu;

@top
module Top(t: Timing) {
  input pair(t): ReexportedPair,
  input op(t): AluOp,
  output out(t): Int(32),
} {
  mod alu = Alu(t);
  assign alu.pair = pair;
  assign alu.op = op;
  assign out = alu.out;
}
''',
      });
      addTearDown(() => root.deleteSync(recursive: true));

      final entryUri = File('${root.path}/src/main.neo').uri;

      final solver = NeoSolver(entryUri);
      final (symParseErrs, symErrs) = await solver.run();
      expect(symParseErrs, isEmpty);
      expect(symErrs, isEmpty);

      final compiler = NeoCompiler(entryUri);
      final (genParseErrs, genErrs, topMods) = await compiler.run();
      expect(genParseErrs, isEmpty);
      expect(genErrs, isEmpty);
      expect(topMods, hasLength(1));
      expect(topMods.single.rohdMod.name, 'Top');
      expect(topMods.single.rohdMod.hasBuilt, isTrue);
    });

    test('preserves nominal identity for parameterized types and interfaces across diamond imports', () async {
      final root = _createTempProject({
        'src/shared.neo': '''
pub struct Packet(w: Nat) {
  data: Int(w),
}

pub interface Bus(t: Timing, w: Nat) {
  input req(t): Packet(w),
  output resp(t): Packet(w),
}
''',
        'src/worker.neo': '''
import shared::{Packet, Bus};

pub module Worker(t: Timing, w: Nat) {
  provides bus: Bus(t, w),
} {
  assign bus.resp = bus.req;
}
''',
        'src/main.neo': '''
import shared::{Packet, Bus};
import worker::Worker;

@top
module Top(t: Timing) {
  input pkt(t): Packet(16),
  output out(t): Packet(16),
} {
  mod w = Worker(t, 16);
  assign w.bus.req = pkt;
  assign out = w.bus.resp;
}
''',
      });
      addTearDown(() => root.deleteSync(recursive: true));

      final entryUri = File('${root.path}/src/main.neo').uri;
      final solver = NeoSolver(entryUri);
      final (parseErrs, symErrs) = await solver.run();
      expect(parseErrs, isEmpty);
      expect(symErrs, isEmpty);
    });

    test('NeoCompiler reports errors produced during lazy instantiation of parameterized types', () async {
      final root = _createTempProject({
        'src/types.neo': '''
pub struct BadImported(w: Nat) {
  data: MissingType(w),
}
''',
        'src/main.neo': '''
import types::BadImported;

struct BadLocal(w: Nat) {
  data: AlsoMissing(w),
}

@top
module Top(t: Timing) {
  input a(t): BadImported(8),
  input b(t): BadLocal(8),
} {}
''',
      });
      addTearDown(() => root.deleteSync(recursive: true));

      final entryUri = File('${root.path}/src/main.neo').uri;
      final compiler = NeoCompiler(entryUri);
      final (parseErrs, genErrs, _) = await compiler.run();
      expect(parseErrs, isEmpty);
      expect(genErrs.whereType<gen_err.UnknownIdentifier>(), hasLength(2));
    });

    test('rejects super:: imports that escape rootUri', () async {
      final root = _createTempProject({
        'outside.neo': '''
pub enum Outside { A = 0 }
''',
        'src/main.neo': '''
import super::outside::Outside;
''',
      });
      addTearDown(() => root.deleteSync(recursive: true));

      final entryUri = File('${root.path}/src/main.neo').uri;

      final solver = NeoSolver(entryUri);
      final (_, symErrs) = await solver.run();
      expect(_issues<ImportNotFoundIssue>(symErrs), isEmpty);
      expect(_issues<ImportOutsideRootIssue>(symErrs), hasLength(1));
      expect(symErrs.single.message, contains('outside of the source root'));

      final compiler = NeoCompiler(entryUri);
      final (_, genErrs, _) = await compiler.run();
      expect(_issues<ImportOutsideRootIssue>(genErrs), hasLength(1));
    });

    test('rejects importing private symbols with PrivateImport', () async {
      final root = _createTempProject({
        'src/types.neo': '''
struct Secret {
  a: Int(32),
}
''',
        'src/main.neo': '''
import types::Secret;

@top
module Top(t: Timing) {
  input x(t): Secret,
} {}
''',
      });
      addTearDown(() => root.deleteSync(recursive: true));

      final entryUri = File('${root.path}/src/main.neo').uri;

      final solver = NeoSolver(entryUri);
      final (symParseErrs, symErrs) = await solver.run();
      expect(symParseErrs, isEmpty);
      expect(_issues<PrivateImportIssue>(symErrs), hasLength(1));

      final compiler = NeoCompiler(entryUri);
      final (genParseErrs, genErrs, _) = await compiler.run();
      expect(genParseErrs, isEmpty);
      expect(_issues<PrivateImportIssue>(genErrs), hasLength(1));
    });

    test('does not leak built-ins or non-pub transitive imports', () async {
      final root = _createTempProject({
        'src/base.neo': '''
pub enum Color { Red = 0 }
''',
        'src/mid.neo': '''
import base::Color;
''',
        'src/main.neo': '''
import mid::Color;
import mid::Bits;
import mid::Bits as MyBits;
import mid::DoesNotExist;
''',
      });
      addTearDown(() => root.deleteSync(recursive: true));

      final entryUri = File('${root.path}/src/main.neo').uri;

      final solver = NeoSolver(entryUri);
      final (_, symErrs) = await solver.run();
      expect(_issues<UnknownImportIssue>(symErrs), hasLength(4));
      expect(_issues<DuplicateNameIssue>(symErrs), isEmpty);

      final compiler = NeoCompiler(entryUri);
      final (_, genErrs, _) = await compiler.run();
      expect(_issues<UnknownImportIssue>(genErrs), hasLength(4));
      expect(_issues<DuplicateNameIssue>(genErrs), isEmpty);
    });

    test('reports ImportNotFound for missing modules', () async {
      final root = _createTempProject({
        'src/main.neo': '''
import missing::Foo;
''',
      });
      addTearDown(() => root.deleteSync(recursive: true));

      final entryUri = File('${root.path}/src/main.neo').uri;

      final solver = NeoSolver(entryUri);
      final (_, symErrs) = await solver.run();
      expect(_issues<ImportNotFoundIssue>(symErrs), hasLength(1));
      expect(symErrs.first.rootNode.span.text, 'missing');

      final compiler = NeoCompiler(entryUri);
      final (_, genErrs, _) = await compiler.run();
      expect(_issues<ImportNotFoundIssue>(genErrs), hasLength(1));
    });

    test('detects circular and self imports, suppresses cascading UnknownIdentifier, and formats relative paths', () async {
      final root = _createTempProject({
        'src/a/types.neo': '''
import b::types::B;
pub struct A { x: Int(32) }
''',
        'src/b/types.neo': '''
import a::types::A;
pub struct B { x: A }
''',
      });
      addTearDown(() => root.deleteSync(recursive: true));

      final rootUri = Directory('${root.path}/src').uri;
      final entryUri = File('${root.path}/src/a/types.neo').uri;

      final solver = NeoSolver(entryUri, rootUri: rootUri);
      final (_, symErrs) = await solver.run();
      expect(_issues<CircularImportIssue>(symErrs), hasLength(1));
      expect(symErrs.whereType<sym_err.UnknownIdentifier>(), isEmpty);
      expect(
        _issues<CircularImportIssue>(symErrs).single.message,
        contains('a/types.neo -> b/types.neo -> a/types.neo'),
      );

      final compiler = NeoCompiler(entryUri, rootUri: rootUri);
      final (_, genErrs, _) = await compiler.run();
      expect(_issues<CircularImportIssue>(genErrs), hasLength(1));
      expect(genErrs.whereType<gen_err.UnknownIdentifier>(), isEmpty);

      // Self-import cycle
      final selfRoot = _createTempProject({
        'src/self_cycle.neo': '''
import self_cycle::Foo;
pub enum Foo { A = 0 }
''',
      });
      addTearDown(() => selfRoot.deleteSync(recursive: true));

      final selfSolver = NeoSolver(File('${selfRoot.path}/src/self_cycle.neo').uri);
      final (_, selfErrs) = await selfSolver.run();
      expect(_issues<CircularImportIssue>(selfErrs), hasLength(1));
    });

    test('reports DuplicateDeclaration on colliding aliases, local declarations, and built-ins', () async {
      final root = _createTempProject({
        'src/types.neo': '''
pub enum A { X = 0 }
pub enum B { Y = 0 }
''',
        'src/main.neo': '''
import types::{A, B as A, B as Bits};

enum A { Z = 0 }
enum Bits { W = 0 }
''',
      });
      addTearDown(() => root.deleteSync(recursive: true));

      final entryUri = File('${root.path}/src/main.neo').uri;

      final solver = NeoSolver(entryUri);
      final (_, symErrs) = await solver.run();
      final symDups = _issues<DuplicateNameIssue>(symErrs).toList();
      expect(symDups, hasLength(4));
      // Earlier local import reference points to line 1 of main.neo (not types.neo)
      expect(symDups.first.message, contains('line 1'));

      final compiler = NeoCompiler(entryUri);
      final (_, genErrs, _) = await compiler.run();
      expect(_issues<DuplicateNameIssue>(genErrs), hasLength(4));
    });

    test('explains built-in name collisions instead of "already defined"', () async {
      final root = _createTempProject({
        'src/types.neo': 'pub enum B { Y = 0 }\n',
        'src/main.neo': '''
import types::B as Bits;
enum Int { W = 0 }
''',
      });
      addTearDown(() => root.deleteSync(recursive: true));
      final entryUri = File('${root.path}/src/main.neo').uri;

      final (_, symErrs) = await NeoSolver(entryUri).run();
      final (_, genErrs, _) = await NeoCompiler(entryUri).run();
      for (final messages in [
        symErrs.map((e) => e.message),
        genErrs.map((e) => e.message),
      ]) {
        expect(messages, hasLength(2));
        expect(messages, everyElement(contains('is a built-in name')));
        expect(messages, everyElement(isNot(contains('already defined'))));
      }
    });

    test('failed pub imports re-export placeholders without cascading errors', () async {
      final root = _createTempProject({
        'src/types.neo': '''
pub enum Pub { A = 0 }
enum Priv { B = 0 }
''',
        'src/reexport.neo': '''
pub import missing::Thing;
pub import types::{Priv, Nope};
pub import super::outside::Out;
''',
        'src/main.neo': '''
import reexport::{Thing, Priv, Nope, Out};
''',
      });
      addTearDown(() => root.deleteSync(recursive: true));
      final entryUri = File('${root.path}/src/main.neo').uri;
      final reexportUri =
          normalizeFileUri(File('${root.path}/src/reexport.neo').uri);

      final solver = NeoSolver(entryUri);
      final (_, symErrs) = await solver.run();
      // One error per root cause, all reported in reexport.neo; main.neo
      // gets no follow-on "does not contain" errors.
      expect(symErrs, hasLength(4));
      expect(_issues<ImportNotFoundIssue>(symErrs), hasLength(1));
      expect(_issues<PrivateImportIssue>(symErrs), hasLength(1));
      expect(_issues<UnknownImportIssue>(symErrs), hasLength(1));
      expect(_issues<ImportOutsideRootIssue>(symErrs), hasLength(1));
      expect(solver.errorsByFile[normalizeFileUri(entryUri)]!.symErrors,
          isEmpty);
      expect(solver.errorsByFile[reexportUri]!.symErrors, hasLength(4));

      final (_, genErrs, _) = await NeoCompiler(entryUri).run();
      expect(genErrs, hasLength(4));
      expect(_issues<UnknownImportIssue>(genErrs), hasLength(1));
    });

    test('reports invalid module paths and the expected file for missing modules', () async {
      final root = _createTempProject({
        'src/types.neo': 'pub enum A { X = 0 }\n',
        'src/main.neo': '''
import types::self::A;
import super::{A as B};
import alu::adder::Alu;
''',
      });
      addTearDown(() => root.deleteSync(recursive: true));
      final entryUri = File('${root.path}/src/main.neo').uri;

      final (_, symErrs) = await NeoSolver(entryUri).run();
      final invalid = _issues<InvalidModulePathIssue>(symErrs).toList();
      expect(invalid, hasLength(2));
      expect(invalid[0].message,
          contains('"self" may only appear at the start of a module path'));
      expect(invalid[1].message, contains('must be followed by a module name'));
      final notFound = _issues<ImportNotFoundIssue>(symErrs).single;
      expect(notFound.message, contains('expected a file at "alu/adder.neo"'));

      final (_, genErrs, _) = await NeoCompiler(entryUri).run();
      expect(_issues<InvalidModulePathIssue>(genErrs), hasLength(2));
      expect(_issues<ImportNotFoundIssue>(genErrs), hasLength(1));
    });

    test('treats a module reached through a symlinked root as one file', () async {
      final root = _createTempProject({
        'real/types.neo': 'pub enum A { X = 0 }\n',
        'real/main.neo': '''
import types::A;
import linked::types::A as A2;
''',
      });
      addTearDown(() => root.deleteSync(recursive: true));
      Link('${root.path}/real/linked').createSync('${root.path}/real');

      // Root through a symlink: every path still canonicalizes to real/.
      Link('${root.path}/alias').createSync('${root.path}/real');
      final solver = NeoSolver(File('${root.path}/alias/main.neo').uri,
          rootUri: Directory('${root.path}/alias').uri);
      await solver.run();
      final realTypes =
          Uri.file(File('${root.path}/real/types.neo').resolveSymbolicLinksSync());
      expect(solver.entryUri.path, endsWith('/real/main.neo'));
      expect(solver.importsByFile[solver.entryUri], {realTypes});
    }, testOn: '!windows');

    test('a deleted file reached through a symlinked folder keeps its key', () {
      final root = _createTempProject({'real/types.neo': ''});
      addTearDown(() => root.deleteSync(recursive: true));
      Link('${root.path}/alias').createSync('${root.path}/real');

      final viaLink = File('${root.path}/alias/types.neo').uri;
      final before = normalizeFileUri(viaLink);
      expect(before.path, endsWith('/real/types.neo'));

      // E.g. an LSP `Deleted` watched-file event sent with the symlinked path:
      // it must still map to the key the dependency graph recorded.
      File('${root.path}/real/types.neo').deleteSync();
      expect(normalizeFileUri(viaLink), before);
    }, testOn: '!windows');

    test('NeoCompiler does not build imported @top modules as entry top modules', () async {
      final root = _createTempProject({
        'src/sub.neo': '''
@top
pub module SubTop(t: Timing) {
  input a(t): Int(32),
  output out(t): Int(32),
} {
  assign out = a;
}
''',
        'src/main.neo': '''
import sub::SubTop;

@top
module MainTop(t: Timing) {
  input a(t): Int(32),
  output out(t): Int(32),
} {
  mod s = SubTop(t);
  assign s.a = a;
  assign out = s.out;
}
''',
      });
      addTearDown(() => root.deleteSync(recursive: true));

      final entryUri = File('${root.path}/src/main.neo').uri;
      final compiler = NeoCompiler(entryUri);
      final (parseErrs, genErrs, topMods) = await compiler.run();
      expect(parseErrs, isEmpty);
      expect(genErrs, isEmpty);
      expect(topMods, hasLength(1));
      expect(topMods.single.rohdMod.name, 'MainTop');
    });

    test('NeoSolver resets Z3 SolverContext cleanly across repeated run() calls', () async {
      final root = _createTempProject({
        'src/main.neo': '''
@top
module Top(t: Timing, w: Nat) where w: w > 4 {
  input a(t): Int(w),
  output b(t): Int(w),
} {
  assign b = a;
}
''',
      });
      addTearDown(() => root.deleteSync(recursive: true));

      final solver = NeoSolver(File('${root.path}/src/main.neo').uri);
      final initialContext = solver.solver;
      final (pe1, se1) = await solver.run();
      expect(pe1, isEmpty);
      expect(se1, isEmpty);
      final afterFirstRun = solver.solver;
      expect(identical(initialContext, afterFirstRun), isFalse);

      final (pe2, se2) = await solver.run();
      expect(pe2, isEmpty);
      expect(se2, isEmpty);
      expect(identical(afterFirstRun, solver.solver), isFalse);
    });

    test('NeoSolver scopes SolverContext via Zone without mutating global rootContext', () async {
      final root = _createTempProject({
        'src/main.neo': '''
@top
module Top(t: Timing, w: Nat) where w: w > 4 {
  input a(t): Int(w),
  output b(t): Int(w),
} {
  assign b = a;
}
''',
      });
      addTearDown(() => root.deleteSync(recursive: true));

      final solverA = NeoSolver(File('${root.path}/src/main.neo').uri);
      final solverB = NeoSolver(File('${root.path}/src/main.neo').uri);

      final (resA, resB) = await (solverA.run(), solverB.run()).wait;
      expect(resA.$1, isEmpty);
      expect(resA.$2, isEmpty);
      expect(resB.$1, isEmpty);
      expect(resB.$2, isEmpty);
      expect(identical(solverA.solver, solverB.solver), isFalse);
      // Nothing leaks out of the scoped runs into the ambient zone.
      expect(currentSolverContextOrNull, isNull);
      expect(() => neoContext, throwsStateError);
      expect(solverA.solver.runScoped(() => neoContext), same(solverA.solver));
    });
  });
}
