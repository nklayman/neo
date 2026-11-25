import 'dart:io';

import 'package:neo/src/import_resolution.dart';
import 'package:toml/toml.dart';

/// Standard manifest filename identifying a Neo project root.
const neoProjectFileName = 'neo.toml';

const _knownTopLevelKeys = {'project'};
const _knownProjectKeys = {'root', 'entry'};

/// A `neo.toml` manifest that could not be loaded.
///
/// Extends [FormatException] for callers that only care that the manifest is
/// malformed, while exposing [manifestUri] and [detail] so tools like the LSP
/// can attach the error to the manifest file.
class NeoManifestException extends FormatException {
  /// Normalized URI of the offending `neo.toml`.
  final Uri manifestUri;

  /// Description of the error without the file path prefix.
  final String detail;

  NeoManifestException(this.detail, this.manifestUri)
      : super(
            'Invalid $neoProjectFileName (${manifestUri.toFilePath()}): $detail');
}

/// Parsed configuration for a Neo project defined by a `neo.toml` manifest.
class NeoProject {
  /// Normalized directory URI containing `neo.toml`.
  final Uri projectDirUri;

  /// Normalized URI of the `neo.toml` manifest file.
  final Uri manifestUri;

  /// Normalized source root directory URI (defaults to `<projectDir>/src/`).
  final Uri rootUri;

  /// Normalized entry `.neo` file URI, if configured in `neo.toml` or if
  /// `<rootUri>/main.neo` exists on disk.
  ///
  /// A configured entry is kept even if the file doesn't exist yet (see
  /// [entryExists]), so tools can warn the user and pick it up once created.
  final Uri? entryUri;

  /// Non-fatal manifest warnings (unknown keys, missing root/entry, ...).
  final List<String> warnings;

  NeoProject({
    required this.projectDirUri,
    required this.manifestUri,
    required this.rootUri,
    this.entryUri,
    this.warnings = const [],
  });

  /// Whether [entryUri] is set and exists on disk.
  bool get entryExists =>
      entryUri != null && File(entryUri!.toFilePath()).existsSync();
}

String? _readOptionalStringField(
  Map<String, dynamic> map,
  String key,
  Uri manifestUri,
) {
  final value = map[key];
  if (value == null) {
    return null;
  }
  if (value is! String) {
    throw NeoManifestException('"$key" must be a string path.', manifestUri);
  }
  final trimmed = value.trim();
  return trimmed.isEmpty ? null : trimmed;
}

/// Loads a [NeoProject] from [projectDirUri] if a `neo.toml` file exists there.
///
/// Returns `null` if [projectDirUri] is not a `file:` URI or does not contain
/// `neo.toml`. Throws [NeoManifestException] if `neo.toml` is malformed.
NeoProject? loadNeoProject(Uri projectDirUri) {
  if (!isFileUri(projectDirUri)) {
    return null;
  }

  final normDir = normalizeDirectoryUri(projectDirUri);
  final manifestUri = normDir.resolve(neoProjectFileName).normalizePath();
  final manifestFile = File(manifestUri.toFilePath());
  if (!manifestFile.existsSync()) {
    return null;
  }

  final raw = manifestFile.readAsStringSync();
  final Map<String, dynamic> map;
  try {
    map = TomlDocument.parse(raw).toMap();
  } on TomlException catch (e) {
    throw NeoManifestException(e.message, manifestUri);
  }

  final projectSection = map['project'];
  if (projectSection == null) {
    for (final key in _knownProjectKeys) {
      if (map.containsKey(key)) {
        throw NeoManifestException(
          '"root" and "entry" must be placed under a [project] table.',
          manifestUri,
        );
      }
    }
  }
  if (projectSection != null && projectSection is! Map<String, dynamic>) {
    throw NeoManifestException('"[project]" must be a table.', manifestUri);
  }
  final projectMap = (projectSection as Map<String, dynamic>?) ?? const {};

  final warnings = <String>[
    for (final key in map.keys)
      if (!_knownTopLevelKeys.contains(key))
        'Unknown key "$key" in $neoProjectFileName (expected [project]).',
    for (final key in projectMap.keys)
      if (!_knownProjectKeys.contains(key))
        'Unknown key "$key" in [project] (expected one of: '
            '${_knownProjectKeys.join(', ')}).',
  ];

  final rootRel = _readOptionalStringField(projectMap, 'root', manifestUri);
  final entryRel = _readOptionalStringField(projectMap, 'entry', manifestUri);

  final Uri rootUri;
  if (rootRel == null) {
    rootUri = normalizeDirectoryUri(normDir.resolve('src/'));
  } else {
    final withSlash = rootRel.endsWith('/') ? rootRel : '$rootRel/';
    rootUri = normalizeDirectoryUri(normDir.resolve(withSlash));
  }
  if (rootRel != null && !Directory(rootUri.toFilePath()).existsSync()) {
    warnings.add('Source root "$rootRel" does not exist.');
  }

  Uri? entryUri;
  if (entryRel != null) {
    if (!entryRel.endsWith('.neo')) {
      throw NeoManifestException(
        '"entry" must point to a .neo file (got "$entryRel").',
        manifestUri,
      );
    }
    entryUri = normalizeFileUri(normDir.resolve(entryRel));
    if (!isWithinRoot(entryUri, rootUri)) {
      throw NeoManifestException(
        '"entry" ("$entryRel") must be inside the source root '
        '("${rootRel ?? 'src'}"), otherwise its root-relative and super:: '
        'imports cannot resolve.',
        manifestUri,
      );
    }
    if (!File(entryUri.toFilePath()).existsSync()) {
      warnings.add('Entry file "$entryRel" does not exist.');
    }
  } else {
    final defaultMain = normalizeFileUri(rootUri.resolve('main.neo'));
    if (File(defaultMain.toFilePath()).existsSync()) {
      entryUri = defaultMain;
    }
  }

  return NeoProject(
    projectDirUri: normDir,
    manifestUri: manifestUri,
    rootUri: rootUri,
    entryUri: entryUri,
    warnings: List.unmodifiable(warnings),
  );
}

/// Walks upward from [startUri] (a file or directory URI) looking for the
/// nearest `neo.toml` manifest.
///
/// Returns `null` if [startUri] is not a `file:` URI or no manifest is found.
/// Throws [NeoManifestException] if the nearest manifest is malformed.
NeoProject? findNeoProject(Uri startUri) {
  final manifestDir = findNeoProjectDir(startUri);
  return manifestDir == null ? null : loadNeoProject(manifestDir);
}

/// Walks upward from [startUri] and returns the normalized directory URI of
/// the nearest directory containing `neo.toml`, without parsing it.
Uri? findNeoProjectDir(Uri startUri) {
  if (!isFileUri(startUri)) {
    return null;
  }

  final normalized = normalizeFileUri(startUri);
  final filePath = normalized.toFilePath();
  var dir = normalized.path.endsWith('/') ||
          FileSystemEntity.isDirectorySync(filePath)
      ? Directory(filePath)
      : File(filePath).parent;

  while (true) {
    if (File('${dir.path}${Platform.pathSeparator}$neoProjectFileName')
        .existsSync()) {
      return normalizeDirectoryUri(dir.uri);
    }
    final parent = dir.parent;
    if (parent.path == dir.path) {
      return null;
    }
    dir = parent;
  }
}
