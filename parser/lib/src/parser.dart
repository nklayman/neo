import 'package:neo_parser/neo_parser.dart';
import 'package:neo_parser/src/precedence.dart';
import 'package:neo_parser/src/tokenizer.dart';
import 'package:source_span/source_span.dart';

(List<ParseError>, ParsedFile) parseFile(String input, Object filename) {
  final parser = Parser._(input, filename);

  final file = parser.parse();

  return (parser.errors, file);
}

class Parser {
  final Tokenizer _tokenizer;

  final _imports = <ParsedImportStatement>[];
  final _declarations = <String, TopLevelNode>{};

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

  static const _topLevelKeywords = {
    "module",
    "pub",
    "import",
    "enum",
    "struct",
    "union",
    "interface",
  };

  bool _isAtTopLevelStart() {
    final cur = _tokenizer.current;
    return cur is EndOfFile ||
        (cur is SymbolToken && cur.symbol == Symbol.at) ||
        (cur is KeywordToken && _topLevelKeywords.contains(cur.keyword));
  }

  ({bool isTop, bool isPublic}) _parseTopLevelModifiers() {
    var isTop = false;
    var isPublic = false;

    // Accept `@top` and `pub` in either order before a top-level item.
    while (true) {
      if (_tokenizer.takeIfSymbol(Symbol.at)) {
        final atSpan = _tokenizer.prevSpan;
        final annotationName = _tokenizer.takeIfIdent();
        if (annotationName == null) {
          _tokenizer.errors
              .add(UnexpectedToken(_tokenizer.current, "annotation name"));
          if (!_isAtTopLevelStart()) {
            _tokenizer.moveNext();
          }
        } else if (annotationName.value == "top") {
          if (isTop) {
            _tokenizer.errors.add(DuplicateModifier(
                "@top", atSpan.expand(annotationName.span)));
          }
          isTop = true;
        } else {
          _tokenizer.errors.add(
              UnknownAnnotation(annotationName.value, annotationName.span));
        }
      } else if (_tokenizer.takeIfKeyword("pub")) {
        if (isPublic) {
          _tokenizer.errors.add(DuplicateModifier("pub", _tokenizer.prevSpan));
        }
        isPublic = true;
      } else {
        break;
      }
    }

    return (isTop: isTop, isPublic: isPublic);
  }

  ParsedFile parse() {
    while (_tokenizer.current is! EndOfFile) {
      final itemStart = _tokenizer.current.span;
      final (:isTop, :isPublic) = _parseTopLevelModifiers();

      if (!isTop && _tokenizer.peekKeyword() == "import") {
        final imp = _parseImport(isPublic: isPublic, startSpan: itemStart);
        if (imp != null) {
          _imports.add(imp);
        }
        continue;
      }

      final TopLevelNode? entry;
      if (isTop) {
        entry = _parseModule(
            isTop: true, isPublic: isPublic, startSpan: itemStart);
      } else {
        entry = switch (_tokenizer.peekKeyword()) {
          "enum" => _parseEnum(isPublic: isPublic, startSpan: itemStart),
          "union" => _parseUnion(isPublic: isPublic, startSpan: itemStart),
          "struct" => _parseStruct(isPublic: isPublic, startSpan: itemStart),
          "interface" =>
            _parseInterface(isPublic: isPublic, startSpan: itemStart),
          _ => _parseModule(
              isTop: false, isPublic: isPublic, startSpan: itemStart),
        };
      }

      if (entry != null) {
        if (_declarations.containsKey(entry.name)) {
          _tokenizer.errors.add(DuplicateName(entry.name, entry.span));
        } else {
          _declarations[entry.name] = entry;
        }
      }
    }

    _tokenizer.takeEnd();

    return ParsedFile(_imports, _declarations);
  }

  ParsedImportItem _parseImportItem(IdentifierExpression symbol) {
    // Program can give a different name to alias the import under
    var alias = symbol;
    if (_tokenizer.takeIfKeyword("as")) {
      final aliasToken = _tokenizer.takeIdent();
      if (aliasToken != null) {
        alias = IdentifierExpression(aliasToken);
      }
    }
    return ParsedImportItem(symbol, alias);
  }

