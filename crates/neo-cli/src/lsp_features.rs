use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use neo_check::{CompletionItemInfo, CompletionKind};
use neo_diag::{FileId, SourceFile, Span};
use neo_syntax::{
    Keyword, ModuleIo, ParamBlock, SourceFileAst, Stmt, Symbol, Token, TokenKind, TopLevelItem,
    lex,
};
use neo_workspace::normalize_lexical_path;
use serde_json::{Value, json};

use crate::lsp::{NEO_KEYWORDS, span_to_lsp_range};

const MAX_WORKSPACE_SCAN_FILES: usize = 2000;

/// Returns whether `name` is a valid non-keyword Neo identifier suitable for rename.
pub(crate) fn is_valid_neo_ident(name: &str) -> bool {
    if name.is_empty() || name == "__defaultClock" {
        return false;
    }
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == '_') {
        return false;
    }
    if !chars.all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return false;
    }
    !NEO_KEYWORDS.contains(&name)
}

/// Formats a parameter block into `(p0: T0, p1: T1)` for symbol details / signatures.
pub(crate) fn format_param_list(params: &ParamBlock) -> String {
    if params.params.is_empty() {
        String::new()
    } else {
        let rendered: Vec<String> = params
            .params
            .iter()
            .map(|p| format!("{}: {}", p.name.name, p.ty.name))
            .collect();
        format!("({})", rendered.join(", "))
    }
}

fn safe_enclosing_span(outer: Span, inner: Span) -> Span {
    if outer.file == inner.file {
        outer.merge(inner)
    } else {
        outer
    }
}

/// Builds hierarchical LSP `DocumentSymbol` (or flat `SymbolInformation`) entries from a parsed AST.
pub(crate) fn build_document_symbols(
    file: &SourceFile,
    ast: &SourceFileAst,
    uri: &str,
    hierarchical: bool,
) -> Vec<Value> {
    if !hierarchical {
        let mut flat = Vec::new();
        for item in &ast.items {
            collect_flat_item_symbols(file, item, uri, &mut flat);
        }
        return flat;
    }

    let mut out = Vec::with_capacity(ast.items.len());
    for item in &ast.items {
        out.push(build_hierarchical_item_symbol(file, item));
    }
    out
}

fn doc_symbol_json(
    file: &SourceFile,
    name: &str,
    detail: Option<&str>,
    kind: u32,
    full_span: Span,
    sel_span: Span,
    children: Vec<Value>,
) -> Value {
    let range = span_to_lsp_range(file, safe_enclosing_span(full_span, sel_span));
    let selection_range = span_to_lsp_range(file, sel_span);
    let mut obj = serde_json::Map::new();
    obj.insert("name".to_string(), json!(name));
    if let Some(d) = detail
        && !d.is_empty()
    {
        obj.insert("detail".to_string(), json!(d));
    }
    obj.insert("kind".to_string(), json!(kind));
    obj.insert("range".to_string(), range);
    obj.insert("selectionRange".to_string(), selection_range);
    if !children.is_empty() {
        obj.insert("children".to_string(), Value::Array(children));
    }
    Value::Object(obj)
}

