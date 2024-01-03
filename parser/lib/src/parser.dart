import 'package:flr_parser/src/module.dart';
import 'package:flr_parser/src/tokenizer.dart';
import 'package:flr_parser/src/tokens.dart';
import 'package:source_span/source_span.dart';

class Parser {
  final Tokenizer _tokenizer;

  final _modules = <String, ParsedModule>{};

  Parser(String input, Object filename)
      : _tokenizer =
            Tokenizer(input, SourceFile.fromString(input, url: filename));

  List<ParsedModule> parse() {
    while (_tokenizer.current is! EndOfFile) {
      final module = _parseModule();

      _modules[module.name] = module;
    }

    _tokenizer.takeEnd();

    print(_modules);
    return _modules.values.toList();
  }

  ParsedModule _parseModule() {
    _tokenizer.requireKeyword("module");

    final name = _tokenizer.takeIdent();
    final parameters = <String, TypeExpression>{};

    if (_tokenizer.takeIfSymbol(Symbol.leftParenthesis)) {
      do {
        final paramName = _tokenizer.takeIdent();

        _tokenizer.requireSymbol(Symbol.colon);

        final paramType = _parseTypeExpression();

        parameters[paramName.value] = paramType;
      } while (_tokenizer.takeIfSymbol(Symbol.comma) &&
          // Allow trailing comma
          (_tokenizer.current is! SymbolToken ||
              (_tokenizer.current as SymbolToken).symbol !=
                  Symbol.rightParenthesis));

      _tokenizer.requireSymbol(Symbol.rightParenthesis);
    }

    final exp = _parseExpression(requireBlock: true) as BlockExpression;
    assert(exp.returnExpression == null);
    print(exp);

    final module = ParsedModule(name.value, parameters, exp.statements);

    return module;
  }

  Statement? _parseStatement() {
    // Check for declarations and assignments
    final assignmentType = _tokenizer.peekKeyword();
    if (assignmentType != null &&
        ["input", "output", "logic"].contains(assignmentType)) {
      _tokenizer.moveNext();
      final name = IdentifierExpression(_tokenizer.takeIdent().value);
      final TypeExpression type;
      if (_tokenizer.takeIfSymbol(Symbol.colon)) {
        type = _parseTypeExpression();
      } else {
        type = TypeExpression("bits", 1);
      }

      Expression? value;
      if (_tokenizer.takeIfSymbol(Symbol.equal)) {
        value = _parseExpression();
      }

      _tokenizer.requireSymbol(Symbol.semicolon);

      return DeclarationStatement(
          name.value, value, VarClass.values.byName(assignmentType), type);
    } else if (assignmentType != null &&
        ["assign", "comb", "on"].contains(assignmentType)) {
      _tokenizer.moveNext();

      final clk = assignmentType == "on" ? _tokenizer.takeIdent().value : null;

      final exp = _parseExpression();
      if (exp is! BlockExpression) {
        // Block expressions are allowed to omit the semicolon
        _tokenizer.requireSymbol(Symbol.semicolon);
      }
      final type = switch (assignmentType) {
        "assign" => LogicType.assign,
        "comb" => LogicType.comb,
        "on" => LogicType.sequential,
        _ => throw "unreachable"
      };
      return LogicStatement(type, exp, clock: clk);
    }

    return null;
  }

