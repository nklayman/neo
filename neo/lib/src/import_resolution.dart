import 'dart:io';

import 'package:meta/meta.dart';
import 'package:neo/src/project.dart' show neoProjectFileName;
import 'package:neo_parser/neo_parser.dart';
import 'package:path/path.dart' as p;

const _reservedPathSegments = {'self', 'super', '.', '..'};

/// Returns `true` if [uri] refers to a local filesystem path.
bool isFileUri(Uri uri, {bool allowEmptyScheme = true}) {
  return uri.scheme == 'file' || (allowEmptyScheme && uri.scheme.isEmpty);
}

/// Returns one canonical path per filesystem location, so the same file
/// reached through a symlinked directory (or macOS `/tmp` → `/private/tmp`)
/// maps to a single cache key.
///
/// `resolveSymbolicLinksSync` requires the path to exist; for a missing file
/// (e.g. one just deleted) its directory is resolved instead. Symlinks can
/// only be in components that exist, and missing import targets are built
/// from already-canonical roots, so this covers the paths we see in practice.
/// [p.canonicalize] then makes the result absolute and normalized, and
/// case-normalizes it on Windows (so VS Code's `c:` matches dart:io's `C:`).
String _canonicalPath(String path) {
  final absolute = p.normalize(p.absolute(path));
  String resolved;
  try {
    resolved = File(absolute).resolveSymbolicLinksSync();
  } on FileSystemException {
    try {
      resolved = p.join(
          Directory(p.dirname(absolute)).resolveSymbolicLinksSync(),
          p.basename(absolute));
    } on FileSystemException {
      resolved = absolute;
    }
  }
  return p.canonicalize(resolved);
}

/// Normalizes a URI to a canonical form so equivalent paths (e.g. `types::Pair`
/// and `super::types::Pair` from a subdirectory, a symlinked directory, or a
/// Windows path that differs only in case) map to identical cache keys.
Uri normalizeFileUri(Uri uri) {
  if (isFileUri(uri)) {
    final rawPath = uri.toFilePath();
    final isDir = rawPath.length > 1 &&
        (rawPath.endsWith('/') || rawPath.endsWith('\\'));
    final canonical = _canonicalPath(rawPath);
    return isDir ? Uri.directory(canonical) : Uri.file(canonical);
  }
  return uri.normalizePath();
}

/// Normalizes a directory URI so it always has a canonical path ending in `/`.
Uri normalizeDirectoryUri(Uri uri) {
  final normalized = normalizeFileUri(uri);
  if (normalized.path.endsWith('/')) {
    return normalized;
  }
  return normalized.replace(path: '${normalized.path}/').normalizePath();
}

/// Returns `true` if [targetUri] lies within directory [rootDirUri].
bool isWithinRoot(Uri targetUri, Uri rootDirUri) {
  final normTarget = normalizeFileUri(targetUri);
  final normRoot = normalizeDirectoryUri(rootDirUri);
  if (normTarget.scheme != normRoot.scheme ||
      normTarget.authority != normRoot.authority) {
    return false;
  }
  return normTarget.path.startsWith(normRoot.path);
}

/// Formats [fileUri] relative to [rootUri] when possible (for readable
/// diagnostics such as circular import cycles), falling back to its filename.
String formatModuleDisplayPath(Uri fileUri, Uri rootUri) {
  final normFile = normalizeFileUri(fileUri);
  final normRoot = normalizeDirectoryUri(rootUri);
  if (isWithinRoot(normFile, normRoot)) {
    final relative = normFile.path.substring(normRoot.path.length);
    if (relative.isNotEmpty) {
      return relative;
    }
  }
  return normFile.pathSegments.isNotEmpty
      ? normFile.pathSegments.last
      : normFile.toString();
}

bool _isInvalidModuleSegment(String segment) {
  return segment.isEmpty ||
      _reservedPathSegments.contains(segment) ||
      segment.contains('/') ||
      segment.contains('\\');
}

/// Outcome of resolving an import's module path; see [resolveModuleImport].
sealed class ModuleResolution {
  const ModuleResolution();
}

/// The module path resolved to [uri] (which may or may not exist on disk).
class ModulePathResolved extends ModuleResolution {
  final Uri uri;
  const ModulePathResolved(this.uri);
}

/// The module path is syntactically invalid; [reason] explains why.
class ModulePathInvalid extends ModuleResolution {
  final String reason;
  const ModulePathInvalid(this.reason);
}

/// The module path points at [uri], which lies outside the source root.
class ModulePathOutsideRoot extends ModuleResolution {
  final Uri uri;
  const ModulePathOutsideRoot(this.uri);
}

