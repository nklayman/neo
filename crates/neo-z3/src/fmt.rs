use std::collections::{HashMap, HashSet};
use std::fmt::{self, Write as _};

use z3::AstKind;
use z3::ast::{Ast, Dynamic};

const MAX_FMT_DEPTH: usize = 128;
const MAX_FMT_CHARS: usize = 8192;

/// Precedence levels aligned with Neo's expression grammar so pretty-printed Z3
/// expressions emit minimal, unambiguous parentheses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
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
    let mut memo: HashMap<(Dynamic, Prec), String> = HashMap::new();
    let mut out = FmtBuf::new(MAX_FMT_CHARS);
    format_node(root, Prec::Top, &symbols, &mut memo, 0, &mut out);
    f.write_str(&out.out)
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
        let mut visited: HashSet<Dynamic> = HashSet::new();
        table.visit(root, 0, &mut visited);
        table
    }

    fn visit(&mut self, node: &Dynamic, depth: usize, visited: &mut HashSet<Dynamic>) {
        if depth >= MAX_FMT_DEPTH || node.kind() != AstKind::App {
            return;
        }
        if !visited.insert(node.clone()) {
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
            self.visit(child, depth + 1, visited);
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

/// Collects all uninterpreted 0-ary constant names and `clog2(arg)` applications appearing in `root`.
pub(crate) fn collect_free_consts_and_clog2(
    root: &Dynamic,
) -> (HashSet<String>, Vec<(z3::ast::Int, z3::ast::Int)>) {
    fn visit(
        node: &Dynamic,
        depth: usize,
        visited: &mut HashSet<Dynamic>,
        consts: &mut HashSet<String>,
        clog2_apps: &mut Vec<(z3::ast::Int, z3::ast::Int)>,
    ) {
        if depth >= MAX_FMT_DEPTH || node.kind() != AstKind::App {
            return;
        }
        if !visited.insert(node.clone()) {
            return;
        }
        let Ok(decl) = node.safe_decl() else {
            return;
        };
        let children = node.children();
        let raw = decl.name();
        if children.is_empty() {
            if classify_op(&raw, 0) == OpKind::Uninterpreted {
                consts.insert(raw);
            }
            return;
        }
        if raw == "clog2"
            && children.len() == 1
            && let (Some(app_int), Some(arg_int)) = (node.as_int(), children[0].as_int())
        {
            clog2_apps.push((app_int, arg_int));
        }
        for child in &children {
            visit(child, depth + 1, visited, consts, clog2_apps);
        }
    }

    let mut visited = HashSet::new();
    let mut consts = HashSet::new();
    let mut clog2_apps = Vec::new();
    visit(root, 0, &mut visited, &mut consts, &mut clog2_apps);
    (consts, clog2_apps)
}

/// Extracts `(is_negative, magnitude_digits)` from an integer numeral node.
pub(crate) fn numeral_parts(node: &Dynamic) -> Option<(bool, String)> {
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

fn is_and_through_double_not(node: &Dynamic) -> bool {
    match op_kind_of(node) {
        Some(OpKind::And) => true,
        Some(OpKind::Not) => {
            let mut cur = node.clone();
            for _ in 0..MAX_FMT_DEPTH {
                if op_kind_of(&cur) != Some(OpKind::Not) {
                    return op_kind_of(&cur) == Some(OpKind::And);
                }
                let Ok([inner]) = <[Dynamic; 1]>::try_from(cur.children()) else {
                    return false;
                };
                if op_kind_of(&inner) != Some(OpKind::Not) {
                    return false;
                }
                let Ok([next]) = <[Dynamic; 1]>::try_from(inner.children()) else {
                    return false;
                };
                cur = next;
            }
            false
        }
        _ => false,
    }
}

fn starts_with_minus(node: &Dynamic) -> bool {
    let mut cur = node.clone();
    for _ in 0..MAX_FMT_DEPTH {
        if let Some((true, _)) = numeral_parts(&cur) {
            return true;
        }
        match op_kind_of(&cur) {
            Some(OpKind::Uminus) => {
                return cur
                    .children()
                    .first()
                    .is_none_or(|inner| !matches!(numeral_parts(inner), Some((true, _))));
            }
            Some(OpKind::Mul) => {
                let mut children = cur.children().into_iter();
                let Some(first) = children.next() else {
                    return false;
                };
                cur = first;
            }
            _ => return false,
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

type FmtMemo = HashMap<(Dynamic, Prec), String>;

struct FmtBuf {
    out: String,
    limit: usize,
    truncated: bool,
    hit_depth_limit: bool,
}

impl FmtBuf {
    fn new(limit: usize) -> Self {
        Self {
            out: String::new(),
            limit,
            truncated: false,
            hit_depth_limit: false,
        }
    }

    fn remaining(&self) -> usize {
        self.limit.saturating_sub(self.out.len())
    }

    fn mark_truncated(&mut self) {
        if !self.truncated {
            self.truncated = true;
            self.out.push_str("...");
        }
    }

    fn push(&mut self, ch: char) {
        if self.truncated {
            return;
        }
        if self.out.len() + ch.len_utf8() > self.limit {
            self.mark_truncated();
            return;
        }
        self.out.push(ch);
    }

    fn push_str(&mut self, s: &str) {
        if self.truncated {
            return;
        }
        if self.out.len() + s.len() > self.limit {
            self.mark_truncated();
            return;
        }
        self.out.push_str(s);
    }
}

impl fmt::Write for FmtBuf {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        self.push_str(s);
        Ok(())
    }
}

fn format_node(
    node: &Dynamic,
    parent_prec: Prec,
    symbols: &SymbolTable,
    memo: &mut FmtMemo,
    depth: usize,
    f: &mut FmtBuf,
) {
    if f.truncated {
        return;
    }
    if f.remaining() == 0 {
        f.mark_truncated();
        return;
    }
    if depth >= MAX_FMT_DEPTH {
        f.hit_depth_limit = true;
        let _ = write!(f, "{node}");
        return;
    }

    let is_compound = node.kind() == AstKind::App && node.num_children() > 0;
    if is_compound {
        let key = (node.clone(), parent_prec);
        if let Some(cached) = memo.get(&key) {
            f.push_str(cached);
            return;
        }
        let mut sub = FmtBuf::new(f.remaining());
        format_node_uncached(node, parent_prec, symbols, memo, depth, &mut sub);
        if !sub.truncated && !sub.hit_depth_limit {
            memo.insert(key, sub.out.clone());
        }
        f.out.push_str(&sub.out);
        if sub.truncated {
            f.truncated = true;
        }
        if sub.hit_depth_limit {
            f.hit_depth_limit = true;
        }
        return;
    }

    format_node_uncached(node, parent_prec, symbols, memo, depth, f);
}

fn format_node_uncached(
    node: &Dynamic,
    parent_prec: Prec,
    symbols: &SymbolTable,
    memo: &mut FmtMemo,
    depth: usize,
    f: &mut FmtBuf,
) {
    if let Some((is_neg, mag)) = numeral_parts(node) {
        if is_neg {
            let need_parens = parent_prec > Prec::Unary;
            if need_parens {
                f.push('(');
            }
            let _ = write!(f, "-{mag}");
            if need_parens {
                f.push(')');
            }
        } else {
            f.push_str(&mag);
        }
        return;
    }

    if node.kind() != AstKind::App {
        let _ = write!(f, "{node}");
        return;
    }

    let Ok(decl) = node.safe_decl() else {
        let _ = write!(f, "{node}");
        return;
    };
    let raw_name = decl.name();
    let children = node.children();
    let op = classify_op(&raw_name, children.len());

    match op {
        OpKind::True => f.push_str("true"),
        OpKind::False => f.push_str("false"),

        OpKind::Uninterpreted => {
            if children.is_empty() {
                f.push_str(&symbols.display_const(&raw_name));
            } else {
                let (fn_name, _) = split_fresh_suffix(&raw_name);
                format_call(fn_name, &children, symbols, memo, depth, f);
            }
        }

        OpKind::Uminus if children.len() == 1 => {
            let inner = &children[0];
            if let Some((is_neg, mag)) = numeral_parts(inner) {
                if is_neg {
                    f.push_str(&mag);
                    return;
                }
                let need_parens = parent_prec > Prec::Unary;
                if need_parens {
                    f.push('(');
                }
                let _ = write!(f, "-{mag}");
                if need_parens {
                    f.push(')');
                }
                return;
            }
            format_unary_minus(inner, parent_prec, symbols, memo, depth, f);
        }

        OpKind::Add => format_add(&children, parent_prec, symbols, memo, depth, f),

        OpKind::Sub => format_sub(&children, parent_prec, symbols, memo, depth, f),

        OpKind::Mul => format_mul(&children, parent_prec, symbols, memo, depth, f),

        OpKind::Div if children.len() == 2 => {
            format_div_or_mod(&children[0], &children[1], " / ", parent_prec, symbols, memo, depth, f);
        }

        OpKind::Mod if children.len() == 2 => {
            format_div_or_mod(&children[0], &children[1], " % ", parent_prec, symbols, memo, depth, f);
        }

        OpKind::Rem if children.len() == 2 => format_call("rem", &children, symbols, memo, depth, f),

        OpKind::Power if children.len() == 2 => format_call("pow", &children, symbols, memo, depth, f),

        OpKind::Abs if children.len() == 1 => format_call("abs", &children, symbols, memo, depth, f),

        OpKind::Eq if children.len() == 2 => {
            format_cmp(&children[0], &children[1], " == ", parent_prec, symbols, memo, depth, f);
        }

        OpKind::Distinct if children.len() == 2 => {
            format_cmp(&children[0], &children[1], " != ", parent_prec, symbols, memo, depth, f);
        }

        OpKind::Distinct => format_call("distinct", &children, symbols, memo, depth, f),

        OpKind::Lt if children.len() == 2 => {
            format_cmp(&children[0], &children[1], " < ", parent_prec, symbols, memo, depth, f);
        }

        OpKind::Le if children.len() == 2 => {
            format_cmp(&children[0], &children[1], " <= ", parent_prec, symbols, memo, depth, f);
        }

        OpKind::Gt if children.len() == 2 => {
            format_cmp(&children[0], &children[1], " > ", parent_prec, symbols, memo, depth, f);
        }

        OpKind::Ge if children.len() == 2 => {
            format_cmp(&children[0], &children[1], " >= ", parent_prec, symbols, memo, depth, f);
        }

        OpKind::Not if children.len() == 1 => {
            format_not(&children[0], parent_prec, symbols, memo, depth, f);
        }

        OpKind::And if !children.is_empty() => {
            let need_parens = parent_prec > Prec::And;
            if need_parens {
                f.push('(');
            }
            for (i, child) in children.iter().enumerate() {
                if f.truncated {
                    break;
                }
                if i > 0 {
                    f.push_str(" && ");
                }
                format_node(child, Prec::And, symbols, memo, depth + 1, f);
            }
            if need_parens {
                f.push(')');
            }
        }

        OpKind::Or if !children.is_empty() => {
            let need_parens = parent_prec > Prec::Or;
            if need_parens {
                f.push('(');
            }
            for (i, child) in children.iter().enumerate() {
                if f.truncated {
                    break;
                }
                if i > 0 {
                    f.push_str(" || ");
                }
                // In Neo, mixing `&&` and `||` requires parentheses.
                let child_prec = if is_and_through_double_not(child) {
                    Prec::Xor
                } else {
                    Prec::Or
                };
                format_node(child, child_prec, symbols, memo, depth + 1, f);
            }
            if need_parens {
                f.push(')');
            }
        }

        OpKind::Xor if !children.is_empty() => {
            let need_parens = parent_prec > Prec::Xor;
            if need_parens {
                f.push('(');
            }
            for (i, child) in children.iter().enumerate() {
                if f.truncated {
                    break;
                }
                if i > 0 {
                    f.push_str(" ^ ");
                }
                format_node(child, Prec::Xor, symbols, memo, depth + 1, f);
            }
            if need_parens {
                f.push(')');
            }
        }

        OpKind::Implies if children.len() == 2 => {
            let need_parens = parent_prec > Prec::Implies;
            if need_parens {
                f.push('(');
            }
            format_node(&children[0], Prec::Or, symbols, memo, depth + 1, f);
            f.push_str(" => ");
            format_node(&children[1], Prec::Implies, symbols, memo, depth + 1, f);
            if need_parens {
                f.push(')');
            }
        }

        OpKind::Ite if children.len() == 3 => {
            let need_parens = parent_prec > Prec::Ternary;
            if need_parens {
                f.push('(');
            }
            format_node(&children[0], Prec::Or, symbols, memo, depth + 1, f);
            f.push_str(" ? ");
            format_node(&children[1], Prec::Top, symbols, memo, depth + 1, f);
            f.push_str(" : ");
            format_node(&children[2], Prec::Ternary, symbols, memo, depth + 1, f);
            if need_parens {
                f.push(')');
            }
        }

        _ => {
            let _ = write!(f, "{node}");
        }
    }
}

fn format_call(
    name: &str,
    args: &[Dynamic],
    symbols: &SymbolTable,
    memo: &mut FmtMemo,
    depth: usize,
    f: &mut FmtBuf,
) {
    f.push_str(name);
    f.push('(');
    for (i, arg) in args.iter().enumerate() {
        if f.truncated {
            break;
        }
        if i > 0 {
            f.push_str(", ");
        }
        format_node(arg, Prec::Top, symbols, memo, depth + 1, f);
    }
    f.push(')');
}

#[allow(clippy::too_many_arguments)]
fn format_cmp(
    lhs: &Dynamic,
    rhs: &Dynamic,
    op: &str,
    parent_prec: Prec,
    symbols: &SymbolTable,
    memo: &mut FmtMemo,
    depth: usize,
    f: &mut FmtBuf,
) {
    let need_parens = parent_prec > Prec::Cmp;
    if need_parens {
        f.push('(');
    }
    format_node(lhs, Prec::Add, symbols, memo, depth + 1, f);
    f.push_str(op);
    format_node(rhs, Prec::Add, symbols, memo, depth + 1, f);
    if need_parens {
        f.push(')');
    }
}

#[allow(clippy::too_many_arguments)]
fn format_div_or_mod(
    lhs: &Dynamic,
    rhs: &Dynamic,
    op: &str,
    parent_prec: Prec,
    symbols: &SymbolTable,
    memo: &mut FmtMemo,
    depth: usize,
    f: &mut FmtBuf,
) {
    let need_parens = parent_prec > Prec::Mul;
    if need_parens {
        f.push('(');
    }
    format_node(lhs, Prec::Mul, symbols, memo, depth + 1, f);
    f.push_str(op);
    format_node(rhs, Prec::Unary, symbols, memo, depth + 1, f);
    if need_parens {
        f.push(')');
    }
}

fn format_not(
    inner: &Dynamic,
    parent_prec: Prec,
    symbols: &SymbolTable,
    memo: &mut FmtMemo,
    depth: usize,
    f: &mut FmtBuf,
) {
    if inner.kind() == AstKind::App
        && let Ok(inner_decl) = inner.safe_decl()
    {
        let inner_children = inner.children();
        let inner_op = classify_op(&inner_decl.name(), inner_children.len());
        match inner_op {
            OpKind::Eq if inner_children.len() == 2 => {
                format_cmp(
                    &inner_children[0],
                    &inner_children[1],
                    " != ",
                    parent_prec,
                    symbols,
                    memo,
                    depth + 1,
                    f,
                );
                return;
            }
            OpKind::Le if inner_children.len() == 2 => {
                format_cmp(
                    &inner_children[0],
                    &inner_children[1],
                    " > ",
                    parent_prec,
                    symbols,
                    memo,
                    depth + 1,
                    f,
                );
                return;
            }
            OpKind::Lt if inner_children.len() == 2 => {
                format_cmp(
                    &inner_children[0],
                    &inner_children[1],
                    " >= ",
                    parent_prec,
                    symbols,
                    memo,
                    depth + 1,
                    f,
                );
                return;
            }
            OpKind::Ge if inner_children.len() == 2 => {
                format_cmp(
                    &inner_children[0],
                    &inner_children[1],
                    " < ",
                    parent_prec,
                    symbols,
                    memo,
                    depth + 1,
                    f,
                );
                return;
            }
            OpKind::Gt if inner_children.len() == 2 => {
                format_cmp(
                    &inner_children[0],
                    &inner_children[1],
                    " <= ",
                    parent_prec,
                    symbols,
                    memo,
                    depth + 1,
                    f,
                );
                return;
            }
            OpKind::Not if inner_children.len() == 1 => {
                format_node(&inner_children[0], parent_prec, symbols, memo, depth + 1, f);
                return;
            }
            _ => {}
        }
    }

    let need_parens = parent_prec > Prec::Unary;
    if need_parens {
        f.push('(');
    }
    f.push('!');
    format_node(inner, Prec::Unary, symbols, memo, depth + 1, f);
    if need_parens {
        f.push(')');
    }
}

enum OrderedTerm {
    Pos(Dynamic),
    Neg(NegatedTerm),
}

fn format_unary_minus(
    inner: &Dynamic,
    parent_prec: Prec,
    symbols: &SymbolTable,
    memo: &mut FmtMemo,
    depth: usize,
    f: &mut FmtBuf,
) {
    let need_parens = parent_prec > Prec::Unary;
    if need_parens {
        f.push('(');
    }
    f.push('-');
    let child_prec = if starts_with_minus(inner) {
        Prec::Atom
    } else {
        Prec::Unary
    };
    format_node(inner, child_prec, symbols, memo, depth + 1, f);
    if need_parens {
        f.push(')');
    }
}

fn format_add(
    children: &[Dynamic],
    parent_prec: Prec,
    symbols: &SymbolTable,
    memo: &mut FmtMemo,
    depth: usize,
    f: &mut FmtBuf,
) {
    if children.is_empty() {
        f.push('0');
        return;
    }
    if children.len() == 1 {
        format_node(&children[0], parent_prec, symbols, memo, depth + 1, f);
        return;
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
        f.push('(');
    }
    for (i, term) in ordered.iter().enumerate() {
        if f.truncated {
            break;
        }
        match (i, term) {
            (0, OrderedTerm::Pos(expr)) => {
                format_node(expr, Prec::Add, symbols, memo, depth + 1, f);
            }
            (_, OrderedTerm::Pos(expr)) => {
                f.push_str(" + ");
                format_node(expr, Prec::Add, symbols, memo, depth + 1, f);
            }
            (0, OrderedTerm::Neg(neg)) => {
                f.push('-');
                format_negated_magnitude(neg, true, symbols, memo, depth + 1, f);
            }
            (_, OrderedTerm::Neg(neg)) => {
                f.push_str(" - ");
                format_negated_magnitude(neg, false, symbols, memo, depth + 1, f);
            }
        }
    }
    if need_parens {
        f.push(')');
    }
}

fn format_negated_magnitude(
    neg: &NegatedTerm,
    is_leading: bool,
    symbols: &SymbolTable,
    memo: &mut FmtMemo,
    depth: usize,
    f: &mut FmtBuf,
) {
    match neg {
        NegatedTerm::PosNumeral(mag) => f.push_str(mag),
        NegatedTerm::Expr(expr) => {
            let prec = if starts_with_minus(expr) {
                Prec::Atom
            } else if is_leading {
                Prec::Unary
            } else {
                Prec::Mul
            };
            format_node(expr, prec, symbols, memo, depth, f);
        }
        NegatedTerm::ScaledProduct { coeff, factors } => {
            format_mul_factors(coeff.as_deref(), factors, true, symbols, memo, depth, f);
        }
    }
}

fn format_sub(
    children: &[Dynamic],
    parent_prec: Prec,
    symbols: &SymbolTable,
    memo: &mut FmtMemo,
    depth: usize,
    f: &mut FmtBuf,
) {
    if children.is_empty() {
        f.push('0');
        return;
    }
    if children.len() == 1 {
        format_unary_minus(&children[0], parent_prec, symbols, memo, depth, f);
        return;
    }

    let need_parens = parent_prec > Prec::Add;
    if need_parens {
        f.push('(');
    }
    format_node(&children[0], Prec::Add, symbols, memo, depth + 1, f);
    for rhs in &children[1..] {
        if f.truncated {
            break;
        }
        f.push_str(" - ");
        let rhs_prec = if starts_with_minus(rhs) {
            Prec::Atom
        } else {
            Prec::Mul
        };
        format_node(rhs, rhs_prec, symbols, memo, depth + 1, f);
    }
    if need_parens {
        f.push(')');
    }
}

fn format_mul(
    children: &[Dynamic],
    parent_prec: Prec,
    symbols: &SymbolTable,
    memo: &mut FmtMemo,
    depth: usize,
    f: &mut FmtBuf,
) {
    if children.is_empty() {
        f.push('1');
        return;
    }
    if children.len() == 1 {
        format_node(&children[0], parent_prec, symbols, memo, depth + 1, f);
        return;
    }

    // `(* (- 1) x)` -> `-x`
    if let Some((true, mag)) = numeral_parts(&children[0])
        && mag == "1"
    {
        let rest = &children[1..];
        if rest.len() == 1 {
            format_unary_minus(&rest[0], parent_prec, symbols, memo, depth, f);
            return;
        }
        let need_parens = parent_prec > Prec::Mul;
        if need_parens {
            f.push('(');
        }
        f.push('-');
        format_mul_factors(None, rest, true, symbols, memo, depth + 1, f);
        if need_parens {
            f.push(')');
        }
        return;
    }

    let need_parens = parent_prec > Prec::Mul;
    if need_parens {
        f.push('(');
    }
    format_mul_factors(None, children, false, symbols, memo, depth + 1, f);
    if need_parens {
        f.push(')');
    }
}

fn format_mul_factors(
    coeff: Option<&str>,
    factors: &[Dynamic],
    preceded_by_minus: bool,
    symbols: &SymbolTable,
    memo: &mut FmtMemo,
    depth: usize,
    f: &mut FmtBuf,
) {
    let mut emitted = false;
    if let Some(c) = coeff {
        f.push_str(c);
        emitted = true;
    }
    for factor in factors {
        if f.truncated {
            break;
        }
        if emitted {
            f.push_str(" * ");
        }
        // Parenthesize division/modulo inside products because integer `a * (b / c) != (a * b) / c`,
        // and parenthesize negative factors preceded by `*` or a leading `-` (`a * (-b)`, `-(-b) * c`).
        let is_div_or_mod = matches!(op_kind_of(factor), Some(OpKind::Div | OpKind::Mod));
        let child_prec = if (emitted || preceded_by_minus) && starts_with_minus(factor) {
            Prec::Atom
        } else if is_div_or_mod {
            Prec::Unary
        } else {
            Prec::Mul
        };
        format_node(factor, child_prec, symbols, memo, depth, f);
        emitted = true;
    }
}
