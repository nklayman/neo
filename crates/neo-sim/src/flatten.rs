//! Hierarchy flattening and global timing/clock-domain resolution for `neo-sim`.

use std::collections::{BTreeMap, HashMap, HashSet};

use neo_ir::{
    BinaryOp, BitConst, CaseItem, ClockEdge, Expr, HwType, Implementation, IrAssign, IrCombBlock,
    IrDesign, IrLoc, IrModule, IrReset, IrResetKind, IrTiming, LValue, ModuleId, PortDir,
    PropertyKind, SignalId, SignalKind, Stmt, UnaryOp, module_port_names, sanitize_ident,
};

use crate::SimError;
use crate::analysis::collect_stmt_sig_io;

/// Global identifier for a signal in a [`FlatDesign`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct FlatSigId(pub u32);

/// Global identifier for a top-level root clock domain in a [`FlatDesign`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ClockId(pub u32);

/// Resolved whole-design timing of a flat signal.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum FlatTiming {
    Constant,
    SingleCycle {
        trigger: u32,
        offset: i64,
        clock: ClockId,
    },
    Dynamic {
        clock: ClockId,
    },
}

impl FlatTiming {
    pub fn clock(&self) -> Option<ClockId> {
        match self {
            FlatTiming::Constant => None,
            FlatTiming::SingleCycle { clock, .. } | FlatTiming::Dynamic { clock } => Some(*clock),
        }
    }

    pub fn join(&self, other: &Self) -> Self {
        match (self, other) {
            (FlatTiming::Constant, x) | (x, FlatTiming::Constant) => x.clone(),
            (FlatTiming::Dynamic { clock }, _) | (_, FlatTiming::Dynamic { clock }) => {
                FlatTiming::Dynamic { clock: *clock }
            }
            (
                FlatTiming::SingleCycle {
                    trigger: t1,
                    offset: o1,
                    clock: c1,
                },
                FlatTiming::SingleCycle {
                    trigger: t2,
                    offset: o2,
                    clock: c2,
                },
            ) => {
                if t1 == t2 && o1 == o2 && c1 == c2 {
                    FlatTiming::SingleCycle {
                        trigger: *t1,
                        offset: *o1,
                        clock: *c1,
                    }
                } else {
                    FlatTiming::Dynamic { clock: *c1 }
                }
            }
        }
    }
}

/// Top-level root clock domain descriptor.
#[derive(Debug, Clone)]
pub struct FlatClock {
    pub id: ClockId,
    /// Sanitized C++ identifier for the clock port (e.g. `t_clk`, `clk_a`).
    pub name: String,
    /// Flat signal ID of the top-level clock input port.
    pub signal: FlatSigId,
    /// Optional top-level reset input port signal (raw external pin, may be active-low).
    pub reset_port_signal: Option<FlatSigId>,
    /// Optional external reset port name.
    pub reset_port_name: Option<String>,
    /// Internal active-high reset signal used by `seq_blocks`.
    pub reset_active_high_signal: Option<FlatSigId>,
    /// Reset kind (`Sync` or `Async`).
    pub reset_kind: Option<IrResetKind>,
    /// Whether the external reset port is active-low (`_rst_n`).
    pub reset_active_low: bool,
}

/// A top-level port on the flattened `@top` module.
#[derive(Debug, Clone)]
pub struct FlatPort {
    pub signal: FlatSigId,
    pub name: String,
    pub dir: PortDir,
    pub width: u32,
    pub is_clock: bool,
    pub is_reset: bool,
}

/// A signal in the flattened design.
#[derive(Debug, Clone)]
pub struct FlatSignal {
    pub id: FlatSigId,
    /// Unique sanitized flat identifier for C++ codegen (e.g. `alu__s1_result`).
    pub name: String,
    /// Exact unmangled hierarchical path from the top scope to the declaring scope and signal
    /// name (e.g. `["req"]`, `["alu", "s1_result"]`, `["core", "alu", "_reg_0"]`).
    pub path: Vec<String>,
    pub kind: SignalKind,
    pub width: u32,
    pub hw_type: HwType,
    pub timing: Option<FlatTiming>,
}

/// A signal reference within a [`FlatScope`] (either a local signal or an aliased module port).
#[derive(Debug, Clone)]
pub struct FlatScopeSignal {
    /// Exact unmangled declared name in this module (e.g. `req`, `s1_result`, `_reg_0`).
    pub name: String,
    /// Role of this signal in this module (`PortInput`, `PortOutput`, `Reg`, or `Wire`).
    pub kind: SignalKind,
    /// Underlying flattened signal ID holding the simulated value.
    pub signal: FlatSigId,
}

/// Hierarchical module instance node preserved during flattening.
#[derive(Debug, Clone)]
pub struct FlatScope {
    /// Instance name in parent module (or `top_name` for the root scope).
    pub name: String,
    /// Elaborated/monomorphized module name (`IrModule::name`).
    pub module: String,
    /// Original `.neo` source module name (`IrModule::source_name`).
    pub source_module: String,
    /// Optional source declaration location from `IrDesign::module_locs`.
    pub loc: Option<IrLoc>,
    /// Ports and local signals declared in this module instance, in declaration order.
    pub signals: Vec<FlatScopeSignal>,
    /// Child module instances instantiated by this module, in declaration order.
    pub children: Vec<FlatScope>,
}

/// Flattened sequential block (already mapped to a root [`ClockId`]).
#[derive(Debug, Clone)]
pub struct FlatSeqBlock {
    pub clock: ClockId,
    pub edge: ClockEdge,
    pub reset: Option<FlatReset>,
    pub stmts: Vec<Stmt>,
}

#[derive(Debug, Clone)]
pub struct FlatReset {
    pub signal: FlatSigId,
    pub kind: IrResetKind,
    pub stmts: Vec<Stmt>,
}

/// An independently stored RAM instance. Port zero occupies the low bits.
#[derive(Debug, Clone)]
pub struct FlatMemory {
    pub clock: ClockId,
    pub depth: u32,
    pub width: u32,
    pub reads: u32,
    pub writes: u32,
    pub synchronous: bool,
    pub initial: Option<BitConst>,
    pub raddr: FlatSigId,
    pub rdata: FlatSigId,
    pub waddr: FlatSigId,
    pub wdata: FlatSigId,
    pub wmask: FlatSigId,
    /// On a gated clock, the 1-bit enable of writes (and synchronous reads when single-clock).
    pub enable: Option<FlatSigId>,
    /// Clock domain driving synchronous reads (`clock` for single-clock memories).
    pub read_clock: ClockId,
    /// On a gated `read_clock`, the 1-bit enable of synchronous reads.
    pub read_enable: Option<FlatSigId>,
}

impl FlatMemory {
    pub fn address_width(&self) -> u32 {
        u32::BITS - self.depth.saturating_sub(1).leading_zeros()
    }

