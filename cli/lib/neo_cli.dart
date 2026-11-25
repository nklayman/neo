import 'dart:io';

import 'package:args/args.dart';
import 'package:lsp_server/lsp_server.dart';
import 'package:neo/neo.dart';
import 'package:neo_cli/lsp.dart';

/// Thrown for invalid CLI input or project configuration; reported to the user
/// as a single message.
class _CliUsageException implements Exception {
  final String message;
  _CliUsageException(this.message);
}

/// One `.neo` file to process, with the source root its imports resolve from.
typedef _InputFile = ({String path, Uri uri, Uri? rootUri});

void _printManifestWarnings(NeoProject project, Set<Uri> alreadyReported) {
  if (!alreadyReported.add(project.manifestUri)) {
    return;
  }
  for (final warning in project.warnings) {
    stderr.writeln('Warning (${project.manifestUri.toFilePath()}): $warning');
  }
}

NeoProject? _findProject(Uri startUri, Set<Uri> reportedManifests) {
  final NeoProject? project;
  try {
    project = findNeoProject(startUri);
  } on NeoManifestException catch (e) {
    throw _CliUsageException(e.message);
  }
  if (project != null) {
    _printManifestWarnings(project, reportedManifests);
  }
  return project;
}

/// Determines which files to process.
///
/// Explicit file arguments win. With none, the `entry` of the `neo.toml`
/// found from the current directory is used, so `neo` "just works" inside a
/// project.
List<_InputFile> _collectInputs(ArgResults args) {
  final rootOption = args["root"] as String?;
  final explicitRoot = rootOption != null && rootOption.isNotEmpty
      ? normalizeDirectoryUri(Directory(rootOption).absolute.uri)
      : null;
  final reportedManifests = <Uri>{};

  if (args.rest.isEmpty) {
    final project = _findProject(Directory.current.uri, reportedManifests);
    if (project == null) {
      throw _CliUsageException(
          'No files to process. Pass one or more .neo files, or run inside a '
          'project with a $neoProjectFileName.');
    }
    final entryUri = project.entryUri;
    if (entryUri == null) {
      throw _CliUsageException(
          'No files to process: ${project.manifestUri.toFilePath()} has no '
          '"entry" and ${project.rootUri.resolve('main.neo').toFilePath()} '
          'does not exist.');
    }
    if (!project.entryExists) {
      throw _CliUsageException(
          'Entry file ${entryUri.toFilePath()} (from '
          '${project.manifestUri.toFilePath()}) does not exist.');
    }
    return [
      (
        path: entryUri.toFilePath(),
        uri: entryUri,
        rootUri: explicitRoot ?? project.rootUri,
      ),
    ];
  }

  return [
    for (final path in args.rest)
      () {
        if (!File(path).existsSync()) {
          throw _CliUsageException('File not found: $path');
        }
        final uri = normalizeFileUri(File(path).uri);
        return (
          path: path,
          uri: uri,
          rootUri: explicitRoot ?? _findProject(uri, reportedManifests)?.rootUri,
        );
      }(),
  ];
}

/// Prints all diagnostics and returns how many are errors. Warnings and hints
/// are shown but don't fail the build.
int _reportDiagnostics(
  List<ParseError> parseErrors,
  List<({bool isError, String printable})> diagnostics,
) {
  for (final error in parseErrors) {
    print(error.printable());
  }
  for (final diagnostic in diagnostics) {
    print(diagnostic.printable);
  }
  return parseErrors.length + diagnostics.where((d) => d.isError).length;
}

/// Runs [action] for every input file, continuing past failures so the user
/// sees all problems at once, then exits non-zero if any file failed.
Future<void> _forEachInputFile(
  ArgResults args,
  String phase,
  Future<int> Function(_InputFile input) action,
) async {
  final List<_InputFile> inputs;
  try {
    inputs = _collectInputs(args);
  } on _CliUsageException catch (e) {
    stderr.writeln(e.message);
    exit(1);
  }

  var totalErrors = 0;
  for (final input in inputs) {
    totalErrors += await action(input);
  }
  if (totalErrors > 0) {
    stderr.writeln("$phase failed due to $totalErrors errors");
    exit(1);
  }
}

Future<void> compile(ArgResults args) {
  return _forEachInputFile(args, "Compilation", (input) async {
    final compiler = NeoCompiler(input.uri, rootUri: input.rootUri);
    final (parseErrors, instantiationErrors, topModules) = await compiler.run();

    final diagnostics = [
      for (final error in instantiationErrors)
        (isError: error.isError, printable: error.printable()),
    ];
    final errorCount = _reportDiagnostics(parseErrors, diagnostics);
    if (errorCount > 0) {
      return errorCount;
    }

    final generatedVerilog = StringBuffer();
    for (final module in topModules) {
      generatedVerilog.writeln(module.rohdMod.dumpSystemVerilog());
    }

    final outPath = "${input.path.replaceAll(RegExp(r"\.neo$"), "")}.sv";
    File(outPath).writeAsStringSync("$generatedVerilog\n\n");
    return 0;
  });
}

Future<void> verify(ArgResults args) {
  return _forEachInputFile(args, "Verification", (input) async {
    final solver = NeoSolver(input.uri, rootUri: input.rootUri);
    final (parseErrors, symErrors) = await solver.run();

    final diagnostics = [
      for (final error in symErrors)
        (isError: error.isError, printable: error.printable()),
    ];
    final errorCount = _reportDiagnostics(parseErrors, diagnostics);
    if (errorCount > 0) {
      return errorCount;
    }

    print("Verification successful: ${input.path}");
    return 0;
  });
}

Future<void> lsp() async {
  final connection = Connection(stdin, stdout);
  await runLsp(connection);
}