  // TODO: Should all of these be moved to their respective classes?
  ParsedImportStatement? _parseImport(
      {bool isPublic = false, FileSpan? startSpan}) {
    final start = startSpan ?? _tokenizer.current.span;
    if (!_tokenizer.takeIfKeyword("import")) {
      return null;
    }

    final firstSegment = _tokenizer.takeIdent();
    if (firstSegment == null) {
      _recoverImport();
      return null;
    }

    final segments = <IdentifierExpression>[IdentifierExpression(firstSegment)];
    final imports = <ParsedImportItem>[];
    var parsedGroup = false;
    FileSpan? groupSpan;

    while (_tokenizer.takeIfSymbol(Symbol.doubleColon)) {
      if (_tokenizer.takeIfSymbol(Symbol.leftBrace)) {
        final braceStart = _tokenizer.prevSpan;
        parsedGroup = true;
        _tokenizer.commaSeparateUntil(Symbol.rightBrace, () {
          final importToken = _tokenizer.takeIdent();
          if (importToken == null) {
            return;
          }
          imports.add(_parseImportItem(IdentifierExpression(importToken)));
        });
        groupSpan = spanToEnd(braceStart);
        break;
      } else {
        final nextSegment = _tokenizer.takeIdent();
        if (nextSegment == null) {
          _recoverImport();
          return null;
        }
        segments.add(IdentifierExpression(nextSegment));
      }
    }

    if (!parsedGroup) {
      if (segments.length < 2) {
        _tokenizer.errors.add(UnexpectedToken(_tokenizer.current, "::"));
        _recoverImport();
        return null;
      }
      imports.add(_parseImportItem(segments.removeLast()));
    }

    if (!_tokenizer.requireSymbol(Symbol.semicolon)) {
      _recoverImport();
    }

    if (parsedGroup && imports.isEmpty) {
      _tokenizer.errors.add(EmptyImportGroup(groupSpan ?? spanToEnd(start)));
      return null;
    }

    final pathSpan = segments.first.span.expand(segments.last.span);

    return ParsedImportStatement(segments, pathSpan, imports, spanToEnd(start),
        isPublic: isPublic, isGroup: parsedGroup);
  }

  void _recoverImport() {
    while (!_isAtTopLevelStart()) {
      if (_tokenizer.takeIfSymbol(Symbol.semicolon)) {
        break;
      }
      _tokenizer.moveNext();
    }
  }

  ParsedEnum? _parseEnum({bool isPublic = false, FileSpan? startSpan}) {
    final start = startSpan ?? _tokenizer.current.span;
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

    return ParsedEnum(name, spanToEnd(start), entries, isPublic: isPublic);
  }

  ParsedUnion? _parseUnion({bool isPublic = false, FileSpan? startSpan}) {
    final start = startSpan ?? _tokenizer.current.span;
    if (!_tokenizer.takeIfKeyword("union")) {
      return null;
    }

    final name = _tokenizer.takeIdent()?.value;
    if (name == null) {
      return null;
    }

    final parameters = _parseParameters();

    final entries = <(String, Expression?)>[];
    _tokenizer.requireSymbol(Symbol.leftBrace);
    _tokenizer.commaSeparateUntil(Symbol.rightBrace, () {
      final valueName = _tokenizer.takeIdent()?.value;
      if (valueName == null) {
        return;
      }
      if (_tokenizer.takeIfSymbol(Symbol.leftParenthesis)) {
        final data = _parseExpression();
        _tokenizer.requireSymbol(Symbol.rightParenthesis);
        entries.add((valueName, data));
      } else {
        entries.add((valueName, null));
      }
    });

    return ParsedUnion(name, spanToEnd(start), parameters, entries,
        isPublic: isPublic);
  }