/// Resolves a module path (e.g. `['types']`, `['alu', 'adder']`,
/// `['self', 'helper']`, `['super', 'types']`) to a normalized `.neo` file URI.
///
/// Root-relative paths resolve against [rootUri], while `self::` and `super::`
/// resolve relative to [currentFileUri].
///
/// Returns `null` if [modulePath] is empty, malformed (e.g. only `self` /
/// `super` with no file segment, or `self`/`super` appearing mid-path), or
/// resolves outside [rootUri]. Use [resolveModuleImport] to tell these cases
/// apart.
Uri? resolveModuleImportUri(
  Uri currentFileUri,
  Uri rootUri,
  List<String> modulePath,
) {
  return switch (resolveModuleImport(currentFileUri, rootUri, modulePath)) {
    ModulePathResolved(:final uri) => uri,
    _ => null,
  };
}

/// Like [resolveModuleImportUri], but reports *why* a path failed to resolve.
ModuleResolution resolveModuleImport(
  Uri currentFileUri,
  Uri rootUri,
  List<String> modulePath,
) {
  if (modulePath.isEmpty) {
    return const ModulePathInvalid('The module path is empty.');
  }

  final normalizedCurrent = normalizeFileUri(currentFileUri);
  final normalizedRoot = normalizeDirectoryUri(rootUri);

  final Uri baseDir;
  final List<String> remaining;

  if (modulePath.first == 'self') {
    baseDir = normalizedCurrent.resolve('./');
    remaining = modulePath.sublist(1);
  } else if (modulePath.first == 'super') {
    var superCount = 0;
    while (
        superCount < modulePath.length && modulePath[superCount] == 'super') {
      superCount++;
    }
    baseDir = normalizedCurrent.resolve('../' * superCount);
    remaining = modulePath.sublist(superCount);
  } else {
    baseDir = normalizedRoot;
    remaining = modulePath;
  }

  if (remaining.isEmpty) {
    return ModulePathInvalid(
        '"${modulePath.last}" must be followed by a module name, '
        'e.g. "${modulePath.join('::')}::name".');
  }
  final badSegment = remaining.where(_isInvalidModuleSegment).firstOrNull;
  if (badSegment != null) {
    return ModulePathInvalid(_reservedPathSegments.contains(badSegment)
        ? '"$badSegment" may only appear at the start of a module path.'
        : '"$badSegment" is not a valid module name.');
  }

  final relativeFile = '${remaining.join('/')}.neo';
  final resolved = normalizeFileUri(baseDir.resolve(relativeFile));
  if (!isWithinRoot(resolved, normalizedRoot)) {
    return ModulePathOutsideRoot(resolved);
  }
  return ModulePathResolved(resolved);
}

/// Export table for a single validated or compiled Neo source file.
class FileExports<T> {
  final Map<String, T?> publicExports;
  final Set<String> allDeclaredNames;

  FileExports(this.publicExports, this.allDeclaredNames);
}

/// A problem binding a name into a file's top-level scope: resolving one of
/// its imports, or registering one of its declarations.
///
/// The multi-file pipeline is shared by the compiler and the solver, which
/// report errors through separate sealed hierarchies (`NeoError` and
/// `NeoSymError`). Each issue therefore carries its own diagnostic text and
/// location, and each hierarchy wraps it in a single `ScopeError`, rather
/// than having one error class per issue in each hierarchy.
sealed class ScopeIssue {
  const ScopeIssue();

  /// The syntax the diagnostic points at.
  SyntaxNode get node;
  String get title;
  String get message;
}

class ImportNotFoundIssue extends ScopeIssue {
  @override
  final SyntaxNode node;
  final String modulePath;

  /// Root-relative path of the file the import was looked up at, if known.
  final String? expectedFile;

  const ImportNotFoundIssue(this.node, this.modulePath, {this.expectedFile});

  @override
  String get title => 'Module not found';

  @override
  String get message => 'Could not find module "$modulePath"'
      '${expectedFile == null ? '' : ' (expected a file at "$expectedFile")'}.';
}

class InvalidModulePathIssue extends ScopeIssue {
  @override
  final SyntaxNode node;
  final String modulePath;
  final String reason;

  const InvalidModulePathIssue(this.node, this.modulePath, this.reason);

  @override
  String get title => 'Invalid module path';

  @override
  String get message => 'Invalid module path "$modulePath": $reason';
}

class ImportOutsideRootIssue extends ScopeIssue {
  @override
  final SyntaxNode node;
  final String modulePath;

  const ImportOutsideRootIssue(this.node, this.modulePath);

  @override
  String get title => 'Import outside source root';

