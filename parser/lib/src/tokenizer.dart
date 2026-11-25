import 'dart:collection';

import 'package:neo_parser/src/error.dart';
import 'package:neo_parser/src/input_stream.dart';
import 'package:neo_parser/src/tokens.dart';
import 'package:source_span/source_span.dart';

class Tokenizer implements Iterator<Token> {
  final NeoInputStream _input;
  final SourceFile _sourceFile;
  final List<ParseError> errors = [];

  Tokenizer(String input, this._sourceFile)
      : _input = NeoInputStream(input),
        prevSpan = _sourceFile.span(0, 0);

  Token? _current;

  @override
  Token get current {
    _current ??= _nextToken();

    return _current!;
  }

  FileSpan prevSpan;

  void unexpected(Object expected, {Token? actual}) {
    errors.add(UnexpectedToken(actual ?? current, expected));
  }

  void commaSeparateUntil(Symbol end, void Function() callback,
      {bool takeEnd = true}) {
    while (current is! SymbolToken || (current as SymbolToken).symbol != end) {
      if (current is EndOfFile) {
        break;
      }
      callback();
      final unexpected = takeUntil([Symbol.comma, end]);
      if (unexpected.isNotEmpty) {
        errors.add(UnexpectedToken(unexpected.first, "comma or $end"));
      }
      takeIfSymbol(Symbol.comma);
    }
    requireSymbol(end, moveNext: takeEnd);
  }

  bool isAfterParenthesis(Symbol symbol) {
    final startI = _input.index;
    final startSpan = prevSpan;
    final prevCurrent = _current;
    int braceCount = 1; // Assume opening was already encountered

    bool ret = false;

    while (current is! EndOfFile) {
      final token = current;

      if (braceCount == 0) {
        ret = token is SymbolToken && token.symbol == symbol;
        break;
      }

      if (token is SymbolToken) {
        if (token.symbol == Symbol.leftParenthesis) {
          braceCount++;
        } else if (token.symbol == Symbol.rightParenthesis) {
          braceCount--;
        }
      }
      moveNext();
    }

    // Restore tokenizer state
    prevSpan = startSpan;
    _input.index = startI;
    _current = prevCurrent;
    return ret;
  }

  /// Take tokens until an unpaired right brace or a semicolon is found
  /// Useful for cleaning up after a parse error
  List<Token> takeUntil(List<Symbol> terminators) {
    final tokens = <Token>[];

    int braceCount = 0;
    Queue<Symbol> braceStack = Queue();
    while (current is! EndOfFile) {
      final token = current;

      if (token is SymbolToken) {
        if (braceCount == 0 && terminators.contains(token.symbol)) {
          break;
        } else if ([
          Symbol.leftBrace,
          Symbol.leftParenthesis,
          Symbol.leftBracket
        ].contains(token.symbol)) {
          braceStack.addLast(token.symbol);
        } else if ([
          Symbol.rightBrace,
          Symbol.rightParenthesis,
          Symbol.rightBracket
        ].contains(token.symbol)) {
          if (braceStack.isEmpty && terminators.contains(token.symbol)) {
            break;
          } else {
            if (braceStack.isNotEmpty && braceStack.last == token.symbol) {
              braceStack.removeLast();
            }
          }
        }
      }

      tokens.add(token);
      moveNext();
    }

    return tokens;
  }

  bool takeIfOperator(Operator operator) {
    final token = current;

    if (token is OperatorToken && token.operator == operator) {
      moveNext();
      return true;
    }

    return false;
  }

  bool requireOperator(Operator operator) {
    if (!takeIfOperator(operator)) {
      unexpected(operator);
      return false;
    }
    return true;
  }

  bool takeIfSymbol(Symbol symbol, {bool moveNext = true}) {
    final token = current;

    if (token is SymbolToken && token.symbol == symbol) {
      if (moveNext) {
        this.moveNext();
      }
      return true;
    }

    return false;
  }

  bool requireSymbol(Symbol symbol, {bool moveNext = true}) {
    if (!takeIfSymbol(symbol, moveNext: moveNext)) {
      unexpected(symbol);
      return false;
    }
    return true;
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

  bool requireKeyword(String keyword) {
    if (!takeIfKeyword(keyword)) {
      unexpected(keyword);
      return false;
    }
    return true;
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

  IdentifierToken? takeIdent() {
    final token = takeIfIdent();

    if (token == null) {
      unexpected("identifier");
    }
    return token;
  }

  int? takeIfNumber() {
    final token = current;

    if (token is NumberToken) {
      moveNext();
      return token.value;
    }

    return null;
  }

  String? requireString() {
    final token = current;

    if (token is StringToken) {
      moveNext();
      return token.value;
    }

    unexpected("string");
    return null;
  }

  int? takeNumber() {
    final token = takeIfNumber();

    if (token == null) {
      unexpected("number");
    }
    return token;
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

      final int val;
      if (char == "0" && _input.takeCharIf('x')) {
        val = int.parse(_input.takeAllNumerals(hex: true), radix: 16);
      } else {
        val = int.parse("$char${_input.takeAllNumerals()}");
      }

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
      return OperatorToken(_takenSpan, Operator.assign);
    }

    if (char == ',') {
      return SymbolToken(_takenSpan, Symbol.comma);
    }

    if (char == '.') {
      return SymbolToken(_takenSpan, Symbol.dot);
    }

    if (char == ':') {
      final start = _input.previ;
      if (_input.takeCharIf(':')) {
        return SymbolToken(
            _sourceFile.span(start, _input.index), Symbol.doubleColon);
      }
      return SymbolToken(_takenSpan, Symbol.colon);
    }

    if (char == ';') {
      return SymbolToken(_takenSpan, Symbol.semicolon);
    }

    if (char == '?') {
      return SymbolToken(_takenSpan, Symbol.questionMark);
    }

    if (char == '@') {
      return SymbolToken(_takenSpan, Symbol.at);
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
      if (_input.takeCharIf('>')) {
        return SymbolToken(_takenSpan, Symbol.arrow);
      }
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
        if (_input.takeCharIf('>')) {
          return OperatorToken(_takenSpan, Operator.rightShiftArithmetic);
        }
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
