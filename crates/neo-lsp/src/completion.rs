use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};

use lsp_types::{CompletionItem, CompletionItemKind, TextDocumentPositionParams};
use neo_check::{CompletionItemInfo, CompletionKind, DotTargetInfo, SymbolKind};
use neo_diag::{FileId, SourceFile, Span};
use neo_syntax::{
    CompletionContext, Keyword, SourceFileAst, TopLevelItem, completion_context, parse_file,
};
use neo_workspace::{
    SourceProvider, normalize_lexical_path, resolve_import_dir, resolve_import_path,
};

use crate::convert::{
    completion_item, completion_item_from_info, completion_kind_to_lsp, keyword_completion,
    offset_from_position,
};
use crate::navigation::is_valid_neo_ident;
use crate::server::{CachedFileCheck, LspServer};
use crate::uri::lsp_uri_to_path;
use crate::workspace_index::is_ignored_dir_name;

const BUILTIN_COMPLETIONS: &[(&str, CompletionKind, &str)] = &[
    ("Bits", CompletionKind::Type, "Bits(w: UInt) -> LogicType"),
    ("Int", CompletionKind::Type, "Int(w: UInt) -> LogicType"),
    ("UInt", CompletionKind::Type, "compile-time unsigned integer (>= 0)"),
    ("Bool", CompletionKind::Type, "compile-time boolean"),
    ("LogicType", CompletionKind::Type, "compile-time hardware type"),
    ("Array", CompletionKind::Type, "Array(T: LogicType, n: UInt)"),
    ("Tuple", CompletionKind::Type, "Tuple(T0, ...)"),
    ("Option", CompletionKind::Type, "Option(T: LogicType)"),
    ("Decoupled", CompletionKind::Interface, "Decoupled(T: LogicType, clk: Clock)"),
    ("Clock", CompletionKind::Type, "compile-time clock (parameter type)"),
    ("Timing", CompletionKind::Type, "Timing(clk: Clock)"),
    ("Dynamic", CompletionKind::Function, "Dynamic(clk: Clock) -> Timing"),
    ("clog2", CompletionKind::Function, "clog2(n: UInt) -> UInt"),
    (
        "Reg",
        CompletionKind::Function,
        "Reg(x, cycles: n) -> register delay (1 cycle by default)",
    ),
    (
        "assert",
        CompletionKind::Function,
        "assert(condition, message) in seq",
    ),
    (
        "assume",
        CompletionKind::Function,
        "assume(condition, message) in seq",
    ),
    (
        "cover",
        CompletionKind::Function,
        "cover(condition, message) in seq",
    ),
    ("connect", CompletionKind::Function, "connect(a, b)"),
    ("true", CompletionKind::Keyword, "Bool literal"),
    ("false", CompletionKind::Keyword, "Bool literal"),
];

const fn symbol_kind_to_completion_kind(kind: SymbolKind) -> CompletionKind {
    match kind {
        SymbolKind::Module => CompletionKind::Module,
        SymbolKind::Binding => CompletionKind::Variable,
        SymbolKind::Enum => CompletionKind::Enum,
        SymbolKind::Interface => CompletionKind::Interface,
        SymbolKind::Struct => CompletionKind::Struct,
        SymbolKind::Union => CompletionKind::Union,
        SymbolKind::ImportAlias => CompletionKind::Variable,
    }
}

fn is_type_symbol_kind(kind: SymbolKind) -> bool {
    matches!(
        kind,
        SymbolKind::Struct | SymbolKind::Enum | SymbolKind::Union | SymbolKind::Interface
    )
}

fn enclosing_top_level_span(ast: &SourceFileAst, offset: usize) -> Option<Span> {
    ast.items
        .iter()
        .map(TopLevelItem::span)
        .find(|s| s.start <= offset && offset <= s.end)
}

fn is_valid_import_segment(name: &str) -> bool {
    is_valid_neo_ident(name) && !matches!(name, "self" | "super")
}

