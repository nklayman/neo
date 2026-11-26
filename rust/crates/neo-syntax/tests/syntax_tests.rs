use std::fs;
use std::path::{Path, PathBuf};

use neo_diag::{FileId, Severity, SourceDb};
use neo_syntax::*;

fn slice(src: &str, span: neo_diag::Span) -> &str {
    &src[span.start..span.end]
}

fn collect_neo_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let mut entries: Vec<_> = fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", dir.display()))
        .map(|e| e.unwrap().path())
        .collect();
    entries.sort();
    for path in entries {
        if path.is_dir() {
            collect_neo_files(&path, out);
        } else if path.extension().and_then(|s| s.to_str()) == Some("neo") {
            out.push(path);
        }
    }
}

#[test]
fn parses_all_simple_examples_with_zero_diagnostics() {
    let examples_dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../..")
        .join("examples/simple");
    let mut files = Vec::new();
    collect_neo_files(&examples_dir, &mut files);
    assert!(
        files.len() >= 17,
        "expected at least 17 .neo files under {}, found {}",
        examples_dir.display(),
        files.len()
    );

    let mut db = SourceDb::new();
    let formatter = neo_diag::DiagnosticFormatter::new(false);

    for path in &files {
        let src = fs::read_to_string(path)
            .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));
        let file_id = db.add_file(path.display().to_string(), Some(path.clone()), src.clone());
        let result = parse_file(file_id, &src);
        assert!(
            result.diagnostics.is_empty(),
            "unexpected diagnostics in {}:\n{}",
            path.display(),
            formatter.format_all(&result.diagnostics, &db)
        );
    }
}

#[test]
fn lexer_empty_whitespace_and_comment_only_files_have_point_eof() {
    for src in ["", "   \n\t\r\x0C  ", "// just a comment"] {
        let f = FileId(0);
        let lexed = lex(f, src);
        assert!(lexed.diagnostics.is_empty(), "src={src:?}");
        assert_eq!(lexed.tokens.len(), 1);
        assert_eq!(lexed.tokens[0].kind, TokenKind::Eof);
        assert_eq!(lexed.tokens[0].span.start, src.len());
        assert_eq!(lexed.tokens[0].span.end, src.len());

        let parsed = parse_file(f, src);
        assert!(parsed.diagnostics.is_empty());
        assert!(parsed.ast.imports.is_empty());
        assert!(parsed.ast.items.is_empty());
    }
}

#[test]
fn lexer_recognizes_all_24_keywords_23_operators_and_16_symbols_with_exact_spans() {
    let kw_src = "if else module input output logic mod assign comb seq case as enum struct import pub interface provides consumes get union match let where";
    let kw_res = lex(FileId(0), kw_src);
    assert!(kw_res.diagnostics.is_empty());
    let kws: Vec<_> = kw_res
        .tokens
        .iter()
        .filter_map(|t| match t.kind {
            TokenKind::Keyword(k) => Some((k, slice(kw_src, t.span))),
            _ => None,
        })
        .collect();
    assert_eq!(kws.len(), 24);
    for (kw, text) in kws {
        assert_eq!(kw.as_str(), text);
    }

    let op_src = "= + - * / % == != < <= > >= && || ! & | ^ ~ << >> >>> ##";
    let op_res = lex(FileId(1), op_src);
    assert!(op_res.diagnostics.is_empty());
    let ops: Vec<_> = op_res
        .tokens
        .iter()
        .filter_map(|t| match t.kind {
            TokenKind::Operator(op) => Some((op, slice(op_src, t.span))),
            _ => None,
        })
        .collect();
    assert_eq!(ops.len(), 23);
    for (op, text) in ops {
        assert_eq!(op.as_str(), text);
    }

    let sym_src = "( ) [ ] { } , . : :: ; -> => # ? @";
    let sym_res = lex(FileId(2), sym_src);
    assert!(sym_res.diagnostics.is_empty());
    let syms: Vec<_> = sym_res
        .tokens
        .iter()
        .filter_map(|t| match t.kind {
            TokenKind::Symbol(s) => Some((s, slice(sym_src, t.span))),
            _ => None,
        })
        .collect();
    assert_eq!(syms.len(), 16);
    for (sym, text) in syms {
        assert_eq!(sym.as_str(), text);
    }
}

