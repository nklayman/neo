import 'dart:io';

import 'package:args/args.dart';
import 'package:neo/neo.dart';
import 'package:neo_cli/lsp.dart';
import 'package:lsp_server/lsp_server.dart';

void compile(ArgResults args) async {
  var files = args.rest;
  if (files.isEmpty) {
    print("No files to process");
    return;
  }
  for (var path in files) {
    Uri uri = Uri.file(path);

    final compiler = NeoCompiler(uri);

    var (parseErrors, instantiationErrors, topModules) = await compiler.run();

    if (parseErrors.isNotEmpty) {
      for (var error in parseErrors) {
        print(error.printable());
      }
    }
    if (instantiationErrors.isNotEmpty) {
      for (var error in instantiationErrors) {
        print(error.printable());
      }
    }
    if (parseErrors.isNotEmpty || instantiationErrors.isNotEmpty) {
      stderr.writeln(
          "Compilation failed due to ${parseErrors.length + instantiationErrors.length} errors");
      exit(1);
    }

    final generatedVerilog = StringBuffer();

    for (final module in topModules) {
      generatedVerilog.writeln(module.rohdMod.generateSynth());
    }

    var outPath = "${path.replaceAll(RegExp(r"\.neo$"), "")}.sv";
    File outFile = File(outPath);
    outFile.writeAsStringSync("$generatedVerilog\n\n");
  }
}

void verify(ArgResults args) async {
  var files = args.rest;
  if (files.isEmpty) {
    print("No files to process");
    return;
  }
  for (var path in files) {
    Uri uri = Uri.file(path);

    final solver = NeoSolver(uri);

    var (parseErrors,) = await solver.run();

    if (parseErrors.isNotEmpty) {
      for (var error in parseErrors) {
        print(error.printable());
      }
    }
    // if (instantiationErrors.isNotEmpty) {
    //   for (var error in instantiationErrors) {
    //     print(error.printable());
    //   }
    // }
    // if (parseErrors.isNotEmpty || instantiationErrors.isNotEmpty) {
    //   stderr.writeln(
    //       "Compilation failed due to ${parseErrors.length + instantiationErrors.length} errors");
    //   exit(1);
    // }

    // final generatedVerilog = StringBuffer();

    // for (final module in topModules) {
    //   generatedVerilog.writeln(module.rohdMod.generateSynth());
    // }

    // var outPath = "${path.replaceAll(RegExp(r"\.neo$"), "")}.sv";
    // File outFile = File(outPath);
    // outFile.writeAsStringSync("$generatedVerilog\n\n");
  }
}

void lsp() async {
  var connection = Connection(stdin, stdout);

  runLsp(connection);
}
