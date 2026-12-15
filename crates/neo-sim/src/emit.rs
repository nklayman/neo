//! C++20 simulator code generator exploiting Neo's clock domains and verified pipelines.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;

use neo_ir::{
    BinaryOp, BitConst, Expr, HwType, IrResetKind, LValue, PortDir, SignalKind, Stmt, UnaryOp,
};

use crate::SimError;
use crate::analysis::{
    AnalyzedDesign, BatchStrategy, ClockDomainAnalysis, CombNode, IslandResetPolicy,
    PipelineIsland, collect_expr_sigs, collect_stmt_sig_io,
};
use crate::array_opt::{UnpackedArrayInfo, find_unpacked_array_regs};
use crate::comb_opt::{
    CaseSinkPlan, CombIdxExpr, SparseCombLoop, find_case_sinks, find_sparse_comb_loops,
    plan_pre_seq_guards,
};
use crate::flatten::{FlatClock, FlatDesign, FlatMemory, FlatPort, FlatSigId};
use crate::patterns::{
    PriorityKind, find_guaranteed_onehot_signals, match_decoded_slice_writes,
    match_priority_encode, match_select_onehot, match_strided_select,
};
use crate::seq_opt::{
    IndexedAction, IndexedExpr, IndexedGuard, IndexedStmt, WireDefs, collect_action_written_sigs,
    collect_safe_wire_defs, match_indexed_seq_run, optimize_seq_stmts,
};
use crate::trace;

/// Options controlling simulator C++20 code generation.
#[derive(Debug, Clone)]
pub struct SimOptions {
    /// Fuse pure feed-forward pipeline islands (depth >= 2) into collapsed
    /// stateless kernels + compact output ring buffers and time-parallel SIMD batch loops.
    /// Set to `false` to emit a cycle-by-cycle reference simulator for differential testing.
    pub fuse_pipelines: bool,
    /// Optional override for the generated C++ class name (defaults to `<TopName>Sim`).
    pub class_name: Option<String>,
    /// Emit zero-dependency `.neowave` (rich typed) and `.vcd` waveform tracing hooks
    /// (`open_neowave`, `open_vcd`, `read_traced_hex`, and state snapshots).
    /// Disabled by default so untraced simulation has zero overhead.
    pub enable_trace: bool,
}

impl Default for SimOptions {
    fn default() -> Self {
        Self {
            fuse_pipelines: true,
            class_name: None,
            enable_trace: false,
        }
    }
}

/// Emits a self-contained C++20 simulator header for `flat` + `analyzed`.
pub fn emit_cpp(
    flat: &FlatDesign,
    analyzed: &AnalyzedDesign,
    options: &SimOptions,
) -> Result<String, SimError> {
    let mut em = CppEmitter::new(flat, analyzed, options);
    em.emit_all()?;
    Ok(em.out)
}

/// How a signal reference is resolved in a given codegen scope.
#[derive(Clone)]
enum IndexedSkip {
    Single { hit: String, idx: String },
    Mask(String),
}

enum ReadScope<'a> {
    /// Top-level / `eval_comb` / `step`: reads ports from `this->`, stateful regs from `r_`,
    /// ring outputs from `pipe_ring_k[pipe_head_k].o_slot`, comb wires from locals `w_`.
    Member {
        /// Optional override map for signals (e.g. old shadow regs, or explicit local bindings).
        overrides: &'a HashMap<FlatSigId, String>,
        /// Optional override for a fused island's current ring element expression (e.g. `pipe_ring_0[lane]`).
        ring_elem_overrides: &'a HashMap<usize, String>,
    },
    /// Inside pure `eval_pipe_k(...)` or `init_pipe_k(...)`: reads everything from local C++ vars.
    PureLocal {
        locals: &'a HashMap<FlatSigId, String>,
    },
}

struct CppEmitter<'a> {
    flat: &'a FlatDesign,
    analyzed: &'a AnalyzedDesign,
    options: &'a SimOptions,
    class_name: String,
    out: String,
    indent: usize,
    /// All non-clock, non-reset input ports (width > 0).
    data_inputs: Vec<&'a FlatPort>,
    /// All output ports (width > 0).
    data_outputs: Vec<&'a FlatPort>,
    /// Map island_id -> &PipelineIsland.
    islands: HashMap<usize, &'a PipelineIsland>,
    /// Map signal -> sanitized member/local base name.
    sig_names: Vec<String>,
    /// Ordered list of signals traced when `options.enable_trace` is true.
    traced_signals: Vec<FlatSigId>,
    /// Set of combinational wire signals mirrored onto `tw_<name>` members for tracing.
    traced_wires: HashSet<FlatSigId>,
    /// Signals statically guaranteed to be at-most-one-hot (`firstOne` / `oneHot`).
    guaranteed_onehot: HashSet<FlatSigId>,
    /// Whether state-only combinational splitting (`eval_state_comb` + `c_*` cache) is enabled.
    use_state_cache: bool,
    /// Nodes already computed by `eval_state_comb()` (skipped in `pre_seq_comb_nodes`).
    state_output_comb_set: HashSet<CombNode>,
    /// Internal wire signals cached in `c_<name>` members by `eval_state_comb()`.
    cached_state_wire_set: HashSet<FlatSigId>,
    /// Output port signals computed by `eval_state_comb()` (already up to date before `step_clk()`).
    cached_state_output_set: HashSet<FlatSigId>,
    /// Stateful `HwType::Array` registers unpacked to `std::array<storage_t<ElemW>, Count>`.
    unpacked_arrays: HashMap<FlatSigId, UnpackedArrayInfo>,
    /// Counter for unique local temporary names inside compressed seq blocks.
    tmp_id: usize,
    /// When set, a captured assertion failure leaves the step body with `goto <label>;`
    /// instead of `return;` (used inside the fused `run_<clk>()` driver loop).
    assert_exit_label: Option<String>,
    /// Set once an assertion exit `goto` has been emitted for `assert_exit_label`.
    assert_exit_used: bool,
}

impl<'a> CppEmitter<'a> {
    fn new(flat: &'a FlatDesign, analyzed: &'a AnalyzedDesign, options: &'a SimOptions) -> Self {
        let class_name = options
            .class_name
            .clone()
            .unwrap_or_else(|| format!("{}Sim", flat.top_name));

        let data_inputs: Vec<&FlatPort> = flat
            .ports
            .iter()
            .filter(|p| p.dir == PortDir::Input && !p.is_clock && !p.is_reset && p.width > 0)
            .collect();
        let data_outputs: Vec<&FlatPort> = flat
            .ports
            .iter()
            .filter(|p| p.dir == PortDir::Output && p.width > 0)
            .collect();

        let mut islands = HashMap::new();
        let mut owned_comb = HashSet::new();
        for dom in &analyzed.domains {
            for isl in &dom.fused_islands {
                islands.insert(isl.id, isl);
                owned_comb.extend(isl.owned_comb_nodes.iter().copied());
            }
        }

        let mut owned_wires = HashSet::new();
        for &cnode in &owned_comb {
            let mut ws = Vec::new();
            collect_comb_node_written_sigs(cnode, flat, &mut ws);
            owned_wires.extend(ws);
        }

        let mut emitted_ports: HashSet<&str> = HashSet::new();
        for p in &data_inputs {
            emitted_ports.insert(p.name.as_str());
        }
        for p in &data_outputs {
            emitted_ports.insert(p.name.as_str());
        }
        for clk in &flat.clocks {
            if let Some(ref rname) = clk.reset_port_name {
                emitted_ports.insert(rname.as_str());
            }
        }
        let mut stateful_reg_set: HashSet<FlatSigId> = HashSet::new();
        for dom in &analyzed.domains {
            stateful_reg_set.extend(dom.stateful_regs.iter().copied());
        }

        let mut traced_signals = Vec::new();
        let mut traced_wires = HashSet::new();
        if options.enable_trace {
            let clock_sigs: HashSet<FlatSigId> = flat.clocks.iter().map(|c| c.signal).collect();
            for sig in &flat.signals {
                if sig.width == 0
                    || matches!(sig.hw_type, HwType::Clock)
                    || clock_sigs.contains(&sig.id)
                    || analyzed.eliminated_regs.contains(&sig.id)
                {
                    continue;
                }
                match sig.kind {
                    SignalKind::PortInput | SignalKind::PortOutput => {
                        if !emitted_ports.contains(sig.name.as_str()) {
                            continue;
                        }
                    }
                    SignalKind::Reg => {
                        if !stateful_reg_set.contains(&sig.id)
                            && !analyzed.ring_output_regs.contains_key(&sig.id)
                        {
                            continue;
                        }
                    }
                    SignalKind::Wire => {
                        if owned_wires.contains(&sig.id) {
                            continue;
                        }
                        traced_wires.insert(sig.id);
                    }
                }
                traced_signals.push(sig.id);
            }
        }

        let sig_names = flat.signals.iter().map(|s| cpp_ident(&s.name)).collect();

        let guaranteed_onehot = find_guaranteed_onehot_signals(flat);
        let has_domain_soa = flat.clocks.len() > 1
            && analyzed
                .domains
                .iter()
                .any(|d| matches!(d.batch_strategy, BatchStrategy::OpenLoopVectorized { .. }));
        let use_state_cache =
            !options.enable_trace && !analyzed.state_output_comb_nodes.is_empty() && !has_domain_soa;
        let state_output_comb_set: HashSet<CombNode> = if use_state_cache {
            analyzed.state_output_comb_nodes.iter().copied().collect()
        } else {
            HashSet::new()
        };
        let cached_state_wire_set: HashSet<FlatSigId> = if use_state_cache {
            analyzed.cached_state_wires.iter().copied().collect()
        } else {
            HashSet::new()
        };
        let mut cached_state_output_set: HashSet<FlatSigId> = HashSet::new();
        if use_state_cache {
            let mut state_written = Vec::new();
            for &cnode in &analyzed.state_output_comb_nodes {
                collect_comb_node_written_sigs(cnode, flat, &mut state_written);
            }
            for sig in state_written {
                if flat.signal(sig).kind == SignalKind::PortOutput {
                    cached_state_output_set.insert(sig);
                }
            }
        }
        let unpacked_arrays = if options.enable_trace {
            HashMap::new()
        } else {
            find_unpacked_array_regs(flat, analyzed)
        };
        Self {
            flat,
            analyzed,
            options,
            class_name,
            out: String::with_capacity(16 * 1024),
            indent: 0,
            data_inputs,
            data_outputs,
            islands,
            sig_names,
            traced_signals,
            traced_wires,
            guaranteed_onehot,
            use_state_cache,
            state_output_comb_set,
            cached_state_wire_set,
            cached_state_output_set,
            unpacked_arrays,
            tmp_id: 0,
            assert_exit_label: None,
            assert_exit_used: false,
        }
    }

    fn line(&mut self, s: &str) {
        for _ in 0..self.indent {
            self.out.push_str("  ");
        }
        self.out.push_str(s);
        self.out.push('\n');
    }

    fn blank(&mut self) {
        self.out.push('\n');
    }

    fn emit_all(&mut self) -> Result<(), SimError> {
        self.line("// Generated by neo-sim (Neo-native compiled C++20 hardware simulator)");
        self.line("// Uses compile-time clock domains and structurally verified pipeline fusion.");
        self.line("#pragma once");
        self.blank();
        self.line("#include <array>");
        self.line("#include <bit>");
        self.line("#include <cstddef>");
        self.line("#include <cstdint>");
        self.line("#include <cstring>");
        self.line("#include <type_traits>");
        if !self.flat.assertions.is_empty() {
            self.line("#include <cstdlib>");
        }
        if self.options.enable_trace || !self.flat.assertions.is_empty() {
            self.line("#include <cstdio>");
        }
        if self.options.enable_trace || !self.flat.memories.is_empty() {
            self.line("#include <vector>");
        }
        if self.options.enable_trace {
            self.line("#include <string>");
        }
        self.blank();

        self.emit_runtime_helpers();
        self.blank();
        self.emit_sim_class()?;
        Ok(())
    }

    fn emit_runtime_helpers(&mut self) {
        self.out.push_str(CPP_RUNTIME_HELPERS);
        if self.options.enable_trace {
            self.out.push_str(CPP_TRACE_HELPERS);
        }
    }

    fn emit_sim_class(&mut self) -> Result<(), SimError> {
        // Summary comments for inspection.
        let total_fused: usize = self
            .analyzed
            .domains
            .iter()
            .map(|d| d.fused_islands.len())
            .sum();
        self.line(&format!(
            "// Top: {}, clocks: {}, fused_islands: {}, eliminated_regs: {}, fuse_pipelines: {}",
            self.flat.top_name,
            self.flat.clocks.len(),
            total_fused,
            self.analyzed.eliminated_regs.len(),
            self.options.fuse_pipelines,
        ));
        self.line(&format!("class {} {{", self.class_name));
        self.line("public:");
        self.indent += 1;

        // 1. Public I/O port fields (data inputs, reset pins, data outputs).
        for p in self.data_inputs.clone() {
            let ty = cpp_type(p.width);
            self.line(&format!("{ty} {} = {{}};", cpp_ident(&p.name)));
        }
        for clk in &self.flat.clocks {
            if let Some(ref rname) = clk.reset_port_name {
                let init = if clk.reset_active_low { "1" } else { "0" };
                self.line(&format!("uint8_t {} = {init};", cpp_ident(rname)));
            }
        }
        for p in self.data_outputs.clone() {
            let ty = cpp_type(p.width);
            self.line(&format!("{ty} {} = {{}};", cpp_ident(&p.name)));
        }
        self.blank();

        // 2. Public AoS Inputs / Outputs structs for ergonomic batch stepping.
        self.line("struct Inputs {");
        self.indent += 1;
        for p in self.data_inputs.clone() {
            self.line(&format!(
                "{} {} = {{}};",
                cpp_type(p.width),
                cpp_ident(&p.name)
            ));
        }
        if self.data_inputs.is_empty() {
            self.line("uint8_t _dummy = 0;");
        }
        self.indent -= 1;
        self.line("};");
        self.blank();

        self.line("struct Outputs {");
        self.indent += 1;
        for p in self.data_outputs.clone() {
            self.line(&format!(
                "{} {} = {{}};",
                cpp_type(p.width),
                cpp_ident(&p.name)
            ));
        }
        if self.data_outputs.is_empty() {
            self.line("uint8_t _dummy = 0;");
        }
        self.indent -= 1;
        self.line("};");
        self.blank();

        // 3. Fused pipeline output structs & ring buffers (private state below, structs here).
        let mut all_islands: Vec<&PipelineIsland> = self.islands.values().copied().collect();
        all_islands.sort_by_key(|isl| isl.id);

        for isl in &all_islands {
            let timing = match self.flat.signal(isl.output_regs[0]).timing {
                Some(crate::FlatTiming::Dynamic { .. }) => "Dynamic",
                _ => "SingleCycle",
            };
            self.line(&format!(
                "// Fused {timing} pipeline island #{}: depth={}, eliminated_regs={}",
                isl.id,
                isl.depth,
                isl.internal_regs.len()
            ));
            self.line(&format!("struct PipeOut_{} {{", isl.id));
            self.indent += 1;
            for (slot, &oreg) in isl.output_regs.iter().enumerate() {
                let w = self.flat.signal(oreg).width;
                self.line(&format!("{} o{slot} = {{}};", cpp_type(w)));
            }
            self.indent -= 1;
            self.line("};");
            self.blank();
        }

        // Embedded hosts capture diagnostics instead of exiting their process.
        self.line("bool neo_capture_assertions = false;");
        self.line("const char* neo_assertion_failure = nullptr;");
        for (i, ram) in self.flat.memories.iter().enumerate() {
            let ty = cpp_type(ram.width);
            self.line(&format!("struct Memory_{i} {{"));
            if ram_is_inline(ram) {
                self.line(&format!("  std::array<{ty}, {}> words{{}};", ram.depth));
            } else {
                self.line(&format!("  std::vector<{ty}> words;"));
            }
            if ram.synchronous {
                self.line(&format!("  std::array<{ty}, {}> q{{}};", ram.reads));
            }
            self.line("};");
        }

        // 4. Constructor: zero-init + prefill all fused rings + eval_comb.
        self.line(&format!("{}() noexcept {{", self.class_name));
        self.indent += 1;
        for (i, ram) in self.flat.memories.iter().enumerate() {
            let init = ram
                .initial
                .as_ref()
                .map(emit_const)
                .unwrap_or_else(|| format!("{}{{}}", cpp_type(ram.width)));
            if ram_is_inline(ram) {
                self.line(&format!("ram_{i}.words.fill({init});"));
            } else {
                self.line(&format!("ram_{i}.words.assign({}, {init});", ram.depth));
            }
        }
        for isl in &all_islands {
            self.line(&format!("init_pipe_{}(false);", isl.id));
        }
        self.emit_call_post_state_comb();
        self.indent -= 1;
        self.line("}");
        if self.options.enable_trace {
            self.line(&format!(
                "~{}() {{ close_neowave(); close_vcd(); }}",
                self.class_name
            ));
            self.line(&format!(
                "{}(const {}&) = delete; {}& operator=(const {}&) = delete;",
                self.class_name, self.class_name, self.class_name, self.class_name
            ));
        }
        self.blank();

        // 5. Pure stateless fused pipeline evaluators `eval_pipe_k(...)`.
        for isl in &all_islands {
            self.emit_eval_pipe(isl)?;
            self.blank();
            self.emit_init_pipe(isl)?;
            self.blank();
        }

        // 6. `eval_state_comb()` (if caching enabled) and `eval_comb()`.
        if self.use_state_cache {
            self.emit_eval_state_comb()?;
            self.blank();
        }
        self.emit_eval_comb()?;
        self.blank();

        // 7. Per-clock stepping methods: `step_<clk>()`, `step_<clk>_reset()`, `step_<clk>_checked()`,
        //    `apply_async_reset_<clk>()`, `step_batch_<clk>()`, `step_batch_<clk>_soa()`.
        let domains = self.analyzed.domains.clone();
        for dom in &domains {
            let clk = &self.flat.clocks[dom.clock.0 as usize];
            self.emit_clock_methods(clk, dom)?;
            self.blank();
        }

        // 8. Convenience un-suffixed aliases when there is a single clock domain.
        if self.flat.clocks.len() == 1 {
            let clk = &self.flat.clocks[0];
            let cname = cpp_ident(&clk.name);
            self.line(&format!(
                "inline void step() noexcept {{ step_{cname}(); }}"
            ));
            if clk.reset_port_name.is_some() {
                self.line(&format!(
                    "inline void step_reset() noexcept {{ step_{cname}_reset(); }}"
                ));
                self.line(&format!(
                    "inline void step_checked() noexcept {{ step_{cname}_checked(); }}"
                ));
                if clk.reset_kind == Some(IrResetKind::Async) {
                    self.line(&format!(
                        "inline void apply_async_reset() noexcept {{ apply_async_reset_{cname}(); }}"
                    ));
                }
            } else {
                self.line(&format!(
                    "inline void step_checked() noexcept {{ step_{cname}(); }}"
                ));
            }
            self.line(&format!(
                "inline void step_batch(const Inputs* __restrict__ in, Outputs* __restrict__ out, size_t n) noexcept {{ step_batch_{cname}(in, out, n); }}"
            ));
            if self.fused_run_eligible() {
                self.line(&format!(
                    "template <class IO> [[gnu::always_inline]] inline uint64_t run(IO&& io, uint64_t n) noexcept {{ return run_{cname}(io, n); }}"
                ));
            }
            // SoA alias
            let soa_params = self.soa_param_list();
            let soa_args = self.soa_arg_list();
            self.line(&format!(
                "inline void step_batch_soa({soa_params}) noexcept {{ step_batch_{cname}_soa({soa_args}); }}"
            ));
            self.blank();
        }

        // 8b. Waveform tracing & state snapshot API (only when `enable_trace` is set).
        if self.options.enable_trace {
            self.emit_trace_methods(&domains)?;
            self.blank();
        }

        // 9. Private state: per-clock-domain registers and fused pipeline output ring buffers.
        self.indent -= 1;
        self.line("private:");
        self.indent += 1;
        for i in 0..self.flat.memories.len() {
            self.line(&format!("Memory_{i} ram_{i};"));
        }
        for dom in &domains {
            let clk = &self.flat.clocks[dom.clock.0 as usize];
            self.line(&format!("// --- Clock domain `{}` state ---", clk.name));
            for &r in &dom.stateful_regs {
                let rname = &self.sig_names[r.0 as usize];
                if let Some(&ua) = self.unpacked_arrays.get(&r) {
                    self.line(&format!(
                        "std::array<{}, {}> r_{rname} = {{}};",
                        cpp_type(ua.elem_w),
                        ua.count
                    ));
                } else {
                    let w = self.flat.signal(r).width;
                    self.line(&format!("{} r_{rname} = {{}};", cpp_type(w)));
                }
            }
            for isl in &dom.fused_islands {
                self.line(&format!(
                    "alignas(64) PipeOut_{} pipe_ring_{}[{}] = {{}};",
                    isl.id, isl.id, isl.depth
                ));
                self.line(&format!("uint32_t pipe_head_{} = 0;", isl.id));
            }
        }
        if self.use_state_cache && !self.analyzed.cached_state_wires.is_empty() {
            self.line("// --- Cached state-only combinational wires ---");
            for &wsig in &self.analyzed.cached_state_wires {
                let w = self.flat.signal(wsig).width;
                self.line(&format!(
                    "{} c_{} = {{}};",
                    cpp_type(w),
                    self.sig_names[wsig.0 as usize]
                ));
            }
        }
        if self.options.enable_trace {
            self.line("// --- Waveform trace mirror wires & file handles ---");
            let mut tw_list: Vec<FlatSigId> = self.traced_wires.iter().copied().collect();
            tw_list.sort();
            for wsig in tw_list {
                let w = self.flat.signal(wsig).width;
                self.line(&format!(
                    "{} tw_{} = {{}};",
                    cpp_type(w),
                    self.sig_names[wsig.0 as usize]
                ));
            }
            self.line("std::FILE* nw_fp_ = nullptr;");
            self.line("std::FILE* vcd_fp_ = nullptr;");
            self.line("std::vector<std::string> last_nw_hex_;");
            self.line("std::vector<std::string> last_vcd_bin_;");
        }

        self.indent -= 1;
        self.line("};");
        Ok(())
    }

    fn emit_eval_pipe(&mut self, isl: &PipelineIsland) -> Result<(), SimError> {
        let params: Vec<String> = isl
            .input_signals
            .iter()
            .enumerate()
            .map(|(i, &sig)| {
                let w = self.flat.signal(sig).width;
                format!("{} in_{i}", cpp_type(w))
            })
            .collect();
        let param_str = params.join(", ");
        let raw_name = if isl.invalid_guard.is_some() {
            format!("eval_pipe_{}_raw", isl.id)
        } else {
            format!("eval_pipe_{}", isl.id)
        };
        self.line(&format!(
            "[[gnu::always_inline]] inline PipeOut_{} {raw_name}({param_str}) const noexcept {{",
            isl.id,
        ));
        self.indent += 1;

        let mut locals: HashMap<FlatSigId, String> = HashMap::new();
        for (i, &sig) in isl.input_signals.iter().enumerate() {
            locals.insert(sig, format!("in_{i}"));
        }

        // Emit stages 0 .. depth - 1 sequentially using local C++ registers!
        for (s_idx, stage) in isl.stages.iter().enumerate() {
            self.line(&format!("// Stage {s_idx} (offset {})", stage.offset));
            // Declare local wires driven by this stage's comb_nodes (if not already declared).
            let mut stage_comb_wires = Vec::new();
            for &cnode in &stage.comb_nodes {
                collect_comb_node_written_sigs(cnode, self.flat, &mut stage_comb_wires);
            }
            stage_comb_wires.sort();
            stage_comb_wires.dedup();
            for wsig in stage_comb_wires {
                if let std::collections::hash_map::Entry::Vacant(slot) = locals.entry(wsig) {
                    let w = self.flat.signal(wsig).width;
                    let vname = format!("s{s_idx}_w_{}", self.sig_names[wsig.0 as usize]);
                    self.line(&format!("{} {vname} = {{}};", cpp_type(w)));
                    slot.insert(vname);
                }
            }
            // Emit this stage's comb_nodes.
            for &cnode in &stage.comb_nodes {
                let scope = ReadScope::PureLocal { locals: &locals };
                self.emit_comb_node(cnode, &scope, &locals)?;
            }

            // Declare local register outputs for this stage (computed from previous stage's locals!).
            let mut next_stage_reg_vars: HashMap<FlatSigId, String> = HashMap::new();
            for &reg in &stage.regs {
                let w = self.flat.signal(reg).width;
                let vname = format!("s{s_idx}_r_{}", self.sig_names[reg.0 as usize]);
                self.line(&format!("{} {vname} = {{}};", cpp_type(w)));
                next_stage_reg_vars.insert(reg, vname);
            }
            // Emit this stage's seq_stmts writing into `next_stage_reg_vars` while reading `locals`.
            let read_scope = ReadScope::PureLocal { locals: &locals };
            self.emit_stmts(&stage.seq_stmts, &read_scope, &next_stage_reg_vars)?;

            // Expose this stage's regs to stage `s_idx + 1`.
            for (reg, vname) in next_stage_reg_vars {
                locals.insert(reg, vname);
            }
        }

        // Pack final stage registers into `PipeOut_k`.
        self.line(&format!("PipeOut_{} _ret{{}};", isl.id));
        for (slot, &oreg) in isl.output_regs.iter().enumerate() {
            let vname = &locals[&oreg];
            self.line(&format!("_ret.o{slot} = {vname};"));
        }
        self.line("return _ret;");

        self.indent -= 1;
        self.line("}");

        // If an Option(T)/union InvalidGuard was statically proved, emit the constant
        // invalid output helper + short-circuiting wrapper `eval_pipe_k(...)`!
        if let Some(ref guard) = isl.invalid_guard {
            self.blank();
            self.line(&format!(
                "// Statically proved valid-guard: in_{}[{}:0] == {} => constant output (skips all {} stages!)",
                guard.input_idx,
                guard.tag_width - 1,
                guard.invalid_tag,
                isl.depth
            ));
            self.line(&format!(
                "static constexpr PipeOut_{} invalid_pipe_out_{}() noexcept {{",
                isl.id, isl.id
            ));
            self.indent += 1;
            self.line(&format!("PipeOut_{} _inv{{}};", isl.id));
            for (slot, c) in guard.output_consts.iter().enumerate() {
                self.line(&format!("_inv.o{slot} = {};", emit_const(c)));
            }
            self.line("return _inv;");
            self.indent -= 1;
            self.line("}");
            self.blank();

            let in_w = self.flat.signal(guard.input_sig).width;
            let call_args: Vec<String> = (0..isl.input_signals.len())
                .map(|i| format!("in_{i}"))
                .collect();
            self.line(&format!(
                "[[gnu::always_inline]] inline PipeOut_{} eval_pipe_{}({param_str}) const noexcept {{",
                isl.id, isl.id
            ));
            self.indent += 1;
            self.line(&format!(
                "if (neo_sim::slice<{in_w}, {}, 0>(in_{}) == {}ULL) return invalid_pipe_out_{}();",
                guard.tag_width - 1,
                guard.input_idx,
                guard.invalid_tag,
                isl.id
            ));
            self.line(&format!(
                "return eval_pipe_{}_raw({});",
                isl.id,
                call_args.join(", ")
            ));
            self.indent -= 1;
            self.line("}");
        }
        Ok(())
    }

