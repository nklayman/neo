/// Support for doing something awesome.
///
/// More dartdocs go here.
library;

export 'src/neo_base.dart';
export 'src/import_resolution.dart'
    show
        isFileUri,
        normalizeFileUri,
        normalizeDirectoryUri,
        isWithinRoot,
        resolveModuleImportUri,
        resolveModuleImport,
        ModuleResolution,
        ModulePathResolved,
        ModulePathInvalid,
        ModulePathOutsideRoot,
        ScopeIssue,
        ImportNotFoundIssue,
        InvalidModulePathIssue,
        ImportOutsideRootIssue,
        CircularImportIssue,
        PrivateImportIssue,
        UnknownImportIssue,
        DuplicateNameIssue;
export 'src/project.dart';
export 'src/diagnostic_format.dart' show formatDiagnostic;
export 'src/sym/sym_base.dart';
export 'package:neo_parser/src/error.dart';
export 'package:neo/src/sym/error.dart';