  @override
  String get message =>
      'Module "$modulePath" resolves outside of the source root. Imports may '
      'only reference files inside the project\'s source root (configure it '
      'with "root" in $neoProjectFileName or --root).';
}

class CircularImportIssue extends ScopeIssue {
  @override
  final SyntaxNode node;
  final List<String> cycle;

  const CircularImportIssue(this.node, this.cycle);

  @override
  String get title => 'Circular import';

  @override
  String get message => 'Circular import detected: ${cycle.join(" -> ")}.';
}

class PrivateImportIssue extends ScopeIssue {
  final IdentifierExpression importIdent;
  final String modulePath;

  const PrivateImportIssue(this.importIdent, this.modulePath);

  @override
  SyntaxNode get node => importIdent;

  @override
  String get title => 'Private import';

  @override
  String get message => '"${importIdent.value}" in module "$modulePath" is '
      'private. Mark it with "pub" to export it.';
}

class UnknownImportIssue extends ScopeIssue {
  final IdentifierExpression importIdent;
  final String modulePath;

  const UnknownImportIssue(this.importIdent, this.modulePath);

  @override
  SyntaxNode get node => importIdent;

  @override
  String get title => 'Unknown import';

  @override
  String get message =>
      'Module "$modulePath" does not contain "${importIdent.value}".';
}

/// A name bound twice in a file's top-level scope, by an import alias or a
/// declaration, or one that collides with a built-in prelude name.
class DuplicateNameIssue extends ScopeIssue {
  @override
  final SyntaxNode node;
  final String name;

  /// Where [name] was first bound in this file; `null` for a built-in.
  final SyntaxNode? previous;

  const DuplicateNameIssue(this.node, this.name, {this.previous});

  /// Whether [name] collides with a built-in rather than a name in the file.
  bool get shadowsBuiltin => previous == null;

  @override
  String get title => 'Duplicate name "$name"';

  @override
  String get message {
    final previous = this.previous;
    if (previous == null) {
      return '"$name" is a built-in name and cannot be redefined or used as '
          'an import alias; choose a different name (e.g. "My$name").';
    }
    return 'The name "$name" is already defined in this scope (previously '
        'defined at line ${previous.span.start.line + 1}, column '
        '${previous.span.start.column + 1}).';
  }
}

/// Shared multi-file state, file override handling, and Phase-1 import
/// resolution for [NeoCompiler] and [NeoSolver].
abstract class NeoMultiFilePipeline<TExport, TError> {
  final Uri entryUri;
  final Uri rootUri;

  // For LSP, we want to be able to pass in the contents of the file directly.
  final _contentOverrides = <Uri, String>{};

  @protected
  final exports = <Uri, FileExports<TExport>>{};

  @protected
  final inProgress = <Uri>[];

  @protected
  final parseErrorsByFile = <Uri, List<ParseError>>{};

  @protected
  final fileErrorsByFile = <Uri, List<TError>>{};

  NeoMultiFilePipeline(Uri entryUri, {Uri? rootUri})
      : entryUri = normalizeFileUri(entryUri),
        rootUri = rootUri != null
            ? normalizeDirectoryUri(rootUri)
            : normalizeDirectoryUri(normalizeFileUri(entryUri).resolve('./'));

  void overrideFileContents(Uri uri, String contents) {
    _contentOverrides[normalizeFileUri(uri)] = contents;
  }

  void removeFileOverride(Uri uri) {
    _contentOverrides.remove(normalizeFileUri(uri));
  }

  @protected
  bool fileExists(Uri uri) {
    return _contentOverrides.containsKey(uri) ||
        (isFileUri(uri, allowEmptyScheme: false) &&
            File(uri.toFilePath()).existsSync());
  }

  @protected
  String readFileContents(Uri normalizedUri) {
    return _contentOverrides[normalizedUri] ??
        File(normalizedUri.toFilePath()).readAsStringSync();
  }

  @protected
  void resetPipelineState() {
    exports.clear();
    inProgress.clear();
    parseErrorsByFile.clear();
    fileErrorsByFile.clear();
  }

  @protected
  R trackInProgress<R>(Uri normalizedUri, R Function() body) {
    inProgress.add(normalizedUri);
    try {
      return body();
    } finally {
      inProgress.removeLast();
    }
  }

  @protected
  List<ParseError> collectParseErrors() => [
        for (final errors in parseErrorsByFile.values) ...errors,
      ];

  @protected
  List<TError> collectFileErrors() => [
        for (final errors in fileErrorsByFile.values) ...errors,
      ];