    fn emit_init_pipe(&mut self, isl: &PipelineIsland) -> Result<(), SimError> {
        self.line(&format!(
            "void init_pipe_{}(bool from_reset) noexcept {{",
            isl.id
        ));
        self.indent += 1;
        self.line("(void)from_reset;");

        // Declare local stage register state `s_k` initialized to 0 (or reset constants).
        let mut reg_vars: HashMap<FlatSigId, String> = HashMap::new();
        for (s_idx, stage) in isl.stages.iter().enumerate() {
            for &reg in &stage.regs {
                let w = self.flat.signal(reg).width;
                let vname = format!("st{s_idx}_{}", self.sig_names[reg.0 as usize]);
                self.line(&format!("{} {vname} = {{}};", cpp_type(w)));
                reg_vars.insert(reg, vname);
            }
        }
        if isl.reset_policy == IslandResetPolicy::AllConstReset {
            self.line("if (from_reset) {");
            self.indent += 1;
            let empty = HashMap::new();
            let scope = ReadScope::PureLocal { locals: &empty };
            for stage in &isl.stages {
                self.emit_stmts(&stage.reset_stmts, &scope, &reg_vars)?;
            }
            self.indent -= 1;
            self.line("}");
        }

        // Slot 0 = initial/reset value of final stage.
        for (slot, &oreg) in isl.output_regs.iter().enumerate() {
            self.line(&format!(
                "pipe_ring_{}[0].o{slot} = {};",
                isl.id, reg_vars[&oreg]
            ));
        }

        // For age = 1 .. depth - 1: advance stages depth-1 down to 1 in reverse order!
        for age in 1..isl.depth {
            self.line(&format!("// Warmup cycle {age}"));
            self.line("{");
            self.indent += 1;
            for s_idx in (1..isl.depth).rev() {
                let stage = &isl.stages[s_idx];
                // Compute comb_nodes for stage `s_idx` into fresh locals.
                let mut locals = reg_vars.clone();
                let mut stage_wires = Vec::new();
                for &cnode in &stage.comb_nodes {
                    collect_comb_node_written_sigs(cnode, self.flat, &mut stage_wires);
                }
                stage_wires.sort();
                stage_wires.dedup();
                for wsig in stage_wires {
                    if let std::collections::hash_map::Entry::Vacant(slot) = locals.entry(wsig) {
                        let w = self.flat.signal(wsig).width;
                        let vname = format!("w_{s_idx}_{}", self.sig_names[wsig.0 as usize]);
                        self.line(&format!("{} {vname} = {{}};", cpp_type(w)));
                        slot.insert(vname);
                    }
                }
                for &cnode in &stage.comb_nodes {
                    let scope = ReadScope::PureLocal { locals: &locals };
                    self.emit_comb_node(cnode, &scope, &locals)?;
                }
                let read_scope = ReadScope::PureLocal { locals: &locals };
                self.emit_stmts(&stage.seq_stmts, &read_scope, &reg_vars)?;
            }
            for (slot, &oreg) in isl.output_regs.iter().enumerate() {
                self.line(&format!(
                    "pipe_ring_{}[{age}].o{slot} = {};",
                    isl.id, reg_vars[&oreg]
                ));
            }
            self.indent -= 1;
            self.line("}");
        }

        self.line(&format!("pipe_head_{} = 0;", isl.id));
        self.indent -= 1;
        self.line("}");
        Ok(())
    }

    fn emit_call_post_state_comb(&mut self) {
        if self.use_state_cache {
            self.line("eval_state_comb();");
            if !self.analyzed.input_output_comb_nodes.is_empty() {
                self.line("eval_comb();");
            }
        } else {
            self.line("eval_comb();");
        }
    }

    fn emit_eval_state_comb(&mut self) -> Result<(), SimError> {
        self.line("void eval_state_comb() noexcept {");
        self.indent += 1;
        self.emit_eval_state_comb_body(false)?;
        self.indent -= 1;
        self.line("}");
        Ok(())
    }

    /// Emits the statements of `eval_state_comb()`. With `as_locals`, output ports and cached
    /// `c_*` wires are declared as block-local variables that shadow the members of the same
    /// name, so the fused `run_<clk>()` loop keeps them in registers and drops unread outputs.
    fn emit_eval_state_comb_body(&mut self, as_locals: bool) -> Result<(), SimError> {
        let nodes = self.analyzed.state_output_comb_nodes.clone();
        let mut external_live: HashSet<FlatSigId> = self.cached_state_wire_set.clone();
        for p in &self.data_outputs {
            external_live.insert(p.signal);
        }
        let sparse_loops = find_sparse_comb_loops(&nodes, &external_live, self.flat);
        let mut all_absorbed: HashSet<CombNode> = HashSet::new();
        let mut loops_at: HashMap<usize, Vec<&SparseCombLoop>> = HashMap::new();
        for lp in &sparse_loops {
            all_absorbed.extend(lp.absorbed_nodes.iter().copied());
            loops_at.entry(lp.emit_at_index).or_default().push(lp);
        }

        let mut local_wires: HashMap<FlatSigId, String> = HashMap::new();
        let mut written = Vec::new();
        for &cnode in &nodes {
            if all_absorbed.contains(&cnode) {
                continue;
            }
            collect_comb_node_written_sigs(cnode, self.flat, &mut written);
        }
        for lp in &sparse_loops {
            for t in &lp.targets {
                written.push(t.dst_sig);
            }
        }
        written.sort();
        written.dedup();
        let mut dst_map: HashMap<FlatSigId, String> = HashMap::new();
        for &sig in &written {
            let fs = self.flat.signal(sig);
            let decl = if as_locals {
                format!("{} ", cpp_type(fs.width))
            } else {
                String::new()
            };
            if fs.kind == SignalKind::PortOutput {
                dst_map.insert(sig, cpp_ident(&fs.name));
                self.line(&format!("{decl}{} = {{}};", cpp_ident(&fs.name)));
            } else if self.cached_state_wire_set.contains(&sig) {
                let cname = format!("c_{}", self.sig_names[sig.0 as usize]);
                self.line(&format!("{decl}{cname} = {{}};"));
                local_wires.insert(sig, cname.clone());
                dst_map.insert(sig, cname);
            } else {
                let vname = format!("w_{}", self.sig_names[sig.0 as usize]);
                self.line(&format!("{} {vname} = {{}};", cpp_type(fs.width)));
                local_wires.insert(sig, vname.clone());
                dst_map.insert(sig, vname);
            }
        }
        let case_sinks = find_case_sinks(&nodes, &external_live, &all_absorbed, self.flat);
        let empty_ring = HashMap::new();
        for (pos, &cnode) in nodes.iter().enumerate() {
            if !all_absorbed.contains(&cnode) && !case_sinks.sunk_nodes.contains(&cnode) {
                let scope = ReadScope::Member {
                    overrides: &local_wires,
                    ring_elem_overrides: &empty_ring,
                };
                self.emit_comb_node_with_sinks(cnode, &scope, &dst_map, &case_sinks)?;
            }
            if let Some(lps) = loops_at.get(&pos) {
                let scope = ReadScope::Member {
                    overrides: &local_wires,
                    ring_elem_overrides: &empty_ring,
                };
                for lp in lps {
                    self.emit_sparse_comb_loop(lp, &scope, &dst_map)?;
                }
            }
        }
        Ok(())
    }

    fn emit_comb_idx_expr(
        &self,
        e: &CombIdxExpr,
        idx_var: &str,
        count: u32,
        scope: &ReadScope<'_>,
    ) -> Result<String, SimError> {
        match e {
            CombIdxExpr::Invariant(expr) => self.emit_expr(expr, scope),
            CombIdxExpr::LoopIndex { width } => {
                Ok(format!("static_cast<{}>({idx_var})", cpp_type(*width)))
            }
            CombIdxExpr::StridedSlice {
                sig,
                base_w,
                base_lo,
                stride,
                elem_w,
            } => {
                let base_s = self.read_sig(*sig, scope);
                if let Some(&ua) = self.unpacked_arrays.get(sig) {
                    Ok(format!(
                        "neo_sim::select_array<{}, {base_lo}, {stride}, {elem_w}, {count}, true, true>({base_s}, {idx_var})",
                        ua.elem_w
                    ))
                } else {
                    Ok(format!(
                        "neo_sim::select_strided<{base_w}, {base_lo}, {stride}, {elem_w}, {count}, true, true>({base_s}, {idx_var})"
                    ))
                }
            }
            CombIdxExpr::DynamicSelect {
                sig,
                base_w,
                base_lo,
                stride,
                elem_w,
                count: sel_count,
                default_zero,
                exact_pow2,
                index,
            } => {
                let base_s = self.read_sig(*sig, scope);
                let idx_s = self.emit_comb_idx_expr(index, idx_var, count, scope)?;
                if let Some(&ua) = self.unpacked_arrays.get(sig) {
                    Ok(format!(
                        "neo_sim::select_array<{}, {base_lo}, {stride}, {elem_w}, {sel_count}, {default_zero}, {exact_pow2}>({base_s}, static_cast<uint64_t>({idx_s}))",
                        ua.elem_w
                    ))
                } else {
                    Ok(format!(
                        "neo_sim::select_strided<{base_w}, {base_lo}, {stride}, {elem_w}, {sel_count}, {default_zero}, {exact_pow2}>({base_s}, static_cast<uint64_t>({idx_s}))"
                    ))
                }
            }
            CombIdxExpr::Unary { op, operand, width } => {
                let a = self.emit_comb_idx_expr(operand, idx_var, count, scope)?;
                Ok(match op {
                    UnaryOp::BitNot => format!("neo_sim::bit_not<{width}>({a})"),
                    UnaryOp::LogNot => format!("uint8_t(({a}) == 0)"),
                    UnaryOp::RedAnd => format!("neo_sim::red_and<{width}>({a})"),
                    UnaryOp::RedOr => format!("uint8_t(({a}) != 0)"),
                    UnaryOp::RedXor => format!("neo_sim::red_xor<{width}>({a})"),
                })
            }
            CombIdxExpr::Binary {
                op,
                lhs,
                rhs,
                width,
            } => {
                let l = self.emit_comb_idx_expr(lhs, idx_var, count, scope)?;
                let r = self.emit_comb_idx_expr(rhs, idx_var, count, scope)?;
                Ok(match op {
                    BinaryOp::Eq => format!("uint8_t(({l}) == ({r}))"),
                    BinaryOp::Neq => format!("uint8_t(({l}) != ({r}))"),
                    BinaryOp::ULt => format!("uint8_t(({l}) < ({r}))"),
                    BinaryOp::ULte => format!("uint8_t(({l}) <= ({r}))"),
                    BinaryOp::UGt => format!("uint8_t(({l}) > ({r}))"),
                    BinaryOp::UGte => format!("uint8_t(({l}) >= ({r}))"),
                    BinaryOp::BitAnd => format!("neo_sim::bit_and<{width}>({l}, {r})"),
                    BinaryOp::BitOr => format!("neo_sim::bit_or<{width}>({l}, {r})"),
                    BinaryOp::BitXor => format!("neo_sim::bit_xor<{width}>({l}, {r})"),
                    BinaryOp::Add => format!("neo_sim::add<{width}>({l}, {r})"),
                    BinaryOp::Sub => format!("neo_sim::sub<{width}>({l}, {r})"),
                    BinaryOp::Mul => format!("neo_sim::mul<{width}>({l}, {r})"),
                    _ => return Err(SimError::new(format!("unsupported comb idx binary op {op:?}"))),
                })
            }
        }
    }

    fn emit_sparse_comb_loop(
        &mut self,
        lp: &SparseCombLoop,
        scope: &ReadScope<'_>,
        dst_map: &HashMap<FlatSigId, String>,
    ) -> Result<(), SimError> {
        let has_inv = !lp.inv_guards.is_empty();
        if has_inv {
            let mut parts = Vec::with_capacity(lp.inv_guards.len());
            for g in &lp.inv_guards {
                let gs = self.emit_expr(g, scope)?;
                parts.push(to_bool_expr(&gs, g.width()));
            }
            self.line(&format!("if ({}) {{", parts.join(" && ")));
            self.indent += 1;
        }
        let mv = self.fresh_tmp("cm");
        let iv = self.fresh_tmp("ci");
        let mask_sl = self.read_packed_slice(lp.mask_sig, lp.mask_w, lp.mask_lo, lp.count, scope);
        self.line(&format!("uint64_t {mv} = static_cast<uint64_t>({mask_sl});"));
        self.line(&format!("while ({mv}) {{"));
        self.indent += 1;
        self.line(&format!(
            "const uint64_t {iv} = static_cast<uint64_t>(std::countr_zero({mv}));"
        ));
        self.line(&format!("{mv} &= ({mv} - 1ULL);"));
        let all_small_dst = lp
            .targets
            .iter()
            .all(|t| self.flat.signal(t.dst_sig).width <= 128);
        let has_common = !lp.common_slot_guards.is_empty();
        if all_small_dst {
            // Branchless bit-accumulate inside the sparse active-bit scan to avoid
            // data-dependent branch mispredictions on wakeup/ready predicates.
            let cg_var = if has_common {
                let cv = self.fresh_tmp("cg");
                let mut parts = Vec::with_capacity(lp.common_slot_guards.len());
                for cg in &lp.common_slot_guards {
                    let s = self.emit_comb_idx_expr(cg, &iv, lp.count, scope)?;
                    parts.push(format!("uint8_t(({s}) != 0)"));
                }
                self.line(&format!("const uint8_t {cv} = static_cast<uint8_t>({});", parts.join(" & ")));
                Some(cv)
            } else {
                None
            };
            for t in &lp.targets {
                let dst = dst_map[&t.dst_sig].clone();
                let dst_w = self.flat.signal(t.dst_sig).width;
                let ty = cpp_type(dst_w);
                let mut cond_parts = Vec::new();
                if let Some(cv) = &cg_var {
                    cond_parts.push(cv.clone());
                }
                for ec in &t.extra_conds {
                    let s = self.emit_comb_idx_expr(ec, &iv, lp.count, scope)?;
                    cond_parts.push(format!("uint8_t(({s}) != 0)"));
                }
                let bit_val = if cond_parts.is_empty() {
                    format!("static_cast<{ty}>(1)")
                } else {
                    format!("static_cast<{ty}>({})", cond_parts.join(" & "))
                };
                if t.dst_base_lo == 0 {
                    self.line(&format!("{dst} = static_cast<{ty}>({dst} | ({bit_val} << {iv}));"));
                } else {
                    self.line(&format!(
                        "{dst} = static_cast<{ty}>({dst} | ({bit_val} << ({} + {iv})));",
                        t.dst_base_lo
                    ));
                }
            }
        } else {
            if has_common {
                let mut parts = Vec::with_capacity(lp.common_slot_guards.len());
                for cg in &lp.common_slot_guards {
                    let s = self.emit_comb_idx_expr(cg, &iv, lp.count, scope)?;
                    parts.push(format!("(({s}) != 0)"));
                }
                self.line(&format!("if ({}) {{", parts.join(" && ")));
                self.indent += 1;
            }
            for t in &lp.targets {
                let dst = dst_map[&t.dst_sig].clone();
                let dst_w = self.flat.signal(t.dst_sig).width;
                let set_stmt = if dst_w <= 128 {
                    let ty = cpp_type(dst_w);
                    if t.dst_base_lo == 0 {
                        format!("{dst} = static_cast<{ty}>({dst} | (static_cast<{ty}>(1) << {iv}));")
                    } else {
                        format!(
                            "{dst} = static_cast<{ty}>({dst} | (static_cast<{ty}>(1) << ({} + {iv})));",
                            t.dst_base_lo
                        )
                    }
                } else {
                    format!(
                        "neo_sim::set_slice_strided<{dst_w}, {}, 1, 1, {}>({dst}, {iv}, static_cast<uint8_t>(1ULL));",
                        t.dst_base_lo, lp.count
                    )
                };
                if t.extra_conds.is_empty() {
                    self.line(&set_stmt);
                } else {
                    let mut parts = Vec::with_capacity(t.extra_conds.len());
                    for ec in &t.extra_conds {
                        let s = self.emit_comb_idx_expr(ec, &iv, lp.count, scope)?;
                        parts.push(format!("(({s}) != 0)"));
                    }
                    self.line(&format!("if ({}) {set_stmt}", parts.join(" && ")));
                }
            }
            if has_common {
                self.indent -= 1;
                self.line("}");
            }
        }
        self.indent -= 1;
        self.line("}");
        if has_inv {
            self.indent -= 1;
            self.line("}");
        }
        Ok(())
    }

    fn emit_eval_comb(&mut self) -> Result<(), SimError> {
        if self.use_state_cache && self.analyzed.input_output_comb_nodes.is_empty() {
            self.line("inline void eval_comb() noexcept {}");
            return Ok(());
        }
        self.line("void eval_comb() noexcept {");
        self.indent += 1;

        // When tracing is enabled, evaluate all non-owned combinational nodes so every traced
        // internal wire reflects the current cycle's exact value.
        let nodes: Vec<CombNode> = if self.options.enable_trace {
            let mut owned = HashSet::new();
            for dom in &self.analyzed.domains {
                for isl in &dom.fused_islands {
                    owned.extend(isl.owned_comb_nodes.iter().copied());
                }
            }
            self.analyzed
                .comb_topo
                .iter()
                .copied()
                .filter(|n| !owned.contains(n))
                .collect()
        } else if self.use_state_cache {
            self.analyzed.input_output_comb_nodes.clone()
        } else {
            self.analyzed.output_comb_nodes.clone()
        };

        let mut local_wires: HashMap<FlatSigId, String> = HashMap::new();
        let mut written = Vec::new();
        for &cnode in &nodes {
            collect_comb_node_written_sigs(cnode, self.flat, &mut written);
        }
        written.sort();
        written.dedup();
        let mut dst_map: HashMap<FlatSigId, String> = HashMap::new();
        for &sig in &written {
            let fs = self.flat.signal(sig);
            if fs.kind == SignalKind::PortOutput {
                dst_map.insert(sig, cpp_ident(&fs.name));
                // Zero-init output if only partially slice-assigned (safe & cheap).
                self.line(&format!("{} = {{}};", cpp_ident(&fs.name)));
            } else {
                let vname = format!("w_{}", self.sig_names[sig.0 as usize]);
                self.line(&format!("{} {vname} = {{}};", cpp_type(fs.width)));
                local_wires.insert(sig, vname.clone());
                dst_map.insert(sig, vname);
            }
        }
        let empty_ring = HashMap::new();
        for &cnode in &nodes {
            let scope = ReadScope::Member {
                overrides: &local_wires,
                ring_elem_overrides: &empty_ring,
            };
            self.emit_comb_node(cnode, &scope, &dst_map)?;
        }
        if self.options.enable_trace {
            for &sig in &written {
                if self.traced_wires.contains(&sig) {
                    let sname = &self.sig_names[sig.0 as usize];
                    self.line(&format!("tw_{sname} = w_{sname};"));
                }
            }
        }

        self.indent -= 1;
        self.line("}");
        Ok(())
    }

    fn emit_clock_methods(
        &mut self,
        clk: &FlatClock,
        dom: &ClockDomainAnalysis,
    ) -> Result<(), SimError> {
        let cname = cpp_ident(&clk.name);

        // --- 1. Steady-state `step_<clk>()` (zero reset branches!) ---
        self.line(&format!("void step_{cname}() noexcept {{"));
        self.indent += 1;
        self.emit_domain_step_body(dom, false)?;
        self.emit_call_post_state_comb();
        if self.options.enable_trace {
            self.line(&format!(
                "if (trace_enabled && (nw_fp_ || vcd_fp_)) trace_record(\"{cname}\", false);"
            ));
        }
        self.indent -= 1;
        self.line("}");
        self.blank();

        if self.fused_run_eligible() {
            self.emit_fused_run(&cname, dom)?;
            self.blank();
        }

        // --- 2. Reset step `step_<clk>_reset()` + `step_<clk>_checked()` ---
        if let Some(rst_port_name) = &clk.reset_port_name {
            let rident = cpp_ident(rst_port_name);
            if clk.reset_kind == Some(IrResetKind::Async) {
                self.line(&format!("void apply_async_reset_{cname}() noexcept {{"));
                self.indent += 1;
                let empty = HashMap::new();
                let scope = ReadScope::PureLocal { locals: &empty };
                let reg_dsts = self.stateful_reg_member_map(dom);
                self.emit_stmts(&dom.stateful_reset_stmts, &scope, &reg_dsts)?;
                for isl in &dom.fused_islands {
                    if isl.reset_policy == IslandResetPolicy::AllConstReset {
                        self.line(&format!("init_pipe_{}(true);", isl.id));
                    }
                }
                self.emit_call_post_state_comb();
                if self.options.enable_trace {
                    self.line(&format!(
                        "if (trace_enabled && (nw_fp_ || vcd_fp_)) trace_record(\"{cname}\", true);"
                    ));
                }
                self.indent -= 1;
                self.line("}");
                self.blank();
            }

            self.line(&format!("void step_{cname}_reset() noexcept {{"));
            self.indent += 1;
            self.emit_domain_step_body(dom, true)?;
            self.emit_call_post_state_comb();
            if self.options.enable_trace {
                self.line(&format!(
                    "if (trace_enabled && (nw_fp_ || vcd_fp_)) trace_record(\"{cname}\", true);"
                ));
            }
            self.indent -= 1;
            self.line("}");
            self.blank();

            let active_cond = if clk.reset_active_low {
                format!("({rident} == 0)")
            } else {
                format!("({rident} != 0)")
            };
            self.line(&format!("inline void step_{cname}_checked() noexcept {{"));
            self.indent += 1;
            self.line(&format!(
                "if (__builtin_expect({active_cond}, 0)) {{ step_{cname}_reset(); }} else {{ step_{cname}(); }}"
            ));
            self.indent -= 1;
            self.line("}");
            self.blank();
        }

        // --- 3. `step_batch_<clk>` and `step_batch_<clk>_soa` ---
        self.emit_batch_methods(clk, dom)?;

        Ok(())
    }

    /// The fused driver needs every output to be a function of state alone, so that `io` can
    /// read this cycle's outputs before it supplies the inputs for the edge.
    fn fused_run_eligible(&self) -> bool {
        self.use_state_cache
            && self.analyzed.input_output_comb_nodes.is_empty()
            && !self.options.enable_trace
            && self.flat.clocks.len() == 1
    }

    /// Emits `run_<clk>(io, n)`: `n` steady-state cycles of `step_<clk>()` in one inlined loop.
    /// Each iteration computes the state-only combinational logic into locals (shadowing the
    /// `c_*` cache and output members), hands the outputs to `io(const Outputs&, Inputs&)`,
    /// copies the inputs it wrote into the input members, and runs the clock edge. The cache
    /// members are refreshed once when the loop ends.
    fn emit_fused_run(&mut self, cname: &str, dom: &ClockDomainAnalysis) -> Result<(), SimError> {
        let label = format!("_run_exit_{cname}");
        self.line(
            "// Runs up to `n` steady-state cycles without sampling reset. Before each edge,",
        );
        self.line(
            "// `io(const Outputs&, Inputs&) -> bool` sees the outputs of the current state and",
        );
        self.line(
            "// sets the inputs; returning false stops before that edge. Returns cycles stepped.",
        );
        self.line("template <class IO>");
        self.line(&format!(
            "[[gnu::always_inline]] inline uint64_t run_{cname}(IO&& io, uint64_t n) noexcept {{"
        ));
        self.indent += 1;
        let outs: Vec<String> = self
            .data_outputs
            .iter()
            .map(|p| cpp_ident(&p.name))
            .collect();
        let ins: Vec<String> = self
            .data_inputs
            .iter()
            .map(|p| cpp_ident(&p.name))
            .collect();
        self.line(&format!("Inputs _in{{{}}};", ins.join(", ")));
        self.line("uint64_t _it = 0;");
        self.line("for (; _it < n; ++_it) {");
        self.indent += 1;
        self.emit_eval_state_comb_body(true)?;
        self.line(&format!("const Outputs _o{{{}}};", outs.join(", ")));
        self.line("if (!io(_o, _in)) break;");
        self.assert_exit_label = Some(label.clone());
        self.assert_exit_used = false;
        self.line("{");
        self.indent += 1;
        for name in &ins {
            self.line(&format!("const auto& {name} = _in.{name};"));
        }
        let body = self.emit_domain_step_body(dom, false);
        self.indent -= 1;
        self.assert_exit_label = None;
        body?;
        self.line("}");
        self.indent -= 1;
        self.line("}");
        if self.assert_exit_used {
            self.line(&format!("{label}:"));
        }
        for name in &ins {
            self.line(&format!("{name} = _in.{name};"));
        }
        self.line("eval_state_comb();");
        self.line("return _it;");
        self.indent -= 1;
        self.line("}");
        Ok(())
    }

    fn emit_edge_effects(
        &mut self,
        dom: &ClockDomainAnalysis,
        reset_active: bool,
        scope: &ReadScope<'_>,
    ) {
        for check in &self.flat.assertions {
            if check.clock != dom.clock || (reset_active && check.disabled_on_reset) {
                continue;
            }
            let pred = self.read_sig(check.predicate, scope);
            let msg = escape_c_str(&check.message);
            self.line(&format!("if (!({pred})) {{"));
            self.line(&format!("  neo_assertion_failure = \"{msg}\";"));
            if self.options.enable_trace {
                let cname = cpp_ident(&self.flat.clocks[dom.clock.0 as usize].name);
                self.line(&format!("  if (trace_enabled && (nw_fp_ || vcd_fp_)) {{ eval_comb(); trace_record(\"{cname}\", false); }}"));
            }
            if let Some(label) = self.assert_exit_label.clone() {
                self.line(&format!("  if (neo_capture_assertions) goto {label};"));
                self.assert_exit_used = true;
            } else {
                self.line("  if (neo_capture_assertions) return;");
            }
            self.line("  std::fprintf(stderr, \"%s\\n\", neo_assertion_failure);");
            self.line("  std::exit(EXIT_FAILURE);");
            self.line("}");
        }
        for (i, ram) in self.flat.memories.iter().enumerate() {
            if ram.clock == dom.clock {
                self.emit_memory_edge(i, ram, scope);
            }
        }
    }

