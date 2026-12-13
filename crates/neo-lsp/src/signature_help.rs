use std::collections::HashMap;
use std::io::Write;

use lsp_types::{
    Documentation, ParameterInformation, ParameterLabel, SignatureHelp, SignatureInformation,
    TextDocumentPositionParams,
};
use neo_diag::FileId;
use neo_syntax::{SourceFileAst, Symbol, TokenKind, TopLevelItem, lex};
use neo_workspace::SourceProvider;

use crate::convert::offset_from_position;
use crate::server::LspServer;
use crate::uri::lsp_uri_to_path;

/// Callable declaration signature extracted from an AST or builtin table.
#[derive(Debug, Clone)]
pub(crate) struct CallableSignature {
    pub(crate) label: String,
    pub(crate) params: Vec<String>,
    pub(crate) doc: String,
}

impl CallableSignature {
    fn to_lsp(&self) -> SignatureInformation {
        SignatureInformation {
            label: self.label.clone(),
            documentation: Some(Documentation::String(self.doc.clone())),
            parameters: Some(
                self.params
                    .iter()
                    .map(|p| ParameterInformation {
                        label: ParameterLabel::Simple(p.clone()),
                        documentation: None,
                    })
                    .collect(),
            ),
            active_parameter: None,
        }
    }
}

/// Parsed call-site context for `textDocument/signatureHelp`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CallContext {
    pub(crate) callee: String,
    pub(crate) is_dot_method: bool,
    pub(crate) active_parameter: u32,
}

impl<W: Write, P: SourceProvider> LspServer<W, P> {
    pub(crate) fn handle_signature_help(
        &mut self,
        params: TextDocumentPositionParams,
    ) -> Option<SignatureHelp> {
        let path = lsp_uri_to_path(params.text_document.uri.as_str())?;
        let key = self.ensure_checked(&path)?;
        let cached = self.cached_checks.get(&key)?;
        let file = self.workspace.source_db().get(cached.file_id)?;
        let offset = offset_from_position(file, params.position).min(file.text.len());
        let ctx = find_call_context(&file.text[..offset])?;
        build_signature_help(&ctx, &cached.decl_sigs)
    }
}

/// Scans the lexed token stream before the cursor to find the innermost open call
/// `callee(arg0, arg1|` or `callee#(arg0, arg1|`.
pub(crate) fn find_call_context(prefix: &str) -> Option<CallContext> {
    let lexed = lex(FileId(0), prefix);
    let tokens = match lexed.tokens.last() {
        Some(t) if matches!(t.kind, TokenKind::Eof) => &lexed.tokens[..lexed.tokens.len() - 1],
        _ => &lexed.tokens[..],
    };

    let trailing_start = tokens.last().map_or(0, |t| t.span.end);
    if prefix[trailing_start..]
        .rsplit(['\n', '\r'])
        .next()
        .is_some_and(|line| line.contains("//"))
    {
        return None;
    }

    let (mut paren_depth, mut bracket_depth, mut brace_depth) = (0usize, 0usize, 0usize);
    let mut active_parameter = 0u32;
    let mut open_paren_idx = None;

    for (i, tok) in tokens.iter().enumerate().rev() {
        match tok.kind {
            TokenKind::Symbol(Symbol::RParen) => paren_depth += 1,
            TokenKind::Symbol(Symbol::LParen) => {
                if paren_depth == 0 {
                    open_paren_idx = Some(i);
                    break;
                }
                paren_depth -= 1;
            }
            TokenKind::Symbol(Symbol::RBracket) => bracket_depth += 1,
            TokenKind::Symbol(Symbol::LBracket) => bracket_depth = bracket_depth.saturating_sub(1),
            TokenKind::Symbol(Symbol::RBrace) => brace_depth += 1,
            TokenKind::Symbol(Symbol::LBrace) => brace_depth = brace_depth.saturating_sub(1),
            TokenKind::Symbol(Symbol::Comma)
                if paren_depth == 0 && bracket_depth == 0 && brace_depth == 0 =>
            {
                active_parameter += 1;
            }
            TokenKind::Symbol(Symbol::Semicolon)
                if paren_depth == 0 && bracket_depth == 0 && brace_depth == 0 =>
            {
                return None;
            }
            _ => {}
        }
    }

    let lparen = open_paren_idx?;
    let mut callee_idx = lparen.checked_sub(1)?;
    if matches!(tokens[callee_idx].kind, TokenKind::Symbol(Symbol::Hash)) {
        callee_idx = callee_idx.checked_sub(1)?;
    }
    let TokenKind::Ident(ref callee) = tokens[callee_idx].kind else {
        return None;
    };
    let is_dot_method = callee_idx
        .checked_sub(1)
        .is_some_and(|p| matches!(tokens[p].kind, TokenKind::Symbol(Symbol::Dot)));

    Some(CallContext {
        callee: callee.clone(),
        is_dot_method,
        active_parameter,
    })
}

