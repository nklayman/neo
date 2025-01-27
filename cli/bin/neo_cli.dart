import 'package:args/args.dart';
import 'package:neo_cli/neo_cli.dart' as neo_cli;

void main(List<String> arguments) {
  var parser = ArgParser();
  parser.addFlag("lsp");
  var args = parser.parse(arguments);

  if (args["lsp"]) {
    neo_cli.lsp();
  } else {
    print("Neo CLI v0.01");
    neo_cli.compile(args);
  }
}
