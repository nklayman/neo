use std::collections::{HashMap, HashSet};
use std::fmt;

use z3::AstKind;
use z3::ast::{Ast, Dynamic};

const MAX_FMT_DEPTH: usize = 128;

/// Precedence levels aligned with Neo's expression grammar so pretty-printed Z3
/// expressions emit minimal, unambiguous parentheses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Prec {
    Top = 0,
    Ternary = 1,
    Implies = 2,
    Or = 3,
    And = 4,
    Xor = 5,
    Cmp = 6,
    Add = 7,
    Mul = 8,
    Unary = 9,
    Atom = 10,
}

/// Version-independent classification of Z3 `App` nodes based on ABI-stable SMT-LIB2
/// declaration names and arity.
///
/// We intentionally avoid `FuncDecl::kind()` (`Z3_get_decl_kind`) because the numeric
/// discriminant of `Z3_OP_UNINTERPRETED` shifts between Z3 releases, causing mismatches
/// when `z3-sys`'s prebuilt bindings link against a different system `libz3` version.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OpKind {
    True,
    False,
    Eq,
    Distinct,
    Ite,
    And,
    Or,
    Xor,
    Not,
    Implies,
    Le,
    Ge,
    Lt,
    Gt,
    Add,
    Sub,
    Uminus,
    Mul,
    Div,
    Mod,
    Rem,
    Power,
    Abs,
    Uninterpreted,
}

fn classify_op(name: &str, arity: usize) -> OpKind {
    if arity == 0 {
        return match name {
            "true" => OpKind::True,
            "false" => OpKind::False,
            _ => OpKind::Uninterpreted,
        };
    }
    match (name, arity) {
        ("not", 1) => OpKind::Not,
        ("-", 1) => OpKind::Uminus,
        ("abs", 1) => OpKind::Abs,
        ("=", 2) | ("iff", 2) => OpKind::Eq,
        ("<=", 2) => OpKind::Le,
        (">=", 2) => OpKind::Ge,
        ("<", 2) => OpKind::Lt,
        (">", 2) => OpKind::Gt,
        ("=>", 2) | ("implies", 2) => OpKind::Implies,
        ("div", 2) | ("/", 2) => OpKind::Div,
        ("mod", 2) => OpKind::Mod,
        ("rem", 2) => OpKind::Rem,
        ("^", 2) => OpKind::Power,
        ("ite", 3) | ("if", 3) | ("if_then_else", 3) => OpKind::Ite,
        ("+", _) => OpKind::Add,
        ("-", _) => OpKind::Sub,
        ("*", _) => OpKind::Mul,
        ("and", _) => OpKind::And,
        ("or", _) => OpKind::Or,
        ("xor", _) => OpKind::Xor,
        ("distinct", _) => OpKind::Distinct,
        _ => OpKind::Uninterpreted,
    }
}

/// Formats a Z3 [`Dynamic`] AST node in human-readable Neo expression syntax.
pub(crate) fn format_dynamic(root: &Dynamic, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    let symbols = SymbolTable::collect(root);
    format_node(root, Prec::Top, &symbols, 0, f)
}

/// Splits a trailing Z3 fresh-constant suffix (`!<digits>`) from `raw`.
///
/// For example:
/// - `"len!0"` -> `("len", Some("0"))`
/// - `"T.width!0"` -> `("T.width", Some("0"))`
/// - `"x"` -> `("x", None)`
/// - `"!0"` -> `("!0", None)` (empty prefix is preserved as-is)
pub(crate) fn split_fresh_suffix(raw: &str) -> (&str, Option<&str>) {
    if let Some((prefix, suffix)) = raw.rsplit_once('!')
        && !prefix.is_empty()
        && !suffix.is_empty()
        && suffix.bytes().all(|b| b.is_ascii_digit())
    {
        (prefix, Some(suffix))
    } else {
        (raw, None)
    }
}

struct SymbolTable {
    by_base: HashMap<String, HashSet<String>>,
}

