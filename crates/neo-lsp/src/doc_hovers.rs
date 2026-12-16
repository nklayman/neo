use std::collections::BTreeMap;
use std::path::PathBuf;

use neo_check::{CheckOptions, check_program_with_options};
use neo_diag::{FileId, SourceFile};
use neo_syntax::docs::{all_hover_docs, lookup_hover_doc, scan_syntax_hovers};
use neo_workspace::{MemorySourceProvider, Workspace};
use serde::{Deserialize, Serialize};

use crate::convert::position_from_offset;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DocLinkJson {
    pub label: &'static str,
    pub href: &'static str,
    pub kind: &'static str,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HoverCatalogEntryJson {
    pub category: &'static str,
    pub signature: &'static str,
    pub excerpt: &'static str,
    pub links: Vec<DocLinkJson>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SymbolHoverJson {
    pub category: &'static str,
    pub signature: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub meta: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub doc_key: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AnnotatedSpanJson {
    pub line: u32,
    pub start_col: u32,
    pub end_col: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub doc_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub symbol: Option<SymbolHoverJson>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AnnotateRequest {
    source: String,
    #[serde(default)]
    preamble: Option<String>,
}

/// Serializes the canonical compiler hover documentation catalog as a JSON map keyed by construct key.
pub fn doc_catalog_json() -> String {
    let mut map = BTreeMap::new();
    for doc in all_hover_docs() {
        map.insert(
            doc.key,
            HoverCatalogEntryJson {
                category: doc.category,
                signature: doc.signature,
                excerpt: doc.excerpt,
                links: doc
                    .links
                    .iter()
                    .map(|l| DocLinkJson {
                        label: l.label,
                        href: l.href,
                        kind: l.kind,
                    })
                    .collect(),
            },
        );
    }
    serde_json::to_string(&map).unwrap_or_else(|_| "{}".to_string())
}

fn infer_symbol_category(title: &str, detail: &str) -> &'static str {
    if title.starts_with("module ") {
        return "Module";
    }
    if title.starts_with("enum ") {
        return "Enum";
    }
    if title.starts_with("struct ") {
        return "Struct";
    }
    if title.starts_with("union ") {
        return "Union";
    }
    if title.starts_with("interface ") {
        return "Interface";
    }
    if title.starts_with("output reg ") {
        return "Output Register";
    }
    if title.starts_with("reg ") {
        return "Register";
    }
    if title.starts_with("input ") || title.starts_with("output ") {
        return "Port";
    }
    if title.starts_with("consumes ") || title.starts_with("provides ") {
        return "Interface Port";
    }
    if title.starts_with("logic ") {
        return "Signal";
    }
    if title.starts_with("mod ") {
        return "Module Instance";
    }
    if title.starts_with("let ") {
        return "Binding";
    }
    if title.starts_with("get ") {
        return "Struct Getter";
    }
    if title.starts_with("Option") {
        return "Option Variant";
    }
    if detail.contains("parameter") {
        return "Parameter";
    }
    if detail.starts_with("match variant") || detail.contains("variant") {
        return "Variant";
    }
    if detail.starts_with("field of struct") {
        return "Struct Field";
    }
    if title.ends_with(": UInt") && detail.contains("range") {
        return "Loop Index";
    }
    if title.ends_with(": LogicType") {
        return "Type";
    }
    if title.ends_with(": Clock") {
        return "Clock";
    }
    if title.ends_with(": Timing") {
        return "Timing";
    }
    if title.ends_with(": Lambda") || title.ends_with(": LogicFunction") {
        return "Function";
    }
    "Symbol"
}

fn overlaps_any(start: usize, end: usize, accepted: &[(usize, usize)]) -> bool {
    accepted.iter().any(|&(s, e)| start < e && s < end)
}

/// Runs `neo-check` + `scan_syntax_hovers` on `source` (with an optional hidden `preamble`) and
/// returns sorted, non-overlapping UTF-16 token hover annotations scoped to `source`.
pub fn annotate_snippet_hovers(source: &str, preamble: Option<&str>) -> Vec<AnnotatedSpanJson> {
    let (full_source, base_offset) = match preamble {
        Some(p) if !p.is_empty() => (format!("{p}\n{source}"), p.len() + 1),
        _ => (source.to_string(), 0),
    };

    let snippet_path = PathBuf::from("/snippet.neo");
    let source_file = SourceFile::new(
        FileId(0),
        "snippet.neo",
        Some(snippet_path.clone()),
        source.to_string(),
    );

    let mut provider = MemorySourceProvider::new();
    provider.insert(&snippet_path, full_source.clone());
    let mut workspace = Workspace::new();

    let mut semantic_hovers = Vec::new();
    let mut entry_file_id = FileId(0);

    if let Ok((_config, program)) = workspace.load_project(&snippet_path, &provider, None) {
        entry_file_id = program.entry_file;
        let checked = check_program_with_options(
            &program,
            &CheckOptions {
                collect_ide_info: true,
                z3_timeout_ms: 500,
                z3_rlimit: None,
            },
        );
        semantic_hovers = checked.hovers;
    }

    semantic_hovers.sort_by_key(|h| (h.span.start, h.span.len()));

    let mut accepted_ranges: Vec<(usize, usize)> = Vec::new();
    let mut out = Vec::new();

    for h in semantic_hovers {
        if h.span.file != entry_file_id
            || h.span.start < base_offset
            || h.span.end > full_source.len()
            || h.span.start >= h.span.end
        {
            continue;
        }
        let rel_start = h.span.start - base_offset;
        let rel_end = h.span.end - base_offset;
        if rel_end > source.len() || overlaps_any(rel_start, rel_end, &accepted_ranges) {
            continue;
        }

        let start_pos = position_from_offset(&source_file, rel_start);
        let end_pos = position_from_offset(&source_file, rel_end);
        if start_pos.line != end_pos.line || start_pos.character >= end_pos.character {
            continue;
        }

        accepted_ranges.push((rel_start, rel_end));

        let matches_catalog = h
            .doc_key
            .and_then(lookup_hover_doc)
            .is_some_and(|doc| doc.signature == h.title && doc.excerpt == h.detail);

        if matches_catalog {
            out.push(AnnotatedSpanJson {
                line: start_pos.line,
                start_col: start_pos.character,
                end_col: end_pos.character,
                doc_key: h.doc_key.map(str::to_string),
                symbol: None,
            });
        } else {
            let category = infer_symbol_category(&h.title, &h.detail);
            out.push(AnnotatedSpanJson {
                line: start_pos.line,
                start_col: start_pos.character,
                end_col: end_pos.character,
                doc_key: None,
                symbol: Some(SymbolHoverJson {
                    category,
                    signature: h.title,
                    meta: (!h.detail.is_empty()).then_some(h.detail),
                    doc_key: h.doc_key.map(str::to_string),
                }),
            });
        }
    }

    for sh in scan_syntax_hovers(entry_file_id, &full_source) {
        if sh.span.start < base_offset
            || sh.span.end > full_source.len()
            || sh.span.start >= sh.span.end
        {
            continue;
        }
        let rel_start = sh.span.start - base_offset;
        let rel_end = sh.span.end - base_offset;
        if rel_end > source.len() || overlaps_any(rel_start, rel_end, &accepted_ranges) {
            continue;
        }

        let start_pos = position_from_offset(&source_file, rel_start);
        let end_pos = position_from_offset(&source_file, rel_end);
        if start_pos.line != end_pos.line || start_pos.character >= end_pos.character {
            continue;
        }

        accepted_ranges.push((rel_start, rel_end));
        out.push(AnnotatedSpanJson {
            line: start_pos.line,
            start_col: start_pos.character,
            end_col: end_pos.character,
            doc_key: Some(sh.doc_key.to_string()),
            symbol: None,
        });
    }

    out.sort_by_key(|item| (item.line, item.start_col));
    out
}

/// Parses a JSON `{ "source": ..., "preamble": ... }` request and returns a JSON array of
/// [`AnnotatedSpanJson`] items.
pub fn annotate_snippet_hovers_request_json(req_json: &str) -> String {
    let Ok(req) = serde_json::from_str::<AnnotateRequest>(req_json) else {
        return "[]".to_string();
    };
    let spans = annotate_snippet_hovers(&req.source, req.preamble.as_deref());
    serde_json::to_string(&spans).unwrap_or_else(|_| "[]".to_string())
}
