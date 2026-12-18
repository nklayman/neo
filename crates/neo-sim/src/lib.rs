//! Neo-native compiled C++20 hardware simulator backend (`neo-sim`).
//!
//! Uses Neo's compile-time clock domains and structurally verified `SingleCycle` and
//! `Dynamic` pipelines (see [`analysis`])
//! to eliminate convergence loops, hoist reset logic, collapse pure feed-forward pipeline
//! stages into stateless kernels + compact ring buffers, and emit vectorized batch loops.

pub mod analysis;
pub(crate) mod array_opt;
pub(crate) mod comb_opt;
mod delay;
pub mod emit;
pub(crate) mod fast_hash;
pub mod flatten;
pub mod gpu;
pub mod interactive;
pub mod mt;
pub mod partition;
pub(crate) mod patterns;
pub mod rust_bindgen;
pub(crate) mod seq_opt;
pub mod split;
pub(crate) mod submod;
pub mod test_bindgen;
pub mod trace;

use std::fmt;

use neo_ir::IrDesign;

pub use analysis::{
    AnalyzedDesign, BatchStrategy, InvalidGuard, IslandResetPolicy, PipelineIsland,
};
pub use emit::SimOptions;
pub use flatten::{ClockId, FlatDesign, FlatScope, FlatScopeSignal, FlatSigId, FlatTiming};
pub use gpu::{GpuSimOptions, GpuSimReport, emit_gpu_sim, emit_gpu_sim_with_report};
pub use interactive::{emit_interactive_cpp, emit_interactive_split, should_split_interactive};
pub use partition::PartitionReport;
pub use rust_bindgen::{RustBindgenOptions, RustBindings, emit_rust_bindings};
pub use test_bindgen::cpp::{
    CppBindgenOptions, CppBindings, emit_cpp_bindings, validate_cpp_namespace,
};
pub use split::{
    SplitSimOptions, SplitSimOutput, SplitUnit, emit_sim_split, emit_sim_split_with_report,
};
pub use trace::{
    NeoWaveClock, NeoWaveFrame, NeoWaveHeader, NeoWaveScope, NeoWaveScopeSignal, NeoWaveSignal,
    NeoWaveTiming, format_neowave_table, format_typed_value, format_vcd_definitions,
    neowave_to_vcd, parse_neowave,
};

/// Error returned when a design cannot be compiled to a `neo-sim` C++20 simulator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SimError {
    pub message: String,
}

impl SimError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for SimError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for SimError {}

/// Structural optimization summary produced alongside generated C++20 simulator code.
#[derive(Debug, Clone)]
pub struct SimReport {
    pub top_name: String,
    pub num_clocks: usize,
    pub fused_islands: usize,
    pub invalid_guarded_islands: usize,
    pub max_fused_depth: usize,
    pub eliminated_regs: usize,
    pub stateful_regs: usize,
    pub batch_strategies: Vec<(String, BatchStrategy)>,
    pub threads: usize,
    pub independent_clock_domains: bool,
    pub intra_cycle_partitions: Vec<(String, PartitionReport)>,
}

/// Compiles `design` into a self-contained C++20 simulator header (`.sim.hpp`).
pub fn emit_sim(design: &IrDesign, options: &SimOptions) -> Result<String, SimError> {
    emit_sim_with_report(design, options).map(|(code, _)| code)
}

pub(crate) struct PreparedSimInputs {
    pub(crate) flat: FlatDesign,
    pub(crate) analyzed: AnalyzedDesign,
    pub(crate) clock_indep: mt::ClockIndependenceInfo,
    pub(crate) partition_plans: Vec<Option<partition::DomainPartitionPlan>>,
    pub(crate) intra_cycle_partitions: Vec<(String, PartitionReport)>,
}

