use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use neo_ir::{
    BitConst, ClockEdge, Expr, HwType, InterfacePortMeta, IrAssign, IrCombBlock, IrInstance,
    IrModule, IrPort, IrSeqBlock, IrSignal, LValue, ModuleId, PortDir, SignalId, SignalKind, Stmt,
};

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
    /// Clock ports created so far (only clocks the module uses become ports).
    clock_ports: HashMap<String, SignalId>,
    ports: Vec<IrPort>,
    interfaces: Vec<InterfacePortMeta>,
    signals: Vec<IrSignal>,
    instances: Vec<IrInstance>,
    assigns: Vec<IrAssign>,
    comb_blocks: Vec<IrCombBlock>,
    seq_blocks: Vec<IrSeqBlock>,
    used_names: HashSet<String>,
    temp_counter: u32,
    seq_locals: HashSet<SignalId>,
    inline_comb: Option<InlineCombState>,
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
            clock_ports: HashMap::new(),
            ports: Vec::new(),
            interfaces: Vec::new(),
            signals: Vec::new(),
            instances: Vec::new(),
            assigns: Vec::new(),
            comb_blocks: Vec::new(),
            seq_blocks: Vec::new(),
            used_names: HashSet::new(),
            temp_counter: 0,
            seq_locals: HashSet::new(),
            inline_comb: None,
        })
    }

    /// Declares a potential clock port `port`, provided by module parameter `param`, and
    /// reserves its name. The port itself is only created if the module uses the clock.
    pub(crate) fn declare_clock_port(&mut self, port: &str, param: &str) {
        if self.declared_clocks.iter().any(|(p, _)| p == port) {
            return;
        }
        self.used_names.insert(port.to_string());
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

    /// Associates hardware signal `sig` with clock port `port`.
    pub(crate) fn set_signal_clock(&mut self, sig: SignalId, port: &str) {
        self.signal_clocks.insert(sig, port.to_string());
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

    /// Returns the input port carrying clock `port`, creating it on first use.
    pub(crate) fn ensure_clock_port(&mut self, port: &str) -> SignalId {
        if let Some(&id) = self.clock_ports.get(port) {
            return id;
        }
        if !self.declared_clocks.iter().any(|(p, _)| p == port) {
            self.declared_clocks.push((port.to_string(), port.to_string()));
        }
        let id = SignalId(self.signals.len() as u32);
        self.used_names.insert(port.to_string());
        self.signals.push(IrSignal {
            id,
            name: port.to_string(),
            kind: SignalKind::PortInput,
            width: HwType::Clock.width(),
            hw_type: HwType::Clock,
        });
        self.clock_ports.insert(port.to_string(), id);
        // Clock ports come first, in parameter order.
        let order = |name: &str, decl: &[(String, String)]| decl.iter().position(|(p, _)| p == name);
        let my_idx = order(port, &self.declared_clocks);
        let insert_at = self
            .ports
            .iter()
            .take_while(|p| {
                self.clock_ports.contains_key(&p.name)
                    && order(&p.name, &self.declared_clocks) < my_idx
            })
            .count();
        self.ports.insert(
            insert_at,
            IrPort {
                signal: id,
                name: port.to_string(),
                dir: PortDir::Input,
            },
        );
        id
    }

    /// Clock ports the module created, as `(port name, providing parameter)`, in port order.
    pub(crate) fn used_clock_ports(&self) -> Vec<(String, String)> {
        self.declared_clocks
            .iter()
            .filter(|(p, _)| self.clock_ports.contains_key(p))
            .cloned()
            .collect()
    }

    fn alloc_signal_exact(&mut self, name: &str, kind: SignalKind, hw_type: HwType) -> SignalId {
        let id = SignalId(self.signals.len() as u32);
        let width = hw_type.width();
        self.used_names.insert(name.to_string());
        self.signals.push(IrSignal {
            id,
            name: name.to_string(),
            kind,
            width,
            hw_type,
        });
        id
    }

    fn alloc_unique_name(&mut self, base: &str) -> String {
        if self.used_names.insert(base.to_string()) {
            return base.to_string();
        }
        let mut idx = 1u32;
        loop {
            let cand = format!("{base}_{idx}");
            if self.used_names.insert(cand.clone()) {
                return cand;
            }
            idx += 1;
        }
    }

    pub(crate) fn add_port(&mut self, name: &str, dir: PortDir, hw_type: HwType) -> SignalId {
        let kind = match dir {
            PortDir::Input => SignalKind::PortInput,
            PortDir::Output => SignalKind::PortOutput,
        };
        let sig_id = self.alloc_signal_exact(name, kind, hw_type);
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

    pub(crate) fn add_temp_wire(&mut self, prefix: &str, hw_type: HwType) -> SignalId {
        loop {
            let cand = format!("{prefix}{}", self.temp_counter);
            self.temp_counter += 1;
            if self.used_names.insert(cand.clone()) {
                let id = SignalId(self.signals.len() as u32);
                let width = hw_type.width();
                self.signals.push(IrSignal {
                    id,
                    name: cand,
                    kind: SignalKind::Wire,
                    width,
                    hw_type,
                });
                return id;
            }
        }
    }

    pub(crate) fn add_temp_reg(&mut self, prefix: &str, hw_type: HwType) -> SignalId {
        loop {
            let cand = format!("{prefix}{}", self.temp_counter);
            self.temp_counter += 1;
            if self.used_names.insert(cand.clone()) {
                let id = SignalId(self.signals.len() as u32);
                let width = hw_type.width();
                self.signals.push(IrSignal {
                    id,
                    name: cand,
                    kind: SignalKind::Reg,
                    width,
                    hw_type,
                });
                return id;
            }
        }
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

    pub(crate) fn push_assign(&mut self, lhs: LValue, rhs: Expr) {
        if rhs.width() == 0 {
            return;
        }
        if let LValue::Slice { width: 0, .. } = lhs {
            return;
        }
        self.assigns.push(IrAssign { lhs, rhs });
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

    pub(crate) fn push_seq_block(
        &mut self,
        name: Option<String>,
        clock: SignalId,
        edge: ClockEdge,
        stmts: Vec<Stmt>,
    ) {
        if !stmts.is_empty() {
            self.seq_blocks.push(IrSeqBlock {
                name,
                clock,
                edge,
                stmts,
            });
        }
    }

    /// Finalizes the module, promoting any `PortOutput` or `Wire` driven in `seq_blocks` so
    /// IR verifier invariant #2 (only `SignalKind::Reg` is driven in `seq_blocks`) holds.
    pub(crate) fn finalize(mut self) -> IrModule {
        // 1. Collect all signals written in seq_blocks (and their bit ranges).
        let mut seq_writes: BTreeMap<SignalId, Vec<(u32, u32)>> = BTreeMap::new();
        for block in &self.seq_blocks {
            collect_stmt_writes(&block.stmts, &self.signals, &mut seq_writes);
        }

        // 2. Collect all signals written combinationally (assigns, comb_blocks, instance outputs).
        let mut comb_written: HashSet<SignalId> = HashSet::new();
        for assign in &self.assigns {
            comb_written.insert(assign.lhs.signal());
        }
        for block in &self.comb_blocks {
            let mut tmp = BTreeMap::new();
            collect_stmt_writes(&block.stmts, &self.signals, &mut tmp);
            comb_written.extend(tmp.keys().copied());
        }
        // Note: instance outputs are checked against ports, which are Wires connected to child outputs.
        // We don't know child port directions here, but an instance output wire is never driven in seq
        // unless there's a multi-driver error (already rejected by neo-check).

        // 3. Plan promotions:
        //    - Wire driven ONLY in seq -> change kind to SignalKind::Reg in place.
        //    - PortOutput driven ONLY in seq -> create `<name>_q` Reg, rewrite seq LHS/RHS, assign port = name_q.
        //    - PortOutput or Wire driven in BOTH comb and seq -> partition seq-written slices into
        //      disjoint elementary intervals, create one `<name>_q_<lo>` Reg per interval, split
        //      multi-interval seq writes, rewrite seq RHS reads, and assign Slice(sig, lo, w) = reg.
        let mut full_remap: HashMap<SignalId, SignalId> = HashMap::new();
        let mut slice_regs: HashMap<SignalId, Vec<(u32, u32, SignalId)>> = HashMap::new();

        for (sig_id, ranges) in seq_writes {
            let (kind, sig_name, sig_width, sig_hw_type) = {
                let s = &self.signals[sig_id.0 as usize];
                (s.kind, s.name.clone(), s.width, s.hw_type.clone())
            };
            if sig_width == 0 || kind == SignalKind::Reg || kind == SignalKind::PortInput {
                continue;
            }

            let also_comb = comb_written.contains(&sig_id);
            if kind == SignalKind::Wire && !also_comb {
                self.signals[sig_id.0 as usize].kind = SignalKind::Reg;
            } else if !also_comb {
                // Full PortOutput promotion: create `<name>_q` Reg + continuous assign `port = name_q`.
                let reg_id = self.add_signal(&format!("{sig_name}_q"), SignalKind::Reg, sig_hw_type);
                full_remap.insert(sig_id, reg_id);
                self.assigns.push(IrAssign {
                    lhs: LValue::Whole { signal: sig_id },
                    rhs: Expr::Signal {
                        id: reg_id,
                        width: sig_width,
                    },
                });
            } else {
                // Mixed comb + seq drives: partition seq-written slices into pairwise-disjoint
                // elementary intervals so overlapping conditional seq writes share backing Regs.
                let mut cuts: BTreeSet<u32> = BTreeSet::new();
                for &(lo, w) in &ranges {
                    if w == 0 {
                        continue;
                    }
                    let hi_excl = lo.saturating_add(w).min(sig_width);
                    if lo < hi_excl {
                        cuts.insert(lo);
                        cuts.insert(hi_excl);
                    }
                }
                let pts: Vec<u32> = cuts.into_iter().collect();
                let mut intervals: Vec<(u32, u32, SignalId)> = Vec::new();
                for pair in pts.windows(2) {
                    let (iv_lo, iv_hi_excl) = (pair[0], pair[1]);
                    let covered = ranges.iter().any(|&(lo, w)| {
                        w > 0 && lo <= iv_lo && iv_hi_excl <= lo.saturating_add(w)
                    });
                    if !covered {
                        continue;
                    }
                    let iv_w = iv_hi_excl - iv_lo;
                    let reg_id = self.add_signal(
                        &format!("{sig_name}_q_{iv_lo}"),
                        SignalKind::Reg,
                        HwType::Bits { width: iv_w },
                    );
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
                    self.assigns.push(IrAssign {
                        lhs,
                        rhs: Expr::Signal {
                            id: reg_id,
                            width: iv_w,
                        },
                    });
                }
                if !intervals.is_empty() {
                    slice_regs.insert(sig_id, intervals);
                }
            }
        }

        if !full_remap.is_empty() || !slice_regs.is_empty() {
            let widths: Vec<u32> = self.signals.iter().map(|s| s.width).collect();
            for block in &mut self.seq_blocks {
                rewrite_seq_stmts(&mut block.stmts, &widths, &full_remap, &slice_regs);
            }
        }

        IrModule {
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
                    let covered: Vec<(u32, u32, SignalId)> = intervals
                        .iter()
                        .copied()
                        .filter(|&(iv_lo, iv_hi_excl, _)| iv_lo >= w_lo && iv_hi_excl <= w_hi_excl)
                        .collect();
                    if covered.is_empty() {
                        new_stmts.push(Stmt::Assign { lhs, rhs });
                    } else {
                        let rhs_w = rhs.width();
                        for (iv_lo, iv_hi_excl, reg_id) in covered {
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
    if !intervals
        .iter()
        .any(|&(iv_lo, iv_hi_excl, _)| iv_hi_excl > req_lo && iv_lo < req_hi_excl)
    {
        return None;
    }

    // Collect parts LSB-to-MSB, then reverse for MSB-first `Expr::Concat`.
    let mut parts_lsb: Vec<Expr> = Vec::new();
    let mut cursor = req_lo;
    for &(iv_lo, iv_hi_excl, reg_id) in intervals {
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
