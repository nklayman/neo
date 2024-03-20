import 'package:flr_parser/flr_parser.dart';
import 'package:flr_parser/src/precedence.dart';
import 'package:flr_parser/src/tokenizer.dart';
import 'package:source_span/source_span.dart';

(List<ParseError>, Map<String, TopLevelNode>) parseFile(
    String input, Object filename) {
  final parser = Parser._(input, filename);

  final modules = parser.parse();

  return (parser.errors, modules);
}

class Parser {
  final Tokenizer _tokenizer;

  final _topLevel = <String, TopLevelNode>{};

  List<ParseError> get errors => _tokenizer.errors;

  Parser._(String input, Object filename)
      : _tokenizer =
            Tokenizer(input, SourceFile.fromString(input, url: filename));

  /// The span of the most recently parsed character
  /// Used for creating spans for syntax nodes
  FileSpan spanToEnd(dynamic start) {
    if (start is FileSpan) {
      return start.expand(_tokenizer.prevSpan);
    } else if (start is Token || start is SyntaxNode) {
      return start.span.expand(_tokenizer.prevSpan);
    }
    throw ArgumentError(
        "Invalid start argument: $start, must be a FileSpan or SyntaxNode");
  }

  Map<String, TopLevelNode> parse() {
    while (_tokenizer.current is! EndOfFile) {
      TopLevelNode? entry = _tryParseEnum();
      entry ??= _tryParseImport();
      entry ??= _tryParseStruct();
      entry ??= _tryParseInterface();
      entry ??= _parseModule();

      if (entry != null) {
        if (_topLevel.containsKey(entry.name)) {
          _tokenizer.errors.add(DuplicateName(entry.name, entry.span));
        } else {
          _topLevel[entry.name] = entry;
        }
        _topLevel[entry.name] = entry;
      }
    }

    _tokenizer.takeEnd();

    return _topLevel;
  }

  // TODO: Should all of these be moved to their respective classes?
  ParsedImportStatement? _tryParseImport() {
    final start = _tokenizer.current.span;
    if (!_tokenizer.takeIfKeyword("import")) {
      return null;
    }

    final imports = <IdentifierExpression, IdentifierExpression>{};
    _tokenizer.requireSymbol(Symbol.leftBrace);
    _tokenizer.commaSeparateUntil(Symbol.rightBrace, () {
      final importToken = _tokenizer.takeIdent();
      if (importToken == null) {
        return;
      }
      final import = IdentifierExpression(importToken);

      // Program can give a different name to alias the import under
      var alias = import;
      if (_tokenizer.takeIfKeyword("as")) {
        final aliasToken = _tokenizer.takeIdent();
        if (aliasToken != null) {
          alias = IdentifierExpression(aliasToken);
        }
      }

      imports[import] = alias;
    });

    _tokenizer.requireKeyword("from");

    final path = _tokenizer.requireString();
    _tokenizer.requireSymbol(Symbol.semicolon);
    if (path == null) {
      return null;
    }

    return ParsedImportStatement(path, imports, spanToEnd(start));
  }

  ParsedEnum? _tryParseEnum() {
    final start = _tokenizer.current.span;
    if (!_tokenizer.takeIfKeyword("enum")) {
      return null;
    }

    final name = _tokenizer.takeIdent()?.value;
    if (name == null) {
      return null;
    }

    final entries = <String, int>{};
    _tokenizer.requireSymbol(Symbol.leftBrace);
    _tokenizer.commaSeparateUntil(Symbol.rightBrace, () {
      final valueName = _tokenizer.takeIdent()?.value;
      if (valueName == null) {
        return;
      }
      if (_tokenizer.requireOperator(Operator.assign)) {
        final value = _tokenizer.takeNumber();
        if (value != null) {
          entries[valueName] = value;
        }
      }
    });

    return ParsedEnum(name, spanToEnd(start), entries);
  }