  ParsedStruct? _parseStruct({bool isPublic = false, FileSpan? startSpan}) {
    final start = startSpan ?? _tokenizer.current.span;
    if (!_tokenizer.takeIfKeyword("struct")) {
      return null;
    }

    final name = _tokenizer.takeIdent()?.value;
    if (name == null) {
      return null;
    }

    final parameters = _parseParameters();

    final fields = <String, Expression>{};
    final getters = <String, ({Expression type, Expression getter})>{};
    _tokenizer.requireSymbol(Symbol.leftBrace);
    _tokenizer.commaSeparateUntil(Symbol.rightBrace, () {
      if (_tokenizer.takeIfKeyword('get')) {
        final getterName = _tokenizer.takeIdent()?.value;
        final Expression type;
        if (_tokenizer.takeIfSymbol(Symbol.colon)) {
          type = _parseExpression();
        } else {
          type = defaultType();
        }
        _tokenizer.requireSymbol(Symbol.fatArrow);
        final getter = _parseExpression();
        if (getterName != null) {
          getters[getterName] = (type: type, getter: getter);
        }
        return;
      }

      final fieldName = _tokenizer.takeIdent()?.value;
      if (fieldName == null) {
        // TODO: take till terminator?
        return;
      }
      final Expression fieldType;
      if (_tokenizer.takeIfSymbol(Symbol.colon)) {
        fieldType = _parseExpression();
      } else {
        fieldType = defaultType();
      }
      fields[fieldName] = fieldType;
    });

    return ParsedStruct(name, spanToEnd(start), parameters, fields, getters,
        isPublic: isPublic);
  }

