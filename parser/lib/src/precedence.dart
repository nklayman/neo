import 'package:flr_parser/flr_parser.dart';

enum Precedence {
  left,
  right,
  ambiguous,
}

// Precedence levels
enum PL {
  assign,
  add,
  multiply,
  compare,
  and,
  or,
  shift,
  bitAnd,
  bitOr,
  bitXor,
  unary,
  cat,
  repeat,
}

// Convert operators to common one of same precedence
PL _collapseForPrecedence(Operator operator) {
  switch (operator) {
    case Operator.assign:
      return PL.assign;

    case Operator.repeat:
      return PL.repeat;

    case Operator.plus:
    case Operator.minus:
      return PL.add;

    case Operator.multiply:
    case Operator.divide:
    case Operator.modulo:
      return PL.multiply;

    case Operator.equal:
    case Operator.notEqual:
    case Operator.greaterThan:
    case Operator.greaterThanOrEqual:
    case Operator.lessThan:
    case Operator.lessThanOrEqual:
      return PL.compare;

    case Operator.and:
      return PL.and;
    case Operator.or:
      return PL.or;

    case Operator.not:
    case Operator.bitNot:
      return PL.unary;

    case Operator.leftShift:
    case Operator.rightShift:
    case Operator.rightShiftArithmetic:
      return PL.shift;

    case Operator.bitAnd:
      return PL.bitAnd;
    case Operator.bitOr:
      return PL.bitOr;
    case Operator.bitXor:
      return PL.bitXor;

    case Operator.cat:
      return PL.cat;
  }
}

Precedence comparePrecedence(Operator left, Operator right) {
  final leftp = _collapseForPrecedence(left);
  final rightp = _collapseForPrecedence(right);

  switch (leftp) {
    case PL.assign:
      return Precedence.right;
    case PL.repeat:
      return Precedence.left;
    case PL.cat:
      return switch (rightp) {
        PL.cat => Precedence.left,
        PL.repeat => Precedence.right,
        _ => Precedence.ambiguous,
      };
    case PL.multiply:
      return switch (rightp) {
        PL.repeat => Precedence.right,
        PL.add || PL.multiply => Precedence.left,
        PL.compare || PL.and || PL.or => Precedence.left,
        _ => Precedence.ambiguous,
      };
    case PL.add:
      return switch (rightp) {
        PL.add => Precedence.left,
        PL.multiply || PL.repeat => Precedence.right,
        PL.compare || PL.and || PL.or => Precedence.left,
        _ => Precedence.ambiguous,
      };
    case PL.bitAnd:
      return switch (rightp) {
        PL.repeat => Precedence.right,
        PL.bitAnd || PL.compare || PL.and || PL.or => Precedence.left,
        _ => Precedence.ambiguous,
      };
    case PL.bitOr:
      return switch (rightp) {
        PL.repeat => Precedence.right,
        PL.bitOr || PL.compare || PL.and || PL.or => Precedence.left,
        _ => Precedence.ambiguous,
      };
    case PL.bitXor:
      return switch (rightp) {
        PL.repeat => Precedence.right,
        PL.bitXor => Precedence.left,
        _ => Precedence.ambiguous,
      };
    case PL.shift:
      return switch (rightp) {
        PL.repeat => Precedence.right,
        PL.compare || PL.and || PL.or => Precedence.left,
        _ => Precedence.ambiguous,
      };
    case PL.compare:
      return switch (rightp) {
        PL.add ||
        PL.multiply ||
        PL.repeat ||
        PL.shift ||
        PL.bitAnd ||
        PL.bitOr ||
        PL.bitXor =>
          Precedence.right,
        PL.and || PL.or => Precedence.left,
        _ => Precedence.ambiguous,
      };
    case PL.and:
      return switch (rightp) {
        PL.add ||
        PL.multiply ||
        PL.repeat ||
        PL.compare ||
        PL.shift ||
        PL.bitAnd ||
        PL.bitOr ||
        PL.bitXor =>
          Precedence.right,
        PL.and => Precedence.left,
        _ => Precedence.ambiguous,
      };
    case PL.or:
      return switch (rightp) {
        PL.add ||
        PL.multiply ||
        PL.repeat ||
        PL.compare ||
        PL.shift ||
        PL.bitAnd ||
        PL.bitOr ||
        PL.bitXor =>
          Precedence.right,
        PL.or => Precedence.left,
        _ => Precedence.ambiguous,
      };
    case PL.unary:
      // We should never get here
      assert(false);
      return Precedence.ambiguous;
  }
}
