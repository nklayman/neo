use neo_diag::{FileId, Span};

use crate::lexer::lex;
use crate::parser::Parser;
use crate::token::TokenKind;

const COMPLETION_MARKER: &str = "__neo_lsp_cursor__";

/// Syntactic completion context at a cursor byte offset, determined by running
/// the Neo parser with a synthetic identifier marker spliced at the cursor
/// (the same strategy used by rust-analyzer and clangd).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompletionContext {
    /// Cursor is inside a comment or string literal — suppress completions.
    None,
    /// Completing a member after `<expr>.` or `<expr>.partial`; carries the
    /// byte offset immediately after the receiver expression in the original source.
    Dot { receiver_end: usize },
    /// Completing a module path segment or imported symbol after `import ` or `import a::b::`.
    ImportPath { segments: Vec<String> },
    /// Completing a symbol inside `import a::b::{ ... }`, excluding `already_imported`.
    ImportGroupItem {
        segments: Vec<String>,
        already_imported: Vec<String>,
    },
    /// Immediately after an imported symbol where `as` is valid.
    ImportAfterItem,
    /// Inside an `import` statement where no suggestions should be shown (e.g. `import a:`, `as `).
    ImportSuppress,
    /// Completing a type expression after `:` in a type annotation position
    /// (port, interface, struct field/getter, logic declaration, or generic parameter).
    TypeAnnotation,
    /// General expression, statement, or top-level completion.
    General,
}

/// Internal probe carried by [`Parser`] when analyzing completion context.
pub(crate) struct CompletionProbe {
    cursor_token_span: Span,
    prefix_len: usize,
    pub(crate) result: Option<CompletionContext>,
}

impl CompletionProbe {
    pub(crate) fn is_cursor_span(&self, span: Span) -> bool {
        span == self.cursor_token_span
    }

    pub(crate) fn prefix_len(&self) -> usize {
        self.prefix_len
    }

    pub(crate) fn span_contains_cursor(&self, span: Span) -> bool {
        span.file == self.cursor_token_span.file
            && span.start <= self.cursor_token_span.start
            && self.cursor_token_span.end <= span.end
    }

    pub(crate) fn record(&mut self, ctx: CompletionContext) {
        if self.result.is_none() {
            self.result = Some(ctx);
        }
    }
}

/// Analyzes the syntactic completion context at byte `offset` in `source` by
/// splicing a synthetic marker identifier at `offset` and running the standard
/// Neo lexer and parser.
pub fn completion_context(file: FileId, source: &str, offset: usize) -> CompletionContext {
    let mut safe_offset = offset.min(source.len());
    while safe_offset > 0 && !source.is_char_boundary(safe_offset) {
        safe_offset -= 1;
    }

    let mut spliced = String::with_capacity(source.len() + COMPLETION_MARKER.len());
    spliced.push_str(&source[..safe_offset]);
    spliced.push_str(COMPLETION_MARKER);
    spliced.push_str(&source[safe_offset..]);

    let lex_result = lex(file, &spliced);
    let marker_end = safe_offset + COMPLETION_MARKER.len();
    let Some(cursor_tok) = lex_result
        .tokens
        .iter()
        .find(|t| t.span.start <= safe_offset && marker_end <= t.span.end)
    else {
        // Lexer skipped the marker -> cursor is inside a `//` line comment.
        return CompletionContext::None;
    };

    if !matches!(cursor_tok.kind, TokenKind::Ident(_)) {
        // Marker landed inside a string literal (or non-identifier token).
        return CompletionContext::None;
    }

    let probe = CompletionProbe {
        cursor_token_span: cursor_tok.span,
        prefix_len: safe_offset - cursor_tok.span.start,
        result: None,
    };

    let mut parser = Parser::new_with_probe(file, lex_result.tokens, lex_result.diagnostics, probe);
    let _ = parser.parse_source_file();
    parser
        .take_completion_result()
        .unwrap_or(CompletionContext::General)
}

#[cfg(test)]
mod tests {
    use neo_diag::FileId;

    use super::{CompletionContext as Ctx, completion_context};

    fn ctx_at_end(src: &str) -> Ctx {
        completion_context(FileId(0), src, src.len())
    }

    fn ctx_at_marker(src_with_pipe: &str) -> Ctx {
        let offset = src_with_pipe
            .find('|')
            .expect("test input must contain `|` cursor marker");
        let src = format!(
            "{}{}",
            &src_with_pipe[..offset],
            &src_with_pipe[offset + 1..]
        );
        completion_context(FileId(0), &src, offset)
    }

