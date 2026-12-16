use std::cmp::Reverse;
use std::collections::{BTreeSet, BinaryHeap, HashMap, HashSet};

use neo_ir::{
    ClockEdge, IrModule, IrSignal, LValue, SignalId, SignalKind, Stmt, alloc_unique_ident,
    sanitize_ident,
};

/// A single disjoint leaf bit-interval `[lo, hi_excl)` of a split signal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeafSlice {
    pub lo: u32,
    pub hi_excl: u32,
    pub name: String,
    pub clock: Option<(SignalId, ClockEdge)>,
}

impl LeafSlice {
    pub fn width(&self) -> u32 {
        self.hi_excl - self.lo
    }
}

/// Split plan for a single signal that receives at least one partial-slice LValue write.
#[derive(Debug, Clone)]
pub struct SignalSplit {
    pub signal: SignalId,
    pub kind: SignalKind,
    pub total_width: u32,
    /// Disjoint contiguous intervals covering `[0, total_width)` in ascending LSB-to-MSB order.
    pub leaves: Vec<LeafSlice>,
}

impl SignalSplit {
    /// Returns the contiguous sub-slice of leaves fully contained in `[lo, hi_excl)`.
    pub fn contained_leaves(&self, lo: u32, hi_excl: u32) -> &[LeafSlice] {
        let start = self.leaves.partition_point(|l| l.lo < lo);
        let end = start + self.leaves[start..].partition_point(|l| l.hi_excl <= hi_excl);
        &self.leaves[start..end]
    }

    /// Returns the contiguous sub-slice of leaves overlapping `[lo, hi_incl]`.
    pub fn overlapping_leaves(&self, lo: u32, hi_incl: u32) -> &[LeafSlice] {
        if lo > hi_incl {
            return &[];
        }
        let start = self.leaves.partition_point(|l| l.hi_excl <= lo);
        let end = start + self.leaves[start..].partition_point(|l| l.lo <= hi_incl);
        &self.leaves[start..end]
    }
}

/// Module-wide result of the `split_partial_lvalues` pre-emission pass.
#[derive(Debug, Clone)]
pub struct SplitPlan {
    pub splits: HashMap<SignalId, SignalSplit>,
    /// Clock domain `(clock_signal, edge)` for unsplit registers (if driven by a seq block).
    pub reg_clocks: HashMap<SignalId, (SignalId, ClockEdge)>,
}

impl SplitPlan {
    /// Analyzes `module` and partitions any signal written via strict partial `LValue::Slice`
    /// into disjoint leaf intervals so FIRRTL never emits illegal sub-word LHS connects.
    pub fn analyze(
        module: &IrModule,
        sig_names: &HashMap<SignalId, String>,
        used_names: &mut HashSet<String>,
    ) -> Self {
        let sig_map: HashMap<SignalId, &IrSignal> =
            module.signals.iter().map(|s| (s.id, s)).collect();

        // Collect strict partial slice cut points per signal.
        let mut cuts: HashMap<SignalId, BTreeSet<u32>> = HashMap::new();
        // Record which clock drives which bit ranges of registers.
        let mut reg_bit_clocks: HashMap<SignalId, Vec<(u32, u32, SignalId, ClockEdge)>> =
            HashMap::new();

        for assign in &module.assigns {
            record_lvalue_cuts(&assign.lhs, &sig_map, &mut cuts);
        }
        for comb in &module.comb_blocks {
            collect_stmt_cuts(&comb.stmts, &sig_map, &mut cuts, None, &mut reg_bit_clocks);
        }
        for seq in &module.seq_blocks {
            collect_stmt_cuts(
                &seq.stmts,
                &sig_map,
                &mut cuts,
                Some((seq.clock, seq.edge)),
                &mut reg_bit_clocks,
            );
            // Reset statements may reset only part of a register (e.g. a union's tag), so they
            // split it into reset and unreset leaves.
            if let Some(reset) = &seq.reset {
                collect_stmt_cuts(
                    &reset.stmts,
                    &sig_map,
                    &mut cuts,
                    Some((seq.clock, seq.edge)),
                    &mut reg_bit_clocks,
                );
            }
        }

        let mut splits = HashMap::new();
        let mut reg_clocks = HashMap::new();

        // Determine clocks for all registers (even unsplit ones).
        for sig in &module.signals {
            if sig.kind == SignalKind::Reg
                && let Some(entries) = reg_bit_clocks.get(&sig.id)
                && let Some(&(_, _, clk, edge)) = entries.first()
            {
                reg_clocks.insert(sig.id, (clk, edge));
            }
        }

        // Build deterministic leaf intervals for every signal that had strict partial slices.
        for sig in &module.signals {
            if sig.width == 0 {
                continue;
            }
            let Some(mut points) = cuts.remove(&sig.id) else {
                continue;
            };
            points.insert(0);
            points.insert(sig.width);
            let pts: Vec<u32> = points.into_iter().filter(|&p| p <= sig.width).collect();
            if pts.len() <= 2 {
                continue;
            }

            let base_name = sig_names
                .get(&sig.id)
                .map(String::as_str)
                .unwrap_or("_sig");
            let fallback_clk = reg_clocks.get(&sig.id).copied();
            let reg_clock_list = if sig.kind == SignalKind::Reg {
                reg_bit_clocks.get(&sig.id)
            } else {
                None
            };
            let uniform_clk = reg_clock_list.and_then(|list| {
                let &(_, _, first_clk, first_edge) = list.first()?;
                if list
                    .iter()
                    .all(|&(_, _, clk, edge)| clk == first_clk && edge == first_edge)
                {
                    Some((first_clk, first_edge))
                } else {
                    None
                }
            });
            let sorted_clocks: Vec<(u32, u32, usize)> = if sig.kind == SignalKind::Reg
                && uniform_clk.is_none()
                && let Some(list) = reg_clock_list
            {
                let mut entries: Vec<(u32, u32, usize)> = list
                    .iter()
                    .enumerate()
                    .map(|(ord, &(rlo, rhi, _, _))| (rlo, rhi, ord))
                    .collect();
                entries.sort_by_key(|&(rlo, _, ord)| (rlo, ord));
                entries
            } else {
                Vec::new()
            };
            let mut clock_cursor = 0usize;
            let mut active_clocks: BinaryHeap<(Reverse<usize>, u32)> = BinaryHeap::new();

            let mut leaves = Vec::with_capacity(pts.len() - 1);
            for window in pts.windows(2) {
                let lo = window[0];
                let hi_excl = window[1];
                if lo == hi_excl {
                    continue;
                }
                let raw_leaf_name = sig
                    .hw_type
                    .describe_bit_range(lo, hi_excl - lo)
                    .map(|part| sanitize_ident(&format!("{base_name}_{part}")))
                    .unwrap_or_else(|| format!("{base_name}__s{lo}_{}", hi_excl - 1));
                let leaf_name = alloc_unique_ident(&raw_leaf_name, used_names);
                let clock = if sig.kind == SignalKind::Reg {
                    if let Some(clk_pair) = uniform_clk {
                        Some(clk_pair)
                    } else if let Some(list) = reg_clock_list {
                        while clock_cursor < sorted_clocks.len()
                            && sorted_clocks[clock_cursor].0 < hi_excl
                        {
                            let (_, rhi, ord) = sorted_clocks[clock_cursor];
                            if rhi > lo {
                                active_clocks.push((Reverse(ord), rhi));
                            }
                            clock_cursor += 1;
                        }
                        while let Some(&(_, rhi)) = active_clocks.peek() {
                            if rhi <= lo {
                                active_clocks.pop();
                            } else {
                                break;
                            }
                        }
                        active_clocks
                            .peek()
                            .map(|&(Reverse(ord), _)| (list[ord].2, list[ord].3))
                            .or(fallback_clk)
                    } else {
                        fallback_clk
                    }
                } else {
                    None
                };
                leaves.push(LeafSlice {
                    lo,
                    hi_excl,
                    name: leaf_name,
                    clock,
                });
            }

            splits.insert(
                sig.id,
                SignalSplit {
                    signal: sig.id,
                    kind: sig.kind,
                    total_width: sig.width,
                    leaves,
                },
            );
        }

        Self { splits, reg_clocks }
    }
}