  ParsedStruct? _tryParseStruct() {
    final start = _tokenizer.current.span;
    if (!_tokenizer.takeIfKeyword("struct")) {
      return null;
    }

    final name = _tokenizer.takeIdent()?.value;
    if (name == null) {
      return null;
    }

    final fields = <String, TypeExpression>{};
    _tokenizer.requireSymbol(Symbol.leftBrace);
    _tokenizer.commaSeparateUntil(Symbol.rightBrace, () {
      final fieldName = _tokenizer.takeIdent()?.value;
      if (fieldName == null) {
        return;
      }
      if (_tokenizer.requireSymbol(Symbol.colon)) {
        final fieldType = _parseTypeExpression();
        if (fieldType != null) {
          fields[fieldName] = fieldType;
        }
      }
    });

    return ParsedStruct(name, spanToEnd(start), fields);
  }

  ParsedInterface? _tryParseInterface() {
    final start = _tokenizer.current.span;
    if (!_tokenizer.takeIfKeyword("interface")) {
      return null;
    }

    final name = _tokenizer.takeIdent()?.value;
    if (name == null) {
      return null;
    }

    final genericTypeArgs = <String>[];
    if (_tokenizer.takeIfOperator(Operator.lessThan)) {
      do {
        final param = _tokenizer.takeIdent();
        if (param != null) {
          genericTypeArgs.add(param.value);
        }
      } while (_tokenizer.takeIfSymbol(Symbol.comma));
      _tokenizer.requireOperator(Operator.greaterThan);
    }

    final fields = <String, ({bool isOut, TypeExpression type})>{};
    if (_tokenizer.requireSymbol(Symbol.leftBrace)) {
      _tokenizer.commaSeparateUntil(Symbol.rightBrace, () {
        final isOut = _tokenizer.takeIfKeyword("output");
        if (!isOut && !_tokenizer.takeIfKeyword("input")) {
          errors.add(UnexpectedToken(_tokenizer.current, "input or output"));
        }

        final fieldName = _tokenizer.takeIdent();
        if (fieldName == null) {
          return;
        }
        if (_tokenizer.takeIfSymbol(Symbol.colon)) {
          final fieldType = _parseTypeExpression();
          if (fieldType != null) {
            fields[fieldName.value] = (isOut: isOut, type: fieldType);
          }
          // TODO: should we create the field with an invalid type?
        } else {
          final span = _tokenizer.prevSpan.end.pointSpan();
          fields[fieldName.value] = (
            isOut: isOut,
            type: TypeExpression(
                span, "bits", NumberExpression(span, 1, null), [], null)
          );
        }
      });

      return ParsedInterface(name, spanToEnd(start), fields, genericTypeArgs);
    }

    return null;
  }

  ParsedModule? _parseModule() {
    var isTop = false;

    if (_tokenizer.takeIfSymbol(Symbol.at)) {
      final annotationName = _tokenizer.takeIdent();
      if (annotationName is! IdentifierToken) {
        _tokenizer.errors
            .add(UnexpectedToken(_tokenizer.current, "annotation name"));
      } else {
        if (annotationName.value == "top") {
          isTop = true;
        } else {
          _tokenizer.errors.add(
              UnknownAnnotation(annotationName.value, _tokenizer.current.span));
        }
      }
    }

    final start = _tokenizer.current.span;

    if (!_tokenizer.requireKeyword("module")) {
      // Clean out tokens until the next module or EOF
      while (_tokenizer.current is! EndOfFile &&
          !(_tokenizer.current is KeywordToken &&
              (_tokenizer.current as KeywordToken).keyword == "module")) {
        _tokenizer.moveNext();
      }
      return null;
    }

    final name = _tokenizer.takeIdent()?.value;

    // TODO: named, optional parameters like dart has for functions
    final parameters = <(String, TypeExpression)>[];

    if (_tokenizer.takeIfSymbol(Symbol.leftParenthesis)) {
      _tokenizer.commaSeparateUntil(Symbol.rightParenthesis, () {
        final param = _tokenizer.takeIdent();

        if (param != null) {
          if (_tokenizer.takeIfSymbol(Symbol.colon)) {
            final paramType = _parseTypeExpression();
            if (paramType != null) {
              parameters.add((param.value, paramType));
            }
          } else {
            _tokenizer.errors.add(MissingTypeParameter(param.span));
          }
        }
      });
    }

    final exp = _parseExpression();
    if (exp is BlockExpression) {
      if (name != null) {
        return ParsedModule(
            name, spanToEnd(start), isTop, parameters, exp.statements);
      }
    } else {
      _tokenizer.errors.add(MissingModuleBody(exp.span));
    }
    return null;
  }