    pub fn is_dual_clock(&self) -> bool {
        self.read_clock != self.clock || self.read_enable != self.enable
    }

    pub fn active_on_clock(&self, clk: ClockId) -> bool {
        self.clock == clk || (self.synchronous && self.read_clock == clk)
    }
}

#[derive(Debug, Clone)]
pub struct FlatAssertion {
    pub clock: ClockId,
    pub predicate: FlatSigId,
    pub reset_signal: Option<FlatSigId>,
    pub disabled_on_reset: bool,
    pub message: String,
}

/// Whole-design flattened IR ready for timing/pipeline analysis and simulator codegen.
#[derive(Debug, Clone)]
pub struct FlatDesign {
    pub top_name: String,
    pub hierarchy: FlatScope,
    pub clocks: Vec<FlatClock>,
    pub ports: Vec<FlatPort>,
    pub signals: Vec<FlatSignal>,
    pub assigns: Vec<IrAssign>,
    pub comb_blocks: Vec<IrCombBlock>,
    pub seq_blocks: Vec<FlatSeqBlock>,
    pub memories: Vec<FlatMemory>,
    pub assertions: Vec<FlatAssertion>,
}

impl FlatDesign {
    pub fn signal(&self, id: FlatSigId) -> &FlatSignal {
        &self.signals[id.0 as usize]
    }
}

/// Flattens the primary `@top` module of `design` into a [`FlatDesign`].
pub fn flatten_design(design: &IrDesign) -> Result<FlatDesign, SimError> {
    let top_id = design
        .top_modules
        .first()
        .copied()
        .or_else(|| design.modules.iter().find(|m| m.is_top).map(|m| m.id))
        .ok_or_else(|| SimError::new("design has no `@top` module"))?;

    let mut flattener = Flattener::new(design);
    flattener.flatten_top(top_id)
}

struct Flattener<'a> {
    design: &'a IrDesign,
    module_map: HashMap<ModuleId, &'a IrModule>,
    signals: Vec<FlatSignal>,
    used_names: HashSet<String>,
    clocks: Vec<FlatClock>,
    clock_by_signal: HashMap<FlatSigId, ClockId>,
    ports: Vec<FlatPort>,
    assigns: Vec<IrAssign>,
    comb_blocks: Vec<IrCombBlock>,
    seq_blocks: Vec<FlatSeqBlock>,
    memories: Vec<FlatMemory>,
    assertions: Vec<FlatAssertion>,
    next_global_trigger: u32,
}

impl<'a> Flattener<'a> {
    fn new(design: &'a IrDesign) -> Self {
        let module_map = design.modules.iter().map(|m| (m.id, m)).collect();
        Self {
            design,
            module_map,
            signals: Vec::new(),
            used_names: HashSet::new(),
            clocks: Vec::new(),
            clock_by_signal: HashMap::new(),
            ports: Vec::new(),
            assigns: Vec::new(),
            comb_blocks: Vec::new(),
            seq_blocks: Vec::new(),
            memories: Vec::new(),
            assertions: Vec::new(),
            next_global_trigger: 0,
        }
    }

    fn alloc_trigger(&mut self) -> u32 {
        let id = self.next_global_trigger;
        self.next_global_trigger += 1;
        id
    }

    fn alloc_name(&mut self, base: &str) -> String {
        let clean = sanitize_ident(base);
        if self.used_names.insert(clean.clone()) {
            return clean;
        }
        let mut idx = 1u32;
        loop {
            let cand = format!("{clean}_{idx}");
            if self.used_names.insert(cand.clone()) {
                return cand;
            }
            idx += 1;
        }
    }

    fn alloc_signal(
        &mut self,
        name: String,
        path: Vec<String>,
        kind: SignalKind,
        hw_type: HwType,
    ) -> FlatSigId {
        let id = FlatSigId(self.signals.len() as u32);
        let width = hw_type.width();
        self.signals.push(FlatSignal {
            id,
            name,
            path,
            kind,
            width,
            hw_type,
            timing: None,
        });
        id
    }

