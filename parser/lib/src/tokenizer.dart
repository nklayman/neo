import 'package:flr_parser/src/input_stream.dart';
import 'package:flr_parser/src/tokens.dart';

class Tokenizer implements Iterator<Token> {
  final FlrInputStream _input;

  Tokenizer(String input) : _input = FlrInputStream(input);

  Token? _current;

  @override
  Token get current {
    _current ??= _nextToken();

    return _current!;
  }

  bool takeIfOperator(Operator operator) {
    final token = current;

    if (token is OperatorToken && token.operator == operator) {
      _current = null;
      return true;
    }

    return false;
  }

  void requireOperator(Operator operator) {
    if (!takeIfOperator(operator)) {
      throw Exception("Expected operator $operator, got $current");
    }
  }

  bool takeIfSymbol(Symbol symbol) {
    final token = current;

    if (token is SymbolToken && token.symbol == symbol) {
      _current = null;
      return true;
    }

    return false;
  }

  void requireSymbol(Symbol symbol) {
    if (!takeIfSymbol(symbol)) {
      throw Exception("Expected symbol $symbol, got $current");
    }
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
      _current = null;
      return true;
    }

    return false;
  }

  void requireKeyword(String keyword) {
    if (!takeIfKeyword(keyword)) {
      throw Exception("Expected symbol $keyword, got $current");
    }
  }

  void takeEnd() {
    if (current is! EndOfFile) {
      throw Exception("Expected end of file, got $current");
    }
  }

  IdentifierToken? takeIfIdent() {
    final token = current;

    if (token is IdentifierToken) {
      _current = null;
      return token;
    }

    return null;
  }

  IdentifierToken takeIdent() {
    final token = takeIfIdent();

    if (token != null) {
      return token;
    }
    throw Exception("Expected identifier, got $current");
  }

  int? takeIfNumber() {
    final token = current;

    if (token is NumberToken) {
      _current = null;
      return token.value;
    }

    return null;
  }

  int takeNumber() {
    final token = takeIfNumber();

    if (token != null) {
      return token;
    }
    throw Exception("Expected number, got $current");
  }

  Token _nextToken() {
    final char = _input.takeNonWhitespace();

    if (char == null) {
      return EndOfFile();
    }

    if (char == '/') {
      if (_input.takeCharIf('/')) {
        _input.takeUntil("\n", ignoreEscaped: false);
        return _nextToken();
      }
    }

    if (identStartChars.contains(char)) {
      var name = "$char${_input.takeAllIdent()}";
      if (keywords.contains(name)) {
        return KeywordToken(name);
      }
      return IdentifierToken(name);
    }

    if ("0123456789".contains(char)) {
      var start = char;
      if (_input.takeCharIf('x')) {
        start += 'x';
      }
      return NumberToken(int.parse("$start${_input.takeAllNumerals()}"));
    }

    if (char == '"') {
      final ret = StringToken(_input.takeUntil('"', ignoreEscaped: true));
      _input.take();
      return ret;
    }

    if (char == '(') {
      return SymbolToken(Symbol.leftParenthesis);
    }

    if (char == ')') {
      return SymbolToken(Symbol.rightParenthesis);
    }

    if (char == '[') {
      return SymbolToken(Symbol.leftBracket);
    }

    if (char == ']') {
      return SymbolToken(Symbol.rightBracket);
    }

    if (char == '{') {
      return SymbolToken(Symbol.leftBrace);
    }

    if (char == '}') {
      return SymbolToken(Symbol.rightBrace);
    }

    if (char == '=') {
      if (_input.takeCharIf('=')) {
        return OperatorToken(Operator.equal);
      }
      if (_input.takeCharIf('>')) {
        return SymbolToken(Symbol.fatArrow);
      }
      return SymbolToken(Symbol.equal);
    }

    if (char == ',') {
      return SymbolToken(Symbol.comma);
    }

    if (char == '.') {
      return SymbolToken(Symbol.dot);
    }

    if (char == ':') {
      return SymbolToken(Symbol.colon);
    }

    if (char == ';') {
      return SymbolToken(Symbol.semicolon);
    }

    if (char == '#') {
      return SymbolToken(Symbol.hash);
    }

    if (char == '+') {
      return OperatorToken(Operator.plus);
    }

    if (char == '-') {
      return OperatorToken(Operator.minus);
    }

    if (char == '*') {
      return OperatorToken(Operator.multiply);
    }

    if (char == '/') {
      return OperatorToken(Operator.divide);
    }

    if (char == '%') {
      return OperatorToken(Operator.modulo);
    }

    if (char == '^') {
      return OperatorToken(Operator.bitXor);
    }

    if (char == '!') {
      return OperatorToken(Operator.not);
    }

    if (char == '<') {
      if (_input.takeCharIf('=')) {
        return OperatorToken(Operator.lessThanOrEqual);
      }
      if (_input.takeCharIf('<')) {
        return OperatorToken(Operator.leftShift);
      }
      return OperatorToken(Operator.lessThan);
    }

    if (char == '>') {
      if (_input.takeCharIf('=')) {
        return OperatorToken(Operator.greaterThanOrEqual);
      }
      if (_input.takeCharIf('>')) {
        return OperatorToken(Operator.rightShift);
      }
      return OperatorToken(Operator.greaterThan);
    }

    if (char == '&') {
      if (_input.takeCharIf('&')) {
        return OperatorToken(Operator.and);
      }
      return OperatorToken(Operator.bitAnd);
    }

    if (char == '|') {
      if (_input.takeCharIf('|')) {
        return OperatorToken(Operator.or);
      }
      return OperatorToken(Operator.bitOr);
    }

    if (char == '~') {
      return OperatorToken(Operator.bitNot);
    }

    return EndOfFile();
  }

  @override
  bool moveNext() {
    _current = _nextToken();

    return _current != null;
  }
}