  Statement? _parseStatement() {
    // Check for declarations and assignments
    final keyword = _tokenizer.peekKeyword();
    final startSpan = _tokenizer.current.span;
    // TODO: this should probably clear out some tokens when it goes wrong
    switch (keyword) {
      case null:
        break;
      case "input" || "output" || "logic":
        _tokenizer.moveNext();
        final name = _tokenizer.takeIdent()?.value;
        if (name == null) {
          return null;
        }
        TypeExpression? type;
        if (_tokenizer.takeIfSymbol(Symbol.colon)) {
          type = _parseTypeExpression();
        }
        // If there wasn't a declared type or the type was invalid, default to bits{1}
        if (type == null) {
          final span = _tokenizer.prevSpan.end.pointSpan();
          type = TypeExpression(
              span, "bits", NumberExpression(span, 1, null), [], null);
        }

        Expression? value;
        if (_tokenizer.takeIfOperator(Operator.assign)) {
          value = _parseExpression();
        }

        _tokenizer.requireSymbol(Symbol.semicolon);

        return LogicDeclarationStatement(spanToEnd(startSpan), name, value,
            VarClass.values.byName(keyword), type);
      case "assign" || "comb" || "on":
        _tokenizer.moveNext();

        IdentifierExpression? clk;
        if (keyword == "on") {
          final token = _tokenizer.takeIfIdent();
          if (token != null) {
            clk = IdentifierExpression(token);
          }
        }

        final exp = _parseExpression();
        if (exp is! BlockExpression) {
          // Block expressions are allowed to omit the semicolon
          _tokenizer.requireSymbol(Symbol.semicolon);
        }
        final type = switch (keyword) {
          "assign" => LogicType.staticAssign,
          "comb" => LogicType.comb,
          "on" => LogicType.sequential,
          _ => throw "unreachable"
        };
        return LogicStatement(spanToEnd(startSpan), type, exp, clock: clk);
      case "consumes" || "provides":
        bool isConsumer = keyword == "consumes";
        _tokenizer.moveNext();
        final name = _tokenizer.takeIdent()?.value;
        if (_tokenizer.requireSymbol(Symbol.colon)) {
          final type = _parseTypeExpression();
          if (type != null && name != null) {
            _tokenizer.requireSymbol(Symbol.semicolon);
            return InterfaceInstantiationStatement(
                spanToEnd(startSpan), name, type, isConsumer);
          }
        }
        _tokenizer.requireSymbol(Symbol.semicolon);
      case "connect":
        _tokenizer.moveNext();
        final src = _parseExpression();
        _tokenizer.requireSymbol(Symbol.comma);
        final dst = _parseExpression();
        _tokenizer.requireSymbol(Symbol.semicolon);
        return InterfaceConnectStatement(spanToEnd(startSpan), src, dst);
      case "mod":
        _tokenizer.moveNext();
        final name = _tokenizer.takeIdent()?.value;
        if (name == null) {
          _tokenizer.takeUntil([Symbol.semicolon, Symbol.rightBrace]);
          return null;
        }
        _tokenizer.requireOperator(Operator.assign);
        final moduleName = _tokenizer.takeIdent()?.value;
        if (moduleName == null) {
          _tokenizer.takeUntil([Symbol.semicolon, Symbol.rightBrace]);
          return null;
        }

        _tokenizer.requireSymbol(Symbol.leftParenthesis);
        final parameters = <(String?, Expression)>[];
        var foundNamed = false;
        _tokenizer.commaSeparateUntil(Symbol.rightParenthesis, () {
          var exp = _parseExpression();
          if (exp is IdentifierExpression &&
              _tokenizer.takeIfSymbol(Symbol.colon)) {
            // Named parameter
            parameters.add((exp.value, _parseExpression()));
            foundNamed = true;
          } else {
            // Positional parameter
            if (foundNamed) {
              _tokenizer.errors.add(PositionalArgAfterNamed(exp.span));
            } else {
              parameters.add((null, exp));
            }
          }
        });

        BlockExpression? assignments;
        if (_tokenizer.current is SymbolToken &&
            (_tokenizer.current as SymbolToken).symbol == Symbol.leftBrace) {
          assignments = _parseExpression() as BlockExpression;
        }
        _tokenizer.requireSymbol(Symbol.semicolon);
        return ModuleInstantiationStatement(
            spanToEnd(startSpan), name, moduleName, parameters, assignments);
    }

    return null;
  }

