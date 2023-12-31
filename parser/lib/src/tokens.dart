sealed class Token {}

class IdentifierToken extends Token {
  final String value;

  IdentifierToken(this.value);
}

class NumberToken extends Token {
  final int value;

  NumberToken(this.value);
}

class StringLiteral extends Token {
  final String value;

  StringLiteral(this.value);
}

enum Operator {
  plus,
  minus,
  multiply,
  divide,
  modulo,
  power,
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
}

class OperatorToken extends Token {
  final Operator operator;

  OperatorToken(this.operator);

  // @override
  // operator ==(o) => o is OperatorToken && o.operator == operator;

  // @override
  // int get hashCode => operator.hashCode;
}

enum Symbol {
  leftParenthesis,
  rightParenthesis,
  leftBracket,
  rightBracket,
  leftBrace,
  rightBrace,
  equal,
  comma,
  dot,
  colon,
  semicolon,
  fatArrow,
  hash,
}

class SymbolToken extends Token {
  final Symbol symbol;

  SymbolToken(this.symbol);

  @override
  toString() => symbol.toString();

  @override
  operator ==(o) => o is SymbolToken && o.symbol == symbol;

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
  'assign',
  'comb',
  'on',
  'case'
];

class KeywordToken extends Token {
  final String keyword;

  KeywordToken(this.keyword);

  @override
  toString() => keyword;
}

class EndOfFile extends Token {}
