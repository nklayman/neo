use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use neo_ir::opt::collect_expr_signals;
use neo_ir::{
    BitConst, CaseItem, ClockEdge, Expr, HwType, InterfacePortMeta, IrAssign, IrClockMeta,
    IrCombBlock, IrInstance, IrLoc, IrModule, IrModuleDebug, IrModuleTiming, IrPort, IrReset,
    IrResetKind, IrSeqBlock, IrSignal, IrTiming, IrTimingBinding, LValue, ModuleId, PortDir,
    SignalId, SignalKind, Stmt, UnaryOp,
};

use crate::value::ElabClock;

pub(crate) struct FinalizedModule {
    pub(crate) module: IrModule,
    pub(crate) clock_ports: Vec<(String, String)>,
    pub(crate) reset_ports: Vec<(String, String)>,
    /// Generated enable ports of gated clocks, as `(enable port name, providing parameter)`.
    pub(crate) enable_ports: Vec<(String, String)>,
    pub(crate) param_triggers: Vec<(String, u32)>,
    pub(crate) timing: IrModuleTiming,
    pub(crate) debug: IrModuleDebug,
}

/// Active in-place combinational lowering context for the enclosing `comb` block
/// (or top-level rvalue `case`/`match`/`LogicCall`/`Array.map`).
#[derive(Default)]
pub(crate) struct InlineCombState {
    /// Default-zero assignments prepended to the enclosing `IrCombBlock` so inline temp wires
    /// and branch-local wires are guaranteed latch-free.
    pub(crate) preamble: Vec<Stmt>,
    /// Inline combinational statements emitted while evaluating rvalue subexpressions,
    /// drained immediately before the consuming statement.
    pub(crate) pending: Vec<Stmt>,
}

/// Mutable builder for a single monomorphized [`IrModule`].
pub(crate) struct ModuleBuilder {
    id: ModuleId,
    name: String,
    source_name: String,
    is_top: bool,
    /// Declared clock ports in parameter order: `(port name, providing parameter)`.
    declared_clocks: Vec<(String, String)>,
    /// Mapping from every `Clock`/`Timing` parameter name to its clock port name (immune to
    /// local variable shadowing).
    param_clocks: HashMap<String, String>,
    /// Clock port associated with each hardware signal in this module (used by `Reg(x)`).
    signal_clocks: HashMap<SignalId, String>,
    /// Concrete cycle timing associated with each hardware signal in this module.
    signal_timings: BTreeMap<SignalId, IrTiming>,
    /// Local trigger counter for `Timing` parameters and `Timing(clk)` triggers.
    next_trigger: u32,
    /// Mapping from module `Timing` parameter names to their local trigger IDs.
    param_triggers: Vec<(String, u32)>,
    /// Per-instance caller-side timing bindings keyed by instance name.
    instance_bindings: BTreeMap<String, Vec<IrTimingBinding>>,
    /// Clock ports created so far (only clocks the module uses become ports).
    clock_ports: HashMap<String, SignalId>,
    /// The reset of each declared clock that has one: `(kind, active low)`. Active-low resets
    /// only exist on `@top` clocks; elsewhere resets are active high.
    clock_resets: HashMap<String, (IrResetKind, bool)>,
    /// Reset ports created so far, keyed by clock port: `(active-high signal, port)`.
    reset_ports: HashMap<String, (SignalId, IrPort)>,
    /// Clock ports whose caller passes a gated clock: the module receives the gate's enable on
    /// a generated input (§4.6 of the clocks spec, enable mode).
    gated_ports: HashSet<String>,
    /// Enable ports created so far, keyed by clock port.
    enable_ports: HashMap<String, IrPort>,
    /// The local gate signal of each signal on a gated clock (`c.gate(en)`), for `Reg(x)`.
    signal_gates: HashMap<SignalId, SignalId>,
    /// The clock division `(k, p)` of each signal on a divided clock, for `Reg(x)`.
    signal_divides: HashMap<SignalId, (u64, u64)>,
    /// Total frequency divisor relative to the root clock for each signal, for `Reg(x)`.
    signal_cycle_scales: HashMap<SignalId, u64>,
    /// Locally generated clock signals inside this module (clock-mode gate nets and child
    /// module `output Clock` wires) so `ensure_clock_port` never re-declares them as inputs.
    local_clocks: HashMap<String, SignalId>,
    /// Active-high reset `(reset_signal, kind)` for local clocks created in this module.
    local_clock_resets: HashMap<String, (SignalId, IrResetKind)>,
    /// Frequency divisor scale relative to root for local clocks created in this module.
    local_clock_scales: HashMap<String, u64>,
    /// `BitAnd` / `BitOr` 1-bit gate-enable wires already built, keyed by `(is_or, lhs, rhs)`.
    gate_ops: HashMap<(bool, SignalId, SignalId), SignalId>,
    /// Wires holding gate enables that are expressions rather than signals.
    gate_wires: Vec<(Expr, SignalId)>,
    /// Clock-mode gate cells (`neo_clock_gate`) created in this module, keyed by
    /// `(source_clock_port, effective_enable, reset_opt)`.
    clock_gates: HashMap<(String, SignalId, Option<(SignalId, IrResetKind)>), (String, SignalId)>,
    /// Stretched synchronous reset wires, keyed by `(source_clock_port, src_rst, factor)`.
    stretched_resets: HashMap<(String, SignalId, u64), SignalId>,
    /// Divider counters already built, keyed by `(port, outer_en, rst_sig, divisor)`.
    div_counters: HashMap<(String, Option<SignalId>, Option<SignalId>, u64), SignalId>,
    /// Divider phase-enable wires already built, keyed by `(counter_sig, phase)`.
    div_enables: HashMap<(SignalId, u64), SignalId>,
    /// Local synchronized reset `(reset_signal, kind)` for signals on `c.withResetFrom(other)`.
    signal_resets: HashMap<SignalId, (SignalId, IrResetKind)>,
    /// Reset synchronizer chains created in this module, keyed by
    /// `(dst_clock_port, src_reset_sig)`, returning the stage-2 active-high reset register.
    reset_syncs: HashMap<(String, SignalId), SignalId>,
    /// Reset statements of each register that is reset, keyed by register signal, with the
    /// clock port it runs on and an optional explicit `(reset_signal, kind)` override.
    reg_resets: HashMap<SignalId, (String, Option<(SignalId, IrResetKind)>, Vec<Stmt>)>,
    ports: Vec<IrPort>,
    interfaces: Vec<InterfacePortMeta>,
    signals: Vec<IrSignal>,
    instances: Vec<IrInstance>,
    assigns: Vec<IrAssign>,
    /// Index in `assigns` of the unique whole-signal continuous assignment to a signal, or `None`
    /// if the signal has multiple assignments or a slice assignment.
    whole_assign_idx: HashMap<SignalId, Option<usize>>,
    comb_blocks: Vec<IrCombBlock>,
    seq_blocks: Vec<IrSeqBlock>,
    pub(crate) implementation: neo_ir::Implementation,
    pub(crate) properties: Vec<neo_ir::IrProperty>,
    pub(crate) property_clock: Option<ElabClock>,
    pending_seq: Vec<(String, ClockEdge, Vec<Stmt>)>,
    pending_seq_locs: HashMap<(String, ClockEdge), IrLoc>,
    used_names: HashSet<String>,
    name_counters: HashMap<String, u32>,
    temp_counter: u32,
    seq_locals: HashSet<SignalId>,
    inline_comb: Option<InlineCombState>,
    pub(crate) debug: IrModuleDebug,
    loop_indices: Vec<i128>,
}

impl ModuleBuilder {
    #[inline(never)]
    pub(crate) fn new(id: ModuleId, name: String, source_name: String, is_top: bool) -> Box<Self> {
        Box::new(Self {
            id,
            name,
            source_name,
            is_top,
            declared_clocks: Vec::new(),
            param_clocks: HashMap::new(),
            signal_clocks: HashMap::new(),
            signal_timings: BTreeMap::new(),
            next_trigger: 0,
            param_triggers: Vec::new(),
            instance_bindings: BTreeMap::new(),
            clock_ports: HashMap::new(),
            clock_resets: HashMap::new(),
            reset_ports: HashMap::new(),
            gated_ports: HashSet::new(),
            enable_ports: HashMap::new(),
            signal_gates: HashMap::new(),
            signal_divides: HashMap::new(),
            signal_cycle_scales: HashMap::new(),
            local_clocks: HashMap::new(),
            local_clock_resets: HashMap::new(),
            local_clock_scales: HashMap::new(),
            gate_ops: HashMap::new(),
            gate_wires: Vec::new(),
            clock_gates: HashMap::new(),
            stretched_resets: HashMap::new(),
            div_counters: HashMap::new(),
            div_enables: HashMap::new(),
            signal_resets: HashMap::new(),
            reset_syncs: HashMap::new(),
            reg_resets: HashMap::new(),
            ports: Vec::new(),
            interfaces: Vec::new(),
            signals: Vec::new(),
            instances: Vec::new(),
            assigns: Vec::new(),
            whole_assign_idx: HashMap::new(),
            comb_blocks: Vec::new(),
            seq_blocks: Vec::new(),
            implementation: Default::default(),
            properties: Vec::new(),
            property_clock: None,
            pending_seq: Vec::new(),
            pending_seq_locs: HashMap::new(),
            used_names: HashSet::new(),
            name_counters: HashMap::new(),
            temp_counter: 0,
            seq_locals: HashSet::new(),
            inline_comb: None,
            debug: IrModuleDebug::default(),
            loop_indices: Vec::new(),
        })
    }

    /// Reset port name of clock port `port`.
    fn reset_port_name(port: &str, active_low: bool) -> String {
        if active_low {
            format!("{port}_rst_n")
        } else {
            format!("{port}_rst")
        }
    }

    /// Declares a potential clock port `port`, provided by module parameter `param`, with its
    /// reset, and reserves the port names. Ports are only created if the module uses them.
    pub(crate) fn declare_clock_port(
        &mut self,
        port: &str,
        param: &str,
        reset: Option<(IrResetKind, bool)>,
    ) {
        if self.declared_clocks.iter().any(|(p, _)| p == port) {
            return;
        }
        self.used_names.insert(port.to_string());
        if let Some((kind, active_low)) = reset {
            self.used_names.insert(Self::reset_port_name(port, active_low));
            self.clock_resets.insert(port.to_string(), (kind, active_low));
        }
        self.declared_clocks.push((port.to_string(), param.to_string()));
    }

    /// Records that module parameter `param` maps to clock port `port`.
    pub(crate) fn bind_param_clock(&mut self, param: &str, port: &str) {
        self.param_clocks.insert(param.to_string(), port.to_string());
    }

    /// Returns the clock port for module parameter `param`, if any.
    pub(crate) fn clock_port_for_param(&self, param: &str) -> Option<&str> {
        self.param_clocks.get(param).map(String::as_str)
    }

