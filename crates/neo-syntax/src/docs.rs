use neo_diag::{FileId, Span};

use crate::lexer::lex;
use crate::operations::Operation;
use crate::token::{Keyword, Operator, Symbol, TokenKind};

/// Link from a hover card to a full documentation page or heading anchor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DocLink {
    pub label: &'static str,
    pub href: &'static str,
    pub kind: &'static str,
}

/// Canonical documentation metadata for a Neo language construct.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HoverDoc {
    pub key: &'static str,
    pub category: &'static str,
    pub signature: &'static str,
    pub excerpt: &'static str,
    pub links: &'static [DocLink],
}

/// Lexer-detected construct span paired with its [`HoverDoc`] key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SyntaxHoverSpan {
    pub span: Span,
    pub doc_key: &'static str,
}

macro_rules! link_guide {
    ($label:expr, $href:expr $(,)?) => {
        DocLink {
            label: $label,
            href: $href,
            kind: "Guide",
        }
    };
}

macro_rules! link_ref {
    ($label:expr, $href:expr $(,)?) => {
        DocLink {
            label: $label,
            href: $href,
            kind: "Reference",
        }
    };
}

/// Returns canonical documentation metadata for every reserved Neo [`Keyword`].
pub const fn keyword_doc(kw: Keyword) -> HoverDoc {
    match kw {
        Keyword::Module => HoverDoc {
            key: "module",
            category: "Declaration",
            signature: "module Name(params...) { ports... } { body... }",
            excerpt: "Declares a hardware module with compile-time parameters, typed and timed I/O ports, and an implementation block.",
            links: &[
                link_guide!("Modules", "/guide/modules"),
                link_ref!(
                    "Type System: Modules",
                    "/language-reference/type-system#interfaces-modules-and-functions",
                ),
            ],
        },
        Keyword::Pub => HoverDoc {
            key: "pub",
            category: "Visibility",
            signature: "pub module | struct | enum | union | interface | let | import",
            excerpt: "Exports a declaration or re-exports an import so other `.neo` files in the project can import and use it.",
            links: &[link_guide!(
                "Visibility: pub and pub import",
                "/guide/projects-and-imports#visibility-pub-and-pub-import",
            )],
        },
        Keyword::Import => HoverDoc {
            key: "import",
            category: "Keyword",
            signature: "import \"path.neo\"::{Item1, Item2 as Alias};",
            excerpt: "Brings exported (`pub`) modules, types, interfaces, and compile-time `let` bindings from another file into scope.",
            links: &[link_guide!(
                "Projects & Imports",
                "/guide/projects-and-imports#import-syntax-path-resolution",
            )],
        },
        Keyword::Where => HoverDoc {
            key: "where",
            category: "Constraint",
            signature: "where cond1, cond2, ...",
            excerpt: "Adds compile-time invariants over `UInt`, `Bool`, `Clock`, and `LogicType` parameters. Neo checks every use symbolically with Z3.",
            links: &[
                link_guide!("where Invariants", "/guide/parameterization#where-invariants"),
                link_ref!(
                    "Static Validation",
                    "/language-reference/verification#_1-parameter-constraints-arithmetic",
                ),
            ],
        },
        Keyword::Input => HoverDoc {
            key: "input",
            category: "Port",
            signature: "input name(timing)[: LogicType];",
            excerpt: "Declares an input port on a module or a provider-read field on an interface. Omitting `: Type` defaults to `Bits(1)`.",
            links: &[link_guide!(
                "Ports & Default Types",
                "/guide/modules#ports-and-default-types",
            )],
        },
        Keyword::Output => HoverDoc {
            key: "output",
            category: "Port",
            signature: "output [reg] name(timing)[: LogicType] [= reset_val];",
            excerpt: "Declares an output port (optionally registered with `output reg`) on a module, or a provider-driven field on an interface.",
            links: &[link_guide!(
                "Ports & Default Types",
                "/guide/modules#ports-and-default-types",
            )],
        },
        Keyword::Provides => HoverDoc {
            key: "provides",
            category: "Interface Port",
            signature: "provides name: InterfaceType;",
            excerpt: "Declares a provided interface bundle on a module: `output` fields are driven by this module and `input` fields are read from the caller.",
            links: &[
                link_guide!("provides and consumes", "/guide/decoupled#provides-and-consumes"),
                link_ref!(
                    "Interfaces",
                    "/language-reference/logic-types/collections#user-defined-interfaces",
                ),
            ],
        },
        Keyword::Consumes => HoverDoc {
            key: "consumes",
            category: "Interface Port",
            signature: "consumes name: InterfaceType;",
            excerpt: "Declares a consumed interface bundle on a module, flipping interface field directions so this module drives `input` fields and reads `output` fields.",
            links: &[
                link_guide!("provides and consumes", "/guide/decoupled#provides-and-consumes"),
                link_ref!(
                    "Interfaces",
                    "/language-reference/logic-types/collections#user-defined-interfaces",
                ),
            ],
        },
        Keyword::Logic => HoverDoc {
            key: "logic",
            category: "Signal",
            signature: "logic name[(timing)][: LogicType] [= expr];",
            excerpt: "Declares a combinational wire signal, even when written inside a `seq` block. Unassigned declarations must be completely driven downstream.",
            links: &[
                link_guide!(
                    "Declaring Logic Values",
                    "/guide/logic-values#declaring-logic-values",
                ),
                link_guide!("reg vs. logic", "/guide/registers-and-resets#reg-vs-logic"),
            ],
        },
        Keyword::Reg => HoverDoc {
            key: "reg",
            category: "Register",
            signature: "reg name(timing)[: LogicType] [= reset_val | noreset];",
            excerpt: "Declares a flip-flop clocked by its timing domain. Can only be assigned inside a `seq` block on that clock, and requires a reset if it drives control decisions.",
            links: &[
                link_guide!("Registers & Resets", "/guide/registers-and-resets"),
                link_ref!(
                    "Declaring Registers",
                    "/language-reference/registers-and-resets#declaring-registers",
                ),
            ],
        },
        Keyword::Mod => HoverDoc {
            key: "mod",
            category: "Instance",
            signature: "mod inst = ModuleName(args...);",
            excerpt: "Instantiates a child module inside a parent module body, exposing its ports and interfaces as `inst.port`.",
            links: &[link_guide!(
                "Instantiating Modules",
                "/guide/modules#defining-and-instantiating-modules",
            )],
        },
        Keyword::Let => HoverDoc {
            key: "let",
            category: "Binding",
            signature: "let name = compile_time_expr;",
            excerpt: "Binds a compile-time value (`UInt`, `Bool`, `LogicType`, `Timing`, or lambda) usable in parameters, port timings, and generate expressions.",
            links: &[
                link_guide!("Parameterization", "/guide/parameterization"),
                link_guide!(
                    "File-Level Bindings",
                    "/guide/projects-and-imports#file-level-bindings",
                ),
            ],
        },
        Keyword::Assign => HoverDoc {
            key: "assign",
            category: "Block",
            signature: "assign target = expr; | assign { ... }",
            excerpt: "Continuously drives one or more combinational wires, outputs, or submodule inputs with single-assignment checking.",
            links: &[
                link_guide!(
                    "Continuous Assignments",
                    "/guide/logic-values#continuous-assignments-assign",
                ),
                link_ref!("Hardware Blocks", "/language-reference/control-flow#hardware-blocks"),
            ],
        },
        Keyword::Comb => HoverDoc {
            key: "comb",
            category: "Block",
            signature: "comb { ... }",
            excerpt: "Combinational control-flow block (`if`, `case`, `match`). Neo enforces single assignment and requires every branch to drive the same signals.",
            links: &[
                link_guide!(
                    "Combinational Blocks",
                    "/guide/logic-values#combinational-blocks-comb",
                ),
                link_ref!("Hardware Blocks", "/language-reference/control-flow#hardware-blocks"),
            ],
        },
        Keyword::Seq => HoverDoc {
            key: "seq",
            category: "Block",
            signature: "seq clock { ... }",
            excerpt: "Sequential block triggered on rising edges of `clock`. Advances `SingleCycle` values by `+ 1` cycle (`t` to `t + 1`) and updates registers.",
            links: &[
                link_guide!(
                    "Sequential Blocks",
                    "/guide/logic-values#sequential-blocks-seq-c",
                ),
                link_ref!(
                    "Cycle Advancement",
                    "/language-reference/timing#cycle-advancement-seq-and-reg",
                ),
            ],
        },
        Keyword::If => HoverDoc {
            key: "if",
            category: "Control Flow",
            signature: "if cond { ... } [else { ... }]",
            excerpt: "Branches hardware logic in `comb`/`seq` or acts as a value expression; when `cond` is a compile-time `Bool`, evaluates statically during elaboration.",
            links: &[
                link_guide!(
                    "Expression Control Flow",
                    "/guide/logic-values#expression-based-control-flow",
                ),
                link_ref!(
                    "Conditionals",
                    "/language-reference/control-flow#conditionals-if-and",
                ),
            ],
        },
        Keyword::Else => HoverDoc {
            key: "else",
            category: "Control Flow",
            signature: "else { ... } | else if cond { ... }",
            excerpt: "Fallback branch for an `if` statement or expression. Required when `if` produces a value.",
            links: &[
                link_guide!(
                    "Expression Control Flow",
                    "/guide/logic-values#expression-based-control-flow",
                ),
                link_ref!(
                    "Conditionals",
                    "/language-reference/control-flow#conditionals-if-and",
                ),
            ],
        },
        Keyword::For => HoverDoc {
            key: "for",
            category: "Generate Loop",
            signature: "for idx in start..end { ... } | for idx in start..=end { ... }",
            excerpt: "Elaboration-time generate loop over a compile-time `Range`. Neo proves symbolically with Z3 that array and bit-slice assignments do not collide across iterations.",
            links: &[
                link_guide!(
                    "Generate Loops (for)",
                    "/guide/parameterization#generate-loops-for",
                ),
                link_ref!(
                    "Generate Loops Reference",
                    "/language-reference/control-flow#generate-loops-for",
                ),
            ],
        },
        Keyword::Case => HoverDoc {
            key: "case",
            category: "Control Flow",
            signature: "case expr { pat => arm, ... }",
            excerpt: "Matches an `Enum`, `Bits`, or `Int` value against constant or masked patterns (e.g., `\"1?0?\"`), with compile-time exhaustiveness checking.",
            links: &[
                link_guide!(
                    "case Expressions",
                    "/guide/logic-values#case-expressions-exhaustiveness",
                ),
                link_ref!(
                    "case & Masked Patterns",
                    "/language-reference/control-flow#case-masked-patterns",
                ),
            ],
        },
        Keyword::Match => HoverDoc {
            key: "match",
            category: "Control Flow",
            signature: "match union_val { Variant(x) => arm, ... }",
            excerpt: "Exhaustively destructures a tagged `union` or `Option(T)`, binding each variant payload safely only inside its matching arm.",
            links: &[
                link_guide!(
                    "Pattern Matching with match",
                    "/guide/unions#pattern-matching-with-match",
                ),
                link_ref!(
                    "match on Unions",
                    "/language-reference/control-flow#match-on-unions-option-t",
                ),
            ],
        },
        Keyword::Enum => HoverDoc {
            key: "enum",
            category: "Type Declaration",
            signature: "enum Name { Variant = value, ... }",
            excerpt: "Declares a finite hardware enumeration encoded in the minimum unsigned bit width (`max(1, bit_len(max_val))`).",
            links: &[
                link_guide!("Enums Guide", "/guide/enums"),
                link_ref!("Enums Reference", "/language-reference/logic-types/enums"),
            ],
        },
        Keyword::Struct => HoverDoc {
            key: "struct",
            category: "Type Declaration",
            signature: "struct Name[(params...)] { field: Type, ... }",
            excerpt: "Declares a composite hardware record packed LSB-first with named fields and optional `get` derived fields.",
            links: &[
                link_guide!("Structs Guide", "/guide/structs"),
                link_ref!("Structs Reference", "/language-reference/logic-types/structs"),
            ],
        },
        Keyword::Union => HoverDoc {
            key: "union",
            category: "Type Declaration",
            signature: "union Name[(params...)] { [@reset] Variant[(Type)], ... }",
            excerpt: "Declares a tagged sum type packed as `[payload (MSB), tag (LSB)]`. Marking a payload-less variant `@reset` sets the default tag reset.",
            links: &[
                link_guide!("Unions & Option", "/guide/unions"),
                link_ref!("Unions Reference", "/language-reference/logic-types/unions"),
            ],
        },
        Keyword::Interface => HoverDoc {
            key: "interface",
            category: "Interface Declaration",
            signature: "interface Name[(params...)] { input|output field(timing): Type; ... }",
            excerpt: "Declares a reusable directional port bundle written from the provider perspective, used with `provides`, `consumes`, and `connect(a, b)`.",
            links: &[
                link_guide!(
                    "Defining Custom Interfaces",
                    "/guide/decoupled#defining-custom-interfaces",
                ),
                link_ref!(
                    "User-Defined Interfaces",
                    "/language-reference/logic-types/collections#user-defined-interfaces",
                ),
            ],
        },
        Keyword::Get => HoverDoc {
            key: "get",
            category: "Struct Getter",
            signature: "get field: Type = expr;",
            excerpt: "Defines a computed zero-storage field inside a `struct` that can be read like an ordinary field (`.field`).",
            links: &[link_guide!(
                "Struct Getters (get)",
                "/guide/structs#struct-getters-get",
            )],
        },
        Keyword::As => HoverDoc {
            key: "as",
            category: "Keyword",
            signature: "import \"path.neo\"::{Name as Alias};",
            excerpt: "Renames an imported declaration locally to avoid name collisions.",
            links: &[link_guide!(
                "Import Syntax",
                "/guide/projects-and-imports#import-syntax-path-resolution",
            )],
        },
    }
}

