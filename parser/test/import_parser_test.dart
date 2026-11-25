import 'package:neo_parser/neo_parser.dart';
import 'package:test/test.dart';

void main() {
  group('Module-path import parsing', () {
    test('parses single symbol, nested path, and aliased imports', () {
      const source = '''
import types::MyStruct;
import alu::adder::Adder as MyAdder;
import self::helper::Helper;
import super::super::common::Bus;
''';
      final (errors, file) = parseFile(source, 'test.neo');
      expect(errors, isEmpty);
      expect(file.imports, hasLength(4));

      expect(file.imports[0].isPublic, isFalse);
      expect(file.imports[0].modulePath.map((e) => e.value), ['types']);
      expect(file.imports[0].pathSpan.text, 'types');
      expect(
        file.imports[0].imports.map((e) => (e.symbol.value, e.alias.value)),
        [('MyStruct', 'MyStruct')],
      );

      expect(file.imports[1].modulePath.map((e) => e.value), ['alu', 'adder']);
      expect(file.imports[1].pathSpan.text, 'alu::adder');
      expect(
        file.imports[1].imports.map((e) => (e.symbol.value, e.alias.value)),
        [('Adder', 'MyAdder')],
      );

      expect(file.imports[2].modulePath.map((e) => e.value), ['self', 'helper']);
      expect(file.imports[2].pathSpan.text, 'self::helper');

      expect(
        file.imports[3].modulePath.map((e) => e.value),
        ['super', 'super', 'common'],
      );
      expect(file.imports[3].pathSpan.text, 'super::super::common');
    });

    test('parses grouped imports with aliases and trailing commas', () {
      const source = '''
import alu::types::{Pair, Op as AluOp,};
pub import types::{A, B as C};
''';
      final (errors, file) = parseFile(source, 'test.neo');
      expect(errors, isEmpty);
      expect(file.imports, hasLength(2));

      expect(file.imports[0].isPublic, isFalse);
      expect(file.imports[0].modulePath.map((e) => e.value), ['alu', 'types']);
      expect(file.imports[0].pathSpan.text, 'alu::types');
      expect(
        file.imports[0].imports.map((e) => (e.symbol.value, e.alias.value)),
        [('Pair', 'Pair'), ('Op', 'AluOp')],
      );

      expect(file.imports[1].isPublic, isTrue);
      expect(file.imports[1].modulePath.map((e) => e.value), ['types']);
      expect(
        file.imports[1].imports.map((e) => (e.symbol.value, e.alias.value)),
        [('A', 'A'), ('B', 'C')],
      );
    });

    test('allows multiple imports from the same module without DuplicateName', () {
      const source = '''
import types::A;
import types::B;
''';
      final (errors, file) = parseFile(source, 'test.neo');
      expect(errors, isEmpty);
      expect(file.imports, hasLength(2));
    });

    test('reports error on import without :: and recovers for later items', () {
      const source = '''
import BadImport;

pub enum Color {
  Red = 0,
}
''';
      final (errors, file) = parseFile(source, 'test.neo');
      expect(errors, isNotEmpty);
      expect(file.imports, isEmpty);
      expect(file.declarations['Color'], isA<ParsedEnum>());
      expect(file.declarations['Color']!.isPublic, isTrue);
    });

    test('reports EmptyImportGroup on empty grouped imports', () {
      const source = '''
import types::{};

pub enum Color {
  Red = 0,
}
''';
      final (errors, file) = parseFile(source, 'test.neo');
      expect(errors.whereType<EmptyImportGroup>(), hasLength(1));
      expect(file.imports, isEmpty);
      expect(file.declarations['Color'], isA<ParsedEnum>());
    });

    test('recovers cleanly from trailing alias on group and missing semicolon', () {
      const source = '''
import types::{A} as B;
import types::{C}
pub enum After {
  Ok = 0,
}
''';
      final (errors, file) = parseFile(source, 'test.neo');
      expect(errors.whereType<UnexpectedToken>(), hasLength(2));
      expect(file.imports, hasLength(2));
      expect(file.declarations['After'], isA<ParsedEnum>());
      expect(file.declarations['After']!.isPublic, isTrue);
    });
  });

  group('pub visibility parsing', () {
    test('parses pub on all top-level declaration kinds and defaults to private', () {
      const source = '''
pub enum PubEnum { A = 0 }
enum PrivEnum { B = 0 }

pub struct PubStruct { a: Int(32) }
struct PrivStruct { a: Int(32) }

pub union PubUnion { A }
union PrivUnion { B }

pub interface PubIntf(t: Timing) { input a(t): Int(32) }
interface PrivIntf(t: Timing) { input a(t): Int(32) }

pub module PubMod(t: Timing) { input a(t): Int(32) } {}
module PrivMod(t: Timing) { input a(t): Int(32) } {}

@top
pub module TopPubMod(t: Timing) { input a(t): Int(32) } {}

pub @top
module PubTopMod(t: Timing) { input a(t): Int(32) } {}
''';
      final (errors, file) = parseFile(source, 'test.neo');
      expect(errors, isEmpty);

      expect(file.declarations['PubEnum']!.isPublic, isTrue);
      expect(file.declarations['PrivEnum']!.isPublic, isFalse);
      expect(file.declarations['PubStruct']!.isPublic, isTrue);
      expect(file.declarations['PrivStruct']!.isPublic, isFalse);
      expect(file.declarations['PubUnion']!.isPublic, isTrue);
      expect(file.declarations['PrivUnion']!.isPublic, isFalse);
      expect(file.declarations['PubIntf']!.isPublic, isTrue);
      expect(file.declarations['PrivIntf']!.isPublic, isFalse);
      expect(file.declarations['PubMod']!.isPublic, isTrue);
      expect(file.declarations['PrivMod']!.isPublic, isFalse);

      final topPub = file.declarations['TopPubMod'] as ParsedModule;
      expect(topPub.isTop, isTrue);
      expect(topPub.isPublic, isTrue);

      final pubTop = file.declarations['PubTopMod'] as ParsedModule;
      expect(pubTop.isTop, isTrue);
      expect(pubTop.isPublic, isTrue);
    });

    test('reports error when @top is used on a non-module', () {
      const source = '''
@top
pub struct NotAModule { a: Int(32) }
''';
      final (errors, _) = parseFile(source, 'test.neo');
      expect(errors, isNotEmpty);
    });

    test('reports DuplicateModifier for repeated pub or @top', () {
      const source = '''
pub pub enum A { X = 0 }
@top
@top
module M(t: Timing) { input a(t): Int(32) } {}
''';
      final (errors, file) = parseFile(source, 'test.neo');
      expect(errors.whereType<DuplicateModifier>(), hasLength(2));
      expect(file.declarations['A']!.isPublic, isTrue);
      expect((file.declarations['M'] as ParsedModule).isTop, isTrue);
    });

    test('emits a single UnexpectedToken for malformed annotation', () {
      const source = '''
@123
pub enum Ok { X = 0 }
''';
      final (errors, file) = parseFile(source, 'test.neo');
      expect(errors.whereType<UnexpectedToken>(), hasLength(1));
      expect(file.declarations['Ok'], isA<ParsedEnum>());
    });

    test('preserves first declaration on DuplicateName', () {
      const source = '''
pub enum Dup { A = 0 }
enum Dup { B = 1 }
''';
      final (errors, file) = parseFile(source, 'test.neo');
      expect(errors.whereType<DuplicateName>(), hasLength(1));
      expect((file.declarations['Dup'] as ParsedEnum).values.keys, ['A']);
    });
  });

  test('ParsedImportStatement.toString round-trips single and grouped forms', () {
    const source = '''
import alu::adder::Adder as MyAdder;
pub import types::{Pair};
import types::{A, B as C};
''';
    final (errors, file) = parseFile(source, 'test.neo');
    expect(errors, isEmpty);
    expect(file.imports.map((i) => i.toString()), [
      'import alu::adder::Adder as MyAdder;',
      'pub import types::{Pair};',
      'import types::{A, B as C};',
    ]);
  });
}