  /// Binds [name], declared at [node], into a file's top-level scope.
  ///
  /// [boundNames] maps each name already bound *by this file* (imports and
  /// declarations) to the node that bound it, and is updated on success.
  /// [builtinNames] are the prelude names (`Bits`, `Option`, ...), which may
  /// not be shadowed. Returns `false` and reports a [DuplicateNameIssue] if
  /// [name] is taken.
  @protected
  bool claimName(
    String name,
    SyntaxNode node, {
    required Map<String, SyntaxNode> boundNames,
    required Set<String> builtinNames,
    required void Function(ScopeIssue issue) onIssue,
  }) {
    final previous = boundNames[name];
    if (previous != null || builtinNames.contains(name)) {
      onIssue(DuplicateNameIssue(node, name, previous: previous));
      return false;
    }
    boundNames[name] = node;
    return true;
  }

  /// Resolves [imports] for the file at [currentFileUri], binding each alias
  /// via [bindInScope]. See [claimName] for [boundNames] and [builtinNames].
  ///
  /// When an import fails, its aliases are bound to `null` placeholders so
  /// later uses don't cascade into "unknown name" errors. Failed `pub import`s
  /// also *export* placeholders, so importers of this file don't get a second,
  /// misleading "does not contain" error for the same root cause.
  @protected
  void resolveImportsForFile({
    required Uri currentFileUri,
    required List<ParsedImportStatement> imports,
    required void Function(Uri uri) processFile,
    required Map<String, SyntaxNode> boundNames,
    required Set<String> builtinNames,
    required void Function(String name, TExport? value) bindInScope,
    required Map<String, TExport?> publicExports,
    required Set<String> allDeclaredNames,
    required void Function(ScopeIssue issue) onIssue,
    Set<Uri>? directImportsOut,
  }) {
    void bind(ParsedImportStatement imp, String alias, TExport? value) {
      bindInScope(alias, value);
      if (imp.isPublic) {
        publicExports[alias] = value;
        allDeclaredNames.add(alias);
      }
    }

    // A placeholder only stands in for a failed import, so a clash is not
    // worth a second error: the failure itself is already reported.
    void bindPlaceholder(ParsedImportStatement imp, ParsedImportItem item) {
      final alias = item.alias.value;
      if (!boundNames.containsKey(alias) && !builtinNames.contains(alias)) {
        boundNames[alias] = item.alias;
        bind(imp, alias, null);
      }
    }

    void bindAllPlaceholders(ParsedImportStatement imp) {
      for (final item in imp.imports) {
        bindPlaceholder(imp, item);
      }
    }

    for (final imp in imports) {
      final segments = imp.modulePath.map((e) => e.value).toList();
      final pathNode = SyntaxNode(imp.pathSpan);
      final modulePath = imp.modulePathString;

      final Uri importUri;
      switch (resolveModuleImport(currentFileUri, rootUri, segments)) {
        case ModulePathInvalid(:final reason):
          onIssue(InvalidModulePathIssue(pathNode, modulePath, reason));
          bindAllPlaceholders(imp);
          continue;
        case ModulePathOutsideRoot():
          onIssue(ImportOutsideRootIssue(pathNode, modulePath));
          bindAllPlaceholders(imp);
          continue;
        case ModulePathResolved(:final uri):
          importUri = uri;
      }

      directImportsOut?.add(importUri);

      if (!fileExists(importUri)) {
        onIssue(ImportNotFoundIssue(pathNode, modulePath,
            expectedFile: formatModuleDisplayPath(importUri, rootUri)));
        bindAllPlaceholders(imp);
        continue;
      }

      if (inProgress.contains(importUri)) {
        final cycleStart = inProgress.indexOf(importUri);
        final cycleUris = [...inProgress.sublist(cycleStart), importUri];
        onIssue(CircularImportIssue(
          pathNode,
          cycleUris.map((u) => formatModuleDisplayPath(u, rootUri)).toList(),
        ));
        bindAllPlaceholders(imp);
        continue;
      }

      if (!exports.containsKey(importUri)) {
        processFile(importUri);
      }

      final targetExports = exports[importUri]!;
      for (final item in imp.imports) {
        final importIdent = item.symbol;
        final alias = item.alias.value;

        if (targetExports.publicExports.containsKey(importIdent.value)) {
          if (claimName(alias, item.alias,
              boundNames: boundNames,
              builtinNames: builtinNames,
              onIssue: onIssue)) {
            bind(imp, alias, targetExports.publicExports[importIdent.value]);
          }
        } else if (targetExports.allDeclaredNames.contains(importIdent.value)) {
          onIssue(PrivateImportIssue(importIdent, modulePath));
          bindPlaceholder(imp, item);
        } else {
          onIssue(UnknownImportIssue(importIdent, modulePath));
          bindPlaceholder(imp, item);
        }
      }
    }
  }
}