    fn emit_domain_step_body(
        &mut self,
        dom: &ClockDomainAnalysis,
        reset_active: bool,
    ) -> Result<(), SimError> {
        // Compute pre_seq_comb_nodes (skipping nodes already cached by `eval_state_comb`)
        // first so `collect_safe_wire_defs` only expands into wires/outputs available in scope.
        let pre_nodes: Vec<CombNode> = dom
            .pre_seq_comb_nodes
            .iter()
            .copied()
            .filter(|n| !self.state_output_comb_set.contains(n))
            .collect();
        let mut available_wires = self.cached_state_wire_set.clone();
        let mut available_outputs = self.cached_state_output_set.clone();
        {
            let mut pre_written = Vec::new();
            for &cnode in &pre_nodes {
                collect_comb_node_written_sigs(cnode, self.flat, &mut pre_written);
            }
            for sig in pre_written {
                match self.flat.signal(sig).kind {
                    SignalKind::Wire => {
                        available_wires.insert(sig);
                    }
                    SignalKind::PortOutput => {
                        available_outputs.insert(sig);
                    }
                    SignalKind::PortInput | SignalKind::Reg => {}
                }
            }
        }

        // Pre-optimize sequential statements so guard analysis sees the exact compressed reads.
        let shadow_set: HashSet<FlatSigId> = dom.needs_shadow_regs.iter().copied().collect();
        let unshadowed_written: HashSet<FlatSigId> = dom
            .stateful_regs
            .iter()
            .copied()
            .filter(|r| !shadow_set.contains(r))
            .collect();
        let wire_defs = collect_safe_wire_defs(
            self.flat,
            &unshadowed_written,
            &available_wires,
            &available_outputs,
        );
        let opt_reset_seq = if reset_active {
            Vec::new()
        } else {
            optimize_seq_stmts(&dom.stateful_reset_seq_stmts, &wire_defs, self.flat)
        };
        let opt_unreset_seq =
            optimize_seq_stmts(&dom.stateful_unreset_seq_stmts, &wire_defs, self.flat);

        // Plan dead-wire pruning + demand-driven 1-bit guards.
        let mut unconditional_reads: HashSet<FlatSigId> = HashSet::new();
        for check in &self.flat.assertions {
            if check.clock == dom.clock && !(reset_active && check.disabled_on_reset) {
                unconditional_reads.insert(check.predicate);
            }
        }
        for ram in &self.flat.memories {
            if ram.clock == dom.clock {
                unconditional_reads.extend([ram.waddr, ram.wdata, ram.wmask]);
                unconditional_reads.extend(ram.enable);
                if ram.synchronous {
                    unconditional_reads.insert(ram.raddr);
                }
            }
        }
        for isl in &dom.fused_islands {
            if !(reset_active && isl.reset_policy == IslandResetPolicy::AllConstReset) {
                unconditional_reads.extend(isl.input_signals.iter().copied());
                if let Some(gate) = &isl.gate {
                    let mut sigs = HashSet::new();
                    collect_expr_sigs(gate, &mut sigs);
                    unconditional_reads.extend(sigs);
                }
            }
        }
        let mut combined_seq = opt_reset_seq.clone();
        combined_seq.extend(opt_unreset_seq.iter().cloned());
        let guard_plan = plan_pre_seq_guards(
            &pre_nodes,
            &combined_seq,
            &wire_defs,
            &self.guaranteed_onehot,
            &unconditional_reads,
            &self.cached_state_wire_set,
            &self.cached_state_output_set,
            self.flat,
        );

        let mut local_wires: HashMap<FlatSigId, String> = HashMap::new();
        let mut dst_map: HashMap<FlatSigId, String> = HashMap::new();
        let mut written = Vec::new();
        for &cnode in &pre_nodes {
            collect_comb_node_written_sigs(cnode, self.flat, &mut written);
        }
        written.sort();
        written.dedup();
        written.retain(|s| !guard_plan.dead_sigs.contains(s));
        for sig in written {
            let fs = self.flat.signal(sig);
            let vname = format!("w_{}", self.sig_names[sig.0 as usize]);
            self.line(&format!("{} {vname} = {{}};", cpp_type(fs.width)));
            local_wires.insert(sig, vname.clone());
            dst_map.insert(sig, vname);
        }
        let mut seq_external_uses = unconditional_reads.clone();
        {
            let mut sw = HashSet::new();
            collect_stmt_sig_io(&combined_seq, &mut sw, &mut seq_external_uses);
        }
        for gs in guard_plan.node_guards.values() {
            seq_external_uses.extend(gs.iter().copied());
        }
        let mut dead_nodes: HashSet<CombNode> = HashSet::new();
        for &cnode in &pre_nodes {
            let mut ws = Vec::new();
            collect_comb_node_written_sigs(cnode, self.flat, &mut ws);
            if !ws.is_empty() && ws.iter().all(|s| guard_plan.dead_sigs.contains(s)) {
                dead_nodes.insert(cnode);
            }
        }
        let case_sinks = find_case_sinks(&pre_nodes, &seq_external_uses, &dead_nodes, self.flat);

        let empty_ring = HashMap::new();
        let mut active_guards: Vec<FlatSigId> = Vec::new();
        let empty_guards: Vec<FlatSigId> = Vec::new();
        for &cnode in &pre_nodes {
            if dead_nodes.contains(&cnode) || case_sinks.sunk_nodes.contains(&cnode) {
                continue;
            }
            let desired_guards = guard_plan.node_guards.get(&cnode).unwrap_or(&empty_guards);
            let common_len = active_guards
                .iter()
                .zip(desired_guards.iter())
                .take_while(|(a, b)| a == b)
                .count();
            while active_guards.len() > common_len {
                active_guards.pop();
                self.indent -= 1;
                self.line("}");
            }
            for &g in &desired_guards[common_len..] {
                let gscope = ReadScope::Member {
                    overrides: &local_wires,
                    ring_elem_overrides: &empty_ring,
                };
                let gs = self.read_sig(g, &gscope);
                self.line(&format!("if (({gs}) != 0) {{"));
                self.indent += 1;
                active_guards.push(g);
            }
            let scope = ReadScope::Member {
                overrides: &local_wires,
                ring_elem_overrides: &empty_ring,
            };
            self.emit_comb_node_with_sinks(cnode, &scope, &dst_map, &case_sinks)?;
        }
        while active_guards.pop().is_some() {
            self.indent -= 1;
            self.line("}");
        }

        // All operands still have their pre-edge values. Check assertions before
        // changing state and sample synchronous outputs before updating RAM.
        let scope = ReadScope::Member {
            overrides: &local_wires,
            ring_elem_overrides: &empty_ring,
        };
        self.emit_edge_effects(dom, reset_active, &scope);

        // Compute fused pipeline next values (using current pre-posedge state!).
        let mut evaluated_islands = Vec::new();
        for isl in &dom.fused_islands {
            if reset_active && isl.reset_policy == IslandResetPolicy::AllConstReset {
                continue;
            }
            let scope = ReadScope::Member {
                overrides: &local_wires,
                ring_elem_overrides: &empty_ring,
            };
            let args: Vec<String> = isl
                .input_signals
                .iter()
                .map(|&s| self.read_sig(s, &scope))
                .collect();
            let id = isl.id;
            if let Some(gate) = &isl.gate {
                // A stalled pipeline keeps every stage, so its ring neither fills nor rotates.
                let en = self.emit_cond_bool(gate, &scope)?;
                self.line(&format!("const bool _pipe_en_{id} = {en};"));
                self.line(&format!("PipeOut_{id} _pipe_next_{id}{{}};"));
                self.line(&format!(
                    "if (_pipe_en_{id}) _pipe_next_{id} = eval_pipe_{id}({});",
                    args.join(", ")
                ));
            } else {
                self.line(&format!(
                    "PipeOut_{id} _pipe_next_{id} = eval_pipe_{id}({});",
                    args.join(", ")
                ));
            }
            evaluated_islands.push(isl);
        }

        // Snapshot NBA shadow regs (only stateful regs that are read during seq!).
        let mut read_overrides = local_wires;
        for &r in &dom.needs_shadow_regs {
            let rname = &self.sig_names[r.0 as usize];
            let old_name = format!("_old_{rname}");
            if let Some(&ua) = self.unpacked_arrays.get(&r) {
                self.line(&format!(
                    "std::array<{}, {}> {old_name} = r_{rname};",
                    cpp_type(ua.elem_w),
                    ua.count
                ));
            } else {
                let w = self.flat.signal(r).width;
                self.line(&format!("{} {old_name} = r_{rname};", cpp_type(w)));
            }
            read_overrides.insert(r, old_name);
        }

        // Update stateful registers.
        let reg_dsts = self.stateful_reg_member_map(dom);
        let read_scope = ReadScope::Member {
            overrides: &read_overrides,
            ring_elem_overrides: &empty_ring,
        };
        if reset_active {
            // Resettable stateful regs take their reset constants; unreset stateful regs advance normally!
            let empty = HashMap::new();
            let const_scope = ReadScope::PureLocal { locals: &empty };
            self.emit_seq_stmts(dom, &dom.stateful_reset_stmts, &const_scope, &reg_dsts, false)?;
            self.emit_stmts_with_seq_opt(&opt_unreset_seq, &wire_defs, &read_scope, &reg_dsts)?;
        } else {
            self.emit_stmts_with_seq_opt(&opt_reset_seq, &wire_defs, &read_scope, &reg_dsts)?;
            self.emit_stmts_with_seq_opt(&opt_unreset_seq, &wire_defs, &read_scope, &reg_dsts)?;
        }

        // Commit fused pipeline ring updates (or reset rings).
        for isl in &dom.fused_islands {
            if reset_active && isl.reset_policy == IslandResetPolicy::AllConstReset {
                self.line(&format!("init_pipe_{}(true);", isl.id));
            } else if evaluated_islands.iter().any(|e| e.id == isl.id) {
                let id = isl.id;
                if isl.gate.is_some() {
                    self.line(&format!("if (_pipe_en_{id}) {{"));
                    self.indent += 1;
                }
                self.line(&format!(
                    "pipe_ring_{id}[pipe_head_{id}] = _pipe_next_{id};"
                ));
                self.line(&format!(
                    "if (++pipe_head_{id} == {}) pipe_head_{id} = 0;",
                    isl.depth
                ));
                if isl.gate.is_some() {
                    self.indent -= 1;
                    self.line("}");
                }
            }
        }

        Ok(())
    }

    fn emit_batch_methods(
        &mut self,
        clk: &FlatClock,
        dom: &ClockDomainAnalysis,
    ) -> Result<(), SimError> {
        let cname = cpp_ident(&clk.name);
        let soa_params = self.soa_param_list();

        match dom.batch_strategy {
            BatchStrategy::OpenLoopVectorized { island_id, depth } => {
                let isl = self.islands[&island_id];
                // Emit a helper that converts `PipeOut_k` -> `Outputs` (evaluating domain_output_comb_nodes).
                self.emit_pipe_out_to_outputs_helper(isl, dom)?;
                self.blank();

                if self.flat.clocks.len() == 1 {
                    // 1. AoS `step_batch_<clk>`
                    self.line(&format!(
                        "void step_batch_{cname}(const Inputs* __restrict__ in, Outputs* __restrict__ out, size_t n) noexcept {{"
                    ));
                    self.indent += 1;
                    self.emit_open_loop_batch_body(isl, dom, depth, &cname, false, false)?;
                    self.indent -= 1;
                    self.line("}");
                    self.blank();

                    // 2. SoA `step_batch_<clk>_soa` (peak SIMD throughput, zero gather/scatter!)
                    self.line(&format!(
                        "void step_batch_{cname}_soa({soa_params}) noexcept {{"
                    ));
                    self.indent += 1;
                    self.emit_open_loop_batch_body(isl, dom, depth, &cname, true, false)?;
                    self.indent -= 1;
                    self.line("}");
                } else {
                    // Multi-clock domain-isolated thread-safe SoA SIMD batch method!
                    // Touches ONLY this clock domain's ring buffer & ports -> zero locks, zero false sharing!
                    let dom_soa_params = self.domain_soa_param_list(isl, dom);
                    self.line(&format!(
                        "// Thread-safe domain-isolated vectorized batch step for clock `{cname}`."
                    ));
                    self.line(&format!(
                        "void step_batch_{cname}_domain_soa({dom_soa_params}) noexcept {{"
                    ));
                    self.indent += 1;
                    self.emit_open_loop_batch_body(isl, dom, depth, &cname, true, true)?;
                    self.indent -= 1;
                    self.line("}");
                }
            }
            BatchStrategy::ClosedLoopSuperStep { k_min } => {
                // Skip super-stepping when all fused islands are zero-compute delay lines paired
                // with a large stateful domain: duplicating the stateful body inflates compile time
                // and I-cache footprint with no SIMD compute to amortize.
                let trivial_delay_in_large_domain = dom.stateful_regs.len() >= 8
                    && !dom.fused_islands.iter().any(island_has_comb_work);
                // 1. AoS `step_batch_<clk>`
                self.line(&format!(
                    "void step_batch_{cname}(const Inputs* __restrict__ in, Outputs* __restrict__ out, size_t n) noexcept {{"
                ));
                self.indent += 1;
                if trivial_delay_in_large_domain {
                    self.emit_scalar_batch_loop(&cname, false);
                } else {
                    self.emit_closed_loop_superstep_body(dom, k_min, &cname, false)?;
                }
                self.indent -= 1;
                self.line("}");
                self.blank();

                // 2. SoA `step_batch_<clk>_soa`
                self.line(&format!(
                    "void step_batch_{cname}_soa({soa_params}) noexcept {{"
                ));
                self.indent += 1;
                if trivial_delay_in_large_domain {
                    self.emit_scalar_batch_loop(&cname, true);
                } else {
                    self.emit_closed_loop_superstep_body(dom, k_min, &cname, true)?;
                }
                self.indent -= 1;
                self.line("}");
            }
            BatchStrategy::StandardLoop => {
                // Tight batched loop (hoisted reset, zero convergence overhead).
                self.line(&format!(
                    "void step_batch_{cname}(const Inputs* __restrict__ in, Outputs* __restrict__ out, size_t n) noexcept {{"
                ));
                self.indent += 1;
                self.emit_scalar_batch_loop(&cname, false);
                self.indent -= 1;
                self.line("}");
                self.blank();

                self.line(&format!(
                    "void step_batch_{cname}_soa({soa_params}) noexcept {{"
                ));
                self.indent += 1;
                self.emit_scalar_batch_loop(&cname, true);
                self.indent -= 1;
                self.line("}");
            }
        }
        Ok(())
    }

    fn domain_soa_param_list(&self, isl: &PipelineIsland, dom: &ClockDomainAnalysis) -> String {
        let mut parts = Vec::new();
        for &s in &isl.input_signals {
            let fs = self.flat.signal(s);
            let pname = cpp_ident(&fs.name);
            parts.push(format!(
                "const {}* __restrict__ in_{pname}",
                cpp_type(fs.width)
            ));
        }
        for &s in &dom.domain_output_ports {
            let fs = self.flat.signal(s);
            let pname = cpp_ident(&fs.name);
            parts.push(format!("{}* __restrict__ out_{pname}", cpp_type(fs.width)));
        }
        parts.push("size_t n".to_string());
        parts.join(", ")
    }

    fn emit_pipe_out_to_outputs_helper(
        &mut self,
        isl: &PipelineIsland,
        dom: &ClockDomainAnalysis,
    ) -> Result<(), SimError> {
        self.line(&format!(
            "[[gnu::always_inline]] inline Outputs materialize_out_{}(const PipeOut_{}& _po) const noexcept {{",
            isl.id, isl.id
        ));
        self.indent += 1;
        self.line("Outputs _res{};");

        let mut locals: HashMap<FlatSigId, String> = HashMap::new();
        for (slot, &oreg) in isl.output_regs.iter().enumerate() {
            locals.insert(oreg, format!("_po.o{slot}"));
        }
        let mut written = Vec::new();
        for &cnode in &dom.domain_output_comb_nodes {
            collect_comb_node_written_sigs(cnode, self.flat, &mut written);
        }
        written.sort();
        written.dedup();
        let mut dst_map: HashMap<FlatSigId, String> = HashMap::new();
        for sig in written {
            let fs = self.flat.signal(sig);
            if fs.kind == SignalKind::PortOutput {
                dst_map.insert(sig, format!("_res.{}", cpp_ident(&fs.name)));
            } else {
                let vname = format!("w_{}", self.sig_names[sig.0 as usize]);
                self.line(&format!("{} {vname} = {{}};", cpp_type(fs.width)));
                locals.insert(sig, vname.clone());
                dst_map.insert(sig, vname);
            }
        }
        for &cnode in &dom.domain_output_comb_nodes {
            let scope = ReadScope::PureLocal { locals: &locals };
            self.emit_comb_node(cnode, &scope, &dst_map)?;
        }
        self.line("return _res;");
        self.indent -= 1;
        self.line("}");
        Ok(())
    }

    fn emit_open_loop_batch_body(
        &mut self,
        isl: &PipelineIsland,
        dom: &ClockDomainAnalysis,
        depth: usize,
        cname: &str,
        soa: bool,
        domain_isolated: bool,
    ) -> Result<(), SimError> {
        let id = isl.id;
        let dom_inputs: Vec<String> = if domain_isolated {
            isl.input_signals
                .iter()
                .map(|&s| cpp_ident(&self.flat.signal(s).name))
                .collect()
        } else {
            self.data_inputs
                .iter()
                .map(|p| cpp_ident(&p.name))
                .collect()
        };
        let dom_outputs: Vec<String> = if domain_isolated {
            dom.domain_output_ports
                .iter()
                .map(|&s| cpp_ident(&self.flat.signal(s).name))
                .collect()
        } else {
            self.data_outputs
                .iter()
                .map(|p| cpp_ident(&p.name))
                .collect()
        };

        if let Some(gate) = &isl.gate {
            return self.emit_gated_open_loop_batch_body(
                isl,
                gate,
                depth,
                soa,
                &dom_inputs,
                &dom_outputs,
            );
        }

        // Fallback for n < depth: just run scalar ring advance.
        self.line(&format!("if (n < {depth}) {{"));
        self.indent += 1;
        self.line("for (size_t i = 0; i < n; ++i) {");
        self.indent += 1;
        if domain_isolated {
            let eval_args: Vec<String> = isl
                .input_signals
                .iter()
                .map(|&s| format!("in_{}[i]", cpp_ident(&self.flat.signal(s).name)))
                .collect();
            self.line(&format!(
                "pipe_ring_{id}[pipe_head_{id}] = eval_pipe_{id}({});",
                eval_args.join(", ")
            ));
            self.line(&format!(
                "if (++pipe_head_{id} == {depth}) pipe_head_{id} = 0;"
            ));
            self.line(&format!(
                "const Outputs _o = materialize_out_{id}(pipe_ring_{id}[pipe_head_{id}]);"
            ));
            for pname in &dom_outputs {
                self.line(&format!("out_{pname}[i] = _o.{pname};"));
            }
        } else {
            for pname in &dom_inputs {
                if soa {
                    self.line(&format!("{pname} = in_{pname}[i];"));
                } else {
                    self.line(&format!("{pname} = in[i].{pname};"));
                }
            }
            self.line(&format!("step_{cname}();"));
            for pname in &dom_outputs {
                if soa {
                    self.line(&format!("out_{pname}[i] = {pname};"));
                } else {
                    self.line(&format!("out[i].{pname} = {pname};"));
                }
            }
        }
        self.indent -= 1;
        self.line("}");
        self.line("return;");
        self.indent -= 1;
        self.line("}");
        self.blank();

        // Step 1: Drain first `depth - 1` pre-buffered outputs from the ring.
        self.line(&format!(
            "// 1. Drain {} pre-buffered outputs from ring",
            depth - 1
        ));
        self.line(&format!("for (size_t i = 0; i < {}; ++i) {{", depth - 1));
        self.indent += 1;
        self.line(&format!(
            "const size_t idx = (pipe_head_{id} + 1 + i) % {depth};"
        ));
        self.line(&format!(
            "const Outputs _o = materialize_out_{id}(pipe_ring_{id}[idx]);"
        ));
        for pname in &dom_outputs {
            if soa {
                self.line(&format!("out_{pname}[i] = _o.{pname};"));
            } else {
                self.line(&format!("out[i].{pname} = _o.{pname};"));
            }
        }
        self.indent -= 1;
        self.line("}");
        self.blank();

        // Step 2: Pure time-parallel vectorizable SIMD map loop!
        // `out[i + (L - 1)] = F(in[i])` for `i = 0 .. n - L` (inclusive).
        self.line(&format!("const size_t main_n = n - {} + 1;", depth));
        if let Some(ref guard) = isl.invalid_guard {
            let guard_in_w = self.flat.signal(guard.input_sig).width;
            let guard_in_name = cpp_ident(&self.flat.signal(guard.input_sig).name);
            let guard_access = |idx_expr: &str| -> String {
                if soa {
                    format!("in_{guard_in_name}[{idx_expr}]")
                } else {
                    format!("in[{idx_expr}].{guard_in_name}")
                }
            };
            let eval_args_at = |idx_expr: &str| -> String {
                isl.input_signals
                    .iter()
                    .map(|&s| {
                        let sname = cpp_ident(&self.flat.signal(s).name);
                        if soa {
                            format!("in_{sname}[{idx_expr}]")
                        } else {
                            format!("in[{idx_expr}].{sname}")
                        }
                    })
                    .collect::<Vec<_>>()
                    .join(", ")
            };

            self.line(&format!(
                "// 2. Adaptive 8-lane valid-guarded SIMD loop (depth={depth}, Option/Union guard proved!)"
            ));
            self.line(&format!(
                "const Outputs _inv_out = materialize_out_{id}(invalid_pipe_out_{id}());"
            ));
            self.line("size_t i = 0;");
            self.line("for (; i + 8 <= main_n; i += 8) {");
            self.indent += 1;
            self.line("uint32_t _vmask = 0;");
            self.line("for (size_t k = 0; k < 8; ++k) {");
            self.indent += 1;
            self.line(&format!(
                "_vmask |= uint32_t(neo_sim::slice<{guard_in_w}, {}, 0>({}) != {}ULL) << k;",
                guard.tag_width - 1,
                guard_access("i + k"),
                guard.invalid_tag
            ));
            self.indent -= 1;
            self.line("}");
            self.line("if (_vmask == 0) {");
            self.indent += 1;
            self.line("// All 8 cycles Invalid: skip all stages completely!");
            self.line("for (size_t k = 0; k < 8; ++k) {");
            self.indent += 1;
            for pname in &dom_outputs {
                if soa {
                    self.line(&format!(
                        "out_{pname}[i + {} + k] = _inv_out.{pname};",
                        depth - 1
                    ));
                } else {
                    self.line(&format!(
                        "out[i + {} + k].{pname} = _inv_out.{pname};",
                        depth - 1
                    ));
                }
            }
            self.indent -= 1;
            self.line("}");
            self.indent -= 1;
            self.line("} else if (__builtin_popcount(_vmask) <= 2) {");
            self.indent += 1;
            self.line("// Sparse chunk (1-2 valid lanes): evaluate only valid lanes!");
            self.line("for (size_t k = 0; k < 8; ++k) {");
            self.indent += 1;
            self.line("if ((_vmask >> k) & 1U) {");
            self.indent += 1;
            self.line(&format!(
                "const Outputs _o = materialize_out_{id}(eval_pipe_{id}_raw({}));",
                eval_args_at("i + k")
            ));
            for pname in &dom_outputs {
                if soa {
                    self.line(&format!("out_{pname}[i + {} + k] = _o.{pname};", depth - 1));
                } else {
                    self.line(&format!("out[i + {} + k].{pname} = _o.{pname};", depth - 1));
                }
            }
            self.indent -= 1;
            self.line("} else {");
            self.indent += 1;
            for pname in &dom_outputs {
                if soa {
                    self.line(&format!(
                        "out_{pname}[i + {} + k] = _inv_out.{pname};",
                        depth - 1
                    ));
                } else {
                    self.line(&format!(
                        "out[i + {} + k].{pname} = _inv_out.{pname};",
                        depth - 1
                    ));
                }
            }
            self.indent -= 1;
            self.line("}");
            self.indent -= 1;
            self.line("}");
            self.indent -= 1;
            self.line("} else {");
            self.indent += 1;
            self.line("// Dense chunk (3-8 valid lanes): full 8-wide branchless SIMD!");
            self.line("#if defined(__clang__)");
            self.line("#pragma clang loop vectorize(enable) interleave(enable)");
            self.line("#elif defined(__GNUC__)");
            self.line("#pragma GCC ivdep");
            self.line("#endif");
            self.line("for (size_t k = 0; k < 8; ++k) {");
            self.indent += 1;
            self.line(&format!(
                "const Outputs _o = materialize_out_{id}(eval_pipe_{id}_raw({}));",
                eval_args_at("i + k")
            ));
            for pname in &dom_outputs {
                if soa {
                    self.line(&format!("out_{pname}[i + {} + k] = _o.{pname};", depth - 1));
                } else {
                    self.line(&format!("out[i + {} + k].{pname} = _o.{pname};", depth - 1));
                }
            }
            self.indent -= 1;
            self.line("}");
            self.indent -= 1;
            self.line("}");
            self.indent -= 1;
            self.line("}");
            // Trailing < 8 iterations
            self.line("for (; i < main_n; ++i) {");
            self.indent += 1;
            self.line(&format!(
                "const Outputs _o = materialize_out_{id}(eval_pipe_{id}({}));",
                eval_args_at("i")
            ));
            for pname in &dom_outputs {
                if soa {
                    self.line(&format!("out_{pname}[i + {}] = _o.{pname};", depth - 1));
                } else {
                    self.line(&format!("out[i + {}].{pname} = _o.{pname};", depth - 1));
                }
            }
            self.indent -= 1;
            self.line("}");
        } else {
            self.line(&format!(
                "// 2. Pure time-parallel vectorizable loop (depth={depth}, zero loop-carried deps!)"
            ));
            self.line("#if defined(__clang__)");
            self.line("#pragma clang loop vectorize(enable) interleave(enable)");
            self.line("#elif defined(__GNUC__)");
            self.line("#pragma GCC ivdep");
            self.line("#endif");
            self.line("for (size_t i = 0; i < main_n; ++i) {");
            self.indent += 1;
            let eval_args: Vec<String> = isl
                .input_signals
                .iter()
                .map(|&s| {
                    let sname = cpp_ident(&self.flat.signal(s).name);
                    if soa {
                        format!("in_{sname}[i]")
                    } else {
                        format!("in[i].{sname}")
                    }
                })
                .collect();
            self.line(&format!(
                "const PipeOut_{id} _po = eval_pipe_{id}({});",
                eval_args.join(", ")
            ));
            self.line(&format!("const Outputs _o = materialize_out_{id}(_po);"));
            for pname in &dom_outputs {
                if soa {
                    self.line(&format!("out_{pname}[i + {}] = _o.{pname};", depth - 1));
                } else {
                    self.line(&format!("out[i + {}].{pname} = _o.{pname};", depth - 1));
                }
            }
            self.indent -= 1;
            self.line("}");
        }
        self.blank();

        // Step 3: Refill ring buffer with the final `depth` pipeline items!
        self.line(&format!(
            "// 3. Refill {depth}-entry ring buffer for seamless continuation"
        ));
        self.line(&format!("for (size_t j = 0; j < {depth}; ++j) {{"));
        self.indent += 1;
        self.line(&format!("const size_t src_i = n - {depth} + j;"));
        let tail_args: Vec<String> = isl
            .input_signals
            .iter()
            .map(|&s| {
                let sname = cpp_ident(&self.flat.signal(s).name);
                if soa {
                    format!("in_{sname}[src_i]")
                } else {
                    format!("in[src_i].{sname}")
                }
            })
            .collect();
        self.line(&format!(
            "pipe_ring_{id}[j] = eval_pipe_{id}({});",
            tail_args.join(", ")
        ));
        self.indent -= 1;
        self.line("}");
        self.line(&format!("pipe_head_{id} = 0;"));
        if !domain_isolated {
            for pname in &dom_inputs {
                if soa {
                    self.line(&format!("{pname} = in_{pname}[n - 1];"));
                } else {
                    self.line(&format!("{pname} = in[n - 1].{pname};"));
                }
            }
            self.emit_call_post_state_comb();
        }
        Ok(())
    }

