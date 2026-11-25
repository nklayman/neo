import 'package:source_span/source_span.dart';

sealed class Token {
  final FileSpan span;

  Token(this.span);
}

class IdentifierToken extends Token {
  final String value;

  IdentifierToken(super.span, this.value);

  @override
  toString() => value;
}

class NumberToken extends Token {
  final int value;

  NumberToken(super.span, this.value);

  @override
  toString() => value.toString();
}

class StringToken extends Token {
  final String value;

  StringToken(super.span, this.value);

  @override
  toString() => value;
}

enum Operator {
  assign,
  plus,
  minus,
  multiply,
  divide,
  modulo,
  equal,
  notEqual,
  lessThan,
  lessThanOrEqual,
  greaterThan,
  greaterThanOrEqual,
  and,
  or,
  not,
  bitAnd,
  bitOr,
  bitXor,
  bitNot,
  leftShift,
  rightShift,
  rightShiftArithmetic,
  cat,
}

const operatorSymbols = {
  Operator.assign: '=',
  Operator.plus: '+',
  Operator.minus: '-',
  Operator.multiply: '*',
  Operator.divide: '/',
  Operator.modulo: '%',
  Operator.equal: '==',
  Operator.notEqual: '!=',
  Operator.lessThan: '<',
  Operator.lessThanOrEqual: '<=',
  Operator.greaterThan: '>',
  Operator.greaterThanOrEqual: '>=',
  Operator.and: '&&',
  Operator.or: '||',
  Operator.not: '!',
  Operator.bitAnd: '&',
  Operator.bitOr: '|',
  Operator.bitXor: '^',
  Operator.bitNot: '~',
  Operator.leftShift: '<<',
  Operator.rightShift: '>>',
  Operator.rightShiftArithmetic: '>>>',
  Operator.cat: '##',
};

const unaryOperators = [
  Operator.not,
  Operator.bitAnd,
  Operator.bitOr,
  Operator.bitNot,
  Operator.bitXor
];

class OperatorToken extends Token {
  final Operator operator;

  OperatorToken(super.span, this.operator);

  @override
  toString() => operatorSymbols[operator]!;
}

enum Symbol {
  leftParenthesis,
  rightParenthesis,
  leftBracket,
  rightBracket,
  leftBrace,
  rightBrace,
  comma,
  dot,
  colon,
  doubleColon,
  semicolon,
  arrow,
  fatArrow,
  hash,
  questionMark,
  at,
}

class SymbolToken extends Token {
  final Symbol symbol;

  SymbolToken(super.span, this.symbol);

  @override
  toString() => symbol.toString();
}

const keywords = [
  'if',
  'else',
  'module',
  'input',
  'output',
  'logic',
  'mod',
  'assign',
  'comb',
  'seq',
  'case',
  'as',
  'enum',
  'struct',
  'import',
  'pub',
  'interface',
  'provides',
  'consumes',
  'get',
  'union',
  'match',
  'let',
  'where',
];

class KeywordToken extends Token {
  final String keyword;

  KeywordToken(super.span, this.keyword);

  @override
  toString() => keyword;
}

class EndOfFile extends Token {
  EndOfFile(super.span);
}
