import 'dart:collection';

/// Tracks module import edges between `.neo` files so edits only re-validate
/// files that transitively depend on the changed file.
class DependencyGraph {
  final _importsByFile = <Uri, Set<Uri>>{};
  final _dependentsByFile = <Uri, Set<Uri>>{};

  void clear() {
    _importsByFile.clear();
    _dependentsByFile.clear();
  }

  bool hasIndexed(Uri fileUri) => _importsByFile.containsKey(fileUri);

  void ensureIndexed(Uri fileUri) {
    _importsByFile.putIfAbsent(fileUri, () => const {});
  }

  void updateImports(Uri fileUri, Set<Uri> newImports) {
    final previous = _importsByFile[fileUri];
    if (previous != null) {
      for (final dep in previous) {
        final dependents = _dependentsByFile[dep];
        dependents?.remove(fileUri);
        if (dependents != null && dependents.isEmpty) {
          _dependentsByFile.remove(dep);
        }
      }
    }

    final copy = Set<Uri>.of(newImports);
    _importsByFile[fileUri] = copy;
    for (final dep in copy) {
      _dependentsByFile.putIfAbsent(dep, () => <Uri>{}).add(fileUri);
    }
  }

  /// Returns all known files that are [rootUri] or transitively depend on it.
  Set<Uri> transitiveDependents(Uri rootUri) =>
      transitiveDependentsOfAll([rootUri]);

  /// Returns all known files in [roots] or that transitively depend on them.
  Set<Uri> transitiveDependentsOfAll(Iterable<Uri> roots) {
    final affected = <Uri>{};
    final queue = Queue<Uri>();
    for (final root in roots) {
      if (affected.add(root)) {
        queue.add(root);
      }
    }
    while (queue.isNotEmpty) {
      final current = queue.removeFirst();
      final dependents = _dependentsByFile[current];
      if (dependents == null) {
        continue;
      }
      for (final dep in dependents) {
        if (affected.add(dep)) {
          queue.add(dep);
        }
      }
    }
    return affected;
  }
}