  Expression _parseExpression({stopAtBrace = false, Operator? prevOperator}) {
    var left = _parseInnerExpression(stopAtBrace: stopAtBrace);

    while (_tokenizer.current is OperatorToken) {
      final operator = (_tokenizer.current as OperatorToken).operator;

      final Precedence precedence;
      if (prevOperator != null) {
        precedence = comparePrecedence(prevOperator, operator);
      } else {
        precedence = Precedence.right;
      }

      if (precedence == Precedence.left) {
        break;
      } else {
        _tokenizer.moveNext();
        final right =
            _parseExpression(stopAtBrace: stopAtBrace, prevOperator: operator);
        if (operator == Operator.assign) {
          left = AssignmentExpression(spanToEnd(left), left, right);
        } else {
          left = OperatorExpression(spanToEnd(left), operator, left, right);
        }

        // Report the error later so it spans the right hand side as well
        if (precedence == Precedence.ambiguous) {
          _tokenizer.errors
              .add(AmbiguousOperatorPrecedence(operator, spanToEnd(left)));
        }
      }
    }

    // Ternaries
    if ((prevOperator == null || prevOperator == Operator.assign) &&
        _tokenizer.takeIfSymbol(Symbol.questionMark)) {
      final trueBranch = _parseExpression();
      _tokenizer.requireSymbol(Symbol.colon);
      final falseBranch = _parseExpression();
      left = TernaryExpression(spanToEnd(left), left, trueBranch, falseBranch);
    }

    return left;
  }

