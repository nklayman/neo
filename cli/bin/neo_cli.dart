import 'package:args/args.dart';
import 'package:neo_cli/neo_cli.dart' as neo_cli;

void main(List<String> arguments) {
  var parser = ArgParser();
  parser.addFlag("lsp");
  parser.addFlag("symbolic", abbr: "s");
  var args = parser.parse(arguments);

  if (args["lsp"]) {
    neo_cli.lsp();
  } else if (args["symbolic"]) {
    print("Neo CLI v0.01");
    neo_cli.verify(args);
  } else {
    print("Neo CLI v0.01");
    neo_cli.compile(args);
  }
}
