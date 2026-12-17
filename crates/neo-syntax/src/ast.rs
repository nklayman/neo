use neo_diag::{Diagnostic, FileId, Span};

use crate::token::Operator;

/// Complete output of parsing a single Neo source file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseResult {
    pub ast: SourceFileAst,
    pub diagnostics: Vec<Diagnostic>,
}

/// An identifier with its source span.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Ident {
    pub name: String,
    pub span: Span,
}

impl Ident {
    pub fn new(name: impl Into<String>, span: Span) -> Self {
        Self {
            name: name.into(),
            span,
        }
    }
}

/// Root AST node for a single `.neo` source file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceFileAst {
    pub file: FileId,
    pub imports: Vec<ImportDecl>,
    pub items: Vec<TopLevelItem>,
}

impl SourceFileAst {
    pub fn find_item(&self, name: &str) -> Option<&TopLevelItem> {
        self.items.iter().find(|item| item.name().name == name)
    }
}

/// A top-level declaration (excluding `import`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TopLevelItem {
    Binding(BindingDecl),
    Enum(EnumDecl),
    Struct(StructDecl),
    Union(UnionDecl),
    Interface(InterfaceDecl),
    Module(ModuleDecl),
}

impl TopLevelItem {
    pub fn name(&self) -> &Ident {
        match self {
            Self::Binding(d) => &d.name,
            Self::Enum(d) => &d.name,
            Self::Struct(d) => &d.name,
            Self::Union(d) => &d.name,
            Self::Interface(d) => &d.name,
            Self::Module(d) => &d.name,
        }
    }

    pub fn is_public(&self) -> bool {
        match self {
            Self::Binding(d) => d.is_public,
            Self::Enum(d) => d.is_public,
            Self::Struct(d) => d.is_public,
            Self::Union(d) => d.is_public,
            Self::Interface(d) => d.is_public,
            Self::Module(d) => d.is_public,
        }
    }

    pub fn span(&self) -> Span {
        match self {
            Self::Binding(d) => d.span,
            Self::Enum(d) => d.span,
            Self::Struct(d) => d.span,
            Self::Union(d) => d.span,
            Self::Interface(d) => d.span,
            Self::Module(d) => d.span,
        }
    }
}

/// A single imported item (`Symbol` or `Symbol as Alias`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportItem {
    pub symbol: Ident,
    pub alias: Option<Ident>,
    pub span: Span,
}

impl ImportItem {
    pub fn local_name(&self) -> &Ident {
        self.alias.as_ref().unwrap_or(&self.symbol)
    }
}

/// `pub? import seg0::...::(Item | { Item, ... });`
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportDecl {
    pub is_public: bool,
    pub module_path: Vec<Ident>,
    pub path_span: Span,
    pub items: Vec<ImportItem>,
    pub span: Span,
}