fn build_hierarchical_item_symbol(file: &SourceFile, item: &TopLevelItem) -> Value {
    match item {
        TopLevelItem::Module(m) => {
            let mut detail = format_param_list(&m.params);
            if m.is_top {
                detail = if detail.is_empty() {
                    "@top".to_string()
                } else {
                    format!("@top {detail}")
                };
            }
            let mut children = Vec::new();
            for io in &m.io {
                match io {
                    ModuleIo::Port {
                        is_output,
                        name,
                        span,
                        ..
                    } => {
                        let dir = if *is_output { "output" } else { "input" };
                        children.push(doc_symbol_json(
                            file,
                            &name.name,
                            Some(dir),
                            10, // SymbolKind.Property
                            *span,
                            name.span,
                            Vec::new(),
                        ));
                    }
                    ModuleIo::Interface {
                        is_consumer,
                        name,
                        span,
                        ..
                    } => {
                        let dir = if *is_consumer { "consumes" } else { "provides" };
                        children.push(doc_symbol_json(
                            file,
                            &name.name,
                            Some(dir),
                            11, // SymbolKind.Interface
                            *span,
                            name.span,
                            Vec::new(),
                        ));
                    }
                }
            }
            for stmt in &m.body.stmts {
                match stmt {
                    Stmt::ModInst { name, span, .. } => {
                        children.push(doc_symbol_json(
                            file,
                            &name.name,
                            Some("mod"),
                            2, // SymbolKind.Module
                            *span,
                            name.span,
                            Vec::new(),
                        ));
                    }
                    Stmt::LogicDecl { name, span, .. } => {
                        children.push(doc_symbol_json(
                            file,
                            &name.name,
                            Some("logic"),
                            13, // SymbolKind.Variable
                            *span,
                            name.span,
                            Vec::new(),
                        ));
                    }
                    Stmt::Let { name, span, .. } => {
                        children.push(doc_symbol_json(
                            file,
                            &name.name,
                            Some("let"),
                            14, // SymbolKind.Constant
                            *span,
                            name.span,
                            Vec::new(),
                        ));
                    }
                    _ => {}
                }
            }
            doc_symbol_json(
                file,
                &m.name.name,
                (!detail.is_empty()).then_some(detail.as_str()),
                2, // SymbolKind.Module
                m.span,
                m.name.span,
                children,
            )
        }
        TopLevelItem::Struct(s) => {
            let detail = format_param_list(&s.params);
            let mut children = Vec::new();
            for f in &s.fields {
                children.push(doc_symbol_json(
                    file,
                    &f.name.name,
                    Some("field"),
                    8, // SymbolKind.Field
                    f.span,
                    f.name.span,
                    Vec::new(),
                ));
            }
            for g in &s.getters {
                children.push(doc_symbol_json(
                    file,
                    &g.name.name,
                    Some("get"),
                    6, // SymbolKind.Method
                    g.span,
                    g.name.span,
                    Vec::new(),
                ));
            }
            doc_symbol_json(
                file,
                &s.name.name,
                (!detail.is_empty()).then_some(detail.as_str()),
                23, // SymbolKind.Struct
                s.span,
                s.name.span,
                children,
            )
        }
        TopLevelItem::Enum(e) => {
            let children = e
                .variants
                .iter()
                .map(|v| {
                    let val_detail = format!("= {}", v.value);
                    doc_symbol_json(
                        file,
                        &v.name.name,
                        Some(&val_detail),
                        22, // SymbolKind.EnumMember
                        v.span,
                        v.name.span,
                        Vec::new(),
                    )
                })
                .collect();
            doc_symbol_json(
                file,
                &e.name.name,
                None,
                10, // SymbolKind.Enum
                e.span,
                e.name.span,
                children,
            )
        }
        TopLevelItem::Union(u) => {
            let detail = format_param_list(&u.params);
            let children = u
                .variants
                .iter()
                .map(|v| {
                    let v_detail = v.payload.as_ref().map(|_| "payload");
                    doc_symbol_json(
                        file,
                        &v.name.name,
                        v_detail,
                        22, // SymbolKind.EnumMember
                        v.span,
                        v.name.span,
                        Vec::new(),
                    )
                })
                .collect();
            doc_symbol_json(
                file,
                &u.name.name,
                (!detail.is_empty()).then_some(detail.as_str()),
                23, // SymbolKind.Struct
                u.span,
                u.name.span,
                children,
            )
        }
        TopLevelItem::Interface(i) => {
            let detail = format_param_list(&i.params);
            let children = i
                .fields
                .iter()
                .map(|f| {
                    let dir = if f.is_output { "output" } else { "input" };
                    doc_symbol_json(
                        file,
                        &f.name.name,
                        Some(dir),
                        8, // SymbolKind.Field
                        f.span,
                        f.name.span,
                        Vec::new(),
                    )
                })
                .collect();
            doc_symbol_json(
                file,
                &i.name.name,
                (!detail.is_empty()).then_some(detail.as_str()),
                11, // SymbolKind.Interface
                i.span,
                i.name.span,
                children,
            )
        }
    }
}

fn flat_symbol_info(
    file: &SourceFile,
    uri: &str,
    name: &str,
    kind: u32,
    span: Span,
    container: Option<&str>,
) -> Value {
    let mut obj = serde_json::Map::new();
    obj.insert("name".to_string(), json!(name));
    obj.insert("kind".to_string(), json!(kind));
    obj.insert(
        "location".to_string(),
        json!({
            "uri": uri,
            "range": span_to_lsp_range(file, span),
        }),
    );
    if let Some(c) = container {
        obj.insert("containerName".to_string(), json!(c));
    }
    Value::Object(obj)
}

