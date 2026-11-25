import 'package:neo/src/std/meta_types.dart' as std;
import 'package:neo/src/std/values.dart' as std_val;
import 'package:neo/src/sym/types.dart' as sym;
import 'package:test/test.dart';

void main() {
  group('sym FnType & ModuleReferenceType', () {
    test('equal FnTypes with distinct arg lists have identical hashCode', () {
      final a = sym.FnType([sym.NatType(), sym.LTType()], sym.BoolType());
      final b = sym.FnType([sym.NatType(), sym.LTType()], sym.BoolType());

      expect(a, equals(b));
      expect(a.hashCode, equals(b.hashCode));
      expect({a}.contains(b), isTrue);
    });

    test('FnType with restType has consistent equality and hashCode', () {
      final a = sym.FnType(
        [sym.NatType()],
        sym.LTType(),
        restType: sym.LTType(),
      );
      final b = sym.FnType(
        [sym.NatType()],
        sym.LTType(),
        restType: sym.LTType(),
      );
      final withoutRest = sym.FnType([sym.NatType()], sym.LTType());

      expect(a, equals(b));
      expect(a.hashCode, equals(b.hashCode));
      expect({a}.contains(b), isTrue);

      expect(a, isNot(equals(withoutRest)));
      expect(a.hashCode, isNot(equals(withoutRest.hashCode)));
    });

    test('ModuleReferenceType equality and hashCode work across instances', () {
      final a = sym.ModuleReferenceType([sym.NatType(), sym.LTType()]);
      final b = sym.ModuleReferenceType([sym.NatType(), sym.LTType()]);
      final c = sym.ModuleReferenceType([sym.NatType()]);

      expect(a, equals(a));
      expect(a, equals(b));
      expect(a.hashCode, equals(b.hashCode));
      expect({a}.contains(b), isTrue);
      expect(a, isNot(equals(c)));
    });

    test('FnType and ModuleReferenceType are symmetrically unequal', () {
      final fn = sym.FnType([sym.NatType()], sym.ModuleInstanceType());
      final mod = sym.ModuleReferenceType([sym.NatType()]);

      expect(fn == mod, isFalse);
      expect(mod == fn, isFalse);
    });

    test('singleton MetaTypes produce distinct hashes', () {
      final a = sym.FnType([sym.NatType()], sym.BoolType());
      final b = sym.FnType([sym.BoolType()], sym.NatType());

      expect(a, isNot(equals(b)));
      expect(a.hashCode, isNot(equals(b.hashCode)));
    });
  });

  group('std FnType & ModuleReferenceType', () {
    test('equal FnTypes with distinct arg lists have identical hashCode', () {
      final a = std.FnType([std.NatType(), std.LTType()], std.BoolType());
      final b = std.FnType([std.NatType(), std.LTType()], std.BoolType());

      expect(a, equals(b));
      expect(a.hashCode, equals(b.hashCode));
      expect({a}.contains(b), isTrue);
    });

    test('wildcard null FnType maintains == / hashCode contract', () {
      final wildcard = std.FnType([null, std.LTType()], null);
      final concrete = std.FnType(
        [std.InterfaceReferenceType(), std.LTType()],
        std.InterfaceReferenceType(),
      );

      expect(wildcard == concrete, isTrue);
      expect(wildcard.hashCode, equals(concrete.hashCode));
    });

    test('ModuleReferenceType is reflexive with stable hashCode', () {
      final a = std.ModuleReferenceType([std.NatType(), std.LTType()]);
      final b = std.ModuleReferenceType([std.NatType(), std.LTType()]);
      final c = std.ModuleReferenceType([std.NatType()]);

      expect(a, equals(a));
      expect(a.hashCode, equals(a.hashCode));
      expect(a, equals(b));
      expect(a.hashCode, equals(b.hashCode));
      expect({a}.contains(b), isTrue);
      expect(a, isNot(equals(c)));
    });

    test('FnType and ModuleReferenceType are symmetrically unequal', () {
      final fn = std.FnType([std.NatType()], std.ModuleInstanceType());
      final mod = std.ModuleReferenceType([std.NatType()]);

      expect(fn == mod, isFalse);
      expect(mod == fn, isFalse);
    });

    test('LogicValType wildcard and LogicArrayType hashing remain compliant',
        () {
      final wildcard = std.LogicValType(null);
      final concrete = std.LogicValType(std_val.LogicBitsType(4));

      expect(concrete == wildcard, isTrue);
      expect(concrete.hashCode, equals(wildcard.hashCode));
      expect(wildcard.hashCode, isNot(equals(std.NatType().hashCode)));

      final arrA = std_val.LogicArrayType(std_val.LogicBitsType(4), 4);
      final arrB = std_val.LogicArrayType(std_val.LogicBitsType(4), 4);
      expect(arrA, equals(arrB));
      expect(arrA.hashCode, equals(arrB.hashCode));
      expect(arrA.hashCode, isNot(equals(0)));
    });
  });
}
