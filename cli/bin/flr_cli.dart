import 'package:args/args.dart';
import 'package:flr_cli/flr_cli.dart' as flr_cli;

void main(List<String> arguments) {
  var parser = ArgParser();
  var args = parser.parse(arguments);
  print("FLR CLI v0.01");
  flr_cli.compile(args);
}