impl SymbolTable {
    fn collect(root: &Dynamic) -> Self {
        let mut table = Self {
            by_base: HashMap::new(),
        };
        table.visit(root, 0);
        table
    }

    fn visit(&mut self, node: &Dynamic, depth: usize) {
        if depth >= MAX_FMT_DEPTH || node.kind() != AstKind::App {
            return;
        }
        let Ok(decl) = node.safe_decl() else {
            return;
        };
        let children = node.children();
        if children.is_empty() {
            let raw = decl.name();
            if classify_op(&raw, 0) == OpKind::Uninterpreted {
                let (base, _) = split_fresh_suffix(&raw);
                self.by_base
                    .entry(base.to_string())
                    .or_default()
                    .insert(raw);
            }
            return;
        }
        for child in &children {
            self.visit(child, depth + 1);
        }
    }

    fn display_const(&self, raw: &str) -> String {
        let (base, suffix) = split_fresh_suffix(raw);
        let has_collision = self.by_base.get(base).is_some_and(|set| set.len() > 1);
        if has_collision {
            match suffix {
                Some(id) => format!("{base}#{id}"),
                None => base.to_string(),
            }
        } else {
            base.to_string()
        }
    }
}

/// Extracts `(is_negative, magnitude_digits)` from an integer numeral node.
fn numeral_parts(node: &Dynamic) -> Option<(bool, String)> {
    if node.kind() != AstKind::Numeral {
        return None;
    }
    if let Some(int_ast) = node.as_int() {
        if let Some(v) = int_ast.as_i128() {
            return if v < 0 {
                Some((true, v.unsigned_abs().to_string()))
            } else {
                Some((false, v.to_string()))
            };
        }
        if let Some(v) = int_ast.as_u128() {
            return Some((false, v.to_string()));
        }
    }
    let raw = node.to_string();
    let trimmed = raw.trim();
    if let Some(inner) = trimmed
        .strip_prefix("(- ")
        .and_then(|s| s.strip_suffix(')'))
    {
        Some((true, inner.trim().to_string()))
    } else if let Some(rest) = trimmed.strip_prefix('-') {
        Some((true, rest.to_string()))
    } else {
        Some((false, trimmed.to_string()))
    }
}

fn op_kind_of(node: &Dynamic) -> Option<OpKind> {
    if node.kind() != AstKind::App {
        return None;
    }
    let decl = node.safe_decl().ok()?;
    let name = decl.name();
    Some(classify_op(&name, node.num_children()))
}

fn starts_with_minus(node: &Dynamic) -> bool {
    if let Some((true, _)) = numeral_parts(node) {
        return true;
    }
    if let Some(OpKind::Uminus) = op_kind_of(node) {
        return true;
    }
    if let Some(OpKind::Mul) = op_kind_of(node) {
        let children = node.children();
        if let Some(first) = children.first()
            && let Some((true, _)) = numeral_parts(first)
        {
            return true;
        }
    }
    false
}

enum NegatedTerm {
    /// Positive numeral magnitude (e.g. `-5` -> `"5"`).
    PosNumeral(String),
    /// Single negated expression (e.g. `Uminus(x)` or `Mul(-1, x)` -> `x`).
    Expr(Dynamic),
    /// Product `Mul(-c, f0, f1, ...)` where either `c > 1` or `factors.len() >= 2`.
    ScaledProduct {
        coeff: Option<String>,
        factors: Vec<Dynamic>,
    },
}

