import 'package:neo_parser/neo_parser.dart';
import 'package:neo_parser/src/parser.dart';
import 'package:source_span/source_span.dart';

class ParsedFile {
  final List<ParsedImportStatement> imports;
  final Map<String, TopLevelNode> declarations;

  ParsedFile(this.imports, this.declarations);
}

sealed class TopLevelNode extends SyntaxNode {
  final String name;
  final bool isPublic;

  TopLevelNode(this.name, super.span, {this.isPublic = false});
}

sealed class ParameterizableType extends TopLevelNode {
  final ParameterBlock parameters;

  ParameterizableType(super.name, super.span, this.parameters,
      {super.isPublic = false});
}

class ParsedImportItem {
  final IdentifierExpression symbol;
  final IdentifierExpression alias;

  ParsedImportItem(this.symbol, this.alias);

  @override
  String toString() =>
      symbol == alias ? symbol.value : '${symbol.value} as ${alias.value}';
}

class ParsedImportStatement extends SyntaxNode {
  final bool isPublic;

  /// Module path segments, e.g. `['alu', 'adder']` or `['super', 'types']`.
  final List<IdentifierExpression> modulePath;

  /// Span covering the full module path (e.g. `alu::adder`).
  final FileSpan pathSpan;

  /// Imported symbol entries in declaration order.
  final List<ParsedImportItem> imports;

  /// Whether the symbols were written as a `{...}` group (even of one item).
  final bool isGroup;

  String get modulePathString => modulePath.map((e) => e.value).join('::');

  ParsedImportStatement(
      this.modulePath, this.pathSpan, this.imports, super.span,
      {this.isPublic = false, bool? isGroup})
      : isGroup = isGroup ?? imports.length != 1;

  @override
  String toString() {
    final items =
        isGroup ? '{${imports.join(', ')}}' : imports.single.toString();
    return "${isPublic ? 'pub ' : ''}import $modulePathString::$items;";
  }
}

class ParsedEnum extends TopLevelNode {
  final Map<String, int> values;

  ParsedEnum(super.name, super.span, this.values, {super.isPublic = false});

  @override
  String toString() {
    var entries = values.entries.map((e) => "${e.key}: ${e.value}").join(",\n");
    return "${isPublic ? 'pub ' : ''}enum $name {\n$entries\n  }";
  }
}

class ParsedStruct extends ParameterizableType {
  final Map<String, Expression> fields;
  final Map<String, ({Expression type, Expression getter})> getters;

  ParsedStruct(
      super.name, super.span, super.parameters, this.fields, this.getters,
      {super.isPublic = false});

  @override
  String toString() {
    var entries =
        fields.entries.map((e) => "  ${e.key}: ${e.value}").join(",\n");
    return "${isPublic ? 'pub ' : ''}struct $name {\n$entries\n}";
  }
}

class ParsedUnion extends ParameterizableType {
  final List<(String, Expression?)> variants;

  ParsedUnion(super.name, super.span, super.parameters, this.variants,
      {super.isPublic = false});

  @override
  String toString() {
    var entries = variants
        .map((e) => "  ${e.$1}${e.$2 != null ? "(${e.$2})" : ""},")
        .join(",\n");
    return "${isPublic ? 'pub ' : ''}union $name {\n$entries\n}";
  }
}

class ParsedInterfaceField extends SyntaxNode {
  final String name;
  final bool isOut;
  final Expression type;
  final TimingExpression timing;

  ParsedInterfaceField(
      super.span, this.name, this.timing, this.isOut, this.type);

  @override
  String toString() => "${isOut ? "output" : "input"} $name$timing: $type";
}

class ParsedInterface extends ParameterizableType {
  final List<ParsedInterfaceField> fields;

  ParsedInterface(super.name, super.span, super.parameters, this.fields,
      {super.isPublic = false});

  @override
  String toString() {
    final entries = fields.join(",\n");
    return "${isPublic ? 'pub ' : ''}interface $name$parameters {\n$entries\n}";
  }
}

class ParsedModule extends TopLevelNode {
  final ParameterBlock parameters;
  final List<ModuleIO> io;
  final List<Statement> statements;
  final bool isTop;

  ParsedModule(super.name, super.span, this.parameters, this.io, this.isTop,
      this.statements,
      {super.isPublic = false});

  @override
  String toString() {
    return "${isPublic ? 'pub ' : ''}module $name$parameters";
  }
}
