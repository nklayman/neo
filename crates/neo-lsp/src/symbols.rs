use std::io::Write;

use lsp_types::{
    DocumentSymbol, DocumentSymbolParams, DocumentSymbolResponse, SymbolInformation, SymbolKind,
    WorkspaceSymbolParams,
};
use neo_diag::{SourceFile, Span};
use neo_syntax::{InterfaceItem, ModuleIo, ParamBlock, SourceFileAst, Stmt, TopLevelItem};
use neo_workspace::SourceProvider;

use crate::convert::{location, range_from_span};
use crate::server::{LspServer, canonical_key_with_provider};

impl<W: Write, P: SourceProvider> LspServer<W, P> {
    pub(crate) fn handle_document_symbol(
        &mut self,
        params: DocumentSymbolParams,
    ) -> DocumentSymbolResponse {
        let hierarchical = self.supports_hierarchical_document_symbols;
        let empty = || {
            if hierarchical {
                DocumentSymbolResponse::Nested(Vec::new())
            } else {
                DocumentSymbolResponse::Flat(Vec::new())
            }
        };

        let uri = params.text_document.uri.as_str();
        let Some(key) = self.ensure_checked_uri(uri) else {
            return empty();
        };
        let Some((cached, file)) = self.checked_doc(&key) else {
            return empty();
        };

        build_document_symbols(file, &cached.ast, uri, hierarchical)
    }

    pub(crate) fn handle_workspace_symbol(
        &mut self,
        params: WorkspaceSymbolParams,
    ) -> Vec<SymbolInformation> {
        let query = params.query.to_ascii_lowercase();
        let provider = &self.provider;
        let use_physical_fs = self.use_physical_fs;
        self.workspace_index.ensure_scanned(
            &self.workspace_roots,
            &self.open_docs,
            &self.overlay_texts,
            use_physical_fs,
            |p| canonical_key_with_provider(provider, p),
        );
        self.workspace_index.query_symbols(&query)
    }
}

pub(crate) fn top_level_symbol_kind(item: &TopLevelItem) -> SymbolKind {
    match item {
        TopLevelItem::Module(_) => SymbolKind::MODULE,
        TopLevelItem::Binding(_) => SymbolKind::CONSTANT,
        TopLevelItem::Enum(_) => SymbolKind::ENUM,
        TopLevelItem::Interface(_) => SymbolKind::INTERFACE,
        TopLevelItem::Struct(_) | TopLevelItem::Union(_) => SymbolKind::STRUCT,
    }
}

struct ChildSymbol {
    name: String,
    detail: Option<String>,
    kind: SymbolKind,
    full_span: Span,
    sel_span: Span,
}

fn format_param_list(params: &ParamBlock) -> String {
    if params.params.is_empty() {
        return String::new();
    }
    let rendered: Vec<String> = params
        .params
        .iter()
        .map(|p| format!("{}: {}", p.name.name, p.ty.name))
        .collect();
    format!("({})", rendered.join(", "))
}