fn extract_negated(node: &Dynamic) -> Option<NegatedTerm> {
    if let Some((true, mag)) = numeral_parts(node) {
        return Some(NegatedTerm::PosNumeral(mag));
    }
    if node.kind() != AstKind::App {
        return None;
    }
    let decl = node.safe_decl().ok()?;
    let children = node.children();
    let op = classify_op(&decl.name(), children.len());
    match op {
        OpKind::Uminus if children.len() == 1 => {
            Some(NegatedTerm::Expr(children.into_iter().next().unwrap()))
        }
        OpKind::Mul if children.len() >= 2 => {
            if let Some((true, mag)) = numeral_parts(&children[0]) {
                let factors: Vec<Dynamic> = children.into_iter().skip(1).collect();
                if mag == "1" {
                    if factors.len() == 1 {
                        Some(NegatedTerm::Expr(factors.into_iter().next().unwrap()))
                    } else {
                        Some(NegatedTerm::ScaledProduct {
                            coeff: None,
                            factors,
                        })
                    }
                } else {
                    Some(NegatedTerm::ScaledProduct {
                        coeff: Some(mag),
                        factors,
                    })
                }
            } else {
                None
            }
        }
        _ => None,
    }
}

fn format_node(
    node: &Dynamic,
    parent_prec: Prec,
    symbols: &SymbolTable,
    depth: usize,
    f: &mut fmt::Formatter<'_>,
) -> fmt::Result {
    if depth >= MAX_FMT_DEPTH {
        return fmt::Display::fmt(node, f);
    }

    if let Some((is_neg, mag)) = numeral_parts(node) {
        return if is_neg {
            let need_parens = parent_prec > Prec::Unary;
            if need_parens {
                f.write_str("(")?;
            }
            write!(f, "-{mag}")?;
            if need_parens {
                f.write_str(")")?;
            }
            Ok(())
        } else {
            f.write_str(&mag)
        };
    }

    if node.kind() != AstKind::App {
        return fmt::Display::fmt(node, f);
    }

    let Ok(decl) = node.safe_decl() else {
        return fmt::Display::fmt(node, f);
    };
    let raw_name = decl.name();
    let children = node.children();
    let op = classify_op(&raw_name, children.len());

    match op {
        OpKind::True => f.write_str("true"),
        OpKind::False => f.write_str("false"),

        OpKind::Uninterpreted => {
            if children.is_empty() {
                f.write_str(&symbols.display_const(&raw_name))
            } else {
                let (fn_name, _) = split_fresh_suffix(&raw_name);
                format_call(fn_name, &children, symbols, depth, f)
            }
        }

        OpKind::Uminus if children.len() == 1 => {
            let inner = &children[0];
            if let Some((is_neg, mag)) = numeral_parts(inner) {
                if is_neg {
                    return f.write_str(&mag);
                }
                let need_parens = parent_prec > Prec::Unary;
                if need_parens {
                    f.write_str("(")?;
                }
                write!(f, "-{mag}")?;
                if need_parens {
                    f.write_str(")")?;
                }
                return Ok(());
            }
            let need_parens = parent_prec > Prec::Unary;
            if need_parens {
                f.write_str("(")?;
            }
            f.write_str("-")?;
            let child_prec = if starts_with_minus(inner) {
                Prec::Atom
            } else {
                Prec::Unary
            };
            format_node(inner, child_prec, symbols, depth + 1, f)?;
            if need_parens {
                f.write_str(")")?;
            }
            Ok(())
        }

        OpKind::Add => format_add(&children, parent_prec, symbols, depth, f),

        OpKind::Sub => format_sub(&children, parent_prec, symbols, depth, f),

        OpKind::Mul => format_mul(&children, parent_prec, symbols, depth, f),

        OpKind::Div if children.len() == 2 => {
            format_div_or_mod(&children[0], &children[1], " / ", parent_prec, symbols, depth, f)
        }

        OpKind::Mod if children.len() == 2 => {
            format_div_or_mod(&children[0], &children[1], " % ", parent_prec, symbols, depth, f)
        }

        OpKind::Rem if children.len() == 2 => format_call("rem", &children, symbols, depth, f),

        OpKind::Power if children.len() == 2 => format_call("pow", &children, symbols, depth, f),

        OpKind::Abs if children.len() == 1 => format_call("abs", &children, symbols, depth, f),

        OpKind::Eq if children.len() == 2 => {
            format_cmp(&children[0], &children[1], " == ", parent_prec, symbols, depth, f)
        }

        OpKind::Distinct if children.len() == 2 => {
            format_cmp(&children[0], &children[1], " != ", parent_prec, symbols, depth, f)
        }

        OpKind::Distinct => format_call("distinct", &children, symbols, depth, f),

        OpKind::Lt if children.len() == 2 => {
            format_cmp(&children[0], &children[1], " < ", parent_prec, symbols, depth, f)
        }

        OpKind::Le if children.len() == 2 => {
            format_cmp(&children[0], &children[1], " <= ", parent_prec, symbols, depth, f)
        }

        OpKind::Gt if children.len() == 2 => {
            format_cmp(&children[0], &children[1], " > ", parent_prec, symbols, depth, f)
        }

        OpKind::Ge if children.len() == 2 => {
            format_cmp(&children[0], &children[1], " >= ", parent_prec, symbols, depth, f)
        }

        OpKind::Not if children.len() == 1 => {
            format_not(&children[0], parent_prec, symbols, depth, f)
        }

        OpKind::And if !children.is_empty() => {
            let need_parens = parent_prec > Prec::And;
            if need_parens {
                f.write_str("(")?;
            }
            for (i, child) in children.iter().enumerate() {
                if i > 0 {
                    f.write_str(" && ")?;
                }
                format_node(child, Prec::And, symbols, depth + 1, f)?;
            }
            if need_parens {
                f.write_str(")")?;
            }
            Ok(())
        }

        OpKind::Or if !children.is_empty() => {
            let need_parens = parent_prec > Prec::Or;
            if need_parens {
                f.write_str("(")?;
            }
            for (i, child) in children.iter().enumerate() {
                if i > 0 {
                    f.write_str(" || ")?;
                }
                // In Neo, mixing `&&` and `||` requires parentheses.
                let child_prec = if op_kind_of(child) == Some(OpKind::And) {
                    Prec::Xor
                } else {
                    Prec::Or
                };
                format_node(child, child_prec, symbols, depth + 1, f)?;
            }
            if need_parens {
                f.write_str(")")?;
            }
            Ok(())
        }

        OpKind::Xor if !children.is_empty() => {
            let need_parens = parent_prec > Prec::Xor;
            if need_parens {
                f.write_str("(")?;
            }
            for (i, child) in children.iter().enumerate() {
                if i > 0 {
                    f.write_str(" ^ ")?;
                }
                format_node(child, Prec::Xor, symbols, depth + 1, f)?;
            }
            if need_parens {
                f.write_str(")")?;
            }
            Ok(())
        }

        OpKind::Implies if children.len() == 2 => {
            let need_parens = parent_prec > Prec::Implies;
            if need_parens {
                f.write_str("(")?;
            }
            format_node(&children[0], Prec::Or, symbols, depth + 1, f)?;
            f.write_str(" => ")?;
            format_node(&children[1], Prec::Implies, symbols, depth + 1, f)?;
            if need_parens {
                f.write_str(")")?;
            }
            Ok(())
        }

        OpKind::Ite if children.len() == 3 => {
            let need_parens = parent_prec > Prec::Ternary;
            if need_parens {
                f.write_str("(")?;
            }
            format_node(&children[0], Prec::Or, symbols, depth + 1, f)?;
            f.write_str(" ? ")?;
            format_node(&children[1], Prec::Top, symbols, depth + 1, f)?;
            f.write_str(" : ")?;
            format_node(&children[2], Prec::Ternary, symbols, depth + 1, f)?;
            if need_parens {
                f.write_str(")")?;
            }
            Ok(())
        }

        _ => fmt::Display::fmt(node, f),
    }
}

