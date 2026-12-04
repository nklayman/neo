use std::fmt;

use neo_diag::Span;

/// A single lexical token with its half-open UTF-8 byte span.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Token {
    pub kind: TokenKind,
    pub span: Span,
}

impl Token {
    pub const fn new(kind: TokenKind, span: Span) -> Self {
        Self { kind, span }
    }
}

/// The payload and classification of a lexical [`Token`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TokenKind {
    Ident(String),
    Keyword(Keyword),
    Number(u128),
    String(String),
    Operator(Operator),
    Symbol(Symbol),
    Invalid(String),
    Eof,
}

impl fmt::Display for TokenKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TokenKind::Ident(name) => write!(f, "`{name}`"),
            TokenKind::Keyword(kw) => write!(f, "`{kw}`"),
            TokenKind::Number(n) => write!(f, "`{n}`"),
            TokenKind::String(s) => write!(f, "\"{s}\""),
            TokenKind::Operator(op) => write!(f, "`{op}`"),
            TokenKind::Symbol(sym) => write!(f, "`{sym}`"),
            TokenKind::Invalid(raw) => write!(f, "`{raw}`"),
            TokenKind::Eof => write!(f, "end of file"),
        }
    }
}

/// The reserved keywords of Neo.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Keyword {
    If,
    Else,
    For,
    Module,
    Input,
    Output,
    Logic,
    Mod,
    Assign,
    Comb,
    Seq,
    Case,
    As,
    Enum,
    Struct,
    Import,
    Pub,
    Interface,
    Provides,
    Consumes,
    Get,
    Union,
    Match,
    Let,
    Where,
    Reg,
}

impl Keyword {
    /// Every reserved keyword of Neo in declaration order.
    pub const ALL: &'static [Self] = &[
        Self::If,
        Self::Else,
        Self::For,
        Self::Module,
        Self::Input,
        Self::Output,
        Self::Logic,
        Self::Mod,
        Self::Assign,
        Self::Comb,
        Self::Seq,
        Self::Case,
        Self::As,
        Self::Enum,
        Self::Struct,
        Self::Import,
        Self::Pub,
        Self::Interface,
        Self::Provides,
        Self::Consumes,
        Self::Get,
        Self::Union,
        Self::Match,
        Self::Let,
        Self::Where,
        Self::Reg,
    ];

    pub fn from_ident(s: &str) -> Option<Self> {
        match s {
            "if" => Some(Self::If),
            "else" => Some(Self::Else),
            "for" => Some(Self::For),
            "module" => Some(Self::Module),
            "input" => Some(Self::Input),
            "output" => Some(Self::Output),
            "logic" => Some(Self::Logic),
            "mod" => Some(Self::Mod),
            "assign" => Some(Self::Assign),
            "comb" => Some(Self::Comb),
            "seq" => Some(Self::Seq),
            "case" => Some(Self::Case),
            "as" => Some(Self::As),
            "enum" => Some(Self::Enum),
            "struct" => Some(Self::Struct),
            "import" => Some(Self::Import),
            "pub" => Some(Self::Pub),
            "interface" => Some(Self::Interface),
            "provides" => Some(Self::Provides),
            "consumes" => Some(Self::Consumes),
            "get" => Some(Self::Get),
            "union" => Some(Self::Union),
            "match" => Some(Self::Match),
            "let" => Some(Self::Let),
            "where" => Some(Self::Where),
            "reg" => Some(Self::Reg),
            _ => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::If => "if",
            Self::Else => "else",
            Self::For => "for",
            Self::Module => "module",
            Self::Input => "input",
            Self::Output => "output",
            Self::Logic => "logic",
            Self::Mod => "mod",
            Self::Assign => "assign",
            Self::Comb => "comb",
            Self::Seq => "seq",
            Self::Case => "case",
            Self::As => "as",
            Self::Enum => "enum",
            Self::Struct => "struct",
            Self::Import => "import",
            Self::Pub => "pub",
            Self::Interface => "interface",
            Self::Provides => "provides",
            Self::Consumes => "consumes",
            Self::Get => "get",
            Self::Union => "union",
            Self::Match => "match",
            Self::Let => "let",
            Self::Where => "where",
            Self::Reg => "reg",
        }
    }
}

impl fmt::Display for Keyword {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The binary and unary operators of Neo.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Operator {
    Assign,
    Range,
    RangeInclusive,
    Plus,
    Minus,
    Mul,
    Div,
    Mod,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    And,
    Or,
    Not,
    BitAnd,
    BitOr,
    BitXor,
    BitNot,
    Shl,
    Shr,
    Sar,
    Cat,
}

impl Operator {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Assign => "=",
            Self::Range => "..",
            Self::RangeInclusive => "..=",
            Self::Plus => "+",
            Self::Minus => "-",
            Self::Mul => "*",
            Self::Div => "/",
            Self::Mod => "%",
            Self::Eq => "==",
            Self::Ne => "!=",
            Self::Lt => "<",
            Self::Le => "<=",
            Self::Gt => ">",
            Self::Ge => ">=",
            Self::And => "&&",
            Self::Or => "||",
            Self::Not => "!",
            Self::BitAnd => "&",
            Self::BitOr => "|",
            Self::BitXor => "^",
            Self::BitNot => "~",
            Self::Shl => "<<",
            Self::Shr => ">>",
            Self::Sar => ">>>",
            Self::Cat => "##",
        }
    }

    /// Returns true if this operator is valid in prefix unary position (`!`, `~`, `&`, `|`, `^`).
    pub const fn is_unary(self) -> bool {
        matches!(
            self,
            Self::Not | Self::BitNot | Self::BitAnd | Self::BitOr | Self::BitXor
        )
    }

    /// Returns true if this operator can ONLY be used as a unary operator (`!`, `~`).
    pub const fn is_unary_only(self) -> bool {
        matches!(self, Self::Not | Self::BitNot)
    }
}

impl fmt::Display for Operator {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The 16 punctuation symbols of Neo.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Symbol {
    LParen,
    RParen,
    LBracket,
    RBracket,
    LBrace,
    RBrace,
    Comma,
    Dot,
    Colon,
    DoubleColon,
    Semicolon,
    Arrow,
    FatArrow,
    Hash,
    Question,
    At,
}

impl Symbol {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::LParen => "(",
            Self::RParen => ")",
            Self::LBracket => "[",
            Self::RBracket => "]",
            Self::LBrace => "{",
            Self::RBrace => "}",
            Self::Comma => ",",
            Self::Dot => ".",
            Self::Colon => ":",
            Self::DoubleColon => "::",
            Self::Semicolon => ";",
            Self::Arrow => "->",
            Self::FatArrow => "=>",
            Self::Hash => "#",
            Self::Question => "?",
            Self::At => "@",
        }
    }

    /// If this is an opening delimiter, returns its matching closing delimiter.
    pub const fn matching_close(self) -> Option<Self> {
        match self {
            Self::LParen => Some(Self::RParen),
            Self::LBracket => Some(Self::RBracket),
            Self::LBrace => Some(Self::RBrace),
            _ => None,
        }
    }

    pub const fn is_closing_delimiter(self) -> bool {
        matches!(self, Self::RParen | Self::RBracket | Self::RBrace)
    }
}

impl fmt::Display for Symbol {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}
