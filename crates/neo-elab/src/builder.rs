use std::collections::{BTreeMap, HashMap, HashSet};

use neo_ir::{
    ClockEdge, Expr, HwType, InterfacePortMeta, IrAssign, IrCombBlock, IrInstance, IrModule,
    IrPort, IrSeqBlock, IrSignal, LValue, ModuleId, PortDir, SignalId, SignalKind, Stmt,
};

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
        }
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
        //    - PortOutput or Wire driven in BOTH comb and seq -> create per-slice `<name>_q_<lo>` Regs,
        //      rewrite matching seq LHS slices to Whole(reg), assign Slice(sig, lo, w) = reg.
        let mut full_remap: HashMap<SignalId, SignalId> = HashMap::new();
        let mut slice_remap: HashMap<(SignalId, u32, u32), SignalId> = HashMap::new();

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
                // Mixed comb + seq drives on disjoint bit ranges: promote each seq slice independently.
                let mut unique_ranges: Vec<(u32, u32)> = ranges;
                unique_ranges.sort_unstable();
                unique_ranges.dedup();
                for (lo, w) in unique_ranges {
                    if w == 0 {
                        continue;
                    }
                    let reg_id = self.add_signal(
                        &format!("{sig_name}_q_{lo}"),
                        SignalKind::Reg,
                        HwType::Bits { width: w },
                    );
                    slice_remap.insert((sig_id, lo, w), reg_id);
                    let lhs = if lo == 0 && w == sig_width {
                        LValue::Whole { signal: sig_id }
                    } else {
                        LValue::Slice {
                            signal: sig_id,
                            lo,
                            width: w,
                        }
                    };
                    self.assigns.push(IrAssign {
                        lhs,
                        rhs: Expr::Signal {
                            id: reg_id,
                            width: w,
                        },
                    });
                }
            }
        }

        if !full_remap.is_empty() || !slice_remap.is_empty() {
            let widths: Vec<u32> = self.signals.iter().map(|s| s.width).collect();
            for block in &mut self.seq_blocks {
                rewrite_seq_stmts(&mut block.stmts, &widths, &full_remap, &slice_remap);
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
    stmts: &mut [Stmt],
    widths: &[u32],
    full_remap: &HashMap<SignalId, SignalId>,
    slice_remap: &HashMap<(SignalId, u32, u32), SignalId>,
) {
    for stmt in stmts {
        match stmt {
            Stmt::Assign { lhs, rhs } => {
                rewrite_expr_signals(rhs, full_remap);
                let sig_id = lhs.signal();
                if let Some(&new_id) = full_remap.get(&sig_id) {
                    match lhs {
                        LValue::Whole { signal } | LValue::Slice { signal, .. } => {
                            *signal = new_id;
                        }
                    }
                } else {
                    let sig_w = widths.get(sig_id.0 as usize).copied().unwrap_or(0);
                    let (lo, w) = match lhs {
                        LValue::Whole { .. } => (0, sig_w),
                        LValue::Slice { lo, width, .. } => (*lo, *width),
                    };
                    if let Some(&new_id) = slice_remap.get(&(sig_id, lo, w)) {
                        *lhs = LValue::Whole { signal: new_id };
                    }
                }
            }
            Stmt::If {
                cond,
                then_stmts,
                else_stmts,
            } => {
                rewrite_expr_signals(cond, full_remap);
                rewrite_seq_stmts(then_stmts, widths, full_remap, slice_remap);
                rewrite_seq_stmts(else_stmts, widths, full_remap, slice_remap);
            }
            Stmt::Case {
                scrutinee,
                items,
                default,
                ..
            } => {
                rewrite_expr_signals(scrutinee, full_remap);
                for item in items {
                    rewrite_seq_stmts(&mut item.stmts, widths, full_remap, slice_remap);
                }
                rewrite_seq_stmts(default, widths, full_remap, slice_remap);
            }
        }
    }
}

fn rewrite_expr_signals(expr: &mut Expr, full_remap: &HashMap<SignalId, SignalId>) {
    if full_remap.is_empty() {
        return;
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
        | Expr::SignExtend { operand, .. } => rewrite_expr_signals(operand, full_remap),
        Expr::Binary { lhs, rhs, .. } => {
            rewrite_expr_signals(lhs, full_remap);
            rewrite_expr_signals(rhs, full_remap);
        }
        Expr::Concat { parts, .. } => {
            for p in parts {
                rewrite_expr_signals(p, full_remap);
            }
        }
        Expr::Mux {
            cond,
            then_val,
            else_val,
            ..
        } => {
            rewrite_expr_signals(cond, full_remap);
            rewrite_expr_signals(then_val, full_remap);
            rewrite_expr_signals(else_val, full_remap);
        }
        Expr::Select {
            index, elements, ..
        } => {
            rewrite_expr_signals(index, full_remap);
            for e in elements {
                rewrite_expr_signals(e, full_remap);
            }
        }
    }
}
