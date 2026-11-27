use std::collections::HashMap;

use neo_diag::Span;

use crate::assign::AssignTracker;
use crate::checker::{DotTargetInfo, HoverInfo, InlayHintInfo, SymbolRef};
use crate::module::{CombReadState, ModuleCombEdge, ModuleSink};
use crate::timing::{ClockDomain, TimingVal};
use crate::types::{AssignPath, DeclId, LogicFnCaptureState};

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
    pub(crate) clock_names: HashMap<u32, String>,
    pub(crate) derived_clock_ids: HashMap<String, u32>,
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

    pub(crate) fn fresh_clock_id(&mut self, name: impl Into<String>) -> u32 {
        let id = self.next_clock_id;
        self.next_clock_id += 1;
        self.clock_names.insert(id, name.into());
        id
    }

    pub(crate) fn clock_domain_for_id(&self, id: u32) -> ClockDomain {
        let name = self
            .clock_names
            .get(&id)
            .cloned()
            .unwrap_or_else(|| format!("clk#{id}"));
        ClockDomain::Signal { id, name }
    }

    pub(crate) fn derived_clock_id_for_path(&mut self, path: &AssignPath) -> u32 {
        let key = format!("{path:?}");
        if let Some(&cid) = self.derived_clock_ids.get(&key) {
            return cid;
        }
        let cid = self.fresh_clock_id(path.display_name());
        self.derived_clock_ids.insert(key, cid);
        cid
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
        if self.suppressed || span.is_empty() {
            return;
        }
        self.hovers.push(HoverInfo {
            span,
            title: title.into(),
            detail: detail.into(),
        });
    }
}

/// Active state scoped to checking a single `module` declaration.
#[derive(Default)]
pub(crate) struct ModuleCheckCtx {
    pub(crate) current_module: Option<DeclId>,
    pub(crate) assigns: Option<AssignTracker>,
    pub(crate) sinks: Vec<ModuleSink>,
    pub(crate) comb_edges: Vec<ModuleCombEdge>,
}

/// Active evaluation state scoped to a `comb`/`seq` block or `logic fn` body.
#[derive(Default)]
pub(crate) struct LogicBlockCtx {
    pub(crate) in_logic_block: bool,
    pub(crate) in_assign_lhs: bool,
    pub(crate) in_projection_base: bool,
    pub(crate) active_seq_clock: Option<ClockDomain>,
    pub(crate) active_comb_reads: Option<CombReadState>,
    pub(crate) active_guard_timings: Vec<(TimingVal, Span)>,
    pub(crate) active_guard_reads: Vec<Vec<AssignPath>>,
    pub(crate) comb_read_sink: Option<Vec<AssignPath>>,
    pub(crate) active_logic_fn_capture: Option<LogicFnCaptureState>,
}

impl LogicBlockCtx {
    pub(crate) fn for_comb() -> Self {
        Self {
            in_logic_block: true,
            active_comb_reads: Some(CombReadState::default()),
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
            active_comb_reads: Some(CombReadState::default()),
            active_logic_fn_capture: Some(LogicFnCaptureState {
                min_local_sid,
                assigns: Vec::new(),
                reads: Vec::new(),
            }),
            ..Self::default()
        }
    }
}
