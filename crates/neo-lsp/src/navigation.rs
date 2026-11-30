use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::Path;

use lsp_types::{
    DocumentHighlight, DocumentHighlightKind, Hover, HoverContents, InlayHint, InlayHintKind,
    InlayHintLabel, InlayHintTooltip, Location, MarkupContent, MarkupKind, PrepareRenameResponse,
    Range, ReferenceParams, RenameParams, TextDocumentIdentifier, TextDocumentPositionParams,
    TextEdit, WorkspaceEdit,
};
use neo_diag::{FileId, Span};
use neo_syntax::Keyword;
use neo_workspace::SourceProvider;
use serde::Deserialize;

use crate::convert::{
    location, offset_from_position, parse_uri, position_from_offset, range_from_span,
};
use crate::server::{CachedFileCheck, LspServer};
use crate::uri::{lsp_uri_to_path, path_to_uri};

/// Permissive `textDocument/inlayHint` params allowing clients to omit `range`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct InlayHintRequestParams {
    pub(crate) text_document: TextDocumentIdentifier,
    #[serde(default)]
    pub(crate) range: Option<Range>,
}

/// Returns whether `name` is a valid non-keyword Neo identifier suitable for rename or imports.
pub(crate) fn is_valid_neo_ident(name: &str) -> bool {
    if name.is_empty() || name == "__defaultClock" {
        return false;
    }
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
        && Keyword::from_ident(name).is_none()
}

fn span_contains_offset(span: Span, file_id: FileId, offset: usize) -> bool {
    span.file == file_id && span.start <= offset && offset <= span.end
}

fn span_match_key(span: Span, offset: usize) -> (usize, usize) {
    (usize::from(offset == span.end), span.len())
}

impl<W: Write, P: SourceProvider> LspServer<W, P> {
    pub(crate) fn handle_definition(
        &mut self,
        params: TextDocumentPositionParams,
    ) -> Option<Location> {
        let path = lsp_uri_to_path(params.text_document.uri.as_str())?;
        let key = self.ensure_checked(&path)?;
        let cached = self.cached_checks.get(&key)?;
        let db = self.workspace.source_db();
        let file = db.get(cached.file_id)?;
        let offset = offset_from_position(file, params.position);

        let sym_ref = cached
            .checked
            .references
            .iter()
            .filter(|r| span_contains_offset(r.use_span, cached.file_id, offset))
            .min_by_key(|r| span_match_key(r.use_span, offset))?;

        let live_def_span = self
            .live_spans
            .resolve_live_span(sym_ref.def_span, &cached.dep_versions);
        let def_file = db.get(live_def_span.file)?;

        let def_uri = def_file
            .path
            .as_deref()
            .map(|p| self.uri_for_path(p))
            .unwrap_or_else(|| path_to_uri(Path::new(&def_file.name)));

        location(&def_uri, range_from_span(def_file, live_def_span))
    }

    pub(crate) fn handle_hover(&mut self, params: TextDocumentPositionParams) -> Option<Hover> {
        let path = lsp_uri_to_path(params.text_document.uri.as_str())?;
        let key = self.ensure_checked(&path)?;
        let cached = self.cached_checks.get(&key)?;
        let file = self.workspace.source_db().get(cached.file_id)?;
        let offset = offset_from_position(file, params.position);

        let hover = cached
            .checked
            .hovers
            .iter()
            .filter(|h| span_contains_offset(h.span, cached.file_id, offset))
            .min_by_key(|h| span_match_key(h.span, offset))?;

        let value = if hover.detail.is_empty() {
            format!("```neo\n{}\n```", hover.title)
        } else {
            format!("```neo\n{}\n```\n\n{}", hover.title, hover.detail)
        };

        Some(Hover {
            contents: HoverContents::Markup(MarkupContent {
                kind: MarkupKind::Markdown,
                value,
            }),
            range: Some(range_from_span(file, hover.span)),
        })
    }

    pub(crate) fn handle_references(&mut self, params: ReferenceParams) -> Vec<Location> {
        let pos = params.text_document_position;
        let Some(path) = lsp_uri_to_path(pos.text_document.uri.as_str()) else {
            return Vec::new();
        };
        let Some(key) = self.ensure_checked(&path) else {
            return Vec::new();
        };
        let Some(cached) = self.cached_checks.get(&key) else {
            return Vec::new();
        };
        let Some(file) = self.workspace.source_db().get(cached.file_id) else {
            return Vec::new();
        };
        let offset = offset_from_position(file, pos.position);
        let Some((def_span, _)) = self.resolve_symbol_at_position(cached, offset) else {
            return Vec::new();
        };

        self.ensure_workspace_dependents_checked(&key, def_span);
        let db = self.workspace.source_db();

        let mut spans =
            self.collect_live_reference_spans(def_span, params.context.include_declaration);
        spans.sort_by_key(|s| (s.file, s.start, s.end));

        spans
            .into_iter()
            .filter_map(|span| {
                let target_file = db.get(span.file)?;
                let target_uri = target_file
                    .path
                    .as_deref()
                    .map(|p| self.uri_for_path(p))
                    .unwrap_or_else(|| path_to_uri(Path::new(&target_file.name)));
                location(&target_uri, range_from_span(target_file, span))
            })
            .collect()
    }