    /// Returns the canonical parameter providing clock port `port`, if any.
    pub(crate) fn param_for_clock_port(&self, port: &str) -> Option<&str> {
        self.declared_clocks
            .iter()
            .find(|(p, _)| p == port)
            .map(|(_, param)| param.as_str())
    }

    /// Associates hardware signal `sig` with clock port `port`.
    pub(crate) fn set_signal_clock(&mut self, sig: SignalId, port: &str) {
        self.signal_clocks.insert(sig, port.to_string());
    }

    /// Allocates a module-local trigger ID (`0, 1, 2, ...`).
    pub(crate) fn alloc_trigger(&mut self) -> u32 {
        let id = self.next_trigger;
        self.next_trigger += 1;
        id
    }

    /// Records the local trigger ID allocated for module `Timing` parameter `param`.
    pub(crate) fn bind_param_trigger(&mut self, param: &str, trigger: u32) {
        self.param_triggers.push((param.to_string(), trigger));
    }

    /// Associates hardware signal `sig` with its concrete [`IrTiming`] (and its clock port if any).
    pub(crate) fn set_signal_timing(&mut self, sig: SignalId, timing: IrTiming) {
        if let Some(port) = timing.clock_port() {
            self.signal_clocks.insert(sig, port.to_string());
        }
        self.signal_timings.insert(sig, timing);
    }

    /// Records caller-side timing bindings for child instance `inst_name`.
    pub(crate) fn add_instance_bindings(
        &mut self,
        inst_name: &str,
        bindings: Vec<IrTimingBinding>,
    ) {
        if !bindings.is_empty() {
            self.instance_bindings.insert(inst_name.to_string(), bindings);
        }
    }

    /// Infers the concrete [`IrTiming`] of an IR expression by joining its referenced signals.
    pub(crate) fn expr_timing(&self, expr: &Expr) -> Option<IrTiming> {
        fn join_opt(a: Option<IrTiming>, b: Option<IrTiming>) -> Option<IrTiming> {
            match (a, b) {
                (None, x) | (x, None) => x,
                (Some(IrTiming::Constant), Some(x)) | (Some(x), Some(IrTiming::Constant)) => Some(x),
                (Some(IrTiming::Dynamic { clock }), _) | (_, Some(IrTiming::Dynamic { clock })) => {
                    Some(IrTiming::Dynamic { clock })
                }
                (
                    Some(IrTiming::SingleCycle {
                        trigger: t1,
                        offset: o1,
                        clock: c1,
                    }),
                    Some(IrTiming::SingleCycle {
                        trigger: t2,
                        offset: o2,
                        clock: c2,
                    }),
                ) => {
                    if t1 == t2 && o1 == o2 && c1 == c2 {
                        Some(IrTiming::SingleCycle {
                            trigger: t1,
                            offset: o1,
                            clock: c1,
                        })
                    } else {
                        Some(IrTiming::Dynamic { clock: c1 })
                    }
                }
            }
        }
        match expr {
            Expr::Const(_) => Some(IrTiming::Constant),
            Expr::Signal { id, .. } => self.signal_timings.get(id).cloned().or_else(|| {
                self.signal_clocks
                    .get(id)
                    .map(|c| IrTiming::Dynamic { clock: c.clone() })
            }),
            Expr::Unary { operand, .. }
            | Expr::Slice { operand, .. }
            | Expr::Repeat { operand, .. }
            | Expr::ZeroExtend { operand, .. }
            | Expr::SignExtend { operand, .. } => self.expr_timing(operand),
            Expr::Binary { lhs, rhs, .. } => {
                join_opt(self.expr_timing(lhs), self.expr_timing(rhs))
            }
            Expr::Mux {
                cond,
                then_val,
                else_val,
                ..
            } => join_opt(
                join_opt(self.expr_timing(cond), self.expr_timing(then_val)),
                self.expr_timing(else_val),
            ),
            Expr::Concat { parts, .. } => {
                let mut timing = Some(IrTiming::Constant);
                for part in parts {
                    timing = join_opt(timing, self.expr_timing(part));
                }
                timing
            }
            Expr::Select {
                index, elements, ..
            } => elements
                .iter()
                .fold(self.expr_timing(index), |acc, e| {
                    join_opt(acc, self.expr_timing(e))
                }),
        }
    }

    /// Infers the clock port of an IR expression from the signals it references.
    pub(crate) fn expr_clock_port(&self, expr: &Expr) -> Option<String> {
        match expr {
            Expr::Signal { id, .. } => self.signal_clocks.get(id).cloned(),
            Expr::Const(_) => None,
            Expr::Unary { operand, .. }
            | Expr::Slice { operand, .. }
            | Expr::Repeat { operand, .. }
            | Expr::ZeroExtend { operand, .. }
            | Expr::SignExtend { operand, .. } => self.expr_clock_port(operand),
            Expr::Binary { lhs, rhs, .. } => {
                self.expr_clock_port(lhs).or_else(|| self.expr_clock_port(rhs))
            }
            Expr::Mux {
                cond,
                then_val,
                else_val,
                ..
            } => self
                .expr_clock_port(cond)
                .or_else(|| self.expr_clock_port(then_val))
                .or_else(|| self.expr_clock_port(else_val)),
            Expr::Concat { parts, .. } => parts.iter().find_map(|p| self.expr_clock_port(p)),
            Expr::Select {
                index, elements, ..
            } => self
                .expr_clock_port(index)
                .or_else(|| elements.iter().find_map(|e| self.expr_clock_port(e))),
        }
    }

    /// Evaluates a constant IR expression (including unary/binary/mux/select ops and references
    /// to constant wires in `self.assigns`) into a [`BitConst`].
    pub(crate) fn eval_const_expr(&self, expr: &Expr) -> Option<BitConst> {
        let mut visiting = HashSet::new();
        let mut memo = HashMap::new();
        let folded = self.eval_and_fold_const(expr, &mut visiting, &mut memo);
        neo_ir::fold_const_expr(&folded).or_else(|| crate::eval::eval_const_bits(&folded))
    }

    fn eval_and_fold_const(
        &self,
        expr: &Expr,
        visiting: &mut HashSet<SignalId>,
        memo: &mut HashMap<SignalId, Expr>,
    ) -> Expr {
        let fold_node = |e: Expr| -> Expr {
            if let Some(c) = neo_ir::fold_const_expr(&e).or_else(|| crate::eval::eval_const_bits(&e))
            {
                Expr::Const(c)
            } else {
                e
            }
        };
        match expr {
            Expr::Const(_) => expr.clone(),
            Expr::Signal { id, .. } => {
                if let Some(cached) = memo.get(id) {
                    return cached.clone();
                }
                if !visiting.insert(*id) {
                    return expr.clone();
                }
                let res = if let Some(&Some(idx)) = self.whole_assign_idx.get(id) {
                    let evaluated = self.eval_and_fold_const(&self.assigns[idx].rhs, visiting, memo);
                    let folded = fold_node(evaluated);
                    if matches!(folded, Expr::Const(_)) || expr_node_count(&folded, 17) <= 16 {
                        folded
                    } else {
                        expr.clone()
                    }
                } else {
                    expr.clone()
                };
                visiting.remove(id);
                memo.insert(*id, res.clone());
                res
            }
            Expr::Unary { op, operand, width } => {
                let sub = self.eval_and_fold_const(operand, visiting, memo);
                fold_node(Expr::Unary {
                    op: *op,
                    operand: Box::new(sub),
                    width: *width,
                })
            }
            Expr::Slice { operand, hi, lo } => {
                let sub = self.eval_and_fold_const(operand, visiting, memo);
                fold_node(Expr::Slice {
                    operand: Box::new(sub),
                    hi: *hi,
                    lo: *lo,
                })
            }
            Expr::Repeat {
                operand,
                count,
                width,
            } => {
                let sub = self.eval_and_fold_const(operand, visiting, memo);
                fold_node(Expr::Repeat {
                    operand: Box::new(sub),
                    count: *count,
                    width: *width,
                })
            }
            Expr::ZeroExtend { operand, width } => {
                let sub = self.eval_and_fold_const(operand, visiting, memo);
                fold_node(Expr::ZeroExtend {
                    operand: Box::new(sub),
                    width: *width,
                })
            }
            Expr::SignExtend { operand, width } => {
                let sub = self.eval_and_fold_const(operand, visiting, memo);
                fold_node(Expr::SignExtend {
                    operand: Box::new(sub),
                    width: *width,
                })
            }
            Expr::Binary {
                op,
                lhs,
                rhs,
                width,
            } => {
                let l = self.eval_and_fold_const(lhs, visiting, memo);
                let r = self.eval_and_fold_const(rhs, visiting, memo);
                fold_node(Expr::Binary {
                    op: *op,
                    lhs: Box::new(l),
                    rhs: Box::new(r),
                    width: *width,
                })
            }
            Expr::Concat { parts, width } => {
                let folded_parts = parts
                    .iter()
                    .map(|p| self.eval_and_fold_const(p, visiting, memo))
                    .collect();
                fold_node(Expr::Concat {
                    parts: folded_parts,
                    width: *width,
                })
            }
            Expr::Mux {
                cond,
                then_val,
                else_val,
                width,
            } => {
                let c = self.eval_and_fold_const(cond, visiting, memo);
                if let Expr::Const(ref bc) = c
                    && let Some(cv) = bc.as_u128()
                {
                    let taken = if cv != 0 { then_val } else { else_val };
                    return self.eval_and_fold_const(taken, visiting, memo);
                }
                let t = self.eval_and_fold_const(then_val, visiting, memo);
                let e = self.eval_and_fold_const(else_val, visiting, memo);
                fold_node(Expr::Mux {
                    cond: Box::new(c),
                    then_val: Box::new(t),
                    else_val: Box::new(e),
                    width: *width,
                })
            }
            Expr::Select {
                index,
                elements,
                default_zero,
                width,
            } => {
                let idx = self.eval_and_fold_const(index, visiting, memo);
                if let Expr::Const(ref ic) = idx
                    && let Some(iv) = ic.as_u128()
                {
                    if let Ok(i) = usize::try_from(iv)
                        && i < elements.len()
                    {
                        return self.eval_and_fold_const(&elements[i], visiting, memo);
                    }
                    if *default_zero {
                        return Expr::Const(BitConst::zero(*width));
                    }
                    return expr.clone();
                }
                let elems = elements
                    .iter()
                    .map(|el| self.eval_and_fold_const(el, visiting, memo))
                    .collect();
                fold_node(Expr::Select {
                    index: Box::new(idx),
                    elements: elems,
                    default_zero: *default_zero,
                    width: *width,
                })
            }
        }
    }

    fn push_signal(&mut self, name: &str, kind: SignalKind, hw_type: HwType) -> SignalId {
        let id = SignalId(self.signals.len() as u32);
        self.used_names.insert(name.to_string());
        self.signals.push(IrSignal {
            id,
            name: name.to_string(),
            kind,
            width: hw_type.width(),
            hw_type,
        });
        id
    }