    /// Batch body for a single-clock stallable pipeline whose inputs and enable are ports.
    /// Only enabled edges feed the pipeline, so each chunk packs their inputs, runs the
    /// kernel over the packed lanes as a pure map, and gives edge `i` the result selected by
    /// the number of enabled edges so far. Lanes before the chunk come from the ring.
    fn emit_gated_open_loop_batch_body(
        &mut self,
        isl: &PipelineIsland,
        gate: &Expr,
        depth: usize,
        soa: bool,
        dom_inputs: &[String],
        dom_outputs: &[String],
    ) -> Result<(), SimError> {
        const CHUNK: usize = 256;
        let id = isl.id;
        let at = |name: &str, idx: &str| {
            if soa {
                format!("in_{name}[{idx}]")
            } else {
                format!("in[{idx}].{name}")
            }
        };
        // The kernel inputs and the gate's logic read only data input ports.
        let lane_reads: HashMap<FlatSigId, String> = self
            .data_inputs
            .iter()
            .map(|p| (p.signal, at(&cpp_ident(&p.name), "_i")))
            .collect();

        self.line(&format!("constexpr size_t _CH = {CHUNK};"));
        self.line("for (size_t _base = 0; _base < n; _base += _CH) {");
        self.indent += 1;
        self.line("const size_t _m = (n - _base < _CH) ? (n - _base) : _CH;");
        for (k, &s) in isl.input_signals.iter().enumerate() {
            let w = self.flat.signal(s).width;
            self.line(&format!("{} _cin_{k}[_CH];", cpp_type(w)));
        }
        self.line("size_t _cnt = 0;");
        self.line("for (size_t j = 0; j < _m; ++j) {");
        self.indent += 1;
        self.line("const size_t _i = _base + j;");
        let en = self.emit_gate_lane(isl, gate, &lane_reads)?;
        self.line(&format!("const bool _e = {en};"));
        for (k, &s) in isl.input_signals.iter().enumerate() {
            self.line(&format!("_cin_{k}[_cnt] = {};", lane_reads[&s]));
        }
        self.line("_cnt += _e;");
        self.indent -= 1;
        self.line("}");
        // Every slot is written before it is read; skip `PipeOut`'s zero-initialization.
        self.line(&format!(
            "union _ResBuf {{ _ResBuf() {{}} PipeOut_{id} v[_CH + {depth}]; }} _rb;"
        ));
        self.line(&format!("PipeOut_{id}* const _res = _rb.v;"));
        self.line(&format!(
            "for (size_t j = 0; j < {depth}; ++j) _res[j] = pipe_ring_{id}[(pipe_head_{id} + j) % {depth}];"
        ));
        self.line("#if defined(__clang__)");
        self.line("#pragma clang loop vectorize(enable) interleave(enable)");
        self.line("#elif defined(__GNUC__)");
        self.line("#pragma GCC ivdep");
        self.line("#endif");
        let args: Vec<String> = (0..isl.input_signals.len())
            .map(|k| format!("_cin_{k}[j]"))
            .collect();
        self.line(&format!(
            "for (size_t j = 0; j < _cnt; ++j) _res[{depth} + j] = eval_pipe_{id}({});",
            args.join(", ")
        ));
        self.line("size_t _c = 0;");
        self.line("for (size_t j = 0; j < _m; ++j) {");
        self.indent += 1;
        // Re-evaluating the enable beats storing it: the lane loop stays store-free.
        self.line("const size_t _i = _base + j;");
        let en = self.emit_gate_lane(isl, gate, &lane_reads)?;
        self.line(&format!("_c += {en};"));
        self.line(&format!(
            "const Outputs _o = materialize_out_{id}(_res[_c]);"
        ));
        for pname in dom_outputs {
            if soa {
                self.line(&format!("out_{pname}[_base + j] = _o.{pname};"));
            } else {
                self.line(&format!("out[_base + j].{pname} = _o.{pname};"));
            }
        }
        self.indent -= 1;
        self.line("}");
        self.line(&format!(
            "for (size_t j = 0; j < {depth}; ++j) pipe_ring_{id}[j] = _res[_cnt + j];"
        ));
        self.line(&format!("pipe_head_{id} = 0;"));
        self.indent -= 1;
        self.line("}");
        self.line("if (n == 0) return;");
        for pname in dom_inputs {
            self.line(&format!("{pname} = {};", at(pname, "n - 1")));
        }
        self.emit_call_post_state_comb();
        Ok(())
    }

    /// Evaluates a gated island's enable for the lane whose inputs `lane_reads` names,
    /// declaring the gate's wires as lane locals. Returns the C++ condition.
    fn emit_gate_lane(
        &mut self,
        isl: &PipelineIsland,
        gate: &Expr,
        lane_reads: &HashMap<FlatSigId, String>,
    ) -> Result<String, SimError> {
        let mut locals = lane_reads.clone();
        let mut wires = Vec::new();
        for &cnode in &isl.gate_comb_nodes {
            collect_comb_node_written_sigs(cnode, self.flat, &mut wires);
        }
        wires.sort();
        wires.dedup();
        for w in wires {
            let vname = format!("_g_{}", self.sig_names[w.0 as usize]);
            self.line(&format!(
                "{} {vname} = {{}};",
                cpp_type(self.flat.signal(w).width)
            ));
            locals.insert(w, vname);
        }
        for &cnode in &isl.gate_comb_nodes {
            let scope = ReadScope::PureLocal { locals: &locals };
            self.emit_comb_node(cnode, &scope, &locals)?;
        }
        self.emit_cond_bool(gate, &ReadScope::PureLocal { locals: &locals })
    }

    fn emit_scalar_batch_loop(&mut self, cname: &str, soa: bool) {
        self.line("for (size_t i = 0; i < n; ++i) {");
        self.indent += 1;
        for p in self.data_inputs.clone() {
            let name = cpp_ident(&p.name);
            let input = if soa {
                format!("in_{name}[i]")
            } else {
                format!("in[i].{name}")
            };
            self.line(&format!("{name} = {input};"));
        }
        self.line(&format!("step_{cname}();"));
        if !self.flat.assertions.is_empty() {
            self.line("if (neo_assertion_failure) return;");
        }
        for p in self.data_outputs.clone() {
            let name = cpp_ident(&p.name);
            let output = if soa {
                format!("out_{name}[i]")
            } else {
                format!("out[i].{name}")
            };
            self.line(&format!("{output} = {name};"));
        }
        self.indent -= 1;
        self.line("}");
    }

    fn emit_closed_loop_superstep_body(
        &mut self,
        dom: &ClockDomainAnalysis,
        k_min: usize,
        cname: &str,
        soa: bool,
    ) -> Result<(), SimError> {
        // Captured failures must leave all earlier lanes committed, including their rings.
        if self.flat.assertions.iter().any(|a| a.clock == dom.clock) {
            self.line("if (neo_capture_assertions) {");
            self.indent += 1;
            self.emit_scalar_batch_loop(cname, soa);
            self.line("return;");
            self.indent -= 1;
            self.line("}");
        }
        let islands: Vec<&PipelineIsland> = dom.fused_islands.iter().collect();
        self.line("size_t cur = 0;");
        self.line(&format!(
            "// {k_min}-lane multi-island super-step across {} fused island(s)!",
            islands.len()
        ));
        for isl in &islands {
            for (i, &sig) in isl.input_signals.iter().enumerate() {
                let w = self.flat.signal(sig).width;
                self.line(&format!("{} _xbuf_{}_{i}[{k_min}];", cpp_type(w), isl.id));
            }
            self.line(&format!("PipeOut_{} _outbuf_{}[{k_min}];", isl.id, isl.id));
        }

        self.line(&format!("while (cur + {k_min} <= n) {{"));
        self.indent += 1;
        for isl in &islands {
            self.line(&format!(
                "const uint32_t _base_head_{} = pipe_head_{};",
                isl.id, isl.id
            ));
        }

        // Phase 1: run stateful Dynamic logic for `lane = 0 .. k_min - 1`, capturing inputs for all islands.
        self.line(&format!("for (size_t lane = 0; lane < {k_min}; ++lane) {{"));
        self.indent += 1;
        self.line("const size_t idx = cur + lane;");
        for p in self.data_inputs.clone() {
            let pname = cpp_ident(&p.name);
            if soa {
                self.line(&format!("{pname} = in_{pname}[idx];"));
            } else {
                self.line(&format!("{pname} = in[idx].{pname};"));
            }
        }
        let mut ring_override = HashMap::new();
        for isl in &islands {
            let ring_idx = if isl.depth.is_power_of_two() {
                format!("((_base_head_{} + lane) & {}U)", isl.id, isl.depth - 1)
            } else {
                format!("((_base_head_{} + lane) % {}U)", isl.id, isl.depth)
            };
            ring_override.insert(isl.id, format!("pipe_ring_{}[{ring_idx}]", isl.id));
        }
        let pre_nodes: Vec<CombNode> = dom
            .pre_seq_comb_nodes
            .iter()
            .copied()
            .filter(|n| !self.state_output_comb_set.contains(n))
            .collect();
        let mut local_wires: HashMap<FlatSigId, String> = HashMap::new();
        let mut dst_map: HashMap<FlatSigId, String> = HashMap::new();
        let mut written = Vec::new();
        for &cnode in &pre_nodes {
            collect_comb_node_written_sigs(cnode, self.flat, &mut written);
        }
        written.sort();
        written.dedup();
        for sig in written {
            let fs = self.flat.signal(sig);
            let vname = format!("w_{}", self.sig_names[sig.0 as usize]);
            self.line(&format!("{} {vname} = {{}};", cpp_type(fs.width)));
            local_wires.insert(sig, vname.clone());
            dst_map.insert(sig, vname);
        }
        for &cnode in &pre_nodes {
            let scope = ReadScope::Member {
                overrides: &local_wires,
                ring_elem_overrides: &ring_override,
            };
            self.emit_comb_node(cnode, &scope, &dst_map)?;
        }
        // Record pipeline inputs for every island for this lane.
        let capture_scope = ReadScope::Member {
            overrides: &local_wires,
            ring_elem_overrides: &ring_override,
        };
        for isl in &islands {
            for (i, &sig) in isl.input_signals.iter().enumerate() {
                let expr = self.read_sig(sig, &capture_scope);
                self.line(&format!("_xbuf_{}_{i}[lane] = {expr};", isl.id));
            }
        }
        self.emit_edge_effects(dom, false, &capture_scope);
        // Snapshot shadow regs and update stateful FSM regs (if any).
        let mut read_overrides = local_wires;
        for &r in &dom.needs_shadow_regs {
            let rname = &self.sig_names[r.0 as usize];
            let old_name = format!("_old_{rname}");
            if let Some(&ua) = self.unpacked_arrays.get(&r) {
                self.line(&format!(
                    "std::array<{}, {}> {old_name} = r_{rname};",
                    cpp_type(ua.elem_w),
                    ua.count
                ));
            } else {
                let w = self.flat.signal(r).width;
                self.line(&format!("{} {old_name} = r_{rname};", cpp_type(w)));
            }
            read_overrides.insert(r, old_name);
        }
        let reg_dsts = self.stateful_reg_member_map(dom);
        let read_scope = ReadScope::Member {
            overrides: &read_overrides,
            ring_elem_overrides: &ring_override,
        };
        self.emit_seq_stmts(dom, &dom.stateful_reset_seq_stmts, &read_scope, &reg_dsts, true)?;
        self.emit_seq_stmts(dom, &dom.stateful_unreset_seq_stmts, &read_scope, &reg_dsts, true)?;

        // For `lane < k_min - 1`, post-posedge pipeline outputs for ALL islands are already pre-buffered!
        self.line(&format!("if (lane + 1 < {k_min}) {{"));
        self.indent += 1;
        for isl in &islands {
            let next_idx = if isl.depth.is_power_of_two() {
                format!(
                    "static_cast<uint32_t>((_base_head_{} + lane + 1) & {}U)",
                    isl.id,
                    isl.depth - 1
                )
            } else {
                format!(
                    "static_cast<uint32_t>((_base_head_{} + lane + 1) % {}U)",
                    isl.id, isl.depth
                )
            };
            self.line(&format!("pipe_head_{} = {next_idx};", isl.id));
        }
        self.emit_call_post_state_comb();
        for p in self.data_outputs.clone() {
            let pname = cpp_ident(&p.name);
            if soa {
                self.line(&format!("out_{pname}[idx] = {pname};"));
            } else {
                self.line(&format!("out[idx].{pname} = {pname};"));
            }
        }
        self.indent -= 1;
        self.line("}");
        self.indent -= 1;
        self.line("}");
        self.blank();

        // Phase 2: Vectorized evaluation of every fused pipeline island across all `k_min` lanes!
        for isl in &islands {
            let id = isl.id;
            let eval_fn = if isl.invalid_guard.is_some() {
                format!("eval_pipe_{id}_raw")
            } else {
                format!("eval_pipe_{id}")
            };
            self.line("#if defined(__clang__)");
            self.line("#pragma clang loop vectorize(enable) interleave(enable)");
            self.line("#elif defined(__GNUC__)");
            self.line("#pragma GCC ivdep");
            self.line("#endif");
            self.line(&format!("for (size_t lane = 0; lane < {k_min}; ++lane) {{"));
            self.indent += 1;
            let args: Vec<String> = (0..isl.input_signals.len())
                .map(|i| format!("_xbuf_{id}_{i}[lane]"))
                .collect();
            self.line(&format!(
                "_outbuf_{id}[lane] = {eval_fn}({});",
                args.join(", ")
            ));
            self.indent -= 1;
            self.line("}");
            self.line(&format!("for (size_t lane = 0; lane < {k_min}; ++lane) {{"));
            self.indent += 1;
            let dst_idx = if isl.depth.is_power_of_two() {
                format!("((_base_head_{id} + lane) & {}U)", isl.depth - 1)
            } else {
                format!("((_base_head_{id} + lane) % {}U)", isl.depth)
            };
            self.line(&format!("pipe_ring_{id}[{dst_idx}] = _outbuf_{id}[lane];"));
            self.indent -= 1;
            self.line("}");
            let adv_idx = if isl.depth.is_power_of_two() {
                format!(
                    "static_cast<uint32_t>((_base_head_{id} + {k_min}) & {}U)",
                    isl.depth - 1
                )
            } else {
                format!(
                    "static_cast<uint32_t>((_base_head_{id} + {k_min}) % {}U)",
                    isl.depth
                )
            };
            self.line(&format!("pipe_head_{id} = {adv_idx};"));
        }
        self.emit_call_post_state_comb();
        for p in self.data_outputs.clone() {
            let pname = cpp_ident(&p.name);
            if soa {
                self.line(&format!("out_{pname}[cur + {}] = {pname};", k_min - 1));
            } else {
                self.line(&format!("out[cur + {}].{pname} = {pname};", k_min - 1));
            }
        }
        self.line(&format!("cur += {k_min};"));
        self.indent -= 1;
        self.line("}");
        self.blank();

        // Trailing `< k_min` scalar cycles.
        self.line("while (cur < n) {");
        self.indent += 1;
        for p in self.data_inputs.clone() {
            let pname = cpp_ident(&p.name);
            if soa {
                self.line(&format!("{pname} = in_{pname}[cur];"));
            } else {
                self.line(&format!("{pname} = in[cur].{pname};"));
            }
        }
        self.line(&format!("step_{cname}();"));
        for p in self.data_outputs.clone() {
            let pname = cpp_ident(&p.name);
            if soa {
                self.line(&format!("out_{pname}[cur] = {pname};"));
            } else {
                self.line(&format!("out[cur].{pname} = {pname};"));
            }
        }
        self.line("++cur;");
        self.indent -= 1;
        self.line("}");
        Ok(())
    }

    fn soa_param_list(&self) -> String {
        let mut parts = Vec::new();
        for p in self.data_inputs.clone() {
            let pname = cpp_ident(&p.name);
            parts.push(format!(
                "const {}* __restrict__ in_{pname}",
                cpp_type(p.width)
            ));
        }
        for p in self.data_outputs.clone() {
            let pname = cpp_ident(&p.name);
            parts.push(format!("{}* __restrict__ out_{pname}", cpp_type(p.width)));
        }
        parts.push("size_t n".to_string());
        parts.join(", ")
    }

    fn soa_arg_list(&self) -> String {
        let mut parts = Vec::new();
        for p in self.data_inputs.clone() {
            parts.push(format!("in_{}", cpp_ident(&p.name)));
        }
        for p in self.data_outputs.clone() {
            parts.push(format!("out_{}", cpp_ident(&p.name)));
        }
        parts.push("n".to_string());
        parts.join(", ")
    }

    fn stateful_reg_member_map(&self, dom: &ClockDomainAnalysis) -> HashMap<FlatSigId, String> {
        dom.stateful_regs
            .iter()
            .map(|&r| (r, format!("r_{}", self.sig_names[r.0 as usize])))
            .collect()
    }

    fn packed_part(&self, sig: FlatSigId, index: u32, width: u32, scope: &ReadScope<'_>) -> String {
        if width == 0 {
            return "0".into(); // depth-one memory has no address bits
        }
        let total = self.flat.signal(sig).width;
        let lo = index * width;
        let value = self.read_sig(sig, scope);
        format!("neo_sim::slice<{total}, {}, {lo}>({value})", lo + width - 1)
    }

    fn memory_read(&self, i: usize, ram: &FlatMemory, port: u32, scope: &ReadScope<'_>) -> String {
        let addr_w = ram.address_width();
        let addr = self.packed_part(ram.raddr, port, addr_w, scope);
        if ram_addr_in_bounds(ram) {
            format!("ram_{i}.words[{addr}]")
        } else {
            let zero = cpp_type(ram.width);
            format!(
                "({addr} < {}ULL ? ram_{i}.words[{addr}] : {zero}{{}})",
                ram.depth
            )
        }
    }

    fn emit_memory_edge(&mut self, i: usize, ram: &FlatMemory, scope: &ReadScope<'_>) {
        // On a gated clock, the RAM updates (and its synchronous reads sample) only on
        // enabled edges.
        if let Some(en) = ram.enable {
            let en = self.read_sig(en, scope);
            self.line(&format!("if ({en}) {{"));
            self.indent += 1;
            self.emit_memory_edge_updates(i, ram, scope);
            self.indent -= 1;
            self.line("}");
        } else {
            self.emit_memory_edge_updates(i, ram, scope);
        }
    }

    fn emit_memory_edge_updates(&mut self, i: usize, ram: &FlatMemory, scope: &ReadScope<'_>) {
        if ram.synchronous {
            for port in 0..ram.reads {
                let word = self.memory_read(i, ram, port, scope);
                self.line(&format!("ram_{i}.q[{port}] = {word};"));
            }
        }
        // Later ports overwrite only the bytes they enable.
        let bytes = ram.width / 8;
        let in_bounds = ram_addr_in_bounds(ram);
        for port in 0..ram.writes {
            let addr = self.packed_part(ram.waddr, port, ram.address_width(), scope);
            if bytes > 0 && bytes <= 64 {
                let port_wmask = self.packed_part(ram.wmask, port, bytes, scope);
                let all_ones: u64 = if bytes == 64 {
                    u64::MAX
                } else {
                    (1u64 << bytes) - 1
                };
                self.line(&format!("if (auto neo_wm = {port_wmask}; neo_wm != 0) {{"));
                self.indent += 1;
                if in_bounds {
                    self.line(&format!("auto& neo_word = ram_{i}.words[{addr}];"));
                } else {
                    self.line(&format!(
                        "if (auto neo_addr = {addr}; neo_addr < {}ULL) {{",
                        ram.depth
                    ));
                    self.indent += 1;
                    self.line(&format!("auto& neo_word = ram_{i}.words[neo_addr];"));
                }
                let full_data = self.packed_part(ram.wdata, port, ram.width, scope);
                self.line(&format!(
                    "if (neo_wm == {all_ones}ULL) {{ neo_word = {full_data}; }} else {{"
                ));
                self.indent += 1;
                for lane in 0..bytes {
                    let index = port * bytes + lane;
                    let data = self.packed_part(ram.wdata, index, 8, scope);
                    self.line(&format!(
                        "if ((neo_wm >> {lane}) & 1ULL) neo_sim::set_slice_in_place<{}, {}, 8>(neo_word, {data});",
                        ram.width,
                        lane * 8
                    ));
                }
                self.indent -= 1;
                self.line("}");
                if !in_bounds {
                    self.indent -= 1;
                    self.line("}");
                }
                self.indent -= 1;
                self.line("}");
            } else {
                self.line(&format!(
                    "if (auto neo_addr = {addr}; neo_addr < {}ULL) {{",
                    ram.depth
                ));
                self.line(&format!("  auto& neo_word = ram_{i}.words[neo_addr];"));
                for lane in 0..bytes {
                    let index = port * bytes + lane;
                    let en = self.packed_part(ram.wmask, index, 1, scope);
                    let data = self.packed_part(ram.wdata, index, 8, scope);
                    self.line(&format!(
                        "  if ({en}) neo_sim::set_slice_in_place<{}, {}, 8>(neo_word, {data});",
                        ram.width,
                        lane * 8
                    ));
                }
                self.line("}");
            }
        }
    }

    fn emit_comb_node(
        &mut self,
        node: CombNode,
        read_scope: &ReadScope<'_>,
        dst_map: &HashMap<FlatSigId, String>,
    ) -> Result<(), SimError> {
        match node {
            CombNode::MemoryRead { memory, port } => {
                let ram = &self.flat.memories[memory];
                let dst = &dst_map[&ram.rdata];
                let word = if ram.synchronous {
                    format!("ram_{memory}.q[{port}]")
                } else {
                    self.memory_read(memory, ram, port, read_scope)
                };
                let width = ram.width;
                self.line(&format!(
                    "neo_sim::set_slice_in_place<{}, {}, {width}>({dst}, {word});",
                    width * ram.reads,
                    port * width
                ));
                Ok(())
            }
            CombNode::Assign(ai) => {
                let a = &self.flat.assigns[ai];
                self.emit_assign(&a.lhs, &a.rhs, read_scope, dst_map)
            }
            CombNode::CombBlock(bi) => {
                let cb = &self.flat.comb_blocks[bi];
                self.emit_stmts(&cb.stmts, read_scope, dst_map)
            }
        }
    }

    fn emit_comb_node_with_sinks(
        &mut self,
        node: CombNode,
        read_scope: &ReadScope<'_>,
        dst_map: &HashMap<FlatSigId, String>,
        sinks: &CaseSinkPlan,
    ) -> Result<(), SimError> {
        if let CombNode::CombBlock(bi) = node {
            let cb = &self.flat.comb_blocks[bi];
            if cb.stmts.len() == 1
                && let Stmt::Case {
                    scrutinee,
                    items,
                    default,
                    ..
                } = &cb.stmts[0]
                && scrutinee.width() <= 64
                && (0..=items.len()).any(|arm| sinks.arm_prefix_nodes.contains_key(&(node, arm)))
            {
                let sc = self.emit_expr(scrutinee, read_scope)?;
                self.line(&format!("switch ({sc}) {{"));
                self.indent += 1;
                for (arm_idx, item) in items.iter().enumerate() {
                    for pat in &item.patterns {
                        let v = pat.as_u64().unwrap_or(0);
                        self.line(&format!("case {v}ULL:"));
                    }
                    self.line("{");
                    self.indent += 1;
                    if let Some(prefix) = sinks.arm_prefix_nodes.get(&(node, arm_idx)) {
                        for &pn in prefix {
                            self.emit_comb_node_with_sinks(pn, read_scope, dst_map, sinks)?;
                        }
                    }
                    self.emit_stmts(&item.stmts, read_scope, dst_map)?;
                    self.line("break;");
                    self.indent -= 1;
                    self.line("}");
                }
                if !default.is_empty() {
                    self.line("default: {");
                    self.indent += 1;
                    if let Some(prefix) = sinks.arm_prefix_nodes.get(&(node, items.len())) {
                        for &pn in prefix {
                            self.emit_comb_node_with_sinks(pn, read_scope, dst_map, sinks)?;
                        }
                    }
                    self.emit_stmts(default, read_scope, dst_map)?;
                    self.line("break;");
                    self.indent -= 1;
                    self.line("}");
                }
                self.indent -= 1;
                self.line("}");
                return Ok(());
            }
        }
        self.emit_comb_node(node, read_scope, dst_map)
    }

    fn fresh_tmp(&mut self, prefix: &str) -> String {
        let id = self.tmp_id;
        self.tmp_id += 1;
        format!("_{prefix}{id}")
    }

