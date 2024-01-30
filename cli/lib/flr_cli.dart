import 'dart:io';

import 'package:args/args.dart';
import 'package:flr/flr.dart';
import 'package:flr_cli/lsp.dart';
import 'package:flr_parser/flr_parser.dart';
import 'package:lsp_server/lsp_server.dart';

void compile(ArgResults args) async {
  var files = args.rest;
  if (files.isEmpty) {
    print("No files to process");
    return;
  }
  for (var path in files) {
    File file = File(path);
    if (!file.existsSync()) {
      print("File not found: $path");
      return;
    }
    print("Compiling $path");
    var contents = file.readAsStringSync();

    var (errors, modules) = parseFile(contents, file.uri);

    if (errors.isNotEmpty) {
      for (var error in errors) {
        print(error.printable());
      }
      print(
          "Failed to parse file due to ${errors.length} error${errors.length == 1 ? '' : 's'}");
      exit(1);
    }

    final generatedVerilog = StringBuffer();

    for (final module in modules) {
      var verilog = await dummyInstantiation(module);
      generatedVerilog.writeln(verilog);
    }

    var outPath = "${path.replaceAll(RegExp(r"\.flr$"), "")}.sv";
    File outFile = File(outPath);
    outFile.writeAsStringSync("$generatedVerilog\n\n");
  }
}

void lsp() async {
  var connection = Connection(stdin, stdout);

  runLsp(connection);
}

Future<String> dummyInstantiation(ParsedModule parsed) async {
  var (errors, mod) = instantiateModule(parsed, {});
  if (errors != null) {
    for (var error in errors) {
      print(error);
    }
    print(
        "Failed to instantiate module due to ${errors.length} error${errors.length == 1 ? '' : 's'}");
    return "";
  }
  await mod.build();
  return mod.generateSynth();
}