#[test]
fn lexer_numbers_hex_and_invalid_literals() {
    let f = FileId(0);
    let ok = lex(f, "0 42 0xFF 0X1a 340282366920938463463374607431768211455");
    assert!(ok.diagnostics.is_empty());
    assert_eq!(ok.tokens[0].kind, TokenKind::Number(0));
    assert_eq!(ok.tokens[1].kind, TokenKind::Number(42));
    assert_eq!(ok.tokens[2].kind, TokenKind::Number(0xFF));
    assert_eq!(ok.tokens[3].kind, TokenKind::Number(0x1a));
    assert_eq!(ok.tokens[4].kind, TokenKind::Number(u128::MAX));

    for bad in [
        "0x",
        "0X",
        "9999999999999999999999999999999999999999",
        "0x100000000000000000000000000000000",
    ] {
        let res = lex(f, bad);
        assert!(matches!(res.tokens[0].kind, TokenKind::Invalid(_)), "bad={bad}");
        assert_eq!(res.diagnostics.len(), 1, "bad={bad}");
        assert_eq!(res.diagnostics[0].code, "invalid_number_literal");
        assert_eq!(slice(bad, res.diagnostics[0].span), bad);
    }
}

#[test]
fn lexer_strings_and_unterminated_strings() {
    let f = FileId(0);
    let ok = lex(f, r#""0101" "a\"b""#);
    assert!(ok.diagnostics.is_empty());
    assert_eq!(ok.tokens[0].kind, TokenKind::String("0101".into()));
    assert_eq!(ok.tokens[1].kind, TokenKind::String(r#"a\"b"#.into()));

    let cases = [
        "module M() {} { logic x = \"0101",
        "module M() {} { logic x = \"0101\nlogic y = 1; }",
        "module M() {} { logic x = \"0101\r\nlogic y = 1; }",
        "module M() {} { logic x = \"01\\",
    ];
    for src in cases {
        let parsed = parse_file(f, src);
        let unterm: Vec<_> = parsed
            .diagnostics
            .iter()
            .filter(|d| d.code == "unterminated_string")
            .collect();
        assert_eq!(unterm.len(), 1, "src={src:?}");
        let text = slice(src, unterm[0].span);
        assert!(text.starts_with('"'));
        assert!(!text.contains('\n'));
        assert!(!text.contains('\r'));
    }
}

#[test]
fn lexer_unexpected_characters_and_utf8_emoji_and_many_comments() {
    let f = FileId(0);
    let src = "$\npub enum Color {\n  Red = 0,\n}\n";
    let parsed = parse_file(f, src);
    assert_eq!(
        parsed
            .diagnostics
            .iter()
            .filter(|d| d.code == "unexpected_character")
            .count(),
        1
    );
    assert_eq!(
        parsed
            .diagnostics
            .iter()
            .filter(|d| d.code == "unexpected_token")
            .count(),
        0
    );
    assert!(matches!(
        parsed.ast.find_item("Color"),
        Some(TopLevelItem::Enum(_))
    ));

    // Multi-byte UTF-8 emoji produces a single 4-byte span diagnostic.
    let emoji = "🔥";
    let res = lex(f, emoji);
    assert_eq!(res.diagnostics.len(), 1);
    assert_eq!(res.diagnostics[0].code, "unexpected_character");
    assert_eq!(slice(emoji, res.diagnostics[0].span), "🔥");
    assert_eq!(res.diagnostics[0].span.len(), 4);

    // 4000 consecutive comment lines without recursion / stack overflow.
    let mut big = String::new();
    for _ in 0..4000 {
        big.push_str("// comment line\n");
    }
    big.push_str("pub enum Ok { A = 0 }\n");
    let big_res = parse_file(f, &big);
    assert!(big_res.diagnostics.is_empty());
    assert!(matches!(
        big_res.ast.find_item("Ok"),
        Some(TopLevelItem::Enum(_))
    ));
}

#[test]
fn paren_lookahead_does_not_duplicate_lex_errors() {
    let src = "module M() {} {\n  assign x = (0x);\n}\n";
    let parsed = parse_file(FileId(0), src);
    let bad_nums: Vec<_> = parsed
        .diagnostics
        .iter()
        .filter(|d| d.code == "invalid_number_literal")
        .collect();
    assert_eq!(bad_nums.len(), 1);
}

#[test]
fn precedence_symmetric_bit_xor_and_ambiguity_matrix() {
    // Symmetric `^` vs `==`, `&&`, `||`
    for expr in [
        "a ^ b == c",
        "a == b ^ c",
        "a ^ b && c",
        "a && b ^ c",
        "a ^ b || c",
        "a || b ^ c",
        "a ^ b ^ c",
    ] {
        let src = format!("module M() {{}} {{ assign x = {expr}; }}");
        let parsed = parse_file(FileId(0), &src);
        assert!(
            parsed.diagnostics.is_empty(),
            "expected no diagnostics for `{expr}`, got {:?}",
            parsed.diagnostics
        );
    }

    // Verify parse tree shape for `a ^ b == c` vs `a == b ^ c`
    let lhs_tighter = parse_file(FileId(0), "module M() {} { assign x = a ^ b == c; }");
    let TopLevelItem::Module(m1) = &lhs_tighter.ast.items[0] else {
        panic!()
    };
    let Stmt::Assign {
        body: AssignBody::Expr(Expr::Assign { rhs, .. }),
        ..
    } = &m1.body.stmts[0]
    else {
        panic!()
    };
    assert!(matches!(
        rhs.as_ref(),
        Expr::Binary {
            op: Operator::Eq,
            lhs,
            rhs,
            ..
        } if matches!(lhs.as_ref(), Expr::Binary { op: Operator::BitXor, .. })
            && matches!(rhs.as_ref(), Expr::Ident(id) if id.name == "c")
    ));

    let rhs_tighter = parse_file(FileId(0), "module M() {} { assign x = a == b ^ c; }");
    let TopLevelItem::Module(m2) = &rhs_tighter.ast.items[0] else {
        panic!()
    };
    let Stmt::Assign {
        body: AssignBody::Expr(Expr::Assign { rhs, .. }),
        ..
    } = &m2.body.stmts[0]
    else {
        panic!()
    };
    assert!(matches!(
        rhs.as_ref(),
        Expr::Binary {
            op: Operator::Eq,
            lhs,
            rhs,
            ..
        } if matches!(lhs.as_ref(), Expr::Ident(id) if id.name == "a")
            && matches!(rhs.as_ref(), Expr::Binary { op: Operator::BitXor, .. })
    ));

    // `^` remains ambiguous with `&`, `|`, `+`, `*`, `<<`, `##` in BOTH directions
    for other in ["&", "|", "+", "*", "<<", "##"] {
        for expr in [format!("a ^ b {other} c"), format!("a {other} b ^ c")] {
            let src = format!("module M() {{}} {{ assign x = {expr}; }}");
            let parsed = parse_file(FileId(0), &src);
            assert!(
                parsed
                    .diagnostics
                    .iter()
                    .any(|d| d.code == "ambiguous_operator_precedence"),
                "expected ambiguous_operator_precedence for `{expr}`, got {:?}",
                parsed.diagnostics
            );
        }
    }

    // `&&` mixed with `||` is ambiguous; `==` chained with `==` is ambiguous
    for expr in ["a && b || c", "a == b == c", "a << b << c"] {
        let src = format!("module M() {{}} {{ assign x = {expr}; }}");
        let parsed = parse_file(FileId(0), &src);
        assert!(
            parsed
                .diagnostics
                .iter()
                .any(|d| d.code == "ambiguous_operator_precedence"),
            "expected ambiguity for `{expr}`"
        );
    }
}

#[test]
fn unary_operators_invalid_unary_and_unary_only_in_binary_position() {
    // Valid unary ops
    let valid = "module M() {} { assign x = !a; assign y = ~a; assign z = &a; assign w = |a; assign v = ^a; }";
    let res = parse_file(FileId(0), valid);
    assert!(res.diagnostics.is_empty(), "{:?}", res.diagnostics);

    // Invalid prefix unary `+` and `-` emit `invalid_unary_operator` and don't loop
    for expr in ["+ 1", "- 1"] {
        let src = format!("module M() {{}} {{ assign x = {expr}; }}");
        let parsed = parse_file(FileId(0), &src);
        assert_eq!(
            parsed
                .diagnostics
                .iter()
                .filter(|d| d.code == "invalid_unary_operator")
                .count(),
            1,
            "expr={expr}"
        );
    }

    // Unary-only (`!`, `~`) in binary position emit clean diagnostics without panicking
    for expr in ["a ! b", "a ! b + c", "a ~ b + c"] {
        let src = format!("module M() {{}} {{ assign x = {expr}; }}");
        let parsed = parse_file(FileId(0), &src);
        assert!(!parsed.diagnostics.is_empty(), "expr={expr}");
        assert!(parsed.diagnostics.iter().all(|d| d.severity == Severity::Error));
    }
}

#[test]
fn top_level_modifiers_annotations_and_duplicate_diagnostics() {
    let src = r#"
pub pub enum A { X = 0 }
@top
@top
module M(t: Timing) { input a(t): Int(32) } {}
@top
pub struct NotAModule { a: Int(32) }
@bogus
enum AfterBogus { Y = 0 }
@123
pub enum AfterMalformed { Z = 0 }
pub enum Dup { First = 0 }
enum Dup { Second = 1 }
"#;
    let parsed = parse_file(FileId(0), src);

    let dup_mods: Vec<_> = parsed
        .diagnostics
        .iter()
        .filter(|d| d.code == "duplicate_modifier")
        .collect();
    assert_eq!(dup_mods.len(), 2);
    assert!(dup_mods.iter().all(|d| d.related.len() == 1));

    assert_eq!(
        parsed
            .diagnostics
            .iter()
            .filter(|d| d.code == "invalid_annotation")
            .count(),
        1
    );
    assert_eq!(
        parsed
            .diagnostics
            .iter()
            .filter(|d| d.code == "unknown_annotation")
            .count(),
        1
    );
    assert_eq!(
        parsed
            .diagnostics
            .iter()
            .filter(|d| d.code == "unexpected_token")
            .count(),
        1
    );

    let dup_names: Vec<_> = parsed
        .diagnostics
        .iter()
        .filter(|d| d.code == "duplicate_name")
        .collect();
    assert_eq!(dup_names.len(), 1);
    assert_eq!(dup_names[0].related.len(), 1);

    // First declaration is preserved on duplicate_name
    let Some(TopLevelItem::Enum(dup_enum)) = parsed.ast.find_item("Dup") else {
        panic!("expected Dup enum");
    };
    assert_eq!(dup_enum.variants.len(), 1);
    assert_eq!(dup_enum.variants[0].name.name, "First");
    assert!(parsed.ast.find_item("AfterBogus").is_some());
    assert!(parsed.ast.find_item("AfterMalformed").is_some());
}

#[test]
fn imports_and_import_recovery() {
    let src = r#"
import types::MyStruct;
import alu::adder::Adder as MyAdder;
pub import types::{A, B as C,};
import BadImport;
import types::{};
import types::{D} as E;
import types::{F}
pub enum Color { Red = 0 }
"#;
    let parsed = parse_file(FileId(0), src);
    assert_eq!(
        parsed
            .diagnostics
            .iter()
            .filter(|d| d.code == "empty_import_group")
            .count(),
        1
    );
    assert_eq!(parsed.ast.imports.len(), 5);
    assert!(parsed.ast.imports[2].is_public);
    assert_eq!(parsed.ast.imports[2].items[1].local_name().name, "C");
    assert!(matches!(
        parsed.ast.find_item("Color"),
        Some(TopLevelItem::Enum(e)) if e.is_public
    ));
}

#[test]
fn duplicate_members_and_spans() {
    let src = r#"
enum Color {
  Red = 0,
  Red = 1,
}

struct Pair {
  a: Int(32),
  a: Bits(8),
  get a: Bits(1) => 0,
  get g: Bits(1) => 0,
  get g: Bits(1) => 1,
}

union Msg {
  Ping,
  Ping(Int(8)),
}

interface Bus(t: Timing) {
  input req(t): Bits(1),
  output req(t): Bits(1),
}
"#;
    let parsed = parse_file(FileId(0), src);
    let dups: Vec<_> = parsed
        .diagnostics
        .iter()
        .filter(|d| d.code == "duplicate_member")
        .collect();
    assert_eq!(dups.len(), 6);
    assert!(dups.iter().all(|d| d.related.len() == 1));

    let Some(TopLevelItem::Enum(c)) = parsed.ast.find_item("Color") else {
        panic!()
    };
    assert_eq!(c.variants.len(), 1);
    assert_eq!(c.variants[0].value, 0);

    let Some(TopLevelItem::Struct(p)) = parsed.ast.find_item("Pair") else {
        panic!()
    };
    assert_eq!(p.fields.len(), 1);
    assert_eq!(p.getters.len(), 1);

    let Some(TopLevelItem::Union(m)) = parsed.ast.find_item("Msg") else {
        panic!()
    };
    assert_eq!(m.variants.len(), 1);
    assert!(m.variants[0].payload.is_none());

    let Some(TopLevelItem::Interface(b)) = parsed.ast.find_item("Bus") else {
        panic!()
    };
    assert_eq!(b.fields.len(), 1);
    assert!(!b.fields[0].is_output);
    assert_eq!(slice(src, b.fields[0].span), "input req(t): Bits(1)");
}

#[test]
fn expressions_statements_and_spans() {
    let src = r#"
module M(w: Nat) where w: [w > 0, w <= 64] {
  input dyn_in(*): Bits(w),
  input c_in,
  output out(t+1): Bits(w),
} {
  assign {
    out = c_in ? 0#(w + 1) : 42#32;
  }
  assign a = !x;
  assign b = (p, q) => p + q;
  assign t1 = (x,);
  assign t2 = (x, y);
  assign t0 = ();
  assign p1 = (x);
  assign idx = t2.0;
  let f = #[out](input v(t): Bits(1)) -> output r(t): Bits(1) => v;
  seq clk {
    if 0#1 {
      out = .Add;
    } else {
      out = .{ a, b: 1 };
    }
  }
  comb {
    case x {
      0 => out = 1,
      _ => out = 0,
    };
    match u {
      A => 1,
      B(v) => v,
      _ => 0,
    }
  }
}
"#;
    let parsed = parse_file(FileId(0), src);
    assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);

    let TopLevelItem::Module(m) = &parsed.ast.items[0] else {
        panic!()
    };
    assert_eq!(m.params.invariants.len(), 1);
    assert_eq!(m.params.invariants[0].conditions.len(), 2);

    // Dynamic & constant timing spans
    assert!(matches!(
        &m.io[0],
        ModuleIo::Port {
            timing: TimingExpr::Dynamic(_),
            ..
        }
    ));
    assert!(matches!(
        &m.io[1],
        ModuleIo::Port {
            timing: TimingExpr::Constant(s),
            ty: None,
            ..
        } if s.is_empty()
    ));

    // `assign { ... }` block form
    assert!(matches!(
        &m.body.stmts[0],
        Stmt::Assign {
            body: AssignBody::Block(_),
            ..
        }
    ));

    // Unary span
    if let Stmt::Assign {
        body: AssignBody::Expr(Expr::Assign { rhs, .. }),
        ..
    } = &m.body.stmts[1]
    {
        assert_eq!(slice(src, rhs.span()), "!x");
    } else {
        panic!();
    }

    // Lambda span
    if let Stmt::Assign {
        body: AssignBody::Expr(Expr::Assign { rhs, .. }),
        ..
    } = &m.body.stmts[2]
    {
        assert!(matches!(rhs.as_ref(), Expr::Lambda { params, .. } if params.len() == 2));
        assert_eq!(slice(src, rhs.span()), "(p, q) => p + q");
    } else {
        panic!();
    }

    // 1-tuple `(x,)`
    if let Stmt::Assign {
        body: AssignBody::Expr(Expr::Assign { rhs, .. }),
        ..
    } = &m.body.stmts[3]
    {
        assert!(matches!(rhs.as_ref(), Expr::Tuple { elements, .. } if elements.len() == 1));
        assert_eq!(slice(src, rhs.span()), "(x,)");
    } else {
        panic!();
    }

    // 0-tuple `()` and parenthesized `(x)`
    assert!(matches!(
        &m.body.stmts[5],
        Stmt::Assign {
            body: AssignBody::Expr(Expr::Assign { rhs, .. }),
            ..
        } if matches!(rhs.as_ref(), Expr::Tuple { elements, .. } if elements.is_empty())
    ));
    assert!(matches!(
        &m.body.stmts[6],
        Stmt::Assign {
            body: AssignBody::Expr(Expr::Assign { rhs, .. }),
            ..
        } if matches!(rhs.as_ref(), Expr::Paren { .. })
    ));

    // Tuple index `t2.0`
    assert!(matches!(
        &m.body.stmts[7],
        Stmt::Assign {
            body: AssignBody::Expr(Expr::Assign { rhs, .. }),
            ..
        } if matches!(rhs.as_ref(), Expr::FieldAccess { field: FieldName::Index(0, _), .. })
    ));

    // `seq clk { ... }`
    assert!(matches!(
        &m.body.stmts[9],
        Stmt::Seq { clock: Some(c), .. } if c.name == "clk"
    ));

    // `case` & `match` wildcards
    if let Stmt::Comb {
        body: Expr::Block(b),
        ..
    } = &m.body.stmts[10]
    {
        if let Stmt::ExprStmt {
            expr: Expr::Case { arms, .. },
            ..
        } = &b.stmts[0]
        {
            assert!(matches!(arms[1].pattern, CasePattern::Wildcard(_)));
        } else {
            panic!();
        }
        if let Some(tail) = &b.tail {
            if let Expr::Match { arms, .. } = tail.as_ref() {
                assert!(matches!(arms[2].pattern, MatchPattern::Wildcard(_)));
            } else {
                panic!();
            }
        } else {
            panic!();
        }
    } else {
        panic!();
    }
}

#[test]
fn trailing_expression_in_module_body_and_recovery_cases() {
    // Trailing expression in module body
    let trailing = "module M() {} { 42 }";
    let res = parse_file(FileId(0), trailing);
    assert_eq!(
        res.diagnostics
            .iter()
            .filter(|d| d.code == "trailing_expression_in_module_body")
            .count(),
        1
    );

    // Balanced nested delimiters in comma-separated list
    let nested = "enum E {\n  A = foo(1, 2),\n  B = 3,\n}\n";
    let res = parse_file(FileId(0), nested);
    assert!(!res.diagnostics.is_empty());
    let Some(TopLevelItem::Enum(e)) = res.ast.find_item("E") else {
        panic!()
    };
    assert_eq!(e.variants.len(), 1);
    assert_eq!(e.variants[0].name.name, "B");
    assert_eq!(e.variants[0].value, 3);

    // Unclosed inner delimiter recovers at enclosing `}`
    let unclosed = "enum E {\n  A = (1\n}\npub enum F {\n  B = 2,\n}\n";
    let res = parse_file(FileId(0), unclosed);
    assert!(!res.diagnostics.is_empty());
    let Some(TopLevelItem::Enum(f_enum)) = res.ast.find_item("F") else {
        panic!()
    };
    assert_eq!(f_enum.variants.len(), 1);
    assert_eq!(f_enum.variants[0].value, 2);

    // Missing opening brace does not swallow subsequent declarations
    let missing_brace = "enum Broken\npub enum After {\n  Ok = 0,\n}\n";
    let res = parse_file(FileId(0), missing_brace);
    assert!(!res.diagnostics.is_empty());
    assert!(res.ast.find_item("After").is_some());

    // Malformed mod instantiation terminates cleanly
    let malformed = "module M() {} { mod sub = Foo(t){0} {";
    let res = parse_file(FileId(0), malformed);
    assert!(!res.diagnostics.is_empty());
}