  Expression _parseExpression({requireBlock = false, stopAtBrace = false}) {
    // Handle blocks
    if (_tokenizer.takeIfSymbol(Symbol.leftBrace)) {
      final statements = <Statement>[];
      while (!_tokenizer.takeIfSymbol(Symbol.rightBrace)) {
        final statement = _parseStatement();
        if (statement != null) {
          statements.add(statement);
        } else {
          final exp = _parseExpression();
          if (_tokenizer.takeIfSymbol(Symbol.semicolon)) {
            statements.add(ExpressionStatement(exp));
          } else {
            _tokenizer.requireSymbol(Symbol.rightBrace);
            return BlockExpression(statements, exp);
          }
        }
      }
      return BlockExpression(statements, null);
    } else if (requireBlock) {
      _tokenizer.unexpected("Module body block");
    }

    Expression left;

    // Check for assignments
    if (_tokenizer.current is IdentifierToken) {
      final target = (_tokenizer.current as IdentifierToken).value;
      _tokenizer.moveNext();
      if (_tokenizer.takeIfSymbol(Symbol.equal)) {
        final value = _parseExpression();
        return AssignmentExpression(target, value);
      } else {
        left = IdentifierExpression(target);
      }
    } else {
      left = _parseTerm();
    }

    if (_tokenizer.current is OperatorToken) {
      final operator = (_tokenizer.current as OperatorToken).operator;
      _tokenizer.moveNext();

      final right = _parseExpression();

      return OperatorExpression(operator, left, right);
    }

    if (!stopAtBrace && _tokenizer.takeIfSymbol(Symbol.leftBrace)) {
      final selections = <(int, int?)>[];
      do {
        final start = _tokenizer.takeNumber();
        int? end;
        if (_tokenizer.takeIfSymbol(Symbol.colon)) {
          end = _tokenizer.takeNumber();
        }
        selections.add((start, end));
      } while (_tokenizer.takeIfSymbol(Symbol.comma));
      _tokenizer.requireSymbol(Symbol.rightBrace);
      return SelectExpression(left, selections);
    }

    return left;
  }

  Expression _parseTerm() {
    if (_tokenizer.takeIfSymbol(Symbol.leftParenthesis)) {
      final exp = _parseExpression();
      _tokenizer.requireSymbol(Symbol.rightParenthesis);
      return exp;
    }

    var token = _tokenizer.current;
    _tokenizer.moveNext();

    if (token is NumberToken) {
      int? width;
      if (_tokenizer.takeIfSymbol(Symbol.hash)) {
        width = _tokenizer.takeIfNumber() ?? -1; // -1 indicates auto width
      }
      return NumberExpression(token.value, width);
    }
    if (token is StringToken) {
      return BitStringExpression(token.value);
    }
    if (token is IdentifierToken) {
      return IdentifierExpression(token.value);
    }
    if (token is KeywordToken) {
      if (token.keyword == "if") {
        // Stopping at the brace allows the condition to not be wrapped in parens
        final condition = _parseExpression(stopAtBrace: true);
        final trueBranch = _parseExpression();
        Expression? falseBranch;
        if (_tokenizer.takeIfKeyword("else")) {
          falseBranch = _parseExpression();
        }
        return IfExpression(condition, trueBranch, falseBranch);
      } else if (token.keyword == "case") {
        final exp = _parseExpression(stopAtBrace: true);
        _tokenizer.requireSymbol(Symbol.leftBrace);
        final cases = <(int, Expression)>[];
        do {
          // Allow trailing comma
          if (_tokenizer.current is SymbolToken &&
              (_tokenizer.current as SymbolToken).symbol == Symbol.rightBrace) {
            break;
          }

          final caseValue = _tokenizer.takeNumber();
          _tokenizer.requireSymbol(Symbol.fatArrow);
          final caseExp = _parseExpression();
          cases.add((caseValue, caseExp));
        } while (_tokenizer.takeIfSymbol(Symbol.comma));
        _tokenizer.requireSymbol(Symbol.rightBrace);
        return CaseExpression(exp, cases);
      }
    }
    _tokenizer.unexpected("constant, identifier, or if/case statement",
        actual: token);
  }

  // Recursively parse a type expression
  TypeExpression _parseTypeExpression() {
    final name = _tokenizer.takeIdent();

    int? width;
    if (_tokenizer.takeIfSymbol(Symbol.leftBrace)) {
      width = _tokenizer.takeNumber();
      _tokenizer.requireSymbol(Symbol.rightBrace);
    }

    final type = TypeExpression(name.value, width);

    if (_tokenizer.takeIfOperator(Operator.lessThan)) {
      do {
        final exp = _parseTypeExpression();
        type.addChild(exp);
      } while (_tokenizer.takeIfSymbol(Symbol.comma));

      _tokenizer.requireOperator(Operator.greaterThan);
    }

    return type;
  }
}

