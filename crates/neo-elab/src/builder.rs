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
    default_clock: Option<SignalId>,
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
    pub(crate) fn new(id: ModuleId, name: String, source_name: String, is_top: bool) -> Self {
        Self {
            id,
            name,
            source_name,
            is_top,
            default_clock: None,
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
        }
    }

    /// Returns a signal carrying the given `Clock`-typed expression, reusing the signal
    /// directly when the expression is already a clock signal and otherwise routing it
    /// through a fresh `_clk_` wire.
    pub(crate) fn clock_signal_for(&mut self, expr: &Expr) -> SignalId {
        if let Expr::Signal { id, .. } = expr
            && matches!(self.signal_hw_type(*id), Some(HwType::Clock))
        {
            return *id;
        }
        let tmp = self.add_temp_wire("_clk_", HwType::Clock);
        self.push_assign(LValue::Whole { signal: tmp }, expr.clone());
        tmp
    }

    /// Lazily allocates the implicit `__defaultClock` input port on demand.
    pub(crate) fn ensure_default_clock(&mut self) -> SignalId {
        if let Some(clk_id) = self.default_clock {
            return clk_id;
        }
        let clk_id =
            self.alloc_signal_exact("__defaultClock", SignalKind::PortInput, HwType::Clock);
        self.default_clock = Some(clk_id);
        self.ports.insert(
            0,
            IrPort {
                signal: clk_id,
                name: "__defaultClock".to_string(),
                dir: PortDir::Input,
                is_default_clock: true,
            },
        );
        clk_id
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
            is_default_clock: false,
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

    pub(crate) fn signal_hw_type(&self, id: SignalId) -> Option<&HwType> {
        self.signals.get(id.0 as usize).map(|s| &s.hw_type)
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
