use std::collections::HashMap;

use neo_diag::Span;

use crate::assign::AssignTracker;
use crate::checker::{DotTargetInfo, HoverInfo, InlayHintInfo, SymbolRef};
use crate::module::{CombReadStack, ModuleCombEdge, ModuleSink};
use crate::timing::{ClockDomain, TimingVal};
use crate::types::{AssignPath, AssignRoot, CtrlRead, DeclId, LogicFnCaptureState, RegisterInfo};

/// Fresh symbolic/signal/clock ID allocator and display-name registry.
#[derive(Default)]
pub(crate) struct IdGen {
    next_trigger: u32,
    next_generic: u32,
    next_signal_id: u32,
    next_inst_id: u32,
    next_clock_id: u32,
    pub(crate) trigger_names: HashMap<u32, String>,
    pub(crate) generic_names: HashMap<u32, String>,
}

impl IdGen {
    pub(crate) fn fresh_trigger(&mut self) -> u32 {
        let id = self.next_trigger;
        self.next_trigger += 1;
        id
    }

    pub(crate) fn fresh_generic(&mut self) -> u32 {
        let id = self.next_generic;
        self.next_generic += 1;
        id
    }

    pub(crate) fn fresh_signal_id(&mut self) -> u32 {
        let id = self.next_signal_id;
        self.next_signal_id += 1;
        id
    }

    pub(crate) fn peek_next_signal_id(&self) -> u32 {
        self.next_signal_id
    }

    pub(crate) fn fresh_inst_id(&mut self) -> u32 {
        let id = self.next_inst_id;
        self.next_inst_id += 1;
        id
    }

    pub(crate) fn fresh_clock_id(&mut self) -> u32 {
        let id = self.next_clock_id;
        self.next_clock_id += 1;
        id
    }
}

/// Collects IDE metadata (`references`, `hovers`, `dot_targets`, `inlay_hints`)
/// when enabled and not currently suppressed during callee instantiation.
pub(crate) struct IdeCollector {
    pub(crate) references: Vec<SymbolRef>,
    pub(crate) hovers: Vec<HoverInfo>,
    pub(crate) dot_targets: Vec<DotTargetInfo>,
    pub(crate) inlay_hints: Vec<InlayHintInfo>,
    pub(crate) suppressed: bool,
}

impl IdeCollector {
    pub(crate) fn new(collect_ide_info: bool) -> Self {
        Self {
            references: Vec::new(),
            hovers: Vec::new(),
            dot_targets: Vec::new(),
            inlay_hints: Vec::new(),
            suppressed: !collect_ide_info,
        }
    }

    pub(crate) fn is_suppressed(&self) -> bool {
        self.suppressed
    }

    pub(crate) fn record_ref(&mut self, use_span: Span, def_span: Span) {
        if self.suppressed {
            return;
        }
        self.references.push(SymbolRef { use_span, def_span });
    }

    pub(crate) fn record_hover(
        &mut self,
        span: Span,
        title: impl Into<String>,
        detail: impl Into<String>,
    ) {
        let title = title.into();
        let doc_key = infer_doc_key_from_title(&title);
        self.record_hover_with_doc(span, title, detail, doc_key);
    }

    pub(crate) fn record_hover_with_doc(
        &mut self,
        span: Span,
        title: impl Into<String>,
        detail: impl Into<String>,
        doc_key: Option<&'static str>,
    ) {
        if self.suppressed || span.is_empty() {
            return;
        }
        self.hovers.push(HoverInfo {
            span,
            title: title.into(),
            detail: detail.into(),
            doc_key,
        });
    }
}

fn infer_doc_key_from_title(title: &str) -> Option<&'static str> {
    if title.starts_with("output reg ") || title.starts_with("reg ") {
        return Some("reg");
    }
    for (prefix, key) in [
        ("logic ", "logic"),
        ("input ", "input"),
        ("output ", "output"),
        ("provides ", "provides"),
        ("consumes ", "consumes"),
        ("mod ", "mod"),
        ("module ", "module"),
        ("enum ", "enum"),
        ("struct ", "struct"),
        ("union ", "union"),
        ("interface ", "interface"),
        ("let ", "let"),
        ("get ", "get"),
    ] {
        if title.starts_with(prefix) {
            return Some(key);
        }
    }
    for (suffix, key) in [
        (": Clock", "Clock"),
        (": Timing", "Timing"),
        (": UInt", "UInt"),
        (": Bool", "Bool"),
        (": LogicType", "LogicType"),
        (": Range", "Range"),
    ] {
        if title.ends_with(suffix) {
            return Some(key);
        }
    }
    if title.starts_with("Option.Valid(") || (title.starts_with("Option(") && title.contains(".Valid(")) {
        return Some("Valid");
    }
    if title.starts_with("Option(") && title.ends_with(".Invalid") {
        return Some("Invalid");
    }
    None
}