    fn flatten_top(&mut self, top_id: ModuleId) -> Result<FlatDesign, SimError> {
        let top = *self
            .module_map
            .get(&top_id)
            .ok_or_else(|| SimError::new(format!("top module {:?} not found", top_id)))?;

        let top_name = sanitize_ident(&top.name);
        let port_names: HashMap<SignalId, String> = module_port_names(top).into_iter().collect();

        // Collect declared clock/reset metadata for the top module.
        let top_timing = self.design.module_timing.get(&top_id);
        let mut reset_port_to_clock_name: HashMap<String, (String, Option<IrResetKind>, bool)> =
            HashMap::new();
        let mut clock_meta_by_port: HashMap<String, (Option<String>, Option<IrResetKind>, bool)> =
            HashMap::new();
        if let Some(meta) = top_timing {
            for c in &meta.clocks {
                clock_meta_by_port.insert(
                    c.clock_port.clone(),
                    (c.reset_port.clone(), c.reset_kind, c.reset_active_low),
                );
                if let Some(ref rp) = c.reset_port {
                    reset_port_to_clock_name.insert(
                        rp.clone(),
                        (c.clock_port.clone(), c.reset_kind, c.reset_active_low),
                    );
                }
            }
        }

        // First allocate all top-level ports (in declaration order) so their names are exact.
        let mut top_sig_map: HashMap<SignalId, FlatSigId> = HashMap::new();
        let mut clock_port_to_id: HashMap<String, ClockId> = HashMap::new();

        for port in &top.ports {
            let sig = top
                .signal(port.signal)
                .ok_or_else(|| SimError::new(format!("unknown port signal {:?}", port.signal)))?;
            let sanitized = port_names
                .get(&port.signal)
                .cloned()
                .unwrap_or_else(|| sanitize_ident(&port.name));
            let flat_name = self.alloc_name(&sanitized);
            let flat_id = self.alloc_signal(
                flat_name.clone(),
                vec![port.name.clone()],
                sig.kind,
                sig.hw_type.clone(),
            );
            top_sig_map.insert(port.signal, flat_id);

            let is_clock =
                matches!(sig.hw_type, HwType::Clock) || clock_meta_by_port.contains_key(&port.name);
            let is_reset = reset_port_to_clock_name.contains_key(&port.name);

            if is_clock {
                let cid = ClockId(self.clocks.len() as u32);
                let (reset_port_name, reset_kind, reset_active_low) = clock_meta_by_port
                    .get(&port.name)
                    .cloned()
                    .unwrap_or((None, None, false));
                self.clocks.push(FlatClock {
                    id: cid,
                    name: flat_name.clone(),
                    signal: flat_id,
                    reset_port_signal: None,
                    reset_port_name,
                    reset_active_high_signal: None,
                    reset_kind,
                    reset_active_low,
                });
                self.clock_by_signal.insert(flat_id, cid);
                clock_port_to_id.insert(port.name.clone(), cid);
            }

            self.ports.push(FlatPort {
                signal: flat_id,
                name: flat_name,
                dir: port.dir,
                width: sig.width,
                is_clock,
                is_reset,
            });
        }

        // Link top-level reset ports to their owning FlatClock.
        for port in &top.ports {
            if let Some((clk_port_name, rst_kind, active_low)) =
                reset_port_to_clock_name.get(&port.name)
                && let Some(&cid) = clock_port_to_id.get(clk_port_name)
                && let Some(&rst_flat) = top_sig_map.get(&port.signal)
            {
                let fc = &mut self.clocks[cid.0 as usize];
                fc.reset_port_signal = Some(rst_flat);
                fc.reset_port_name = Some(
                    self.ports
                        .iter()
                        .find(|p| p.signal == rst_flat)
                        .map_or_else(|| sanitize_ident(&port.name), |p| p.name.clone()),
                );
                fc.reset_kind = *rst_kind;
                fc.reset_active_low = *active_low;
                if !*active_low {
                    fc.reset_active_high_signal = Some(rst_flat);
                }
            }
        }

        // Fallback: discover any clock ports referenced in top seq_blocks that lacked IrClockMeta.
        for sb in &top.seq_blocks {
            if let Some(&flat_clk) = top_sig_map.get(&sb.clock)
                && !self.clock_by_signal.contains_key(&flat_clk)
            {
                let cid = ClockId(self.clocks.len() as u32);
                let name = self.signals[flat_clk.0 as usize].name.clone();
                self.clocks.push(FlatClock {
                    id: cid,
                    name: name.clone(),
                    signal: flat_clk,
                    reset_port_signal: None,
                    reset_port_name: None,
                    reset_active_high_signal: None,
                    reset_kind: None,
                    reset_active_low: false,
                });
                self.clock_by_signal.insert(flat_clk, cid);
                if let Some(p) = top.ports.iter().find(|p| p.signal == sb.clock) {
                    clock_port_to_id.insert(p.name.clone(), cid);
                }
                if let Some(fp) = self.ports.iter_mut().find(|p| p.signal == flat_clk) {
                    fp.is_clock = true;
                }
            }
        }

        // Reject unsupported reachable implementations (ClockGate / External) before flattening
        // sequence blocks on derived clock wires that intentionally lack a root ClockId.
        let mut reach_seen = HashSet::new();
        let mut reach_queue = vec![top_id];
        while let Some(mid) = reach_queue.pop() {
            if !reach_seen.insert(mid) {
                continue;
            }
            if let Some(m) = self.module_map.get(&mid) {
                match m.implementation {
                    Implementation::ClockGate => {
                        return Err(SimError::new(
                            "clock-mode derived clocks (`neo_clock_gate`) require enable mode for native simulation; elaborate with `--clock-mode enable`",
                        ));
                    }
                    Implementation::External => {
                        return Err(SimError::new(format!(
                            "external module `{}` has no native simulation model",
                            m.name
                        )));
                    }
                    _ => {}
                }
                for inst in &m.instances {
                    reach_queue.push(inst.module);
                }
            }
        }

        // Flatten top module body recursively while preserving the module hierarchy tree.
        let mut top_triggers: HashMap<u32, FlatTiming> = HashMap::new();
        let hierarchy = self.flatten_module_body(
            top_id,
            &top_name,
            "",
            &[],
            top_sig_map,
            clock_port_to_id,
            &mut top_triggers,
            true,
        )?;

        // Resolve active-high wires for active-low `@top` resets even when the clock has no
        // seq blocks of its own (e.g. used only via `other.withResetFrom(this_clk)`).
        for fc in &mut self.clocks {
            if fc.reset_active_high_signal.is_none()
                && fc.reset_active_low
                && let Some(port_sig) = fc.reset_port_signal
            {
                fc.reset_active_high_signal = self.assigns.iter().find_map(|a| {
                    let LValue::Whole { signal: wire } = a.lhs else {
                        return None;
                    };
                    let Expr::Unary {
                        op: UnaryOp::BitNot,
                        operand,
                        width: 1,
                    } = &a.rhs
                    else {
                        return None;
                    };
                    let Expr::Signal { id, .. } = operand.as_ref() else {
                        return None;
                    };
                    let wsig = FlatSigId(wire.0);
                    (id.0 == port_sig.0
                        && self
                            .signals
                            .get(wsig.0 as usize)
                            .is_some_and(|s| s.kind == SignalKind::Wire))
                    .then_some(wsig)
                });
            }
        }

        // Bind active-high reset signals discovered in flat seq_blocks back onto FlatClock,
        // ignoring foreign/derived resets (such as `withResetFrom`).
        let mut owned_resets: HashSet<FlatSigId> = self
            .clocks
            .iter()
            .filter_map(|c| c.reset_active_high_signal)
            .collect();
        for sb in &self.seq_blocks {
            if let Some(ref rst) = sb.reset {
                let fc = &mut self.clocks[sb.clock.0 as usize];
                if fc.reset_active_high_signal.is_some() {
                    continue;
                }
                let sig_kind = self.signals[rst.signal.0 as usize].kind;
                let matches_primary = if let Some(port_sig) = fc.reset_port_signal {
                    sig_kind != SignalKind::Reg
                        && (rst.signal == port_sig
                            || (fc.reset_active_low
                                && self.assigns.iter().any(|a| {
                                    matches!(a.lhs, LValue::Whole { signal } if signal.0 == rst.signal.0)
                                        && matches!(
                                            &a.rhs,
                                            Expr::Unary {
                                                op: UnaryOp::BitNot,
                                                operand,
                                                width: 1
                                            } if matches!(operand.as_ref(), Expr::Signal { id, .. } if id.0 == port_sig.0)
                                        )
                                })))
                } else {
                    top_timing.is_none()
                        && sig_kind == SignalKind::PortInput
                        && !owned_resets.contains(&rst.signal)
                };
                if matches_primary {
                    fc.reset_active_high_signal = Some(rst.signal);
                    owned_resets.insert(rst.signal);
                    if fc.reset_kind.is_none() {
                        fc.reset_kind = Some(rst.kind);
                    }
                }
            }
        }

        // Normalize assertions whose reset is not the enclosing clock's primary reset (e.g.
        // `seq clk_b.withResetFrom(clk_a)`) by gating `predicate = rst_sig | predicate` so
        // `step_<clk>()` skips them whenever that derived reset is asserted.
        for i in 0..self.assertions.len() {
            let Some(rst_sig) = self.assertions[i].reset_signal else {
                continue;
            };
            let clock_id = self.assertions[i].clock;
            let raw_pred = self.assertions[i].predicate;
            let is_primary = {
                let fc = &self.clocks[clock_id.0 as usize];
                fc.reset_port_signal.is_some() && fc.reset_active_high_signal == Some(rst_sig)
            };
            if !is_primary {
                let name = self.alloc_name(&format!("_assert_rst_gate_{}", self.signals.len()));
                let gated = self.alloc_signal(
                    name,
                    Vec::new(),
                    SignalKind::Wire,
                    HwType::Bits { width: 1 },
                );
                self.assigns.push(IrAssign {
                    lhs: LValue::Whole {
                        signal: SignalId(gated.0),
                    },
                    rhs: Expr::Binary {
                        op: BinaryOp::BitOr,
                        lhs: Box::new(Expr::Signal {
                            id: SignalId(rst_sig.0),
                            width: 1,
                        }),
                        rhs: Box::new(Expr::Signal {
                            id: SignalId(raw_pred.0),
                            width: 1,
                        }),
                        width: 1,
                    },
                });
                self.assertions[i].predicate = gated;
                self.assertions[i].disabled_on_reset = false;
            }
        }

        // Propagate timing to untimed compiler-generated wires via fixed-point over assigns & comb.
        self.propagate_timings();

        Ok(FlatDesign {
            top_name,
            hierarchy,
            clocks: std::mem::take(&mut self.clocks),
            ports: std::mem::take(&mut self.ports),
            signals: std::mem::take(&mut self.signals),
            assigns: std::mem::take(&mut self.assigns),
            comb_blocks: std::mem::take(&mut self.comb_blocks),
            seq_blocks: std::mem::take(&mut self.seq_blocks),
            memories: std::mem::take(&mut self.memories),
            assertions: std::mem::take(&mut self.assertions),
        })
    }