    /// Registers an internal clock wire (or child clock output wire) so `ensure_clock_port`
    /// returns it instead of creating a module clock input port.
    pub(crate) fn register_local_clock(&mut self, name: &str, sig: SignalId, cycle_scale: u64) {
        self.local_clocks.insert(name.to_string(), sig);
        self.local_clock_scales.insert(name.to_string(), cycle_scale);
    }

    /// Whether `port` refers to a clock generated or received locally inside this module
    /// rather than one of this module's own clock input parameters.
    pub(crate) fn is_local_clock(&self, port: &str) -> bool {
        self.local_clocks.contains_key(port)
    }

    /// Records the intrinsic active-high reset `(rst_sig, kind)` for local clock `name`.
    pub(crate) fn register_local_clock_reset(
        &mut self,
        name: &str,
        rst_sig: SignalId,
        kind: IrResetKind,
    ) {
        self.local_clock_resets
            .insert(name.to_string(), (rst_sig, kind));
    }

    /// Returns the clock signal for `port`: an internal local clock if registered, or else an
    /// input clock port (created on first use).
    pub(crate) fn ensure_clock_port(&mut self, port: &str) -> SignalId {
        if let Some(&id) = self.local_clocks.get(port) {
            return id;
        }
        if let Some(&id) = self.clock_ports.get(port) {
            return id;
        }
        if !self.declared_clocks.iter().any(|(p, _)| p == port) {
            self.declared_clocks.push((port.to_string(), port.to_string()));
        }
        let id = self.push_signal(port, SignalKind::PortInput, HwType::Clock);
        self.clock_ports.insert(port.to_string(), id);
        id
    }

    /// Returns the active-high reset of clock `port` and its kind, creating the reset port on
    /// first use, or `None` if the clock has no reset.
    pub(crate) fn ensure_reset(&mut self, port: &str) -> Option<(SignalId, IrResetKind)> {
        if let Some(&res) = self.local_clock_resets.get(port) {
            return Some(res);
        }
        let &(kind, active_low) = self.clock_resets.get(port)?;
        if let Some((sig, _)) = self.reset_ports.get(port) {
            return Some((*sig, kind));
        }
        let port_name = Self::reset_port_name(port, active_low);
        let port_sig = self.push_signal(&port_name, SignalKind::PortInput, HwType::Bits { width: 1 });
        let active_high = if active_low {
            // `@top` active-low reset: invert at the port. Use `add_signal` so a user port
            // named `{port}_rst` cannot collide with the internal inverted wire.
            let wire = self.add_signal(&format!("{port}_rst"), SignalKind::Wire, HwType::Bits { width: 1 });
            self.push_assign_raw(IrAssign {
                lhs: LValue::Whole { signal: wire },
                rhs: Expr::Unary {
                    op: UnaryOp::BitNot,
                    operand: Box::new(Expr::Signal {
                        id: port_sig,
                        width: 1,
                    }),
                    width: 1,
                },
            });
            wire
        } else {
            port_sig
        };
        self.reset_ports.insert(
            port.to_string(),
            (
                active_high,
                IrPort {
                    signal: port_sig,
                    name: port_name,
                    dir: PortDir::Input,
                },
            ),
        );
        Some((active_high, kind))
    }

    /// Records that the caller passes a gated clock for clock port `port`.
    pub(crate) fn mark_gated_port(&mut self, port: &str) {
        self.gated_ports.insert(port.to_string());
    }

    /// Whether the caller passes a gated clock for clock port `port`.
    pub(crate) fn is_gated_port(&self, port: &str) -> bool {
        self.gated_ports.contains(port)
    }

    /// Returns the generated enable input of gated clock port `port`, creating it on first use.
    fn ensure_port_enable(&mut self, port: &str) -> SignalId {
        if let Some(p) = self.enable_ports.get(port) {
            return p.signal;
        }
        let name = self.alloc_unique_name(&format!("{port}_en"));
        let sig = self.push_signal(&name, SignalKind::PortInput, HwType::Bits { width: 1 });
        self.enable_ports.insert(
            port.to_string(),
            IrPort {
                signal: sig,
                name,
                dir: PortDir::Input,
            },
        );
        sig
    }

    /// The 1-bit enable of `clock`, or `None` if it is neither gated nor divided.
    pub(crate) fn clock_enable(&mut self, clock: &ElabClock) -> Option<SignalId> {
        let outer = match clock.gate {
            Some(sig) => Some(sig),
            None if self.is_gated_port(&clock.port) => Some(self.ensure_port_enable(&clock.port)),
            None => None,
        };
        let (k, p) = clock.divide;
        if k > 1 {
            Some(self.ensure_divider_enable(clock, outer, k, p))
        } else {
            outer
        }
    }

    /// Combines two 1-bit gate/enable signals via `BitAnd` (`is_or = false`) or `BitOr` (`true`),
    /// deduplicating the resulting wire.
    fn gate_bin_signal(&mut self, is_or: bool, port: &str, a: SignalId, b: SignalId) -> SignalId {
        let key = (is_or, a, b);
        if let Some(&sig) = self.gate_ops.get(&key) {
            return sig;
        }
        let wire_prefix = if is_or {
            format!("_{port}_gate_rst_")
        } else {
            format!("_{port}_gate_")
        };
        let wire = self.add_temp_wire(&wire_prefix, HwType::Bits { width: 1 });
        self.debug.signal_notes.insert(
            wire,
            if is_or {
                format!("clock gate reset override for {port}")
            } else {
                format!("clock gate for {port}")
            },
        );
        let bit = |id| Expr::Signal { id, width: 1 };
        self.push_assign_raw(IrAssign {
            lhs: LValue::Whole { signal: wire },
            rhs: Expr::Binary {
                op: if is_or {
                    neo_ir::BinaryOp::BitOr
                } else {
                    neo_ir::BinaryOp::BitAnd
                },
                lhs: Box::new(bit(a)),
                rhs: Box::new(bit(b)),
                width: 1,
            },
        });
        self.gate_ops.insert(key, wire);
        wire
    }

    /// Emits or reuses a `neo_clock_gate` instance deriving a real `HwType::Clock` wire from
    /// `clock`'s source port and enable (ORed with sync reset per §4.6 of the clocks spec).
    pub(crate) fn ensure_clock_gate_net(
        &mut self,
        clock: &ElabClock,
        gate_mod_id: ModuleId,
    ) -> ElabClock {
        let Some(raw_en) = self.clock_enable(clock) else {
            return ElabClock {
                divide: (1, 0),
                ..clock.clone()
            };
        };
        let src_clk_sig = self.ensure_clock_port(&clock.port);
        let rst_info = self.clock_reset(clock);
        let effective_en = match rst_info {
            Some((rst_sig, IrResetKind::Sync)) => {
                self.gate_bin_signal(true, &clock.port, raw_en, rst_sig)
            }
            _ => raw_en,
        };
        let key = (clock.port.clone(), effective_en, rst_info);
        let (gclk_name, _) = if let Some(cached) = self.clock_gates.get(&key) {
            cached.clone()
        } else {
            let gclk_sig = self.add_synthetic_signal(
                &format!("_{}_gclk", clock.port),
                SignalKind::Wire,
                HwType::Clock,
            );
            let gclk_name = self
                .signal_name(gclk_sig)
                .expect("just allocated gclk signal")
                .to_string();
            self.set_signal_note(gclk_sig, format!("clock-mode derived clock for {}", clock.port));
            self.register_local_clock(&gclk_name, gclk_sig, clock.cycle_scale);
            if let Some((rst_sig, kind)) = rst_info {
                self.register_local_clock_reset(&gclk_name, rst_sig, kind);
            }
            let inst_name = self.alloc_unique_name(&format!("_cg_{}", clock.port));
            self.add_instance(
                &inst_name,
                gate_mod_id,
                vec![
                    ("clk".to_string(), src_clk_sig),
                    ("en".to_string(), effective_en),
                    ("gclk".to_string(), gclk_sig),
                ],
            );
            self.clock_gates.insert(key, (gclk_name.clone(), gclk_sig));
            (gclk_name, gclk_sig)
        };
        ElabClock {
            port: gclk_name,
            param: clock.param.clone(),
            reset: clock.reset.map(|(k, _)| (k, false)),
            gated: false,
            gate: None,
            divide: (1, 0),
            cycle_scale: clock.cycle_scale,
            reset_signal: clock.reset_signal,
        }
    }

    /// Stretches a single-cycle active-high synchronous reset on `src_port` across `factor`
    /// source cycles (§5.3) so a divided external PLL clock sees at least one active edge.
    pub(crate) fn ensure_sync_reset_stretcher(
        &mut self,
        src_port: &str,
        src_rst: SignalId,
        factor: u64,
    ) -> SignalId {
        if factor <= 1 {
            return src_rst;
        }
        let key = (src_port.to_string(), src_rst, factor);
        if let Some(&sig) = self.stretched_resets.get(&key) {
            return sig;
        }
        self.ensure_clock_port(src_port);
        let w = (64 - factor.leading_zeros()).max(1);
        let cnt = self.add_synthetic_signal(
            &format!("_{src_port}_rst_stretch_cnt"),
            SignalKind::Reg,
            HwType::Bits { width: w },
        );
        self.set_signal_timing(
            cnt,
            IrTiming::Dynamic {
                clock: src_port.to_string(),
            },
        );
        self.set_signal_note(
            cnt,
            format!("sync reset stretch counter (x{factor}) on {src_port}"),
        );
        let cnt_expr = Expr::Signal { id: cnt, width: w };
        let rst_expr = Expr::Signal {
            id: src_rst,
            width: 1,
        };
        let zero = Expr::Const(BitConst::zero(w));
        let one = Expr::Const(BitConst::from_u64(1, w));
        let hold = Expr::Const(BitConst::from_u64(factor, w));
        let cnt_nz = Expr::Binary {
            op: neo_ir::BinaryOp::Neq,
            lhs: Box::new(cnt_expr.clone()),
            rhs: Box::new(zero),
            width: 1,
        };
        let cnt_dec = Expr::Binary {
            op: neo_ir::BinaryOp::Sub,
            lhs: Box::new(cnt_expr),
            rhs: Box::new(one),
            width: w,
        };
        self.push_seq_block(
            src_port,
            ClockEdge::Posedge,
            None,
            vec![Stmt::If {
                cond: rst_expr.clone(),
                then_stmts: vec![Stmt::Assign {
                    lhs: LValue::Whole { signal: cnt },
                    rhs: hold,
                }],
                else_stmts: vec![Stmt::If {
                    cond: cnt_nz.clone(),
                    then_stmts: vec![Stmt::Assign {
                        lhs: LValue::Whole { signal: cnt },
                        rhs: cnt_dec,
                    }],
                    else_stmts: Vec::new(),
                }],
            }],
        );
        let out = self.add_synthetic_signal(
            &format!("_{src_port}_rst_stretched"),
            SignalKind::Wire,
            HwType::Bits { width: 1 },
        );
        self.set_signal_note(
            out,
            format!("stretched sync reset (x{factor}) from {src_port}"),
        );
        self.push_assign_raw(IrAssign {
            lhs: LValue::Whole { signal: out },
            rhs: Expr::Binary {
                op: neo_ir::BinaryOp::BitOr,
                lhs: Box::new(rst_expr),
                rhs: Box::new(cnt_nz),
                width: 1,
            },
        });
        self.stretched_resets.insert(key, out);
        out
    }