impl<W: Write, P: SourceProvider> LspServer<W, P> {
    pub(crate) fn handle_completion(
        &mut self,
        params: TextDocumentPositionParams,
    ) -> Vec<CompletionItem> {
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

        let offset = offset_from_position(file, params.position).min(file.text.len());
        match completion_context(cached.file_id, &file.text, offset) {
            CompletionContext::None | CompletionContext::ImportSuppress => Vec::new(),
            CompletionContext::Dot { receiver_end } => self
                .find_dot_completion_members(
                    &key,
                    cached.file_id,
                    &file.text,
                    &cached.checked.dot_targets,
                    receiver_end,
                )
                .unwrap_or_default()
                .into_iter()
                .map(completion_item_from_info)
                .collect(),
            CompletionContext::ImportPath { segments } => {
                self.complete_import_path(&key, &cached.root_dir, &segments)
            }
            CompletionContext::ImportGroupItem {
                segments,
                already_imported,
            } => self.complete_import_group(&key, &cached.root_dir, &segments, &already_imported),
            CompletionContext::ImportAfterItem => {
                vec![keyword_completion("as", "alias imported symbol")]
            }
            CompletionContext::TypeAnnotation => complete_type_annotations(cached),
            CompletionContext::General => complete_general(cached, file, offset),
        }
    }

    fn complete_import_group(
        &self,
        current_file_path: &Path,
        root_dir: &Path,
        segments: &[String],
        already_imported: &[String],
    ) -> Vec<CompletionItem> {
        let canon_current = self.canonicalize_for_import(current_file_path);
        let mut seen: HashSet<String> = already_imported.iter().cloned().collect();
        let mut items = Vec::new();
        self.collect_exported_file_items(
            current_file_path,
            &canon_current,
            root_dir,
            segments,
            &mut seen,
            &mut items,
        );
        items
    }

    fn complete_import_path(
        &self,
        current_file_path: &Path,
        root_dir: &Path,
        segments: &[String],
    ) -> Vec<CompletionItem> {
        let canon_current = self.canonicalize_for_import(current_file_path);
        let mut items = Vec::new();
        let mut seen = HashSet::new();

        if !segments.is_empty() {
            self.collect_exported_file_items(
                current_file_path,
                &canon_current,
                root_dir,
                segments,
                &mut seen,
                &mut items,
            );
        }

        if let Some((dir_path, allow_self, allow_super)) =
            resolve_import_dir(current_file_path, root_dir, segments, &self.provider)
        {
            let known_paths = self
                .overlay_texts
                .keys()
                .map(PathBuf::as_path)
                .chain(self.workspace_index.file_paths());
            for item in list_module_dir_completions(
                &dir_path,
                Some(&canon_current),
                known_paths,
                self.use_physical_fs,
            ) {
                if seen.insert(item.label.clone()) {
                    items.push(item);
                }
            }
            if allow_self && seen.insert("self".to_string()) {
                items.push(keyword_completion("self", "current directory"));
            }
            if allow_super && seen.insert("super".to_string()) {
                items.push(keyword_completion("super", "parent directory"));
            }
        }

        items
    }

    fn canonicalize_for_import(&self, path: &Path) -> PathBuf {
        self.provider
            .canonicalize(path)
            .unwrap_or_else(|| normalize_lexical_path(path))
    }

    fn collect_exported_file_items(
        &self,
        current_file_path: &Path,
        canon_current: &Path,
        root_dir: &Path,
        segments: &[String],
        seen: &mut HashSet<String>,
        items: &mut Vec<CompletionItem>,
    ) {
        let Ok(target_path) =
            resolve_import_path(current_file_path, root_dir, segments, &self.provider)
        else {
            return;
        };
        if target_path == canon_current {
            return;
        }
        let Some(text) = self.provider.read_to_string(&target_path) else {
            return;
        };
        let parsed = parse_file(FileId(0), &text);
        for item in parsed.ast.items.iter().filter(|i| i.is_public()) {
            let name = item.name().name.clone();
            if seen.insert(name.clone()) {
                let kind = match item {
                    TopLevelItem::Module(_) => CompletionItemKind::MODULE,
                    TopLevelItem::Struct(_) | TopLevelItem::Union(_) => CompletionItemKind::STRUCT,
                    TopLevelItem::Binding(_) => CompletionItemKind::CONSTANT,
                    TopLevelItem::Enum(_) => CompletionItemKind::ENUM,
                    TopLevelItem::Interface(_) => CompletionItemKind::INTERFACE,
                };
                items.push(completion_item(name, kind, Some("pub".to_string())));
            }
        }
        for imp in parsed.ast.imports.iter().filter(|imp| imp.is_public) {
            for it in &imp.items {
                let name = it.local_name().name.clone();
                if seen.insert(name.clone()) {
                    items.push(completion_item(
                        name,
                        CompletionItemKind::VARIABLE,
                        Some("pub re-export".to_string()),
                    ));
                }
            }
        }
    }

