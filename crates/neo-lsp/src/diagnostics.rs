use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use lsp_types::notification::{Notification as LspNotification, PublishDiagnostics};
use lsp_types::{Diagnostic as LspDiagnostic, DiagnosticRelatedInformation, NumberOrString};
use neo_diag::{Diagnostic, FileId, Span};
use neo_workspace::{LoadedProgram, SourceProvider};
use serde_json::json;

use crate::convert::{location, range_from_span, severity_to_lsp};
use crate::server::{LspServer, build_cached_check};
use crate::uri::path_to_uri;
use crate::worker::CheckOutput;

impl<W: Write, P: SourceProvider> LspServer<W, P> {
    pub(crate) fn apply_check_output(&mut self, output: CheckOutput) -> io::Result<()> {
        let CheckOutput {
            epoch,
            key,
            config,
            program,
            checked,
        } = output;
        if self.pending_jobs.get(&key).copied() != Some(epoch) {
            return Ok(());
        }
        self.pending_jobs.remove(&key);
        let Some(checked) = checked else {
            return Ok(());
        };
        if !self.open_docs.contains_key(&key) {
            return Ok(());
        }

        let path = key.as_path();
        let uri = self.uri_for_path(path);
        let entry_file = program.entry_file;

        let mut diags_by_file: HashMap<FileId, Vec<&Diagnostic>> = HashMap::new();
        for diag in &checked.diagnostics {
            diags_by_file.entry(diag.span.file).or_default().push(diag);
        }

        // 1. Direct diagnostics on the open entry file.
        let mut entry_diags: Vec<LspDiagnostic> = diags_by_file
            .get(&entry_file)
            .map(|list| self.convert_diagnostics_slice(list, entry_file))
            .unwrap_or_default();
        let mut entry_has_errors = diags_by_file
            .get(&entry_file)
            .is_some_and(|list| list.iter().any(|d| d.severity.is_error()));

        // 2. Project `circular_import` diagnostics whose primary span is in another file
        //    onto `entry_file` whenever `related` contains a span in `entry_file`.
        for diag in &checked.diagnostics {
            if diag.code == "circular_import" && diag.span.file != entry_file {
                for rel in &diag.related {
                    if rel.span.file == entry_file {
                        let mut projected =
                            Diagnostic::error("circular_import", rel.span, diag.message.clone())
                                .with_related(diag.span, "cycle closes here");
                        for other_rel in &diag.related {
                            if other_rel.span != rel.span {
                                projected = projected
                                    .with_related(other_rel.span, other_rel.message.clone());
                            }
                        }
                        if let Some(lsp_diag) =
                            self.convert_single_diagnostic(&projected, entry_file)
                        {
                            entry_diags.push(lsp_diag);
                            entry_has_errors = true;
                        }
                    }
                }
            }
        }

        // 3. Collect diagnostics for closed imported files.
        let mut new_dep_paths: HashSet<PathBuf> = HashSet::new();
        let mut closed_dep_publishes: Vec<(String, Vec<LspDiagnostic>)> = Vec::new();
        let mut closed_error_deps: Vec<(FileId, Vec<&Diagnostic>)> = Vec::new();

        let mut other_file_ids: Vec<FileId> = diags_by_file
            .keys()
            .copied()
            .filter(|&fid| fid != entry_file)
            .collect();
        other_file_ids.sort();

        for dep_fid in other_file_ids {
            let Some(dep_path) = self.file_id_to_canonical_path(dep_fid, &program) else {
                continue;
            };
            if dep_path == path || self.open_docs.contains_key(&dep_path) {
                continue;
            }
            let Some(dep_list) = diags_by_file.get(&dep_fid) else {
                continue;
            };
            let dep_lsp_diags = self.convert_diagnostics_slice(dep_list, dep_fid);
            if dep_lsp_diags.is_empty() {
                continue;
            }
            let dep_errors: Vec<&Diagnostic> = dep_list
                .iter()
                .copied()
                .filter(|d| d.severity.is_error())
                .collect();
            if !dep_errors.is_empty() {
                closed_error_deps.push((dep_fid, dep_errors));
            }
            let dep_uri = self.uri_for_path(&dep_path);
            new_dep_paths.insert(dep_path);
            closed_dep_publishes.push((dep_uri, dep_lsp_diags));
        }

        // 4. If `entry_file` itself has 0 direct errors, emit a summary diagnostic on its
        //    `import` statement for each closed imported file that has errors.
        if !entry_has_errors && !closed_error_deps.is_empty() {
            let db = self.workspace.source_db();
            for (dep_fid, dep_errors) in closed_error_deps {
                let import_span = find_import_span_for_dep(&program, entry_file, dep_fid)
                    .unwrap_or_else(|| Span::point(entry_file, 0));
                let dep_name = db
                    .get(dep_fid)
                    .map(|f| f.name.as_str())
                    .unwrap_or("imported module");
                let mut summary = Diagnostic::error(
                    "imported_module_error",
                    import_span,
                    format!(
                        "imported module has errors (`{dep_name}`): {}",
                        dep_errors[0].message
                    ),
                );
                for err in &dep_errors {
                    summary = summary.with_related(err.span, err.message.clone());
                }
                if let Some(lsp_diag) = self.convert_single_diagnostic(&summary, entry_file) {
                    entry_diags.push(lsp_diag);
                }
            }
        }

        self.record_last_good_dots(path, entry_file, &checked);
        let dep_versions = self.register_program_live_spans(&program);
        let cached = build_cached_check(&config, &program, dep_versions, checked);
        self.cached_checks.insert(path.to_path_buf(), cached);

        self.publish_diagnostics(&uri, entry_diags)?;
        for (dep_uri, dep_diags) in closed_dep_publishes {
            self.publish_diagnostics(&dep_uri, dep_diags)?;
        }
        self.update_published_dep_uris(path, new_dep_paths)
    }