  Expression _parseInnerExpression({bool stopAtBrace = false}) {
    Expression ret;

    if (_tokenizer.current is OperatorToken) {
      final operator = (_tokenizer.current as OperatorToken).operator;
      if (unaryOperators.contains(operator)) {
        _tokenizer.moveNext();
        final exp = _parseInnerExpression(stopAtBrace: stopAtBrace);
        ret = UnaryOperatorExpression(spanToEnd(exp), operator, exp);
      } else {
        _tokenizer.errors
            .add(InvalidUnaryOperator(operator, _tokenizer.current.span));
        ret = InvalidExpression(_tokenizer.current.span);
      }
    } else if (_tokenizer.takeIfSymbol(Symbol.leftParenthesis)) {
      // Handle parenthesis
      final exp = _parseExpression();
      _tokenizer.requireSymbol(Symbol.rightParenthesis);
      ret = exp;
    } else if (_tokenizer.takeIfSymbol(Symbol.leftBrace)) {
      // Handle blocks
      final startSpan = _tokenizer.current.span;
      final statements = <Statement>[];
      while (!_tokenizer.takeIfSymbol(Symbol.rightBrace)) {
        if (_tokenizer.current is EndOfFile) {
          _tokenizer.errors.add(UnexpectedToken(_tokenizer.current, "}"));
          return InvalidExpression(startSpan);
        }
        final statement = _parseStatement();
        if (statement != null) {
          statements.add(statement);
        } else {
          final exp = _parseExpression();
          if (_tokenizer.takeIfSymbol(Symbol.rightBrace)) {
            return BlockExpression(spanToEnd(startSpan), statements, exp);
          } else {
            _tokenizer.requireSymbol(Symbol.semicolon);
            statements.add(ExpressionStatement(spanToEnd(exp), exp));
          }
        }
      }
      ret = BlockExpression(spanToEnd(startSpan), statements, null);
    } else {
      var token = _tokenizer.current;
      _tokenizer.moveNext();

      switch (token) {
        case IdentifierToken():
          ret = IdentifierExpression(token);

        case NumberToken():
          int? width;
          if (_tokenizer.takeIfSymbol(Symbol.hash)) {
            width = _tokenizer.takeIfNumber() ?? -1; // -1 indicates auto width
          }
          ret = NumberExpression(spanToEnd(token), token.value, width);

        case StringToken():
          ret = BitStringExpression(token.span, token.value);

        case KeywordToken():
          if (token.keyword == "if") {
            // Stopping at the brace allows the condition to not be wrapped in parens
            final condition = _parseExpression(stopAtBrace: true);
            final trueBranch = _parseExpression();
            Expression? falseBranch;
            if (_tokenizer.takeIfKeyword("else")) {
              falseBranch = _parseExpression();
            }
            ret = IfExpression(
                spanToEnd(token), condition, trueBranch, falseBranch);
          } else if (token.keyword == "case") {
            final exp = _parseExpression(stopAtBrace: true);
            _tokenizer.requireSymbol(Symbol.leftBrace);
            final cases = <(Expression, Expression)>[];
            _tokenizer.commaSeparateUntil(Symbol.rightBrace, () {
              final caseCondition = _parseExpression();
              _tokenizer.requireSymbol(Symbol.fatArrow);
              final caseExp = _parseExpression();
              cases.add((caseCondition, caseExp));
            });
            ret = CaseExpression(spanToEnd(token), exp, cases);
          } else {
            continue invalid;
          }
        invalid:
        default:
          _tokenizer.unexpected("constant, identifier, or if/case statement",
              actual: token);
          // TODO: take till terminator?
          ret = InvalidExpression(token.span);
      }
    }

    while (true) {
      if (_tokenizer.takeIfSymbol(Symbol.leftBracket)) {
        final index = _parseExpression();
        _tokenizer.requireSymbol(Symbol.rightBracket);
        ret = IndexExpression(spanToEnd(ret), ret, index);
      } else if (_tokenizer.takeIfSymbol(Symbol.dot)) {
        final field = _tokenizer.takeIdent()?.value;
        if (field == null) {
          _tokenizer.errors.add(UnexpectedToken(_tokenizer.current, "field"));
          return InvalidExpression(ret.span);
        } else {
          ret = FieldAccessExpression(spanToEnd(ret), ret, field);
        }
      } else if (!stopAtBrace && _tokenizer.takeIfSymbol(Symbol.leftBrace)) {
        final selections = <(int, int?)>[];
        _tokenizer.commaSeparateUntil(Symbol.rightBrace, () {
          final start = _tokenizer.takeNumber();
          if (start == null) {
            return;
          }
          int? end;
          if (_tokenizer.takeIfSymbol(Symbol.colon)) {
            end = _tokenizer.takeNumber();
          }
          selections.add((start, end));
        });
        ret = SelectExpression(spanToEnd(ret), ret, selections);
      } else {
        break;
      }
    }

    // Casts

    if (_tokenizer.takeIfKeyword("as")) {
      final type = _parseTypeExpression();
      if (type != null) {
        ret = CastExpression(spanToEnd(ret), ret, type);
      }
    }

    return ret;
  }