fn format_call(
    name: &str,
    args: &[Dynamic],
    symbols: &SymbolTable,
    depth: usize,
    f: &mut fmt::Formatter<'_>,
) -> fmt::Result {
    f.write_str(name)?;
    f.write_str("(")?;
    for (i, arg) in args.iter().enumerate() {
        if i > 0 {
            f.write_str(", ")?;
        }
        format_node(arg, Prec::Top, symbols, depth + 1, f)?;
    }
    f.write_str(")")
}

fn format_cmp(
    lhs: &Dynamic,
    rhs: &Dynamic,
    op: &str,
    parent_prec: Prec,
    symbols: &SymbolTable,
    depth: usize,
    f: &mut fmt::Formatter<'_>,
) -> fmt::Result {
    let need_parens = parent_prec > Prec::Cmp;
    if need_parens {
        f.write_str("(")?;
    }
    format_node(lhs, Prec::Add, symbols, depth + 1, f)?;
    f.write_str(op)?;
    format_node(rhs, Prec::Add, symbols, depth + 1, f)?;
    if need_parens {
        f.write_str(")")?;
    }
    Ok(())
}

fn format_div_or_mod(
    lhs: &Dynamic,
    rhs: &Dynamic,
    op: &str,
    parent_prec: Prec,
    symbols: &SymbolTable,
    depth: usize,
    f: &mut fmt::Formatter<'_>,
) -> fmt::Result {
    let need_parens = parent_prec > Prec::Mul;
    if need_parens {
        f.write_str("(")?;
    }
    format_node(lhs, Prec::Mul, symbols, depth + 1, f)?;
    f.write_str(op)?;
    format_node(rhs, Prec::Unary, symbols, depth + 1, f)?;
    if need_parens {
        f.write_str(")")?;
    }
    Ok(())
}