    fn find_dot_completion_members(
        &self,
        key: &Path,
        file_id: FileId,
        text: &str,
        current_dots: &[DotTargetInfo],
        receiver_end: usize,
    ) -> Option<Vec<CompletionItemInfo>> {
        if let Some(dt) = current_dots
            .iter()
            .filter(|dt| dt.expr_span.file == file_id && dt.expr_span.end == receiver_end)
            .min_by_key(|dt| dt.expr_span.len())
        {
            return Some(dt.members.clone());
        }

        let recv_prefix = text.get(..receiver_end).unwrap_or("");
        let ident_start = recv_prefix
            .char_indices()
            .rev()
            .find(|&(_, c)| !(c.is_ascii_alphanumeric() || c == '_'))
            .map_or(0, |(idx, c)| idx + c.len_utf8());
        let recv_ident = &recv_prefix[ident_start..receiver_end];

        if !recv_ident.is_empty() {
            if let Some(members) =
                find_dot_members_by_ident(current_dots, file_id, text, recv_ident, receiver_end)
            {
                return Some(members);
            }
            if let Some(prev) = self.last_good_dots.get(key)
                && let Some(members) = find_dot_members_by_ident(
                    &prev.dot_targets,
                    prev.file_id,
                    &prev.text,
                    recv_ident,
                    receiver_end,
                )
            {
                return Some(members);
            }
        }

        self.last_good_dots.get(key).and_then(|prev| {
            prev.dot_targets
                .iter()
                .filter(|dt| dt.expr_span.file == prev.file_id && dt.expr_span.end == receiver_end)
                .min_by_key(|dt| dt.expr_span.len())
                .map(|dt| dt.members.clone())
        })
    }
}

fn complete_type_annotations(cached: &CachedFileCheck) -> Vec<CompletionItem> {
    let mut items = Vec::new();
    let mut seen = HashSet::new();
    collect_file_symbol_completions(cached, is_type_symbol_kind, &mut seen, &mut items);

    for &(label, kind, detail) in BUILTIN_COMPLETIONS {
        if matches!(kind, CompletionKind::Type | CompletionKind::Interface)
            && seen.insert(label.to_string())
        {
            items.push(completion_item(
                label,
                completion_kind_to_lsp(kind),
                Some(detail.to_string()),
            ));
        }
    }
    items
}

fn complete_general(
    cached: &CachedFileCheck,
    file: &SourceFile,
    offset: usize,
) -> Vec<CompletionItem> {
    let mut items = Vec::new();
    let mut seen = HashSet::new();
    collect_file_symbol_completions(cached, |_| true, &mut seen, &mut items);

    if let Some(enc) = enclosing_top_level_span(&cached.ast, offset) {
        for hover in &cached.checked.hovers {
            if hover.span.file != cached.file_id
                || hover.span.start < enc.start
                || hover.span.end > enc.end
            {
                continue;
            }
            let Some(ident) = file.text.get(hover.span.start..hover.span.end) else {
                continue;
            };
            if ident.is_empty()
                || !ident
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_')
            {
                continue;
            }
            let kind = if hover.title.starts_with("input ") || hover.title.starts_with("output ") {
                CompletionKind::Port
            } else if hover.title.starts_with("provides ") || hover.title.starts_with("consumes ") {
                CompletionKind::Interface
            } else if hover.title.starts_with("mod ") {
                CompletionKind::Module
            } else if hover.title.starts_with("logic ")
                || hover.title.starts_with("reg ")
                || (hover.title.starts_with(&format!("{ident}: ")) && hover.span.start <= offset)
            {
                CompletionKind::Variable
            } else {
                continue;
            };
            if seen.insert(ident.to_string()) {
                items.push(completion_item(
                    ident,
                    completion_kind_to_lsp(kind),
                    Some(hover.title.clone()),
                ));
            }
        }
    }

    for &(label, kind, detail) in BUILTIN_COMPLETIONS {
        if seen.insert(label.to_string()) {
            items.push(completion_item(
                label,
                completion_kind_to_lsp(kind),
                Some(detail.to_string()),
            ));
        }
    }

    for &kw in Keyword::ALL {
        let label = kw.as_str();
        if seen.insert(label.to_string()) {
            items.push(keyword_completion(label, "keyword"));
        }
    }
    items
}