    fn emit_seq_stmts(
        &mut self,
        dom: &ClockDomainAnalysis,
        stmts: &[Stmt],
        read_scope: &ReadScope<'_>,
        dst_map: &HashMap<FlatSigId, String>,
        allow_wire_expansion: bool,
    ) -> Result<(), SimError> {
        if stmts.is_empty() {
            return Ok(());
        }
        let wire_defs = if allow_wire_expansion {
            let shadow_set: HashSet<FlatSigId> = dom.needs_shadow_regs.iter().copied().collect();
            let unshadowed_written: HashSet<FlatSigId> = dom
                .stateful_regs
                .iter()
                .copied()
                .filter(|r| !shadow_set.contains(r))
                .collect();
            let mut available_wires = self.cached_state_wire_set.clone();
            let mut available_outputs = self.cached_state_output_set.clone();
            if let ReadScope::Member { overrides, .. } = read_scope {
                for &sig in overrides.keys() {
                    match self.flat.signal(sig).kind {
                        SignalKind::Wire => {
                            available_wires.insert(sig);
                        }
                        SignalKind::PortOutput => {
                            available_outputs.insert(sig);
                        }
                        SignalKind::PortInput | SignalKind::Reg => {}
                    }
                }
            }
            collect_safe_wire_defs(
                self.flat,
                &unshadowed_written,
                &available_wires,
                &available_outputs,
            )
        } else {
            HashMap::new()
        };
        let optimized = optimize_seq_stmts(stmts, &wire_defs, self.flat);
        self.emit_stmts_with_seq_opt(&optimized, &wire_defs, read_scope, dst_map)
    }

    fn emit_stmts_with_seq_opt(
        &mut self,
        stmts: &[Stmt],
        wire_defs: &WireDefs<'_>,
        read_scope: &ReadScope<'_>,
        dst_map: &HashMap<FlatSigId, String>,
    ) -> Result<(), SimError> {
        let mut idx = 0usize;
        while idx < stmts.len() {
            if let Some((consumed, sig, base_lo, stride, elem_w, count, idx_expr, rhs_expr)) =
                match_decoded_slice_writes(&stmts[idx..])
            {
                let dst_w = self.flat.signal(sig).width;
                if dst_w > 0
                    && base_lo + (count - 1) * stride + elem_w <= dst_w
                    && idx_expr.width() <= 64
                    && let Some(dst) = dst_map.get(&sig)
                {
                    let idx_s = self.emit_expr(idx_expr, read_scope)?;
                    let rhs_s = self.emit_expr(rhs_expr, read_scope)?;
                    let ep2 = idx_expr.width() < 32 && count == (1u32 << idx_expr.width());
                    let ep2_s = if ep2 { ", true" } else { "" };
                    if let Some(&ua) = self.unpacked_arrays.get(&sig) {
                        self.line(&format!(
                            "neo_sim::set_array_strided<{}, {base_lo}, {stride}, {elem_w}, {count}{ep2_s}>({dst}, static_cast<uint64_t>({idx_s}), {rhs_s});",
                            ua.elem_w
                        ));
                    } else {
                        self.line(&format!(
                            "neo_sim::set_slice_strided<{dst_w}, {base_lo}, {stride}, {elem_w}, {count}{ep2_s}>({dst}, static_cast<uint64_t>({idx_s}), {rhs_s});"
                        ));
                    }
                    idx += consumed;
                    continue;
                }
            }
            if let Some((consumed, action)) =
                match_indexed_seq_run(&stmts[idx..], wire_defs, &self.guaranteed_onehot, self.flat)
                && self.can_emit_indexed_action(&action, dst_map)
            {
                self.emit_indexed_action(&action, read_scope, dst_map, &[])?;
                idx += consumed;
                continue;
            }
            let stmt = &stmts[idx];
            idx += 1;
            match stmt {
                Stmt::If {
                    cond,
                    then_stmts,
                    else_stmts,
                } => {
                    let c_bool = self.emit_cond_bool(cond, read_scope)?;
                    self.line(&format!("if ({c_bool}) {{"));
                    self.indent += 1;
                    self.emit_stmts_with_seq_opt(then_stmts, wire_defs, read_scope, dst_map)?;
                    self.indent -= 1;
                    if else_stmts.is_empty() {
                        self.line("}");
                    } else {
                        self.line("} else {");
                        self.indent += 1;
                        self.emit_stmts_with_seq_opt(else_stmts, wire_defs, read_scope, dst_map)?;
                        self.indent -= 1;
                        self.line("}");
                    }
                }
                _ => {
                    self.emit_stmts(std::slice::from_ref(stmt), read_scope, dst_map)?;
                }
            }
        }
        Ok(())
    }

    fn can_emit_indexed_action(
        &self,
        action: &IndexedAction,
        dst_map: &HashMap<FlatSigId, String>,
    ) -> bool {
        let mut ws = HashSet::new();
        collect_action_written_sigs(action, &mut ws);
        if !ws.iter().all(|s| dst_map.contains_key(s)) {
            return false;
        }
        match action {
            IndexedAction::BitmaskConstUpdate { sig, .. } => {
                !self.unpacked_arrays.contains_key(sig) && self.flat.signal(*sig).width <= 128
            }
            IndexedAction::OneHotBitAssign { sig, count, .. } => {
                !self.unpacked_arrays.contains_key(sig)
                    && *count <= 64
                    && self.flat.signal(*sig).width <= 128
            }
            IndexedAction::Guarded { else_actions, .. } => else_actions
                .iter()
                .all(|ea| self.can_emit_indexed_action(ea, dst_map)),
        }
    }

    fn emit_indexed_expr(
        &self,
        expr: &IndexedExpr,
        idx_var: &str,
        count: u32,
        read_scope: &ReadScope<'_>,
    ) -> Result<String, SimError> {
        match expr {
            IndexedExpr::Invariant(e) => self.emit_expr(e, read_scope),
            IndexedExpr::StridedSlice {
                sig,
                base_w,
                base_lo,
                stride,
                elem_w,
            } => {
                let base_s = self.read_sig(*sig, read_scope);
                if let Some(&ua) = self.unpacked_arrays.get(sig) {
                    Ok(format!(
                        "neo_sim::select_array<{}, {base_lo}, {stride}, {elem_w}, {count}, true, true>({base_s}, {idx_var})",
                        ua.elem_w
                    ))
                } else {
                    Ok(format!(
                        "neo_sim::select_strided<{base_w}, {base_lo}, {stride}, {elem_w}, {count}, true, true>({base_s}, {idx_var})"
                    ))
                }
            }
            IndexedExpr::Unary { op, operand, width } => {
                let ow = operand.width();
                let a = self.emit_indexed_expr(operand, idx_var, count, read_scope)?;
                Ok(match op {
                    UnaryOp::BitNot => format!("neo_sim::bit_not<{width}>({a})"),
                    UnaryOp::LogNot => format!("neo_sim::log_not<{ow}>({a})"),
                    UnaryOp::RedAnd => format!("neo_sim::red_and<{ow}>({a})"),
                    UnaryOp::RedOr => format!("neo_sim::red_or<{ow}>({a})"),
                    UnaryOp::RedXor => format!("neo_sim::red_xor<{ow}>({a})"),
                })
            }
            IndexedExpr::Binary {
                op,
                lhs,
                rhs,
                width,
            } => {
                let l = self.emit_indexed_expr(lhs, idx_var, count, read_scope)?;
                let r = self.emit_indexed_expr(rhs, idx_var, count, read_scope)?;
                Ok(match op {
                    BinaryOp::Eq => format!("uint8_t(({l}) == ({r}))"),
                    BinaryOp::Neq => format!("uint8_t(({l}) != ({r}))"),
                    BinaryOp::ULt => format!("uint8_t(({l}) < ({r}))"),
                    BinaryOp::ULte => format!("uint8_t(({l}) <= ({r}))"),
                    BinaryOp::UGt => format!("uint8_t(({l}) > ({r}))"),
                    BinaryOp::UGte => format!("uint8_t(({l}) >= ({r}))"),
                    BinaryOp::BitAnd => format!("neo_sim::bit_and<{width}>({l}, {r})"),
                    BinaryOp::BitOr => format!("neo_sim::bit_or<{width}>({l}, {r})"),
                    BinaryOp::BitXor => format!("neo_sim::bit_xor<{width}>({l}, {r})"),
                    BinaryOp::Add => format!("neo_sim::add<{width}>({l}, {r})"),
                    BinaryOp::Sub => format!("neo_sim::sub<{width}>({l}, {r})"),
                    BinaryOp::Mul => format!("neo_sim::mul<{width}>({l}, {r})"),
                    _ => return Err(SimError::new(format!("unsupported indexed binary op {op:?}"))),
                })
            }
        }
    }

    fn emit_indexed_stmts(
        &mut self,
        stmts: &[IndexedStmt],
        idx_var: &str,
        count: u32,
        read_scope: &ReadScope<'_>,
        dst_map: &HashMap<FlatSigId, String>,
    ) -> Result<(), SimError> {
        for s in stmts {
            match s {
                IndexedStmt::Write(w) => {
                    let dst_w = self.flat.signal(w.sig).width;
                    let dst = dst_map[&w.sig].clone();
                    let rhs_s = self.emit_indexed_expr(&w.rhs, idx_var, count, read_scope)?;
                    let ep2_s = if count.is_power_of_two() { ", true" } else { "" };
                    if let Some(&ua) = self.unpacked_arrays.get(&w.sig) {
                        self.line(&format!(
                            "neo_sim::set_array_strided<{}, {}, {}, {}, {count}{ep2_s}>({dst}, {idx_var}, {rhs_s});",
                            ua.elem_w, w.base_lo, w.stride, w.elem_w
                        ));
                    } else {
                        self.line(&format!(
                            "neo_sim::set_slice_strided<{dst_w}, {}, {}, {}, {count}{ep2_s}>({dst}, {idx_var}, {rhs_s});",
                            w.base_lo, w.stride, w.elem_w
                        ));
                    }
                }
                IndexedStmt::If {
                    cond,
                    then_stmts,
                    else_stmts,
                } => {
                    if let IndexedExpr::Invariant(Expr::Const(c)) = cond
                        && let Some(v) = c.as_u128()
                    {
                        if v != 0 {
                            self.emit_indexed_stmts(then_stmts, idx_var, count, read_scope, dst_map)?;
                        } else {
                            self.emit_indexed_stmts(else_stmts, idx_var, count, read_scope, dst_map)?;
                        }
                        continue;
                    }
                    let cond_s = self.emit_indexed_expr(cond, idx_var, count, read_scope)?;
                    self.line(&format!("if (({cond_s}) != 0) {{"));
                    self.indent += 1;
                    self.emit_indexed_stmts(then_stmts, idx_var, count, read_scope, dst_map)?;
                    self.indent -= 1;
                    if else_stmts.is_empty() {
                        self.line("}");
                    } else {
                        self.line("} else {");
                        self.indent += 1;
                        self.emit_indexed_stmts(else_stmts, idx_var, count, read_scope, dst_map)?;
                        self.indent -= 1;
                        self.line("}");
                    }
                }
            }
        }
        Ok(())
    }

    fn emit_indexed_action(
        &mut self,
        action: &IndexedAction,
        read_scope: &ReadScope<'_>,
        dst_map: &HashMap<FlatSigId, String>,
        skips: &[IndexedSkip],
    ) -> Result<(), SimError> {
        match action {
            IndexedAction::BitmaskConstUpdate {
                sig,
                base_lo,
                count,
                val_bit,
                or_masks,
            } => {
                let dst_w = self.flat.signal(*sig).width;
                let dst = dst_map[sig].clone();
                let mut terms = Vec::with_capacity(or_masks.len());
                for &(msig, mw, mlo) in or_masks {
                    let ms = self.read_sig(msig, read_scope);
                    let sl = if mlo == 0 && *count == mw {
                        ms
                    } else {
                        format!("neo_sim::slice<{mw}, {}, {mlo}>({ms})", mlo + count - 1)
                    };
                    terms.push(format!("static_cast<uint64_t>({sl})"));
                }
                let bm = self.fresh_tmp("bm");
                self.line(&format!("uint64_t {bm} = {};", terms.join(" | ")));
                for sk in skips {
                    match sk {
                        IndexedSkip::Single { hit, idx } => {
                            self.line(&format!("if ({hit}) {bm} &= ~(uint64_t(1) << {idx});"));
                        }
                        IndexedSkip::Mask(m) => {
                            self.line(&format!("{bm} &= ~({m});"));
                        }
                    }
                }
                let ty = cpp_type(dst_w);
                if *val_bit == 0 {
                    if *base_lo == 0 {
                        self.line(&format!("{dst} = static_cast<{ty}>({dst} & ~static_cast<{ty}>({bm}));"));
                    } else {
                        self.line(&format!("{dst} = static_cast<{ty}>({dst} & ~(static_cast<{ty}>({bm}) << {base_lo}));"));
                    }
                } else if *base_lo == 0 {
                    self.line(&format!("{dst} = static_cast<{ty}>({dst} | static_cast<{ty}>({bm}));"));
                } else {
                    self.line(&format!("{dst} = static_cast<{ty}>({dst} | (static_cast<{ty}>({bm}) << {base_lo}));"));
                }
                Ok(())
            }
            IndexedAction::OneHotBitAssign {
                sig,
                base_lo,
                count,
                inv_guards,
                idx_expr,
            } => {
                let dst_w = self.flat.signal(*sig).width;
                let dst = dst_map[sig].clone();
                let idx_s = self.emit_expr(idx_expr, read_scope)?;
                let mut cond_parts = Vec::new();
                for g in inv_guards {
                    let gs = self.emit_expr(g, read_scope)?;
                    cond_parts.push(to_bool_expr(&gs, g.width()));
                }
                let iv = self.fresh_tmp("oi");
                let oh = self.fresh_tmp("oh");
                self.line(&format!("const uint64_t {iv} = static_cast<uint64_t>({idx_s});"));
                cond_parts.push(format!("({iv} < {count}ULL)"));
                self.line(&format!(
                    "const uint64_t {oh} = ({}) ? (uint64_t(1) << {iv}) : 0ULL;",
                    cond_parts.join(" && ")
                ));
                if *base_lo == 0 && *count == dst_w {
                    self.line(&format!("{dst} = static_cast<{}>({oh});", cpp_type(dst_w)));
                } else {
                    self.line(&format!(
                        "neo_sim::set_slice_in_place<{dst_w}, {base_lo}, {count}>({dst}, static_cast<{}>({oh}));",
                        cpp_type(*count)
                    ));
                }
                Ok(())
            }
            IndexedAction::Guarded {
                count,
                guard,
                then_stmts,
                else_actions,
            } => match guard {
                IndexedGuard::SingleIndex {
                    idx_expr,
                    inv_guards,
                    slot_guards,
                } => {
                    let iv = self.fresh_tmp("si");
                    let hv = self.fresh_tmp("sh");
                    let mut inv_parts = Vec::new();
                    for g in inv_guards {
                        let gs = self.emit_expr(g, read_scope)?;
                        inv_parts.push(to_bool_expr(&gs, g.width()));
                    }
                    let init_cond = if inv_parts.is_empty() {
                        "true".to_string()
                    } else {
                        inv_parts.join(" && ")
                    };
                    self.line(&format!("bool {hv} = ({init_cond});"));
                    let idx_s = self.emit_expr(idx_expr, read_scope)?;
                    self.line(&format!(
                        "const uint64_t {iv} = {hv} ? static_cast<uint64_t>({idx_s}) : 0ULL;"
                    ));
                    let exact_pow2 = idx_expr.width() < 32 && *count == (1u32 << idx_expr.width());
                    if !exact_pow2 {
                        self.line(&format!("if ({hv}) {hv} = ({iv} < {count}ULL);"));
                    }
                    if !slot_guards.is_empty() {
                        let mut sg_parts = Vec::new();
                        for sg in slot_guards {
                            let s = self.emit_indexed_expr(sg, &iv, *count, read_scope)?;
                            sg_parts.push(format!("(({s}) != 0)"));
                        }
                        self.line(&format!("if ({hv}) {hv} = ({});", sg_parts.join(" && ")));
                    }
                    if !else_actions.is_empty() {
                        let mut child_skips = skips.to_vec();
                        child_skips.push(IndexedSkip::Single {
                            hit: hv.clone(),
                            idx: iv.clone(),
                        });
                        for ea in else_actions {
                            self.emit_indexed_action(ea, read_scope, dst_map, &child_skips)?;
                        }
                    }
                    let mut run_cond = vec![hv.clone()];
                    for sk in skips {
                        match sk {
                            IndexedSkip::Single { hit, idx } => {
                                run_cond.push(format!("!({hit} && ({iv} == {idx}))"));
                            }
                            IndexedSkip::Mask(m) => {
                                run_cond.push(format!("((({m} >> {iv}) & 1ULL) == 0ULL)"));
                            }
                        }
                    }
                    self.line(&format!("if ({}) {{", run_cond.join(" && ")));
                    self.indent += 1;
                    self.emit_indexed_stmts(then_stmts, &iv, *count, read_scope, dst_map)?;
                    self.indent -= 1;
                    self.line("}");
                    Ok(())
                }
                IndexedGuard::OneHotMask {
                    mask_sig,
                    mask_w,
                    mask_lo,
                    inv_guards,
                    slot_guards,
                } => {
                    let mv = self.fresh_tmp("om");
                    let iv = self.fresh_tmp("oi");
                    let hv = self.fresh_tmp("oh");
                    let sl = self.read_packed_slice(*mask_sig, *mask_w, *mask_lo, *count, read_scope);
                    self.line(&format!("const uint64_t {mv} = static_cast<uint64_t>({sl});"));
                    let mut inv_parts = Vec::new();
                    for g in inv_guards {
                        let gs = self.emit_expr(g, read_scope)?;
                        inv_parts.push(to_bool_expr(&gs, g.width()));
                    }
                    inv_parts.push(format!("({mv} != 0ULL)"));
                    self.line(&format!("bool {hv} = ({});", inv_parts.join(" && ")));
                    self.line(&format!(
                        "const uint64_t {iv} = {hv} ? static_cast<uint64_t>(std::countr_zero({mv})) : 0ULL;"
                    ));
                    if !slot_guards.is_empty() {
                        let mut sg_parts = Vec::new();
                        for sg in slot_guards {
                            let s = self.emit_indexed_expr(sg, &iv, *count, read_scope)?;
                            sg_parts.push(format!("(({s}) != 0)"));
                        }
                        self.line(&format!("if ({hv}) {hv} = ({});", sg_parts.join(" && ")));
                    }
                    if !else_actions.is_empty() {
                        let mut child_skips = skips.to_vec();
                        child_skips.push(IndexedSkip::Single {
                            hit: hv.clone(),
                            idx: iv.clone(),
                        });
                        for ea in else_actions {
                            self.emit_indexed_action(ea, read_scope, dst_map, &child_skips)?;
                        }
                    }
                    let mut run_cond = vec![hv.clone()];
                    for sk in skips {
                        match sk {
                            IndexedSkip::Single { hit, idx } => {
                                run_cond.push(format!("!({hit} && ({iv} == {idx}))"));
                            }
                            IndexedSkip::Mask(m) => {
                                run_cond.push(format!("((({m} >> {iv}) & 1ULL) == 0ULL)"));
                            }
                        }
                    }
                    self.line(&format!("if ({}) {{", run_cond.join(" && ")));
                    self.indent += 1;
                    self.emit_indexed_stmts(then_stmts, &iv, *count, read_scope, dst_map)?;
                    self.indent -= 1;
                    self.line("}");
                    Ok(())
                }
                IndexedGuard::BitmaskScan {
                    mask_sig,
                    mask_w,
                    mask_lo,
                    inv_guards,
                    slot_guards,
                } => {
                    let has_else = !else_actions.is_empty();
                    let taken_var = if has_else {
                        let tv = self.fresh_tmp("tk");
                        self.line(&format!("uint64_t {tv} = 0ULL;"));
                        Some(tv)
                    } else {
                        None
                    };
                    let has_inv = !inv_guards.is_empty();
                    if has_inv {
                        let mut inv_parts = Vec::new();
                        for g in inv_guards {
                            let gs = self.emit_expr(g, read_scope)?;
                            inv_parts.push(to_bool_expr(&gs, g.width()));
                        }
                        self.line(&format!("if ({}) {{", inv_parts.join(" && ")));
                        self.indent += 1;
                    }
                    let mv = self.fresh_tmp("sm");
                    let iv = self.fresh_tmp("bi");
                    let sl = self.read_packed_slice(*mask_sig, *mask_w, *mask_lo, *count, read_scope);
                    self.line(&format!("uint64_t {mv} = static_cast<uint64_t>({sl});"));
                    for sk in skips {
                        match sk {
                            IndexedSkip::Single { hit, idx } => {
                                self.line(&format!("if ({hit}) {mv} &= ~(uint64_t(1) << {idx});"));
                            }
                            IndexedSkip::Mask(m) => {
                                self.line(&format!("{mv} &= ~({m});"));
                            }
                        }
                    }
                    self.line(&format!("while ({mv}) {{"));
                    self.indent += 1;
                    self.line(&format!("const uint64_t {iv} = static_cast<uint64_t>(std::countr_zero({mv}));"));
                    self.line(&format!("{mv} &= ({mv} - 1ULL);"));
                    if !slot_guards.is_empty() {
                        let mut sg_parts = Vec::new();
                        for sg in slot_guards {
                            let s = self.emit_indexed_expr(sg, &iv, *count, read_scope)?;
                            sg_parts.push(format!("(({s}) != 0)"));
                        }
                        self.line(&format!("if ({}) {{", sg_parts.join(" && ")));
                        self.indent += 1;
                        if let Some(tv) = &taken_var {
                            self.line(&format!("{tv} |= (uint64_t(1) << {iv});"));
                        }
                        self.emit_indexed_stmts(then_stmts, &iv, *count, read_scope, dst_map)?;
                        self.indent -= 1;
                        self.line("}");
                    } else {
                        if let Some(tv) = &taken_var {
                            self.line(&format!("{tv} |= (uint64_t(1) << {iv});"));
                        }
                        self.emit_indexed_stmts(then_stmts, &iv, *count, read_scope, dst_map)?;
                    }
                    self.indent -= 1;
                    self.line("}");
                    if has_inv {
                        self.indent -= 1;
                        self.line("}");
                    }
                    if let Some(tv) = taken_var {
                        let mut child_skips = skips.to_vec();
                        child_skips.push(IndexedSkip::Mask(tv));
                        for ea in else_actions {
                            self.emit_indexed_action(ea, read_scope, dst_map, &child_skips)?;
                        }
                    }
                    Ok(())
                }
            },
        }
    }

    fn emit_cond_bool(&self, expr: &Expr, scope: &ReadScope<'_>) -> Result<String, SimError> {
        if let Expr::Binary {
            op: BinaryOp::BitAnd,
            lhs,
            rhs,
            width: 1,
        } = expr
        {
            let l = self.emit_cond_bool(lhs, scope)?;
            let r = self.emit_cond_bool(rhs, scope)?;
            return Ok(format!("(({l}) && ({r}))"));
        }
        let c = self.emit_expr(expr, scope)?;
        Ok(to_bool_expr(&c, expr.width()))
    }

    fn emit_stmts(
        &mut self,
        stmts: &[Stmt],
        read_scope: &ReadScope<'_>,
        dst_map: &HashMap<FlatSigId, String>,
    ) -> Result<(), SimError> {
        let mut idx = 0usize;
        while idx < stmts.len() {
            if let Some((consumed, sig, base_lo, stride, elem_w, count, idx_expr, rhs_expr)) =
                match_decoded_slice_writes(&stmts[idx..])
            {
                let dst_w = self.flat.signal(sig).width;
                if dst_w > 0
                    && base_lo + (count - 1) * stride + elem_w <= dst_w
                    && idx_expr.width() <= 64
                    && let Some(dst) = dst_map.get(&sig)
                {
                    let idx_s = self.emit_expr(idx_expr, read_scope)?;
                    let rhs_s = self.emit_expr(rhs_expr, read_scope)?;
                    let ep2 = idx_expr.width() < 32 && count == (1u32 << idx_expr.width());
                    let ep2_s = if ep2 { ", true" } else { "" };
                    if let Some(&ua) = self.unpacked_arrays.get(&sig) {
                        self.line(&format!(
                            "neo_sim::set_array_strided<{}, {base_lo}, {stride}, {elem_w}, {count}{ep2_s}>({dst}, static_cast<uint64_t>({idx_s}), {rhs_s});",
                            ua.elem_w
                        ));
                    } else {
                        self.line(&format!(
                            "neo_sim::set_slice_strided<{dst_w}, {base_lo}, {stride}, {elem_w}, {count}{ep2_s}>({dst}, static_cast<uint64_t>({idx_s}), {rhs_s});"
                        ));
                    }
                    idx += consumed;
                    continue;
                }
            }
            let stmt = &stmts[idx];
            idx += 1;
            match stmt {
                Stmt::Assign { lhs, rhs } => {
                    self.emit_assign(lhs, rhs, read_scope, dst_map)?;
                }
                Stmt::If {
                    cond,
                    then_stmts,
                    else_stmts,
                } => {
                    let c_bool = self.emit_cond_bool(cond, read_scope)?;
                    self.line(&format!("if ({c_bool}) {{"));
                    self.indent += 1;
                    self.emit_stmts(then_stmts, read_scope, dst_map)?;
                    self.indent -= 1;
                    if else_stmts.is_empty() {
                        self.line("}");
                    } else {
                        self.line("} else {");
                        self.indent += 1;
                        self.emit_stmts(else_stmts, read_scope, dst_map)?;
                        self.indent -= 1;
                        self.line("}");
                    }
                }
                Stmt::Case {
                    scrutinee,
                    items,
                    default,
                    ..
                } => {
                    let sw = scrutinee.width();
                    let sc = self.emit_expr(scrutinee, read_scope)?;
                    // Fast branchless ternary lowering for 1-bit 2-arm `match` (e.g. `Option(T)`):
                    // enables clean AVX2 `vpblendvb` vectorization inside `eval_pipe_k_raw`!
                    if sw == 1
                        && items.len() == 2
                        && default.is_empty()
                        && items[0].patterns.len() == 1
                        && items[1].patterns.len() == 1
                        && items[0].stmts.len() == 1
                        && items[1].stmts.len() == 1
                        && let (
                            Stmt::Assign {
                                lhs: LValue::Whole { signal: s0 },
                                rhs: r0,
                            },
                            Stmt::Assign {
                                lhs: LValue::Whole { signal: s1 },
                                rhs: r1,
                            },
                        ) = (&items[0].stmts[0], &items[1].stmts[0])
                        && s0 == s1
                    {
                        let sig = FlatSigId(s0.0);
                        let dst_w = self.flat.signal(sig).width;
                        if dst_w > 0
                            && let Some(dst) = dst_map.get(&sig)
                        {
                            let p0 = items[0].patterns[0].as_u64().unwrap_or(0);
                            let v0 = mask_expr(&self.emit_expr(r0, read_scope)?, r0.width(), dst_w);
                            let v1 = mask_expr(&self.emit_expr(r1, read_scope)?, r1.width(), dst_w);
                            self.line(&format!("{dst} = (({sc}) == {p0}ULL) ? ({v0}) : ({v1});"));
                            continue;
                        }
                    }
                    if sw <= 64 {
                        self.line(&format!("switch ({sc}) {{"));
                        self.indent += 1;
                        for item in items {
                            for pat in &item.patterns {
                                let v = pat.as_u64().unwrap_or(0);
                                self.line(&format!("case {v}ULL:"));
                            }
                            self.line("{");
                            self.indent += 1;
                            self.emit_stmts(&item.stmts, read_scope, dst_map)?;
                            self.line("break;");
                            self.indent -= 1;
                            self.line("}");
                        }
                        if !default.is_empty() {
                            self.line("default: {");
                            self.indent += 1;
                            self.emit_stmts(default, read_scope, dst_map)?;
                            self.line("break;");
                            self.indent -= 1;
                            self.line("}");
                        }
                        self.indent -= 1;
                        self.line("}");
                    } else {
                        // Wide (>64-bit) scrutinee: chained if/else-if comparisons.
                        self.line("{");
                        self.indent += 1;
                        self.line(&format!("const auto _case_v = {sc};"));
                        for (idx, item) in items.iter().enumerate() {
                            let conds: Vec<String> = item
                                .patterns
                                .iter()
                                .map(|p| format!("(_case_v == {})", emit_const(p)))
                                .collect();
                            let kw = if idx == 0 { "if" } else { "} else if" };
                            self.line(&format!("{kw} ({}) {{", conds.join(" || ")));
                            self.indent += 1;
                            self.emit_stmts(&item.stmts, read_scope, dst_map)?;
                            self.indent -= 1;
                        }
                        if !default.is_empty() {
                            if items.is_empty() {
                                self.emit_stmts(default, read_scope, dst_map)?;
                            } else {
                                self.line("} else {");
                                self.indent += 1;
                                self.emit_stmts(default, read_scope, dst_map)?;
                                self.indent -= 1;
                                self.line("}");
                            }
                        } else if !items.is_empty() {
                            self.line("}");
                        }
                        self.indent -= 1;
                        self.line("}");
                    }
                }
            }
        }
        Ok(())
    }

