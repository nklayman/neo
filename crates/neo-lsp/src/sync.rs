use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use lsp_types::{
    Diagnostic as LspDiagnostic, DiagnosticSeverity, DidChangeTextDocumentParams,
    DidChangeWatchedFilesParams, DidCloseTextDocumentParams, DidSaveTextDocumentParams,
    FileChangeType, NumberOrString, Position, Range,
};
use neo_check::{CheckedProgram, check_program_with_options};
use neo_diag::{FileId, Span};
use neo_workspace::{MANIFEST_FILE_NAME, SourceProvider};

use crate::server::{
    LastGoodDotCache, LspServer, build_cached_check, canonical_key_with_provider,
};
use crate::uri::{lsp_uri_to_path, path_to_uri, uri_to_path};

impl<W: Write, P: SourceProvider> LspServer<W, P> {
    pub(crate) fn handle_did_open_raw(&mut self, uri: String, text: String) -> io::Result<()> {
        let Some(path) = lsp_uri_to_path(&uri) else {
            return Ok(());
        };

        self.provider.set_overlay(&path, text.clone());
        let key = self.canonical_key(&path);
        self.workspace_index
            .upsert_file(key.clone(), uri.clone(), &text);
        self.open_docs.insert(key.clone(), uri);
        self.overlay_texts.insert(key.clone(), text);

        let targets = self.collect_affected_open_docs(&key, true);
        self.invalidate_closed_affected_caches(&key);
        self.workspace.invalidate(&key);
        self.recheck_targets(&targets)
    }

    pub(crate) fn handle_did_change(
        &mut self,
        params: DidChangeTextDocumentParams,
    ) -> io::Result<()> {
        let uri = params.text_document.uri.to_string();
        let Some(text) = params.content_changes.into_iter().last().map(|c| c.text) else {
            return Ok(());
        };
        let Some(path) = lsp_uri_to_path(&uri) else {
            return Ok(());
        };

        let key = self.canonical_key(&path);
        if self
            .overlay_texts
            .get(&key)
            .is_some_and(|existing| existing == &text)
        {
            return Ok(());
        }

        self.provider.set_overlay(&path, text.clone());
        let key = self.canonical_key(&path);
        self.workspace_index
            .upsert_file(key.clone(), uri.clone(), &text);
        self.open_docs.entry(key.clone()).or_insert(uri);
        self.overlay_texts.insert(key.clone(), text);

        self.reload_and_recheck_file(&key)
    }

    pub(crate) fn handle_did_close(
        &mut self,
        params: DidCloseTextDocumentParams,
    ) -> io::Result<()> {
        let uri = params.text_document.uri.to_string();
        let Some(path) = lsp_uri_to_path(&uri) else {
            return Ok(());
        };

        let key = self.canonical_key(&path);
        let affected = self.workspace.affected_files(&key);

        self.worker.cancel_file(&key);
        self.pending_jobs.remove(&key);
        self.provider.remove_overlay(&path);
        self.open_docs.remove(&key);
        self.overlay_texts.remove(&key);
        self.cached_checks.remove(&key);
        self.last_good_dots.remove(&key);
        for p in &affected {
            if !self.open_docs.contains_key(p) {
                self.cached_checks.remove(p);
                self.last_good_dots.remove(p);
            }
        }
        self.workspace.invalidate(&key);
        if let Some(base_text) = self.provider.read_to_string(&key) {
            self.workspace_index
                .upsert_file(key.clone(), path_to_uri(&key), &base_text);
        } else {
            self.workspace_index.remove_file(&key);
        }

        self.publish_diagnostics(&uri, Vec::new())?;
        self.update_published_dep_uris(&key, HashSet::new())?;

        let targets: Vec<PathBuf> = affected
            .into_iter()
            .filter(|p| p != &key && self.open_docs.contains_key(p))
            .collect();
        self.recheck_targets(&targets)
    }

    pub(crate) fn handle_did_save(&mut self, params: DidSaveTextDocumentParams) -> io::Result<()> {
        let Some(path) = lsp_uri_to_path(params.text_document.uri.as_str()) else {
            return Ok(());
        };
        if path.file_name() == Some(OsStr::new(MANIFEST_FILE_NAME)) {
            return self.recheck_all_open_docs();
        }
        if let Some(text) = params.text {
            let key = self.canonical_key(&path);
            if self.open_docs.contains_key(&key) {
                self.provider.set_overlay(&path, text.clone());
                self.overlay_texts.insert(key, text);
            }
        }
        let key = self.canonical_key(&path);
        self.reload_and_recheck_file(&key)
    }