/// Active state scoped to checking a single `module` declaration.
#[derive(Default)]
pub(crate) struct ModuleCheckCtx {
    pub(crate) current_module: Option<DeclId>,
    pub(crate) assigns: Option<AssignTracker>,
    pub(crate) sinks: Vec<ModuleSink>,
    pub(crate) sink_types: HashMap<AssignRoot, crate::types::LogicTy>,
    pub(crate) local_types: HashMap<AssignRoot, crate::types::LogicTy>,
    pub(crate) seq_locals: std::collections::HashSet<AssignRoot>,
    /// Roots declared in the current module or inner scoped blocks (`for`, `if`), drained at
    /// scope exit to remove block-local targets from `AssignTracker`.
    pub(crate) local_roots: Vec<AssignRoot>,
    pub(crate) comb_edges: Vec<ModuleCombEdge>,
    /// Enclosing `for` loop variables at the declaration point of loop-local roots (signals,
    /// registers, submodule ports/interfaces), so cycle analysis knows distinct iterations own
    /// distinct hardware instances/wires.
    pub(crate) root_loop_vars: HashMap<AssignRoot, Vec<neo_z3::IntExpr>>,
    pub(crate) ctrl: CtrlState,
    /// Gated clocks created in this module, keyed by source clock id, reset source, and enable
    /// signal (name and declaration), so `c.gate(en)` written twice is the same clock while
    /// `c.gate(en)` and `c.withResetFrom(other).gate(en)` do not collide.
    #[allow(clippy::type_complexity)]
    pub(crate) gated_clocks: Vec<((u32, Option<u32>, String, Option<Span>), ClockDomain)>,
    /// Divided aligned clocks created in this module, so identical `(root_id, reset_source, k, p)`
    /// reuse one clock id and Z3 expression.
    pub(crate) divided_clocks: Vec<ClockDomain>,
    /// Divided gated clocks created by dividing an already-gated clock, keyed by
    /// `(source_id, reset_source, k, p)`.
    #[allow(clippy::type_complexity)]
    pub(crate) gated_divided_clocks:
        Vec<((u32, Option<u32>, neo_z3::IntExpr, neo_z3::IntExpr), ClockDomain)>,
    /// Symbolic positive clock periods keyed by clock `id` to detect cyclic division constraints
    /// in `where` clauses (e.g. `a == b.divide(2), b == a.divide(2)`).
    pub(crate) clock_scales: HashMap<u32, (neo_z3::IntExpr, neo_z3::IntExpr)>,
    /// Reset-synchronized clocks created in this module, keyed by
    /// `(target_id, source_id, source_reset_source)`, so `c.withResetFrom(other)` written twice is
    /// the same clock.
    #[allow(clippy::type_complexity)]
    pub(crate) reset_synced_clocks: Vec<((u32, u32, Option<u32>), ClockDomain)>,
}

impl ModuleCheckCtx {
    pub(crate) fn push_sink(&mut self, sink: ModuleSink) {
        self.sink_types.insert(sink.root.clone(), sink.ty.clone());
        self.sinks.push(sink);
    }

    pub(crate) fn drain_sinks_from(&mut self, start: usize) -> Vec<ModuleSink> {
        let drained = self.sinks.split_off(start);
        for sink in &drained {
            self.sink_types.remove(&sink.root);
        }
        drained
    }

    pub(crate) fn clear_sinks(&mut self) {
        self.sinks.clear();
        self.sink_types.clear();
    }
}

/// What a control decision reads (§6.4): the tag of a matched union, or a whole value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DecisionKind {
    If,
    Ternary,
    Address,
    Case,
    Match,
    ClockGate,
}

impl DecisionKind {
    pub(crate) fn describe(self) -> &'static str {
        match self {
            Self::If => "the `if` condition",
            Self::Address => "the dynamic address",
            Self::Ternary => "the `?:` condition",
            Self::Case => "the `case`",
            Self::Match => "the `match`",
            Self::ClockGate => "the clock gate",
        }
    }
}

/// Registers, data flow, and control decisions of the module being checked, for the reset
/// rules (§6.4 of the clocks spec).
#[derive(Default)]
pub(crate) struct CtrlState {
    /// Registers keyed by their root signal id (including anonymous `Reg(...)` registers).
    pub(crate) registers: HashMap<u32, RegisterInfo>,
    /// `dst` takes its value from `reads` (each paired with whether the read was inside a union
    /// payload constructor).
    pub(crate) edges: Vec<(AssignPath, Vec<(CtrlRead, bool)>)>,
    /// Reads made by control decisions, with the decision's kind and span.
    pub(crate) decisions: Vec<(Vec<CtrlRead>, DecisionKind, Span)>,
    /// Active read collectors: `(payload depth when opened, reads with "inside a payload")`.
    pub(crate) sinks: Vec<(u32, Vec<(CtrlRead, bool)>)>,
    /// How many union-variant payload constructors are being evaluated.
    pub(crate) payload_depth: u32,
    /// Root signal ids of the module's output ports.
    pub(crate) outputs: std::collections::HashSet<u32>,
}

/// Active evaluation state scoped to a `comb`/`seq` block or `logic fn` body.
#[derive(Default)]
pub(crate) struct LogicBlockCtx {
    pub(crate) in_logic_block: bool,
    pub(crate) in_assign_lhs: bool,
    pub(crate) in_projection_base: bool,
    pub(crate) active_seq_clock: Option<ClockDomain>,
    pub(crate) active_comb_reads: Option<CombReadStack>,
    pub(crate) active_guard_timings: Vec<(TimingVal, Span)>,
    pub(crate) active_guard_reads: Vec<Vec<AssignPath>>,
    pub(crate) comb_read_sink: Option<Vec<AssignPath>>,
    pub(crate) active_logic_fn_capture: Option<LogicFnCaptureState>,
}

impl LogicBlockCtx {
    pub(crate) fn for_comb() -> Self {
        Self {
            in_logic_block: true,
            active_comb_reads: Some(CombReadStack::new()),
            ..Self::default()
        }
    }

    pub(crate) fn for_seq(clock: Option<ClockDomain>) -> Self {
        Self {
            in_logic_block: true,
            active_seq_clock: clock,
            ..Self::default()
        }
    }

    pub(crate) fn for_logic_fn(min_local_sid: u32) -> Self {
        Self {
            in_logic_block: true,
            active_comb_reads: Some(CombReadStack::new()),
            active_logic_fn_capture: Some(LogicFnCaptureState {
                min_local_sid,
                assigns: Vec::new(),
                reads: Vec::new(),
            }),
            ..Self::default()
        }
    }
}