  ParsedInterface? _parseInterface(
      {bool isPublic = false, FileSpan? startSpan}) {
    final start = startSpan ?? _tokenizer.current.span;
    if (!_tokenizer.takeIfKeyword("interface")) {
      return null;
    }

    final name = _tokenizer.takeIdent()?.value;
    if (name == null) {
      return null;
    }

    final parameters = _parseParameters();

    final fields = <ParsedInterfaceField>[];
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
        final timing = _parseTimingExpression();
        final Expression fieldType;
        if (_tokenizer.takeIfSymbol(Symbol.colon)) {
          fieldType = _parseExpression();
        } else {
          fieldType = defaultType();
        }
        fields.add(ParsedInterfaceField(
            spanToEnd(start), fieldName.value, timing, isOut, fieldType));
      });

      return ParsedInterface(name, spanToEnd(start), parameters, fields,
          isPublic: isPublic);
    }

    return null;
  }

  TimingExpression _parseTimingExpression() {
    final start = _tokenizer.current.span;
    if (_tokenizer.takeIfSymbol(Symbol.leftParenthesis)) {
      if (_tokenizer.takeIfOperator(Operator.multiply)) {
        _tokenizer.requireSymbol(Symbol.rightParenthesis);
        return DynamicTimingExpression(spanToEnd(start));
      } else {
        final timing = _parseExpression();
        _tokenizer.requireSymbol(Symbol.rightParenthesis);
        return SingleCycleTimingExpression(spanToEnd(start), timing);
      }
    } else {
      // TODO: Should constant timing be (_) instead of nothing?
      return ConstantTimingExpression(spanToEnd(start));
    }
  }

  ParsedModule? _parseModule(
      {bool isTop = false, bool isPublic = false, FileSpan? startSpan}) {
    final start = startSpan ?? _tokenizer.current.span;

    if (!_tokenizer.requireKeyword("module")) {
      // Clean out tokens until the next top-level item or EOF
      while (!_isAtTopLevelStart()) {
        _tokenizer.moveNext();
      }
      return null;
    }

    final name = _tokenizer.takeIdent()?.value;

    final parameters = _parseParameters();

    // Parse the IO block
    final io = <ModuleIO?>[];
    if (_tokenizer.requireSymbol(Symbol.leftBrace)) {
      _tokenizer.commaSeparateUntil(
          Symbol.rightBrace, () => io.add(_parseIoDeclaration()));
    } else {
      return null;
    }

    final exp = _parseExpression();
    if (exp is BlockExpression) {
      if (exp.returnExpression != null) {
        _tokenizer.errors
            .add(TrailingExpressionInModuleBody(exp.returnExpression!.span));
      }
      if (name != null) {
        return ParsedModule(name, spanToEnd(start), parameters,
            io.nonNulls.toList(), isTop, exp.statements,
            isPublic: isPublic);
      }
    } else {
      _tokenizer.errors.add(MissingModuleBody(exp.span));
    }
    return null;
  }

  ModuleIO? _parseIoDeclaration() {
    final ioStart = _tokenizer.current.span;
    final keyword = _tokenizer.peekKeyword();
    if (keyword == "input" || keyword == "output") {
      _tokenizer.moveNext();
      final isInput = keyword == "input";
      final name = _tokenizer.takeIdent()?.value;
      if (name == null) {
        return null;
      }
      final timing = _parseTimingExpression();
      final Expression type;
      if (_tokenizer.takeIfSymbol(Symbol.colon)) {
        type = _parseExpression();
      } else {
        type = defaultType();
      }
      return LogicIO(spanToEnd(ioStart), timing, name, type, isInput);
    } else if (keyword == "consumes" || keyword == "provides") {
      _tokenizer.moveNext();
      final isConsumer = keyword == "consumes";
      final name = _tokenizer.takeIdent()?.value;
      if (name == null) {
        return null;
      }
      _tokenizer.requireSymbol(Symbol.colon);
      final type = _parseExpression();
      return InterfaceIO(spanToEnd(ioStart), name, type, isConsumer);
    } else {
      _tokenizer.errors
          .add(UnexpectedToken(_tokenizer.current, "IO declaration"));
      _tokenizer.moveNext();
      return null;
    }
  }

  Statement? _parseStatement() {
    // Check for declarations and assignments
    final keyword = _tokenizer.peekKeyword();
    final startSpan = _tokenizer.current.span;
    // TODO: this should probably clear out some tokens when it goes wrong
    switch (keyword) {
      case null:
        break;
      case "logic":
        _tokenizer.moveNext();
        final name = _tokenizer.takeIdent()?.value;
        if (name == null) {
          return null;
        }

        final timing = _parseTimingExpression();

        final Expression type;
        if (_tokenizer.takeIfSymbol(Symbol.colon)) {
          type = _parseExpression(stopAtAssign: true);
        } else {
          type = defaultType();
        }

        Expression? value;
        if (_tokenizer.takeIfOperator(Operator.assign)) {
          value = _parseExpression();
        }

        _tokenizer.requireSymbol(Symbol.semicolon);
        return LogicDeclarationStatement(
            spanToEnd(startSpan), timing, name, value, type);
      case "assign" || "comb" || "seq":
        _tokenizer.moveNext();

        IdentifierExpression? clk;
        if (keyword == "seq") {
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
          "assign" => LogicType.assign,
          "comb" => LogicType.comb,
          "seq" => LogicType.seq,
          _ => throw "unreachable"
        };
        return LogicStatement(spanToEnd(startSpan), type, exp, clock: clk);
      case "mod":
        _tokenizer.moveNext();
        final name = _tokenizer.takeIdent()?.value;
        if (name == null) {
          _tokenizer.takeUntil([Symbol.semicolon, Symbol.rightBrace]);
          return null;
        }
        final timing = _parseTimingExpression();
        _tokenizer.requireOperator(Operator.assign);

        // The module instantiation will get parsed as a function call
        final instantiationExpression = _parseExpression();

        // Not implemented in compiler yet
        BlockExpression? assignments;
        if (_tokenizer.current is SymbolToken &&
            (_tokenizer.current as SymbolToken).symbol == Symbol.leftBrace) {
          assignments = _parseExpression() as BlockExpression;
        }
        _tokenizer.requireSymbol(Symbol.semicolon);
        return ModuleInstantiationStatement(spanToEnd(startSpan), name, timing,
            instantiationExpression, assignments);
      case "let":
        _tokenizer.moveNext();
        final name = _tokenizer.takeIdent();
        if (name == null) {
          return null;
        }
        Expression? value;
        if (_tokenizer.requireOperator(Operator.assign)) {
          value = _parseExpression();
        }
        _tokenizer.requireSymbol(Symbol.semicolon);
        if (value == null) {
          return null;
        }
        return LetStatement(
            spanToEnd(startSpan), IdentifierExpression(name), value);
    }

    return null;
  }

  ParameterBlock _parseParameters() {
    // TODO: named, optional parameters like dart has for functions
    final parameters = <ParameterDeclaration>[];
    final start = _tokenizer.current.span;

    if (_tokenizer.takeIfSymbol(Symbol.leftParenthesis)) {
      _tokenizer.commaSeparateUntil(Symbol.rightParenthesis, () {
        final param = _tokenizer.takeIdent();

        if (param != null) {
          if (_tokenizer.takeIfSymbol(Symbol.colon)) {
            final paramType = _tokenizer.takeIdent();
            if (paramType != null) {
              parameters.add(ParameterDeclaration(
                  spanToEnd(param.span),
                  IdentifierExpression(param),
                  IdentifierExpression(paramType)));
            }
          } else {
            _tokenizer.errors.add(MissingTypeParameter(param.span));
          }
        }
      });
    }

    final invariants = <InvariantDeclaration>[];

    if (_tokenizer.takeIfKeyword("where")) {
      _tokenizer.commaSeparateUntil(Symbol.leftBrace, () {
        final conditions = <Expression>[];
        final target = _tokenizer.takeIdent();
        if (target == null) {
          return;
        }
        _tokenizer.requireSymbol(Symbol.colon);
        if (_tokenizer.takeIfSymbol(Symbol.leftBracket)) {
          _tokenizer.commaSeparateUntil(Symbol.rightBracket, () {
            final condition = _parseExpression();
            conditions.add(condition);
          });
        } else {
          final condition = _parseExpression(stopAtBrace: true);
          conditions.add(condition);
        }
        invariants.add(InvariantDeclaration(
            spanToEnd(target.span), IdentifierExpression(target), conditions));
      }, takeEnd: false);
    }

    return ParameterBlock(spanToEnd(start), parameters, invariants);
  }

  Expression _parseExpression(
      {bool stopAtBrace = false,
      bool stopAtAssign = false,
      Operator? prevOperator}) {
    var left = _parseInnerExpression(stopAtBrace: stopAtBrace);

    while (_tokenizer.current is OperatorToken) {
      final operator = (_tokenizer.current as OperatorToken).operator;

      if (stopAtAssign && operator == Operator.assign) {
        // This is used when parsing the type expression for a logic value
        // We want to stop at the first assignment operator so the assign is
        // parsed as part of the statement
        break;
      }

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
      // TODO: these spans may be off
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
      if (_tokenizer.isAfterParenthesis(Symbol.fatArrow)) {
        // Function definition
        final parameters = <String>[];
        _tokenizer.commaSeparateUntil(Symbol.rightParenthesis, () {
          final param = _tokenizer.takeIdent();
          if (param != null) {
            parameters.add(param.value);
          }
        });
        _tokenizer.requireSymbol(Symbol.fatArrow);
        final body = _parseExpression();
        ret = FunctionExpression(spanToEnd(body), parameters, body);
      } else {
        final exp = _parseExpression();
        if (_tokenizer.takeIfSymbol(Symbol.comma)) {
          // Tuple
          final values = <Expression>[exp];
          _tokenizer.commaSeparateUntil(Symbol.rightParenthesis, () {
            values.add(_parseExpression());
          });
          ret = TupleExpression(spanToEnd(exp), values);
        } else {
          _tokenizer.requireSymbol(Symbol.rightParenthesis);
          ret = exp;
        }
      }
    } else if (_tokenizer.takeIfSymbol(Symbol.hash)) {
      final start = _tokenizer.current.span;
      final assignments = <Expression>[];
      if (_tokenizer.takeIfSymbol(Symbol.leftBracket)) {
        _tokenizer.commaSeparateUntil(Symbol.rightBracket, () {
          assignments.add(_parseExpression());
        });
      }
      _tokenizer.requireSymbol(Symbol.leftParenthesis);
      final args = <ModuleIO>[];
      _tokenizer.commaSeparateUntil(Symbol.rightParenthesis, () {
        final decl = _parseIoDeclaration();
        if (decl != null) {
          args.add(decl);
        }
      });
      final ModuleIO? returnType;
      if (_tokenizer.takeIfSymbol(Symbol.arrow)) {
        returnType = _parseIoDeclaration();
      } else {
        returnType = null;
      }
      _tokenizer.requireSymbol(Symbol.fatArrow);
      final body = _parseExpression();
      return LogicFunctionExpression(
          spanToEnd(start), assignments, args, returnType, body);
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
          Expression? width;
          // TODO: width specification should be supported on non-immediate values
          // note that there may be parsing conflicts with logic function calls
          if (_tokenizer.takeIfSymbol(Symbol.hash)) {
            width = _parseInnerExpression();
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
          } else if (token.keyword == "match") {
            final exp = _parseExpression(stopAtBrace: true);
            _tokenizer.requireSymbol(Symbol.leftBrace);
            final cases =
                <(IdentifierExpression, IdentifierExpression?, Expression)>[];
            _tokenizer.commaSeparateUntil(Symbol.rightBrace, () {
              var variant = _tokenizer.takeIdent();
              IdentifierExpression? dataName;
              if (_tokenizer.takeIfSymbol(Symbol.leftParenthesis)) {
                final dataIdent = _tokenizer.takeIdent();
                if (dataIdent != null) {
                  dataName = IdentifierExpression(dataIdent);
                }
                _tokenizer.requireSymbol(Symbol.rightParenthesis);
              }
              _tokenizer.requireSymbol(Symbol.fatArrow);
              final caseExp = _parseExpression();
              if (variant != null) {
                cases.add((IdentifierExpression(variant), dataName, caseExp));
              }
            });
            ret = MatchExpression(spanToEnd(token), exp, cases);
          } else {
            continue invalid;
          }
        case SymbolToken():
          if (token.symbol == Symbol.dot) {
            // Field access with no base indicates inferred base
            ret = _parseFieldAccess(null);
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
        ret = _parseFieldAccess(ret);
      } else if (_tokenizer.takeIfSymbol(Symbol.leftParenthesis)) {
        final args = <Expression>[];
        _tokenizer.commaSeparateUntil(Symbol.rightParenthesis, () {
          final arg = _parseExpression();
          args.add(arg);
        });
        ret = FunctionCallExpression(spanToEnd(ret), ret, args);
      } else if (_tokenizer.takeIfSymbol(Symbol.hash)) {
        _tokenizer.requireSymbol(Symbol.leftParenthesis);
        final args = <Expression>[];
        _tokenizer.commaSeparateUntil(Symbol.rightParenthesis, () {
          final arg = _parseExpression();
          args.add(arg);
        });
        ret = LogicFunctionCallExpression(spanToEnd(ret), ret, args);
      } else if (!stopAtBrace && _tokenizer.takeIfSymbol(Symbol.leftBrace)) {
        final selections = <(Expression, Expression?)>[];
        _tokenizer.commaSeparateUntil(Symbol.rightBrace, () {
          final start = _parseExpression();
          Expression? end;
          if (_tokenizer.takeIfSymbol(Symbol.colon)) {
            end = _parseExpression();
          }
          selections.add((start, end));
        });
        ret = SelectExpression(spanToEnd(ret), ret, selections);
      } else {
        break;
      }
    }

    return ret;
  }

  Expression _parseFieldAccess(Expression? base) {
    final startSpan = base != null ? base.span : _tokenizer.current.span;
    if (_tokenizer.takeIfSymbol(Symbol.leftBrace)) {
      // Struct instantiation expression
      final fields = <(IdentifierExpression, Expression?)>[];
      _tokenizer.commaSeparateUntil(Symbol.rightBrace, () {
        final field = _tokenizer.takeIdent();
        if (field != null) {
          Expression? value;
          if (_tokenizer.takeIfSymbol(Symbol.colon)) {
            value = _parseExpression();
          }
          fields.add((IdentifierExpression(field), value));
        }
      });
      return StructInstantiationExpression(spanToEnd(startSpan), base, fields);
    } else {
      // Numbers can be field accesses in the case of tuples
      String? field = _tokenizer.takeIfNumber()?.toString();
      field ??= _tokenizer.takeIdent()?.value;
      if (field == null) {
        _tokenizer.errors.add(UnexpectedToken(_tokenizer.current, "field"));
        return InvalidExpression(spanToEnd(startSpan));
      } else {
        return FieldAccessExpression(spanToEnd(startSpan), base, field);
      }
    }
  }

  // TODO: no reason for this to exist? just use null
  Expression defaultType() {
    final span = _tokenizer.prevSpan.end.pointSpan();
    return FunctionCallExpression(
        span,
        IdentifierExpression(IdentifierToken(span, "Bits")),
        [NumberExpression(span, 1, null)]);
  }
}