fn item_detail_and_children(item: &TopLevelItem) -> (Option<String>, Vec<ChildSymbol>) {
    let mut children = Vec::new();
    let mut push = |name: &str, detail: Option<String>, kind: SymbolKind, full_span, sel_span| {
        children.push(ChildSymbol {
            name: name.to_string(),
            detail,
            kind,
            full_span,
            sel_span,
        });
    };

    let detail = match item {
        TopLevelItem::Module(m) => {
            for io in &m.io {
                match io {
                    ModuleIo::Port { is_output, name, span, .. } => push(
                        &name.name,
                        Some(if *is_output { "output" } else { "input" }.to_string()),
                        SymbolKind::PROPERTY,
                        *span,
                        name.span,
                    ),
                    ModuleIo::Interface { is_consumer, name, span, .. } => push(
                        &name.name,
                        Some(if *is_consumer { "consumes" } else { "provides" }.to_string()),
                        SymbolKind::INTERFACE,
                        *span,
                        name.span,
                    ),
                    ModuleIo::Let { name, span, .. } => push(
                        &name.name,
                        Some("let".into()),
                        SymbolKind::CONSTANT,
                        *span,
                        name.span,
                    ),
                    ModuleIo::ClockOutput { name, span, .. } => push(
                        &name.name,
                        Some("output Clock".into()),
                        SymbolKind::PROPERTY,
                        *span,
                        name.span,
                    ),
                }
            }
            for stmt in &m.body.stmts {
                match stmt {
                    Stmt::ModInst { name, span, .. } => {
                        push(&name.name, Some("mod".into()), SymbolKind::MODULE, *span, name.span)
                    }
                    Stmt::LogicDecl { name, span, .. } => push(
                        &name.name,
                        Some("logic".into()),
                        SymbolKind::VARIABLE,
                        *span,
                        name.span,
                    ),
                    Stmt::Let { name, span, .. } => push(
                        &name.name,
                        Some("let".into()),
                        SymbolKind::CONSTANT,
                        *span,
                        name.span,
                    ),
                    _ => {}
                }
            }
            let p = format_param_list(&m.params);
            match (m.is_top, p.is_empty()) {
                (true, true) => Some("@top".to_string()),
                (true, false) => Some(format!("@top {p}")),
                (false, false) => Some(p),
                (false, true) => None,
            }
        }
        TopLevelItem::Struct(s) => {
            for f in &s.fields {
                push(&f.name.name, Some("field".into()), SymbolKind::FIELD, f.span, f.name.span);
            }
            for g in &s.getters {
                push(&g.name.name, Some("get".into()), SymbolKind::METHOD, g.span, g.name.span);
            }
            let p = format_param_list(&s.params);
            (!p.is_empty()).then_some(p)
        }
        TopLevelItem::Binding(_) => Some("let".into()),
        TopLevelItem::Enum(e) => {
            for v in &e.variants {
                push(
                    &v.name.name,
                    Some(format!("= {}", v.value)),
                    SymbolKind::ENUM_MEMBER,
                    v.span,
                    v.name.span,
                );
            }
            None
        }
        TopLevelItem::Union(u) => {
            for v in &u.variants {
                push(
                    &v.name.name,
                    v.payload.as_ref().map(|_| "payload".to_string()),
                    SymbolKind::ENUM_MEMBER,
                    v.span,
                    v.name.span,
                );
            }
            let p = format_param_list(&u.params);
            (!p.is_empty()).then_some(p)
        }
        TopLevelItem::Interface(i) => {
            for item in &i.items {
                match item {
                    InterfaceItem::Field(f) => push(
                        &f.name.name,
                        Some(if f.is_output { "output" } else { "input" }.to_string()),
                        SymbolKind::FIELD,
                        f.span,
                        f.name.span,
                    ),
                    InterfaceItem::Let { name, span, .. } => push(
                        &name.name,
                        Some("let".into()),
                        SymbolKind::CONSTANT,
                        *span,
                        name.span,
                    ),
                }
            }
            let p = format_param_list(&i.params);
            (!p.is_empty()).then_some(p)
        }
    };

    (detail, children)
}

fn safe_enclosing_span(outer: Span, inner: Span) -> Span {
    if outer.file == inner.file {
        outer.merge(inner)
    } else {
        outer
    }
}

#[allow(deprecated)]
fn make_doc_symbol(
    file: &SourceFile,
    name: String,
    detail: Option<String>,
    kind: SymbolKind,
    full_span: Span,
    sel_span: Span,
    children: Vec<DocumentSymbol>,
) -> DocumentSymbol {
    DocumentSymbol {
        name,
        detail: detail.filter(|d| !d.is_empty()),
        kind,
        tags: None,
        deprecated: None,
        range: range_from_span(file, safe_enclosing_span(full_span, sel_span)),
        selection_range: range_from_span(file, sel_span),
        children: (!children.is_empty()).then_some(children),
    }
}

#[allow(deprecated)]
fn make_flat_symbol(
    file: &SourceFile,
    uri: &str,
    name: String,
    kind: SymbolKind,
    span: Span,
    container_name: Option<String>,
) -> Option<SymbolInformation> {
    Some(SymbolInformation {
        name,
        kind,
        tags: None,
        deprecated: None,
        location: location(uri, range_from_span(file, span))?,
        container_name,
    })
}

/// Builds hierarchical LSP [`DocumentSymbol`] (or flat [`SymbolInformation`]) entries from an AST.
pub(crate) fn build_document_symbols(
    file: &SourceFile,
    ast: &SourceFileAst,
    uri: &str,
    hierarchical: bool,
) -> DocumentSymbolResponse {
    if hierarchical {
        let nested = ast
            .items
            .iter()
            .map(|item| {
                let (detail, raw_children) = item_detail_and_children(item);
                let children = raw_children
                    .into_iter()
                    .map(|c| {
                        make_doc_symbol(
                            file,
                            c.name,
                            c.detail,
                            c.kind,
                            c.full_span,
                            c.sel_span,
                            Vec::new(),
                        )
                    })
                    .collect();
                make_doc_symbol(
                    file,
                    item.name().name.clone(),
                    detail,
                    top_level_symbol_kind(item),
                    item.span(),
                    item.name().span,
                    children,
                )
            })
            .collect();
        DocumentSymbolResponse::Nested(nested)
    } else {
        let mut flat = Vec::new();
        for item in &ast.items {
            let parent = item.name().name.clone();
            if let Some(sym) = make_flat_symbol(
                file,
                uri,
                parent.clone(),
                top_level_symbol_kind(item),
                item.name().span,
                None,
            ) {
                flat.push(sym);
            }
            for c in item_detail_and_children(item).1 {
                if let Some(sym) = make_flat_symbol(
                    file,
                    uri,
                    c.name,
                    c.kind,
                    c.sel_span,
                    Some(parent.clone()),
                ) {
                    flat.push(sym);
                }
            }
        }
        DocumentSymbolResponse::Flat(flat)
    }
}