    pub(crate) fn handle_document_highlight(
        &mut self,
        params: TextDocumentPositionParams,
    ) -> Vec<DocumentHighlight> {
        let Some(path) = lsp_uri_to_path(params.text_document.uri.as_str()) else {
            return Vec::new();
        };
        let Some(key) = self.ensure_checked(&path) else {
            return Vec::new();
        };
        let Some(cached) = self.cached_checks.get(&key) else {
            return Vec::new();
        };
        let Some(file) = self.workspace.source_db().get(cached.file_id) else {
            return Vec::new();
        };
        let offset = offset_from_position(file, params.position);
        let Some((def_span, _)) = self.resolve_symbol_at_position(cached, offset) else {
            return Vec::new();
        };

        let file_id = cached.file_id;
        let mut seen: HashSet<(usize, usize)> = HashSet::new();
        let mut highlights: Vec<(usize, usize, DocumentHighlightKind)> = Vec::new();

        if def_span.file == file_id && seen.insert((def_span.start, def_span.end)) {
            highlights.push((def_span.start, def_span.end, DocumentHighlightKind::WRITE));
        }
        for sym_ref in &cached.checked.references {
            let resolved_def = self
                .live_spans
                .resolve_live_span(sym_ref.def_span, &cached.dep_versions);
            if resolved_def == def_span
                && sym_ref.use_span.file == file_id
                && seen.insert((sym_ref.use_span.start, sym_ref.use_span.end))
            {
                highlights.push((
                    sym_ref.use_span.start,
                    sym_ref.use_span.end,
                    DocumentHighlightKind::READ,
                ));
            }
        }
        highlights.sort_by_key(|&(s, e, _)| (s, e));

        highlights
            .into_iter()
            .map(|(start, end, kind)| DocumentHighlight {
                range: range_from_span(file, Span::new(file_id, start, end)),
                kind: Some(kind),
            })
            .collect()
    }

    pub(crate) fn handle_prepare_rename(
        &mut self,
        params: TextDocumentPositionParams,
    ) -> Option<PrepareRenameResponse> {
        let path = lsp_uri_to_path(params.text_document.uri.as_str())?;
        let key = self.ensure_checked(&path)?;
        let cached = self.cached_checks.get(&key)?;
        let file = self.workspace.source_db().get(cached.file_id)?;
        let offset = offset_from_position(file, params.position);
        let (_, cursor_span) = self.resolve_symbol_at_position(cached, offset)?;
        let placeholder = file.text.get(cursor_span.start..cursor_span.end)?;
        if !is_valid_neo_ident(placeholder) {
            return None;
        }
        Some(PrepareRenameResponse::RangeWithPlaceholder {
            range: range_from_span(file, cursor_span),
            placeholder: placeholder.to_string(),
        })
    }

    pub(crate) fn handle_rename(
        &mut self,
        params: RenameParams,
    ) -> Result<Option<WorkspaceEdit>, String> {
        if !is_valid_neo_ident(&params.new_name) {
            return Err(format!("`{}` is not a valid Neo identifier", params.new_name));
        }
        let pos = params.text_document_position;
        let Some(path) = lsp_uri_to_path(pos.text_document.uri.as_str()) else {
            return Ok(None);
        };
        let Some(key) = self.ensure_checked(&path) else {
            return Ok(None);
        };
        let Some(cached) = self.cached_checks.get(&key) else {
            return Ok(None);
        };
        let Some(file) = self.workspace.source_db().get(cached.file_id) else {
            return Ok(None);
        };
        let offset = offset_from_position(file, pos.position);
        let Some((def_span, _)) = self.resolve_symbol_at_position(cached, offset) else {
            return Ok(None);
        };

        self.ensure_workspace_dependents_checked(&key, def_span);
        let db = self.workspace.source_db();

        let mut by_file: HashMap<FileId, Vec<Span>> = HashMap::new();
        for span in self.collect_live_reference_spans(def_span, true) {
            by_file.entry(span.file).or_default().push(span);
        }

        #[allow(clippy::mutable_key_type)]
        let mut changes = HashMap::new();
        for (fid, mut spans) in by_file {
            let Some(target_file) = db.get(fid) else {
                continue;
            };
            spans.sort_by_key(|s| (s.start, s.end));
            let target_uri_str = target_file
                .path
                .as_deref()
                .map(|p| self.uri_for_path(p))
                .unwrap_or_else(|| path_to_uri(Path::new(&target_file.name)));
            let Some(target_uri) = parse_uri(&target_uri_str) else {
                continue;
            };
            let edits = spans
                .into_iter()
                .map(|sp| TextEdit::new(range_from_span(target_file, sp), params.new_name.clone()))
                .collect();
            changes.insert(target_uri, edits);
        }

        Ok(Some(WorkspaceEdit {
            changes: Some(changes),
            ..Default::default()
        }))
    }