    fn resolve_local_timing(
        &mut self,
        timing: &IrTiming,
        clock_map: &HashMap<String, ClockId>,
        trigger_map: &mut HashMap<u32, FlatTiming>,
    ) -> Option<FlatTiming> {
        match timing {
            IrTiming::Constant => Some(FlatTiming::Constant),
            IrTiming::Dynamic { clock } => clock_map
                .get(clock)
                .map(|&c| FlatTiming::Dynamic { clock: c }),
            IrTiming::SingleCycle {
                trigger,
                offset,
                clock,
            } => {
                if let Some(bound) = trigger_map.get(trigger) {
                    Some(match bound {
                        FlatTiming::Constant => FlatTiming::Constant,
                        FlatTiming::Dynamic { clock: c } => FlatTiming::Dynamic { clock: *c },
                        FlatTiming::SingleCycle {
                            trigger: gt,
                            offset: go,
                            clock: gc,
                        } => FlatTiming::SingleCycle {
                            trigger: *gt,
                            offset: go.saturating_add(*offset),
                            clock: *gc,
                        },
                    })
                } else {
                    let &cid = clock_map.get(clock)?;
                    let gt = self.alloc_trigger();
                    let base = FlatTiming::SingleCycle {
                        trigger: gt,
                        offset: 0,
                        clock: cid,
                    };
                    trigger_map.insert(*trigger, base);
                    Some(FlatTiming::SingleCycle {
                        trigger: gt,
                        offset: *offset,
                        clock: cid,
                    })
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn flatten_module_body(
        &mut self,
        mod_id: ModuleId,
        scope_name: &str,
        prefix: &str,
        scope_path: &[String],
        mut sig_map: HashMap<SignalId, FlatSigId>,
        mut clock_map: HashMap<String, ClockId>,
        trigger_map: &mut HashMap<u32, FlatTiming>,
        is_top: bool,
    ) -> Result<FlatScope, SimError> {
        let m = *self
            .module_map
            .get(&mod_id)
            .ok_or_else(|| SimError::new(format!("module {:?} not found", mod_id)))?;

        let mut scope_signals: Vec<FlatScopeSignal> = Vec::new();

        // 1a. Record module ports in declaration order (allocating any unconnected child ports).
        for port in &m.ports {
            let port_kind = match port.dir {
                PortDir::Input => SignalKind::PortInput,
                PortDir::Output => SignalKind::PortOutput,
            };
            let flat_id = if let Some(&existing) = sig_map.get(&port.signal) {
                existing
            } else {
                let sig = m.signal(port.signal).ok_or_else(|| {
                    SimError::new(format!("unknown port signal {:?}", port.signal))
                })?;
                let raw_name = if prefix.is_empty() {
                    port.name.clone()
                } else {
                    format!("{prefix}__{}", port.name)
                };
                let flat_name = self.alloc_name(&raw_name);
                let mut path = scope_path.to_vec();
                path.push(port.name.clone());
                let fid = self.alloc_signal(flat_name, path, SignalKind::Wire, sig.hw_type.clone());
                sig_map.insert(port.signal, fid);
                fid
            };
            scope_signals.push(FlatScopeSignal {
                name: port.name.clone(),
                kind: port_kind,
                signal: flat_id,
            });
        }

        // 1b. Allocate all non-port local signals (wires and regs).
        for sig in &m.signals {
            if sig_map.contains_key(&sig.id) {
                continue;
            }
            let raw_name = if prefix.is_empty() {
                sig.name.clone()
            } else {
                format!("{prefix}__{}", sig.name)
            };
            let flat_name = self.alloc_name(&raw_name);
            let mut path = scope_path.to_vec();
            path.push(sig.name.clone());
            let kind = match sig.kind {
                SignalKind::Reg => SignalKind::Reg,
                _ => SignalKind::Wire,
            };
            let flat_id = self.alloc_signal(flat_name, path, kind, sig.hw_type.clone());
            sig_map.insert(sig.id, flat_id);
            scope_signals.push(FlatScopeSignal {
                name: sig.name.clone(),
                kind,
                signal: flat_id,
            });
        }

        // Complete clock_map from connected clock ports (for submodules).
        for port in &m.ports {
            if let Some(&flat_sig) = sig_map.get(&port.signal)
                && let Some(&cid) = self.clock_by_signal.get(&flat_sig)
            {
                clock_map.entry(port.name.clone()).or_insert(cid);
            }
        }

        // Also map any clock name appearing in signal_timings if only one clock exists or matches.
        if let Some(meta) = self.design.module_timing.get(&mod_id) {
            // Attach resolved FlatTiming onto every mapped signal.
            for (&local_sid, ir_timing) in &meta.signal_timings {
                if let Some(&flat_sid) = sig_map.get(&local_sid)
                    && let Some(resolved) =
                        self.resolve_local_timing(ir_timing, &clock_map, trigger_map)
                {
                    let slot = &mut self.signals[flat_sid.0 as usize].timing;
                    // Prefer SingleCycle over Dynamic/None when child port aliases parent wire.
                    let should_set = match (&*slot, &resolved) {
                        (None, _) => true,
                        (Some(FlatTiming::Dynamic { .. }), FlatTiming::SingleCycle { .. }) => true,
                        (Some(FlatTiming::Constant), FlatTiming::SingleCycle { .. })
                        | (Some(FlatTiming::Constant), FlatTiming::Dynamic { .. }) => !is_top,
                        _ => false,
                    };
                    if should_set {
                        *slot = Some(resolved);
                    }
                }
            }
        }

        let signal = |id: SignalId| {
            sig_map
                .get(&id)
                .copied()
                .ok_or_else(|| SimError::new(format!("unmapped signal {id:?} in {}", m.name)))
        };
        let clock = |id| {
            self.clock_by_signal
                .get(&signal(id)?)
                .copied()
                .ok_or_else(|| {
                    SimError::new(format!("clock {id:?} in {} has no root clock", m.name))
                })
        };
        match &m.implementation {
            Implementation::Rtl => {}
            Implementation::External => {
                return Err(SimError::new(format!(
                    "external module `{}` has no native simulation model",
                    m.name
                )));
            }
            Implementation::ClockGate => {
                return Err(SimError::new(
                    "clock-mode derived clocks (`neo_clock_gate`) require enable mode for native simulation; elaborate with `--clock-mode enable`",
                ));
            }
            Implementation::Memory {
                clock: clk,
                depth,
                width,
                reads,
                writes,
                synchronous,
                initial,
                enable,
                read_clock,
                read_enable,
            } => {
                let port = |name: &str| {
                    let p = m
                        .port_by_name(name)
                        .ok_or_else(|| SimError::new(format!("missing RAM port {name}")))?;
                    signal(p.signal)
                };
                let wr_en = enable.map(signal).transpose()?;
                let rd_clk_sig = read_clock.unwrap_or(*clk);
                let rd_en = if read_clock.is_some() {
                    read_enable.map(signal).transpose()?
                } else {
                    wr_en
                };
                self.memories.push(FlatMemory {
                    clock: clock(*clk)?,
                    depth: *depth,
                    width: *width,
                    reads: *reads,
                    writes: *writes,
                    synchronous: *synchronous,
                    initial: initial.clone(),
                    raddr: port("raddr")?,
                    rdata: port("rdata")?,
                    waddr: port("waddr")?,
                    wdata: port("wdata")?,
                    wmask: port("wmask")?,
                    enable: wr_en,
                    read_clock: clock(rd_clk_sig)?,
                    read_enable: rd_en,
                });
            }
        }
        for p in &m.properties {
            if p.kind == PropertyKind::Assert {
                self.assertions.push(FlatAssertion {
                    clock: clock(p.clock)?,
                    predicate: signal(p.predicate)?,
                    reset_signal: p.reset.map(signal).transpose()?,
                    disabled_on_reset: p.reset.is_some(),
                    message: format!(
                        "{}:{}:{}: assertion failed: {}",
                        p.loc.file, p.loc.line, p.loc.col, p.message
                    ),
                });
            }
        }

        // 2. Emit continuous assigns with remapped SignalIds.
        for a in &m.assigns {
            self.assigns.push(IrAssign {
                lhs: remap_lvalue(&a.lhs, &sig_map)?,
                rhs: remap_expr(&a.rhs, &sig_map)?,
            });
        }

        // 3. Emit comb blocks with remapped SignalIds, splitting independent top-level
        // statements into separate IrCombBlocks so demand/guard analysis and C++ chunking
        // operate at per-statement granularity.
        for cb in &m.comb_blocks {
            let remapped = remap_stmts(&cb.stmts, &sig_map)?;
            split_independent_comb_block(cb.name.as_deref(), remapped, &mut self.comb_blocks);
        }

        // 4. Emit seq blocks mapped to root ClockId.
        for sb in &m.seq_blocks {
            let cid = clock(sb.clock)?;
            let reset = match &sb.reset {
                Some(IrReset {
                    signal,
                    kind,
                    stmts,
                }) => {
                    let flat_rst = *sig_map
                        .get(signal)
                        .ok_or_else(|| SimError::new("unmapped reset signal"))?;
                    Some(FlatReset {
                        signal: flat_rst,
                        kind: *kind,
                        stmts: remap_stmts(stmts, &sig_map)?,
                    })
                }
                None => None,
            };
            self.seq_blocks.push(FlatSeqBlock {
                clock: cid,
                edge: sb.edge,
                reset,
                stmts: remap_stmts(&sb.stmts, &sig_map)?,
            });
        }

        // 5. Recursively flatten child instances.
        let inst_bindings_map = self
            .design
            .module_timing
            .get(&mod_id)
            .map(|mt| mt.instance_bindings.clone())
            .unwrap_or_default();

        let mut children: Vec<FlatScope> = Vec::with_capacity(m.instances.len());
        for inst in &m.instances {
            let child = *self.module_map.get(&inst.module).ok_or_else(|| {
                SimError::new(format!("child module {:?} not found", inst.module))
            })?;
            let child_prefix = if prefix.is_empty() {
                inst.name.clone()
            } else {
                format!("{prefix}__{}", inst.name)
            };
            let mut child_scope_path = scope_path.to_vec();
            child_scope_path.push(inst.name.clone());

            let conn_by_port: HashMap<&str, SignalId> = inst
                .connections
                .iter()
                .map(|(p, s)| (p.as_str(), *s))
                .collect();

            let mut child_sig_map: HashMap<SignalId, FlatSigId> = HashMap::new();
            let mut child_clock_map: HashMap<String, ClockId> = HashMap::new();

            for cport in &child.ports {
                if let Some(&parent_local_sig) = conn_by_port.get(cport.name.as_str())
                    && let Some(&parent_flat_sig) = sig_map.get(&parent_local_sig)
                {
                    child_sig_map.insert(cport.signal, parent_flat_sig);
                    if let Some(&cid) = self.clock_by_signal.get(&parent_flat_sig) {
                        child_clock_map.insert(cport.name.clone(), cid);
                    }
                }
            }

            // Translate caller-side IrTimingBindings for the child's local triggers.
            let mut child_trigger_map: HashMap<u32, FlatTiming> = HashMap::new();
            if let Some(bindings) = inst_bindings_map.get(&inst.name) {
                for b in bindings {
                    if let Some(resolved) =
                        self.resolve_local_timing(&b.caller_timing, &clock_map, trigger_map)
                    {
                        // Also infer clock port name mapping for comb-only children whose clock
                        // has no physical clock port!
                        if let Some(cid) = resolved.clock()
                            && let Some(child_meta) = self.design.module_timing.get(&inst.module)
                        {
                            for t in child_meta.signal_timings.values() {
                                if let IrTiming::SingleCycle { trigger, clock, .. } = t
                                    && *trigger == b.child_trigger
                                {
                                    child_clock_map.entry(clock.clone()).or_insert(cid);
                                }
                            }
                        }
                        // If a Timing-parameterized child is instantiated with `Dynamic(clk)`,
                        // neo-check still formally verified the child's internal SingleCycle
                        // pipeline stages! Preserve that internal trigger identity as a fresh
                        // local SingleCycle trigger on `clk` so the child's pipeline remains
                        // eligible for stage fusion and latency-bounded SIMD batching.
                        let child_binding = match resolved {
                            FlatTiming::Dynamic { clock: cid } => {
                                let gt = self.alloc_trigger();
                                FlatTiming::SingleCycle {
                                    trigger: gt,
                                    offset: 0,
                                    clock: cid,
                                }
                            }
                            other => other,
                        };
                        child_trigger_map.insert(b.child_trigger, child_binding);
                    }
                }
            }

            let child_scope = self.flatten_module_body(
                inst.module,
                &inst.name,
                &child_prefix,
                &child_scope_path,
                child_sig_map,
                child_clock_map,
                &mut child_trigger_map,
                false,
            )?;
            children.push(child_scope);
        }

        Ok(FlatScope {
            name: scope_name.to_string(),
            module: m.name.clone(),
            source_module: m.source_name.clone(),
            loc: self.design.module_locs.get(&mod_id).cloned(),
            signals: scope_signals,
            children,
        })
    }

    /// Infers `FlatTiming` for any untimed internal wires (such as compiler-generated
    /// `_comb_tmp_` or `_sel_` temporaries) from their driving expressions.
    fn propagate_timings(&mut self) {
        for _ in 0..8 {
            let mut changed = false;

            // Continuous assigns: dst inherits join of rhs signals.
            for a in &self.assigns {
                let dst = FlatSigId(a.lhs.signal().0);
                if self.signals[dst.0 as usize].timing.is_none()
                    && let Some(t) = infer_expr_timing(&a.rhs, &self.signals)
                {
                    self.signals[dst.0 as usize].timing = Some(t);
                    changed = true;
                }
            }

            // Comb blocks: infer untimed LHS targets from enclosing branch conditions + RHS.
            let mut inferred: BTreeMap<FlatSigId, FlatTiming> = BTreeMap::new();
            for cb in &self.comb_blocks {
                infer_stmt_timings(&cb.stmts, &self.signals, None, &mut inferred);
            }
            for (dst, t) in inferred {
                if self.signals[dst.0 as usize].timing.is_none() {
                    self.signals[dst.0 as usize].timing = Some(t);
                    changed = true;
                }
            }

            if !changed {
                break;
            }
        }
    }
}

fn infer_expr_timing(expr: &Expr, signals: &[FlatSignal]) -> Option<FlatTiming> {
    let mut acc: Option<FlatTiming> = None;
    let mut stack = vec![expr];
    while let Some(e) = stack.pop() {
        let leaf = match e {
            Expr::Const(_) => Some(FlatTiming::Constant),
            Expr::Signal { id, .. } => {
                signals.get(id.0 as usize).and_then(|s| s.timing.clone())
            }
            Expr::Unary { operand, .. }
            | Expr::Slice { operand, .. }
            | Expr::Repeat { operand, .. }
            | Expr::ZeroExtend { operand, .. }
            | Expr::SignExtend { operand, .. } => {
                stack.push(operand);
                None
            }
            Expr::Binary { lhs, rhs, .. } => {
                stack.push(rhs);
                stack.push(lhs);
                None
            }
            Expr::Concat { parts, .. } => {
                for p in parts.iter().rev() {
                    stack.push(p);
                }
                Some(FlatTiming::Constant)
            }
            Expr::Mux {
                cond,
                then_val,
                else_val,
                ..
            } => {
                stack.push(else_val);
                stack.push(then_val);
                stack.push(cond);
                None
            }
            Expr::Select {
                index, elements, ..
            } => {
                for el in elements.iter().rev() {
                    stack.push(el);
                }
                stack.push(index);
                None
            }
        };
        if let Some(t) = leaf {
            acc = Some(match acc {
                None => t,
                Some(prev) => prev.join(&t),
            });
        }
    }
    acc
}

fn infer_stmt_timings(
    stmts: &[Stmt],
    signals: &[FlatSignal],
    guard: Option<&FlatTiming>,
    out: &mut BTreeMap<FlatSigId, FlatTiming>,
) {
    let join_with_guard = |t: Option<FlatTiming>, g: Option<&FlatTiming>| -> Option<FlatTiming> {
        match (t, g) {
            (Some(a), Some(b)) => Some(a.join(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b.clone()),
            (None, None) => None,
        }
    };
    for stmt in stmts {
        match stmt {
            Stmt::Assign { lhs, rhs } => {
                let dst = FlatSigId(lhs.signal().0);
                if signals[dst.0 as usize].timing.is_none()
                    && let Some(t) = join_with_guard(infer_expr_timing(rhs, signals), guard)
                {
                    out.entry(dst)
                        .and_modify(|prev| *prev = prev.join(&t))
                        .or_insert(t);
                }
            }
            Stmt::If {
                cond,
                then_stmts,
                else_stmts,
            } => {
                let mut cur_cond = cond;
                let mut cur_then = then_stmts.as_slice();
                let mut cur_else = else_stmts.as_slice();
                let mut cur_guard = guard.cloned();
                loop {
                    cur_guard = join_with_guard(
                        infer_expr_timing(cur_cond, signals),
                        cur_guard.as_ref(),
                    );
                    infer_stmt_timings(cur_then, signals, cur_guard.as_ref(), out);
                    if cur_else.len() == 1
                        && let Stmt::If {
                            cond: nc,
                            then_stmts: nt,
                            else_stmts: ne,
                        } = &cur_else[0]
                    {
                        cur_cond = nc;
                        cur_then = nt.as_slice();
                        cur_else = ne.as_slice();
                    } else {
                        infer_stmt_timings(cur_else, signals, cur_guard.as_ref(), out);
                        break;
                    }
                }
            }
            Stmt::Case {
                scrutinee,
                items,
                default,
                ..
            } => {
                let next_guard = join_with_guard(infer_expr_timing(scrutinee, signals), guard);
                for item in items {
                    infer_stmt_timings(&item.stmts, signals, next_guard.as_ref(), out);
                }
                infer_stmt_timings(default, signals, next_guard.as_ref(), out);
            }
        }
    }
}

fn remap_sig(id: SignalId, map: &HashMap<SignalId, FlatSigId>) -> Result<SignalId, SimError> {
    map.get(&id)
        .map(|f| SignalId(f.0))
        .ok_or_else(|| SimError::new(format!("unmapped signal {:?}", id)))
}

fn remap_lvalue(lv: &LValue, map: &HashMap<SignalId, FlatSigId>) -> Result<LValue, SimError> {
    match lv {
        LValue::Whole { signal } => Ok(LValue::Whole {
            signal: remap_sig(*signal, map)?,
        }),
        LValue::Slice { signal, lo, width } => Ok(LValue::Slice {
            signal: remap_sig(*signal, map)?,
            lo: *lo,
            width: *width,
        }),
    }
}

fn remap_expr(expr: &Expr, map: &HashMap<SignalId, FlatSigId>) -> Result<Expr, SimError> {
    Ok(match expr {
        Expr::Const(c) => Expr::Const(c.clone()),
        Expr::Signal { id, width } => Expr::Signal {
            id: remap_sig(*id, map)?,
            width: *width,
        },
        Expr::Unary { op, operand, width } => Expr::Unary {
            op: *op,
            operand: Box::new(remap_expr(operand, map)?),
            width: *width,
        },
        Expr::Binary {
            op,
            lhs,
            rhs,
            width,
        } => Expr::Binary {
            op: *op,
            lhs: Box::new(remap_expr(lhs, map)?),
            rhs: Box::new(remap_expr(rhs, map)?),
            width: *width,
        },
        Expr::Slice { operand, hi, lo } => Expr::Slice {
            operand: Box::new(remap_expr(operand, map)?),
            hi: *hi,
            lo: *lo,
        },
        Expr::Concat { parts, width } => Expr::Concat {
            parts: parts
                .iter()
                .map(|p| remap_expr(p, map))
                .collect::<Result<Vec<_>, _>>()?,
            width: *width,
        },
        Expr::Repeat {
            operand,
            count,
            width,
        } => Expr::Repeat {
            operand: Box::new(remap_expr(operand, map)?),
            count: *count,
            width: *width,
        },
        Expr::ZeroExtend { operand, width } => Expr::ZeroExtend {
            operand: Box::new(remap_expr(operand, map)?),
            width: *width,
        },
        Expr::SignExtend { operand, width } => Expr::SignExtend {
            operand: Box::new(remap_expr(operand, map)?),
            width: *width,
        },
        Expr::Mux {
            cond,
            then_val,
            else_val,
            width,
        } => {
            if matches!(else_val.as_ref(), Expr::Mux { .. }) {
                let mut arms = vec![(cond.as_ref(), then_val.as_ref(), *width)];
                let mut cur = else_val.as_ref();
                while let Expr::Mux {
                    cond: nc,
                    then_val: nt,
                    else_val: ne,
                    width: nw,
                } = cur
                {
                    arms.push((nc.as_ref(), nt.as_ref(), *nw));
                    cur = ne.as_ref();
                }
                let mut remapped_arms = Vec::with_capacity(arms.len());
                for (ac, at, aw) in arms {
                    remapped_arms.push((remap_expr(ac, map)?, remap_expr(at, map)?, aw));
                }
                let mut acc = remap_expr(cur, map)?;
                for (rc, rt, rw) in remapped_arms.into_iter().rev() {
                    acc = Expr::Mux {
                        cond: Box::new(rc),
                        then_val: Box::new(rt),
                        else_val: Box::new(acc),
                        width: rw,
                    };
                }
                acc
            } else {
                Expr::Mux {
                    cond: Box::new(remap_expr(cond, map)?),
                    then_val: Box::new(remap_expr(then_val, map)?),
                    else_val: Box::new(remap_expr(else_val, map)?),
                    width: *width,
                }
            }
        }
        Expr::Select {
            index,
            elements,
            default_zero,
            width,
        } => Expr::Select {
            index: Box::new(remap_expr(index, map)?),
            elements: elements
                .iter()
                .map(|e| remap_expr(e, map))
                .collect::<Result<Vec<_>, _>>()?,
            default_zero: *default_zero,
            width: *width,
        },
    })
}

fn remap_stmts(stmts: &[Stmt], map: &HashMap<SignalId, FlatSigId>) -> Result<Vec<Stmt>, SimError> {
    stmts
        .iter()
        .map(|s| match s {
            Stmt::Assign { lhs, rhs } => Ok(Stmt::Assign {
                lhs: remap_lvalue(lhs, map)?,
                rhs: remap_expr(rhs, map)?,
            }),
            Stmt::If {
                cond,
                then_stmts,
                else_stmts,
            } => {
                if else_stmts.len() == 1 && matches!(else_stmts[0], Stmt::If { .. }) {
                    let mut arms = vec![(cond, then_stmts.as_slice())];
                    let mut cur = else_stmts.as_slice();
                    while cur.len() == 1
                        && let Stmt::If {
                            cond: nc,
                            then_stmts: nt,
                            else_stmts: ne,
                        } = &cur[0]
                    {
                        arms.push((nc, nt.as_slice()));
                        cur = ne.as_slice();
                    }
                    let mut remapped_arms = Vec::with_capacity(arms.len());
                    for (ac, at) in arms {
                        remapped_arms.push((remap_expr(ac, map)?, remap_stmts(at, map)?));
                    }
                    let mut rev = remapped_arms.into_iter().rev();
                    let (last_c, last_t) = rev.next().unwrap();
                    let mut cur_if = Stmt::If {
                        cond: last_c,
                        then_stmts: last_t,
                        else_stmts: remap_stmts(cur, map)?,
                    };
                    for (rc, rt) in rev {
                        cur_if = Stmt::If {
                            cond: rc,
                            then_stmts: rt,
                            else_stmts: vec![cur_if],
                        };
                    }
                    Ok(cur_if)
                } else {
                    Ok(Stmt::If {
                        cond: remap_expr(cond, map)?,
                        then_stmts: remap_stmts(then_stmts, map)?,
                        else_stmts: remap_stmts(else_stmts, map)?,
                    })
                }
            }
            Stmt::Case {
                scrutinee,
                unique,
                items,
                default,
            } => Ok(Stmt::Case {
                scrutinee: remap_expr(scrutinee, map)?,
                unique: *unique,
                items: items
                    .iter()
                    .map(|it| {
                        Ok(CaseItem {
                            patterns: it.patterns.clone(),
                            stmts: remap_stmts(&it.stmts, map)?,
                        })
                    })
                    .collect::<Result<Vec<_>, SimError>>()?,
                default: remap_stmts(default, map)?,
            }),
        })
        .collect()
}

struct SmallUnionFind {
    parent: Vec<usize>,
    rank: Vec<u8>,
}

impl SmallUnionFind {
    fn new(n: usize) -> Self {
        Self {
            parent: (0..n).collect(),
            rank: vec![0; n],
        }
    }

    fn find(&mut self, mut x: usize) -> usize {
        while self.parent[x] != x {
            let p = self.parent[x];
            self.parent[x] = self.parent[p];
            x = p;
        }
        x
    }

    fn union(&mut self, a: usize, b: usize) {
        let mut ra = self.find(a);
        let mut rb = self.find(b);
        if ra == rb {
            return;
        }
        if self.rank[ra] < self.rank[rb] {
            std::mem::swap(&mut ra, &mut rb);
        }
        self.parent[rb] = ra;
        if self.rank[ra] == self.rank[rb] {
            self.rank[ra] += 1;
        }
    }
}

/// Partitions independent top-level statements inside a combinational block into separate
/// `IrCombBlock`s while keeping all WAW/WAR-related statements and any cross-statement RAW cycles
/// unified in original statement order.
fn split_independent_comb_block(
    name: Option<&str>,
    stmts: Vec<Stmt>,
    out: &mut Vec<IrCombBlock>,
) {
    let n = stmts.len();
    if n < 2 {
        out.push(IrCombBlock {
            name: name.map(str::to_string),
            stmts,
        });
        return;
    }

    let mut stmt_writes: Vec<HashSet<FlatSigId>> = Vec::with_capacity(n);
    let mut stmt_reads: Vec<HashSet<FlatSigId>> = Vec::with_capacity(n);
    for stmt in &stmts {
        let mut ws = HashSet::new();
        let mut rs = HashSet::new();
        collect_stmt_sig_io(std::slice::from_ref(stmt), &mut ws, &mut rs);
        stmt_writes.push(ws);
        stmt_reads.push(rs);
    }

    let mut uf = SmallUnionFind::new(n);
    let mut last_writer: HashMap<FlatSigId, usize> = HashMap::new();
    let mut readers_since_write: HashMap<FlatSigId, Vec<usize>> = HashMap::new();
    for i in 0..n {
        // Record reads before writes of `i` so a self-read doesn't trigger extra drain.
        for &w in &stmt_writes[i] {
            if let Some(prev_w) = last_writer.insert(w, i) {
                uf.union(i, prev_w);
            }
            if let Some(rlist) = readers_since_write.remove(&w) {
                for m in rlist {
                    uf.union(i, m);
                }
            }
        }
        for &r in &stmt_reads[i] {
            readers_since_write.entry(r).or_default().push(i);
        }
    }

    let mut root_to_comp: HashMap<usize, usize> = HashMap::new();
    let mut stmt_comp = Vec::with_capacity(n);
    for i in 0..n {
        let r = uf.find(i);
        let next_id = root_to_comp.len();
        let cid = *root_to_comp.entry(r).or_insert(next_id);
        stmt_comp.push(cid);
    }
    let num_comps = root_to_comp.len();
    if num_comps <= 1 {
        out.push(IrCombBlock {
            name: name.map(str::to_string),
            stmts,
        });
        return;
    }

    // Build cross-component RAW graph and collapse any SCCs with >1 component so splitting
    // can never introduce a combinational dependency cycle across emitted `CombBlock`s.
    let mut comp_readers: HashMap<FlatSigId, Vec<usize>> = HashMap::new();
    let mut comp_writes: Vec<Vec<FlatSigId>> = vec![Vec::new(); num_comps];
    for i in 0..n {
        let cid = stmt_comp[i];
        for &r in &stmt_reads[i] {
            comp_readers.entry(r).or_default().push(cid);
        }
        for &w in &stmt_writes[i] {
            comp_writes[cid].push(w);
        }
    }
    for v in comp_readers.values_mut() {
        v.sort_unstable();
        v.dedup();
    }

    let mut adj: Vec<Vec<usize>> = vec![Vec::new(); num_comps];
    let mut seen_stamp = vec![0u32; num_comps];
    let mut stamp = 0u32;
    for cw in 0..num_comps {
        stamp += 1;
        seen_stamp[cw] = stamp;
        for &w in &comp_writes[cw] {
            if let Some(rcs) = comp_readers.get(&w) {
                for &cr in rcs {
                    if seen_stamp[cr] != stamp {
                        seen_stamp[cr] = stamp;
                        adj[cw].push(cr);
                    }
                }
            }
        }
    }

    // Iterative Tarjan's SCC over `0..num_comps`.
    let mut index_counter = 0usize;
    let mut indices = vec![usize::MAX; num_comps];
    let mut lowlink = vec![0usize; num_comps];
    let mut on_stack = vec![false; num_comps];
    let mut tarjan_stack: Vec<usize> = Vec::new();
    let mut dfs_stack: Vec<(usize, usize)> = Vec::new();
    let mut comp_uf = SmallUnionFind::new(num_comps);

    for start in 0..num_comps {
        if indices[start] != usize::MAX {
            continue;
        }
        indices[start] = index_counter;
        lowlink[start] = index_counter;
        index_counter += 1;
        tarjan_stack.push(start);
        on_stack[start] = true;
        dfs_stack.push((start, 0));

        while let Some((v, ei)) = dfs_stack.last_mut() {
            let v = *v;
            if *ei < adj[v].len() {
                let w = adj[v][*ei];
                *ei += 1;
                if indices[w] == usize::MAX {
                    indices[w] = index_counter;
                    lowlink[w] = index_counter;
                    index_counter += 1;
                    tarjan_stack.push(w);
                    on_stack[w] = true;
                    dfs_stack.push((w, 0));
                } else if on_stack[w] {
                    lowlink[v] = lowlink[v].min(indices[w]);
                }
            } else {
                dfs_stack.pop();
                if let Some(&(parent, _)) = dfs_stack.last() {
                    lowlink[parent] = lowlink[parent].min(lowlink[v]);
                }
                if lowlink[v] == indices[v] {
                    let first = tarjan_stack.pop().unwrap();
                    on_stack[first] = false;
                    if first != v {
                        while let Some(w) = tarjan_stack.pop() {
                            on_stack[w] = false;
                            comp_uf.union(first, w);
                            if w == v {
                                break;
                            }
                        }
                    }
                }
            }
        }
    }

    let mut final_root_to_gid: HashMap<usize, usize> = HashMap::new();
    let mut groups: Vec<Vec<Stmt>> = Vec::new();
    for (i, stmt) in stmts.into_iter().enumerate() {
        let root = comp_uf.find(stmt_comp[i]);
        let gid = *final_root_to_gid.entry(root).or_insert_with(|| {
            let g = groups.len();
            groups.push(Vec::new());
            g
        });
        groups[gid].push(stmt);
    }

    if groups.len() <= 1 {
        let single_stmts = groups.into_iter().next().unwrap_or_default();
        out.push(IrCombBlock {
            name: name.map(str::to_string),
            stmts: single_stmts,
        });
    } else {
        for (gi, g_stmts) in groups.into_iter().enumerate() {
            out.push(IrCombBlock {
                name: name.map(|n| format!("{n}__s{gi}")),
                stmts: g_stmts,
            });
        }
    }
}
