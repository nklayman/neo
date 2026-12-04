use crate::token::Operator;

/// Result of comparing two binary operators in Neo's partial-order precedence matrix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Precedence {
    /// Left operator binds tighter: `(a op1 b) op2 c`.
    Left,
    /// Right operator binds tighter: `a op1 (b op2 c)`.
    Right,
    /// Precedence between the two operators is intentionally unspecified; parentheses are required.
    Ambiguous,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Level {
    Assign,
    Range,
    Add,
    Mul,
    Cmp,
    And,
    Or,
    Shift,
    BitAnd,
    BitOr,
    BitXor,
    Cat,
    UnaryOnly,
}

const fn level_of(op: Operator) -> Level {
    match op {
        Operator::Assign => Level::Assign,
        Operator::Range | Operator::RangeInclusive => Level::Range,
        Operator::Plus | Operator::Minus => Level::Add,
        Operator::Mul | Operator::Div | Operator::Mod => Level::Mul,
        Operator::Eq | Operator::Ne | Operator::Lt | Operator::Le | Operator::Gt | Operator::Ge => {
            Level::Cmp
        }
        Operator::And => Level::And,
        Operator::Or => Level::Or,
        Operator::Shl | Operator::Shr | Operator::Sar => Level::Shift,
        Operator::BitAnd => Level::BitAnd,
        Operator::BitOr => Level::BitOr,
        Operator::BitXor => Level::BitXor,
        Operator::Cat => Level::Cat,
        Operator::Not | Operator::BitNot => Level::UnaryOnly,
    }
}

/// Compare the relative precedence of two binary operators `left` and `right`
/// in `a <left> b <right> c`.
///
/// Neo uses a partial-order precedence matrix where non-obvious combinations
/// (such as mixing bitwise `&`, `|`, `^` with arithmetic or with each other, or
/// mixing `&&` with `||`) are [`Precedence::Ambiguous`] and require explicit
/// parentheses.
///
/// `^` (`BitXor`) binds tighter than comparisons, `&&`, and `||` symmetrically
/// in both directions (`a ^ b == c` and `a == b ^ c`), while remaining ambiguous
/// with `&`, `|`, `+`, `-`, `*`, `/`, `%`, `<<`, `>>`, `>>>`, and `##`.
pub const fn compare_precedence(left: Operator, right: Operator) -> Precedence {
    use Level::*;

    let lp = level_of(left);
    let rp = level_of(right);

    match lp {
        Assign => match rp {
            UnaryOnly => Precedence::Ambiguous,
            _ => Precedence::Right,
        },
        Range => match rp {
            Add | Mul => Precedence::Right,
            _ => Precedence::Ambiguous,
        },
        Cat => match rp {
            Cat => Precedence::Left,
            _ => Precedence::Ambiguous,
        },
        Mul => match rp {
            Range | Add | Mul | Cmp | And | Or => Precedence::Left,
            _ => Precedence::Ambiguous,
        },
        Add => match rp {
            Range | Add | Cmp | And | Or => Precedence::Left,
            Mul => Precedence::Right,
            _ => Precedence::Ambiguous,
        },
        BitAnd => match rp {
            BitAnd | Cmp | And | Or => Precedence::Left,
            _ => Precedence::Ambiguous,
        },
        BitOr => match rp {
            BitOr | Cmp | And | Or => Precedence::Left,
            _ => Precedence::Ambiguous,
        },
        BitXor => match rp {
            BitXor | Cmp | And | Or => Precedence::Left,
            _ => Precedence::Ambiguous,
        },
        Shift => match rp {
            Cmp | And | Or => Precedence::Left,
            _ => Precedence::Ambiguous,
        },
        Cmp => match rp {
            Add | Mul | Shift | BitAnd | BitOr | BitXor => Precedence::Right,
            And | Or => Precedence::Left,
            _ => Precedence::Ambiguous,
        },
        And => match rp {
            Add | Mul | Cmp | Shift | BitAnd | BitOr | BitXor => Precedence::Right,
            And => Precedence::Left,
            _ => Precedence::Ambiguous,
        },
        Or => match rp {
            Add | Mul | Cmp | Shift | BitAnd | BitOr | BitXor => Precedence::Right,
            Or => Precedence::Left,
            _ => Precedence::Ambiguous,
        },
        UnaryOnly => Precedence::Ambiguous,
    }
}