class SyntaxNode {
  FileSpan span;

  SyntaxNode(this.span);
}

sealed class ModuleIO extends SyntaxNode {
  final String name;

  ModuleIO(super.span, this.name);
}

class LogicIO extends ModuleIO {
  final TimingExpression timing;
  final Expression type;
  final bool isInput;

  LogicIO(super.span, this.timing, super.name, this.type, this.isInput);

  @override
  String toString() => "${isInput ? "input" : "output"} $name: $type;";
}

class InterfaceIO extends ModuleIO {
  final Expression type;
  final bool isConsumer;

  InterfaceIO(super.span, super.name, this.type, this.isConsumer);

  @override
  String toString() => "${isConsumer ? "consumes" : "provides"} $name: $type;";
}

sealed class Expression extends SyntaxNode {
  Expression(super.span);
}

class BlockExpression extends Expression {
  final List<Statement> statements;
  Expression? returnExpression;

  BlockExpression(super.span, this.statements, this.returnExpression);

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

  OperatorExpression(super.span, this.operator, this.left, this.right);

  @override
  String toString() => "($left ${operatorSymbols[operator]} $right)";
}

class UnaryOperatorExpression extends Expression {
  final Operator operator;

  final Expression exp;

  UnaryOperatorExpression(super.span, this.operator, this.exp);