    pub(crate) fn update_published_dep_uris(
        &mut self,
        entry_path: &Path,
        new_deps: HashSet<PathBuf>,
    ) -> io::Result<()> {
        let prev_deps = if new_deps.is_empty() {
            self.published_dep_uris
                .remove(entry_path)
                .unwrap_or_default()
        } else {
            self.published_dep_uris
                .insert(entry_path.to_path_buf(), new_deps.clone())
                .unwrap_or_default()
        };

        let mut to_clear: Vec<PathBuf> = prev_deps
            .into_iter()
            .filter(|old_dep| {
                !new_deps.contains(old_dep)
                    && !self.open_docs.contains_key(old_dep)
                    && !self
                        .published_dep_uris
                        .values()
                        .any(|set| set.contains(old_dep))
            })
            .collect();
        to_clear.sort();

        for dep_path in to_clear {
            let dep_uri = self.uri_for_path(&dep_path);
            self.publish_diagnostics(&dep_uri, Vec::new())?;
        }
        Ok(())
    }

    pub(crate) fn publish_diagnostics(
        &mut self,
        uri: &str,
        diagnostics: Vec<LspDiagnostic>,
    ) -> io::Result<()> {
        // Echo the client's exact URI string (including unencoded UTF-8 URIs when sent by clients).
        self.send_notification(
            PublishDiagnostics::METHOD,
            json!({ "uri": uri, "diagnostics": diagnostics }),
        )
    }

    fn convert_diagnostics_slice(
        &self,
        diagnostics: &[&Diagnostic],
        target_file: FileId,
    ) -> Vec<LspDiagnostic> {
        diagnostics
            .iter()
            .filter(|diag| diag.span.file == target_file)
            .filter_map(|diag| self.convert_single_diagnostic(diag, target_file))
            .collect()
    }

    fn convert_single_diagnostic(
        &self,
        diag: &Diagnostic,
        target_file: FileId,
    ) -> Option<LspDiagnostic> {
        let db = self.workspace.source_db();
        let file = db.get(target_file)?;

        let related_information = if self.supports_related_info && !diag.related.is_empty() {
            let list: Vec<DiagnosticRelatedInformation> = diag
                .related
                .iter()
                .filter_map(|rel| {
                    let rel_file = db.get(rel.span.file)?;
                    let rel_uri = rel_file
                        .path
                        .as_deref()
                        .map(|p| self.uri_for_path(p))
                        .unwrap_or_else(|| path_to_uri(Path::new(&rel_file.name)));
                    Some(DiagnosticRelatedInformation {
                        location: location(&rel_uri, range_from_span(rel_file, rel.span))?,
                        message: rel.message.clone(),
                    })
                })
                .collect();
            (!list.is_empty()).then_some(list)
        } else {
            None
        };

        let mut message = diag.message.clone();
        for note in &diag.notes {
            message.push_str("\nnote: ");
            message.push_str(note);
        }

        Some(LspDiagnostic {
            range: range_from_span(file, diag.span),
            severity: Some(severity_to_lsp(diag.severity)),
            code: Some(NumberOrString::String(diag.code.to_string())),
            source: Some("neo".to_string()),
            message,
            related_information,
            ..Default::default()
        })
    }
}

fn find_import_span_for_dep(
    program: &LoadedProgram,
    entry_file: FileId,
    target_fid: FileId,
) -> Option<Span> {
    let entry_unit = program.files.get(&entry_file)?;
    for (import_idx, import_decl) in entry_unit.ast.imports.iter().enumerate() {
        if let Some(Ok(direct_target)) = program.resolved_imports.get(&(entry_file, import_idx))
            && is_file_reachable(program, *direct_target, target_fid)
        {
            return Some(import_decl.span);
        }
    }
    entry_unit.ast.imports.first().map(|imp| imp.span)
}

fn is_file_reachable(program: &LoadedProgram, start: FileId, target: FileId) -> bool {
    if start == target {
        return true;
    }
    let mut visited = HashSet::from([start]);
    let mut queue = VecDeque::from([start]);
    while let Some(curr) = queue.pop_front() {
        let Some(unit) = program.files.get(&curr) else {
            continue;
        };
        for import_idx in 0..unit.ast.imports.len() {
            if let Some(Ok(next)) = program.resolved_imports.get(&(curr, import_idx)) {
                if *next == target {
                    return true;
                }
                if visited.insert(*next) {
                    queue.push_back(*next);
                }
            }
        }
    }
    false
}