sealed class Expression {
  BlockExpression blockify() {
    if (this is BlockExpression) {
      return this as BlockExpression;
    } else {
      return BlockExpression([], this);
    }
  }
}

class BlockExpression extends Expression {
  final List<Statement> statements;
  Expression? returnExpression;

  BlockExpression(this.statements, this.returnExpression);

  List<Statement> statementsWithReturn() {
    if (returnExpression == null) {
      return statements;
    }

    return [
      ...statements,
      ExpressionStatement(AssignmentExpression("__return", returnExpression!))
    ];
  }

  @override
  String toString() => "{\n${statements.join("\n")}\n$returnExpression\n}";
}

class IdentifierExpression extends Expression {
  final String value;

  IdentifierExpression(this.value);

  @override
  String toString() => value;
}

class OperatorExpression extends Expression {
  final Operator operator;

  final Expression left;

  final Expression right;

  OperatorExpression(this.operator, this.left, this.right);

  @override
  String toString() => "($left $operator $right)";
}

class NumberExpression extends Expression {
  final int value;
  final int? width;

  NumberExpression(this.value, this.width);

  @override
  String toString() => value.toString();
}

class BitStringExpression extends Expression {
  final String value;

  BitStringExpression(this.value);

  @override
  String toString() => value;
}

class AssignmentExpression extends Expression {
  final String target;

  final Expression value;

  AssignmentExpression(this.target, this.value);

  @override
  String toString() => "$target = $value";
}

class IfExpression extends Expression {
  final Expression condition;

  final Expression trueBranch;

  final Expression? falseBranch;

  IfExpression(this.condition, this.trueBranch, this.falseBranch);

  @override
  String toString() => "if ($condition) $trueBranch else $falseBranch";
}

class SelectExpression extends Expression {
  final Expression value;

  final List<(int, int?)> selections;

  SelectExpression(this.value, this.selections);

  @override
  String toString() {
    var selectionsString = selections
        .map((e) => "${e.$1}${e.$2 != null ? ":${e.$2}" : ""}")
        .join(", ");
    return "select ($value) $selectionsString";
  }
}

class CaseExpression extends Expression {
  final Expression exp;

  final List<(int, Expression)> cases;

  CaseExpression(this.exp, this.cases);

  @override
  String toString() {
    var casesString = cases.map((e) => "${e.$1} => ${e.$2}").join(",\n");
    return "case $exp {\n$casesString\n}";
  }
}

sealed class Statement {}

class ExpressionStatement extends Statement {
  final Expression expression;

  ExpressionStatement(this.expression);

  @override
  String toString() => "$expression;";
}

enum VarClass { input, output, logic }

class DeclarationStatement extends Statement {
  final String name;

  final VarClass varClass;
  final TypeExpression type;
  final Expression? value;

  DeclarationStatement(this.name, this.value, this.varClass, this.type);

  @override
  String toString() =>
      "${varClass.name} $name: $type${value != null ? " = $value" : ""};";
}

enum LogicType { assign, comb, sequential }

class LogicStatement extends Statement {
  final LogicType type;

  // A sequential block must have a clock
  final String? clock;

  final Expression exp;

  LogicStatement(this.type, this.exp, {this.clock});

  @override
  String toString() => "${type.name}${clock != null ? " on $clock" : ""} $exp;";
}

class TypeExpression {
  final String name;
  final int? width;

  final _children = <TypeExpression>[];

  TypeExpression(this.name, this.width);

  void addChild(TypeExpression child) {
    _children.add(child);
  }

  @override
  String toString() {
    return "$name${width != null ? "{$width}" : ""}<${_children.join(", ")}>";
  }
}