pub(crate) fn build_signature_help(
    ctx: &CallContext,
    decl_sigs: &HashMap<String, CallableSignature>,
) -> Option<SignatureHelp> {
    let mut signatures = Vec::new();
    if ctx.is_dot_method {
        if let Some(sig) = builtin_method_signature(&ctx.callee) {
            signatures.push(sig.to_lsp());
        }
    } else {
        if let Some(sig) = decl_sigs.get(&ctx.callee) {
            signatures.push(sig.to_lsp());
        }
        if let Some(sig) = builtin_fn_signature(&ctx.callee) {
            signatures.push(sig.to_lsp());
        }
    }
    (!signatures.is_empty()).then_some(SignatureHelp {
        signatures,
        active_signature: Some(0),
        active_parameter: Some(ctx.active_parameter),
    })
}

pub(crate) fn collect_ast_callable_signatures(
    ast: &SourceFileAst,
    out: &mut HashMap<String, CallableSignature>,
) {
    for item in &ast.items {
        let (kw, name, params) = match item {
            TopLevelItem::Module(m) => ("module", &m.name.name, &m.params),
            TopLevelItem::Struct(s) => ("struct", &s.name.name, &s.params),
            TopLevelItem::Union(u) => ("union", &u.name.name, &u.params),
            TopLevelItem::Interface(i) => ("interface", &i.name.name, &i.params),
            TopLevelItem::Binding(_) | TopLevelItem::Enum(_) => continue,
        };
        let param_labels: Vec<String> = params
            .params
            .iter()
            .map(|p| format!("{}: {}", p.name.name, p.ty.name))
            .collect();
        out.entry(name.clone()).or_insert(CallableSignature {
            label: format!("{name}({})", param_labels.join(", ")),
            params: param_labels,
            doc: format!("{kw} {name}"),
        });
    }
}

fn make_sig(label: &str, params: &[&str], doc: &str) -> CallableSignature {
    CallableSignature {
        label: label.to_string(),
        params: params.iter().map(|s| (*s).to_string()).collect(),
        doc: doc.to_string(),
    }
}

fn builtin_fn_signature(name: &str) -> Option<CallableSignature> {
    let (label, params, doc): (&str, &[&str], &str) = match name {
        "Bits" => (
            "Bits(w: UInt) -> LogicType",
            &["w: UInt"],
            "Unsigned bit-vector type",
        ),
        "Int" => (
            "Int(w: UInt) -> LogicType",
            &["w: UInt"],
            "Integer hardware type",
        ),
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
            "Decoupled(T: LogicType, clk: Clock) -> Interface",
            &["T: LogicType", "clk: Clock"],
            "Ready/valid handshake interface; both fields are `Dynamic(clk)`",
        ),
        "Tuple" => (
            "Tuple(T0: LogicType, ...) -> LogicType",
            &["T0: LogicType"],
            "Packed hardware tuple type",
        ),
        "clog2" => (
            "clog2(n: UInt) -> UInt",
            &["n: UInt"],
            "Ceiling base-2 logarithm (requires `n >= 1`)",
        ),
        "Timing" => (
            "Timing(clk: Clock) -> Timing",
            &["clk: Clock"],
            "Fresh single-cycle trigger on `clk`",
        ),
        "Dynamic" => (
            "Dynamic(clk: Clock) -> Timing",
            &["clk: Clock"],
            "A value that may change on any cycle of `clk`",
        ),
        "Reg" => (
            "Reg(x: LogicVal, cycles: UInt, reset: v | noreset) -> LogicVal",
            &["x: LogicVal", "cycles: UInt", "reset: v | noreset"],
            "Register delay of `cycles` (default 1, >= 1) on the clock of `x`, with an optional reset value or `noreset`",
        ),
        "assert" => (
            "assert(condition, message)",
            &["condition", "message"],
            "Check at the clock edge in seq",
        ),
        "assume" => (
            "assume(condition, message)",
            &["condition", "message"],
            "Clocked assumption",
        ),
        "cover" => (
            "cover(condition, message)",
            &["condition", "message"],
            "Clocked coverage point",
        ),
        "connect" => (
            "connect(a: Interface, b: Interface)",
            &["a: Interface", "b: Interface"],
            "Connects matching provider and consumer interfaces",
        ),
        _ => return None,
    };
    Some(make_sig(label, params, doc))
}