    /// Lazily creates or reuses an enable-mode divider counter for `(port, outer_en, rst_sig, k)`
    /// and a phase-enable wire for `(cnt, p)`, returning `phase_en` (ANDed with `outer_en` if any).
    pub(crate) fn ensure_divider_enable(
        &mut self,
        clock: &ElabClock,
        outer_en: Option<SignalId>,
        k: u64,
        p: u64,
    ) -> SignalId {
        self.ensure_clock_port(&clock.port);
        let w = (64 - (k - 1).leading_zeros()).max(1);
        let rst = self.clock_reset(clock);
        let rst_sig = rst.map(|(s, _)| s);
        let cnt_key = (clock.port.clone(), outer_en, rst_sig, k);
        let cnt = if let Some(&existing) = self.div_counters.get(&cnt_key) {
            existing
        } else {
            let sig = self.add_synthetic_signal(
                &format!("_{}_div{k}_cnt", clock.port),
                SignalKind::Reg,
                HwType::Bits { width: w },
            );
            self.set_signal_timing(
                sig,
                IrTiming::Dynamic {
                    clock: clock.port.clone(),
                },
            );
            self.set_signal_note(sig, format!("clock divider counter for {} / {k}", clock.port));
            if let Some((rs, rk)) = rst {
                self.set_reg_reset_explicit(
                    sig,
                    &clock.port,
                    rs,
                    rk,
                    vec![Stmt::Assign {
                        lhs: LValue::Whole { signal: sig },
                        rhs: Expr::Const(BitConst::zero(w)),
                    }],
                );
            }
            let cnt_expr = Expr::Signal { id: sig, width: w };
            let update_stmt = if k == 2 {
                Stmt::Assign {
                    lhs: LValue::Whole { signal: sig },
                    rhs: Expr::Unary {
                        op: UnaryOp::BitNot,
                        operand: Box::new(cnt_expr),
                        width: 1,
                    },
                }
            } else {
                let next_expr = Expr::Binary {
                    op: neo_ir::BinaryOp::Add,
                    lhs: Box::new(cnt_expr.clone()),
                    rhs: Box::new(Expr::Const(BitConst::from_u64(1, w))),
                    width: w,
                };
                if k.is_power_of_two() {
                    Stmt::Assign {
                        lhs: LValue::Whole { signal: sig },
                        rhs: next_expr,
                    }
                } else {
                    Stmt::If {
                        cond: Expr::Binary {
                            op: neo_ir::BinaryOp::Eq,
                            lhs: Box::new(cnt_expr),
                            rhs: Box::new(Expr::Const(BitConst::from_u64(k - 1, w))),
                            width: 1,
                        },
                        then_stmts: vec![Stmt::Assign {
                            lhs: LValue::Whole { signal: sig },
                            rhs: Expr::Const(BitConst::zero(w)),
                        }],
                        else_stmts: vec![Stmt::Assign {
                            lhs: LValue::Whole { signal: sig },
                            rhs: next_expr,
                        }],
                    }
                }
            };
            self.push_seq_block(&clock.port, ClockEdge::Posedge, outer_en, vec![update_stmt]);
            self.div_counters.insert(cnt_key, sig);
            sig
        };

        let phase_en = if let Some(&existing) = self.div_enables.get(&(cnt, p)) {
            existing
        } else {
            let wire = self.add_synthetic_signal(
                &format!("_{}_div{k}_p{p}_en", clock.port),
                SignalKind::Wire,
                HwType::Bits { width: 1 },
            );
            self.set_signal_timing(
                wire,
                IrTiming::Dynamic {
                    clock: clock.port.clone(),
                },
            );
            self.set_signal_note(
                wire,
                format!("clock divider enable for {} / {k} phase {p}", clock.port),
            );
            let cnt_expr = Expr::Signal { id: cnt, width: w };
            let rhs = if k == 2 && p == 0 {
                Expr::Unary {
                    op: UnaryOp::BitNot,
                    operand: Box::new(cnt_expr),
                    width: 1,
                }
            } else if k == 2 && p == 1 {
                cnt_expr
            } else {
                Expr::Binary {
                    op: neo_ir::BinaryOp::Eq,
                    lhs: Box::new(cnt_expr),
                    rhs: Box::new(Expr::Const(BitConst::from_u64(p, w))),
                    width: 1,
                }
            };
            self.push_assign_raw(IrAssign {
                lhs: LValue::Whole { signal: wire },
                rhs,
            });
            self.div_enables.insert((cnt, p), wire);
            wire
        };

        match outer_en {
            Some(oe) => self.gate_bin_signal(false, &clock.port, oe, phase_en),
            None => phase_en,
        }
    }

    /// The gate signal of `source.gate(en)`: `en`, or `en` and the enable of `source` when
    /// `source` is itself gated or divided.
    pub(crate) fn gate_signal(&mut self, source: &ElabClock, en: SignalId) -> SignalId {
        let Some(outer) = self.clock_enable(source) else {
            return en;
        };
        self.gate_bin_signal(false, &source.port, outer, en)
    }

    /// A 1-bit signal carrying gate enable `expr`: the signal itself, or a wire assigned it
    /// (one per distinct expression).
    pub(crate) fn gate_enable_signal(&mut self, expr: Expr) -> SignalId {
        if let Expr::Signal { id, width: 1 } = expr {
            return id;
        }
        if let Some((_, sig)) = self.gate_wires.iter().find(|(e, _)| *e == expr) {
            return *sig;
        }
        let wire = self.add_temp_wire("_gate_en_", HwType::Bits { width: 1 });
        self.push_assign_raw(IrAssign {
            lhs: LValue::Whole { signal: wire },
            rhs: expr.clone(),
        });
        self.gate_wires.push((expr, wire));
        wire
    }

    /// Records the local gate, divider schedule, and cycle scale of `sig`.
    pub(crate) fn set_signal_gate(&mut self, sig: SignalId, clock: Option<&ElabClock>) {
        if let Some(clk) = clock {
            if let Some(gate) = clk.gate {
                self.signal_gates.insert(sig, gate);
            }
            if clk.divide.0 > 1 {
                self.signal_divides.insert(sig, clk.divide);
            }
            if clk.cycle_scale > 1 {
                self.signal_cycle_scales.insert(sig, clk.cycle_scale);
            }
        }
    }

    /// Returns the active-high reset signal and kind of `clock`, creating the reset port on
    /// first use when `clock` uses its own port reset, or returning its synchronized / local reset.
    pub(crate) fn clock_reset(&mut self, clock: &ElabClock) -> Option<(SignalId, IrResetKind)> {
        if let Some(sig) = clock.reset_signal {
            let kind = clock.reset.map(|(k, _)| k).unwrap_or(IrResetKind::Async);
            return Some((sig, kind));
        }
        if let Some(&res) = self.local_clock_resets.get(&clock.port) {
            return Some(res);
        }
        if clock.reset.is_some() {
            return self.ensure_reset(&clock.port);
        }
        None
    }

    /// Records the local synchronized reset of `sig` if it runs on a `withResetFrom` clock.
    pub(crate) fn set_signal_reset(&mut self, sig: SignalId, clock: Option<&ElabClock>) {
        if let Some(clk) = clock
            && let Some(rst_sig) = clk.reset_signal
        {
            let kind = clk.reset.map(|(k, _)| k).unwrap_or(IrResetKind::Async);
            self.signal_resets.insert(sig, (rst_sig, kind));
        }
    }

    /// Creates or returns the cached 2-stage reset synchronizer (asynchronous assert,
    /// synchronous release) clocked on `dst_clock_port` and asserted by `src_reset_sig`.
    pub(crate) fn ensure_reset_synchronizer(
        &mut self,
        dst_clock_port: &str,
        src_reset_sig: SignalId,
    ) -> SignalId {
        let key = (dst_clock_port.to_string(), src_reset_sig);
        if let Some(&sig) = self.reset_syncs.get(&key) {
            return sig;
        }
        self.ensure_clock_port(dst_clock_port);
        let s0 = self.add_synthetic_signal(
            &format!("_{dst_clock_port}_rst_sync_0"),
            SignalKind::Reg,
            HwType::Bits { width: 1 },
        );
        let s1 = self.add_synthetic_signal(
            &format!("_{dst_clock_port}_rst_sync_1"),
            SignalKind::Reg,
            HwType::Bits { width: 1 },
        );
        let timing = IrTiming::Dynamic {
            clock: dst_clock_port.to_string(),
        };
        self.set_signal_timing(s0, timing.clone());
        self.set_signal_timing(s1, timing);
        self.set_signal_note(
            s0,
            "reset synchronizer stage 1/2 (async assert, sync release)".to_string(),
        );
        self.set_signal_note(
            s1,
            "reset synchronizer stage 2/2 (async assert, sync release)".to_string(),
        );
        let one = Expr::Const(BitConst::from_u64(1, 1));
        let zero = Expr::Const(BitConst::zero(1));
        self.set_reg_reset_explicit(
            s0,
            dst_clock_port,
            src_reset_sig,
            IrResetKind::Async,
            vec![Stmt::Assign {
                lhs: LValue::Whole { signal: s0 },
                rhs: one.clone(),
            }],
        );
        self.set_reg_reset_explicit(
            s1,
            dst_clock_port,
            src_reset_sig,
            IrResetKind::Async,
            vec![Stmt::Assign {
                lhs: LValue::Whole { signal: s1 },
                rhs: one,
            }],
        );
        self.push_seq_block(
            dst_clock_port,
            ClockEdge::Posedge,
            None,
            vec![
                Stmt::Assign {
                    lhs: LValue::Whole { signal: s0 },
                    rhs: zero,
                },
                Stmt::Assign {
                    lhs: LValue::Whole { signal: s1 },
                    rhs: Expr::Signal { id: s0, width: 1 },
                },
            ],
        );
        self.reset_syncs.insert(key, s1);
        s1
    }

