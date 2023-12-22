import 'package:flr_parser/src/parser.dart';

class ParsedModule {
  final String name;
  final Map<String, TypeExpression> parameters;
  final List<Statement> statements;

  ParsedModule(this.name, this.parameters, this.statements);

  void addParameter(String name, TypeExpression type) {
    parameters[name] = type;
  }

  @override
  String toString() {
    var stringified =
        parameters.entries.map((e) => "${e.key}: ${e.value}").join(", ");
    return "module $name($stringified)";
  }
}