fn format_not(
    inner: &Dynamic,
    parent_prec: Prec,
    symbols: &SymbolTable,
    depth: usize,
    f: &mut fmt::Formatter<'_>,
) -> fmt::Result {
    if inner.kind() == AstKind::App
        && let Ok(inner_decl) = inner.safe_decl()
    {
        let inner_children = inner.children();
        let inner_op = classify_op(&inner_decl.name(), inner_children.len());
        match inner_op {
            OpKind::Eq if inner_children.len() == 2 => {
                return format_cmp(
                    &inner_children[0],
                    &inner_children[1],
                    " != ",
                    parent_prec,
                    symbols,
                    depth + 1,
                    f,
                );
            }
            OpKind::Le if inner_children.len() == 2 => {
                return format_cmp(
                    &inner_children[0],
                    &inner_children[1],
                    " > ",
                    parent_prec,
                    symbols,
                    depth + 1,
                    f,
                );
            }
            OpKind::Lt if inner_children.len() == 2 => {
                return format_cmp(
                    &inner_children[0],
                    &inner_children[1],
                    " >= ",
                    parent_prec,
                    symbols,
                    depth + 1,
                    f,
                );
            }
            OpKind::Ge if inner_children.len() == 2 => {
                return format_cmp(
                    &inner_children[0],
                    &inner_children[1],
                    " < ",
                    parent_prec,
                    symbols,
                    depth + 1,
                    f,
                );
            }
            OpKind::Gt if inner_children.len() == 2 => {
                return format_cmp(
                    &inner_children[0],
                    &inner_children[1],
                    " <= ",
                    parent_prec,
                    symbols,
                    depth + 1,
                    f,
                );
            }
            OpKind::Not if inner_children.len() == 1 => {
                return format_node(&inner_children[0], parent_prec, symbols, depth + 1, f);
            }
            _ => {}
        }
    }

    let need_parens = parent_prec > Prec::Unary;
    if need_parens {
        f.write_str("(")?;
    }
    f.write_str("!")?;
    format_node(inner, Prec::Unary, symbols, depth + 1, f)?;
    if need_parens {
        f.write_str(")")?;
    }
    Ok(())
}

enum OrderedTerm {
    Pos(Dynamic),
    Neg(NegatedTerm),
}

