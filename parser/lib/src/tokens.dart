import 'package:source_span/source_span.dart';

sealed class Token {
  final FileSpan span;

  Token(this.span);
}

class IdentifierToken extends Token {
  final String value;

  IdentifierToken(FileSpan span, this.value) : super(span);

  @override
  toString() => value;
}

class NumberToken extends Token {
  final int value;

  NumberToken(FileSpan span, this.value) : super(span);

  @override
  toString() => value.toString();
}

class StringToken extends Token {
  final String value;

  StringToken(FileSpan span, this.value) : super(span);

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
  repeat,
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
  Operator.repeat: '#*',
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

  OperatorToken(FileSpan span, this.operator) : super(span);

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
  semicolon,
  fatArrow,
  hash,
  questionMark,
  at,
}

class SymbolToken extends Token {
  final Symbol symbol;

  SymbolToken(FileSpan span, this.symbol) : super(span);

  @override
  toString() => symbol.toString();

  @override
  operator ==(other) => other is SymbolToken && other.symbol == symbol;

  @override
  int get hashCode => symbol.hashCode;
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
  'on',
  'case',
  'as',
  'enum',
  'struct',
  'import',
  'from',
];

class KeywordToken extends Token {
  final String keyword;

  KeywordToken(FileSpan span, this.keyword) : super(span);

  @override
  toString() => keyword;
}

class EndOfFile extends Token {
  EndOfFile(FileSpan span) : super(span);
}