    pub(crate) fn handle_did_change_watched_files(
        &mut self,
        params: DidChangeWatchedFilesParams,
    ) -> io::Result<()> {
        let mut manifest_changed = false;
        let mut changed_order: Vec<PathBuf> = Vec::new();
        let mut changed_flags: HashMap<PathBuf, (bool, bool)> = HashMap::new();

        for change in params.changes {
            let Some(path) = uri_to_path(change.uri.as_str()) else {
                continue;
            };
            let is_create_or_delete =
                matches!(change.typ, FileChangeType::CREATED | FileChangeType::DELETED);
            let is_delete = change.typ == FileChangeType::DELETED;

            if path.file_name() == Some(OsStr::new(MANIFEST_FILE_NAME)) {
                manifest_changed = true;
            } else {
                let key = self.canonical_key(&path);
                let entry = changed_flags.entry(key.clone()).or_insert_with(|| {
                    changed_order.push(key);
                    (false, false)
                });
                entry.0 |= is_create_or_delete;
                entry.1 = is_delete;
            }
        }

        if manifest_changed {
            return self.recheck_all_open_docs();
        }

        let mut dep_targets: Vec<PathBuf> = Vec::new();
        let mut dep_seen: HashSet<PathBuf> = HashSet::new();
        let mut already_checked: HashSet<PathBuf> = HashSet::new();

        for key in changed_order {
            let (force_recheck_deps, is_deleted) =
                changed_flags.get(&key).copied().unwrap_or((false, false));
            let old_iface_hash = self.workspace.cached_interface_hash(&key);
            let had_published_dep_diags = self
                .published_dep_uris
                .values()
                .any(|deps| deps.contains(&key));
            let dependents = self.collect_affected_open_docs(&key, false);
            self.workspace.invalidate(&key);

            let is_open = self.open_docs.contains_key(&key);
            if force_recheck_deps {
                self.workspace_index.mark_roots_dirty();
            }
            if is_deleted {
                self.workspace_index.remove_file(&key);
                self.cached_checks.remove(&key);
                self.last_good_dots.remove(&key);
                if let Some(fid) = self.workspace.source_db().file_id_for_path(&key) {
                    self.live_spans.remove_file(fid);
                }
            } else if !is_open
                && let Some(disk_text) = self.provider.read_to_string(&key)
            {
                self.workspace_index
                    .upsert_file(key.clone(), path_to_uri(&key), &disk_text);
                self.cached_checks.remove(&key);
                self.last_good_dots.remove(&key);
            }
            if is_open {
                self.check_and_publish(&key)?;
                already_checked.insert(key.clone());
            } else if !is_deleted
                && let Ok((_, prog)) = self.workspace.load_project(&key, &self.provider, None)
            {
                self.register_program_live_spans(&prog);
            }

            let new_iface_hash = self.workspace.cached_interface_hash(&key);
            if is_open
                && !force_recheck_deps
                && !had_published_dep_diags
                && old_iface_hash.is_some()
                && old_iface_hash == new_iface_hash
            {
                continue;
            }
            self.invalidate_closed_affected_caches(&key);

            for dep in dependents {
                if !already_checked.contains(&dep) && dep_seen.insert(dep.clone()) {
                    dep_targets.push(dep);
                }
            }
        }

        dep_targets.retain(|p| !already_checked.contains(p));
        self.recheck_targets(&dep_targets)
    }

    fn invalidate_closed_affected_caches(&mut self, key: &Path) {
        for affected in self.workspace.affected_files(key) {
            if !self.open_docs.contains_key(&affected) {
                self.cached_checks.remove(&affected);
                self.last_good_dots.remove(&affected);
            }
        }
    }

    fn reload_and_recheck_file(&mut self, key: &Path) -> io::Result<()> {
        let old_iface_hash = self.workspace.cached_interface_hash(key);
        let dependents = self.collect_affected_open_docs(key, false);
        self.workspace.invalidate(key);

        if self.open_docs.contains_key(key) {
            self.check_and_publish(key)?;
        } else {
            self.cached_checks.remove(key);
            self.last_good_dots.remove(key);
            if let Ok((_, prog)) = self.workspace.load_project(key, &self.provider, None) {
                self.register_program_live_spans(&prog);
            }
        }

        if old_iface_hash.is_some() && old_iface_hash == self.workspace.cached_interface_hash(key) {
            return Ok(());
        }
        self.invalidate_closed_affected_caches(key);
        self.recheck_targets(&dependents)
    }