fn collect_flat_item_symbols(
    file: &SourceFile,
    item: &TopLevelItem,
    uri: &str,
    out: &mut Vec<Value>,
) {
    let kind = top_level_lsp_kind(item);
    let name = &item.name().name;
    out.push(flat_symbol_info(file, uri, name, kind, item.name().span, None));
    match item {
        TopLevelItem::Module(m) => {
            for io in &m.io {
                match io {
                    ModuleIo::Port { name: p, .. } => {
                        out.push(flat_symbol_info(file, uri, &p.name, 10, p.span, Some(name)));
                    }
                    ModuleIo::Interface { name: i, .. } => {
                        out.push(flat_symbol_info(file, uri, &i.name, 11, i.span, Some(name)));
                    }
                }
            }
            for stmt in &m.body.stmts {
                match stmt {
                    Stmt::ModInst { name: n, .. } => {
                        out.push(flat_symbol_info(file, uri, &n.name, 2, n.span, Some(name)));
                    }
                    Stmt::LogicDecl { name: n, .. } => {
                        out.push(flat_symbol_info(file, uri, &n.name, 13, n.span, Some(name)));
                    }
                    Stmt::Let { name: n, .. } => {
                        out.push(flat_symbol_info(file, uri, &n.name, 14, n.span, Some(name)));
                    }
                    _ => {}
                }
            }
        }
        TopLevelItem::Struct(s) => {
            for f in &s.fields {
                out.push(flat_symbol_info(file, uri, &f.name.name, 8, f.name.span, Some(name)));
            }
            for g in &s.getters {
                out.push(flat_symbol_info(file, uri, &g.name.name, 6, g.name.span, Some(name)));
            }
        }
        TopLevelItem::Enum(e) => {
            for v in &e.variants {
                out.push(flat_symbol_info(file, uri, &v.name.name, 22, v.name.span, Some(name)));
            }
        }
        TopLevelItem::Union(u) => {
            for v in &u.variants {
                out.push(flat_symbol_info(file, uri, &v.name.name, 22, v.name.span, Some(name)));
            }
        }
        TopLevelItem::Interface(i) => {
            for f in &i.fields {
                out.push(flat_symbol_info(file, uri, &f.name.name, 8, f.name.span, Some(name)));
            }
        }
    }
}

const fn top_level_lsp_kind(item: &TopLevelItem) -> u32 {
    match item {
        TopLevelItem::Module(_) => 2,
        TopLevelItem::Enum(_) => 10,
        TopLevelItem::Interface(_) => 11,
        TopLevelItem::Struct(_) | TopLevelItem::Union(_) => 23,
    }
}

/// Returns the span of the top-level declaration enclosing `offset`, if any.
pub(crate) fn enclosing_top_level_span(ast: &SourceFileAst, offset: usize) -> Option<Span> {
    ast.items
        .iter()
        .map(TopLevelItem::span)
        .find(|s| s.start <= offset && offset <= s.end)
}

/// Discovers `.neo` files under `roots`, skipping build/VCS directories.
pub(crate) fn discover_workspace_neo_files(roots: &[PathBuf]) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut seen_dirs = HashSet::new();
    for root in roots {
        scan_dir_for_neo(root, &mut seen_dirs, &mut found);
        if found.len() >= MAX_WORKSPACE_SCAN_FILES {
            break;
        }
    }
    found.sort();
    found.dedup();
    found
}

fn scan_dir_for_neo(dir: &Path, seen_dirs: &mut HashSet<PathBuf>, out: &mut Vec<PathBuf>) {
    if out.len() >= MAX_WORKSPACE_SCAN_FILES {
        return;
    }
    let canon = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    if !seen_dirs.insert(canon) {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries.filter_map(|e| e.ok().map(|de| de.path())).collect();
    paths.sort();
    for p in paths {
        if out.len() >= MAX_WORKSPACE_SCAN_FILES {
            return;
        }
        if p.is_dir() {
            let Some(name) = p.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if name.starts_with('.')
                || matches!(name, "target" | "node_modules" | "dist" | "out" | "build")
            {
                continue;
            }
            scan_dir_for_neo(&p, seen_dirs, out);
        } else if p.extension().and_then(|e| e.to_str()) == Some("neo") {
            out.push(p);
        }
    }
}

/// Context detected inside a top-level `import` statement before the cursor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ImportCompletionContext {
    /// Completing a module path segment or imported symbol at `segments` (empty after `import `).
    Path { segments: Vec<String> },
    /// Completing a symbol name inside `import a::b::{ ... }`, excluding `already_imported`.
    GroupItem {
        segments: Vec<String>,
        already_imported: Vec<String>,
    },
    /// Immediately after a complete imported symbol where `as` is valid.
    AfterItem,
    /// Inside an `import` statement where no suggestions should be shown (e.g. `import a:`, `as `).
    Suppress,
}

