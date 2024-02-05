import 'package:flr_parser/src/parser.dart';

class ParsedModule {
  final String name;
  final Map<String, TypeExpression> parameters;
  final List<Statement> statements;
  final bool isTop;

  ParsedModule(this.name, this.isTop, this.parameters, this.statements);

  @override
  String toString() {
    var stringified =
        parameters.entries.map((e) => "${e.key}: ${e.value}").join(", ");
    return "module $name($stringified)";
  }
}
