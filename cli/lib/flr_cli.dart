import 'dart:io';

import 'package:args/args.dart';
import 'package:flr/flr.dart';
import 'package:flr_parser/flr_parser.dart';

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
    var parser = Parser(contents, file.uri);

    var module = parser.parse()[0];

    var verilog = await dummyInstantiation(module);
    print(verilog);
  }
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