fn token_ident_like(tok: &Token) -> Option<&str> {
    match &tok.kind {
        TokenKind::Ident(s) => Some(s.as_str()),
        TokenKind::Keyword(kw) => Some(kw.as_str()),
        _ => None,
    }
}

/// Detects whether `prefix` (text before cursor) is inside a top-level `import` declaration.
pub(crate) fn detect_import_completion_context(prefix: &str) -> Option<ImportCompletionContext> {
    let lexed = lex(FileId(0), prefix);
    let tokens = match lexed.tokens.last() {
        Some(t) if matches!(t.kind, TokenKind::Eof) => &lexed.tokens[..lexed.tokens.len() - 1],
        _ => &lexed.tokens[..],
    };
    let last_tok = tokens.last()?;
    // Everything after `last_tok` is pure lexer trivia (whitespace and `//` comments).
    if prefix[last_tok.span.end..]
        .rsplit(['\n', '\r'])
        .next()
        .is_some_and(|line| line.contains("//"))
    {
        return None;
    }

    let import_idx = find_active_import(tokens, prefix.len())?;
    if tokens[import_idx].span.end == prefix.len() {
        return None;
    }

    let rest = &tokens[import_idx + 1..];
    let ends_with_gap = last_tok.span.end < prefix.len();
    let mut segments = Vec::new();
    let mut i = 0;
    while let (
        Some(Token { kind: TokenKind::Ident(seg), .. }),
        Some(Token { kind: TokenKind::Symbol(Symbol::DoubleColon), .. }),
    ) = (rest.get(i), rest.get(i + 1))
    {
        segments.push(seg.clone());
        i += 2;
    }

    let (tail, group_already) = match rest[i..].split_first() {
        Some((Token { kind: TokenKind::Symbol(Symbol::LBrace), .. }, inside))
            if !segments.is_empty() =>
        {
            let mut parts: Vec<&[Token]> = inside
                .split(|t| matches!(t.kind, TokenKind::Symbol(Symbol::Comma)))
                .collect();
            let last_part = parts.pop().unwrap_or(&[]);
            let already = parts
                .into_iter()
                .filter_map(|p| match &p.first()?.kind {
                    TokenKind::Ident(s) => Some(s.clone()),
                    _ => None,
                })
                .collect();
            (last_part, Some(already))
        }
        _ => (&rest[i..], None),
    };

    let can_alias = group_already.is_some() || !segments.is_empty();
    let path_or_group = |segments, group_already| match group_already {
        Some(already_imported) => ImportCompletionContext::GroupItem {
            segments,
            already_imported,
        },
        None => ImportCompletionContext::Path { segments },
    };

    Some(match tail {
        [] => path_or_group(segments, group_already),
        [only] if !ends_with_gap && token_ident_like(only).is_some() => {
            path_or_group(segments, group_already)
        }
        [only] if can_alias && ends_with_gap && matches!(only.kind, TokenKind::Ident(_)) => {
            ImportCompletionContext::AfterItem
        }
        [first, second]
            if can_alias
                && matches!(first.kind, TokenKind::Ident(_))
                && !ends_with_gap
                && token_ident_like(second).is_some_and(|w| "as".starts_with(w)) =>
        {
            ImportCompletionContext::AfterItem
        }
        _ => ImportCompletionContext::Suppress,
    })
}

