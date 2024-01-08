import 'dart:io';

import 'package:flr_parser/src/input_stream.dart';
import 'package:flr_parser/src/tokens.dart';
import 'package:source_span/source_span.dart';

class Tokenizer implements Iterator<Token> {
  final FlrInputStream _input;
  final SourceFile _sourceFile;

  Tokenizer(String input, this._sourceFile)
      : _input = FlrInputStream(input),
        prevSpan = _sourceFile.span(0, 0);

  Token? _current;

  @override
  Token get current {
    _current ??= _nextToken();

    return _current!;
  }

  FileSpan prevSpan;

  Never unexpected(Object expected, {Token? actual}) {
    final currentToken = actual ?? current;
    final currentSpan = currentToken.span;

    stderr.writeln("\u001b[31mERROR:\u001b[0m");
    stderr.writeln(currentSpan.message("Unexpected token '$currentToken'",
        color: "\u001b[31m"));
    stderr.writeln("Expected: $expected");
    exit(1);
  }

  bool takeIfOperator(Operator operator) {
    final token = current;

    if (token is OperatorToken && token.operator == operator) {
      moveNext();
      return true;
    }

    return false;
  }

  void requireOperator(Operator operator) {
    takeIfOperator(operator) || unexpected(operator);
  }

  bool takeIfSymbol(Symbol symbol) {
    final token = current;

    if (token is SymbolToken && token.symbol == symbol) {
      moveNext();
      return true;
    }

    return false;
  }

  void requireSymbol(Symbol symbol) {
    takeIfSymbol(symbol) || unexpected(symbol);
  }

  String? peekKeyword() {
    final token = current;

    if (token is KeywordToken) {
      return token.keyword;
    }

    return null;
  }

  bool takeIfKeyword(String keyword) {
    final token = current;

    if (token is KeywordToken && token.keyword == keyword) {
      moveNext();
      return true;
    }

    return false;
  }

  void requireKeyword(String keyword) {
    takeIfKeyword(keyword) || unexpected(keyword);
  }

  void takeEnd() {
    if (current is! EndOfFile) {
      unexpected("end of file");
    }
  }

  IdentifierToken? takeIfIdent() {
    final token = current;

    if (token is IdentifierToken) {
      moveNext();
      return token;
    }

    return null;
  }

  IdentifierToken takeIdent() {
    final token = takeIfIdent();

    if (token != null) {
      return token;
    }
    unexpected("identifier");
  }

  int? takeIfNumber() {
    final token = current;

    if (token is NumberToken) {
      moveNext();
      return token.value;
    }

    return null;
  }

  int takeNumber() {
    final token = takeIfNumber();

    if (token != null) {
      return token;
    }
    unexpected("number");
  }

  FileSpan get _takenSpan => _sourceFile.span(_input.previ, _input.previ + 1);