    /// The clock `Reg(expr)` registers on, given the clock port of `expr`: the local gated or
    /// divided clock its signals share, or else the port's own clock. Mixing values across clocks
    /// of one family falls back to the port's root clock (as the checker's timing join does).
    pub(crate) fn expr_clock(&self, expr: &Expr, port: &str, param: &str) -> ElabClock {
        let mut sigs = Vec::new();
        collect_expr_signals(expr, &mut sigs);
        let mut schedules = sigs
            .iter()
            .filter(|s| self.signal_clocks.get(s).is_some_and(|p| p == port))
            .map(|s| {
                (
                    self.signal_gates.get(s).copied(),
                    self.signal_divides.get(s).copied().unwrap_or((1, 0)),
                )
            });
        let (gate, divide) = match schedules.next() {
            Some(first) if schedules.all(|item| item == first) => first,
            _ => (None, (1, 0)),
        };
        let mut scales = sigs
            .iter()
            .filter(|s| self.signal_clocks.get(s).is_some_and(|p| p == port))
            .map(|s| self.signal_cycle_scales.get(s).copied().unwrap_or(1));
        let cycle_scale = match scales.next() {
            Some(first) if scales.all(|item| item == first) => first,
            Some(_) => 1,
            None => self.local_clock_scales.get(port).copied().unwrap_or(1),
        };
        let mut resets = sigs
            .iter()
            .filter(|s| self.signal_clocks.get(s).is_some_and(|p| p == port))
            .map(|s| self.signal_resets.get(s).copied());
        let first_rst = resets.next().flatten();
        let (reset, reset_signal) = if let Some((rst_sig, kind)) = first_rst
            && resets.all(|r| r == first_rst)
        {
            (Some((kind, false)), Some(rst_sig))
        } else if let Some(&(_, kind)) = self.local_clock_resets.get(port) {
            (Some((kind, false)), None)
        } else {
            (self.clock_resets.get(port).copied(), None)
        };
        ElabClock {
            port: port.to_string(),
            param: param.to_string(),
            reset,
            gated: self.is_gated_port(port) || gate.is_some() || divide.0 > 1,
            gate,
            divide,
            cycle_scale,
            reset_signal,
        }
    }

    /// Records the reset statements of register `sig`, which runs on `clock`.
    pub(crate) fn set_reg_reset(&mut self, sig: SignalId, clock: &ElabClock, stmts: Vec<Stmt>) {
        if !stmts.is_empty() {
            let ovr = clock
                .reset_signal
                .map(|rst_sig| (rst_sig, clock.reset.map(|(k, _)| k).unwrap_or(IrResetKind::Async)));
            self.reg_resets.insert(sig, (clock.port.clone(), ovr, stmts));
        }
    }

    /// Records explicit reset statements for register `sig` using `(rst_sig, kind)` on `port`.
    pub(crate) fn set_reg_reset_explicit(
        &mut self,
        sig: SignalId,
        port: &str,
        rst_sig: SignalId,
        kind: IrResetKind,
        stmts: Vec<Stmt>,
    ) {
        if !stmts.is_empty() {
            self.reg_resets
                .insert(sig, (port.to_string(), Some((rst_sig, kind)), stmts));
        }
    }

    /// Clock ports the module created, as `(port name, providing parameter)`, in port order.
    pub(crate) fn used_clock_ports(&self) -> Vec<(String, String)> {
        self.declared_clocks
            .iter()
            .filter(|(p, _)| self.clock_ports.contains_key(p))
            .cloned()
            .collect()
    }

    /// Reset ports the module created, as `(reset port name, providing parameter)`.
    pub(crate) fn used_reset_ports(&self) -> Vec<(String, String)> {
        self.declared_clocks
            .iter()
            .filter_map(|(p, param)| {
                self.reset_ports
                    .get(p)
                    .map(|(_, port)| (port.name.clone(), param.clone()))
            })
            .collect()
    }

    pub(crate) fn alloc_unique_name(&mut self, base: &str) -> String {
        if self.used_names.insert(base.to_string()) {
            return base.to_string();
        }
        let counter = self.name_counters.entry(base.to_string()).or_insert(1);
        loop {
            let cand = format!("{base}_{}", *counter);
            *counter += 1;
            if self.used_names.insert(cand.clone()) {
                return cand;
            }
        }
    }

    pub(crate) fn add_port(&mut self, name: &str, dir: PortDir, hw_type: HwType) -> SignalId {
        let kind = match dir {
            PortDir::Input => SignalKind::PortInput,
            PortDir::Output => SignalKind::PortOutput,
        };
        let sig_id = self.push_signal(name, kind, hw_type);
        self.ports.push(IrPort {
            signal: sig_id,
            name: name.to_string(),
            dir,
        });
        sig_id
    }

    pub(crate) fn add_interface_meta(&mut self, meta: InterfacePortMeta) {
        self.interfaces.push(meta);
    }

    pub(crate) fn add_signal(
        &mut self,
        base_name: &str,
        kind: SignalKind,
        hw_type: HwType,
    ) -> SignalId {
        let unique = self.alloc_unique_name(base_name);
        let id = SignalId(self.signals.len() as u32);
        let width = hw_type.width();
        self.signals.push(IrSignal {
            id,
            name: unique,
            kind,
            width,
            hw_type,
        });
        id
    }

    pub(crate) fn add_synthetic_signal(
        &mut self,
        base_name: &str,
        kind: SignalKind,
        hw_type: HwType,
    ) -> SignalId {
        let id = self.add_signal(base_name, kind, hw_type);
        self.debug.synthetic_signals.insert(id);
        id
    }

    pub(crate) fn push_loop_index(&mut self, val: i128) {
        self.loop_indices.push(val);
    }

    pub(crate) fn pop_loop_index(&mut self) {
        self.loop_indices.pop();
    }

    pub(crate) fn loop_suffixed_name(&self, base: &str) -> String {
        if self.loop_indices.is_empty() {
            return base.to_string();
        }
        let mut out = base.to_string();
        for &idx in &self.loop_indices {
            out.push('_');
            if idx < 0 {
                out.push('n');
                out.push_str(&idx.unsigned_abs().to_string());
            } else {
                out.push_str(&idx.to_string());
            }
        }
        out
    }

    pub(crate) fn signal_name(&self, id: SignalId) -> Option<&str> {
        self.signals.get(id.0 as usize).map(|s| s.name.as_str())
    }

    pub(crate) fn signal_hw_type(&self, id: SignalId) -> Option<&HwType> {
        self.signals.get(id.0 as usize).map(|s| &s.hw_type)
    }

    pub(crate) fn set_spec_summary(&mut self, summary: String) {
        if !summary.is_empty() {
            self.debug.spec_summary = Some(summary);
        }
    }

    pub(crate) fn set_signal_loc(&mut self, id: SignalId, loc: IrLoc) {
        self.debug.signal_locs.entry(id).or_insert(loc);
    }

    pub(crate) fn set_signal_note(&mut self, id: SignalId, note: String) {
        self.debug.signal_notes.entry(id).or_insert(note);
    }

    pub(crate) fn set_instance_loc(&mut self, inst_name: &str, loc: IrLoc) {
        self.debug
            .instance_locs
            .entry(inst_name.to_string())
            .or_insert(loc);
    }

    pub(crate) fn set_assign_loc(&mut self, sig: SignalId, loc: IrLoc) {
        self.debug.assign_locs.entry(sig).or_insert(loc);
    }

    pub(crate) fn comb_block_count(&self) -> usize {
        self.comb_blocks.len()
    }

    pub(crate) fn set_comb_loc(&mut self, block_idx: usize, loc: IrLoc) {
        self.debug.comb_locs.entry(block_idx).or_insert(loc);
    }

    pub(crate) fn set_seq_loc(&mut self, clock_port: &str, edge: ClockEdge, loc: IrLoc) {
        self.pending_seq_locs
            .entry((clock_port.to_string(), edge))
            .or_insert(loc);
    }

    pub(crate) fn set_masked_case_patterns(&mut self, sig: SignalId, patterns: Vec<String>) {
        if !patterns.is_empty() {
            self.debug
                .masked_case_patterns
                .entry(sig)
                .or_insert(patterns);
        }
    }

    fn add_temp_signal(&mut self, prefix: &str, kind: SignalKind, hw_type: HwType) -> SignalId {
        loop {
            let cand = format!("{prefix}{}", self.temp_counter);
            self.temp_counter += 1;
            if self.used_names.insert(cand.clone()) {
                let id = SignalId(self.signals.len() as u32);
                let width = hw_type.width();
                self.signals.push(IrSignal {
                    id,
                    name: cand,
                    kind,
                    width,
                    hw_type,
                });
                self.debug.synthetic_signals.insert(id);
                return id;
            }
        }
    }

    pub(crate) fn add_temp_wire(&mut self, prefix: &str, hw_type: HwType) -> SignalId {
        self.add_temp_signal(prefix, SignalKind::Wire, hw_type)
    }

    pub(crate) fn add_temp_reg(&mut self, prefix: &str, hw_type: HwType) -> SignalId {
        self.add_temp_signal(prefix, SignalKind::Reg, hw_type)
    }

    pub(crate) fn mark_seq_local(&mut self, id: SignalId) {
        self.seq_locals.insert(id);
    }

    pub(crate) fn is_seq_local(&self, id: SignalId) -> bool {
        self.seq_locals.contains(&id)
    }

    pub(crate) fn signal_width(&self, id: SignalId) -> u32 {
        self.signals
            .get(id.0 as usize)
            .map_or(0, |s| s.width)
    }

    pub(crate) fn add_instance(
        &mut self,
        name: &str,
        module: ModuleId,
        connections: Vec<(String, SignalId)>,
    ) {
        self.instances.push(IrInstance {
            name: name.to_string(),
            module,
            connections,
        });
    }

    pub(crate) fn push_assign_raw(&mut self, assign: IrAssign) {
        let idx = self.assigns.len();
        let sig = assign.lhs.signal();
        let is_whole = matches!(assign.lhs, LValue::Whole { .. });
        self.whole_assign_idx
            .entry(sig)
            .and_modify(|slot| *slot = None)
            .or_insert(if is_whole { Some(idx) } else { None });
        self.assigns.push(assign);
    }

    pub(crate) fn push_assign(&mut self, lhs: LValue, rhs: Expr) {
        if rhs.width() == 0 {
            return;
        }
        if let LValue::Slice { width: 0, .. } = lhs {
            return;
        }
        self.push_assign_raw(IrAssign { lhs, rhs });
    }

    pub(crate) fn push_comb_block(&mut self, name: Option<String>, stmts: Vec<Stmt>) {
        if !stmts.is_empty() {
            self.comb_blocks.push(IrCombBlock { name, stmts });
        }
    }

    pub(crate) fn has_inline_comb(&self) -> bool {
        self.inline_comb.is_some()
    }

    pub(crate) fn begin_inline_comb(&mut self) -> Option<InlineCombState> {
        self.inline_comb.replace(InlineCombState::default())
    }

    pub(crate) fn end_inline_comb(&mut self, prev: Option<InlineCombState>) -> InlineCombState {
        let cur = self.inline_comb.take().unwrap_or_default();
        self.inline_comb = prev;
        cur
    }

    pub(crate) fn take_inline_comb_pending(&mut self) -> Vec<Stmt> {
        self.inline_comb
            .as_mut()
            .map_or_default(|ic| std::mem::take(&mut ic.pending))
    }

    pub(crate) fn restore_inline_comb_pending(&mut self, saved: Vec<Stmt>) {
        if let Some(ref mut ic) = self.inline_comb {
            ic.pending = saved;
        }
    }

    pub(crate) fn add_inline_comb_default_zero(&mut self, sig: SignalId, width: u32) {
        if width > 0
            && let Some(ref mut ic) = self.inline_comb
        {
            ic.preamble.push(Stmt::Assign {
                lhs: LValue::Whole { signal: sig },
                rhs: Expr::Const(BitConst::zero(width)),
            });
        }
    }