  // Recursively parse a type expression
  TypeExpression? _parseTypeExpression() {
    var isArray = false;
    if (_tokenizer.takeIfSymbol(Symbol.leftBracket)) {
      isArray = true;
    }

    final name = _tokenizer.takeIdent();
    if (name == null) {
      return null;
    }

    Expression? width;
    if (_tokenizer.takeIfSymbol(Symbol.leftBrace)) {
      width = _parseExpression();
      _tokenizer.requireSymbol(Symbol.rightBrace);
    }

    final children = <TypeExpression>[];
    if (_tokenizer.takeIfOperator(Operator.lessThan)) {
      do {
        final exp = _parseTypeExpression();
        if (exp != null) {
          children.add(exp);
        }
      } while (_tokenizer.takeIfSymbol(Symbol.comma));

      _tokenizer.requireOperator(Operator.greaterThan);
    }

    Expression? arrayLength;
    if (isArray) {
      _tokenizer.requireSymbol(Symbol.semicolon);
      arrayLength = _parseExpression();
      _tokenizer.requireSymbol(Symbol.rightBracket);
    }

    return TypeExpression(
        spanToEnd(name), name.value, width, children, arrayLength);
  }
}

sealed class SyntaxNode {
  FileSpan span;

  SyntaxNode(this.span);
}

sealed class Expression extends SyntaxNode {
  Expression(FileSpan span) : super(span);
}

class BlockExpression extends Expression {
  final List<Statement> statements;
  Expression? returnExpression;

  BlockExpression(FileSpan span, this.statements, this.returnExpression)
      : super(span);

  @override
  String toString() => "{\n${[
        ...statements,
        returnExpression
      ].join("\n").split("\n").map((e) => "  $e").join("\n")}\n}";
}

class IdentifierExpression extends Expression {
  final String value;

  IdentifierExpression(IdentifierToken token)
      : value = token.value,
        super(token.span);

  @override
  String toString() => value;
}

class OperatorExpression extends Expression {
  final Operator operator;

  final Expression left;

  final Expression right;

  OperatorExpression(FileSpan span, this.operator, this.left, this.right)
      : super(span);

  @override
  String toString() => "($left $operator $right)";
}

class UnaryOperatorExpression extends Expression {
  final Operator operator;

  final Expression exp;

  UnaryOperatorExpression(FileSpan span, this.operator, this.exp) : super(span);

  @override
  String toString() => "$operator$exp";
}

class NumberExpression extends Expression {
  final int value;
  final int? width;

  NumberExpression(FileSpan span, this.value, this.width) : super(span);

  @override
  String toString() => value.toString();
}

class BitStringExpression extends Expression {
  final String value;

  BitStringExpression(FileSpan span, this.value) : super(span);

  @override
  String toString() => "\"$value\"";
}

class AssignmentExpression extends Expression {
  final Expression target;

  final Expression value;

  AssignmentExpression(FileSpan span, this.target, this.value) : super(span);

  @override
  String toString() => "$target = $value";
}

class IfExpression extends Expression {
  final Expression condition;
  final Expression trueBranch;
  final Expression? falseBranch;

  IfExpression(FileSpan span, this.condition, this.trueBranch, this.falseBranch)
      : super(span);

  @override
  String toString() => "if ($condition) $trueBranch else $falseBranch";
}

class TernaryExpression extends Expression {
  final Expression condition;
  final Expression trueValue;
  final Expression falseValue;

  TernaryExpression(
      FileSpan span, this.condition, this.trueValue, this.falseValue)
      : super(span);

  @override
  String toString() => "($condition ? $trueValue : $falseValue)";
}

class SelectExpression extends Expression {
  final Expression value;

  final List<(int, int?)> selections;

  SelectExpression(FileSpan span, this.value, this.selections) : super(span);

  @override
  String toString() {
    var selectionsString = selections
        .map((e) => "${e.$1}${e.$2 != null ? ":${e.$2}" : ""}")
        .join(", ");
    return "select ($value) $selectionsString";
  }
}

