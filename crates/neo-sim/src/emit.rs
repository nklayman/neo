//! C++20 simulator code generator exploiting Neo's clock domains and verified pipelines.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;

use neo_ir::{
    BinaryOp, BitConst, Expr, HwType, IrResetKind, LValue, PortDir, SignalKind, Stmt, UnaryOp,
};

use crate::SimError;
use crate::analysis::{
    AnalyzedDesign, BatchStrategy, ClockDomainAnalysis, CombNode, IslandResetPolicy,
    PipelineIsland, collect_stmt_sig_io,
};
use crate::flatten::{FlatClock, FlatDesign, FlatMemory, FlatPort, FlatSigId};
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
            self.line(&format!("  std::vector<{ty}> words;"));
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
            self.line(&format!("ram_{i}.words.assign({}, {init});", ram.depth));
        }
        for isl in &all_islands {
            self.line(&format!("init_pipe_{}(false);", isl.id));
        }
        self.line("eval_comb();");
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

        // 6. `eval_comb()` method.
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
                let w = self.flat.signal(r).width;
                self.line(&format!(
                    "{} r_{} = {{}};",
                    cpp_type(w),
                    self.sig_names[r.0 as usize]
                ));
            }
            for isl in &dom.fused_islands {
                self.line(&format!(
                    "alignas(64) PipeOut_{} pipe_ring_{}[{}] = {{}};",
                    isl.id, isl.id, isl.depth
                ));
                self.line(&format!("uint32_t pipe_head_{} = 0;", isl.id));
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

    fn emit_eval_comb(&mut self) -> Result<(), SimError> {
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
        self.line("eval_comb();");
        if self.options.enable_trace {
            self.line(&format!(
                "if (trace_enabled && (nw_fp_ || vcd_fp_)) trace_record(\"{cname}\", false);"
            ));
        }
        self.indent -= 1;
        self.line("}");
        self.blank();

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
                self.line("eval_comb();");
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
            self.line("eval_comb();");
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
            self.line("  if (neo_capture_assertions) return;");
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
        // Compute pre_seq_comb_nodes into local wires.
        let mut local_wires: HashMap<FlatSigId, String> = HashMap::new();
        let mut dst_map: HashMap<FlatSigId, String> = HashMap::new();
        let mut written = Vec::new();
        for &cnode in &dom.pre_seq_comb_nodes {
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
        let empty_ring = HashMap::new();
        for &cnode in &dom.pre_seq_comb_nodes {
            let scope = ReadScope::Member {
                overrides: &local_wires,
                ring_elem_overrides: &empty_ring,
            };
            self.emit_comb_node(cnode, &scope, &dst_map)?;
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
            self.line(&format!(
                "PipeOut_{} _pipe_next_{} = eval_pipe_{}({});",
                isl.id,
                isl.id,
                isl.id,
                args.join(", ")
            ));
            evaluated_islands.push(isl);
        }

        // Snapshot NBA shadow regs (only stateful regs that are read during seq!).
        let mut read_overrides = local_wires;
        for &r in &dom.needs_shadow_regs {
            let w = self.flat.signal(r).width;
            let old_name = format!("_old_{}", self.sig_names[r.0 as usize]);
            self.line(&format!(
                "{} {old_name} = r_{};",
                cpp_type(w),
                self.sig_names[r.0 as usize]
            ));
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
            self.emit_stmts(&dom.stateful_reset_stmts, &const_scope, &reg_dsts)?;
            self.emit_stmts(&dom.stateful_unreset_seq_stmts, &read_scope, &reg_dsts)?;
        } else {
            self.emit_stmts(&dom.stateful_reset_seq_stmts, &read_scope, &reg_dsts)?;
            self.emit_stmts(&dom.stateful_unreset_seq_stmts, &read_scope, &reg_dsts)?;
        }

        // Commit fused pipeline ring updates (or reset rings).
        for isl in &dom.fused_islands {
            if reset_active && isl.reset_policy == IslandResetPolicy::AllConstReset {
                self.line(&format!("init_pipe_{}(true);", isl.id));
            } else if evaluated_islands.iter().any(|e| e.id == isl.id) {
                self.line(&format!(
                    "pipe_ring_{}[pipe_head_{}] = _pipe_next_{};",
                    isl.id, isl.id, isl.id
                ));
                self.line(&format!(
                    "if (++pipe_head_{} == {}) pipe_head_{} = 0;",
                    isl.id, isl.depth, isl.id
                ));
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
                // 1. AoS `step_batch_<clk>` using `k_min`-lane multi-island SIMD super-stepping!
                self.line(&format!(
                    "void step_batch_{cname}(const Inputs* __restrict__ in, Outputs* __restrict__ out, size_t n) noexcept {{"
                ));
                self.indent += 1;
                self.emit_closed_loop_superstep_body(dom, k_min, &cname, false)?;
                self.indent -= 1;
                self.line("}");
                self.blank();

                // 2. SoA `step_batch_<clk>_soa` using `k_min`-lane multi-island SIMD super-stepping!
                self.line(&format!(
                    "void step_batch_{cname}_soa({soa_params}) noexcept {{"
                ));
                self.indent += 1;
                self.emit_closed_loop_superstep_body(dom, k_min, &cname, true)?;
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
            self.line("eval_comb();");
        }
        Ok(())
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
        let mut local_wires: HashMap<FlatSigId, String> = HashMap::new();
        let mut dst_map: HashMap<FlatSigId, String> = HashMap::new();
        let mut written = Vec::new();
        for &cnode in &dom.pre_seq_comb_nodes {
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
        for &cnode in &dom.pre_seq_comb_nodes {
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
            let w = self.flat.signal(r).width;
            let old_name = format!("_old_{}", self.sig_names[r.0 as usize]);
            self.line(&format!(
                "{} {old_name} = r_{};",
                cpp_type(w),
                self.sig_names[r.0 as usize]
            ));
            read_overrides.insert(r, old_name);
        }
        let reg_dsts = self.stateful_reg_member_map(dom);
        let read_scope = ReadScope::Member {
            overrides: &read_overrides,
            ring_elem_overrides: &ring_override,
        };
        self.emit_stmts(&dom.stateful_reset_seq_stmts, &read_scope, &reg_dsts)?;
        self.emit_stmts(&dom.stateful_unreset_seq_stmts, &read_scope, &reg_dsts)?;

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
        self.line("eval_comb();");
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
        self.line("eval_comb();");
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
        let addr = self.packed_part(ram.raddr, port, ram.address_width(), scope);
        let zero = cpp_type(ram.width);
        format!(
            "({addr} < {}ULL ? ram_{i}.words[{addr}] : {zero}{{}})",
            ram.depth
        )
    }

    fn emit_memory_edge(&mut self, i: usize, ram: &FlatMemory, scope: &ReadScope<'_>) {
        if ram.synchronous {
            for port in 0..ram.reads {
                let word = self.memory_read(i, ram, port, scope);
                self.line(&format!("ram_{i}.q[{port}] = {word};"));
            }
        }
        // Later ports overwrite only the bytes they enable.
        let bytes = ram.width / 8;
        for port in 0..ram.writes {
            let addr = self.packed_part(ram.waddr, port, ram.address_width(), scope);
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

    fn emit_stmts(
        &mut self,
        stmts: &[Stmt],
        read_scope: &ReadScope<'_>,
        dst_map: &HashMap<FlatSigId, String>,
    ) -> Result<(), SimError> {
        for stmt in stmts {
            match stmt {
                Stmt::Assign { lhs, rhs } => {
                    self.emit_assign(lhs, rhs, read_scope, dst_map)?;
                }
                Stmt::If {
                    cond,
                    then_stmts,
                    else_stmts,
                } => {
                    let c = self.emit_expr(cond, read_scope)?;
                    let c_bool = to_bool_expr(&c, cond.width());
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
                    SignalKind::Wire => format!("w_{}", self.sig_names[sig.0 as usize]),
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
                let ow = operand.width();
                let a = self.emit_expr(operand, scope)?;
                let sw = hi - lo + 1;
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
    bool neg = a.sign_bit();
    if (sh >= W) {
      BitVec<W> r{};
      if (neg) {
        for (size_t i = 0; i < BitVec<W>::NW; ++i) r.w[i] = ~uint64_t(0);
        r.mask_top();
      }
      return r;
    }
    BitVec<W> r = lshr<W>(a, sh);
    if (neg && sh > 0) {
      for (uint32_t b = W - static_cast<uint32_t>(sh); b < W; ++b) r.set_bit(b, true);
    }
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