    pub(crate) fn push_inline_comb_stmts(&mut self, stmts: Vec<Stmt>) {
        if let Some(ref mut ic) = self.inline_comb {
            ic.pending.extend(stmts);
        } else {
            self.push_comb_block(None, stmts);
        }
    }

    pub(crate) fn drain_inline_comb(&mut self, out_stmts: &mut Vec<Stmt>) {
        if let Some(ref mut ic) = self.inline_comb {
            out_stmts.append(&mut ic.pending);
        }
    }

    /// Queues sequential register updates clocked by `clock_port`. Merging by `(clock, edge)`,
    /// register promotion, and splitting reset vs. unreset registers/slices happen in `finalize`.
    ///
    /// On a gated clock (`enable` is its 1-bit enable), the updates are made only on edges where
    /// `enable` is 1. Resets are not gated.
    pub(crate) fn push_seq_block(
        &mut self,
        clock_port: &str,
        edge: ClockEdge,
        enable: Option<SignalId>,
        stmts: Vec<Stmt>,
    ) {
        if stmts.is_empty() {
            return;
        }
        self.ensure_clock_port(clock_port);
        let stmts = match enable {
            Some(en) => vec![Stmt::If {
                cond: Expr::Signal { id: en, width: 1 },
                then_stmts: stmts,
                else_stmts: Vec::new(),
            }],
            None => stmts,
        };
        self.pending_seq
            .push((clock_port.to_string(), edge, stmts));
    }

    /// Finalizes the module:
    /// 1. Merges `seq` blocks on the same `(clock_port, edge)` (preventing duplicate resets when
    ///    disjoint fields/elements of a register are written in separate `seq` blocks),
    /// 2. Promotes `PortOutput` / `Wire` signals written in `seq` (or reset-only dead-branch
    ///    registers) to `SignalKind::Reg`, splitting partially-reset registers (e.g., tag-only
    ///    unions) into separate reset and unreset backing `Reg` signals,
    /// 3. Splits each `(clock, edge)` group into a reset `IrSeqBlock` and an unreset `IrSeqBlock`.
    #[inline(never)]
    pub(crate) fn finalize(mut self: Box<Self>) -> FinalizedModule {
        // 1. Group pending sequential statements by `(clock_port, edge)` in first-seen order.
        let mut groups: Vec<(String, ClockEdge, Vec<Stmt>)> = Vec::new();
        let mut group_idx: HashMap<(String, ClockEdge), usize> = HashMap::new();
        for (clock_port, edge, stmts) in std::mem::take(&mut self.pending_seq) {
            if let Some(&idx) = group_idx.get(&(clock_port.clone(), edge)) {
                groups[idx].2.extend(stmts);
            } else {
                let idx = groups.len();
                group_idx.insert((clock_port.clone(), edge), idx);
                groups.push((clock_port, edge, stmts));
            }
        }

        // Collect all signals written in sequential blocks (and their bit ranges).
        let mut seq_writes: BTreeMap<SignalId, Vec<(u32, u32)>> = BTreeMap::new();
        for (_, _, stmts) in &groups {
            collect_stmt_writes(stmts, &self.signals, &mut seq_writes);
        }

        // Process register resets in deterministic SignalId order:
        // - Ensure dead-branch reset registers still get a `(clock_port, Posedge)` group and
        //   register promotion.
        // - Identify partially-reset registers (e.g. tag-only unions) so they split into
        //   separate reset and unreset backing `Reg` signals.
        let mut reg_resets_sorted: Vec<(SignalId, String, Option<(SignalId, IrResetKind)>, Vec<Stmt>)> =
            std::mem::take(&mut self.reg_resets)
                .into_iter()
                .map(|(sig, (clk, ovr, stmts))| (sig, clk, ovr, stmts))
                .collect();
        reg_resets_sorted.sort_by_key(|(sig, _, _, _)| sig.0);

        let mut partial_reset_sigs: HashSet<SignalId> = HashSet::new();
        for (sig, clock_port, _, rst_stmts) in &reg_resets_sorted {
            let sig_w = self.signals.get(sig.0 as usize).map_or(0, |s| s.width);
            if sig_w == 0 || rst_stmts.is_empty() {
                continue;
            }
            if !seq_writes.contains_key(sig) {
                self.ensure_clock_port(clock_port);
                let key = (clock_port.clone(), ClockEdge::Posedge);
                if let std::collections::hash_map::Entry::Vacant(e) = group_idx.entry(key) {
                    let idx = groups.len();
                    e.insert(idx);
                    groups.push((clock_port.clone(), ClockEdge::Posedge, Vec::new()));
                }
            }
            let mut rst_ranges = BTreeMap::new();
            collect_stmt_writes(rst_stmts, &self.signals, &mut rst_ranges);
            let ranges = rst_ranges.remove(sig).unwrap_or_default();
            let covered_bits = covered_width(&ranges, sig_w);
            if covered_bits < sig_w {
                partial_reset_sigs.insert(*sig);
            }
            seq_writes.entry(*sig).or_default().extend(ranges);
        }

        // 2. Collect all signals written combinationally (assigns, comb_blocks).
        let mut comb_written: HashSet<SignalId> = HashSet::new();
        for assign in &self.assigns {
            comb_written.insert(assign.lhs.signal());
        }
        for block in &self.comb_blocks {
            let mut tmp = BTreeMap::new();
            collect_stmt_writes(&block.stmts, &self.signals, &mut tmp);
            comb_written.extend(tmp.keys().copied());
        }

        // 3. Plan promotions:
        //    - Wire driven ONLY in seq (and not partially reset) -> change kind to SignalKind::Reg.
        //    - PortOutput driven ONLY in seq (and not partially reset) -> `<name>_q` Reg + assign.
        //    - Mixed comb + seq drives OR partially-reset registers -> partition into disjoint
        //      elementary intervals with one `<name>_q_<lo>` Reg per interval + slice assigns.
        let mut full_remap: HashMap<SignalId, SignalId> = HashMap::new();
        let mut slice_regs: HashMap<SignalId, Vec<(u32, u32, SignalId)>> = HashMap::new();

        for (sig_id, ranges) in seq_writes {
            let (kind, sig_name, sig_width, sig_hw_type) = {
                let s = &self.signals[sig_id.0 as usize];
                (s.kind, s.name.clone(), s.width, s.hw_type.clone())
            };
            if sig_width == 0 || kind == SignalKind::PortInput {
                continue;
            }
            let is_partial_reset = partial_reset_sigs.contains(&sig_id);
            if kind == SignalKind::Reg && !is_partial_reset {
                continue;
            }

            let also_comb = comb_written.contains(&sig_id);
            if kind == SignalKind::Wire && !also_comb && !is_partial_reset {
                self.signals[sig_id.0 as usize].kind = SignalKind::Reg;
            } else if !also_comb && !is_partial_reset {
                // Full PortOutput promotion: create `<name>_q` Reg + continuous assign `port = name_q`.
                let reg_id = self.add_signal(&format!("{sig_name}_q"), SignalKind::Reg, sig_hw_type);
                if let Some(t) = self.signal_timings.get(&sig_id).cloned() {
                    self.signal_timings.insert(reg_id, t);
                }
                if let Some(loc) = self.debug.signal_locs.get(&sig_id).cloned() {
                    self.debug.signal_locs.insert(reg_id, loc);
                }
                full_remap.insert(sig_id, reg_id);
                self.push_assign_raw(IrAssign {
                    lhs: LValue::Whole { signal: sig_id },
                    rhs: Expr::Signal {
                        id: reg_id,
                        width: sig_width,
                    },
                });
            } else {
                // Demote a pre-allocated anonymous `Reg(...)` to a `Wire` when splitting it
                // into reset vs. unreset slice backing registers.
                if kind == SignalKind::Reg {
                    self.signals[sig_id.0 as usize].kind = SignalKind::Wire;
                }
                // Partition written/reset slices into pairwise-disjoint elementary intervals.
                let mut events: Vec<(u32, isize)> = Vec::with_capacity(ranges.len() * 2);
                for &(lo, w) in &ranges {
                    if w == 0 {
                        continue;
                    }
                    let hi_excl = lo.saturating_add(w).min(sig_width);
                    if lo < hi_excl {
                        events.push((lo, 1));
                        events.push((hi_excl, -1));
                    }
                }
                events.sort_unstable_by_key(|&(pos, _)| pos);
                let mut intervals: Vec<(u32, u32, SignalId)> = Vec::new();
                let mut active: isize = 0;
                let mut prev_pos: Option<u32> = None;
                let mut i = 0;
                while i < events.len() {
                    let pos = events[i].0;
                    if let Some(iv_lo) = prev_pos
                        && active > 0
                    {
                        let iv_hi_excl = pos;
                        let iv_w = iv_hi_excl - iv_lo;
                        let part_opt = sig_hw_type.describe_bit_range(iv_lo, iv_w);
                        let reg_base = part_opt
                            .as_ref()
                            .map(|part| format!("{sig_name}_{part}_q"))
                            .unwrap_or_else(|| format!("{sig_name}_q_{iv_lo}"));
                        let reg_id =
                            self.add_signal(&reg_base, SignalKind::Reg, HwType::Bits { width: iv_w });
                        if let Some(t) = self.signal_timings.get(&sig_id).cloned() {
                            self.signal_timings.insert(reg_id, t);
                        }
                        if let Some(loc) = self.debug.signal_locs.get(&sig_id).cloned() {
                            self.debug.signal_locs.insert(reg_id, loc);
                        }
                        let from_note = part_opt
                            .map(|part| format!("from {sig_name}.{part}"))
                            .unwrap_or_else(|| format!("from {sig_name}[{}:{iv_lo}]", iv_hi_excl - 1));
                        self.debug.signal_notes.insert(reg_id, from_note);
                        intervals.push((iv_lo, iv_hi_excl, reg_id));
                        let lhs = if iv_lo == 0 && iv_w == sig_width {
                            LValue::Whole { signal: sig_id }
                        } else {
                            LValue::Slice {
                                signal: sig_id,
                                lo: iv_lo,
                                width: iv_w,
                            }
                        };
                        self.push_assign_raw(IrAssign {
                            lhs,
                            rhs: Expr::Signal {
                                id: reg_id,
                                width: iv_w,
                            },
                        });
                    }
                    while i < events.len() && events[i].0 == pos {
                        active += events[i].1;
                        i += 1;
                    }
                    prev_pos = Some(pos);
                }
                if !intervals.is_empty() {
                    slice_regs.insert(sig_id, intervals);
                }
            }
        }

        // 4. Rewrite reset statements and grouped sequential statements onto the promoted Regs.
        let widths: Vec<u32> = self.signals.iter().map(|s| s.width).collect();
        #[allow(clippy::type_complexity)]
        let mut promoted_resets: BTreeMap<
            SignalId,
            (String, Option<(SignalId, IrResetKind)>, Vec<Stmt>),
        > = BTreeMap::new();
        for (_, clock_port, rst_ovr, mut rst_stmts) in reg_resets_sorted {
            if !full_remap.is_empty() || !slice_regs.is_empty() {
                rewrite_seq_stmts(&mut rst_stmts, &widths, &full_remap, &slice_regs);
                fold_const_slices(&mut rst_stmts);
            }
            for stmt in rst_stmts {
                if let Stmt::Assign { ref lhs, .. } = stmt {
                    let sig = lhs.signal();
                    promoted_resets
                        .entry(sig)
                        .or_insert_with(|| (clock_port.clone(), rst_ovr, Vec::new()))
                        .2
                        .push(stmt);
                }
            }
        }

        // Emit split reset / unreset `IrSeqBlock`s for each `(clock_port, edge)` group.
        let mut group_writes: Vec<BTreeMap<SignalId, Vec<(u32, u32)>>> =
            Vec::with_capacity(groups.len());
        let mut all_written_regs: HashSet<SignalId> = HashSet::new();
        for (_, _, stmts) in &mut groups {
            if !full_remap.is_empty() || !slice_regs.is_empty() {
                rewrite_seq_stmts(stmts, &widths, &full_remap, &slice_regs);
            }
            let mut written = BTreeMap::new();
            collect_stmt_writes(stmts, &self.signals, &mut written);
            all_written_regs.extend(written.keys().copied());
            group_writes.push(written);
        }
        for ((clock_port, edge, stmts), written) in groups.into_iter().zip(group_writes) {
            let clock = self.ensure_clock_port(&clock_port);
            let mut candidate_regs: BTreeSet<SignalId> = written
                .keys()
                .copied()
                .filter(|sig| promoted_resets.contains_key(sig))
                .collect();
            // Include dead-branch reset registers on this clock when emitting Posedge.
            if edge == ClockEdge::Posedge {
                for (&sig, (p, _, _)) in &promoted_resets {
                    if p == &clock_port && !all_written_regs.contains(&sig) {
                        candidate_regs.insert(sig);
                    }
                }
            }
            let mut reset_groups: BTreeMap<(u32, u8), (SignalId, IrResetKind, BTreeSet<SignalId>)> =
                BTreeMap::new();
            for sig in candidate_regs {
                let (_, rst_ovr, _) = &promoted_resets[&sig];
                let resolved = match rst_ovr {
                    Some(pair) => Some(*pair),
                    None => self.ensure_reset(&clock_port),
                };
                if let Some((rst_sig, rst_kind)) = resolved {
                    let rank = match rst_kind {
                        IrResetKind::Sync => 0,
                        IrResetKind::Async => 1,
                    };
                    reset_groups
                        .entry((rst_sig.0, rank))
                        .or_insert_with(|| (rst_sig, rst_kind, BTreeSet::new()))
                        .2
                        .insert(sig);
                }
            }
            let seq_loc = self.pending_seq_locs.get(&(clock_port.clone(), edge)).cloned();
            if reset_groups.is_empty() {
                if !stmts.is_empty() {
                    if let Some(loc) = seq_loc {
                        self.debug.seq_locs.insert(self.seq_blocks.len(), loc);
                    }
                    self.seq_blocks.push(IrSeqBlock {
                        name: None,
                        clock,
                        edge,
                        reset: None,
                        stmts,
                    });
                }
                continue;
            }
            let mut all_reset_regs: BTreeSet<SignalId> = BTreeSet::new();
            for (_, _, group_regs) in reset_groups.values() {
                all_reset_regs.extend(group_regs.iter().copied());
            }
            for (_, (rst_sig, rst_kind, group_regs)) in reset_groups {
                let reset_stmts: Vec<Stmt> = group_regs
                    .iter()
                    .flat_map(|sig| promoted_resets[sig].2.clone())
                    .collect();
                let with_reset = if written.keys().all(|sig| group_regs.contains(sig)) {
                    stmts.clone()
                } else if written.keys().all(|sig| !group_regs.contains(sig)) {
                    Vec::new()
                } else {
                    filter_stmts(&stmts, &|sig| group_regs.contains(&sig))
                };
                if let Some(loc) = &seq_loc {
                    self.debug.seq_locs.insert(self.seq_blocks.len(), loc.clone());
                }
                self.seq_blocks.push(IrSeqBlock {
                    name: None,
                    clock,
                    edge,
                    reset: Some(IrReset {
                        signal: rst_sig,
                        kind: rst_kind,
                        stmts: reset_stmts,
                    }),
                    stmts: with_reset,
                });
            }
            let without_reset = if written.keys().all(|sig| !all_reset_regs.contains(sig)) {
                stmts
            } else if written.keys().all(|sig| all_reset_regs.contains(sig)) {
                Vec::new()
            } else {
                filter_stmts(&stmts, &|sig| !all_reset_regs.contains(&sig))
            };
            if !without_reset.is_empty() {
                if let Some(loc) = seq_loc {
                    self.debug.seq_locs.insert(self.seq_blocks.len(), loc);
                }
                self.seq_blocks.push(IrSeqBlock {
                    name: None,
                    clock,
                    edge,
                    reset: None,
                    stmts: without_reset,
                });
            }
        }

        let used_clocks = self.used_clock_ports();
        let used_resets = self.used_reset_ports();
        let used_enables: Vec<(String, String)> = self
            .declared_clocks
            .iter()
            .filter_map(|(p, param)| {
                self.enable_ports
                    .get(p)
                    .map(|port| (port.name.clone(), param.clone()))
            })
            .collect();

        // Clock ports first, in parameter order, each followed by its reset port.
        let mut ports = Vec::with_capacity(self.ports.len() + 2 * self.declared_clocks.len());
        for (port, _) in &self.declared_clocks {
            if let Some(&sig) = self.clock_ports.get(port) {
                ports.push(IrPort {
                    signal: sig,
                    name: port.clone(),
                    dir: PortDir::Input,
                });
            }
            if let Some((_, rst_port)) = self.reset_ports.get(port) {
                ports.push(rst_port.clone());
            }
            if let Some(en_port) = self.enable_ports.get(port) {
                ports.push(en_port.clone());
            }
        }
        ports.append(&mut self.ports);
        self.ports = ports;

        // Build clock metadata for every declared clock port that actually exists in the module.
        let mut clocks_meta = Vec::new();
        for (port, _) in &self.declared_clocks {
            if self.clock_ports.contains_key(port) {
                let (reset_kind, reset_active_low) = self
                    .clock_resets
                    .get(port)
                    .map(|&(k, low)| (Some(k), low))
                    .unwrap_or((None, false));
                let reset_port = self
                    .reset_ports
                    .get(port)
                    .map(|(_, p)| p.name.clone());
                clocks_meta.push(IrClockMeta {
                    clock_port: port.clone(),
                    reset_port,
                    reset_kind,
                    reset_active_low,
                });
            }
        }
        let timing = IrModuleTiming {
            signal_timings: self.signal_timings,
            instance_bindings: self.instance_bindings,
            clocks: clocks_meta,
        };

        let ir_mod = IrModule {
            id: self.id,
            name: self.name,
            source_name: self.source_name,
            is_top: self.is_top,
            ports: self.ports,
            interfaces: self.interfaces,
            signals: self.signals,
            instances: self.instances,
            assigns: self.assigns,
            comb_blocks: self.comb_blocks,
            seq_blocks: self.seq_blocks,
            implementation: self.implementation,
            properties: self.properties,
        };
        FinalizedModule {
            module: ir_mod,
            clock_ports: used_clocks,
            reset_ports: used_resets,
            enable_ports: used_enables,
            param_triggers: self.param_triggers,
            timing,
            debug: self.debug,
        }
    }
}