  @override
  String toString() => "$operator$exp";
}

class NumberExpression extends Expression {
  final int value;
  final Expression? width;

  NumberExpression(super.span, this.value, this.width);

  @override
  String toString() => value.toString();
}

class BitStringExpression extends Expression {
  final String value;

  BitStringExpression(super.span, this.value);

  @override
  String toString() => "\"$value\"";
}

class AssignmentExpression extends Expression {
  final Expression target;

  final Expression value;

  AssignmentExpression(super.span, this.target, this.value);

  @override
  String toString() => "$target = $value";
}

class IfExpression extends Expression {
  final Expression condition;
  final Expression trueBranch;
  final Expression? falseBranch;

  IfExpression(super.span, this.condition, this.trueBranch, this.falseBranch);

  @override
  String toString() => "if ($condition) $trueBranch else $falseBranch";
}

class TernaryExpression extends Expression {
  final Expression condition;
  final Expression trueValue;
  final Expression falseValue;

  TernaryExpression(
      super.span, this.condition, this.trueValue, this.falseValue);

  @override
  String toString() => "($condition ? $trueValue : $falseValue)";
}

class SelectExpression extends Expression {
  final Expression value;

  final List<(Expression, Expression?)> selections;

  SelectExpression(super.span, this.value, this.selections);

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