fn collect_file_symbol_completions(
    cached: &CachedFileCheck,
    filter: impl Fn(SymbolKind) -> bool,
    seen: &mut HashSet<String>,
    items: &mut Vec<CompletionItem>,
) {
    let Some(table) = cached.checked.file_symbols.get(&cached.file_id) else {
        return;
    };
    for name in &table.order {
        if let Some(info) = table.declarations.get(name)
            && filter(info.kind)
            && seen.insert(info.name.clone())
        {
            items.push(completion_item(
                info.name.clone(),
                completion_kind_to_lsp(symbol_kind_to_completion_kind(info.kind)),
                None,
            ));
        }
    }
    let mut import_names: Vec<&String> = table.imports.keys().collect();
    import_names.sort();
    for name in import_names {
        if let Some(info) = table.imports.get(name)
            && filter(info.kind)
            && seen.insert(info.name.clone())
        {
            items.push(completion_item(
                info.name.clone(),
                completion_kind_to_lsp(symbol_kind_to_completion_kind(info.kind)),
                Some("imported".to_string()),
            ));
        }
    }
}

fn list_module_dir_completions<'a>(
    dir: &Path,
    current_file: Option<&Path>,
    overlay_paths: impl IntoIterator<Item = &'a Path>,
    use_physical_fs: bool,
) -> Vec<CompletionItem> {
    let allow_fs = use_physical_fs && !cfg!(target_arch = "wasm32");
    let canon_dir = if allow_fs {
        std::fs::canonicalize(dir).unwrap_or_else(|_| normalize_lexical_path(dir))
    } else {
        normalize_lexical_path(dir)
    };
    let mut entries: HashMap<String, CompletionItem> = HashMap::new();
    let mut add = |name: &str, detail: &str, overwrite: bool| {
        let item = || completion_item(name, CompletionItemKind::MODULE, Some(detail.to_string()));
        if overwrite {
            entries.insert(name.to_string(), item());
        } else {
            entries.entry(name.to_string()).or_insert_with(item);
        }
    };

    if allow_fs && let Ok(read_dir) = std::fs::read_dir(&canon_dir) {
        for p in read_dir.filter_map(|e| e.ok().map(|de| de.path())) {
            let Some(fname) = p.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if p.is_dir() {
                if !is_ignored_dir_name(fname) && is_valid_import_segment(fname) {
                    add(fname, "module directory", false);
                }
            } else if let Some(stem) = fname.strip_suffix(".neo")
                && is_valid_import_segment(stem)
                && current_file.is_none_or(|cur| {
                    std::fs::canonicalize(&p).unwrap_or_else(|_| normalize_lexical_path(&p)) != cur
                })
            {
                add(stem, "module file", true);
            }
        }
    }

    for ov_path in overlay_paths {
        let Ok(rel) = ov_path.strip_prefix(&canon_dir) else {
            continue;
        };
        let mut comps = rel.components();
        let Some(first) = comps.next().and_then(|c| c.as_os_str().to_str()) else {
            continue;
        };
        if comps.next().is_none() {
            if let Some(stem) = first.strip_suffix(".neo")
                && is_valid_import_segment(stem)
                && current_file != Some(ov_path)
            {
                add(stem, "module file", false);
            }
        } else if !is_ignored_dir_name(first) && is_valid_import_segment(first) {
            add(first, "module directory", false);
        }
    }

    let mut items: Vec<CompletionItem> = entries.into_values().collect();
    items.sort_by(|a, b| a.label.cmp(&b.label));
    items
}

fn find_dot_members_by_ident(
    dots: &[DotTargetInfo],
    file_id: FileId,
    text: &str,
    recv_ident: &str,
    receiver_end: usize,
) -> Option<Vec<CompletionItemInfo>> {
    let before = dots
        .iter()
        .filter(|dt| {
            dt.expr_span.file == file_id
                && dt.expr_span.end <= receiver_end
                && text.get(dt.expr_span.start..dt.expr_span.end) == Some(recv_ident)
        })
        .max_by_key(|dt| dt.expr_span.end);
    if let Some(dt) = before {
        return Some(dt.members.clone());
    }
    dots.iter()
        .find(|dt| {
            dt.expr_span.file == file_id
                && text.get(dt.expr_span.start..dt.expr_span.end) == Some(recv_ident)
        })
        .map(|dt| dt.members.clone())
}