fn record_lvalue_cuts(
    lhs: &LValue,
    sig_map: &HashMap<SignalId, &IrSignal>,
    cuts: &mut HashMap<SignalId, BTreeSet<u32>>,
) {
    if let LValue::Slice { signal, lo, width } = lhs {
        let Some(sig) = sig_map.get(signal) else {
            return;
        };
        if *width == 0 || sig.width == 0 {
            return;
        }
        if *lo == 0 && *width == sig.width {
            return;
        }
        let end = lo.saturating_add(*width).min(sig.width);
        let entry = cuts.entry(*signal).or_default();
        entry.insert(*lo);
        entry.insert(end);
    }
}

fn collect_stmt_cuts(
    stmts: &[Stmt],
    sig_map: &HashMap<SignalId, &IrSignal>,
    cuts: &mut HashMap<SignalId, BTreeSet<u32>>,
    seq_clock: Option<(SignalId, ClockEdge)>,
    reg_bit_clocks: &mut HashMap<SignalId, Vec<(u32, u32, SignalId, ClockEdge)>>,
) {
    for stmt in stmts {
        match stmt {
            Stmt::Assign { lhs, .. } => {
                record_lvalue_cuts(lhs, sig_map, cuts);
                if let Some((clk, edge)) = seq_clock
                    && let Some(sig) = sig_map.get(&lhs.signal())
                {
                    let (lo, hi_excl) = match lhs {
                        LValue::Whole { .. } => (0, sig.width),
                        LValue::Slice { lo, width, .. } => (*lo, lo.saturating_add(*width)),
                    };
                    if lo < hi_excl {
                        reg_bit_clocks
                            .entry(sig.id)
                            .or_default()
                            .push((lo, hi_excl, clk, edge));
                    }
                }
            }
            Stmt::If {
                then_stmts,
                else_stmts,
                ..
            } => {
                collect_stmt_cuts(then_stmts, sig_map, cuts, seq_clock, reg_bit_clocks);
                collect_stmt_cuts(else_stmts, sig_map, cuts, seq_clock, reg_bit_clocks);
            }
            Stmt::Case { items, default, .. } => {
                for item in items {
                    collect_stmt_cuts(&item.stmts, sig_map, cuts, seq_clock, reg_bit_clocks);
                }
                collect_stmt_cuts(default, sig_map, cuts, seq_clock, reg_bit_clocks);
            }
        }
    }
}