/// Returns canonical documentation metadata for every built-in vector/array [`Operation`].
pub fn operation_doc(op: Operation) -> HoverDoc {
    let signature = op.signature().2;
    match op {
        Operation::PopCount => HoverDoc {
            key: ".popCount",
            category: "Vector Method",
            signature,
            excerpt: "Counts the number of `1` bits in `x` (returning `Int(0)` when `w == 0`).",
            links: &[
                link_guide!("Picking a Ready Lane", "/guide/bits-and-int#picking-a-ready-lane"),
                link_ref!(
                    "Priority & Population",
                    "/language-reference/logic-types/bits#priority-and-population",
                ),
            ],
        },
        Operation::FirstOne => HoverDoc {
            key: ".firstOne",
            category: "Vector Method",
            signature,
            excerpt: "Returns a mask with only the lowest set bit (bit 0 highest priority), or all zeros if `x == 0`.",
            links: &[
                link_guide!("Picking a Ready Lane", "/guide/bits-and-int#picking-a-ready-lane"),
                link_ref!(
                    "Priority & Population",
                    "/language-reference/logic-types/bits#priority-and-population",
                ),
            ],
        },
        Operation::PriorityEncode => HoverDoc {
            key: ".priorityEncode",
            category: "Vector Method",
            signature,
            excerpt: "Returns `.Valid(i)` for the lowest set bit index `i`, or `.Invalid` if no bit in `x` is set.",
            links: &[
                link_guide!("Picking a Ready Lane", "/guide/bits-and-int#picking-a-ready-lane"),
                link_ref!(
                    "Priority & Population",
                    "/language-reference/logic-types/bits#priority-and-population",
                ),
            ],
        },
        Operation::OneHot => HoverDoc {
            key: ".oneHot",
            category: "Vector Method",
            signature,
            excerpt: "Decodes a `clog2(n)`-bit index into an `n`-bit one-hot mask (all zeros when `idx >= n`).",
            links: &[
                link_guide!("Picking a Ready Lane", "/guide/bits-and-int#picking-a-ready-lane"),
                link_ref!(
                    "Priority & Population",
                    "/language-reference/logic-types/bits#priority-and-population",
                ),
            ],
        },
        Operation::SelectBit => HoverDoc {
            key: ".selectBit",
            category: "Vector Method",
            signature,
            excerpt: "Dynamically selects bit `idx` of `x` (`idx` has width `clog2(w)`), returning `0` if `idx >= w`.",
            links: &[
                link_guide!("Choosing Widths", "/guide/bits-and-int#choosing-widths"),
                link_ref!(
                    "Hardware Selection",
                    "/language-reference/logic-types/bits#hardware-selection-and-truncation",
                ),
            ],
        },
        Operation::SelectSlice => HoverDoc {
            key: ".selectSlice",
            category: "Vector Method",
            signature,
            excerpt: "Dynamically extracts `width` contiguous bits starting at `idx`, zero-filling past the high end of `x`.",
            links: &[
                link_guide!("Choosing Widths", "/guide/bits-and-int#choosing-widths"),
                link_ref!(
                    "Hardware Selection",
                    "/language-reference/logic-types/bits#hardware-selection-and-truncation",
                ),
            ],
        },
        Operation::Truncate => HoverDoc {
            key: ".truncate",
            category: "Vector Method",
            signature,
            excerpt: "Keeps the low `width` bits (`0 <= width <= w`), preserving `Bits` vs. `Int` and signal timing.",
            links: &[
                link_guide!("Choosing Widths", "/guide/bits-and-int#choosing-widths"),
                link_ref!(
                    "Hardware Selection",
                    "/language-reference/logic-types/bits#hardware-selection-and-truncation",
                ),
            ],
        },
        Operation::WideAdd => HoverDoc {
            key: ".wideAdd",
            category: "Int Method",
            signature,
            excerpt: "Adds zero-extended positive-width `Int(w)` operands without losing the carry-out bit.",
            links: &[link_ref!(
                "Widening Arithmetic",
                "/language-reference/logic-types/int#widening-and-signed-arithmetic",
            )],
        },
        Operation::FullMul => HoverDoc {
            key: ".fullMul",
            category: "Int Method",
            signature,
            excerpt: "Computes the full `2 * w`-bit unsigned product of two `Int(w)` operands (`w >= 1`).",
            links: &[link_ref!(
                "Widening Arithmetic",
                "/language-reference/logic-types/int#widening-and-signed-arithmetic",
            )],
        },
        Operation::SDiv => HoverDoc {
            key: ".sdiv",
            category: "Int Method",
            signature,
            excerpt: "Two's-complement signed integer division rounding toward zero; Neo rejects statically known zero divisors.",
            links: &[link_ref!(
                "Signed Arithmetic",
                "/language-reference/logic-types/int#widening-and-signed-arithmetic",
            )],
        },
        Operation::SRem => HoverDoc {
            key: ".srem",
            category: "Int Method",
            signature,
            excerpt: "Two's-complement signed remainder keeping the dividend's sign; Neo rejects statically known zero divisors.",
            links: &[link_ref!(
                "Signed Arithmetic",
                "/language-reference/logic-types/int#widening-and-signed-arithmetic",
            )],
        },
        Operation::SelectOneHot => HoverDoc {
            key: ".selectOneHot",
            category: "Array Method",
            signature,
            excerpt: "Selects from a nonempty array using a `len`-bit mask by ORing all rows whose mask bit is `1`.",
            links: &[
                link_guide!("Working Across Lanes", "/guide/arrays-and-tuples#working-across-lanes"),
                link_ref!(
                    "One-Hot Selection",
                    "/language-reference/logic-types/collections#one-hot-selection-and-pairing",
                ),
            ],
        },
        Operation::Zip => HoverDoc {
            key: ".zip",
            category: "Array Method",
            signature,
            excerpt: "Pairs same-length arrays element-by-element into an array of tuples (`xs[i]` at `.0`, `ys[i]` at `.1`).",
            links: &[
                link_guide!("Working Across Lanes", "/guide/arrays-and-tuples#working-across-lanes"),
                link_ref!(
                    "Pairing Reference",
                    "/language-reference/logic-types/collections#one-hot-selection-and-pairing",
                ),
            ],
        },
        Operation::Reduce => HoverDoc {
            key: ".reduce",
            category: "Array Method",
            signature,
            excerpt: "Combines adjacent array elements in a balanced tree using a two-input associative logic function `fn`.",
            links: &[
                link_guide!("Working Across Lanes", "/guide/arrays-and-tuples#working-across-lanes"),
                link_ref!(
                    "Reduction Reference",
                    "/language-reference/logic-types/collections#indexed-mapping-reduction-and-folding",
                ),
            ],
        },
        Operation::Fold => HoverDoc {
            key: ".fold",
            category: "Array Method",
            signature,
            excerpt: "Chains a logic function `(acc, elem) -> acc` sequentially from index `0` upward starting from `init`.",
            links: &[
                link_guide!("Working Across Lanes", "/guide/arrays-and-tuples#working-across-lanes"),
                link_ref!(
                    "Folding Reference",
                    "/language-reference/logic-types/collections#indexed-mapping-reduction-and-folding",
                ),
            ],
        },
        Operation::MapIndexed => HoverDoc {
            key: ".mapIndexed",
            category: "Array Method",
            signature,
            excerpt: "Applies a two-input logic function `(idx, elem) -> out` across all elements of a nonempty array.",
            links: &[
                link_guide!("Working Across Lanes", "/guide/arrays-and-tuples#working-across-lanes"),
                link_ref!(
                    "Indexed Mapping",
                    "/language-reference/logic-types/collections#indexed-mapping-reduction-and-folding",
                ),
            ],
        },
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AnnotationDoc {
    Top,
    Reset,
}

impl AnnotationDoc {
    const ALL: &'static [Self] = &[Self::Top, Self::Reset];

    const fn doc(self) -> HoverDoc {
        match self {
            Self::Top => HoverDoc {
                key: "@top",
                category: "Annotation",
                signature: "@top module Name(...) { ... }",
                excerpt: "Marks a parameterless-type module as a synthesis and simulation entry point with concrete ports and reset configuration.",
                links: &[link_guide!("@top Modules", "/guide/modules#top-modules")],
            },
            Self::Reset => HoverDoc {
                key: "@reset",
                category: "Annotation",
                signature: "@reset VariantName",
                excerpt: "Designates a payload-less union variant as the default reset value for registers of that type, resetting only tag bits while leaving payload bits unreset.",
                links: &[
                    link_guide!(
                        "Default Reset Variant",
                        "/guide/unions#default-reset-variant-reset",
                    ),
                    link_ref!(
                        "Tag-Only Resets",
                        "/language-reference/registers-and-resets#default-reset-variants-reset",
                    ),
                ],
            },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BuiltinTypeDoc {
    Bits,
    Int,
    Array,
    Tuple,
    Option,
    Valid,
    Invalid,
    Decoupled,
    UInt,
    Bool,
    LogicType,
    Timing,
    Dynamic,
    Clock,
    Range,
}

impl BuiltinTypeDoc {
    const ALL: &'static [Self] = &[
        Self::Bits,
        Self::Int,
        Self::Array,
        Self::Tuple,
        Self::Option,
        Self::Valid,
        Self::Invalid,
        Self::Decoupled,
        Self::UInt,
        Self::Bool,
        Self::LogicType,
        Self::Timing,
        Self::Dynamic,
        Self::Clock,
        Self::Range,
    ];

    const fn doc(self) -> HoverDoc {
        match self {
            Self::Bits => HoverDoc {
                key: "Bits",
                category: "LogicType",
                signature: "Bits(w: UInt) -> LogicType",
                excerpt: "Unsigned 2-state bit vector of compile-time width `w >= 0`. Supports bitwise ops, shifts, concatenation (`##`), and bit slicing (`x{hi:lo}`).",
                links: &[
                    link_guide!("Bits and Int", "/guide/bits-and-int"),
                    link_ref!("Bits Reference", "/language-reference/logic-types/bits"),
                ],
            },
            Self::Int => HoverDoc {
                key: "Int",
                category: "LogicType",
                signature: "Int(w: UInt) -> LogicType",
                excerpt: "Subtype of `Bits(w)` (`Int(w) <: Bits(w)`) adding wrapping arithmetic (`+`, `-`, `*`, `/`, `%`), comparisons, signed ops (`.slt`, `.sdiv`), and `.sextend`.",
                links: &[
                    link_guide!("Bits and Int", "/guide/bits-and-int"),
                    link_ref!("Int Reference", "/language-reference/logic-types/int"),
                ],
            },
            Self::Array => HoverDoc {
                key: "Array",
                category: "LogicType",
                signature: "Array(T: LogicType, len: UInt) -> LogicType",
                excerpt: "Fixed-length hardware array packed LSB-first (`[0]` at LSB). Supports static `arr[i]`, dynamic `.select(idx)`, `.write(idx, v)`, and `.map(fn)`.",
                links: &[
                    link_guide!(
                        "Arrays: Array(T, len)",
                        "/guide/arrays-and-tuples#arrays-array-t-len",
                    ),
                    link_ref!(
                        "Array Reference",
                        "/language-reference/logic-types/collections#array-t-len",
                    ),
                ],
            },
            Self::Tuple => HoverDoc {
                key: "Tuple",
                category: "LogicType",
                signature: "Tuple(T0: LogicType, T1: LogicType, ...) -> LogicType",
                excerpt: "Fixed heterogeneous tuple packed LSB-first with positional `.0`, `.1` access and independent per-element assignment.",
                links: &[
                    link_guide!("Tuples", "/guide/arrays-and-tuples#tuples-tuple-t0-t1"),
                    link_ref!(
                        "Tuple Reference",
                        "/language-reference/logic-types/collections#tuple-t0-t1",
                    ),
                ],
            },
            Self::Option => HoverDoc {
                key: "Option",
                category: "LogicType",
                signature: "Option(T: LogicType) -> LogicType",
                excerpt: "Built-in tagged union `(@reset Invalid, Valid(T))` of width `1 + T.width`. Registers reset only the 1-bit valid tag to `Invalid` by default.",
                links: &[
                    link_guide!("Built-In Option(T)", "/guide/unions#built-in-option-t"),
                    link_ref!(
                        "Option(T) Reference",
                        "/language-reference/logic-types/unions#built-in-option-t",
                    ),
                ],
            },
            Self::Valid => HoverDoc {
                key: "Valid",
                category: "Option Variant",
                signature: ".Valid(value: T) -> Option(T)",
                excerpt: "Active payload variant of `Option(T)` (tag bit `1`). Pattern-matched via `match opt { Valid(x) => ..., Invalid => ... }`.",
                links: &[
                    link_guide!("Built-In Option(T)", "/guide/unions#built-in-option-t"),
                    link_ref!(
                        "Option(T) Reference",
                        "/language-reference/logic-types/unions#built-in-option-t",
                    ),
                ],
            },
            Self::Invalid => HoverDoc {
                key: "Invalid",
                category: "Option Variant",
                signature: ".Invalid -> Option(T)",
                excerpt: "Empty variant of `Option(T)` (tag bit `0`, default `@reset` value). Payload bits are invalid when `.Invalid` is active.",
                links: &[
                    link_guide!("Built-In Option(T)", "/guide/unions#built-in-option-t"),
                    link_ref!(
                        "Option(T) Reference",
                        "/language-reference/logic-types/unions#built-in-option-t",
                    ),
                ],
            },
            Self::Decoupled => HoverDoc {
                key: "Decoupled",
                category: "Built-in Interface",
                signature: "Decoupled(T: LogicType, clk: Clock) -> Interface",
                excerpt: "Built-in ready/valid handshake interface with `input ready(Dynamic(clk)): Bits(1)` and `output req(Dynamic(clk)): Option(T)`.",
                links: &[
                    link_guide!(
                        "Built-In Decoupled",
                        "/guide/decoupled#built-in-decoupled-t-clk-interface",
                    ),
                    link_ref!(
                        "Decoupled Reference",
                        "/language-reference/logic-types/collections#built-in-decoupled-t-clk",
                    ),
                ],
            },
            Self::UInt => HoverDoc {
                key: "UInt",
                category: "Compile-Time Type",
                signature: "UInt (unbounded integer >= 0)",
                excerpt: "Compile-time non-negative integer for widths, array lengths, loop bounds, and cycle delays. Underflow and divide-by-zero are rejected statically.",
                links: &[
                    link_guide!(
                        "UInt & where Constraints",
                        "/guide/parameterization#uint-and-where-constraints",
                    ),
                    link_ref!("UInt Reference", "/language-reference/type-system#uint"),
                ],
            },
            Self::Bool => HoverDoc {
                key: "Bool",
                category: "Compile-Time Type",
                signature: "Bool (true | false)",
                excerpt: "Compile-time boolean used to specialize hardware variants with static `if`, `where` clauses, and parameters.",
                links: &[
                    link_guide!(
                        "Bool Parameters",
                        "/guide/parameterization#bool-parameters-and-compile-time-if",
                    ),
                    link_ref!("Bool Reference", "/language-reference/type-system#bool"),
                ],
            },
            Self::LogicType => HoverDoc {
                key: "LogicType",
                category: "Compile-Time Type",
                signature: "LogicType",
                excerpt: "The compile-time type of hardware types (`Bits(w)`, `Int(w)`, structs, enums, unions, arrays). Enables generic modules and structs.",
                links: &[
                    link_guide!(
                        "LogicType Parameters",
                        "/guide/parameterization#logictype-parameters-and-width",
                    ),
                    link_ref!("LogicType Reference", "/language-reference/type-system#logictype"),
                ],
            },
            Self::Timing => HoverDoc {
                key: "Timing",
                category: "Compile-Time Type",
                signature: "Timing (Constant | SingleCycle | Dynamic)",
                excerpt: "Represents a signal's cycle schedule and clock domain. Supports `t + n` offsets and `t.clock`; signals must align in timing to combine.",
                links: &[
                    link_guide!("Timing & Clock Domains", "/guide/timing-and-clocks"),
                    link_ref!("Timing Reference", "/language-reference/timing"),
                ],
            },
            Self::Dynamic => HoverDoc {
                key: "Dynamic",
                category: "Timing Constructor",
                signature: "Dynamic(clk: Clock) -> Timing",
                excerpt: "Timing for signals that may change on any cycle of `clk` (FSMs, `Decoupled` handshakes, memories, and control registers).",
                links: &[
                    link_guide!(
                        "Three Kinds of Timing",
                        "/guide/timing-and-clocks#three-kinds-of-timing",
                    ),
                    link_ref!(
                        "Dynamic Timing",
                        "/language-reference/timing#_3-dynamic-c-top-on-clock-c",
                    ),
                ],
            },
            Self::Clock => HoverDoc {
                key: "Clock",
                category: "Compile-Time Type",
                signature: "Clock[(reset: sync | async[, active: high | low])] | output c: Clock = ...",
                excerpt: "Clock domain handle passed as a module parameter, declared as a clock output (`output c: Clock = ...`), or extracted via `t.clock`.",
                links: &[
                    link_guide!("Clocks", "/guide/modules#clocks"),
                    link_ref!("Clock Reference", "/language-reference/timing#clocks"),
                ],
            },
            Self::Range => HoverDoc {
                key: "Range",
                category: "Compile-Time Type",
                signature: "Range (start..end | start..=end)",
                excerpt: "Compile-time `UInt` interval used to drive `for` generate loops during elaboration.",
                links: &[
                    link_ref!("Range Reference", "/language-reference/type-system#range"),
                    link_ref!(
                        "Generate Loops",
                        "/language-reference/control-flow#generate-loops-for",
                    ),
                ],
            },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BuiltinFnDoc {
    Reg,
    Synchronize,
    UnsafeCross,
    GraySync,
    HandshakeSync,
    AsyncFifo,
    Clog2,
    Connect,
    Memory,
    External,
    Assert,
    Assume,
    Cover,
}

impl BuiltinFnDoc {
    const ALL: &'static [Self] = &[
        Self::Reg,
        Self::Synchronize,
        Self::UnsafeCross,
        Self::GraySync,
        Self::HandshakeSync,
        Self::AsyncFifo,
        Self::Clog2,
        Self::Connect,
        Self::Memory,
        Self::External,
        Self::Assert,
        Self::Assume,
        Self::Cover,
    ];

    const fn doc(self) -> HoverDoc {
        match self {
            Self::Reg => HoverDoc {
                key: "Reg",
                category: "Built-in Register",
                signature: "Reg(x[, cycles: n][, reset: v | noreset]) -> LogicVal",
                excerpt: "Creates an inline flip-flop delay of `cycles` (default `1`) on `x`'s clock, advancing `SingleCycle` timing from `t` to `t + cycles`.",
                links: &[
                    link_guide!(
                        "Cycle-Checked Pipelines",
                        "/guide/timing-and-clocks#building-cycle-checked-pipelines",
                    ),
                    link_ref!(
                        "Cycle Advancement",
                        "/language-reference/timing#cycle-advancement-seq-and-reg",
                    ),
                ],
            },
            Self::Synchronize => HoverDoc {
                key: "Synchronize",
                category: "Clock-Domain Crossing",
                signature: "Synchronize(x: Bits(1), clk: Clock[, stages: n]) -> Bits(1)",
                excerpt: "Synchronizes a 1-bit signal from any clock into `Dynamic(clk)` through an unreset flop chain (`stages >= 2`, default `2`), exempt from register reset rules. For multi-bit signals use `GraySync`, `HandshakeSync`, `AsyncFifo`, or `UnsafeCross`.",
                links: &[
                    link_guide!(
                        "Clock-Domain Crossing",
                        "/guide/timing-and-clocks#crossing-clock-domains-synchronize",
                    ),
                    link_ref!(
                        "Synchronizers",
                        "/language-reference/timing#crossing-clock-domains-synchronize",
                    ),
                ],
            },
            Self::UnsafeCross => HoverDoc {
                key: "UnsafeCross",
                category: "Clock-Domain Crossing",
                signature: "UnsafeCross(x: T, clk: Clock[, stages: n]) -> T",
                excerpt: "Explicit unchecked multi-bit crossing into `Dynamic(clk)` for quasi-static configuration or handshake-held buses (`stages >= 0`, default `0`). Unlike `Synchronize`, accepts any logic type without guaranteeing glitch freedom.",
                links: &[
                    link_guide!(
                        "Multi-Bit Clock Crossings",
                        "/guide/timing-and-clocks#multi-bit-crossings",
                    ),
                    link_ref!(
                        "Multi-Bit Crossings",
                        "/language-reference/timing#multi-bit-crossings",
                    ),
                ],
            },
            Self::GraySync => HoverDoc {
                key: "GraySync",
                category: "Clock-Domain Crossing",
                signature: "GraySync(x: Bits(w) | Int(w), clk: Clock[, stages: n]) -> Bits(w) | Int(w)",
                excerpt: "Synchronizes a counter across clocks by encoding binary to Gray on `x`'s clock, passing `stages >= 2` (default `2`) flops on `clk`, and decoding Gray back to binary. Safe only when `x` steps by at most +/-1 per source cycle.",
                links: &[
                    link_guide!(
                        "Multi-Bit Clock Crossings",
                        "/guide/timing-and-clocks#multi-bit-crossings",
                    ),
                    link_ref!(
                        "Multi-Bit Crossings",
                        "/language-reference/timing#multi-bit-crossings",
                    ),
                ],
            },
            Self::HandshakeSync => HoverDoc {
                key: "HandshakeSync",
                category: "Clock-Domain Crossing Module",
                signature: "HandshakeSync(T: LogicType, src_clk: Clock, dst_clk: Clock[, stages: n]) -> Module",
                excerpt: "Closed-loop toggle-handshake synchronizer with `consumer enq: Decoupled(T, src_clk)` and `deq: Decoupled(T, dst_clk)` for coherent multi-bit transfers (`stages >= 2`, default `2`; requires resets on both clocks).",
                links: &[
                    link_guide!(
                        "Multi-Bit Clock Crossings",
                        "/guide/timing-and-clocks#multi-bit-crossings",
                    ),
                    link_ref!(
                        "Multi-Bit Crossings",
                        "/language-reference/timing#multi-bit-crossings",
                    ),
                ],
            },
            Self::AsyncFifo => HoverDoc {
                key: "AsyncFifo",
                category: "Clock-Domain Crossing Module",
                signature: "AsyncFifo(T: LogicType, depth: UInt, wr_clk: Clock, rd_clk: Clock[, stages: n]) -> Module",
                excerpt: "Gray-coded dual-clock FIFO (`depth >= 2` power of two) with `consumer enq: Decoupled(T, wr_clk)` and `deq: Decoupled(T, rd_clk)` (`stages >= 2`, default `2`; requires resets on both clocks).",
                links: &[
                    link_guide!(
                        "Multi-Bit Clock Crossings",
                        "/guide/timing-and-clocks#multi-bit-crossings",
                    ),
                    link_ref!(
                        "Multi-Bit Crossings",
                        "/language-reference/timing#multi-bit-crossings",
                    ),
                ],
            },
            Self::Clog2 => HoverDoc {
                key: "clog2",
                category: "Built-in Function",
                signature: "clog2(n: UInt) -> UInt",
                excerpt: "Computes the ceiling base-2 logarithm of `n` (`n >= 1`), commonly used to size address and shift-amount bit widths.",
                links: &[link_guide!(
                    "UInt & where Constraints",
                    "/guide/parameterization#uint-and-where-constraints",
                )],
            },
            Self::Connect => HoverDoc {
                key: "connect",
                category: "Built-in Directive",
                signature: "connect(a: Interface, b: Interface);",
                excerpt: "Wires compatible provider and consumer interfaces at module top level, checking matching parameters, clock domain, and single drivers.",
                links: &[
                    link_guide!(
                        "Connecting Interfaces",
                        "/guide/decoupled#connecting-interfaces-with-connect-a-b",
                    ),
                    link_ref!(
                        "Interface Reference",
                        "/language-reference/logic-types/collections#user-defined-interfaces",
                    ),
                ],
            },
            Self::Memory => HoverDoc {
                key: "memory",
                category: "Module Directive",
                signature: "memory([wr_clk, ]clk_or_rd_clk, depth, sync_read[, init_val]);",
                excerpt: "Implements a module body as a parameterized multi-port RAM (single-clock or dual-clock write/read) with byte-enable write masks and selectable sync or async reads.",
                links: &[link_ref!(
                    "Memory Modules",
                    "/language-reference/hardware-modules#memory",
                )],
            },
            Self::External => HoverDoc {
                key: "external",
                category: "Module Directive",
                signature: "external([clk1, ...]);",
                excerpt: "Declares a black-box module whose implementation is provided by external SystemVerilog while keeping typed and timed Neo ports, plus optional trusted clock outputs `output clk_out: Clock(family: clk_in, divide: k)`.",
                links: &[link_ref!(
                    "External Modules",
                    "/language-reference/hardware-modules#external-modules",
                )],
            },
            Self::Assert => HoverDoc {
                key: "assert",
                category: "Clocked Property",
                signature: "assert(cond: Bits(1), \"message\");",
                excerpt: "Requires `cond` on active rising clock edges inside `seq` (disabled during reset). Enforced by `neo sim` and emitted to SystemVerilog.",
                links: &[
                    link_ref!(
                        "Clocked Properties",
                        "/language-reference/verification#clocked-properties",
                    ),
                    link_guide!(
                        "RAM & Assertions",
                        "/guide/simulation-and-testing#ram-and-clocked-assertions",
                    ),
                ],
            },
            Self::Assume => HoverDoc {
                key: "assume",
                category: "Clocked Property",
                signature: "assume(cond: Bits(1), \"message\");",
                excerpt: "States a clocked environment assumption inside `seq`, lowered to SystemVerilog `assume` and preserved in Hardware IR.",
                links: &[link_ref!(
                    "Clocked Properties",
                    "/language-reference/verification#clocked-properties",
                )],
            },
            Self::Cover => HoverDoc {
                key: "cover",
                category: "Clocked Property",
                signature: "cover(cond: Bits(1), \"message\");",
                excerpt: "Marks a clocked coverage point of interest inside `seq`, lowered to SystemVerilog `cover`.",
                links: &[link_ref!(
                    "Clocked Properties",
                    "/language-reference/verification#clocked-properties",
                )],
            },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ContextKeywordDoc {
    Noreset,
    Sync,
    Async,
}

impl ContextKeywordDoc {
    const ALL: &'static [Self] = &[Self::Noreset, Self::Sync, Self::Async];

    const fn doc(self) -> HoverDoc {
        match self {
            Self::Noreset => HoverDoc {
                key: "noreset",
                category: "Reset Policy",
                signature: "reg name(timing): Type noreset; | Reg(x, noreset)",
                excerpt: "Explicitly opts a register out of reset checking when you guarantee it is always written before any power-up control read.",
                links: &[
                    link_guide!(
                        "Explicit Opt-Out (noreset)",
                        "/guide/registers-and-resets#explicit-opt-out-noreset",
                    ),
                    link_ref!(
                        "Registers & Resets",
                        "/language-reference/registers-and-resets#declaring-registers",
                    ),
                ],
            },
            Self::Sync => HoverDoc {
                key: "sync",
                category: "Clock Reset Policy",
                signature: "Clock(reset: sync[, active: high | low])",
                excerpt: "Configures a clock parameter with a synchronous reset sampled on the rising clock edge.",
                links: &[
                    link_guide!(
                        "Resets Belong to Clocks",
                        "/guide/registers-and-resets#resets-belong-to-clocks",
                    ),
                    link_ref!(
                        "Reset Policies",
                        "/language-reference/registers-and-resets#resets-belong-to-clocks",
                    ),
                ],
            },
            Self::Async => HoverDoc {
                key: "async",
                category: "Clock Reset Policy",
                signature: "Clock(reset: async[, active: high | low])",
                excerpt: "Configures a clock parameter with an asynchronous reset that clears registers immediately regardless of the clock edge.",
                links: &[
                    link_guide!(
                        "Resets Belong to Clocks",
                        "/guide/registers-and-resets#resets-belong-to-clocks",
                    ),
                    link_ref!(
                        "Reset Policies",
                        "/language-reference/registers-and-resets#resets-belong-to-clocks",
                    ),
                ],
            },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DotBuiltinDoc {
    Clock,
    On,
    Width,
    HasReset,
    Divide,
    Gate,
    WithResetFrom,
    CastTo,
    AsInt,
    ZExtend,
    SExtend,
    Repeat,
    Slt,
    Slte,
    Sgt,
    Sgte,
    Select,
    Write,
    Map,
    ToBits,
    ToInt,
}

impl DotBuiltinDoc {
    const ALL: &'static [Self] = &[
        Self::Clock,
        Self::On,
        Self::Width,
        Self::HasReset,
        Self::Divide,
        Self::Gate,
        Self::WithResetFrom,
        Self::CastTo,
        Self::AsInt,
        Self::ZExtend,
        Self::SExtend,
        Self::Repeat,
        Self::Slt,
        Self::Slte,
        Self::Sgt,
        Self::Sgte,
        Self::Select,
        Self::Write,
        Self::Map,
        Self::ToBits,
        Self::ToInt,
    ];

    const fn doc(self) -> HoverDoc {
        match self {
            Self::Clock => HoverDoc {
                key: ".clock",
                category: "Timing Property",
                signature: "t.clock -> Clock",
                excerpt: "Extracts the underlying `Clock` domain from a `Timing` value, for example to drive a `seq t.clock { ... }` block.",
                links: &[
                    link_guide!("Timing & Clock Domains", "/guide/timing-and-clocks"),
                    link_ref!("Clocks", "/language-reference/timing#clocks"),
                ],
            },
            Self::On => HoverDoc {
                key: ".on",
                category: "Timing Method",
                signature: "t.on(c2: Clock) -> Timing",
                excerpt: "Reinterprets the single-cycle instant `t` on aligned clock `c2` in the same family when Z3 proves the instant falls on an edge of `c2` (`(offset + p1 - p2) mod k2 == 0`).",
                links: &[
                    link_guide!("Timing & Clock Domains", "/guide/timing-and-clocks"),
                    link_ref!("Aligned Clocks", "/language-reference/timing#clocks"),
                ],
            },
            Self::Width => HoverDoc {
                key: ".width",
                category: "Type Property",
                signature: "T.width -> UInt",
                excerpt: "Evaluates to the total packed bit width of any `LogicType` at compile time, including generic type parameters.",
                links: &[
                    link_guide!(
                        "LogicType & .width",
                        "/guide/parameterization#logictype-parameters-and-width",
                    ),
                    link_ref!(
                        "Universal Properties",
                        "/language-reference/logic-types/collections#universal-properties-methods",
                    ),
                ],
            },
            Self::HasReset => HoverDoc {
                key: ".hasReset",
                category: "Clock Property",
                signature: "clk.hasReset -> Bool",
                excerpt: "Compile-time `Bool` telling whether `clk` carries a reset at `@top`, usable in `where clk.hasReset` constraints or static `if`.",
                links: &[
                    link_guide!(
                        "Resets Belong to Clocks",
                        "/guide/registers-and-resets#resets-belong-to-clocks",
                    ),
                    link_ref!("Clock Type", "/language-reference/type-system#clock"),
                ],
            },
            Self::Divide => HoverDoc {
                key: ".divide",
                category: "Clock Method",
                signature: "clk.divide(k: UInt[, phase: p]) -> Clock",
                excerpt: "Derives an aligned divided clock ticking on root cycles `n mod k == p` (`k >= 1`, `0 <= p < k`), composing cleanly and inheriting `clk`'s reset.",
                links: &[
                    link_guide!("Timing & Clock Domains", "/guide/timing-and-clocks"),
                    link_ref!("Clocks", "/language-reference/timing#clocks"),
                ],
            },
            Self::Gate => HoverDoc {
                key: ".gate",
                category: "Clock Method",
                signature: "clk.gate(en: Bits(1)) -> Clock",
                excerpt: "Derives a gated clock that ticks only on edges of `clk` where `en` is `1`. Modules on `Dynamic(clk.gate(en))` stall cleanly.",
                links: &[
                    link_guide!("Gated Clocks", "/guide/timing-and-clocks#gated-clocks"),
                    link_ref!("Gated Clocks Reference", "/language-reference/timing#gated-clocks"),
                ],
            },
            Self::WithResetFrom => HoverDoc {
                key: ".withResetFrom",
                category: "Clock Method",
                signature: "clk.withResetFrom(other: Clock) -> Clock",
                excerpt: "Attaches `other`'s reset to `clk` through a 2-stage asynchronous-assert, synchronous-release reset synchronizer.",
                links: &[
                    link_guide!(
                        "Reset Synchronizers",
                        "/guide/timing-and-clocks#reset-synchronizers-withresetfrom",
                    ),
                    link_ref!(
                        "Resets of Derived Clocks",
                        "/language-reference/registers-and-resets#resets-belong-to-clocks",
                    ),
                ],
            },
            Self::CastTo => HoverDoc {
                key: ".castTo",
                category: "Universal Method",
                signature: "castTo(T: LogicType) -> T",
                excerpt: "Reinterprets a hardware value's packed bits as `T` while preserving timing, checked at compile time to have equal bit width.",
                links: &[
                    link_guide!(
                        "Bit-Width Reinterpretation",
                        "/guide/arrays-and-tuples#bit-width-reinterpretation-castto-t",
                    ),
                    link_ref!(
                        "Universal Methods",
                        "/language-reference/logic-types/collections#universal-properties-methods",
                    ),
                ],
            },
            Self::AsInt => HoverDoc {
                key: ".asInt",
                category: "Bits Method",
                signature: "asInt() -> Int(w)",
                excerpt: "Converts `Bits(w)` to `Int(w)` with the same bit pattern and timing, unlocking arithmetic and integer comparisons.",
                links: &[
                    link_guide!("Methods & Width", "/guide/bits-and-int#methods-and-type-width"),
                    link_ref!("Bits Methods", "/language-reference/logic-types/bits#methods"),
                ],
            },
            Self::ZExtend => HoverDoc {
                key: ".zextend",
                category: "Vector Method",
                signature: "zextend(w: UInt) -> Bits(w) | Int(w)",
                excerpt: "Zero-extends a bit vector or integer to `w2 >= w`, preserving `Bits` vs. `Int` and operand timing.",
                links: &[
                    link_guide!("Methods & Width", "/guide/bits-and-int#methods-and-type-width"),
                    link_ref!("Bits Methods", "/language-reference/logic-types/bits#methods"),
                ],
            },
            Self::SExtend => HoverDoc {
                key: ".sextend",
                category: "Int Method",
                signature: "sextend(w: UInt) -> Int(w)",
                excerpt: "Sign-extends `x: Int(w)` (`w >= 1`) to `w2 >= w` by replicating the MSB sign bit.",
                links: &[
                    link_guide!(
                        "Arithmetic & Signed Ops",
                        "/guide/bits-and-int#arithmetic-and-comparisons-int-only",
                    ),
                    link_ref!("Int Methods", "/language-reference/logic-types/int#methods"),
                ],
            },
            Self::Repeat => HoverDoc {
                key: ".repeat",
                category: "Vector Method",
                signature: "repeat(n: UInt) -> Bits(w * n) | Int(w * n)",
                excerpt: "Concatenates `n` copies of `x` (`w >= 1`, `n >= 1`), preserving `Bits` vs. `Int` and timing.",
                links: &[
                    link_guide!("Methods & Width", "/guide/bits-and-int#methods-and-type-width"),
                    link_ref!("Bits Methods", "/language-reference/logic-types/bits#methods"),
                ],
            },
            Self::Slt => HoverDoc {
                key: ".slt",
                category: "Int Method",
                signature: "slt(rhs) -> Bits(1)",
                excerpt: "Two's-complement signed less-than comparison (`w >= 1`), combining the timings of `x` and `rhs`.",
                links: &[
                    link_guide!(
                        "Signed Comparisons",
                        "/guide/bits-and-int#arithmetic-and-comparisons-int-only",
                    ),
                    link_ref!("Int Methods", "/language-reference/logic-types/int#methods"),
                ],
            },
            Self::Slte => HoverDoc {
                key: ".slte",
                category: "Int Method",
                signature: "slte(rhs) -> Bits(1)",
                excerpt: "Two's-complement signed less-than-or-equal comparison (`w >= 1`), combining operand timings.",
                links: &[
                    link_guide!(
                        "Signed Comparisons",
                        "/guide/bits-and-int#arithmetic-and-comparisons-int-only",
                    ),
                    link_ref!("Int Methods", "/language-reference/logic-types/int#methods"),
                ],
            },
            Self::Sgt => HoverDoc {
                key: ".sgt",
                category: "Int Method",
                signature: "sgt(rhs) -> Bits(1)",
                excerpt: "Two's-complement signed greater-than comparison (`w >= 1`), combining operand timings.",
                links: &[
                    link_guide!(
                        "Signed Comparisons",
                        "/guide/bits-and-int#arithmetic-and-comparisons-int-only",
                    ),
                    link_ref!("Int Methods", "/language-reference/logic-types/int#methods"),
                ],
            },
            Self::Sgte => HoverDoc {
                key: ".sgte",
                category: "Int Method",
                signature: "sgte(rhs) -> Bits(1)",
                excerpt: "Two's-complement signed greater-than-or-equal comparison (`w >= 1`), combining operand timings.",
                links: &[
                    link_guide!(
                        "Signed Comparisons",
                        "/guide/bits-and-int#arithmetic-and-comparisons-int-only",
                    ),
                    link_ref!("Int Methods", "/language-reference/logic-types/int#methods"),
                ],
            },
            Self::Select => HoverDoc {
                key: ".select",
                category: "Array Method",
                signature: "select(idx) -> elem",
                excerpt: "Dynamically multiplexes an `Array(T, len)` using a `clog2(len)`-bit hardware index, returning zero if `idx >= len`.",
                links: &[
                    link_guide!(
                        "Dynamic Indexing",
                        "/guide/arrays-and-tuples#dynamic-indexing-select-idx",
                    ),
                    link_ref!(
                        "Array Reference",
                        "/language-reference/logic-types/collections#array-t-len",
                    ),
                ],
            },
            Self::Write => HoverDoc {
                key: ".write",
                category: "Array Method",
                signature: "arr.write(idx, value);",
                excerpt: "Writes `value` to a single dynamically addressed row of a register array inside `seq`, generating a decoder and per-row enable.",
                links: &[
                    link_guide!(
                        "Decoded Register Writes",
                        "/guide/arrays-and-tuples#decoded-register-writes",
                    ),
                    link_ref!(
                        "Write Ports",
                        "/language-reference/logic-types/collections#write-ports",
                    ),
                ],
            },
            Self::Map => HoverDoc {
                key: ".map",
                category: "Array Method",
                signature: "map(fn) -> Array",
                excerpt: "Applies a single-input logic function `fn` across every element of `arr` in parallel hardware.",
                links: &[
                    link_guide!(
                        "Functional Mapping",
                        "/guide/arrays-and-tuples#functional-mapping-map-fn",
                    ),
                    link_ref!(
                        "Array Reference",
                        "/language-reference/logic-types/collections#array-t-len",
                    ),
                ],
            },
            Self::ToBits => HoverDoc {
                key: ".toBits",
                category: "Compile-Time Method",
                signature: "toBits(w: UInt) -> Bits(w) | toBits() -> Bits(1)",
                excerpt: "Converts a compile-time `UInt` or `Bool` into a `Constant`-timed `Bits` literal.",
                links: &[
                    link_ref!("UInt Type", "/language-reference/type-system#uint"),
                    link_ref!(
                        "Literals & Coercion",
                        "/language-reference/logic-types/bits#literals-coercion",
                    ),
                ],
            },
            Self::ToInt => HoverDoc {
                key: ".toInt",
                category: "Compile-Time Method",
                signature: "toInt(w: UInt) -> Int(w)",
                excerpt: "Converts a compile-time `UInt` into a `Constant`-timed `Int(w)` constant, checking at compile time that `n` fits in `w` bits.",
                links: &[
                    link_ref!("UInt Type", "/language-reference/type-system#uint"),
                    link_ref!(
                        "Int Constants",
                        "/language-reference/logic-types/int#constructor-constants",
                    ),
                ],
            },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OperatorDoc {
    Cat,
    Sar,
    Range,
    RangeInclusive,
    SizedHash,
}

impl OperatorDoc {
    const ALL: &'static [Self] = &[
        Self::Cat,
        Self::Sar,
        Self::Range,
        Self::RangeInclusive,
        Self::SizedHash,
    ];

    const fn doc(self) -> HoverDoc {
        match self {
            Self::Cat => HoverDoc {
                key: "##",
                category: "Operator",
                signature: "lhs ## rhs -> Bits(w1 + w2) | Int(w1 + w2)",
                excerpt: "Bitwise concatenation placing `lhs` in the upper (MSB) bits and `rhs` in the lower (LSB) bits.",
                links: &[
                    link_guide!("Concatenation", "/guide/bits-and-int#concatenation"),
                    link_ref!(
                        "Binary Operators",
                        "/language-reference/logic-types/bits#binary-operators",
                    ),
                ],
            },
            Self::Sar => HoverDoc {
                key: ">>>",
                category: "Operator",
                signature: "x >>> shift -> Bits(w) | Int(w)",
                excerpt: "Arithmetic right shift preserving and replicating the sign (MSB) bit of `x`, unlike logical `>>` which shifts in zeros.",
                links: &[
                    link_guide!("Shifts", "/guide/bits-and-int#shifts"),
                    link_ref!(
                        "Binary Operators",
                        "/language-reference/logic-types/bits#binary-operators",
                    ),
                ],
            },
            Self::Range => HoverDoc {
                key: "..",
                category: "Range Operator",
                signature: "start..end -> Range",
                excerpt: "Half-open compile-time `Range` covering `start <= i < end` for `for` generate loops (empty if `start >= end`).",
                links: &[
                    link_guide!(
                        "Generate Loops (for)",
                        "/guide/parameterization#generate-loops-for",
                    ),
                    link_ref!("Range Type", "/language-reference/type-system#range"),
                ],
            },
            Self::RangeInclusive => HoverDoc {
                key: "..=",
                category: "Range Operator",
                signature: "start..=end -> Range",
                excerpt: "Inclusive compile-time `Range` covering `start <= i <= end` for `for` generate loops.",
                links: &[
                    link_guide!(
                        "Generate Loops (for)",
                        "/guide/parameterization#generate-loops-for",
                    ),
                    link_ref!("Range Type", "/language-reference/type-system#range"),
                ],
            },
            Self::SizedHash => HoverDoc {
                key: "#",
                category: "Literal Width",
                signature: "value#width -> Int(width) (Constant)",
                excerpt: "Creates an explicit-width integer constant (for example `0#16` or `1#w`). Neo proves at compile time that `value` fits in `width` bits.",
                links: &[
                    link_guide!(
                        "Sized Integer Constants",
                        "/guide/bits-and-int#sized-integer-constants-value-width-and-hex-literals",
                    ),
                    link_ref!(
                        "Int Constants",
                        "/language-reference/logic-types/int#constructor-constants",
                    ),
                ],
            },
        }
    }
}

/// Returns every canonical [`HoverDoc`] entry in deterministic order.
pub fn all_hover_docs() -> Vec<HoverDoc> {
    let mut docs = Vec::new();
    for &kw in Keyword::ALL {
        docs.push(keyword_doc(kw));
    }
    for &op in Operation::ALL {
        docs.push(operation_doc(op));
    }
    for &ann in AnnotationDoc::ALL {
        docs.push(ann.doc());
    }
    for &ty in BuiltinTypeDoc::ALL {
        docs.push(ty.doc());
    }
    for &f in BuiltinFnDoc::ALL {
        docs.push(f.doc());
    }
    for &ck in ContextKeywordDoc::ALL {
        docs.push(ck.doc());
    }
    for &dot in DotBuiltinDoc::ALL {
        docs.push(dot.doc());
    }
    for &op in OperatorDoc::ALL {
        docs.push(op.doc());
    }
    docs
}

/// Looks up a [`HoverDoc`] by its stable catalog key (e.g., `"module"`, `"@top"`, `".slt"`, `"##"`).
pub fn lookup_hover_doc(key: &str) -> Option<HoverDoc> {
    if let Some(kw) = Keyword::from_ident(key) {
        return Some(keyword_doc(kw));
    }
    if !key.starts_with("..")
        && let Some(method_name) = key.strip_prefix('.')
    {
        for &op in Operation::ALL {
            if op.signature().0 == method_name {
                return Some(operation_doc(op));
            }
        }
        for &dot in DotBuiltinDoc::ALL {
            let doc = dot.doc();
            if doc.key == key {
                return Some(doc);
            }
        }
        return None;
    }
    for &ann in AnnotationDoc::ALL {
        let doc = ann.doc();
        if doc.key == key {
            return Some(doc);
        }
    }
    for &ty in BuiltinTypeDoc::ALL {
        let doc = ty.doc();
        if doc.key == key {
            return Some(doc);
        }
    }
    for &f in BuiltinFnDoc::ALL {
        let doc = f.doc();
        if doc.key == key {
            return Some(doc);
        }
    }
    for &ck in ContextKeywordDoc::ALL {
        let doc = ck.doc();
        if doc.key == key {
            return Some(doc);
        }
    }
    for &op in OperatorDoc::ALL {
        let doc = op.doc();
        if doc.key == key {
            return Some(doc);
        }
    }
    None
}

fn is_dot_property(name: &str) -> bool {
    matches!(name, "clock" | "width" | "hasReset")
}

fn is_dot_method(name: &str) -> bool {
    matches!(
        name,
        "divide"
            | "on"
            | "gate"
            | "withResetFrom"
            | "castTo"
            | "asInt"
            | "zextend"
            | "sextend"
            | "repeat"
            | "slt"
            | "slte"
            | "sgt"
            | "sgte"
            | "select"
            | "write"
            | "map"
            | "toBits"
            | "toInt"
    ) || Operation::ALL
        .iter()
        .any(|op| op.signature().0 == name)
}

fn is_call_only_builtin(name: &str) -> bool {
    matches!(
        name,
        "clog2" | "connect" | "memory" | "external" | "assert" | "assume" | "cover"
    )
}

fn is_bare_builtin_ident(name: &str) -> bool {
    matches!(
        name,
        "Reg"
            | "Synchronize"
            | "UnsafeCross"
            | "GraySync"
            | "HandshakeSync"
            | "AsyncFifo"
            | "Bits"
            | "Int"
            | "Array"
            | "Tuple"
            | "Option"
            | "Valid"
            | "Invalid"
            | "Decoupled"
            | "UInt"
            | "Bool"
            | "LogicType"
            | "Timing"
            | "Dynamic"
            | "Clock"
            | "Range"
    )
}

/// Scans `src` with Neo's real lexer and returns non-overlapping documentation spans
/// for keywords, annotations, built-in types/functions/methods, and Neo operators.
pub fn scan_syntax_hovers(file_id: FileId, src: &str) -> Vec<SyntaxHoverSpan> {
    let tokens = lex(file_id, src).tokens;
    let mut out = Vec::new();
    let mut i = 0;

    while i < tokens.len() {
        let tok = &tokens[i];
        match &tok.kind {
            TokenKind::Eof => break,
            TokenKind::Keyword(kw) => {
                out.push(SyntaxHoverSpan {
                    span: tok.span,
                    doc_key: keyword_doc(*kw).key,
                });
            }
            TokenKind::Symbol(Symbol::At) => {
                if let Some(next) = tokens.get(i + 1)
                    && next.span.start == tok.span.end
                    && let TokenKind::Ident(name) = &next.kind
                {
                    let doc_key = match name.as_str() {
                        "top" => Some("@top"),
                        "reset" => Some("@reset"),
                        _ => None,
                    };
                    if let Some(key) = doc_key {
                        out.push(SyntaxHoverSpan {
                            span: Span::new(file_id, tok.span.start, next.span.end),
                            doc_key: key,
                        });
                        i += 2;
                        continue;
                    }
                }
            }
            TokenKind::Operator(op) => {
                let doc_key = match op {
                    Operator::Cat => Some("##"),
                    Operator::Sar => Some(">>>"),
                    Operator::Range => Some(".."),
                    Operator::RangeInclusive => Some("..="),
                    _ => None,
                };
                if let Some(key) = doc_key {
                    out.push(SyntaxHoverSpan {
                        span: tok.span,
                        doc_key: key,
                    });
                }
            }
            TokenKind::Symbol(Symbol::Hash) => {
                let prev_is_num = i > 0
                    && matches!(tokens[i - 1].kind, TokenKind::Number(_))
                    && tokens[i - 1].span.end == tok.span.start;
                let next_is_width = tokens.get(i + 1).is_some_and(|next| {
                    tok.span.end == next.span.start
                        && matches!(next.kind, TokenKind::Number(_) | TokenKind::Ident(_))
                });
                if prev_is_num && next_is_width {
                    out.push(SyntaxHoverSpan {
                        span: tok.span,
                        doc_key: "#",
                    });
                }
            }
            TokenKind::Ident(name) => {
                let after_dot = i > 0
                    && matches!(tokens[i - 1].kind, TokenKind::Symbol(Symbol::Dot));
                let next_is_lparen = tokens
                    .get(i + 1)
                    .is_some_and(|next| matches!(next.kind, TokenKind::Symbol(Symbol::LParen)));

                let doc_key = if after_dot {
                    match name.as_str() {
                        "Valid" => Some("Valid"),
                        "Invalid" => Some("Invalid"),
                        s if is_dot_property(s) => lookup_hover_doc(&format!(".{s}")).map(|d| d.key),
                        s if next_is_lparen && is_dot_method(s) => {
                            lookup_hover_doc(&format!(".{s}")).map(|d| d.key)
                        }
                        _ => None,
                    }
                } else {
                    match name.as_str() {
                        "sync" | "async" => {
                            let after_reset_colon = i >= 2
                                && matches!(tokens[i - 1].kind, TokenKind::Symbol(Symbol::Colon))
                                && matches!(&tokens[i - 2].kind, TokenKind::Ident(id) if id == "reset");
                            if after_reset_colon {
                                Some(if name == "sync" { "sync" } else { "async" })
                            } else {
                                None
                            }
                        }
                        "noreset" => Some("noreset"),
                        s if is_call_only_builtin(s) => {
                            if next_is_lparen {
                                lookup_hover_doc(s).map(|d| d.key)
                            } else {
                                None
                            }
                        }
                        s if is_bare_builtin_ident(s) => lookup_hover_doc(s).map(|d| d.key),
                        _ => None,
                    }
                };

                if let Some(key) = doc_key {
                    out.push(SyntaxHoverSpan {
                        span: tok.span,
                        doc_key: key,
                    });
                }
            }
            TokenKind::Number(_)
            | TokenKind::String(_)
            | TokenKind::Symbol(_)
            | TokenKind::Invalid(_) => {}
        }

        i += 1;
    }

    out
}

/// Looks up the syntax-level documentation hover at UTF-8 byte `offset` in `src`.
pub fn syntax_hover_at(file_id: FileId, src: &str, offset: usize) -> Option<(Span, HoverDoc)> {
    let spans = scan_syntax_hovers(file_id, src);
    let hit = spans
        .into_iter()
        .filter(|item| item.span.start <= offset && offset <= item.span.end)
        .min_by_key(|item| (usize::from(offset == item.span.end), item.span.len()))?;
    let doc = lookup_hover_doc(hit.doc_key)?;
    Some((hit.span, doc))
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    #[test]
    fn catalog_covers_all_keywords_and_operations_without_duplicates() {
        let docs = all_hover_docs();
        let mut seen = HashSet::new();

        for doc in &docs {
            assert!(
                seen.insert(doc.key),
                "duplicate hover doc key `{}`",
                doc.key
            );
            assert!(!doc.category.is_empty(), "empty category for {}", doc.key);
            assert!(!doc.signature.is_empty(), "empty signature for {}", doc.key);
            assert!(!doc.excerpt.is_empty(), "empty excerpt for {}", doc.key);
            assert!(
                !doc.excerpt.contains('\u{2014}') && !doc.signature.contains('\u{2014}'),
                "em-dash found in doc entry `{}`",
                doc.key
            );
            assert!(!doc.links.is_empty(), "no links for {}", doc.key);
            for link in doc.links {
                assert!(
                    link.href.starts_with('/'),
                    "relative href missing leading `/` on {}: {}",
                    doc.key,
                    link.href
                );
                assert!(
                    matches!(link.kind, "Guide" | "Reference"),
                    "unexpected link kind on {}: {}",
                    doc.key,
                    link.kind
                );
            }
            assert_eq!(lookup_hover_doc(doc.key), Some(*doc));
        }

        for &kw in Keyword::ALL {
            let doc = keyword_doc(kw);
            assert_eq!(doc.key, kw.as_str());
            assert!(seen.contains(doc.key));
        }

        for &op in Operation::ALL {
            let doc = operation_doc(op);
            let expected_key = format!(".{}", op.signature().0);
            assert_eq!(doc.key, expected_key);
            assert_eq!(doc.signature, op.signature().2);
            assert!(seen.contains(doc.key));
        }
    }

    fn scan_keys(src: &str) -> Vec<&'static str> {
        scan_syntax_hovers(FileId(0), src)
            .into_iter()
            .map(|s| s.doc_key)
            .collect()
    }

    #[test]
    fn scan_syntax_hovers_respects_context_and_ignores_comments_and_strings() {
        assert_eq!(scan_keys("// module reg Timing"), Vec::<&str>::new());
        assert_eq!(scan_keys("let s = \"module reg 0101\";"), vec!["let"]);
        assert_eq!(scan_keys("seq t.clock {"), vec!["seq", ".clock"]);
        assert_eq!(scan_keys("let clock = 1;"), vec!["let"]);
        assert_eq!(scan_keys("let w = T.width;"), vec!["let", ".width"]);
        assert_eq!(scan_keys("let width = 8;"), vec!["let"]);
        assert_eq!(scan_keys("a.slt(b)"), vec![".slt"]);
        assert_eq!(scan_keys("arr.write(i, v);"), vec![".write"]);
        assert_eq!(scan_keys("input write(t);"), vec!["input"]);
        assert_eq!(scan_keys("let x = clog2(n);"), vec!["let", "clog2"]);
        assert_eq!(scan_keys("let x = clog2;"), vec!["let"]);
        assert_eq!(scan_keys("memory(clk, depth, true);"), vec!["memory"]);
        assert_eq!(scan_keys("let memory = 1;"), vec!["let"]);
        assert_eq!(scan_keys("assert(ok, \"msg\");"), vec!["assert"]);
        assert_eq!(scan_keys("let assert = 1;"), vec!["let"]);
        assert_eq!(scan_keys("count = count + 1#16;"), vec!["#"]);
        assert_eq!(scan_keys("let z = 0xFF#8;"), vec!["let", "#"]);
        assert_eq!(
            scan_keys("#[drives](input x(t): Bits(1))"),
            vec!["input", "Bits"]
        );
        assert_eq!(scan_keys("let y = f#(x);"), vec!["let"]);
        assert_eq!(
            scan_keys("module Top(clk: Clock(reset: sync)) {"),
            vec!["module", "Clock", "sync"]
        );
        assert_eq!(scan_keys("let sync = 0;"), vec!["let"]);
        assert_eq!(scan_keys("for i in 0..n {"), vec!["for", ".."]);
        assert_eq!(scan_keys("@top module M() {}"), vec!["@top", "module"]);
        assert_eq!(
            scan_keys("let s = Synchronize(x, clk_b); let c = clk_b.withResetFrom(clk_a);"),
            vec!["let", "Synchronize", "let", ".withResetFrom"]
        );
        assert_eq!(
            scan_keys("let slow = fast.divide(2, phase: 1); let ts = t.on(slow);"),
            vec!["let", ".divide", "let", ".on"]
        );
        assert_eq!(
            scan_keys(
                "let u = UnsafeCross(v, clk_b); let g = GraySync(cnt, clk_b); mod hs = HandshakeSync(Int(8), clk_a, clk_b); mod ff = AsyncFifo(Int(8), 4, clk_a, clk_b);"
            ),
            vec![
                "let",
                "UnsafeCross",
                "let",
                "GraySync",
                "mod",
                "HandshakeSync",
                "Int",
                "mod",
                "AsyncFifo",
                "Int",
            ]
        );
    }

    #[test]
    fn syntax_hover_at_resolves_keywords_and_annotations() {
        let src = "@top module M(clk: Clock(reset: async)) {}";
        let (ann_span, ann_doc) = syntax_hover_at(FileId(0), src, 2).expect("@top hover");
        assert_eq!(&src[ann_span.start..ann_span.end], "@top");
        assert_eq!(ann_doc.key, "@top");

        let mod_off = src.find("module").unwrap() + 1;
        let (mod_span, mod_doc) = syntax_hover_at(FileId(0), src, mod_off).expect("module hover");
        assert_eq!(&src[mod_span.start..mod_span.end], "module");
        assert_eq!(mod_doc.key, "module");
    }
}