fn find_active_import(tokens: &[Token], prefix_len: usize) -> Option<usize> {
    for i in (0..tokens.len()).rev() {
        match tokens[i].kind {
            TokenKind::Keyword(Keyword::Import) => return Some(i),
            TokenKind::Symbol(Symbol::Semicolon | Symbol::RBrace) => return None,
            TokenKind::Symbol(Symbol::LBrace)
                if !i
                    .checked_sub(1)
                    .is_some_and(|p| matches!(tokens[p].kind, TokenKind::Symbol(Symbol::DoubleColon))) =>
            {
                return None;
            }
            TokenKind::Keyword(
                Keyword::Pub
                | Keyword::Module
                | Keyword::Enum
                | Keyword::Struct
                | Keyword::Union
                | Keyword::Interface,
            )
            | TokenKind::Symbol(Symbol::At) => {
                let is_partial = i + 1 == tokens.len()
                    && tokens[i].span.end == prefix_len
                    && i.checked_sub(1).is_some_and(|p| {
                        matches!(
                            tokens[p].kind,
                            TokenKind::Keyword(Keyword::Import)
                                | TokenKind::Symbol(Symbol::DoubleColon)
                                | TokenKind::Symbol(Symbol::LBrace)
                                | TokenKind::Symbol(Symbol::Comma)
                        )
                    });
                if !is_partial {
                    return None;
                }
            }
            _ => {}
        }
    }
    None
}

fn is_valid_import_segment(name: &str) -> bool {
    is_valid_neo_ident(name) && !matches!(name, "self" | "super")
}

fn is_ignored_module_dir(name: &str) -> bool {
    name.starts_with('.') || matches!(name, "target" | "node_modules" | "dist" | "out" | "build")
}