    fn collect_affected_open_docs(&self, key: &Path, include_self: bool) -> Vec<PathBuf> {
        let mut targets = Vec::new();
        let mut seen = HashSet::new();
        if include_self && self.open_docs.contains_key(key) && seen.insert(key.to_path_buf()) {
            targets.push(key.to_path_buf());
        }
        for affected in self.workspace.affected_files(key) {
            if (include_self || affected != key)
                && self.open_docs.contains_key(&affected)
                && seen.insert(affected.clone())
            {
                targets.push(affected);
            }
        }
        targets
    }

    fn recheck_all_open_docs(&mut self) -> io::Result<()> {
        self.cached_checks
            .retain(|p, _| self.open_docs.contains_key(p));
        self.last_good_dots
            .retain(|p, _| self.open_docs.contains_key(p));
        let mut targets: Vec<PathBuf> = self.open_docs.keys().cloned().collect();
        targets.sort();
        for p in &targets {
            self.workspace.invalidate(p);
        }
        self.recheck_targets(&targets)
    }

    fn recheck_targets(&mut self, targets: &[PathBuf]) -> io::Result<()> {
        for path in targets {
            self.check_and_publish(path)?;
        }
        Ok(())
    }

    pub(crate) fn record_last_good_dots(
        &mut self,
        key: &Path,
        entry_file: FileId,
        checked: &CheckedProgram,
    ) {
        if checked.dot_targets.is_empty() {
            return;
        }
        let has_entry_errors = checked
            .diagnostics
            .iter()
            .any(|d| d.severity.is_error() && d.span.file == entry_file);
        if has_entry_errors && self.last_good_dots.contains_key(key) {
            return;
        }
        if let Some(file) = self.workspace.source_db().get(entry_file) {
            self.last_good_dots.insert(
                key.to_path_buf(),
                LastGoodDotCache {
                    file_id: entry_file,
                    text: file.text.clone(),
                    dot_targets: checked.dot_targets.clone(),
                },
            );
        }
    }

    pub(crate) fn ensure_checked(&mut self, path: &Path) -> Option<PathBuf> {
        let key = self.canonical_key(path);
        if self.cached_checks.contains_key(&key) {
            return Some(key);
        }
        let (config, program) = self
            .workspace
            .load_project(&key, &self.provider, None)
            .ok()?;
        let dep_versions = self.register_program_live_spans(&program);
        let entry_file = program.entry_file;
        let checked = check_program_with_options(&program, &self.check_options);
        self.record_last_good_dots(&key, entry_file, &checked);
        let cached = build_cached_check(&config, &program, dep_versions, checked);
        self.cached_checks.insert(key.clone(), cached);
        self.prune_live_span_versions();
        Some(key)
    }

    pub(crate) fn ensure_workspace_dependents_checked(&mut self, target_key: &Path, def_span: Span) {
        let provider = &self.provider;
        let use_physical_fs = self.use_physical_fs;
        self.workspace_index.ensure_scanned(
            &self.workspace_roots,
            &self.open_docs,
            &self.overlay_texts,
            use_physical_fs,
            |p| canonical_key_with_provider(provider, p),
        );

        let sym_name = self
            .live_spans
            .symbol_name_for_live_span(def_span)
            .map(str::to_string)
            .or_else(|| {
                let f = self.workspace.source_db().get(def_span.file)?;
                f.text.get(def_span.start..def_span.end).map(str::to_string)
            });

        let candidates = self.workspace_index.candidate_closed_files_for_references(
            target_key,
            sym_name.as_deref(),
            &self.open_docs,
        );
        for cand in candidates {
            let _ = self.ensure_checked(&cand);
        }
    }

    fn check_and_publish(&mut self, path: &Path) -> io::Result<()> {
        let uri = self.uri_for_path(path);
        match self.workspace.load_project(path, &self.provider, None) {
            Ok((config, program)) => {
                self.register_program_live_spans(&program);
                let epoch = self.worker.submit(
                    path.to_path_buf(),
                    config,
                    program,
                    self.check_options,
                );
                self.pending_jobs.insert(path.to_path_buf(), epoch);
                Ok(())
            }
            Err(err) => {
                self.worker.cancel_file(path);
                self.pending_jobs.remove(path);
                self.cached_checks.remove(path);
                let diag = LspDiagnostic {
                    range: Range::new(Position::new(0, 0), Position::new(0, 0)),
                    severity: Some(DiagnosticSeverity::ERROR),
                    code: Some(NumberOrString::String("workspace_error".to_string())),
                    source: Some("neo".to_string()),
                    message: err.to_string(),
                    ..Default::default()
                };
                self.publish_diagnostics(&uri, vec![diag])?;
                self.update_published_dep_uris(path, HashSet::new())
            }
        }
    }
}