  IndexExpression(super.span, this.base, this.index);

  @override
  String toString() => "$base[$index]";
}

class FieldAccessExpression extends Expression {
  final Expression? base;

  final String field;

  FieldAccessExpression(super.span, this.base, this.field);

  @override
  String toString() => "$base.$field";
}

class StructInstantiationExpression extends Expression {
  final Expression? struct;
  final List<(IdentifierExpression, Expression?)> fields;

  StructInstantiationExpression(super.span, this.struct, this.fields);
}

class FunctionCallExpression extends Expression {
  final Expression fn;
  final List<Expression> args;

  FunctionCallExpression(super.span, this.fn, this.args);

  @override
  String toString() => "$fn(${args.join(", ")})";
}

class LogicFunctionCallExpression extends Expression {
  final Expression fn;
  final List<Expression> args;

  LogicFunctionCallExpression(super.span, this.fn, this.args);

  @override
  String toString() => "$fn#(${args.join(", ")})";
}

class FunctionExpression extends Expression {
  final List<String> parameters;

  final Expression body;

  FunctionExpression(super.span, this.parameters, this.body);

  @override
  String toString() {
    final parametersString = parameters.join(", ");
    return "($parametersString) => $body";
  }
}

class LogicFunctionExpression extends Expression {
  final List<Expression> assignments;
  final List<ModuleIO> args;
  final ModuleIO? returnType;
  final Expression body;

  LogicFunctionExpression(
      super.span, this.assignments, this.args, this.returnType, this.body);