fn format_add(
    children: &[Dynamic],
    parent_prec: Prec,
    symbols: &SymbolTable,
    depth: usize,
    f: &mut fmt::Formatter<'_>,
) -> fmt::Result {
    if children.is_empty() {
        return f.write_str("0");
    }
    if children.len() == 1 {
        return format_node(&children[0], parent_prec, symbols, depth + 1, f);
    }

    let mut sym_pos = Vec::new();
    let mut num_pos = Vec::new();
    let mut sym_neg = Vec::new();
    let mut num_neg = Vec::new();

    for child in children {
        if let Some(neg) = extract_negated(child) {
            match neg {
                NegatedTerm::PosNumeral(_) => num_neg.push(neg),
                other => sym_neg.push(other),
            }
        } else if numeral_parts(child).is_some() {
            num_pos.push(child.clone());
        } else {
            sym_pos.push(child.clone());
        }
    }

    // Produce natural algebraic order:
    // - If symbolic positive terms exist: `sym_pos`, then `sym_neg`, then `num_pos`, then `num_neg`
    //   (e.g. `(+ 1 w)` -> `w + 1`, `(+ (- 1) w)` -> `w - 1`, `(+ 1 start (* (- 1) end))` -> `start - end + 1`).
    // - Else if positive numerals exist: `num_pos`, then `sym_neg`, then `num_neg`
    //   (e.g. `(+ 8 (* (- 1) w))` -> `8 - w`).
    // - Else all terms are negative: `sym_neg`, then `num_neg`
    //   (e.g. `(+ (- 1) (* (- 1) x))` -> `-x - 1`).
    let mut ordered = Vec::with_capacity(children.len());
    if !sym_pos.is_empty() {
        ordered.extend(sym_pos.into_iter().map(OrderedTerm::Pos));
        ordered.extend(sym_neg.into_iter().map(OrderedTerm::Neg));
        ordered.extend(num_pos.into_iter().map(OrderedTerm::Pos));
        ordered.extend(num_neg.into_iter().map(OrderedTerm::Neg));
    } else if !num_pos.is_empty() {
        ordered.extend(num_pos.into_iter().map(OrderedTerm::Pos));
        ordered.extend(sym_neg.into_iter().map(OrderedTerm::Neg));
        ordered.extend(num_neg.into_iter().map(OrderedTerm::Neg));
    } else {
        ordered.extend(sym_neg.into_iter().map(OrderedTerm::Neg));
        ordered.extend(num_neg.into_iter().map(OrderedTerm::Neg));
    }

    let need_parens = parent_prec > Prec::Add;
    if need_parens {
        f.write_str("(")?;
    }
    for (i, term) in ordered.iter().enumerate() {
        match (i, term) {
            (0, OrderedTerm::Pos(expr)) => {
                format_node(expr, Prec::Add, symbols, depth + 1, f)?;
            }
            (_, OrderedTerm::Pos(expr)) => {
                f.write_str(" + ")?;
                format_node(expr, Prec::Add, symbols, depth + 1, f)?;
            }
            (0, OrderedTerm::Neg(neg)) => {
                f.write_str("-")?;
                format_negated_magnitude(neg, true, symbols, depth + 1, f)?;
            }
            (_, OrderedTerm::Neg(neg)) => {
                f.write_str(" - ")?;
                format_negated_magnitude(neg, false, symbols, depth + 1, f)?;
            }
        }
    }
    if need_parens {
        f.write_str(")")?;
    }
    Ok(())
}

fn format_negated_magnitude(
    neg: &NegatedTerm,
    is_leading: bool,
    symbols: &SymbolTable,
    depth: usize,
    f: &mut fmt::Formatter<'_>,
) -> fmt::Result {
    match neg {
        NegatedTerm::PosNumeral(mag) => f.write_str(mag),
        NegatedTerm::Expr(expr) => {
            let prec = if starts_with_minus(expr) {
                Prec::Atom
            } else if is_leading {
                Prec::Unary
            } else {
                Prec::Mul
            };
            format_node(expr, prec, symbols, depth, f)
        }
        NegatedTerm::ScaledProduct { coeff, factors } => {
            format_mul_factors(coeff.as_deref(), factors, symbols, depth, f)
        }
    }
}