    fn emit_assign(
        &mut self,
        lhs: &LValue,
        rhs: &Expr,
        read_scope: &ReadScope<'_>,
        dst_map: &HashMap<FlatSigId, String>,
    ) -> Result<(), SimError> {
        let sig = FlatSigId(lhs.signal().0);
        let dst_w = self.flat.signal(sig).width;
        if dst_w == 0 {
            return Ok(());
        }
        let Some(dst) = dst_map.get(&sig) else {
            return Ok(());
        };
        if let Some(&ua) = self.unpacked_arrays.get(&sig) {
            let dst = dst.clone();
            let elem_ty = cpp_type(ua.elem_w);
            match *lhs {
                LValue::Whole { .. } => {
                    let Expr::Const(c) = rhs else {
                        return Err(SimError::new(
                            "non-constant whole write to unpacked array register",
                        ));
                    };
                    let vals: Vec<u64> = (0..ua.count)
                        .map(|i| extract_const_elem_u64(c, i * ua.elem_w, ua.elem_w))
                        .collect();
                    if vals.iter().all(|&v| v == vals[0]) {
                        self.line(&format!("{dst}.fill(static_cast<{elem_ty}>({}ULL));", vals[0]));
                    } else {
                        let list: Vec<String> = vals
                            .iter()
                            .map(|&v| format!("static_cast<{elem_ty}>({v}ULL)"))
                            .collect();
                        self.line(&format!("{dst} = {{{}}};", list.join(", ")));
                    }
                    return Ok(());
                }
                LValue::Slice { lo, width, .. } => {
                    if width == 0 {
                        return Ok(());
                    }
                    let e_first = lo / ua.elem_w;
                    let e_last = (lo + width - 1) / ua.elem_w;
                    if e_first == e_last {
                        let rhs_s = self.emit_expr(rhs, read_scope)?;
                        let fl = lo % ua.elem_w;
                        if fl == 0 && width == ua.elem_w {
                            let val = mask_expr(&rhs_s, rhs.width(), ua.elem_w);
                            self.line(&format!("{dst}[{e_first}] = {val};"));
                        } else {
                            self.line(&format!(
                                "neo_sim::set_slice_in_place<{}, {fl}, {width}>({dst}[{e_first}], {rhs_s});",
                                ua.elem_w
                            ));
                        }
                        return Ok(());
                    }
                    let Expr::Const(c) = rhs else {
                        return Err(SimError::new(
                            "cross-element non-constant slice write to unpacked array register",
                        ));
                    };
                    for e in e_first..=e_last {
                        let e_lo = lo.max(e * ua.elem_w);
                        let e_hi = (lo + width - 1).min((e + 1) * ua.elem_w - 1);
                        let fl = e_lo - e * ua.elem_w;
                        let fw = e_hi - e_lo + 1;
                        let v = extract_const_elem_u64(c, e_lo - lo, fw);
                        if fl == 0 && fw == ua.elem_w {
                            self.line(&format!("{dst}[{e}] = static_cast<{elem_ty}>({v}ULL);"));
                        } else {
                            self.line(&format!(
                                "neo_sim::set_slice_in_place<{}, {fl}, {fw}>({dst}[{e}], static_cast<{}>({v}ULL));",
                                ua.elem_w,
                                cpp_type(fw)
                            ));
                        }
                    }
                    return Ok(());
                }
            }
        }
        let rhs_s = self.emit_expr(rhs, read_scope)?;
        match *lhs {
            LValue::Whole { .. } => {
                let val = mask_expr(&rhs_s, rhs.width(), dst_w);
                self.line(&format!("{dst} = {val};"));
            }
            LValue::Slice { lo, width, .. } => {
                if width == 0 {
                    return Ok(());
                }
                if lo == 0 && width == dst_w {
                    let val = mask_expr(&rhs_s, rhs.width(), dst_w);
                    self.line(&format!("{dst} = {val};"));
                } else {
                    self.line(&format!(
                        "neo_sim::set_slice_in_place<{dst_w}, {lo}, {width}>({dst}, {rhs_s});"
                    ));
                }
            }
        }
        Ok(())
    }

    fn read_packed_slice(
        &self,
        sig: FlatSigId,
        total_w: u32,
        lo: u32,
        width: u32,
        scope: &ReadScope<'_>,
    ) -> String {
        let base_s = self.read_sig(sig, scope);
        if let Some(&ua) = self.unpacked_arrays.get(&sig) {
            let ei = lo / ua.elem_w;
            let fl = lo % ua.elem_w;
            if fl == 0 && width == ua.elem_w {
                format!("{base_s}[{ei}]")
            } else {
                format!(
                    "neo_sim::slice<{}, {}, {fl}>({base_s}[{ei}])",
                    ua.elem_w,
                    fl + width - 1
                )
            }
        } else if lo == 0 && width == total_w {
            base_s
        } else {
            format!("neo_sim::slice<{total_w}, {}, {lo}>({base_s})", lo + width - 1)
        }
    }

    fn read_sig(&self, sig: FlatSigId, scope: &ReadScope<'_>) -> String {
        match scope {
            ReadScope::PureLocal { locals } => {
                if let Some(name) = locals.get(&sig) {
                    name.clone()
                } else {
                    let fs = self.flat.signal(sig);
                    match fs.kind {
                        SignalKind::PortInput | SignalKind::PortOutput => cpp_ident(&fs.name),
                        SignalKind::Reg => format!("r_{}", self.sig_names[sig.0 as usize]),
                        SignalKind::Wire => format!("w_{}", self.sig_names[sig.0 as usize]),
                    }
                }
            }
            ReadScope::Member {
                overrides,
                ring_elem_overrides,
            } => {
                if let Some(ov) = overrides.get(&sig) {
                    return ov.clone();
                }
                if let Some(&(island_id, slot)) = self.analyzed.ring_output_regs.get(&sig) {
                    if let Some(ring_expr) = ring_elem_overrides.get(&island_id) {
                        return format!("{ring_expr}.o{slot}");
                    }
                    return format!("pipe_ring_{island_id}[pipe_head_{island_id}].o{slot}");
                }
                let fs = self.flat.signal(sig);
                match fs.kind {
                    SignalKind::PortInput | SignalKind::PortOutput => cpp_ident(&fs.name),
                    SignalKind::Reg => format!("r_{}", self.sig_names[sig.0 as usize]),
                    SignalKind::Wire => {
                        if self.cached_state_wire_set.contains(&sig) {
                            format!("c_{}", self.sig_names[sig.0 as usize])
                        } else {
                            format!("w_{}", self.sig_names[sig.0 as usize])
                        }
                    }
                }
            }
        }
    }

    fn emit_expr(&self, expr: &Expr, scope: &ReadScope<'_>) -> Result<String, SimError> {
        let w = expr.width();
        if w == 0 {
            return Ok("uint8_t(0)".to_string());
        }
        Ok(match expr {
            Expr::Const(c) => emit_const(c),
            Expr::Signal { id, .. } => self.read_sig(FlatSigId(id.0), scope),
            Expr::Unary { op, operand, width } => {
                let ow = operand.width();
                let a = self.emit_expr(operand, scope)?;
                match op {
                    UnaryOp::BitNot => format!("neo_sim::bit_not<{width}>({a})"),
                    UnaryOp::LogNot => format!("neo_sim::log_not<{ow}>({a})"),
                    UnaryOp::RedAnd => format!("neo_sim::red_and<{ow}>({a})"),
                    UnaryOp::RedOr => format!("neo_sim::red_or<{ow}>({a})"),
                    UnaryOp::RedXor => format!("neo_sim::red_xor<{ow}>({a})"),
                }
            }
            Expr::Binary {
                op,
                lhs,
                rhs,
                width,
            } => {
                if *op == BinaryOp::BitOr
                    && let Some(oh) = match_select_onehot(expr)
                {
                    let base_s = self.read_sig(oh.base_sig, scope);
                    let mask_slice =
                        self.read_packed_slice(oh.mask_sig, oh.mask_w, oh.mask_lo, oh.count, scope);
                    let guaranteed = self.guaranteed_onehot.contains(&oh.mask_sig);
                    if let Some(&ua) = self.unpacked_arrays.get(&oh.base_sig) {
                        return Ok(format!(
                            "neo_sim::select_onehot_array<{}, {}, {}, {}, {}, {guaranteed}>({base_s}, static_cast<uint64_t>({mask_slice}))",
                            ua.elem_w, oh.base_lo, oh.stride, oh.elem_w, oh.count
                        ));
                    }
                    if oh.elem_w == 1 && oh.stride == 1 && oh.count <= 64 {
                        let base_slice = if oh.base_lo == 0 && oh.count == oh.base_w {
                            base_s
                        } else {
                            format!(
                                "neo_sim::slice<{}, {}, {}>({base_s})",
                                oh.base_w,
                                oh.base_lo + oh.count - 1,
                                oh.base_lo
                            )
                        };
                        return Ok(format!(
                            "uint8_t((static_cast<uint64_t>({base_slice}) & static_cast<uint64_t>({mask_slice})) != 0)"
                        ));
                    }
                    return Ok(format!(
                        "neo_sim::select_onehot_strided<{}, {}, {}, {}, {}, {guaranteed}>({base_s}, static_cast<uint64_t>({mask_slice}))",
                        oh.base_w, oh.base_lo, oh.stride, oh.elem_w, oh.count
                    ));
                }
                let lw = lhs.width();
                let rw = rhs.width();
                if lw == 0 {
                    return Ok(match op {
                        BinaryOp::Eq
                        | BinaryOp::ULte
                        | BinaryOp::UGte
                        | BinaryOp::SLte
                        | BinaryOp::SGte => "uint8_t(1)".to_string(),
                        _ => "uint8_t(0)".to_string(),
                    });
                }
                let l = self.emit_expr(lhs, scope)?;
                let r = self.emit_expr(rhs, scope)?;
                match op {
                    BinaryOp::BitAnd => format!("neo_sim::bit_and<{width}>({l}, {r})"),
                    BinaryOp::BitOr => format!("neo_sim::bit_or<{width}>({l}, {r})"),
                    BinaryOp::BitXor => format!("neo_sim::bit_xor<{width}>({l}, {r})"),
                    BinaryOp::Add => format!("neo_sim::add<{width}>({l}, {r})"),
                    BinaryOp::Sub => format!("neo_sim::sub<{width}>({l}, {r})"),
                    BinaryOp::Mul => format!("neo_sim::mul<{width}>({l}, {r})"),
                    BinaryOp::Div => format!("neo_sim::udiv<{width}>({l}, {r})"),
                    BinaryOp::Rem => format!("neo_sim::urem<{width}>({l}, {r})"),
                    BinaryOp::Shl => {
                        if rw == 0 {
                            l
                        } else {
                            format!("neo_sim::shl<{width}>({l}, {r})")
                        }
                    }
                    BinaryOp::LShr => {
                        if rw == 0 {
                            l
                        } else {
                            format!("neo_sim::lshr<{width}>({l}, {r})")
                        }
                    }
                    BinaryOp::AShr => {
                        if rw == 0 {
                            l
                        } else {
                            format!("neo_sim::ashr<{width}>({l}, {r})")
                        }
                    }
                    BinaryOp::Eq => format!("uint8_t(({l}) == ({r}))"),
                    BinaryOp::Neq => format!("uint8_t(({l}) != ({r}))"),
                    BinaryOp::ULt => format!("uint8_t(({l}) < ({r}))"),
                    BinaryOp::ULte => format!("uint8_t(({l}) <= ({r}))"),
                    BinaryOp::UGt => format!("uint8_t(({l}) > ({r}))"),
                    BinaryOp::UGte => format!("uint8_t(({l}) >= ({r}))"),
                    BinaryOp::SLt => format!("neo_sim::slt<{lw}>({l}, {r})"),
                    BinaryOp::SLte => format!("neo_sim::slte<{lw}>({l}, {r})"),
                    BinaryOp::SGt => format!("neo_sim::sgt<{lw}>({l}, {r})"),
                    BinaryOp::SGte => format!("neo_sim::sgte<{lw}>({l}, {r})"),
                }
            }
            Expr::Slice { operand, hi, lo } => {
                let sw = hi - lo + 1;
                if let Expr::Signal { id, .. } = operand.as_ref() {
                    let sig = FlatSigId(id.0);
                    if let Some(&ua) = self.unpacked_arrays.get(&sig) {
                        let base_s = self.read_sig(sig, scope);
                        let ei = *lo / ua.elem_w;
                        let fl = *lo % ua.elem_w;
                        return Ok(if fl == 0 && sw == ua.elem_w {
                            format!("{base_s}[{ei}]")
                        } else {
                            format!(
                                "neo_sim::slice<{}, {}, {fl}>({base_s}[{ei}])",
                                ua.elem_w,
                                fl + sw - 1
                            )
                        });
                    }
                }
                let ow = operand.width();
                let a = self.emit_expr(operand, scope)?;
                if *lo == 0 && sw == ow {
                    a
                } else {
                    format!("neo_sim::slice<{ow}, {hi}, {lo}>({a})")
                }
            }
            Expr::Concat { parts, width } => {
                // Parts are MSB-first; build LSB-up via `set_slice` or fast scalar shifts!
                let non_zero: Vec<&Expr> = parts.iter().filter(|p| p.width() > 0).collect();
                if non_zero.is_empty() {
                    format!("{}()", cpp_type(*width))
                } else if non_zero.len() == 1 {
                    let p = self.emit_expr(non_zero[0], scope)?;
                    mask_expr(&p, non_zero[0].width(), *width)
                } else if *width <= 128 {
                    let dst_ty = cpp_type(*width);
                    let mut terms = Vec::with_capacity(non_zero.len());
                    let mut shift = *width;
                    for p in &non_zero {
                        let pw = p.width();
                        shift -= pw;
                        let pe = self.emit_expr(p, scope)?;
                        if shift == 0 {
                            terms.push(format!("static_cast<{dst_ty}>({pe})"));
                        } else {
                            terms.push(format!("(static_cast<{dst_ty}>({pe}) << {shift})"));
                        }
                    }
                    format!("static_cast<{dst_ty}>({})", terms.join(" | "))
                } else {
                    // Wide >128-bit concat via lambda assembling `BitVec<W>`.
                    let mut body = format!("[&]() noexcept {{ {} _c{{}}; ", cpp_type(*width));
                    let mut shift = *width;
                    for p in &non_zero {
                        let pw = p.width();
                        shift -= pw;
                        let pe = self.emit_expr(p, scope)?;
                        let _ = write!(
                            body,
                            "neo_sim::set_slice_in_place<{width}, {shift}, {pw}>(_c, {pe}); "
                        );
                    }
                    body.push_str("return _c; }()");
                    body
                }
            }
            Expr::Repeat {
                operand,
                count,
                width,
            } => {
                let ow = operand.width();
                let a = self.emit_expr(operand, scope)?;
                format!("neo_sim::repeat<{ow}, {count}, {width}>({a})")
            }
            Expr::ZeroExtend { operand, width } => {
                let ow = operand.width();
                let a = self.emit_expr(operand, scope)?;
                format!("neo_sim::zext<{ow}, {width}>({a})")
            }
            Expr::SignExtend { operand, width } => {
                let ow = operand.width();
                let a = self.emit_expr(operand, scope)?;
                format!("neo_sim::sext<{ow}, {width}>({a})")
            }
            Expr::Mux {
                cond,
                then_val,
                else_val,
                width,
            } => {
                if let Some(pe) = match_priority_encode(expr) {
                    let op_s = self.emit_expr(pe.operand, scope)?;
                    let op_w = pe.operand.width();
                    let sub_w = pe.end - pe.lo;
                    let sub_s = if pe.lo == 0 && pe.end == op_w {
                        op_s
                    } else {
                        format!("neo_sim::slice<{op_w}, {}, {}>({op_s})", pe.end - 1, pe.lo)
                    };
                    return Ok(match pe.kind {
                        PriorityKind::Valid => {
                            format!("uint8_t(static_cast<uint64_t>({sub_s}) != 0)")
                        }
                        PriorityKind::Index { base_val } => format!(
                            "neo_sim::priority_index<{sub_w}, {width}, {base_val}>(static_cast<uint64_t>({sub_s}))"
                        ),
                        PriorityKind::Option { base_val } => format!(
                            "neo_sim::priority_option<{sub_w}, {width}, {base_val}>(static_cast<uint64_t>({sub_s}))"
                        ),
                    });
                }
                let c = self.emit_expr(cond, scope)?;
                let c_bool = to_bool_expr(&c, cond.width());
                let t = self.emit_expr(then_val, scope)?;
                let e = self.emit_expr(else_val, scope)?;
                let ty = cpp_type(*width);
                format!("(({c_bool}) ? static_cast<{ty}>({t}) : static_cast<{ty}>({e}))")
            }
            Expr::Select {
                index,
                elements,
                default_zero,
                width,
            } => {
                if elements.is_empty() {
                    format!("{}()", cpp_type(*width))
                } else if elements.len() == 1 && !default_zero {
                    self.emit_expr(&elements[0], scope)?
                } else if index.width() <= 64
                    && let Some(ss) = match_strided_select(elements, *width)
                {
                    let base_s = self.read_sig(ss.sig, scope);
                    let idx_s = self.emit_expr(index, scope)?;
                    let exact_pow2 = index.width() < 32 && ss.count == (1u32 << index.width());
                    if let Some(&ua) = self.unpacked_arrays.get(&ss.sig) {
                        format!(
                            "neo_sim::select_array<{}, {}, {}, {}, {}, {}, {}>({base_s}, static_cast<uint64_t>({idx_s}))",
                            ua.elem_w, ss.base_lo, ss.stride, ss.elem_w, ss.count, default_zero, exact_pow2
                        )
                    } else {
                        format!(
                            "neo_sim::select_strided<{}, {}, {}, {}, {}, {}, {}>({base_s}, static_cast<uint64_t>({idx_s}))",
                            ss.base_w, ss.base_lo, ss.stride, ss.elem_w, ss.count, default_zero, exact_pow2
                        )
                    }
                } else {
                    let idx_e = self.emit_expr(index, scope)?;
                    let ty = cpp_type(*width);
                    let mut body = format!("[&]() noexcept -> {ty} {{ switch ({idx_e}) {{ ");
                    for (i, el) in elements.iter().enumerate() {
                        let ee = self.emit_expr(el, scope)?;
                        let _ = write!(body, "case {i}ULL: return {ee}; ");
                    }
                    if *default_zero {
                        let _ = write!(body, "default: return {ty}{{}}; ");
                    } else {
                        let last = self.emit_expr(elements.last().unwrap(), scope)?;
                        let _ = write!(body, "default: return {last}; ");
                    }
                    body.push_str("} }()");
                    body
                }
            }
        })
    }