  @override
  String toString() =>
      "#(${args.map((e) => e.toString()).join(", ")}) ${returnType == null ? "" : "-> $returnType "}=> $body";
}

class CaseExpression extends Expression {
  final Expression exp;

  final List<(Expression, Expression)> cases;

  CaseExpression(super.span, this.exp, this.cases);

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

class MatchExpression extends Expression {
  final Expression exp;

  final List<(IdentifierExpression, IdentifierExpression?, Expression)> cases;

  MatchExpression(super.span, this.exp, this.cases);

  @override
  String toString() {
    var casesString = cases
        .map((e) => "${e.$1}${e.$2 != null ? "(${e.$2})" : ""} => ${e.$3}")
        .join(",\n")
        .split("\n")
        .map((e) => "  $e")
        .join("\n");
    return "match $exp {\n$casesString\n}";
  }
}

class TupleExpression extends Expression {
  final List<Expression> values;

  TupleExpression(super.span, this.values);

  @override
  String toString() => "(${values.join(", ")})";
}

// It extends SyntaxNode instead of Expression because it is only used in
// certain places, and therefore doesn't need to be matched on when handling
// expressions
sealed class TimingExpression extends SyntaxNode {
  TimingExpression(super.span);
}

class DynamicTimingExpression extends TimingExpression {
  DynamicTimingExpression(super.span);

  @override
  String toString() => "(*)";
}

class SingleCycleTimingExpression extends TimingExpression {
  final Expression timing;

  SingleCycleTimingExpression(super.span, this.timing);

  @override
  String toString() => "($timing)";
}

class ConstantTimingExpression extends TimingExpression {
  ConstantTimingExpression(super.span);

  @override
  String toString() => "(_)";
}

class InvalidExpression extends Expression {
  InvalidExpression(super.span);

  @override
  String toString() => "invalid";
}

sealed class Statement extends SyntaxNode {
  Statement(super.span);
}

class ExpressionStatement extends Statement {
  final Expression expression;

  ExpressionStatement(super.span, this.expression);

  @override
  String toString() => "$expression;";
}

class LogicDeclarationStatement extends Statement {
  final String name;

  final TimingExpression timing;
  final Expression type;
  final Expression? value;

  LogicDeclarationStatement(
      super.span, this.timing, this.name, this.value, this.type);

  @override
  String toString() => "logic $name: $type${value != null ? " = $value" : ""};";
}

class LetStatement extends Statement {
  final IdentifierExpression ident;
  final Expression value;

  LetStatement(super.span, this.ident, this.value);
}

class ModuleInstantiationStatement extends Statement {
  final String name;
  final Expression instantiation;
  final TimingExpression timing;
  final BlockExpression? assignments;

  ModuleInstantiationStatement(
      super.span, this.name, this.timing, this.instantiation, this.assignments);

  @override
  String toString() {
    return "mod $name = $instantiation ${assignments ?? ""};";
  }
}

enum LogicType { assign, comb, seq }

class LogicStatement extends Statement {
  final LogicType type;

  // A sequential block may specify a clock, otherwise it will use the module's default clock
  final IdentifierExpression? clock;

  final Expression exp;

  LogicStatement(super.span, this.type, this.exp, {this.clock});

  @override
  String toString() => "${type.name}${clock != null ? " on $clock" : ""} $exp;";
}

class ParameterBlock extends SyntaxNode {
  final List<ParameterDeclaration> parameters;

  final List<InvariantDeclaration> invariants;

  ParameterBlock(super.span, this.parameters, this.invariants);

  @override
  String toString() {
    return "(${parameters.join(", ")})${invariants.isEmpty ? '' : ' where ${invariants.join(", ")}'}";
  }
}

class ParameterDeclaration extends SyntaxNode {
  final IdentifierExpression name;

  final IdentifierExpression type;

  ParameterDeclaration(super.span, this.name, this.type);

  @override
  String toString() => "$name: $type";
}

class InvariantDeclaration extends SyntaxNode {
  final IdentifierExpression target;

  final List<Expression> conditions;

  InvariantDeclaration(super.span, this.target, this.conditions);

  @override
  String toString() => "$target: ${conditions.join(", ")}";
}