    pub(crate) fn handle_inlay_hint(&mut self, params: InlayHintRequestParams) -> Vec<InlayHint> {
        if !self.inlay_hints_enabled {
            return Vec::new();
        }
        let Some(path) = lsp_uri_to_path(params.text_document.uri.as_str()) else {
            return Vec::new();
        };
        let Some(key) = self.ensure_checked(&path) else {
            return Vec::new();
        };
        let Some(cached) = self.cached_checks.get(&key) else {
            return Vec::new();
        };
        let Some(file) = self.workspace.source_db().get(cached.file_id) else {
            return Vec::new();
        };

        let range_bounds = params
            .range
            .map(|r| (offset_from_position(file, r.start), offset_from_position(file, r.end)));

        let mut seen_ends: HashSet<usize> = HashSet::new();
        let mut hints = Vec::new();
        for hint in &cached.checked.inlay_hints {
            if hint.span.file != cached.file_id {
                continue;
            }
            if let Some((start_off, end_off)) = range_bounds
                && (hint.span.end < start_off || hint.span.start > end_off)
            {
                continue;
            }
            if !seen_ends.insert(hint.span.end) {
                continue;
            }
            hints.push(InlayHint {
                position: position_from_offset(file, hint.span.end),
                label: InlayHintLabel::String(hint.label.clone()),
                kind: Some(InlayHintKind::TYPE),
                text_edits: None,
                tooltip: hint.tooltip.clone().map(InlayHintTooltip::String),
                padding_left: Some(false),
                padding_right: Some(false),
                data: None,
            });
        }

        hints
    }

    fn resolve_symbol_at_position(
        &self,
        cached: &CachedFileCheck,
        offset: usize,
    ) -> Option<(Span, Span)> {
        let file_id = cached.file_id;

        if let Some(sym_ref) = cached
            .checked
            .references
            .iter()
            .filter(|r| span_contains_offset(r.use_span, file_id, offset))
            .min_by_key(|r| span_match_key(r.use_span, offset))
        {
            return Some((
                self.live_spans
                    .resolve_live_span(sym_ref.def_span, &cached.dep_versions),
                sym_ref.use_span,
            ));
        }

        if let Some(table) = cached.checked.file_symbols.get(&file_id)
            && let Some(info) = table
                .declarations
                .values()
                .filter(|info| span_contains_offset(info.name_span, file_id, offset))
                .min_by_key(|info| span_match_key(info.name_span, offset))
        {
            let live = self
                .live_spans
                .resolve_live_span(info.name_span, &cached.dep_versions);
            return Some((live, live));
        }

        self.cached_checks
            .values()
            .flat_map(|entry| {
                entry.checked.references.iter().map(|r| {
                    self.live_spans
                        .resolve_live_span(r.def_span, &entry.dep_versions)
                })
            })
            .filter(|&d| span_contains_offset(d, file_id, offset))
            .min_by_key(|&d| span_match_key(d, offset))
            .map(|live_def| (live_def, live_def))
    }

    fn collect_live_reference_spans(
        &self,
        def_span: Span,
        include_declaration: bool,
    ) -> Vec<Span> {
        let mut seen: HashSet<(FileId, usize, usize)> = HashSet::new();
        let mut spans: Vec<Span> = Vec::new();

        if include_declaration && seen.insert((def_span.file, def_span.start, def_span.end)) {
            spans.push(def_span);
        }

        for entry in self.cached_checks.values() {
            for sym_ref in &entry.checked.references {
                let resolved_def = self
                    .live_spans
                    .resolve_live_span(sym_ref.def_span, &entry.dep_versions);
                let resolved_use = self
                    .live_spans
                    .resolve_live_span(sym_ref.use_span, &entry.dep_versions);
                if resolved_def == def_span
                    && self
                        .live_spans
                        .is_version_live(resolved_use.file, &entry.dep_versions)
                    && seen.insert((resolved_use.file, resolved_use.start, resolved_use.end))
                {
                    spans.push(resolved_use);
                }
            }
        }

        spans
    }
}