    fn emit_trace_methods(&mut self, domains: &[ClockDomainAnalysis]) -> Result<(), SimError> {
        let traced_u32: Vec<u32> = self.traced_signals.iter().map(|s| s.0).collect();
        let header = trace::build_header(self.flat, &traced_u32, self.options.fuse_pipelines);
        let header_json = serde_json::to_string(&header)
            .map_err(|e| SimError::new(format!("failed to serialize .neowave header: {e}")))?;

        self.line("// --- Waveform tracing (.neowave & .vcd) + time-travel state snapshots ---");
        self.line("bool trace_enabled = true;");
        self.line("uint64_t trace_cycle = 0;");
        self.line(&format!(
            "static constexpr size_t NUM_TRACED = {};",
            self.traced_signals.len()
        ));
        self.blank();

        // Embedded .neowave header JSON (line 1 of every .neowave file).
        self.line("static const char* neowave_header_json() noexcept {");
        self.indent += 1;
        self.line(&format!("return R\"NEOWAVE({header_json})NEOWAVE\";"));
        self.indent -= 1;
        self.line("}");
        self.blank();

        // Snapshots include RAM contents and synchronous read outputs.
        self.line("struct StateSnapshot {");
        self.indent += 1;
        for i in 0..self.flat.memories.len() {
            self.line(&format!("Memory_{i} ram_{i};"));
        }
        for p in self.data_inputs.clone() {
            let ident = cpp_ident(&p.name);
            self.line(&format!("{} in_{ident} = {{}};", cpp_type(p.width)));
        }
        for clk in &self.flat.clocks {
            if let Some(ref rname) = clk.reset_port_name {
                let ident = cpp_ident(rname);
                self.line(&format!("uint8_t rst_{ident} = 0;"));
            }
        }
        for dom in domains {
            for &r in &dom.stateful_regs {
                let w = self.flat.signal(r).width;
                let sname = &self.sig_names[r.0 as usize];
                self.line(&format!("{} r_{sname} = {{}};", cpp_type(w)));
            }
            for isl in &dom.fused_islands {
                self.line(&format!(
                    "PipeOut_{} pipe_ring_{}[{}] = {{}};",
                    isl.id, isl.id, isl.depth
                ));
                self.line(&format!("uint32_t pipe_head_{} = 0;", isl.id));
            }
        }
        self.line("uint64_t trace_cycle = 0;");
        self.indent -= 1;
        self.line("};");
        self.blank();

        self.line("StateSnapshot snapshot_state() const noexcept {");
        self.indent += 1;
        self.line("StateSnapshot s{};");
        for i in 0..self.flat.memories.len() {
            self.line(&format!("s.ram_{i} = ram_{i};"));
        }
        for p in self.data_inputs.clone() {
            let ident = cpp_ident(&p.name);
            self.line(&format!("s.in_{ident} = {ident};"));
        }
        for clk in &self.flat.clocks {
            if let Some(ref rname) = clk.reset_port_name {
                let ident = cpp_ident(rname);
                self.line(&format!("s.rst_{ident} = {ident};"));
            }
        }
        for dom in domains {
            for &r in &dom.stateful_regs {
                let sname = &self.sig_names[r.0 as usize];
                self.line(&format!("s.r_{sname} = r_{sname};"));
            }
            for isl in &dom.fused_islands {
                self.line(&format!(
                    "for (size_t i = 0; i < {}; ++i) s.pipe_ring_{}[i] = pipe_ring_{}[i];",
                    isl.depth, isl.id, isl.id
                ));
                self.line(&format!("s.pipe_head_{} = pipe_head_{};", isl.id, isl.id));
            }
        }
        self.line("s.trace_cycle = trace_cycle;");
        self.line("return s;");
        self.indent -= 1;
        self.line("}");
        self.blank();

        self.line("void restore_state(const StateSnapshot& s) noexcept {");
        self.indent += 1;
        for i in 0..self.flat.memories.len() {
            self.line(&format!("ram_{i} = s.ram_{i};"));
        }
        for p in self.data_inputs.clone() {
            let ident = cpp_ident(&p.name);
            self.line(&format!("{ident} = s.in_{ident};"));
        }
        for clk in &self.flat.clocks {
            if let Some(ref rname) = clk.reset_port_name {
                let ident = cpp_ident(rname);
                self.line(&format!("{ident} = s.rst_{ident};"));
            }
        }
        for dom in domains {
            for &r in &dom.stateful_regs {
                let sname = &self.sig_names[r.0 as usize];
                self.line(&format!("r_{sname} = s.r_{sname};"));
            }
            for isl in &dom.fused_islands {
                self.line(&format!(
                    "for (size_t i = 0; i < {}; ++i) pipe_ring_{}[i] = s.pipe_ring_{}[i];",
                    isl.depth, isl.id, isl.id
                ));
                self.line(&format!("pipe_head_{} = s.pipe_head_{};", isl.id, isl.id));
            }
        }
        self.line("trace_cycle = s.trace_cycle;");
        self.line("eval_comb();");
        self.indent -= 1;
        self.line("}");
        self.blank();

        // Precompute (width, member_expr) for each traced signal to avoid overlapping borrows.
        let traced_exprs: Vec<(u32, String)> = self
            .traced_signals
            .iter()
            .map(|&sig| {
                let fs = self.flat.signal(sig);
                let expr =
                    if let Some(&(island_id, slot)) = self.analyzed.ring_output_regs.get(&sig) {
                        format!("pipe_ring_{island_id}[pipe_head_{island_id}].o{slot}")
                    } else {
                        match fs.kind {
                            SignalKind::PortInput | SignalKind::PortOutput => cpp_ident(&fs.name),
                            SignalKind::Reg => format!("r_{}", self.sig_names[sig.0 as usize]),
                            SignalKind::Wire => format!("tw_{}", self.sig_names[sig.0 as usize]),
                        }
                    };
                (fs.width, expr)
            })
            .collect();

        // `read_traced_hex(out)`
        self.line("void read_traced_hex(std::vector<std::string>& out) const {");
        self.indent += 1;
        self.line("out.resize(NUM_TRACED);");
        for (idx, (w, expr)) in traced_exprs.iter().enumerate() {
            self.line(&format!("out[{idx}] = neo_sim::to_hex<{w}>({expr});"));
        }
        self.indent -= 1;
        self.line("}");
        self.blank();

        // `read_traced_bin(out)`
        self.line("void read_traced_bin(std::vector<std::string>& out) const {");
        self.indent += 1;
        self.line("out.resize(NUM_TRACED);");
        for (idx, (w, expr)) in traced_exprs.iter().enumerate() {
            self.line(&format!("out[{idx}] = neo_sim::to_bin<{w}>({expr});"));
        }
        self.indent -= 1;
        self.line("}");
        self.blank();

        // `open_neowave` / `close_neowave`
        self.line("bool open_neowave(const char* path) {");
        self.indent += 1;
        self.line("close_neowave();");
        self.line("nw_fp_ = std::fopen(path, \"w\");");
        self.line("if (!nw_fp_) return false;");
        self.line("std::fputs(neowave_header_json(), nw_fp_);");
        self.line("std::fputc('\\n', nw_fp_);");
        self.line("read_traced_hex(last_nw_hex_);");
        self.line("std::fprintf(nw_fp_, \"{\\\"c\\\":%llu,\\\"d\\\":[\", (unsigned long long)trace_cycle);");
        self.line("for (size_t i = 0; i < NUM_TRACED; ++i) {");
        self.indent += 1;
        self.line("if (i > 0) std::fputc(',', nw_fp_);");
        self.line("std::fprintf(nw_fp_, \"[%zu,\\\"%s\\\"]\", i, last_nw_hex_[i].c_str());");
        self.indent -= 1;
        self.line("}");
        self.line("std::fputs(\"]}\\n\", nw_fp_);");
        self.line("std::fflush(nw_fp_);");
        self.line("return true;");
        self.indent -= 1;
        self.line("}");
        self.blank();

        self.line("void close_neowave() {");
        self.indent += 1;
        self.line("if (nw_fp_) { std::fclose(nw_fp_); nw_fp_ = nullptr; }");
        self.line("last_nw_hex_.clear();");
        self.indent -= 1;
        self.line("}");
        self.blank();

        // Static tables of VCD metadata (width + id code) for fast VCD writing.
        let vcd_codes: Vec<String> = (0..self.traced_signals.len()).map(trace::vcd_id).collect();
        let vcd_widths: Vec<u32> = self
            .traced_signals
            .iter()
            .map(|&s| self.flat.signal(s).width)
            .collect();

        // `open_vcd` / `close_vcd`
        let vcd_defs = trace::format_vcd_definitions(&header);
        self.line("bool open_vcd(const char* path) {");
        self.indent += 1;
        self.line("close_vcd();");
        self.line("vcd_fp_ = std::fopen(path, \"w\");");
        self.line("if (!vcd_fp_) return false;");
        self.line("std::fputs(\"$version neo-sim $end\\n$timescale 1ns $end\\n\", vcd_fp_);");
        for def_line in vcd_defs.lines() {
            let escaped = escape_c_str(def_line);
            self.line(&format!("std::fputs(\"{escaped}\\n\", vcd_fp_);"));
        }
        self.line("read_traced_bin(last_vcd_bin_);");
        self.line("std::fprintf(vcd_fp_, \"#%llu\\n$dumpvars\\n\", (unsigned long long)(trace_cycle * 10ULL));");
        self.line("for (size_t i = 0; i < NUM_TRACED; ++i) emit_vcd_entry_(i, last_vcd_bin_[i]);");
        self.line("std::fputs(\"$end\\n\", vcd_fp_);");
        self.line("std::fflush(vcd_fp_);");
        self.line("return true;");
        self.indent -= 1;
        self.line("}");
        self.blank();

        self.line("void close_vcd() {");
        self.indent += 1;
        self.line("if (vcd_fp_) { std::fclose(vcd_fp_); vcd_fp_ = nullptr; }");
        self.line("last_vcd_bin_.clear();");
        self.indent -= 1;
        self.line("}");
        self.blank();

        // `trace_record(clk_name, rst_active)`
        self.line("void trace_record(const char* clk_name, bool rst_active) {");
        self.indent += 1;
        self.line("++trace_cycle;");
        self.line("if (nw_fp_) {");
        self.indent += 1;
        self.line("std::vector<std::string> cur;");
        self.line("read_traced_hex(cur);");
        self.line("std::fprintf(nw_fp_, \"{\\\"c\\\":%llu,\\\"clk\\\":\\\"%s\\\"\", (unsigned long long)trace_cycle, clk_name);");
        self.line("if (rst_active) std::fputs(\",\\\"rst\\\":true\", nw_fp_);");
        self.line("std::fputs(\",\\\"d\\\":[\", nw_fp_);");
        self.line("bool first = true;");
        self.line("for (size_t i = 0; i < NUM_TRACED; ++i) {");
        self.indent += 1;
        self.line("if (i >= last_nw_hex_.size() || cur[i] != last_nw_hex_[i]) {");
        self.indent += 1;
        self.line("if (!first) std::fputc(',', nw_fp_);");
        self.line("first = false;");
        self.line("std::fprintf(nw_fp_, \"[%zu,\\\"%s\\\"]\", i, cur[i].c_str());");
        self.indent -= 1;
        self.line("}");
        self.indent -= 1;
        self.line("}");
        self.line("std::fputs(\"]}\\n\", nw_fp_);");
        self.line("last_nw_hex_ = std::move(cur);");
        self.indent -= 1;
        self.line("}");
        self.line("if (vcd_fp_) {");
        self.indent += 1;
        self.line("std::vector<std::string> cur;");
        self.line("read_traced_bin(cur);");
        self.line(
            "std::fprintf(vcd_fp_, \"#%llu\\n\", (unsigned long long)(trace_cycle * 10ULL));",
        );
        self.line("for (size_t i = 0; i < NUM_TRACED; ++i) {");
        self.indent += 1;
        self.line("if (i >= last_vcd_bin_.size() || cur[i] != last_vcd_bin_[i]) {");
        self.indent += 1;
        self.line("emit_vcd_entry_(i, cur[i]);");
        self.indent -= 1;
        self.line("}");
        self.indent -= 1;
        self.line("}");
        self.line("last_vcd_bin_ = std::move(cur);");
        self.indent -= 1;
        self.line("}");
        self.indent -= 1;
        self.line("}");
        self.blank();

        // Private-ish helper for VCD entry formatting.
        self.line("void emit_vcd_entry_(size_t idx, const std::string& bin) {");
        self.indent += 1;
        if self.traced_signals.is_empty() {
            self.line("(void)idx; (void)bin;");
        } else {
            let codes_arr: Vec<String> = vcd_codes
                .iter()
                .map(|c| format!("\"{}\"", escape_c_str(c)))
                .collect();
            let widths_arr: Vec<String> = vcd_widths.iter().map(|w| w.to_string()).collect();
            self.line(&format!(
                "static constexpr const char* kCodes[NUM_TRACED] = {{{}}};",
                codes_arr.join(", ")
            ));
            self.line(&format!(
                "static constexpr uint32_t kWidths[NUM_TRACED] = {{{}}};",
                widths_arr.join(", ")
            ));
            self.line("if (kWidths[idx] == 1) {");
            self.indent += 1;
            self.line("char b = bin.empty() ? '0' : bin.back();");
            self.line("std::fprintf(vcd_fp_, \"%c%s\\n\", b, kCodes[idx]);");
            self.indent -= 1;
            self.line("} else {");
            self.indent += 1;
            self.line("std::fprintf(vcd_fp_, \"b%s %s\\n\", bin.c_str(), kCodes[idx]);");
            self.indent -= 1;
            self.line("}");
        }
        self.indent -= 1;
        self.line("}");
        Ok(())
    }
}

fn island_has_comb_work(isl: &PipelineIsland) -> bool {
    for stage in &isl.stages {
        if !stage.comb_nodes.is_empty() {
            return true;
        }
        for stmt in &stage.seq_stmts {
            match stmt {
                Stmt::Assign {
                    rhs: Expr::Signal { .. } | Expr::Const(_),
                    ..
                } => {}
                _ => return true,
            }
        }
    }
    false
}

fn ram_is_inline(ram: &FlatMemory) -> bool {
    u64::from(ram.depth) * u64::from(ram.width.div_ceil(8)) <= 4096
}

fn ram_addr_in_bounds(ram: &FlatMemory) -> bool {
    let aw = ram.address_width();
    aw == 0 && ram.depth >= 1 || (aw > 0 && aw < 63 && (1u64 << aw) == u64::from(ram.depth))
}

fn escape_c_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            _ => out.push(ch),
        }
    }
    out
}

fn collect_comb_node_written_sigs(node: CombNode, flat: &FlatDesign, out: &mut Vec<FlatSigId>) {
    match node {
        CombNode::MemoryRead { memory, .. } => out.push(flat.memories[memory].rdata),
        CombNode::Assign(ai) => {
            let sig = FlatSigId(flat.assigns[ai].lhs.signal().0);
            if flat.signal(sig).width > 0 {
                out.push(sig);
            }
        }
        CombNode::CombBlock(bi) => {
            let mut ws = HashSet::new();
            let mut rs = HashSet::new();
            collect_stmt_sig_io(&flat.comb_blocks[bi].stmts, &mut ws, &mut rs);
            for s in ws {
                if flat.signal(s).width > 0 {
                    out.push(s);
                }
            }
        }
    }
}

fn cpp_type(width: u32) -> String {
    match width {
        0..=8 => "uint8_t".to_string(),
        9..=16 => "uint16_t".to_string(),
        17..=32 => "uint32_t".to_string(),
        33..=64 => "uint64_t".to_string(),
        65..=128 => "neo_sim::u128_t".to_string(),
        w => format!("neo_sim::BitVec<{w}>"),
    }
}

fn extract_const_elem_u64(c: &BitConst, lo: u32, elem_w: u32) -> u64 {
    let bytes = c.bits.as_bytes();
    let len = bytes.len();
    let mut val = 0u64;
    for b in 0..elem_w {
        let bit_pos = (lo + b) as usize;
        if bit_pos < len && bytes[len - 1 - bit_pos] == b'1' {
            val |= 1u64 << b;
        }
    }
    val
}

fn emit_const(c: &BitConst) -> String {
    let w = c.width;
    if w == 0 {
        return "uint8_t(0)".to_string();
    }
    if w <= 64 {
        let v = c.as_u64().unwrap_or(0);
        format!("static_cast<{}>({v}ULL)", cpp_type(w))
    } else if w <= 128 {
        let v = c.as_u128().unwrap_or(0);
        let lo = v as u64;
        let hi = (v >> 64) as u64;
        format!("neo_sim::make_u128({hi}ULL, {lo}ULL)")
    } else {
        let num_words = (w as usize).div_ceil(64);
        let mut words = vec![0u64; num_words];
        let len = c.bits.len();
        for (idx, b) in c.bits.bytes().enumerate() {
            if b == b'1' {
                let bit_pos = len - 1 - idx;
                words[bit_pos / 64] |= 1u64 << (bit_pos % 64);
            }
        }
        let ws: Vec<String> = words.iter().map(|&x| format!("{x}ULL")).collect();
        format!("neo_sim::BitVec<{w}>::from_words({{{}}})", ws.join(", "))
    }
}

fn mask_expr(expr: &str, src_w: u32, dst_w: u32) -> String {
    if src_w == dst_w {
        expr.to_string()
    } else {
        format!("neo_sim::zext<{src_w}, {dst_w}>({expr})")
    }
}

fn to_bool_expr(expr: &str, width: u32) -> String {
    if width <= 128 {
        format!("(({expr}) != 0)")
    } else {
        format!("({expr}).nonzero()")
    }
}

pub(crate) fn cpp_ident(raw: &str) -> String {
    let mut s = String::with_capacity(raw.len() + 2);
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            s.push(ch);
        } else {
            s.push('_');
        }
    }
    if s.is_empty() || s.as_bytes()[0].is_ascii_digit() {
        s.insert(0, '_');
    }
    if is_cpp_keyword(&s) {
        s.push('_');
    }
    s
}

fn is_cpp_keyword(s: &str) -> bool {
    matches!(
        s,
        "alignas"
            | "alignof"
            | "and"
            | "and_eq"
            | "asm"
            | "auto"
            | "bitand"
            | "bitor"
            | "bool"
            | "break"
            | "case"
            | "catch"
            | "char"
            | "char8_t"
            | "char16_t"
            | "char32_t"
            | "class"
            | "compl"
            | "concept"
            | "const"
            | "consteval"
            | "constexpr"
            | "constinit"
            | "const_cast"
            | "continue"
            | "co_await"
            | "co_return"
            | "co_yield"
            | "decltype"
            | "default"
            | "delete"
            | "do"
            | "double"
            | "dynamic_cast"
            | "else"
            | "enum"
            | "explicit"
            | "export"
            | "extern"
            | "false"
            | "float"
            | "for"
            | "friend"
            | "goto"
            | "if"
            | "inline"
            | "int"
            | "long"
            | "mutable"
            | "namespace"
            | "new"
            | "noexcept"
            | "not"
            | "not_eq"
            | "nullptr"
            | "operator"
            | "or"
            | "or_eq"
            | "private"
            | "protected"
            | "public"
            | "register"
            | "reinterpret_cast"
            | "requires"
            | "return"
            | "short"
            | "signed"
            | "sizeof"
            | "static"
            | "static_assert"
            | "static_cast"
            | "struct"
            | "switch"
            | "template"
            | "this"
            | "thread_local"
            | "throw"
            | "true"
            | "try"
            | "typedef"
            | "typeid"
            | "typename"
            | "union"
            | "unsigned"
            | "using"
            | "virtual"
            | "void"
            | "volatile"
            | "wchar_t"
            | "while"
            | "xor"
            | "xor_eq"
            | "in"
            | "out"
            | "step"
            | "eval_comb"
            | "eval_state_comb"
            | "Inputs"
            | "Outputs"
    )
}

const CPP_RUNTIME_HELPERS: &str = r#"#ifndef NEO_SIM_RUNTIME_DEFINED
#define NEO_SIM_RUNTIME_DEFINED
namespace neo_sim {

using u128_t = unsigned __int128;
using i128_t = __int128;

constexpr u128_t make_u128(uint64_t hi, uint64_t lo) noexcept {
  return (static_cast<u128_t>(hi) << 64) | static_cast<u128_t>(lo);
}

template <uint32_t W>
struct BitVec {
  static constexpr size_t NW = (W + 63) / 64;
  static constexpr uint64_t TOP_MASK = (W % 64 == 0) ? ~uint64_t(0) : ((uint64_t(1) << (W % 64)) - 1);
  uint64_t w[NW]{};

  static constexpr BitVec from_words(std::array<uint64_t, NW> arr) noexcept {
    BitVec r{};
    for (size_t i = 0; i < NW; ++i) r.w[i] = arr[i];
    r.w[NW - 1] &= TOP_MASK;
    return r;
  }

  static constexpr BitVec from_u64(uint64_t v) noexcept {
    BitVec r{};
    r.w[0] = v;
    r.w[NW - 1] &= TOP_MASK;
    return r;
  }

  static constexpr BitVec from_u128(u128_t v) noexcept {
    BitVec r{};
    r.w[0] = static_cast<uint64_t>(v);
    if constexpr (NW > 1) r.w[1] = static_cast<uint64_t>(v >> 64);
    r.w[NW - 1] &= TOP_MASK;
    return r;
  }

  constexpr void mask_top() noexcept { w[NW - 1] &= TOP_MASK; }

  constexpr bool nonzero() const noexcept {
    uint64_t acc = 0;
    for (size_t i = 0; i < NW; ++i) acc |= w[i];
    return acc != 0;
  }

  constexpr bool get_bit(uint32_t pos) const noexcept {
    return (pos < W) ? (((w[pos / 64] >> (pos % 64)) & 1ULL) != 0) : false;
  }

  constexpr void set_bit(uint32_t pos, bool v) noexcept {
    if (pos < W) {
      if (v) w[pos / 64] |= (1ULL << (pos % 64));
      else w[pos / 64] &= ~(1ULL << (pos % 64));
    }
  }

  constexpr bool sign_bit() const noexcept { return get_bit(W - 1); }

