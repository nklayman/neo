import 'dart:io';

import 'package:neo/neo.dart';

/// A file-level error or warning for a `neo.toml` manifest.
typedef ManifestProblem = ({String message, bool isError});

class WorkspaceProject {
  final Uri rootUri;

  /// The configured (or default `main.neo`) entry, kept even if the file
  /// doesn't exist yet so that creating it triggers a project reload.
  final Uri? entryUri;
  final NeoSolver? compiler;

  const WorkspaceProject({
    required this.rootUri,
    required this.entryUri,
    required this.compiler,
  });
}

/// Discovers and caches Neo projects across workspace folders and nested
/// `neo.toml` directories.
class ProjectRegistry {
  final _workspaceFolderUris = <Uri>[];
  final _projectsByDir = <Uri, WorkspaceProject>{};
  final _discoveredProjectByDir = <Uri, Uri?>{};

  /// Current problems per manifest URI; an empty list means the manifest is ok.
  final manifestProblems = <Uri, List<ManifestProblem>>{};

  WorkspaceProject _buildProject({required Uri rootUri, Uri? entryUri}) {
    final compiler =
        entryUri != null && File(entryUri.toFilePath()).existsSync()
            ? NeoSolver(entryUri, rootUri: rootUri)
            : null;
    return WorkspaceProject(
      rootUri: rootUri,
      entryUri: entryUri,
      compiler: compiler,
    );
  }

  void registerProject(NeoProject project) {
    if (_projectsByDir.containsKey(project.projectDirUri)) {
      return;
    }
    manifestProblems[project.manifestUri] = [
      for (final warning in project.warnings)
        (message: warning, isError: false),
    ];
    _projectsByDir[project.projectDirUri] = _buildProject(
      rootUri: project.rootUri,
      entryUri: project.entryUri,
    );
  }

  void _recordManifestError(NeoManifestException e) {
    stderr.writeln(e.message);
    manifestProblems[e.manifestUri] = [(message: e.detail, isError: true)];
  }

  /// Registers a top-level workspace folder if it contains a `neo.toml` or a
  /// `<workspace>/src/` fallback. Nested projects with their own `neo.toml`
  /// are discovered lazily on file open via [ensureProjectDiscovered].
  void registerWorkspaceFolder(Uri folderUri) {
    if (!isFileUri(folderUri, allowEmptyScheme: false)) {
      return;
    }
    if (!_workspaceFolderUris.contains(folderUri)) {
      _workspaceFolderUris.add(folderUri);
    }
    _loadWorkspaceFolder(folderUri);
  }

  void _loadWorkspaceFolder(Uri folderUri) {
    final workspaceDirUri =
        normalizeDirectoryUri(Directory(folderUri.toFilePath()).absolute.uri);

    final NeoProject? project;
    try {
      project = loadNeoProject(workspaceDirUri);
    } on NeoManifestException catch (e) {
      // A broken manifest still marks this as a project; don't fall back to a
      // guessed src/ layout that may not match what the user configured.
      _recordManifestError(e);
      return;
    }

    if (project != null) {
      registerProject(project);
      return;
    }

    final srcRootUri = workspaceDirUri.resolve('src/').normalizePath();
    if (Directory(srcRootUri.toFilePath()).existsSync()) {
      _projectsByDir[workspaceDirUri] = _buildProject(
        rootUri: srcRootUri,
        entryUri: srcRootUri.resolve('main.neo').normalizePath(),
      );
    }
  }

  void reload() {
    _projectsByDir.clear();
    _discoveredProjectByDir.clear();
    manifestProblems.clear();
    for (final folderUri in _workspaceFolderUris) {
      _loadWorkspaceFolder(folderUri);
    }
  }

  bool isEntryUri(Uri normUri) {
    return _projectsByDir.values.any((project) => project.entryUri == normUri);
  }

  /// Lazily discovers and caches the nearest enclosing `neo.toml` project for
  /// [normUri] so multi-project and nested-project workspaces each get their
  /// own source root and entry compiler without repeated disk walks.
  void ensureProjectDiscovered(Uri normUri) {
    if (!isFileUri(normUri, allowEmptyScheme: false)) {
      return;
    }
    final fileDir = normalizeDirectoryUri(normUri.resolve('./'));
    if (_discoveredProjectByDir.containsKey(fileDir)) {
      return;
    }
    try {
      final project = findNeoProject(normUri);
      if (project != null) {
        registerProject(project);
        _discoveredProjectByDir[fileDir] = project.projectDirUri;
      } else {
        _discoveredProjectByDir[fileDir] = null;
      }
    } on NeoManifestException catch (e) {
      // Cache the failure too so every open doesn't re-walk and re-log.
      _recordManifestError(e);
      _discoveredProjectByDir[fileDir] = null;
    }
  }

  WorkspaceProject? resolveProject(Uri normUri) {
    ensureProjectDiscovered(normUri);
    var bestDepth = -1;
    WorkspaceProject? best;
    for (final MapEntry(key: projectDir, value: entry)
        in _projectsByDir.entries) {
      if (isWithinRoot(normUri, projectDir)) {
        final depth = projectDir.pathSegments.length;
        if (depth > bestDepth) {
          bestDepth = depth;
          best = entry;
        }
      }
    }
    return best;
  }

  void removeFileOverride(Uri normUri) {
    for (final project in _projectsByDir.values) {
      project.compiler?.removeFileOverride(normUri);
    }
  }
}