  Token _nextToken() {
    final char = _input.takeNonWhitespace();

    if (char == null) {
      return EndOfFile(_sourceFile.span(_input.previ, _input.previ + 1));
    }

    if (char == '/') {
      if (_input.takeCharIf('/')) {
        _input.takeUntil("\n", ignoreEscaped: false);
        return _nextToken();
      }
    }

    if (identStartChars.contains(char)) {
      final start = _input.previ;
      var name = "$char${_input.takeAllIdent()}";
      var span = _sourceFile.span(start, _input.index);
      if (keywords.contains(name)) {
        return KeywordToken(span, name);
      }
      return IdentifierToken(span, name);
    }

    if ("0123456789".contains(char)) {
      final starti = _input.previ;

      var start = char;
      if (_input.takeCharIf('x')) {
        start += 'x';
      }
      final val = int.parse("$start${_input.takeAllNumerals()}");

      return NumberToken(_sourceFile.span(starti, _input.index), val);
    }

    if (char == '"') {
      final start = _input.previ;
      var val = _input.takeUntil('"', ignoreEscaped: true);
      final ret = StringToken(_sourceFile.span(start, _input.index + 1), val);
      if (_input.take() != '"') {
        unexpected("String termination");
      }
      return ret;
    }

    if (char == '(') {
      return SymbolToken(_takenSpan, Symbol.leftParenthesis);
    }

    if (char == ')') {
      return SymbolToken(_takenSpan, Symbol.rightParenthesis);
    }

    if (char == '[') {
      return SymbolToken(_takenSpan, Symbol.leftBracket);
    }

    if (char == ']') {
      return SymbolToken(_takenSpan, Symbol.rightBracket);
    }

    if (char == '{') {
      return SymbolToken(_takenSpan, Symbol.leftBrace);
    }

    if (char == '}') {
      return SymbolToken(_takenSpan, Symbol.rightBrace);
    }

    if (char == '=') {
      if (_input.takeCharIf('=')) {
        return OperatorToken(_takenSpan, Operator.equal);
      }
      if (_input.takeCharIf('>')) {
        return SymbolToken(_takenSpan, Symbol.fatArrow);
      }
      return SymbolToken(_takenSpan, Symbol.equal);
    }

    if (char == ',') {
      return SymbolToken(_takenSpan, Symbol.comma);
    }

    if (char == '.') {
      return SymbolToken(_takenSpan, Symbol.dot);
    }

    if (char == ':') {
      return SymbolToken(_takenSpan, Symbol.colon);
    }

    if (char == ';') {
      return SymbolToken(_takenSpan, Symbol.semicolon);
    }

    if (char == '?') {
      return SymbolToken(_takenSpan, Symbol.questionMark);
    }

    if (char == '#') {
      if (_input.takeCharIf('#')) {
        return OperatorToken(_takenSpan, Operator.cat);
      }
      return SymbolToken(_takenSpan, Symbol.hash);
    }

    if (char == '+') {
      return OperatorToken(_takenSpan, Operator.plus);
    }

    if (char == '-') {
      return OperatorToken(_takenSpan, Operator.minus);
    }

    if (char == '*') {
      return OperatorToken(_takenSpan, Operator.multiply);
    }

    if (char == '/') {
      return OperatorToken(_takenSpan, Operator.divide);
    }

    if (char == '%') {
      return OperatorToken(_takenSpan, Operator.modulo);
    }

    if (char == '^') {
      return OperatorToken(_takenSpan, Operator.bitXor);
    }

    if (char == '!') {
      if (_input.takeCharIf('=')) {
        return OperatorToken(_takenSpan, Operator.notEqual);
      }
      return OperatorToken(_takenSpan, Operator.not);
    }

    if (char == '<') {
      if (_input.takeCharIf('=')) {
        return OperatorToken(_takenSpan, Operator.lessThanOrEqual);
      }
      if (_input.takeCharIf('<')) {
        return OperatorToken(_takenSpan, Operator.leftShift);
      }
      return OperatorToken(_takenSpan, Operator.lessThan);
    }

    if (char == '>') {
      if (_input.takeCharIf('=')) {
        return OperatorToken(_takenSpan, Operator.greaterThanOrEqual);
      }
      if (_input.takeCharIf('>')) {
        return OperatorToken(_takenSpan, Operator.rightShift);
      }
      return OperatorToken(_takenSpan, Operator.greaterThan);
    }

    if (char == '&') {
      if (_input.takeCharIf('&')) {
        return OperatorToken(_takenSpan, Operator.and);
      }
      return OperatorToken(_takenSpan, Operator.bitAnd);
    }

    if (char == '|') {
      if (_input.takeCharIf('|')) {
        return OperatorToken(_takenSpan, Operator.or);
      }
      return OperatorToken(_takenSpan, Operator.bitOr);
    }

    if (char == '~') {
      return OperatorToken(_takenSpan, Operator.bitNot);
    }

    return EndOfFile(_takenSpan);
  }

  @override
  bool moveNext() {
    prevSpan = current.span;
    _current = _nextToken();

    return _current != null;
  }
}