/// Lists child `.neo` modules and subdirectories under `dir` (disk + unsaved overlays),
/// excluding `current_file` and non-identifier / ignored names.
pub(crate) fn list_module_dir_completions<'a>(
    dir: &Path,
    current_file: Option<&Path>,
    overlay_paths: impl IntoIterator<Item = &'a Path>,
) -> Vec<CompletionItemInfo> {
    let canon_dir = std::fs::canonicalize(dir).unwrap_or_else(|_| normalize_lexical_path(dir));
    let mut entries: HashMap<String, CompletionItemInfo> = HashMap::new();
    let mut add = |name: &str, detail: &str, overwrite: bool| {
        let item = || CompletionItemInfo {
            label: name.to_string(),
            kind: CompletionKind::Module,
            detail: Some(detail.to_string()),
        };
        if overwrite {
            entries.insert(name.to_string(), item());
        } else {
            entries.entry(name.to_string()).or_insert_with(item);
        }
    };

    if let Ok(read_dir) = std::fs::read_dir(&canon_dir) {
        for p in read_dir.filter_map(|e| e.ok().map(|de| de.path())) {
            let Some(fname) = p.file_name().and_then(|n| n.to_str()) else { continue };
            if p.is_dir() {
                if !is_ignored_module_dir(fname) && is_valid_import_segment(fname) {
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
        let Ok(rel) = ov_path.strip_prefix(&canon_dir) else { continue };
        let mut comps = rel.components();
        let Some(first) = comps.next().and_then(|c| c.as_os_str().to_str()) else { continue };
        if comps.next().is_none() {
            if let Some(stem) = first.strip_suffix(".neo")
                && is_valid_import_segment(stem)
                && current_file != Some(ov_path)
            {
                add(stem, "module file", false);
            }
        } else if !is_ignored_module_dir(first) && is_valid_import_segment(first) {
            add(first, "module directory", false);
        }
    }

    let mut items: Vec<CompletionItemInfo> = entries.into_values().collect();
    items.sort_by(|a, b| a.label.cmp(&b.label));
    items
}

/// Returns true if `trimmed_before` ends with a type-annotation `:` (not `::`, bit-select, or ternary).
pub(crate) fn is_type_annotation_context(trimmed_before: &str) -> bool {
    if !trimmed_before.ends_with(':') || trimmed_before.ends_with("::") {
        return false;
    }
    // Check that we are not inside `{msb:lsb}` bit-select or after a ternary `?` in the current expr.
    let mut brace_depth = 0i32;
    let mut paren_depth = 0i32;
    let bytes = trimmed_before.as_bytes();
    let mut i = bytes.len() - 1; // points at ':'
    while i > 0 {
        i -= 1;
        match bytes[i] {
            b'}' => brace_depth += 1,
            b'{' => {
                if brace_depth == 0 {
                    // Check if `{` is a bit-select (preceded by identifier, `)`, `]`, or `}`)
                    // vs a module/struct/interface/block body `{`.
                    let before_brace = trimmed_before[..i].trim_end();
                    let is_decl_or_block = before_brace.ends_with(')')
                        && (before_brace.contains("module ")
                            || before_brace.contains("struct ")
                            || before_brace.contains("interface ")
                            || before_brace.contains("union "));
                    if !is_decl_or_block {
                        let last_ch = before_brace.chars().next_back();
                        if matches!(last_ch, Some('0'..='9' | ']' | '}')) {
                            return false;
                        }
                    }
                    break;
                }
                brace_depth -= 1;
            }
            b')' => paren_depth += 1,
            b'(' => {
                if paren_depth == 0 {
                    break;
                }
                paren_depth -= 1;
            }
            b'?' if brace_depth == 0 && paren_depth == 0 => return false,
            b';' | b',' if brace_depth == 0 && paren_depth == 0 => break,
            _ => {}
        }
    }
    true
}

/// Parsed call-site context for `textDocument/signatureHelp`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CallContext {
    pub callee: String,
    pub is_dot_method: bool,
    pub active_parameter: u32,
}

/// Scans backwards from the cursor to find the innermost open call `callee(arg0, arg1|`.
pub(crate) fn find_call_context(prefix: &str) -> Option<CallContext> {
    let bytes = prefix.as_bytes();
    let mut paren_depth = 0i32;
    let mut bracket_depth = 0i32;
    let mut brace_depth = 0i32;
    let mut in_string = false;
    let mut active_param = 0u32;

    // Strip line comments cleanly by tracking line-comment spans forward first.
    let mut in_comment = vec![false; bytes.len()];
    let mut idx = 0usize;
    let mut fwd_str = false;
    while idx < bytes.len() {
        if fwd_str {
            if bytes[idx] == b'\\' && idx + 1 < bytes.len() {
                idx += 2;
                continue;
            }
            if bytes[idx] == b'"' {
                fwd_str = false;
            }
            idx += 1;
        } else if bytes[idx] == b'"' {
            fwd_str = true;
            idx += 1;
        } else if bytes[idx] == b'/' && idx + 1 < bytes.len() && bytes[idx + 1] == b'/' {
            while idx < bytes.len() && bytes[idx] != b'\n' {
                in_comment[idx] = true;
                idx += 1;
            }
        } else {
            idx += 1;
        }
    }

    let mut open_paren_idx = None;
    let mut i = bytes.len();
    while i > 0 {
        i -= 1;
        if in_comment[i] {
            continue;
        }
        let b = bytes[i];
        if in_string {
            if b == b'"' && (i == 0 || bytes[i - 1] != b'\\') {
                in_string = false;
            }
            continue;
        }
        match b {
            b'"' => in_string = true,
            b')' => paren_depth += 1,
            b'(' => {
                if paren_depth == 0 {
                    open_paren_idx = Some(i);
                    break;
                }
                paren_depth -= 1;
            }
            b']' => bracket_depth += 1,
            b'[' => bracket_depth = (bracket_depth - 1).max(0),
            b'}' => brace_depth += 1,
            b'{' => brace_depth = (brace_depth - 1).max(0),
            b',' if paren_depth == 0 && bracket_depth == 0 && brace_depth == 0 => {
                active_param += 1;
            }
            b';' if paren_depth == 0 && bracket_depth == 0 && brace_depth == 0 => {
                return None;
            }
            _ => {}
        }
    }

    let lparen = open_paren_idx?;
    let mut before = prefix[..lparen].trim_end();
    // Handle `fn#(args)` logic function calls.
    if let Some(stripped) = before.strip_suffix('#') {
        before = stripped.trim_end();
    }
    let ident_start = before
        .char_indices()
        .rev()
        .find(|&(_, c)| !(c.is_ascii_alphanumeric() || c == '_'))
        .map_or(0, |(pos, c)| pos + c.len_utf8());
    let callee = &before[ident_start..];
    if callee.is_empty() || !callee.chars().next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_') {
        return None;
    }
    let is_dot_method = before[..ident_start].trim_end().ends_with('.');
    Some(CallContext {
        callee: callee.to_string(),
        is_dot_method,
        active_parameter: active_param,
    })
}

/// Builds an LSP `SignatureHelp` JSON payload for `ctx` using builtins and known declaration ASTs.
pub(crate) fn build_signature_help(
    ctx: &CallContext,
    decl_sigs: &HashMap<String, (String, Vec<String>, String)>,
) -> Option<Value> {
    let mut sigs: Vec<(String, Vec<String>, String)> = Vec::new();

    if ctx.is_dot_method {
        if let Some(sig) = builtin_method_signature(&ctx.callee) {
            sigs.push(sig);
        }
    } else {
        if let Some(sig) = decl_sigs.get(&ctx.callee) {
            sigs.push(sig.clone());
        }
        if let Some(sig) = builtin_fn_signature(&ctx.callee) {
            sigs.push(sig);
        }
    }

    if sigs.is_empty() {
        return None;
    }

    let sig_json: Vec<Value> = sigs
        .into_iter()
        .map(|(label, params, doc)| {
            let param_objs: Vec<Value> = params
                .into_iter()
                .map(|p| json!({ "label": p }))
                .collect();
            json!({
                "label": label,
                "documentation": doc,
                "parameters": param_objs,
            })
        })
        .collect();

    Some(json!({
        "signatures": sig_json,
        "activeSignature": 0,
        "activeParameter": ctx.active_parameter,
    }))
}

/// Extracts callable declaration signatures `(label, param_labels, doc)` from an AST.
pub(crate) fn collect_ast_callable_signatures(
    ast: &SourceFileAst,
    out: &mut HashMap<String, (String, Vec<String>, String)>,
) {
    for item in &ast.items {
        let (kw, name, params) = match item {
            TopLevelItem::Module(m) => ("module", &m.name.name, &m.params),
            TopLevelItem::Struct(s) => ("struct", &s.name.name, &s.params),
            TopLevelItem::Union(u) => ("union", &u.name.name, &u.params),
            TopLevelItem::Interface(i) => ("interface", &i.name.name, &i.params),
            TopLevelItem::Enum(_) => continue,
        };
        let param_labels: Vec<String> = params
            .params
            .iter()
            .map(|p| format!("{}: {}", p.name.name, p.ty.name))
            .collect();
        let label = format!("{name}({})", param_labels.join(", "));
        let doc = format!("{kw} {name}");
        out.entry(name.clone()).or_insert((label, param_labels, doc));
    }
}

fn builtin_fn_signature(name: &str) -> Option<(String, Vec<String>, String)> {
    let (label, params, doc): (&str, &[&str], &str) = match name {
        "Bits" => ("Bits(w: UInt) -> LogicType", &["w: UInt"], "Unsigned bit-vector type"),
        "Int" => ("Int(w: UInt) -> LogicType", &["w: UInt"], "Integer hardware type"),
        "Array" => (
            "Array(T: LogicType, n: UInt) -> LogicType",
            &["T: LogicType", "n: UInt"],
            "Fixed-length hardware array type",
        ),
        "Option" => (
            "Option(T: LogicType) -> LogicType",
            &["T: LogicType"],
            "Optional hardware value (Valid(T) | Invalid)",
        ),
        "Decoupled" => (
            "Decoupled(T: LogicType) -> Interface",
            &["T: LogicType"],
            "Ready/valid decoupled handshake interface",
        ),
        "Tuple" => (
            "Tuple(T0: LogicType, ...) -> LogicType",
            &["T0: LogicType"],
            "Packed hardware tuple type",
        ),
        "clog2" => (
            "clog2(n: Pos) -> UInt",
            &["n: Pos"],
            "Ceiling base-2 logarithm",
        ),
        "Timing" => (
            "Timing(clk?: Clock) -> Timing",
            &["clk?: Clock"],
            "Fresh single-cycle timing domain",
        ),
        "Dynamic" => (
            "Dynamic(clk: Clock) -> Timing",
            &["clk: Clock"],
            "Dynamic timing bound to a clock domain",
        ),
        "Reg" => (
            "Reg(x: LogicVal) -> LogicVal",
            &["x: LogicVal"],
            "1-cycle register delay on __defaultClock",
        ),
        "connect" => (
            "connect(a: Interface, b: Interface)",
            &["a: Interface", "b: Interface"],
            "Connects matching provider and consumer interfaces",
        ),
        _ => return None,
    };
    Some((
        label.to_string(),
        params.iter().map(|s| (*s).to_string()).collect(),
        doc.to_string(),
    ))
}

fn builtin_method_signature(name: &str) -> Option<(String, Vec<String>, String)> {
    let (label, params, doc): (&str, &[&str], &str) = match name {
        "zextend" => ("zextend(w: UInt)", &["w: UInt"], "Zero-extend to width `w`"),
        "sextend" => ("sextend(w: UInt)", &["w: UInt"], "Sign-extend `Int` to width `w`"),
        "repeat" => ("repeat(n: Pos)", &["n: Pos"], "Repeat bit-vector `n` times"),
        "asInt" => ("asInt() -> Int(w)", &[], "Reinterpret bit-vector as `Int(w)`"),
        "castTo" => (
            "castTo(T: LogicType) -> T",
            &["T: LogicType"],
            "Bit-preserving cast to same-width type `T`",
        ),
        "slt" => ("slt(rhs) -> Bits(1)", &["rhs"], "Signed less-than comparison"),
        "slte" => ("slte(rhs) -> Bits(1)", &["rhs"], "Signed less-than-or-equal comparison"),
        "sgt" => ("sgt(rhs) -> Bits(1)", &["rhs"], "Signed greater-than comparison"),
        "sgte" => ("sgte(rhs) -> Bits(1)", &["rhs"], "Signed greater-than-or-equal comparison"),
        "select" => (
            "select(idx) -> elem",
            &["idx"],
            "Dynamic mux selection from an Array (out-of-bounds returns 0)",
        ),
        "map" => ("map(fn) -> Array", &["fn"], "Element-wise compile-time array map"),
        "toBits" => ("toBits(w?: UInt) -> Bits(w)", &["w?: UInt"], "Convert compile-time value to Bits"),
        "toInt" => ("toInt(w: UInt) -> Int(w)", &["w: UInt"], "Convert compile-time UInt to Int(w)"),
        _ => return None,
    };
    Some((
        label.to_string(),
        params.iter().map(|s| (*s).to_string()).collect(),
        doc.to_string(),
    ))
}

#[cfg(test)]
mod tests {
    use super::{ImportCompletionContext as Ctx, detect_import_completion_context};

    #[test]
    fn detect_import_context_covers_paths_groups_aliases_comments_and_boundaries() {
        let s = |v: &[&str]| v.iter().map(|x| (*x).to_string()).collect::<Vec<_>>();
        let cases: &[(&str, Option<Ctx>)] = &[
            ("import ", Some(Ctx::Path { segments: s(&[]) })),
            ("import ty", Some(Ctx::Path { segments: s(&[]) })),
            ("import mod", Some(Ctx::Path { segments: s(&[]) })),
            ("pub import ", Some(Ctx::Path { segments: s(&[]) })),
            ("// header with ; and }\nimport ", Some(Ctx::Path { segments: s(&[]) })),
            ("import types::Op;\n// next\nimport ", Some(Ctx::Path { segments: s(&[]) })),
            ("import", None),
            ("// import ", None),
            ("import // foo", None),
            ("import types:", Some(Ctx::Suppress)),
            ("import alu::adder:", Some(Ctx::Suppress)),
            ("import alu::", Some(Ctx::Path { segments: s(&["alu"]) })),
            ("import alu::ad", Some(Ctx::Path { segments: s(&["alu"]) })),
            ("import super::super::", Some(Ctx::Path { segments: s(&["super", "super"]) })),
            ("import types::{", Some(Ctx::GroupItem { segments: s(&["types"]), already_imported: s(&[]) })),
            ("import types::{ Op, Pa", Some(Ctx::GroupItem { segments: s(&["types"]), already_imported: s(&["Op"]) })),
            ("import types::{ Op as AluOp, ", Some(Ctx::GroupItem { segments: s(&["types"]), already_imported: s(&["Op"]) })),
            ("import types::Op ", Some(Ctx::AfterItem)),
            ("import types::Op a", Some(Ctx::AfterItem)),
            ("import types::Op as ", Some(Ctx::Suppress)),
            ("import types::{ Op ", Some(Ctx::AfterItem)),
            ("import types::{ Op as ", Some(Ctx::Suppress)),
            ("import foo\nmodule Top {\n  input x: ", None),
            ("import \nimport alu::", Some(Ctx::Path { segments: s(&["alu"]) })),
        ];
        for (input, expected) in cases {
            assert_eq!(detect_import_completion_context(input), *expected, "input: {input:?}");
        }
    }
}
