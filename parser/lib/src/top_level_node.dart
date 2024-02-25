import 'package:flr_parser/src/parser.dart';
import 'package:source_span/source_span.dart';

sealed class TopLevelNode {
  final FileSpan span;
  final String name;

  TopLevelNode(this.name, this.span);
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
  final Map<String, TypeExpression> fields;

  ParsedStruct(String name, FileSpan span, this.fields) : super(name, span);

  @override
  String toString() {
    var entries =
        fields.entries.map((e) => "  ${e.key}: ${e.value}").join(",\n");
    return "struct $name {\n$entries\n}";
  }
}

class ParsedModule extends TopLevelNode {
  final Map<String, TypeExpression> parameters;
  final List<Statement> statements;
  final bool isTop;

  ParsedModule(
      String name, FileSpan span, this.isTop, this.parameters, this.statements)
      : super(name, span);

  @override
  String toString() {
    var stringified =
        parameters.entries.map((e) => "${e.key}: ${e.value}").join(", ");
    return "module $name($stringified)";
  }
}
