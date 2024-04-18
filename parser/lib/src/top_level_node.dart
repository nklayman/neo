import 'package:flr_parser/src/parser.dart';
import 'package:source_span/source_span.dart';

sealed class TopLevelNode {
  final FileSpan span;
  // TODO: imports don't have names, so it might not make sense for this to be a field on every top level node
  final String name;

  TopLevelNode(this.name, this.span);
}

class ParsedImportStatement extends TopLevelNode {
  final String path;
  final Map<IdentifierExpression, IdentifierExpression> imports;

  ParsedImportStatement(this.path, this.imports, FileSpan span)
      : super("import '$path'", span);

  @override
  String toString() => "import $path";
}

class ParsedEnum extends TopLevelNode {
  final Map<String, int> values;

  ParsedEnum(String name, FileSpan span, this.values) : super(name, span);

  @override
  String toString() {
    var entries = values.entries.map((e) => "${e.key}: ${e.value}").join(",\n");
    return "enum $name {\n$entries\n  }";
  }
}

class ParsedStruct extends TopLevelNode {
  final Map<String, Expression> fields;
  final Map<String, ({Expression type, Expression getter})> getters;

  ParsedStruct(String name, FileSpan span, this.fields, this.getters)
      : super(name, span);

  @override
  String toString() {
    var entries =
        fields.entries.map((e) => "  ${e.key}: ${e.value}").join(",\n");
    return "struct $name {\n$entries\n}";
  }
}

class ParsedUnion extends TopLevelNode {
  final List<(String, Expression?)> variants;

  ParsedUnion(String name, FileSpan span, this.variants) : super(name, span);

  @override
  String toString() {
    var entries = variants
        .map((e) => "  ${e.$1}${e.$2 != null ? "(${e.$2})" : ""},")
        .join(",\n");
    return "union $name {\n$entries\n}";
  }
}

class ParsedInterface extends TopLevelNode {
  final Map<String, ({bool isOut, Expression type})> fields;
  final List<String> genericTypeArgs;

  ParsedInterface(String name, FileSpan span, this.fields, this.genericTypeArgs)
      : super(name, span);

  @override
  String toString() {
    var entries = fields.entries
        .map((e) =>
            "  ${e.value.isOut ? "output" : "input"} ${e.key}: ${e.value.type}")
        .join(",\n");
    return "interface $name {\n$entries\n}";
  }
}

class ParsedModule extends TopLevelNode {
  final List<(String, IdentifierExpression)> parameters;
  final List<Statement> statements;
  final bool isTop;

  ParsedModule(
      String name, FileSpan span, this.isTop, this.parameters, this.statements)
      : super(name, span);

  @override
  String toString() {
    var stringified = parameters.map((e) => "${e.$1}: ${e.$2}").join(", ");
    return "module $name($stringified)";
  }
}