    #[test]
    fn import_contexts_cover_paths_groups_aliases_comments_and_boundaries() {
        let s = |v: &[&str]| v.iter().map(|x| (*x).to_string()).collect::<Vec<_>>();
        let cases: &[(&str, Ctx)] = &[
            ("import ", Ctx::ImportPath { segments: s(&[]) }),
            ("import ty", Ctx::ImportPath { segments: s(&[]) }),
            ("import mod", Ctx::ImportPath { segments: s(&[]) }),
            ("pub import ", Ctx::ImportPath { segments: s(&[]) }),
            ("// header with ; and }\nimport ", Ctx::ImportPath { segments: s(&[]) }),
            ("import types::Op;\n// next\nimport ", Ctx::ImportPath { segments: s(&[]) }),
            ("import", Ctx::General),
            ("// import ", Ctx::None),
            ("import // foo", Ctx::None),
            ("import types:", Ctx::ImportSuppress),
            ("import alu::adder:", Ctx::ImportSuppress),
            ("import alu::", Ctx::ImportPath { segments: s(&["alu"]) }),
            ("import alu::ad", Ctx::ImportPath { segments: s(&["alu"]) }),
            ("import super::super::", Ctx::ImportPath { segments: s(&["super", "super"]) }),
            (
                "import types::{",
                Ctx::ImportGroupItem {
                    segments: s(&["types"]),
                    already_imported: s(&[]),
                },
            ),
            (
                "import types::{ Op, Pa",
                Ctx::ImportGroupItem {
                    segments: s(&["types"]),
                    already_imported: s(&["Op"]),
                },
            ),
            (
                "import types::{ Op as AluOp, ",
                Ctx::ImportGroupItem {
                    segments: s(&["types"]),
                    already_imported: s(&["Op"]),
                },
            ),
            ("import types::Op ", Ctx::ImportAfterItem),
            ("import types::Op a", Ctx::ImportAfterItem),
            ("import types::Op as", Ctx::ImportAfterItem),
            ("import types::Op as ", Ctx::ImportSuppress),
            ("import types::Op foo", Ctx::ImportSuppress),
            ("import types::{ Op ", Ctx::ImportAfterItem),
            ("import types::{ Op as ", Ctx::ImportSuppress),
            ("import foo\nmodule Top {\n  input x: ", Ctx::TypeAnnotation),
            ("import \nimport alu::", Ctx::ImportPath { segments: s(&["alu"]) }),
            ("import types::Op; ", Ctx::General),
        ];

        for (input, expected) in cases {
            assert_eq!(ctx_at_end(input), *expected, "input: {input:?}");
        }
    }

    #[test]
    fn import_contexts_handle_full_file_with_following_code() {
        let s = |v: &[&str]| v.iter().map(|x| (*x).to_string()).collect::<Vec<_>>();
        assert_eq!(
            ctx_at_marker("import |\nimport reexport::AliasPair;\nmodule Top {} {}"),
            Ctx::ImportPath { segments: s(&[]) }
        );
        assert_eq!(
            ctx_at_marker("import types::{ Op, |\nimport reexport::AliasPair;\nmodule Top {} {}"),
            Ctx::ImportGroupItem {
                segments: s(&["types"]),
                already_imported: s(&["Op"]),
            }
        );
        assert_eq!(
            ctx_at_marker("import types::{ |, Op };\nmodule Top {} {}"),
            Ctx::ImportGroupItem {
                segments: s(&["types"]),
                already_imported: s(&["Op"]),
            }
        );
        assert_eq!(
            ctx_at_marker("import alu:|\nimport reexport::AliasPair;"),
            Ctx::ImportSuppress
        );
        assert_eq!(
            ctx_at_marker("import types::Op |;\nmodule Top {} {}"),
            Ctx::ImportAfterItem
        );
    }

    #[test]
    fn dot_and_type_annotation_contexts_follow_grammar() {
        assert_eq!(
            ctx_at_marker("module Top { input p: Int(8); } { assign x = p.|; }"),
            Ctx::Dot { receiver_end: 46 }
        );
        assert_eq!(
            ctx_at_marker("module Top { input p: Int(8); } { assign x = p.su|; }"),
            Ctx::Dot { receiver_end: 46 }
        );
        // Double dot is not a valid dot completion receiver.
        assert_eq!(
            ctx_at_marker("module Top { input p: Int(8); } { assign x = p..|; }"),
            Ctx::General
        );

        // True type annotation positions:
        assert_eq!(
            ctx_at_marker("module Top { input x: |; } {}"),
            Ctx::TypeAnnotation
        );
        assert_eq!(
            ctx_at_marker("module Top { output x(t): Bi|; } {}"),
            Ctx::TypeAnnotation
        );
        assert_eq!(
            ctx_at_marker("module Top(W: |) {} {}"),
            Ctx::TypeAnnotation
        );
        assert_eq!(
            ctx_at_marker("struct S { f: | }"),
            Ctx::TypeAnnotation
        );
        assert_eq!(
            ctx_at_marker("interface I { input v: |; }"),
            Ctx::TypeAnnotation
        );
        assert_eq!(
            ctx_at_marker("module Top {} { logic sig: |; }"),
            Ctx::TypeAnnotation
        );

        // Non-type `:` positions (ternary, bit-select, struct literal, inside type args):
        assert_eq!(
            ctx_at_marker("module Top {} { assign y = c ? a : |; }"),
            Ctx::General
        );
        assert_eq!(
            ctx_at_marker("module Top {} { assign y = x{7:|}; }"),
            Ctx::General
        );
        assert_eq!(
            ctx_at_marker("module Top {} { assign y = S.{ a: | }; }"),
            Ctx::General
        );
        assert_eq!(
            ctx_at_marker("module Top { input x: Bits(|); } {}"),
            Ctx::General
        );
        // Inside string literal -> suppressed.
        assert_eq!(
            ctx_at_marker("module Top {} { assign y = \"01|\"; }"),
            Ctx::None
        );
    }
}