/// Number of unique bits in `[0, total)` covered by `ranges`.
fn covered_width(ranges: &[(u32, u32)], total: u32) -> u32 {
    let mut intervals: Vec<(u32, u32)> = ranges
        .iter()
        .filter_map(|&(lo, w)| {
            let hi = lo.saturating_add(w).min(total);
            (lo < hi).then_some((lo, hi))
        })
        .collect();
    intervals.sort_unstable();
    let mut acc = 0u32;
    let mut cur_hi = 0u32;
    for (lo, hi) in intervals {
        let start = lo.max(cur_hi);
        if hi > start {
            acc += hi - start;
            cur_hi = hi;
        }
    }
    acc
}

/// Keeps only the assignments to signals for which `keep` holds, dropping emptied branches.
fn filter_stmts(stmts: &[Stmt], keep: &dyn Fn(SignalId) -> bool) -> Vec<Stmt> {
    let mut out = Vec::new();
    for stmt in stmts {
        match stmt {
            Stmt::Assign { lhs, .. } => {
                if keep(lhs.signal()) {
                    out.push(stmt.clone());
                }
            }
            Stmt::If {
                cond,
                then_stmts,
                else_stmts,
            } => {
                let then_stmts = filter_stmts(then_stmts, keep);
                let else_stmts = filter_stmts(else_stmts, keep);
                if !then_stmts.is_empty() || !else_stmts.is_empty() {
                    out.push(Stmt::If {
                        cond: cond.clone(),
                        then_stmts,
                        else_stmts,
                    });
                }
            }
            Stmt::Case {
                scrutinee,
                unique,
                items,
                default,
            } => {
                let items: Vec<CaseItem> = items
                    .iter()
                    .map(|item| CaseItem {
                        patterns: item.patterns.clone(),
                        stmts: filter_stmts(&item.stmts, keep),
                    })
                    .collect();
                let default = filter_stmts(default, keep);
                if items.iter().any(|i| !i.stmts.is_empty()) || !default.is_empty() {
                    out.push(Stmt::Case {
                        scrutinee: scrutinee.clone(),
                        unique: *unique,
                        items,
                        default,
                    });
                }
            }
        }
    }
    out
}

/// Folds `Slice(Const)` right-hand sides (from splitting registers) back into constants.
fn fold_const_slices(stmts: &mut [Stmt]) {
    for stmt in stmts {
        if let Stmt::Assign { rhs, .. } = stmt
            && let Expr::Slice { operand, hi, lo } = rhs
            && let Expr::Const(c) = operand.as_ref()
        {
            let n = c.bits.len();
            let from = n - 1 - *hi as usize;
            let to = n - *lo as usize;
            *rhs = Expr::Const(BitConst {
                width: *hi - *lo + 1,
                bits: c.bits[from..to].to_string(),
            });
        }
    }
}

fn collect_stmt_writes(
    stmts: &[Stmt],
    signals: &[IrSignal],
    out: &mut BTreeMap<SignalId, Vec<(u32, u32)>>,
) {
    for stmt in stmts {
        match stmt {
            Stmt::Assign { lhs, .. } => {
                let sig_id = lhs.signal();
                let sig_w = signals.get(sig_id.0 as usize).map_or(0, |s| s.width);
                let (lo, w) = match lhs {
                    LValue::Whole { .. } => (0, sig_w),
                    LValue::Slice { lo, width, .. } => (*lo, *width),
                };
                out.entry(sig_id).or_default().push((lo, w));
            }
            Stmt::If {
                then_stmts,
                else_stmts,
                ..
            } => {
                collect_stmt_writes(then_stmts, signals, out);
                collect_stmt_writes(else_stmts, signals, out);
            }
            Stmt::Case { items, default, .. } => {
                for item in items {
                    collect_stmt_writes(&item.stmts, signals, out);
                }
                collect_stmt_writes(default, signals, out);
            }
        }
    }
}

