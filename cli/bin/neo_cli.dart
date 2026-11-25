import 'package:args/args.dart';
import 'package:neo_cli/neo_cli.dart' as neo_cli;

Future<void> main(List<String> arguments) async {
  var parser = ArgParser();
  parser.addFlag("lsp");
  parser.addFlag("symbolic", abbr: "s");
  parser.addOption("root",
      abbr: "r", help: "Source root directory for module imports.");
  var args = parser.parse(arguments);

  if (args["lsp"]) {
    await neo_cli.lsp();
  } else if (args["symbolic"]) {
    print("Neo CLI v0.01");
    await neo_cli.verify(args);
  } else {
    print("Neo CLI v0.01");
    await neo_cli.compile(args);
  }
}