/// `pub? enum Name { V = 0, ... }`
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnumDecl {
    pub is_public: bool,
    pub name: Ident,
    pub variants: Vec<EnumVariant>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnumVariant {
    pub name: Ident,
    pub value: u128,
    pub value_span: Span,
    pub span: Span,
}

/// `pub? struct Name ParamBlock { field [: Type], get name [: Type] => Expr, ... }`
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StructDecl {
    pub is_public: bool,
    pub name: Ident,
    pub params: ParamBlock,
    pub fields: Vec<StructField>,
    pub getters: Vec<StructGetter>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StructField {
    pub name: Ident,
    /// `None` means the `: Type` annotation was omitted (defaults to `Bits(1)`).
    pub ty: Option<Expr>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StructGetter {
    pub name: Ident,
    /// `None` means the `: Type` annotation was omitted (defaults to `Bits(1)`).
    pub ty: Option<Expr>,
    pub body: Expr,
    pub span: Span,
}

/// `pub? union Name ParamBlock { V [(Type)], ... }`
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnionDecl {
    pub is_public: bool,
    pub name: Ident,
    pub params: ParamBlock,
    pub variants: Vec<UnionVariant>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnionVariant {
    pub name: Ident,
    pub payload: Option<Expr>,
    /// Span of the `@reset` attribute marking this as the union's default reset variant.
    pub reset_attr: Option<Span>,
    pub span: Span,
}

/// `pub? interface Name ParamBlock { (let ...; | (input|output) name Timing [: Type];)* }`
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InterfaceDecl {
    pub is_public: bool,
    pub name: Ident,
    pub params: ParamBlock,
    pub items: Vec<InterfaceItem>,
    pub span: Span,
}

impl InterfaceDecl {
    /// Iterates over the directional fields declared on this interface (excluding `let` bindings).
    pub fn fields(&self) -> impl Iterator<Item = &InterfaceField> {
        self.items.iter().filter_map(|item| match item {
            InterfaceItem::Field(f) => Some(f),
            InterfaceItem::Let { .. } => None,
        })
    }
}

/// An item in an `interface` block: either a directional field or a compile-time `let` binding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InterfaceItem {
    Field(InterfaceField),
    Let {
        name: Ident,
        expr: Expr,
        span: Span,
    },
}

impl InterfaceItem {
    pub fn name(&self) -> &Ident {
        match self {
            Self::Field(f) => &f.name,
            Self::Let { name, .. } => name,
        }
    }

    pub fn span(&self) -> Span {
        match self {
            Self::Field(f) => f.span,
            Self::Let { span, .. } => *span,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InterfaceField {
    pub is_output: bool,
    pub name: Ident,
    pub timing: TimingExpr,
    /// `None` means the `: Type` annotation was omitted (defaults to `Bits(1)`).
    pub ty: Option<Expr>,
    pub span: Span,
}

/// `(@top|pub)* module Name ParamBlock { ModuleIo; ... } BlockExpr`
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModuleDecl {
    pub is_top: bool,
    pub is_public: bool,
    pub name: Ident,
    pub params: ParamBlock,
    pub io: Vec<ModuleIo>,
    pub body: BlockExpr,
    pub span: Span,
}

/// Optional parameter list `(name: Type, ...)` and optional `where` invariant block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParamBlock {
    pub params: Vec<ParamDecl>,
    pub invariants: Vec<Expr>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParamDecl {
    pub name: Ident,
    pub ty: Ident,
    /// Arguments of the parameter type, e.g. `Clock(reset: async, active: low)`.
    pub ty_args: Vec<Expr>,
    pub span: Span,
}

/// Timing annotation on a port, interface field, or `logic` signal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TimingExpr {
    /// `(expr)` timing expression (`(t + 1)`, `(Dynamic(clk))`, ...).
    SingleCycle { expr: Box<Expr>, span: Span },
    /// Omitted (constant) timing, carrying a zero-length point span.
    Constant(Span),
}

impl TimingExpr {
    pub fn span(&self) -> Span {
        match self {
            Self::Constant(s) => *s,
            Self::SingleCycle { span, .. } => *span,
        }
    }
}

/// Reset decision of a register (`reg` declaration or `output reg` port).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RegReset {
    /// No reset value and no `noreset`: the type's `@reset` variant applies, if any.
    Default,
    /// `= v`: the value the register takes while its clock's reset is active.
    Value(Expr),
    /// `noreset`: an explicit, unchecked assertion that the register needs no reset.
    NoReset(Span),
}

/// A port, interface, or compile-time `let` declaration in a module IO block (or logic function signature).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModuleIo {
    Port {
        is_output: bool,
        name: Ident,
        timing: TimingExpr,
        /// `None` means the `: Type` annotation was omitted (defaults to `Bits(1)`).
        ty: Option<Expr>,
        /// `Some` for a registered output (`output reg q(t + 1): T = v`).
        reg: Option<RegReset>,
        span: Span,
    },
    Interface {
        is_consumer: bool,
        name: Ident,
        ty: Expr,
        span: Span,
    },
    Let {
        name: Ident,
        expr: Expr,
        span: Span,
    },
    /// `output clk_out: Clock [= expr];` or external `output clk_out: Clock(family: ..., divide: ...);`
    ClockOutput {
        name: Ident,
        /// Optional trusted relationship arguments on `Clock(...)`, e.g. `family: clk_in, divide: 2, phase: 1`.
        ty_args: Vec<Expr>,
        /// Optional clock definition expression (`= clk_in.divide(4)`).
        expr: Option<Expr>,
        span: Span,
    },
}

impl ModuleIo {
    pub fn name(&self) -> &Ident {
        match self {
            Self::Port { name, .. }
            | Self::Interface { name, .. }
            | Self::Let { name, .. }
            | Self::ClockOutput { name, .. } => name,
        }
    }

    pub fn span(&self) -> Span {
        match self {
            Self::Port { span, .. }
            | Self::Interface { span, .. }
            | Self::Let { span, .. }
            | Self::ClockOutput { span, .. } => *span,
        }
    }
}

/// Body of an `assign` statement: either `assign lhs = rhs;` or `assign { ... }`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AssignBody {
    Expr(Expr),
    Block(BlockExpr),
}

impl AssignBody {
    pub fn span(&self) -> Span {
        match self {
            Self::Expr(e) => e.span(),
            Self::Block(b) => b.span,
        }
    }
}

/// Statements inside a module body or block expression.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stmt {
    LogicDecl {
        name: Ident,
        timing: TimingExpr,
        /// `None` means the `: Type` annotation was omitted (defaults to `Bits(1)`).
        ty: Option<Expr>,
        init: Option<Expr>,
        span: Span,
    },
    /// `reg name(timing): Type [= reset | noreset];`
    RegDecl {
        name: Ident,
        timing: TimingExpr,
        /// `None` means the `: Type` annotation was omitted (defaults to `Bits(1)`).
        ty: Option<Expr>,
        reset: RegReset,
        span: Span,
    },
    Assign {
        body: AssignBody,
        span: Span,
    },
    Comb {
        body: Expr,
        span: Span,
    },
    /// `seq <clock> { ... }`. The clock is any `Clock`-valued expression (`clk`, `t.clock`).
    Seq {
        clock: Expr,
        body: Expr,
        span: Span,
    },
    ModInst {
        name: Ident,
        expr: Expr,
        span: Span,
    },
    Let {
        name: Ident,
        expr: Expr,
        span: Span,
    },
    /// Compile-time loop: `for <var> in <iter> { ... }`.
    For {
        var: Ident,
        iter: Expr,
        body: BlockExpr,
        span: Span,
    },
    ExprStmt {
        expr: Expr,
        span: Span,
    },
}

impl Stmt {
    pub fn span(&self) -> Span {
        match self {
            Self::LogicDecl { span, .. }
            | Self::RegDecl { span, .. }
            | Self::Assign { span, .. }
            | Self::Comb { span, .. }
            | Self::Seq { span, .. }
            | Self::ModInst { span, .. }
            | Self::Let { span, .. }
            | Self::For { span, .. }
            | Self::ExprStmt { span, .. } => *span,
        }
    }
}

/// A `{ stmt; ... tail? }` block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockExpr {
    pub stmts: Vec<Stmt>,
    pub tail: Option<Box<Expr>>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CasePattern {
    Wildcard(Span),
    Expr(Expr),
}

impl CasePattern {
    pub fn span(&self) -> Span {
        match self {
            Self::Wildcard(s) => *s,
            Self::Expr(e) => e.span(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaseArm {
    pub pattern: CasePattern,
    pub body: Expr,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MatchPattern {
    Wildcard(Span),
    Variant {
        name: Ident,
        binding: Option<Ident>,
        span: Span,
    },
}

impl MatchPattern {
    pub fn span(&self) -> Span {
        match self {
            Self::Wildcard(s) => *s,
            Self::Variant { span, .. } => *span,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatchArm {
    pub pattern: MatchPattern,
    pub body: Expr,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StructLitField {
    pub name: Ident,
    pub value: Option<Expr>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FieldName {
    Named(Ident),
    Index(u32, Span),
}

impl FieldName {
    pub fn span(&self) -> Span {
        match self {
            Self::Named(id) => id.span,
            Self::Index(_, span) => *span,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BitRange {
    pub msb: Expr,
    pub lsb: Option<Expr>,
    pub span: Span,
}

/// Expressions in Neo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Expr {
    Ident(Ident),
    Number {
        value: u128,
        width: Option<Box<Expr>>,
        span: Span,
    },
    BitString {
        value: String,
        span: Span,
    },
    Tuple {
        elements: Vec<Expr>,
        span: Span,
    },
    Paren {
        expr: Box<Expr>,
        span: Span,
    },
    Lambda {
        params: Vec<Ident>,
        body: Box<Expr>,
        span: Span,
    },
    LogicFn {
        assigns: Vec<Expr>,
        inputs: Vec<ModuleIo>,
        output: Option<Box<ModuleIo>>,
        body: Box<Expr>,
        span: Span,
    },
    Block(BlockExpr),
    If {
        cond: Box<Expr>,
        then_branch: Box<Expr>,
        else_branch: Option<Box<Expr>>,
        else_span: Option<Span>,
        span: Span,
    },
    Case {
        scrutinee: Box<Expr>,
        arms: Vec<CaseArm>,
        span: Span,
    },
    Match {
        scrutinee: Box<Expr>,
        arms: Vec<MatchArm>,
        span: Span,
    },
    StructLit {
        target: Option<Box<Expr>>,
        fields: Vec<StructLitField>,
        span: Span,
    },
    FieldAccess {
        base: Option<Box<Expr>>,
        field: FieldName,
        span: Span,
    },
    Index {
        base: Box<Expr>,
        index: Box<Expr>,
        span: Span,
    },
    Call {
        callee: Box<Expr>,
        args: Vec<Expr>,
        span: Span,
    },
    LogicCall {
        callee: Box<Expr>,
        args: Vec<Expr>,
        span: Span,
    },
    BitSelect {
        base: Box<Expr>,
        ranges: Vec<BitRange>,
        span: Span,
    },
    Unary {
        op: Operator,
        operand: Box<Expr>,
        span: Span,
    },
    Binary {
        op: Operator,
        lhs: Box<Expr>,
        rhs: Box<Expr>,
        span: Span,
    },
    Assign {
        lhs: Box<Expr>,
        rhs: Box<Expr>,
        span: Span,
    },
    /// Compile-time range expression: `start..end` or `start..=end`.
    Range {
        start: Box<Expr>,
        end: Box<Expr>,
        inclusive: bool,
        span: Span,
    },
    /// A named call argument `name: value` (e.g. `Reg(x, reset: 0#8)`).
    NamedArg {
        name: Ident,
        value: Box<Expr>,
        span: Span,
    },
    Ternary {
        cond: Box<Expr>,
        then_expr: Box<Expr>,
        else_expr: Box<Expr>,
        span: Span,
    },
    Error(Span),
}

impl Expr {
    pub fn span(&self) -> Span {
        match self {
            Self::Ident(id) => id.span,
            Self::Block(b) => b.span,
            Self::Error(s) => *s,
            Self::Number { span, .. }
            | Self::BitString { span, .. }
            | Self::Tuple { span, .. }
            | Self::Paren { span, .. }
            | Self::Lambda { span, .. }
            | Self::LogicFn { span, .. }
            | Self::If { span, .. }
            | Self::Case { span, .. }
            | Self::Match { span, .. }
            | Self::StructLit { span, .. }
            | Self::FieldAccess { span, .. }
            | Self::Index { span, .. }
            | Self::Call { span, .. }
            | Self::LogicCall { span, .. }
            | Self::BitSelect { span, .. }
            | Self::Unary { span, .. }
            | Self::Binary { span, .. }
            | Self::Assign { span, .. }
            | Self::Range { span, .. }
            | Self::NamedArg { span, .. }
            | Self::Ternary { span, .. } => *span,
        }
    }

    /// Synthesize the default `Bits(1)` type expression at a point span.
    pub fn default_bits_type(span: Span) -> Self {
        Self::Call {
            callee: Box::new(Self::Ident(Ident::new("Bits", span))),
            args: vec![Self::Number {
                value: 1,
                width: None,
                span,
            }],
            span,
        }
    }
}

impl Expr {
    /// A write port is a statement. It is never a value or an assignable projection.
    pub fn array_write(&self) -> Option<(&Expr, &[Expr], Span)> {
        let Self::Call { callee, args, .. } = self else {
            return None;
        };
        let Self::FieldAccess {
            base: Some(base),
            field: FieldName::Named(name),
            ..
        } = callee.as_ref()
        else {
            return None;
        };
        (name.name == "write").then_some((base, args, name.span))
    }
}

impl Expr {
    pub fn property_call(&self) -> Option<(&str, &[Expr], Span)> {
        let Self::Call { callee, args, span } = self else {
            return None;
        };
        let Self::Ident(name) = callee.as_ref() else {
            return None;
        };
        matches!(name.name.as_str(), "assert" | "assume" | "cover")
            .then_some((&name.name, args, *span))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BindingDecl {
    pub is_public: bool,
    pub name: Ident,
    pub expr: Expr,
    pub span: Span,
}

/// Intrinsic modules have a complete typed port list and a single implementation directive.
impl ModuleDecl {
    pub fn implementation(&self) -> Option<(&str, &[Expr])> {
        let [
            Stmt::ExprStmt {
                expr: Expr::Call { callee, args, .. },
                ..
            },
        ] = self.body.stmts.as_slice()
        else {
            return None;
        };
        let Expr::Ident(id) = callee.as_ref() else {
            return None;
        };
        matches!(id.name.as_str(), "external" | "memory").then_some((&id.name, args))
    }
}