pub(crate) fn prepare_sim_inputs(
    design: &IrDesign,
    options: &SimOptions,
) -> Result<PreparedSimInputs, SimError> {
    let (flat, analyzed) = if !options.enable_trace && options.threads <= 1 {
        match flatten::flatten_design_with_submodules(design, options.fuse_pipelines) {
            Ok(mut cand_flat) => {
                flatten::scalarize_disjoint_slice_wires(&mut cand_flat);
                if options.fuse_pipelines {
                    delay::split_dynamic_delays(&mut cand_flat);
                }
                match analysis::analyze_design(&cand_flat, options.fuse_pipelines) {
                    Ok(an) => (cand_flat, an),
                    Err(_) => {
                        let mut fallback = flatten::flatten_design(design)?;
                        flatten::scalarize_disjoint_slice_wires(&mut fallback);
                        if options.fuse_pipelines {
                            delay::split_dynamic_delays(&mut fallback);
                        }
                        let an = analysis::analyze_design(&fallback, options.fuse_pipelines)?;
                        (fallback, an)
                    }
                }
            }
            Err(_) => {
                let mut fallback = flatten::flatten_design(design)?;
                flatten::scalarize_disjoint_slice_wires(&mut fallback);
                if options.fuse_pipelines {
                    delay::split_dynamic_delays(&mut fallback);
                }
                let an = analysis::analyze_design(&fallback, options.fuse_pipelines)?;
                (fallback, an)
            }
        }
    } else {
        let mut flat = flatten::flatten_design(design)?;
        if !options.enable_trace {
            flatten::scalarize_disjoint_slice_wires(&mut flat);
            if options.fuse_pipelines {
                delay::split_dynamic_delays(&mut flat);
            }
        }
        let analyzed = analysis::analyze_design(&flat, options.fuse_pipelines)?;
        (flat, analyzed)
    };
    let clock_indep = mt::analyze_clock_independence(&flat, &analyzed);
    let unpacked_arrays = array_opt::find_unpacked_array_regs(&flat, &analyzed);
    let partition_results = if flat.submodule_insts.is_empty() {
        partition::plan_domain_partitions(&flat, &analyzed, &unpacked_arrays, options)
    } else {
        Vec::new()
    };
    let partition_plans = partition_results
        .iter()
        .map(|(plan, _)| plan.clone())
        .collect();
    let intra_cycle_partitions =
        partition::build_partition_reports(&flat, &analyzed, &partition_results);
    Ok(PreparedSimInputs {
        flat,
        analyzed,
        clock_indep,
        partition_plans,
        intra_cycle_partitions,
    })
}

pub(crate) fn build_sim_report(
    flat: &FlatDesign,
    analyzed: &AnalyzedDesign,
    options: &SimOptions,
    intra_cycle_partitions: Vec<(String, PartitionReport)>,
) -> SimReport {
    let mut fused_islands = 0usize;
    let mut invalid_guarded_islands = 0usize;
    let mut max_fused_depth = 0usize;
    let mut stateful_regs = 0usize;
    let mut batch_strategies = Vec::with_capacity(analyzed.domains.len());
    for dom in &analyzed.domains {
        fused_islands += dom.fused_islands.len();
        for isl in &dom.fused_islands {
            if isl.invalid_guard.is_some() {
                invalid_guarded_islands += 1;
            }
            max_fused_depth = max_fused_depth.max(isl.depth);
        }
        stateful_regs += dom.stateful_regs.len();
        let cname = flat.clocks[dom.clock.0 as usize].name.clone();
        batch_strategies.push((cname, dom.batch_strategy));
    }

    let mut submod_fused_islands = 0usize;
    let mut submod_invalid_guarded = 0usize;
    let mut submod_stateful_regs = 0usize;
    let mut submod_eliminated_regs = 0usize;
    for tpl in &flat.submodules {
        if tpl.instance_count == 0 {
            continue;
        }
        let n = tpl.instance_count;
        submod_eliminated_regs += tpl.analyzed.eliminated_regs.len() * n;
        for sdom in &tpl.analyzed.domains {
            submod_fused_islands += sdom.fused_islands.len() * n;
            submod_stateful_regs += sdom.stateful_regs.len() * n;
            for isl in &sdom.fused_islands {
                if isl.invalid_guard.is_some() {
                    submod_invalid_guarded += n;
                }
                max_fused_depth = max_fused_depth.max(isl.depth);
            }
        }
    }

    SimReport {
        top_name: flat.top_name.clone(),
        num_clocks: flat.clocks.len(),
        fused_islands: fused_islands + submod_fused_islands,
        invalid_guarded_islands: invalid_guarded_islands + submod_invalid_guarded,
        max_fused_depth,
        eliminated_regs: analyzed.eliminated_regs.len() + submod_eliminated_regs,
        stateful_regs: stateful_regs + submod_stateful_regs,
        batch_strategies,
        threads: options.threads.max(1),
        independent_clock_domains: false,
        intra_cycle_partitions,
    }
}

/// Compiles `design` into a self-contained C++20 simulator header and returns a [`SimReport`].
pub fn emit_sim_with_report(
    design: &IrDesign,
    options: &SimOptions,
) -> Result<(String, SimReport), SimError> {
    let prep = prepare_sim_inputs(design, options)?;
    let code = emit::emit_cpp_with_mt(
        &prep.flat,
        &prep.analyzed,
        options,
        &prep.clock_indep,
        &prep.partition_plans,
    )?;

    let mut report = build_sim_report(
        &prep.flat,
        &prep.analyzed,
        options,
        prep.intra_cycle_partitions,
    );
    report.independent_clock_domains = prep.clock_indep.all_independent;
    Ok((code, report))
}