fn builtin_method_signature(name: &str) -> Option<CallableSignature> {
    let (label, params, doc): (&str, &[&str], &str) = match name {
        "zextend" => ("zextend(w: UInt)", &["w: UInt"], "Zero-extend to width `w`"),
        "sextend" => (
            "sextend(w: UInt)",
            &["w: UInt"],
            "Sign-extend `Int` to width `w`",
        ),
        "repeat" => (
            "repeat(n: UInt)",
            &["n: UInt"],
            "Repeat bit-vector `n` times (requires `n >= 1`)",
        ),
        "asInt" => (
            "asInt() -> Int(w)",
            &[],
            "Reinterpret bit-vector as `Int(w)`",
        ),
        "castTo" => (
            "castTo(T: LogicType) -> T",
            &["T: LogicType"],
            "Bit-preserving cast to same-width type `T`",
        ),
        "slt" => (
            "slt(rhs) -> Bits(1)",
            &["rhs"],
            "Signed less-than comparison",
        ),
        "slte" => (
            "slte(rhs) -> Bits(1)",
            &["rhs"],
            "Signed less-than-or-equal comparison",
        ),
        "sgt" => (
            "sgt(rhs) -> Bits(1)",
            &["rhs"],
            "Signed greater-than comparison",
        ),
        "sgte" => (
            "sgte(rhs) -> Bits(1)",
            &["rhs"],
            "Signed greater-than-or-equal comparison",
        ),
        "write" => (
            "write(idx, value)",
            &["idx", "value"],
            "Decoded register array write in seq. Unselected entries hold.",
        ),
        "select" => (
            "select(idx) -> elem",
            &["idx"],
            "Dynamic mux selection from an Array (out-of-bounds returns 0)",
        ),
        "map" => (
            "map(fn) -> Array",
            &["fn"],
            "Element-wise compile-time array map",
        ),
        "toBits" => (
            "toBits(w?: UInt) -> Bits(w)",
            &["w?: UInt"],
            "Convert compile-time value to Bits",
        ),
        "toInt" => (
            "toInt(w: UInt) -> Int(w)",
            &["w: UInt"],
            "Convert compile-time UInt to Int(w)",
        ),
        _ => {
            let (_, params, label) = neo_syntax::operations::Operation::ALL
                .iter()
                .map(|op| op.signature())
                .find(|(n, _, _)| *n == name)?;
            (label, params, "Hardware operation")
        }
    };
    Some(make_sig(label, params, doc))
}

#[cfg(test)]
mod tests {
    use super::{CallContext, find_call_context};

    #[test]
    fn find_call_context_handles_nested_calls_methods_logic_calls_strings_and_comments() {
        assert_eq!(
            find_call_context("assign x = Foo(a, "),
            Some(CallContext {
                callee: "Foo".to_string(),
                is_dot_method: false,
                active_parameter: 1,
            })
        );
        assert_eq!(
            find_call_context("assign x = bar.zextend(16"),
            Some(CallContext {
                callee: "zextend".to_string(),
                is_dot_method: true,
                active_parameter: 0,
            })
        );
        assert_eq!(
            find_call_context("assign x = my_fn#(a, b, "),
            Some(CallContext {
                callee: "my_fn".to_string(),
                is_dot_method: false,
                active_parameter: 2,
            })
        );
        assert_eq!(
            find_call_context("assign x = Outer(Inner(1, 2), \"a,b\", // comment, (\n c"),
            Some(CallContext {
                callee: "Outer".to_string(),
                is_dot_method: false,
                active_parameter: 2,
            })
        );
        assert_eq!(find_call_context("assign x = Foo(a, // bar"), None);
        assert_eq!(find_call_context("assign x = Foo(a); "), None);
    }
}
