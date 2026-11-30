use std::str::FromStr;

use lsp_types::{
    CompletionItem, CompletionItemKind, DiagnosticSeverity, Location, Position, Range, Uri,
};
use neo_check::{CompletionItemInfo, CompletionKind};
use neo_diag::{Severity, SourceFile, Span};

pub(crate) fn position_from_offset(file: &SourceFile, offset: usize) -> Position {
    let lc = file.line_col(offset);
    Position::new(lc.line as u32, lc.utf16_col as u32)
}

pub(crate) fn offset_from_position(file: &SourceFile, pos: Position) -> usize {
    file.offset_from_utf16(pos.line as usize, pos.character as usize)
}

pub(crate) fn range_from_span(file: &SourceFile, span: Span) -> Range {
    Range::new(
        position_from_offset(file, span.start),
        position_from_offset(file, span.end.max(span.start)),
    )
}

pub(crate) fn parse_uri(raw: &str) -> Option<Uri> {
    Uri::from_str(raw).ok()
}

pub(crate) fn location(uri: &str, range: Range) -> Option<Location> {
    Some(Location::new(parse_uri(uri)?, range))
}

pub(crate) fn severity_to_lsp(severity: Severity) -> DiagnosticSeverity {
    match severity {
        Severity::Error => DiagnosticSeverity::ERROR,
        Severity::Warning => DiagnosticSeverity::WARNING,
        Severity::Info => DiagnosticSeverity::INFORMATION,
        Severity::Hint => DiagnosticSeverity::HINT,
    }
}

pub(crate) fn completion_kind_to_lsp(kind: CompletionKind) -> CompletionItemKind {
    match kind {
        CompletionKind::Module => CompletionItemKind::MODULE,
        CompletionKind::Struct | CompletionKind::Union => CompletionItemKind::STRUCT,
        CompletionKind::Enum => CompletionItemKind::ENUM,
        CompletionKind::Interface => CompletionItemKind::INTERFACE,
        CompletionKind::Field => CompletionItemKind::FIELD,
        CompletionKind::Variant => CompletionItemKind::ENUM_MEMBER,
        CompletionKind::Port => CompletionItemKind::PROPERTY,
        CompletionKind::Variable => CompletionItemKind::VARIABLE,
        CompletionKind::Function => CompletionItemKind::FUNCTION,
        CompletionKind::Type => CompletionItemKind::CLASS,
        CompletionKind::Keyword => CompletionItemKind::KEYWORD,
    }
}

pub(crate) fn completion_item(
    label: impl Into<String>,
    kind: CompletionItemKind,
    detail: Option<String>,
) -> CompletionItem {
    CompletionItem {
        label: label.into(),
        kind: Some(kind),
        detail,
        ..Default::default()
    }
}

pub(crate) fn keyword_completion(label: impl Into<String>, detail: &str) -> CompletionItem {
    completion_item(label, CompletionItemKind::KEYWORD, Some(detail.to_string()))
}

pub(crate) fn completion_item_from_info(info: CompletionItemInfo) -> CompletionItem {
    completion_item(info.label, completion_kind_to_lsp(info.kind), info.detail)
}

#[cfg(test)]
mod tests {
    use neo_check::{CompletionItemInfo, CompletionKind};
    use serde_json::json;

    use super::completion_item_from_info;

    #[test]
    fn completion_item_serializes_via_lsp_types() {
        let with_detail = completion_item_from_info(CompletionItemInfo {
            label: "Pair".to_string(),
            kind: CompletionKind::Struct,
            detail: Some("pub".to_string()),
        });
        assert_eq!(
            serde_json::to_value(&with_detail).unwrap(),
            json!({ "label": "Pair", "kind": 22, "detail": "pub" })
        );

        let without_detail = completion_item_from_info(CompletionItemInfo {
            label: "clk".to_string(),
            kind: CompletionKind::Port,
            detail: None,
        });
        assert_eq!(
            serde_json::to_value(&without_detail).unwrap(),
            json!({ "label": "clk", "kind": 10 })
        );
    }
}