  constexpr bool operator==(const BitVec& o) const noexcept {
    for (size_t i = 0; i < NW; ++i) if (w[i] != o.w[i]) return false;
    return true;
  }
  constexpr bool operator!=(const BitVec& o) const noexcept { return !(*this == o); }
  constexpr bool operator<(const BitVec& o) const noexcept {
    for (size_t i = NW; i-- > 0;) {
      if (w[i] != o.w[i]) return w[i] < o.w[i];
    }
    return false;
  }
  constexpr bool operator<=(const BitVec& o) const noexcept { return !(o < *this); }
  constexpr bool operator>(const BitVec& o) const noexcept { return o < *this; }
  constexpr bool operator>=(const BitVec& o) const noexcept { return !(*this < o); }
};

template <uint32_t W>
struct Storage {
  using type = std::conditional_t<(W <= 8), uint8_t,
               std::conditional_t<(W <= 16), uint16_t,
               std::conditional_t<(W <= 32), uint32_t,
               std::conditional_t<(W <= 64), uint64_t,
               std::conditional_t<(W <= 128), u128_t, BitVec<W>>>>>>;
};
template <uint32_t W> using storage_t = typename Storage<W>::type;
template <uint32_t W>
using param_t = std::conditional_t<(W <= 128), storage_t<W>, const BitVec<W>&>;

template <uint32_t W>
constexpr storage_t<W> mask(storage_t<W> x) noexcept {
  if constexpr (W == 0) {
    return 0;
  } else if constexpr (W <= 64) {
    if constexpr (W == 64) return x;
    else return static_cast<storage_t<W>>(x & ((uint64_t(1) << W) - 1));
  } else if constexpr (W <= 128) {
    if constexpr (W == 128) return x;
    else return x & ((u128_t(1) << W) - 1);
  } else {
    x.mask_top();
    return x;
  }
}

template <uint32_t W>
constexpr storage_t<W> bit_not(param_t<W> a) noexcept {
  if constexpr (W <= 128) {
    return mask<W>(static_cast<storage_t<W>>(~a));
  } else {
    BitVec<W> r{};
    for (size_t i = 0; i < BitVec<W>::NW; ++i) r.w[i] = ~a.w[i];
    r.mask_top();
    return r;
  }
}

template <uint32_t W>
constexpr uint8_t log_not(param_t<W> a) noexcept {
  if constexpr (W <= 128) return uint8_t(a == 0);
  else return uint8_t(!a.nonzero());
}

template <uint32_t W>
constexpr uint8_t red_and(param_t<W> a) noexcept {
  if constexpr (W == 0) return 1;
  else if constexpr (W <= 64) {
    constexpr uint64_t m = (W == 64) ? ~uint64_t(0) : ((uint64_t(1) << W) - 1);
    return uint8_t(static_cast<uint64_t>(a) == m);
  } else if constexpr (W <= 128) {
    constexpr u128_t m = (W == 128) ? ~u128_t(0) : ((u128_t(1) << W) - 1);
    return uint8_t(a == m);
  } else {
    for (size_t i = 0; i + 1 < BitVec<W>::NW; ++i) if (a.w[i] != ~uint64_t(0)) return 0;
    return uint8_t(a.w[BitVec<W>::NW - 1] == BitVec<W>::TOP_MASK);
  }
}

template <uint32_t W>
constexpr uint8_t red_or(param_t<W> a) noexcept {
  if constexpr (W <= 128) return uint8_t(a != 0);
  else return uint8_t(a.nonzero());
}

template <uint32_t W>
constexpr uint8_t red_xor(param_t<W> a) noexcept {
  if constexpr (W <= 64) {
    return uint8_t(__builtin_parityll(static_cast<unsigned long long>(a)));
  } else if constexpr (W <= 128) {
    uint64_t x = static_cast<uint64_t>(a) ^ static_cast<uint64_t>(a >> 64);
    return uint8_t(__builtin_parityll(x));
  } else {
    uint64_t x = 0;
    for (size_t i = 0; i < BitVec<W>::NW; ++i) x ^= a.w[i];
    return uint8_t(__builtin_parityll(x));
  }
}

template <uint32_t W>
constexpr storage_t<W> bit_and(param_t<W> a, param_t<W> b) noexcept {
  if constexpr (W <= 128) return static_cast<storage_t<W>>(a & b);
  else {
    BitVec<W> r{};
    for (size_t i = 0; i < BitVec<W>::NW; ++i) r.w[i] = a.w[i] & b.w[i];
    return r;
  }
}

template <uint32_t W>
constexpr storage_t<W> bit_or(param_t<W> a, param_t<W> b) noexcept {
  if constexpr (W <= 128) return static_cast<storage_t<W>>(a | b);
  else {
    BitVec<W> r{};
    for (size_t i = 0; i < BitVec<W>::NW; ++i) r.w[i] = a.w[i] | b.w[i];
    return r;
  }
}

template <uint32_t W>
constexpr storage_t<W> bit_xor(param_t<W> a, param_t<W> b) noexcept {
  if constexpr (W <= 128) return static_cast<storage_t<W>>(a ^ b);
  else {
    BitVec<W> r{};
    for (size_t i = 0; i < BitVec<W>::NW; ++i) r.w[i] = a.w[i] ^ b.w[i];
    return r;
  }
}

template <uint32_t W>
constexpr storage_t<W> add(param_t<W> a, param_t<W> b) noexcept {
  if constexpr (W <= 128) return mask<W>(static_cast<storage_t<W>>(a + b));
  else {
    BitVec<W> r{};
    u128_t carry = 0;
    for (size_t i = 0; i < BitVec<W>::NW; ++i) {
      u128_t s = u128_t(a.w[i]) + u128_t(b.w[i]) + carry;
      r.w[i] = static_cast<uint64_t>(s);
      carry = s >> 64;
    }
    r.mask_top();
    return r;
  }
}

template <uint32_t W>
constexpr storage_t<W> sub(param_t<W> a, param_t<W> b) noexcept {
  if constexpr (W <= 128) return mask<W>(static_cast<storage_t<W>>(a - b));
  else {
    BitVec<W> r{};
    u128_t borrow = 0;
    for (size_t i = 0; i < BitVec<W>::NW; ++i) {
      u128_t av = u128_t(a.w[i]);
      u128_t bv = u128_t(b.w[i]) + borrow;
      r.w[i] = static_cast<uint64_t>(av - bv);
      borrow = (av < bv) ? 1 : 0;
    }
    r.mask_top();
    return r;
  }
}

template <uint32_t W>
constexpr storage_t<W> mul(param_t<W> a, param_t<W> b) noexcept {
  if constexpr (W <= 128) return mask<W>(static_cast<storage_t<W>>(a * b));
  else {
    BitVec<W> r{};
    for (size_t i = 0; i < BitVec<W>::NW; ++i) {
      u128_t carry = 0;
      for (size_t j = 0; i + j < BitVec<W>::NW; ++j) {
        u128_t prod = u128_t(a.w[i]) * u128_t(b.w[j]) + u128_t(r.w[i + j]) + carry;
        r.w[i + j] = static_cast<uint64_t>(prod);
        carry = prod >> 64;
      }
    }
    r.mask_top();
    return r;
  }
}

template <uint32_t W>
constexpr storage_t<W> udiv(param_t<W> a, param_t<W> b) noexcept {
  if constexpr (W <= 128) {
    return (b == 0) ? storage_t<W>(0) : static_cast<storage_t<W>>(a / b);
  } else {
    if (!b.nonzero()) return BitVec<W>{};
    BitVec<W> q{}, rem{};
    for (uint32_t i = W; i-- > 0;) {
      for (size_t k = BitVec<W>::NW; k-- > 0;) {
        rem.w[k] = (rem.w[k] << 1) | ((k > 0) ? (rem.w[k - 1] >> 63) : 0);
      }
      rem.w[0] |= uint64_t(a.get_bit(i));
      rem.mask_top();
      if (rem >= b) {
        rem = sub<W>(rem, b);
        q.set_bit(i, true);
      }
    }
    return q;
  }
}

template <uint32_t W>
constexpr storage_t<W> urem(param_t<W> a, param_t<W> b) noexcept {
  if constexpr (W <= 128) {
    return (b == 0) ? storage_t<W>(0) : static_cast<storage_t<W>>(a % b);
  } else {
    if (!b.nonzero()) return BitVec<W>{};
    BitVec<W> rem{};
    for (uint32_t i = W; i-- > 0;) {
      for (size_t k = BitVec<W>::NW; k-- > 0;) {
        rem.w[k] = (rem.w[k] << 1) | ((k > 0) ? (rem.w[k - 1] >> 63) : 0);
      }
      rem.w[0] |= uint64_t(a.get_bit(i));
      rem.mask_top();
      if (rem >= b) rem = sub<W>(rem, b);
    }
    return rem;
  }
}

template <typename ShT>
constexpr uint64_t to_shift_amt(const ShT& s) noexcept {
  if constexpr (std::is_integral_v<ShT> || std::is_same_v<ShT, u128_t>) {
    return (s >= 0x1000000ULL) ? 0x1000000ULL : static_cast<uint64_t>(s);
  } else {
    for (size_t i = 1; i < ShT::NW; ++i) if (s.w[i] != 0) return 0x1000000ULL;
    return s.w[0];
  }
}

template <uint32_t W, typename ShT>
constexpr storage_t<W> shl(param_t<W> a, const ShT& sh_in) noexcept {
  uint64_t sh = to_shift_amt(sh_in);
  if (sh >= W) return storage_t<W>{};
  if constexpr (W <= 128) {
    return mask<W>(static_cast<storage_t<W>>(a << sh));
  } else {
    BitVec<W> r{};
    uint32_t ws = static_cast<uint32_t>(sh / 64);
    uint32_t bs = static_cast<uint32_t>(sh % 64);
    for (size_t i = ws; i < BitVec<W>::NW; ++i) {
      r.w[i] = a.w[i - ws] << bs;
      if (bs != 0 && i > ws) r.w[i] |= a.w[i - ws - 1] >> (64 - bs);
    }
    r.mask_top();
    return r;
  }
}

template <uint32_t W, typename ShT>
constexpr storage_t<W> lshr(param_t<W> a, const ShT& sh_in) noexcept {
  uint64_t sh = to_shift_amt(sh_in);
  if (sh >= W) return storage_t<W>{};
  if constexpr (W <= 128) {
    return static_cast<storage_t<W>>(a >> sh);
  } else {
    BitVec<W> r{};
    uint32_t ws = static_cast<uint32_t>(sh / 64);
    uint32_t bs = static_cast<uint32_t>(sh % 64);
    for (size_t i = 0; i + ws < BitVec<W>::NW; ++i) {
      r.w[i] = a.w[i + ws] >> bs;
      if (bs != 0 && i + ws + 1 < BitVec<W>::NW) r.w[i] |= a.w[i + ws + 1] << (64 - bs);
    }
    r.mask_top();
    return r;
  }
}

template <uint32_t W, typename ShT>
constexpr storage_t<W> ashr(param_t<W> a, const ShT& sh_in) noexcept {
  uint64_t sh = to_shift_amt(sh_in);
  if constexpr (W <= 64) {
    constexpr uint32_t shift_top = 64 - W;
    int64_t s = static_cast<int64_t>(static_cast<uint64_t>(a) << shift_top) >> shift_top;
    if (sh >= W) return mask<W>(static_cast<storage_t<W>>(s < 0 ? ~uint64_t(0) : uint64_t(0)));
    return mask<W>(static_cast<storage_t<W>>(s >> sh));
  } else if constexpr (W <= 128) {
    constexpr uint32_t shift_top = 128 - W;
    i128_t s = static_cast<i128_t>(a << shift_top) >> shift_top;
    if (sh >= W) return mask<W>(s < 0 ? ~u128_t(0) : u128_t(0));
    return mask<W>(static_cast<u128_t>(s >> sh));
  } else {
    // Sign-extend the partial top word before shifting across word boundaries.
    // Shifting by W-1 already produces the all-sign-bits result for larger shifts.
    constexpr size_t top = BitVec<W>::NW - 1;
    constexpr uint32_t pad = BitVec<W>::NW * 64 - W;
    const int64_t high = static_cast<int64_t>(a.w[top] << pad) >> pad;
    if (sh >= W) sh = W - 1;
    const size_t ws = sh / 64;
    const unsigned bs = sh % 64;
    const size_t last = top - ws;
    BitVec<W> r{};
    for (size_t i = 0; i < last; ++i) {
      const size_t j = i + ws;
      const uint64_t upper = j + 1 == top ? static_cast<uint64_t>(high) : a.w[j + 1];
      r.w[i] = static_cast<uint64_t>(make_u128(upper, a.w[j]) >> bs);
    }
    r.w[last] = static_cast<uint64_t>(high >> bs);
    for (size_t i = last + 1; i <= top; ++i) r.w[i] = static_cast<uint64_t>(high >> 63);
    r.mask_top();
    return r;
  }
}

template <uint32_t W>
constexpr uint8_t slt(param_t<W> a, param_t<W> b) noexcept {
  if constexpr (W <= 64) {
    constexpr uint32_t st = 64 - W;
    int64_t sa = static_cast<int64_t>(static_cast<uint64_t>(a) << st) >> st;
    int64_t sb = static_cast<int64_t>(static_cast<uint64_t>(b) << st) >> st;
    return uint8_t(sa < sb);
  } else if constexpr (W <= 128) {
    constexpr uint32_t st = 128 - W;
    i128_t sa = static_cast<i128_t>(a << st) >> st;
    i128_t sb = static_cast<i128_t>(b << st) >> st;
    return uint8_t(sa < sb);
  } else {
    bool na = a.sign_bit(), nb = b.sign_bit();
    if (na != nb) return uint8_t(na);
    return uint8_t(a < b);
  }
}
template <uint32_t W> constexpr uint8_t slte(param_t<W> a, param_t<W> b) noexcept { return uint8_t(!slt<W>(b, a)); }
template <uint32_t W> constexpr uint8_t sgt(param_t<W> a, param_t<W> b) noexcept { return slt<W>(b, a); }
template <uint32_t W> constexpr uint8_t sgte(param_t<W> a, param_t<W> b) noexcept { return uint8_t(!slt<W>(a, b)); }

template <uint32_t FromW, uint32_t ToW>
constexpr storage_t<ToW> zext(param_t<FromW> a) noexcept {
  if constexpr (FromW <= 128 && ToW <= 128) {
    return mask<ToW>(static_cast<storage_t<ToW>>(a));
  } else if constexpr (FromW <= 64 && ToW > 128) {
    return BitVec<ToW>::from_u64(static_cast<uint64_t>(a));
  } else if constexpr (FromW <= 128 && ToW > 128) {
    return BitVec<ToW>::from_u128(static_cast<u128_t>(a));
  } else if constexpr (FromW > 128 && ToW <= 64) {
    return mask<ToW>(static_cast<storage_t<ToW>>(a.w[0]));
  } else if constexpr (FromW > 128 && ToW <= 128) {
    return mask<ToW>(make_u128(a.w[1], a.w[0]));
  } else {
    BitVec<ToW> r{};
    constexpr size_t n = (BitVec<FromW>::NW < BitVec<ToW>::NW) ? BitVec<FromW>::NW : BitVec<ToW>::NW;
    for (size_t i = 0; i < n; ++i) r.w[i] = a.w[i];
    r.mask_top();
    return r;
  }
}

template <uint32_t FromW, uint32_t ToW>
constexpr storage_t<ToW> sext(param_t<FromW> a) noexcept {
  if constexpr (ToW <= FromW) {
    return zext<FromW, ToW>(a);
  } else if constexpr (FromW <= 64 && ToW <= 64) {
    constexpr uint32_t st = 64 - FromW;
    int64_t s = static_cast<int64_t>(static_cast<uint64_t>(a) << st) >> st;
    return mask<ToW>(static_cast<storage_t<ToW>>(s));
  } else if constexpr (FromW <= 128 && ToW <= 128) {
    constexpr uint32_t st = 128 - FromW;
    i128_t s = static_cast<i128_t>(static_cast<u128_t>(a) << st) >> st;
    return mask<ToW>(static_cast<storage_t<ToW>>(s));
  } else {
    auto r = zext<FromW, ToW>(a);
    bool neg = false;
    if constexpr (FromW <= 64) neg = ((static_cast<uint64_t>(a) >> (FromW - 1)) & 1ULL) != 0;
    else if constexpr (FromW <= 128) neg = ((static_cast<u128_t>(a) >> (FromW - 1)) & 1) != 0;
    else neg = a.sign_bit();
    if (neg) {
      if constexpr (ToW <= 128) {
        r = mask<ToW>(static_cast<storage_t<ToW>>(r | (~u128_t(0) << FromW)));
      } else {
        for (uint32_t b = FromW; b < ToW; ++b) r.set_bit(b, true);
      }
    }
    return r;
  }
}

template <uint32_t SrcW, uint32_t Hi, uint32_t Lo>
constexpr storage_t<Hi - Lo + 1> slice(param_t<SrcW> a) noexcept {
  constexpr uint32_t OutW = Hi - Lo + 1;
  if constexpr (SrcW <= 128 && OutW <= 128) {
    return mask<OutW>(static_cast<storage_t<OutW>>(a >> Lo));
  } else {
    constexpr size_t ws = Lo / 64;
    constexpr uint32_t bs = Lo % 64;
    if constexpr (OutW <= 64) {
      uint64_t w0 = a.w[ws] >> bs;
      if constexpr (bs + OutW > 64 && ws + 1 < BitVec<SrcW>::NW) {
        w0 |= a.w[ws + 1] << (64 - bs);
      }
      return mask<OutW>(static_cast<storage_t<OutW>>(w0));
    } else if constexpr (OutW <= 128) {
      uint64_t w0 = a.w[ws] >> bs;
      if constexpr (bs != 0 && ws + 1 < BitVec<SrcW>::NW) {
        w0 |= a.w[ws + 1] << (64 - bs);
      }
      uint64_t w1 = 0;
      if constexpr (ws + 1 < BitVec<SrcW>::NW) {
        w1 = a.w[ws + 1] >> bs;
        if constexpr (bs + OutW > 128 && ws + 2 < BitVec<SrcW>::NW) {
          w1 |= a.w[ws + 2] << (64 - bs);
        }
      }
      return mask<OutW>(make_u128(w1, w0));
    } else {
      BitVec<OutW> r{};
      for (size_t i = 0; i < BitVec<OutW>::NW; ++i) {
        if (ws + i < BitVec<SrcW>::NW) {
          uint64_t word = a.w[ws + i] >> bs;
          if constexpr (bs != 0) {
            if (ws + i + 1 < BitVec<SrcW>::NW) {
              word |= a.w[ws + i + 1] << (64 - bs);
            }
          }
          r.w[i] = word;
        }
      }
      r.mask_top();
      return r;
    }
  }
}

template <uint32_t DstW, uint32_t Lo, uint32_t SW>
constexpr void set_slice_in_place(storage_t<DstW>& dst, param_t<SW> val) noexcept {
  if constexpr (DstW <= 64) {
    constexpr uint64_t sm = (SW == 64) ? ~uint64_t(0) : ((uint64_t(1) << SW) - 1);
    uint64_t cleared = static_cast<uint64_t>(dst) & ~(sm << Lo);
    uint64_t inserted = (static_cast<uint64_t>(val) & sm) << Lo;
    dst = mask<DstW>(static_cast<storage_t<DstW>>(cleared | inserted));
  } else if constexpr (DstW <= 128) {
    constexpr u128_t sm = (SW == 128) ? ~u128_t(0) : ((u128_t(1) << SW) - 1);
    u128_t cleared = dst & ~(sm << Lo);
    u128_t inserted = (static_cast<u128_t>(val) & sm) << Lo;
    dst = mask<DstW>(cleared | inserted);
  } else {
    constexpr size_t ws = Lo / 64;
    constexpr uint32_t bs = Lo % 64;
    if constexpr (SW <= 64) {
      constexpr uint64_t sm = (SW == 64) ? ~uint64_t(0) : ((uint64_t(1) << SW) - 1);
      uint64_t v = static_cast<uint64_t>(val) & sm;
      if constexpr (bs + SW <= 64) {
        if constexpr (ws < BitVec<DstW>::NW) {
          constexpr uint64_t m0 = sm << bs;
          dst.w[ws] = (dst.w[ws] & ~m0) | (v << bs);
        }
      } else {
        constexpr uint32_t lo_bits = 64 - bs;
        constexpr uint32_t hi_bits = SW - lo_bits;
        constexpr uint64_t m0 = ~uint64_t(0) << bs;
        constexpr uint64_t m1 = (uint64_t(1) << hi_bits) - 1;
        if constexpr (ws < BitVec<DstW>::NW) {
          dst.w[ws] = (dst.w[ws] & ~m0) | (v << bs);
        }
        if constexpr (ws + 1 < BitVec<DstW>::NW) {
          dst.w[ws + 1] = (dst.w[ws + 1] & ~m1) | (v >> lo_bits);
        }
      }
    } else if constexpr (SW <= 128) {
      set_slice_in_place<DstW, Lo, 64>(dst, static_cast<uint64_t>(val));
      set_slice_in_place<DstW, Lo + 64, SW - 64>(
          dst, static_cast<storage_t<SW - 64>>(val >> 64));
    } else {
      constexpr size_t full = SW / 64;
      constexpr uint32_t rem = SW % 64;
      for (size_t i = 0; i < full; ++i) {
        uint64_t v = val.w[i];
        if constexpr (bs == 0) {
          if (ws + i < BitVec<DstW>::NW) dst.w[ws + i] = v;
        } else {
          constexpr uint64_t m0 = ~uint64_t(0) << bs;
          if (ws + i < BitVec<DstW>::NW) {
            dst.w[ws + i] = (dst.w[ws + i] & ~m0) | (v << bs);
          }
          if (ws + i + 1 < BitVec<DstW>::NW) {
            dst.w[ws + i + 1] = (dst.w[ws + i + 1] & m0) | (v >> (64 - bs));
          }
        }
      }
      if constexpr (rem != 0) {
        set_slice_in_place<DstW, Lo + static_cast<uint32_t>(full * 64), rem>(
            dst, static_cast<storage_t<rem>>(val.w[full]));
      }
    }
    if constexpr (Lo + SW > DstW) dst.mask_top();
  }
}

template <uint32_t DstW, uint32_t Lo, uint32_t SW>
constexpr storage_t<DstW> set_slice(storage_t<DstW> dst, param_t<SW> val) noexcept {
  set_slice_in_place<DstW, Lo, SW>(dst, val);
  return dst;
}

template <uint32_t ElemW, uint32_t Count, uint32_t OutW>
constexpr storage_t<OutW> repeat(param_t<ElemW> a) noexcept {
  storage_t<OutW> r{};
  for (uint32_t i = 0; i < Count; ++i) {
    if constexpr (OutW <= 128) {
      r = static_cast<storage_t<OutW>>(r | (static_cast<storage_t<OutW>>(a) << (i * ElemW)));
    } else {
      for (uint32_t b = 0; b < ElemW; ++b) {
        bool bit = false;
        if constexpr (ElemW <= 64) bit = ((static_cast<uint64_t>(a) >> b) & 1ULL) != 0;
        else if constexpr (ElemW <= 128) bit = ((static_cast<u128_t>(a) >> b) & 1) != 0;
        else bit = a.get_bit(b);
        r.set_bit(i * ElemW + b, bit);
      }
    }
  }
  return mask<OutW>(r);
}

template <uint32_t W, uint32_t BaseLo, uint32_t Stride, uint32_t ElemW, uint32_t N, bool DefaultZero, bool ExactPow2 = false>
constexpr storage_t<ElemW> select_strided(param_t<W> base, uint64_t idx) noexcept {
  if constexpr (!ExactPow2) {
    if (idx >= N) {
      if constexpr (DefaultZero) return storage_t<ElemW>{};
      else idx = N - 1;
    }
  }
  if constexpr (W <= 128) {
    uint32_t bit = BaseLo + static_cast<uint32_t>(idx) * Stride;
    return mask<ElemW>(static_cast<storage_t<ElemW>>(base >> bit));
  } else if constexpr (ElemW == 32 && Stride == 32 && (BaseLo % 32 == 0)) {
    uint32_t slot = (BaseLo / 32) + static_cast<uint32_t>(idx);
    return static_cast<uint32_t>(base.w[slot >> 1] >> ((slot & 1u) * 32u));
  } else if constexpr (ElemW == 64 && Stride == 64 && (BaseLo % 64 == 0)) {
    return base.w[(BaseLo / 64) + static_cast<uint32_t>(idx)];
  } else {
    uint32_t bit = BaseLo + static_cast<uint32_t>(idx) * Stride;
    uint32_t wi = bit >> 6;
    uint32_t bo = bit & 63u;
    uint64_t lo = base.w[wi] >> bo;
    if (bo + ElemW > 64u) lo |= base.w[wi + 1] << (64u - bo);
    return mask<ElemW>(static_cast<storage_t<ElemW>>(lo));
  }
}

template <uint32_t DstW, uint32_t BaseLo, uint32_t Stride, uint32_t ElemW, uint32_t N, bool ExactPow2 = false>
constexpr void set_slice_strided(storage_t<DstW>& dst, uint64_t idx, param_t<ElemW> val) noexcept {
  if constexpr (!ExactPow2) {
    if (idx >= N) return;
  }
  if constexpr (DstW <= 128) {
    constexpr storage_t<DstW> elem_mask = (ElemW >= DstW) ? ~storage_t<DstW>(0)
        : ((storage_t<DstW>(1) << ElemW) - 1);
    uint32_t bit = BaseLo + static_cast<uint32_t>(idx) * Stride;
    storage_t<DstW> v = static_cast<storage_t<DstW>>(val) & elem_mask;
    dst = static_cast<storage_t<DstW>>((dst & ~(elem_mask << bit)) | (v << bit));
  } else if constexpr (ElemW == 32 && Stride == 32 && (BaseLo % 32 == 0)) {
    uint32_t slot = (BaseLo / 32) + static_cast<uint32_t>(idx);
    uint32_t wi = slot >> 1;
    uint32_t sh = (slot & 1u) * 32u;
    dst.w[wi] = (dst.w[wi] & ~(0xFFFFFFFFULL << sh)) | (static_cast<uint64_t>(static_cast<uint32_t>(val)) << sh);
  } else if constexpr (ElemW == 64 && Stride == 64 && (BaseLo % 64 == 0)) {
    dst.w[(BaseLo / 64) + static_cast<uint32_t>(idx)] = static_cast<uint64_t>(val);
  } else {
    constexpr uint64_t m = (ElemW == 64) ? ~uint64_t(0) : ((uint64_t(1) << ElemW) - 1);
    uint64_t v = static_cast<uint64_t>(val) & m;
    uint32_t bit = BaseLo + static_cast<uint32_t>(idx) * Stride;
    uint32_t wi = bit >> 6;
    uint32_t bo = bit & 63u;
    dst.w[wi] = (dst.w[wi] & ~(m << bo)) | (v << bo);
    if (bo + ElemW > 64u) {
      uint32_t rem = bo + ElemW - 64u;
      uint64_t hi_mask = (uint64_t(1) << rem) - 1;
      dst.w[wi + 1] = (dst.w[wi + 1] & ~hi_mask) | (v >> (64u - bo));
    }
  }
}

template <uint32_t W, uint32_t BaseLo, uint32_t Stride, uint32_t ElemW, uint32_t N, bool GuaranteedOneHot>
constexpr storage_t<ElemW> select_onehot_strided(param_t<W> base, uint64_t m) noexcept {
  if constexpr (GuaranteedOneHot) {
    if (m == 0) return storage_t<ElemW>{};
    uint32_t idx = static_cast<uint32_t>(std::countr_zero(m));
    return select_strided<W, BaseLo, Stride, ElemW, N, true>(base, idx);
  } else {
    if (__builtin_expect((m & (m - 1)) == 0, 1)) {
      if (m == 0) return storage_t<ElemW>{};
      uint32_t idx = static_cast<uint32_t>(std::countr_zero(m));
      return select_strided<W, BaseLo, Stride, ElemW, N, true>(base, idx);
    }
    storage_t<ElemW> acc{};
    while (m) {
      uint32_t idx = static_cast<uint32_t>(std::countr_zero(m));
      m &= m - 1;
      acc = static_cast<storage_t<ElemW>>(acc | select_strided<W, BaseLo, Stride, ElemW, N, true>(base, idx));
    }
    return acc;
  }
}

template <uint32_t ElemW, uint32_t BaseLo, uint32_t Stride, uint32_t SubW, uint32_t Count, bool DefaultZero, bool ExactPow2 = false, size_t N>
[[gnu::always_inline]] inline constexpr storage_t<SubW> select_array(
    const std::array<storage_t<ElemW>, N>& arr, uint64_t idx) noexcept {
  if constexpr (!ExactPow2) {
    if (idx >= Count) {
      if constexpr (DefaultZero) return storage_t<SubW>{};
      else idx = Count - 1;
    }
  }
  if constexpr (Stride % ElemW == 0) {
    constexpr uint32_t Elem0 = BaseLo / ElemW;
    constexpr uint32_t ElemStride = Stride / ElemW;
    constexpr uint32_t FieldLo = BaseLo % ElemW;
    const uint32_t safe_idx = ExactPow2 ? (static_cast<uint32_t>(idx) & (Count - 1u))
                                        : static_cast<uint32_t>(idx);
    const auto v = arr[Elem0 + safe_idx * ElemStride];
    if constexpr (FieldLo == 0 && SubW == ElemW) {
      return v;
    } else {
      return slice<ElemW, FieldLo + SubW - 1, FieldLo>(v);
    }
  } else {
    uint32_t bit = BaseLo + static_cast<uint32_t>(idx) * Stride;
    uint32_t ei = bit / ElemW;
    uint32_t fl = bit % ElemW;
    return mask<SubW>(static_cast<storage_t<SubW>>(arr[ei] >> fl));
  }
}

template <uint32_t ElemW, uint32_t BaseLo, uint32_t Stride, uint32_t SubW, uint32_t Count, bool ExactPow2 = false, size_t N>
[[gnu::always_inline]] inline constexpr void set_array_strided(
    std::array<storage_t<ElemW>, N>& arr, uint64_t idx, param_t<SubW> val) noexcept {
  if constexpr (!ExactPow2) {
    if (idx >= Count) return;
  }
  if constexpr (Stride % ElemW == 0) {
    constexpr uint32_t Elem0 = BaseLo / ElemW;
    constexpr uint32_t ElemStride = Stride / ElemW;
    constexpr uint32_t FieldLo = BaseLo % ElemW;
    auto& dst = arr[Elem0 + static_cast<uint32_t>(idx) * ElemStride];
    if constexpr (FieldLo == 0 && SubW == ElemW) {
      dst = mask<ElemW>(static_cast<storage_t<ElemW>>(val));
    } else {
      set_slice_in_place<ElemW, FieldLo, SubW>(dst, val);
    }
  } else {
    uint32_t bit = BaseLo + static_cast<uint32_t>(idx) * Stride;
    uint32_t ei = bit / ElemW;
    uint32_t fl = bit % ElemW;
    constexpr storage_t<ElemW> m = (SubW >= ElemW) ? ~storage_t<ElemW>(0)
        : ((storage_t<ElemW>(1) << SubW) - 1);
    storage_t<ElemW> v = static_cast<storage_t<ElemW>>(val) & m;
    arr[ei] = static_cast<storage_t<ElemW>>((arr[ei] & ~(m << fl)) | (v << fl));
  }
}

template <uint32_t ElemW, uint32_t BaseLo, uint32_t Stride, uint32_t SubW, uint32_t Count, bool GuaranteedOneHot, size_t N>
[[gnu::always_inline]] inline constexpr storage_t<SubW> select_onehot_array(
    const std::array<storage_t<ElemW>, N>& arr, uint64_t m) noexcept {
  if constexpr (GuaranteedOneHot) {
    if (m == 0) return storage_t<SubW>{};
    uint32_t idx = static_cast<uint32_t>(std::countr_zero(m));
    return select_array<ElemW, BaseLo, Stride, SubW, Count, true, false>(arr, idx);
  } else {
    if (__builtin_expect((m & (m - 1)) == 0, 1)) {
      if (m == 0) return storage_t<SubW>{};
      uint32_t idx = static_cast<uint32_t>(std::countr_zero(m));
      return select_array<ElemW, BaseLo, Stride, SubW, Count, true, false>(arr, idx);
    }
    storage_t<SubW> acc{};
    while (m) {
      uint32_t idx = static_cast<uint32_t>(std::countr_zero(m));
      m &= m - 1;
      acc = static_cast<storage_t<SubW>>(acc | select_array<ElemW, BaseLo, Stride, SubW, Count, true, false>(arr, idx));
    }
    return acc;
  }
}

template <uint32_t InW, uint32_t OutW, uint32_t BaseVal>
constexpr storage_t<OutW> priority_index(uint64_t x) noexcept {
  if (x == 0) return storage_t<OutW>{};
  return mask<OutW>(static_cast<storage_t<OutW>>(BaseVal + static_cast<uint32_t>(std::countr_zero(x))));
}

template <uint32_t InW, uint32_t OutW, uint32_t BaseVal>
constexpr storage_t<OutW> priority_option(uint64_t x) noexcept {
  if (x == 0) return storage_t<OutW>{};
  uint64_t idx = BaseVal + static_cast<uint32_t>(std::countr_zero(x));
  return mask<OutW>(static_cast<storage_t<OutW>>((idx << 1) | 1ULL));
}

} // namespace neo_sim
#endif // NEO_SIM_RUNTIME_DEFINED
"#;

const CPP_TRACE_HELPERS: &str = r#"
#ifndef NEO_SIM_TRACE_HELPERS_DEFINED
#define NEO_SIM_TRACE_HELPERS_DEFINED
namespace neo_sim {

template <uint32_t W>
inline std::string to_hex(storage_t<W> v) {
  static constexpr char kHex[] = "0123456789abcdef";
  if constexpr (W <= 64) {
    uint64_t x = static_cast<uint64_t>(v);
    if (x == 0) return "0";
    char buf[16];
    int n = 0;
    while (x != 0) {
      buf[n++] = kHex[x & 0xFU];
      x >>= 4;
    }
    std::string s(n, '0');
    for (int i = 0; i < n; ++i) s[i] = buf[n - 1 - i];
    return s;
  } else if constexpr (W <= 128) {
    u128_t x = static_cast<u128_t>(v);
    if (x == 0) return "0";
    char buf[32];
    int n = 0;
    while (x != 0) {
      buf[n++] = kHex[static_cast<unsigned>(x & 0xFU)];
      x >>= 4;
    }
    std::string s(n, '0');
    for (int i = 0; i < n; ++i) s[i] = buf[n - 1 - i];
    return s;
  } else {
    constexpr uint32_t nibbles = (W + 3) / 4;
    std::string s;
    s.reserve(nibbles);
    bool started = false;
    for (uint32_t ni = nibbles; ni-- > 0;) {
      unsigned nib = 0;
      for (uint32_t b = 0; b < 4; ++b) {
        uint32_t bit = ni * 4 + b;
        if (bit < W && v.get_bit(bit)) nib |= (1U << b);
      }
      if (nib != 0 || started || ni == 0) {
        started = true;
        s.push_back(kHex[nib]);
      }
    }
    return s;
  }
}

template <uint32_t W>
inline std::string to_bin(storage_t<W> v) {
  std::string s(W, '0');
  if constexpr (W <= 64) {
    uint64_t x = static_cast<uint64_t>(v);
    for (uint32_t i = 0; i < W; ++i) {
      s[W - 1 - i] = ((x >> i) & 1ULL) ? '1' : '0';
    }
  } else if constexpr (W <= 128) {
    u128_t x = static_cast<u128_t>(v);
    for (uint32_t i = 0; i < W; ++i) {
      s[W - 1 - i] = ((x >> i) & 1U) ? '1' : '0';
    }
  } else {
    for (uint32_t i = 0; i < W; ++i) {
      s[W - 1 - i] = v.get_bit(i) ? '1' : '0';
    }
  }
  return s;
}

template <uint32_t W>
inline storage_t<W> from_hex(const char* hex) noexcept {
  if (!hex) return storage_t<W>{};
  if (hex[0] == '0' && (hex[1] == 'x' || hex[1] == 'X')) hex += 2;
  auto hex_val = [](char c) noexcept -> int {
    if (c >= '0' && c <= '9') return c - '0';
    if (c >= 'a' && c <= 'f') return c - 'a' + 10;
    if (c >= 'A' && c <= 'F') return c - 'A' + 10;
    return -1;
  };
  if constexpr (W <= 64) {
    uint64_t x = 0;
    for (const char* p = hex; *p; ++p) {
      int d = hex_val(*p);
      if (d >= 0) x = (x << 4) | static_cast<uint64_t>(d);
    }
    return mask<W>(static_cast<storage_t<W>>(x));
  } else if constexpr (W <= 128) {
    u128_t x = 0;
    for (const char* p = hex; *p; ++p) {
      int d = hex_val(*p);
      if (d >= 0) x = (x << 4) | static_cast<u128_t>(d);
    }
    return mask<W>(x);
  } else {
    BitVec<W> r{};
    // Collect valid hex digits, then place LSB-first.
    std::string digits;
    for (const char* p = hex; *p; ++p) {
      int d = hex_val(*p);
      if (d >= 0) digits.push_back(static_cast<char>(d));
    }
    uint32_t bit = 0;
    for (size_t i = digits.size(); i-- > 0 && bit < W;) {
      unsigned nib = static_cast<unsigned>(digits[i]);
      for (uint32_t b = 0; b < 4 && bit < W; ++b, ++bit) {
        if ((nib >> b) & 1U) r.set_bit(bit, true);
      }
    }
    r.mask_top();
    return r;
  }
}

} // namespace neo_sim
#endif // NEO_SIM_TRACE_HELPERS_DEFINED
"#;