fn format_sub(
    children: &[Dynamic],
    parent_prec: Prec,
    symbols: &SymbolTable,
    depth: usize,
    f: &mut fmt::Formatter<'_>,
) -> fmt::Result {
    if children.is_empty() {
        return f.write_str("0");
    }
    if children.len() == 1 {
        let need_parens = parent_prec > Prec::Unary;
        if need_parens {
            f.write_str("(")?;
        }
        f.write_str("-")?;
        let child_prec = if starts_with_minus(&children[0]) {
            Prec::Atom
        } else {
            Prec::Unary
        };
        format_node(&children[0], child_prec, symbols, depth + 1, f)?;
        if need_parens {
            f.write_str(")")?;
        }
        return Ok(());
    }

    let need_parens = parent_prec > Prec::Add;
    if need_parens {
        f.write_str("(")?;
    }
    format_node(&children[0], Prec::Add, symbols, depth + 1, f)?;
    for rhs in &children[1..] {
        f.write_str(" - ")?;
        let rhs_prec = if starts_with_minus(rhs) {
            Prec::Atom
        } else {
            Prec::Mul
        };
        format_node(rhs, rhs_prec, symbols, depth + 1, f)?;
    }
    if need_parens {
        f.write_str(")")?;
    }
    Ok(())
}

fn format_mul(
    children: &[Dynamic],
    parent_prec: Prec,
    symbols: &SymbolTable,
    depth: usize,
    f: &mut fmt::Formatter<'_>,
) -> fmt::Result {
    if children.is_empty() {
        return f.write_str("1");
    }
    if children.len() == 1 {
        return format_node(&children[0], parent_prec, symbols, depth + 1, f);
    }

    // `(* (- 1) x)` -> `-x`
    if let Some((true, mag)) = numeral_parts(&children[0])
        && mag == "1"
    {
        let rest = &children[1..];
        if rest.len() == 1 {
            let need_parens = parent_prec > Prec::Unary;
            if need_parens {
                f.write_str("(")?;
            }
            f.write_str("-")?;
            let child_prec = if starts_with_minus(&rest[0]) {
                Prec::Atom
            } else {
                Prec::Unary
            };
            format_node(&rest[0], child_prec, symbols, depth + 1, f)?;
            if need_parens {
                f.write_str(")")?;
            }
            return Ok(());
        }
        let need_parens = parent_prec > Prec::Mul;
        if need_parens {
            f.write_str("(")?;
        }
        f.write_str("-")?;
        format_mul_factors(None, rest, symbols, depth + 1, f)?;
        if need_parens {
            f.write_str(")")?;
        }
        return Ok(());
    }

    let need_parens = parent_prec > Prec::Mul;
    if need_parens {
        f.write_str("(")?;
    }
    format_mul_factors(None, children, symbols, depth + 1, f)?;
    if need_parens {
        f.write_str(")")?;
    }
    Ok(())
}

fn format_mul_factors(
    coeff: Option<&str>,
    factors: &[Dynamic],
    symbols: &SymbolTable,
    depth: usize,
    f: &mut fmt::Formatter<'_>,
) -> fmt::Result {
    let mut emitted = false;
    if let Some(c) = coeff {
        f.write_str(c)?;
        emitted = true;
    }
    for factor in factors {
        if emitted {
            f.write_str(" * ")?;
        }
        // Parenthesize division/modulo inside products because integer `a * (b / c) != (a * b) / c`,
        // and parenthesize trailing negative factors (`a * (-b)`).
        let is_div_or_mod = matches!(op_kind_of(factor), Some(OpKind::Div | OpKind::Mod));
        let child_prec = if emitted && starts_with_minus(factor) {
            Prec::Atom
        } else if is_div_or_mod {
            Prec::Unary
        } else {
            Prec::Mul
        };
        format_node(factor, child_prec, symbols, depth, f)?;
        emitted = true;
    }
    Ok(())
}