fn rewrite_seq_stmts(
    stmts: &mut Vec<Stmt>,
    widths: &[u32],
    full_remap: &HashMap<SignalId, SignalId>,
    slice_regs: &HashMap<SignalId, Vec<(u32, u32, SignalId)>>,
) {
    let old_stmts = std::mem::take(stmts);
    let mut new_stmts = Vec::with_capacity(old_stmts.len());
    for stmt in old_stmts {
        match stmt {
            Stmt::Assign { mut lhs, mut rhs } => {
                rewrite_expr_signals(&mut rhs, full_remap, slice_regs);
                let sig_id = lhs.signal();
                if let Some(&new_id) = full_remap.get(&sig_id) {
                    match &mut lhs {
                        LValue::Whole { signal } | LValue::Slice { signal, .. } => {
                            *signal = new_id;
                        }
                    }
                    new_stmts.push(Stmt::Assign { lhs, rhs });
                } else if let Some(intervals) = slice_regs.get(&sig_id) {
                    let sig_w = widths.get(sig_id.0 as usize).copied().unwrap_or(0);
                    let (w_lo, w_w) = match lhs {
                        LValue::Whole { .. } => (0, sig_w),
                        LValue::Slice { lo, width, .. } => (lo, width),
                    };
                    let w_hi_excl = w_lo.saturating_add(w_w);
                    let start = intervals.partition_point(|&(iv_lo, _, _)| iv_lo < w_lo);
                    let end = start
                        + intervals[start..]
                            .partition_point(|&(_, iv_hi_excl, _)| iv_hi_excl <= w_hi_excl);
                    let covered = &intervals[start..end];
                    if covered.is_empty() {
                        new_stmts.push(Stmt::Assign { lhs, rhs });
                    } else {
                        let rhs_w = rhs.width();
                        for &(iv_lo, iv_hi_excl, reg_id) in covered {
                            let rel_lo = iv_lo - w_lo;
                            let rel_hi = iv_hi_excl - 1 - w_lo;
                            let part_rhs = if rel_lo == 0 && rel_hi + 1 == rhs_w {
                                rhs.clone()
                            } else {
                                Expr::Slice {
                                    operand: Box::new(rhs.clone()),
                                    hi: rel_hi,
                                    lo: rel_lo,
                                }
                            };
                            new_stmts.push(Stmt::Assign {
                                lhs: LValue::Whole { signal: reg_id },
                                rhs: part_rhs,
                            });
                        }
                    }
                } else {
                    new_stmts.push(Stmt::Assign { lhs, rhs });
                }
            }
            Stmt::If {
                mut cond,
                mut then_stmts,
                mut else_stmts,
            } => {
                rewrite_expr_signals(&mut cond, full_remap, slice_regs);
                rewrite_seq_stmts(&mut then_stmts, widths, full_remap, slice_regs);
                rewrite_seq_stmts(&mut else_stmts, widths, full_remap, slice_regs);
                new_stmts.push(Stmt::If {
                    cond,
                    then_stmts,
                    else_stmts,
                });
            }
            Stmt::Case {
                mut scrutinee,
                unique,
                mut items,
                mut default,
            } => {
                rewrite_expr_signals(&mut scrutinee, full_remap, slice_regs);
                for item in &mut items {
                    rewrite_seq_stmts(&mut item.stmts, widths, full_remap, slice_regs);
                }
                rewrite_seq_stmts(&mut default, widths, full_remap, slice_regs);
                new_stmts.push(Stmt::Case {
                    scrutinee,
                    unique,
                    items,
                    default,
                });
            }
        }
    }
    *stmts = new_stmts;
}

/// Builds a replacement expression for reading bits `[req_lo, req_hi_excl)` of `sig_id`,
/// splicing backing `Reg` signals from `intervals` with slices of `sig_id` for any comb gaps.
fn splice_slice_reg_read(
    sig_id: SignalId,
    sig_width: u32,
    req_lo: u32,
    req_hi_excl: u32,
    intervals: &[(u32, u32, SignalId)],
) -> Option<Expr> {
    if req_lo >= req_hi_excl {
        return None;
    }
    // Only rewrite if at least one backing register overlaps `[req_lo, req_hi_excl)`.
    let start = intervals.partition_point(|&(_, iv_hi_excl, _)| iv_hi_excl <= req_lo);
    if intervals
        .get(start)
        .is_none_or(|&(iv_lo, _, _)| iv_lo >= req_hi_excl)
    {
        return None;
    }

    // Collect parts LSB-to-MSB, then reverse for MSB-first `Expr::Concat`.
    let mut parts_lsb: Vec<Expr> = Vec::new();
    let mut cursor = req_lo;
    for &(iv_lo, iv_hi_excl, reg_id) in &intervals[start..] {
        if iv_hi_excl <= cursor {
            continue;
        }
        if iv_lo >= req_hi_excl {
            break;
        }
        if iv_lo > cursor {
            // Unpromoted comb gap `[cursor, iv_lo)` stays on `sig_id`.
            let gap_hi_excl = iv_lo.min(req_hi_excl);
            parts_lsb.push(Expr::Slice {
                operand: Box::new(Expr::Signal {
                    id: sig_id,
                    width: sig_width,
                }),
                hi: gap_hi_excl - 1,
                lo: cursor,
            });
            cursor = gap_hi_excl;
        }
        let ov_lo = cursor.max(iv_lo);
        let ov_hi_excl = req_hi_excl.min(iv_hi_excl);
        if ov_lo < ov_hi_excl {
            let reg_w = iv_hi_excl - iv_lo;
            let rel_lo = ov_lo - iv_lo;
            let rel_hi = ov_hi_excl - 1 - iv_lo;
            let reg_sig = Expr::Signal {
                id: reg_id,
                width: reg_w,
            };
            if rel_lo == 0 && rel_hi + 1 == reg_w {
                parts_lsb.push(reg_sig);
            } else {
                parts_lsb.push(Expr::Slice {
                    operand: Box::new(reg_sig),
                    hi: rel_hi,
                    lo: rel_lo,
                });
            }
            cursor = ov_hi_excl;
        }
    }
    if cursor < req_hi_excl {
        parts_lsb.push(Expr::Slice {
            operand: Box::new(Expr::Signal {
                id: sig_id,
                width: sig_width,
            }),
            hi: req_hi_excl - 1,
            lo: cursor,
        });
    }

    if parts_lsb.len() == 1 {
        parts_lsb.into_iter().next()
    } else {
        parts_lsb.reverse();
        Some(Expr::Concat {
            parts: parts_lsb,
            width: req_hi_excl - req_lo,
        })
    }
}

fn peel_signal_slice(expr: &Expr) -> Option<(SignalId, u32, u32, u32)> {
    let mut cur = expr;
    let mut total_lo = 0u32;
    let mut width: Option<u32> = None;
    while let Expr::Slice { operand, hi, lo } = cur {
        if width.is_none() {
            width = Some(hi.saturating_sub(*lo).saturating_add(1));
        }
        total_lo = total_lo.saturating_add(*lo);
        cur = operand.as_ref();
    }
    let w = width?;
    let Expr::Signal {
        id,
        width: sig_width,
    } = cur
    else {
        return None;
    };
    Some((*id, *sig_width, total_lo, total_lo.saturating_add(w)))
}

fn rewrite_expr_signals(
    expr: &mut Expr,
    full_remap: &HashMap<SignalId, SignalId>,
    slice_regs: &HashMap<SignalId, Vec<(u32, u32, SignalId)>>,
) {
    if full_remap.is_empty() && slice_regs.is_empty() {
        return;
    }
    if !slice_regs.is_empty() {
        if let Expr::Signal { id, width } = *expr
            && let Some(ivs) = slice_regs.get(&id)
            && let Some(replaced) = splice_slice_reg_read(id, width, 0, width, ivs)
        {
            *expr = replaced;
            return;
        }
        if let Some((sig_id, sig_w, req_lo, req_hi_excl)) = peel_signal_slice(expr)
            && let Some(ivs) = slice_regs.get(&sig_id)
            && let Some(replaced) = splice_slice_reg_read(sig_id, sig_w, req_lo, req_hi_excl, ivs)
        {
            *expr = replaced;
            return;
        }
    }
    match expr {
        Expr::Const(_) => {}
        Expr::Signal { id, .. } => {
            if let Some(&new_id) = full_remap.get(id) {
                *id = new_id;
            }
        }
        Expr::Unary { operand, .. }
        | Expr::Slice { operand, .. }
        | Expr::Repeat { operand, .. }
        | Expr::ZeroExtend { operand, .. }
        | Expr::SignExtend { operand, .. } => {
            rewrite_expr_signals(operand, full_remap, slice_regs)
        }
        Expr::Binary { lhs, rhs, .. } => {
            rewrite_expr_signals(lhs, full_remap, slice_regs);
            rewrite_expr_signals(rhs, full_remap, slice_regs);
        }
        Expr::Concat { parts, .. } => {
            for p in parts {
                rewrite_expr_signals(p, full_remap, slice_regs);
            }
        }
        Expr::Mux {
            cond,
            then_val,
            else_val,
            ..
        } => {
            rewrite_expr_signals(cond, full_remap, slice_regs);
            rewrite_expr_signals(then_val, full_remap, slice_regs);
            rewrite_expr_signals(else_val, full_remap, slice_regs);
        }
        Expr::Select {
            index, elements, ..
        } => {
            rewrite_expr_signals(index, full_remap, slice_regs);
            for e in elements {
                rewrite_expr_signals(e, full_remap, slice_regs);
            }
        }
    }
}

fn expr_node_count(expr: &Expr, limit: usize) -> usize {
    let mut count = 0usize;
    let mut stack = vec![expr];
    while let Some(cur) = stack.pop() {
        count += 1;
        if count >= limit {
            return count;
        }
        match cur {
            Expr::Const(_) | Expr::Signal { .. } => {}
            Expr::Unary { operand, .. }
            | Expr::Slice { operand, .. }
            | Expr::Repeat { operand, .. }
            | Expr::ZeroExtend { operand, .. }
            | Expr::SignExtend { operand, .. } => stack.push(operand),
            Expr::Binary { lhs, rhs, .. } => {
                stack.push(lhs);
                stack.push(rhs);
            }
            Expr::Concat { parts, .. } => {
                for p in parts {
                    stack.push(p);
                }
            }
            Expr::Mux {
                cond,
                then_val,
                else_val,
                ..
            } => {
                stack.push(cond);
                stack.push(then_val);
                stack.push(else_val);
            }
            Expr::Select {
                index, elements, ..
            } => {
                stack.push(index);
                for el in elements {
                    stack.push(el);
                }
            }
        }
    }
    count
}