class IndexExpression extends Expression {
  final Expression base;

  final Expression index;

  IndexExpression(FileSpan span, this.base, this.index) : super(span);

  @override
  String toString() => "$base[$index]";
}

class FieldAccessExpression extends Expression {
  final Expression base;

  final String field;

  FieldAccessExpression(FileSpan span, this.base, this.field) : super(span);

  @override
  String toString() => "$base.$field";
}

class CastExpression extends Expression {
  final Expression exp;

  final TypeExpression type;

  CastExpression(FileSpan span, this.exp, this.type) : super(span);

  @override
  String toString() => "$exp as $type";
}

class CaseExpression extends Expression {
  final Expression exp;

  final List<(Expression, Expression)> cases;

  CaseExpression(FileSpan span, this.exp, this.cases) : super(span);

  @override
  String toString() {
    var casesString = cases
        .map((e) => "${e.$1} => ${e.$2}")
        .join(",\n")
        .split("\n")
        .map((e) => "  $e")
        .join("\n");
    return "case $exp {\n$casesString\n}";
  }
}

class InvalidExpression extends Expression {
  InvalidExpression(FileSpan span) : super(span);

  @override
  String toString() => "invalid";
}

sealed class Statement extends SyntaxNode {
  Statement(FileSpan span) : super(span);
}

class ExpressionStatement extends Statement {
  final Expression expression;

  ExpressionStatement(FileSpan span, this.expression) : super(span);

  @override
  String toString() => "$expression;";
}

enum VarClass { input, output, logic }

class LogicDeclarationStatement extends Statement {
  final String name;

  final VarClass varClass;
  final TypeExpression type;
  final Expression? value;

  LogicDeclarationStatement(
      FileSpan span, this.name, this.value, this.varClass, this.type)
      : super(span);

  @override
  String toString() =>
      "${varClass.name} $name: $type${value != null ? " = $value" : ""};";
}

class InterfaceInstantiationStatement extends Statement {
  final String name;
  final TypeExpression type;
  final bool isConsumer; // Defaults to provider

  InterfaceInstantiationStatement(
      FileSpan span, this.name, this.type, this.isConsumer)
      : super(span);

  @override
  String toString() => "${isConsumer ? "consumes" : "provides"} $name: $type;";
}

class InterfaceConnectStatement extends Statement {
  final Expression src;
  final Expression dst;

  InterfaceConnectStatement(FileSpan span, this.src, this.dst) : super(span);

  @override
  String toString() => "connect $src, $dst;";
}

class ModuleInstantiationStatement extends Statement {
  final String name;

  final String moduleName;

  final List<(String?, Expression)> parameters;

  final BlockExpression? assignments;

  ModuleInstantiationStatement(FileSpan span, this.name, this.moduleName,
      this.parameters, this.assignments)
      : super(span);

  @override
  String toString() {
    var paramsString = parameters
        .map((e) => "${e.$1 != null ? "${e.$1}: " : ""}${e.$2}")
        .join(", ");
    return "mod $name = $moduleName($paramsString) ${assignments ?? ""};";
  }
}

enum LogicType { staticAssign, comb, sequential }

class LogicStatement extends Statement {
  final LogicType type;

  // A sequential block must have a clock
  final IdentifierExpression? clock;

  final Expression exp;

  LogicStatement(FileSpan span, this.type, this.exp, {this.clock})
      : super(span);

  @override
  String toString() => "${type.name}${clock != null ? " on $clock" : ""} $exp;";
}

class TypeExpression extends SyntaxNode {
  final String name;
  final Expression? width;
  final Expression? arrayLength;

  final List<TypeExpression> children;

  TypeExpression(
      FileSpan span, this.name, this.width, this.children, this.arrayLength)
      : super(span);

  @override
  String toString() {
    return "$name${width != null ? "{$width}" : ""}<${children.join(", ")}>";
  }
}
