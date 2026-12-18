//! Shared CPU multicore runtime, multi-clock independence analysis, and `<Class>Swarm` emitter.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;

use neo_ir::{PortDir, SignalKind};

use crate::analysis::{
    AnalyzedDesign, BatchStrategy, CombNode, collect_expr_sigs, collect_stmt_sig_io,
};
use crate::comb_opt::{collect_comb_node_read_sigs, collect_comb_node_written};
use crate::emit::cpp_ident;
use crate::flatten::{FlatDesign, FlatSigId};

/// Clock-domain independence analysis for multi-clock concurrent stepping and SoA batching.
#[derive(Debug, Clone)]
pub struct ClockIndependenceInfo {
    /// True when `flat.clocks.len() >= 2` and every clock domain's state, memories,
    /// outputs, and resets are isolated from every other clock domain.
    pub all_independent: bool,
    /// True when every top-level data input port read by any domain is read by only that domain.
    pub all_inputs_exclusive: bool,
    /// True when every non-zero top-level output port is driven by a single clock domain.
    pub all_outputs_exclusive: bool,
    /// Per-domain exclusive data input ports (in `flat.ports` order).
    pub domain_input_ports: Vec<Vec<FlatSigId>>,
    /// Per-domain exclusive data output ports (in `flat.ports` order).
    pub domain_output_ports: Vec<Vec<FlatSigId>>,
    /// Per-domain combinational nodes needed to materialize `domain_output_ports[d]`,
    /// ordered consistently with `analyzed.comb_topo`.
    pub domain_output_comb_nodes: Vec<Vec<CombNode>>,
    /// Map from `FlatSigId` of an exclusive domain input or output port to its owning domain index.
    pub port_owner: HashMap<FlatSigId, usize>,
    /// Map from memory index `mi` to its owning domain index (when `all_independent`).
    pub mem_owner: HashMap<usize, usize>,
}

impl ClockIndependenceInfo {
    pub fn empty(num_clocks: usize) -> Self {
        Self {
            all_independent: false,
            all_inputs_exclusive: false,
            all_outputs_exclusive: false,
            domain_input_ports: vec![Vec::new(); num_clocks],
            domain_output_ports: vec![Vec::new(); num_clocks],
            domain_output_comb_nodes: vec![Vec::new(); num_clocks],
            port_owner: HashMap::new(),
            mem_owner: HashMap::new(),
        }
    }
}

/// Checks whether a multi-clock design has strictly independent clock domains with zero
/// cross-domain sequential, combinational, reset, memory, or assertion couplings.
pub fn analyze_clock_independence(
    flat: &FlatDesign,
    analyzed: &AnalyzedDesign,
) -> ClockIndependenceInfo {
    let n_clk = flat.clocks.len();
    if n_clk < 2 || analyzed.domains.len() != n_clk {
        return ClockIndependenceInfo::empty(n_clk);
    }

    // Require zero clocked assertions and zero outlined submodules so concurrent stepping is race-free.
    if !flat.assertions.is_empty() || !flat.submodule_insts.is_empty() {
        return ClockIndependenceInfo::empty(n_clk);
    }

    let mut clk_to_dom: HashMap<crate::flatten::ClockId, usize> = HashMap::new();
    for (di, dom) in analyzed.domains.iter().enumerate() {
        clk_to_dom.insert(dom.clock, di);
    }

    // Check cascaded async resets (`withResetFrom`).
    for dom in &analyzed.domains {
        if !dom.cascaded_async_reset_stmts.is_empty() {
            return ClockIndependenceInfo::empty(n_clk);
        }
    }

    // Map registers and island rings/outputs to owning clock domain.
    let mut sig_owner: HashMap<FlatSigId, usize> = HashMap::new();
    let mut island_owner: HashMap<usize, usize> = HashMap::new();
    for (di, dom) in analyzed.domains.iter().enumerate() {
        for &r in &dom.stateful_regs {
            sig_owner.insert(r, di);
        }
        for isl in &dom.fused_islands {
            island_owner.insert(isl.id, di);
            for &r in &isl.internal_regs {
                sig_owner.insert(r, di);
            }
            for &r in &isl.output_regs {
                sig_owner.insert(r, di);
            }
        }
    }
    for (&sig, &(isl_id, _)) in &analyzed.ring_output_regs {
        if let Some(&di) = island_owner.get(&isl_id) {
            sig_owner.insert(sig, di);
        }
    }

    // Check all memories: reject any dual-clock or cross-clock memory.
    let mut mem_owner: HashMap<usize, usize> = HashMap::new();
    for (mi, ram) in flat.memories.iter().enumerate() {
        if ram.is_dual_clock() || ram.clock != ram.read_clock {
            return ClockIndependenceInfo::empty(n_clk);
        }
        let Some(&di) = clk_to_dom.get(&ram.clock) else {
            return ClockIndependenceInfo::empty(n_clk);
        };
        mem_owner.insert(mi, di);
        sig_owner.insert(ram.rdata, di);
    }

    // Exclude fused-island internal combinational nodes when inspecting global comb graph.
    let mut owned_comb: HashSet<CombNode> = HashSet::new();
    for dom in &analyzed.domains {
        for isl in &dom.fused_islands {
            owned_comb.extend(isl.owned_comb_nodes.iter().copied());
        }
    }

    // Build writers map over global non-owned comb nodes.
    let mut node_writes: HashMap<CombNode, Vec<FlatSigId>> = HashMap::new();
    let mut node_reads: HashMap<CombNode, HashSet<FlatSigId>> = HashMap::new();
    let mut writers: HashMap<FlatSigId, Vec<CombNode>> = HashMap::new();
    let mut topo_pos: HashMap<CombNode, usize> = HashMap::new();
    for (pos, &cnode) in analyzed.comb_topo.iter().enumerate() {
        topo_pos.insert(cnode, pos);
        if owned_comb.contains(&cnode) {
            continue;
        }
        let mut ws = Vec::new();
        collect_comb_node_written(cnode, flat, &mut ws);
        ws.sort();
        ws.dedup();
        let mut rs = HashSet::new();
        collect_comb_node_read_sigs(cnode, flat, &mut rs);
        for &w in &ws {
            if flat.signal(w).kind != SignalKind::Reg {
                writers.entry(w).or_default().push(cnode);
            }
        }
        node_writes.insert(cnode, ws);
        node_reads.insert(cnode, rs);
    }

    let data_input_set: HashSet<FlatSigId> = flat
        .ports
        .iter()
        .filter(|p| p.dir == PortDir::Input && !p.is_clock && !p.is_reset && p.width > 0)
        .map(|p| p.signal)
        .collect();
    let reset_input_set: HashSet<FlatSigId> = flat
        .ports
        .iter()
        .filter(|p| p.dir == PortDir::Input && p.is_reset)
        .map(|p| p.signal)
        .collect();

    // Verify each domain reads ONLY its own registers, memories, and reset pins (plus inputs).
    let mut input_readers: HashMap<FlatSigId, HashSet<usize>> = HashMap::new();
    let mut all_reads = HashSet::new();
    let mut dummy_w = HashSet::new();
    for (di, dom) in analyzed.domains.iter().enumerate() {
        all_reads.clear();
        for &cnode in &dom.pre_seq_comb_nodes {
            if let CombNode::MemoryRead { memory, .. } = cnode
                && mem_owner.get(&memory) != Some(&di)
            {
                return ClockIndependenceInfo::empty(n_clk);
            }
            if let Some(rs) = node_reads.get(&cnode) {
                all_reads.extend(rs.iter().copied());
            }
        }
        dummy_w.clear();
        collect_stmt_sig_io(&dom.stateful_reset_seq_stmts, &mut dummy_w, &mut all_reads);
        collect_stmt_sig_io(&dom.stateful_unreset_seq_stmts, &mut dummy_w, &mut all_reads);
        for isl in &dom.fused_islands {
            all_reads.extend(isl.input_signals.iter().copied());
            if let Some(gate) = &isl.gate {
                collect_expr_sigs(gate, &mut all_reads);
            }
            for st in &isl.stages {
                for &cnode in &st.comb_nodes {
                    if let CombNode::MemoryRead { memory, .. } = cnode
                        && mem_owner.get(&memory) != Some(&di)
                    {
                        return ClockIndependenceInfo::empty(n_clk);
                    }
                    collect_comb_node_read_sigs(cnode, flat, &mut all_reads);
                }
                collect_stmt_sig_io(&st.seq_stmts, &mut dummy_w, &mut all_reads);
            }
        }
        for (mi, ram) in flat.memories.iter().enumerate() {
            if mem_owner.get(&mi) == Some(&di) {
                all_reads.extend([ram.raddr, ram.waddr, ram.wdata, ram.wmask]);
                all_reads.extend(ram.enable);
                all_reads.extend(ram.read_enable);
            }
        }

        let own_reset_sig = flat.clocks[dom.clock.0 as usize].reset_active_high_signal;
        let own_reset_port = flat.clocks[dom.clock.0 as usize].reset_port_signal;
        for &sig in &all_reads {
            if let Some(&owner) = sig_owner.get(&sig)
                && owner != di
            {
                return ClockIndependenceInfo::empty(n_clk);
            }
            if reset_input_set.contains(&sig) && Some(sig) != own_reset_port {
                return ClockIndependenceInfo::empty(n_clk);
            }
            if Some(sig) != own_reset_sig
                && flat.signal(sig).kind == SignalKind::Wire
                && flat.clocks.iter().any(|c| c.reset_active_high_signal == Some(sig))
            {
                return ClockIndependenceInfo::empty(n_clk);
            }
            if data_input_set.contains(&sig) {
                input_readers.entry(sig).or_default().insert(di);
            }
        }
    }

    // Partition top-level outputs by backward combinational cone ownership.
    let mut domain_output_ports: Vec<Vec<FlatSigId>> = vec![Vec::new(); n_clk];
    let mut domain_output_cone_sets: Vec<HashSet<CombNode>> = vec![HashSet::new(); n_clk];
    let mut port_owner: HashMap<FlatSigId, usize> = HashMap::new();
    let mut all_outputs_exclusive = true;

    for p in &flat.ports {
        if p.dir != PortDir::Output || p.width == 0 {
            continue;
        }
        let mut cone: HashSet<CombNode> = HashSet::new();
        let mut stack: Vec<CombNode> = writers.get(&p.signal).cloned().unwrap_or_default();
        for &cn in &stack {
            cone.insert(cn);
        }
        let mut leaf_owners: HashSet<usize> = HashSet::new();
        if let Some(&owner) = sig_owner.get(&p.signal) {
            leaf_owners.insert(owner);
        }
        let mut leaf_inputs: HashSet<FlatSigId> = HashSet::new();
        let mut reads_foreign_reset = false;
        while let Some(cn) = stack.pop() {
            if let CombNode::MemoryRead { memory, .. } = cn
                && let Some(&owner) = mem_owner.get(&memory)
            {
                leaf_owners.insert(owner);
                if flat.memories[memory].synchronous {
                    continue;
                }
            }
            if let Some(rs) = node_reads.get(&cn) {
                for &r in rs {
                    if let Some(&owner) = sig_owner.get(&r) {
                        leaf_owners.insert(owner);
                    } else if data_input_set.contains(&r) {
                        leaf_inputs.insert(r);
                    } else if reset_input_set.contains(&r)
                        || flat.clocks.iter().any(|c| c.reset_active_high_signal == Some(r))
                    {
                        reads_foreign_reset = true;
                    } else if let Some(pnodes) = writers.get(&r) {
                        for &pn in pnodes {
                            if cone.insert(pn) {
                                stack.push(pn);
                            }
                        }
                    }
                }
            }
        }
        if reads_foreign_reset || leaf_owners.len() > 1 {
            return ClockIndependenceInfo::empty(n_clk);
        }
        if let Some(&owner) = leaf_owners.iter().next() {
            domain_output_ports[owner].push(p.signal);
            domain_output_cone_sets[owner].extend(cone);
            port_owner.insert(p.signal, owner);
            for inp in leaf_inputs {
                input_readers.entry(inp).or_default().insert(owner);
            }
        } else if let Some(first_inp) = leaf_inputs.iter().next()
            && let Some(owners) = input_readers.get(first_inp)
            && owners.len() == 1
            && leaf_inputs
                .iter()
                .all(|i| input_readers.get(i) == Some(owners))
            && let Some(&owner) = owners.iter().next()
        {
            domain_output_ports[owner].push(p.signal);
            domain_output_cone_sets[owner].extend(cone);
            port_owner.insert(p.signal, owner);
        } else {
            all_outputs_exclusive = false;
        }
    }

    let mut all_inputs_exclusive = true;
    let mut domain_input_ports: Vec<Vec<FlatSigId>> = vec![Vec::new(); n_clk];
    for p in &flat.ports {
        if p.dir == PortDir::Input
            && !p.is_clock
            && !p.is_reset
            && p.width > 0
            && let Some(readers) = input_readers.get(&p.signal)
        {
            if readers.len() == 1 {
                let owner = *readers.iter().next().unwrap();
                domain_input_ports[owner].push(p.signal);
                port_owner.insert(p.signal, owner);
            } else if readers.len() > 1 {
                all_inputs_exclusive = false;
            }
        }
    }

    // Order each domain's output combinational nodes consistently with `analyzed.comb_topo`.
    let mut domain_output_comb_nodes = Vec::with_capacity(n_clk);
    for cone_set in domain_output_cone_sets {
        let mut nodes: Vec<CombNode> = cone_set.into_iter().collect();
        nodes.sort_by_key(|n| topo_pos.get(n).copied().unwrap_or(usize::MAX));
        domain_output_comb_nodes.push(nodes);
    }

    ClockIndependenceInfo {
        all_independent: true,
        all_inputs_exclusive,
        all_outputs_exclusive,
        domain_input_ports,
        domain_output_ports,
        domain_output_comb_nodes,
        port_owner,
        mem_owner,
    }
}

/// Emits the shared C++20 `neo_sim::WorkerPool` runtime guarded by `NEO_SIM_MT_RUNTIME_DEFINED`.
pub(crate) fn emit_mt_runtime(out: &mut String) {
    out.push_str(CPP_MT_RUNTIME);
}

/// Emits the multi-instance `<ClassName>Swarm` wrapper backed by a single `neo_sim::WorkerPool`.
pub(crate) fn emit_cpu_swarm_class(
    out: &mut String,
    class_name: &str,
    flat: &FlatDesign,
    analyzed: &AnalyzedDesign,
    fused_run_eligible: bool,
) {
    let swarm_name = format!("{class_name}Swarm");
    let has_single_clock = flat.clocks.len() == 1;
    let has_reset_pin = has_single_clock && flat.clocks[0].reset_port_name.is_some();
    let cname = has_single_clock.then(|| cpp_ident(&flat.clocks[0].name));
    let _ = analyzed;

    let _ = writeln!(out, "// Multi-instance CPU worker swarm for `{class_name}`.");
    let _ = writeln!(out, "class {swarm_name} {{");
    let _ = writeln!(out, "public:");
    let _ = writeln!(
        out,
        "  explicit {swarm_name}(size_t n_instances, uint32_t threads = {class_name}::kDefaultThreads)"
    );
    let _ = writeln!(
        out,
        "      : n_(n_instances), slots_(n_instances ? std::make_unique<Slot[]>(n_instances) : nullptr), pool_(threads) {{}}"
    );
    let _ = writeln!(out, "  {swarm_name}(const {swarm_name}&) = delete;");
    let _ = writeln!(out, "  {swarm_name}& operator=(const {swarm_name}&) = delete;");
    let _ = writeln!(out, "  {swarm_name}({swarm_name}&&) = delete;");
    let _ = writeln!(out, "  {swarm_name}& operator=({swarm_name}&&) = delete;");
    let _ = writeln!(out);
    let _ = writeln!(out, "  size_t size() const noexcept {{ return n_; }}");
    let _ = writeln!(out, "  uint32_t threads() const noexcept {{ return pool_.threads(); }}");
    let _ = writeln!(out, "  {class_name}& instance(size_t i) noexcept {{ return slots_[i].sim; }}");
    let _ = writeln!(
        out,
        "  const {class_name}& instance(size_t i) const noexcept {{ return slots_[i].sim; }}"
    );
    let _ = writeln!(out);
    let _ = writeln!(out, "  template <class Fn>");
    let _ = writeln!(out, "  void for_each_parallel(Fn&& fn, size_t grain = 1) {{");
    let _ = writeln!(
        out,
        "    pool_.parallel_for_dynamic(n_, grain, [this, &fn](size_t idx) noexcept {{ fn(idx, slots_[idx].sim); }});"
    );
    let _ = writeln!(out, "  }}");

    if let Some(cname) = cname {
        let _ = writeln!(out);
        let _ = writeln!(out, "  void reset_all(uint64_t cycles = 1, size_t grain = 1) {{");
        if has_reset_pin {
            let _ = writeln!(
                out,
                "    pool_.parallel_for_dynamic(n_, grain, [this, cycles](size_t idx) noexcept {{"
            );
            let _ = writeln!(out, "      auto& sim = slots_[idx].sim;");
            let _ = writeln!(out, "      for (uint64_t c = 0; c < cycles; ++c) sim.step_{cname}_reset();");
            let _ = writeln!(out, "    }});");
        } else {
            let _ = writeln!(out, "    (void)cycles; (void)grain;");
        }
        let _ = writeln!(out, "  }}");
        let _ = writeln!(out);
        let _ = writeln!(out, "  void step_all(uint64_t cycles, size_t grain = 1) {{");
        let _ = writeln!(
            out,
            "    pool_.parallel_for_dynamic(n_, grain, [this, cycles](size_t idx) noexcept {{"
        );
        let _ = writeln!(out, "      auto& sim = slots_[idx].sim;");
        let _ = writeln!(out, "      for (uint64_t c = 0; c < cycles; ++c) sim.step_{cname}();");
        let _ = writeln!(out, "    }});");
        let _ = writeln!(out, "  }}");

        if fused_run_eligible {
            let _ = writeln!(out);
            let _ = writeln!(out, "  template <class IoFactory>");
            let _ = writeln!(
                out,
                "  void run_all(IoFactory&& make_io, uint64_t max_cycles, uint64_t* out_cycles = nullptr, size_t grain = 1) {{"
            );
            let _ = writeln!(
                out,
                "    pool_.parallel_for_dynamic(n_, grain, [this, &make_io, max_cycles, out_cycles](size_t idx) noexcept {{"
            );
            let _ = writeln!(out, "      auto& sim = slots_[idx].sim;");
            let _ = writeln!(out, "      auto io = make_io(idx, sim);");
            let _ = writeln!(out, "      const uint64_t cyc = sim.run_{cname}(io, max_cycles);");
            let _ = writeln!(out, "      if (out_cycles) out_cycles[idx] = cyc;");
            let _ = writeln!(out, "    }});");
            let _ = writeln!(out, "  }}");
        }
    }

    let _ = writeln!(out);
    let _ = writeln!(out, "private:");
    let _ = writeln!(out, "  struct alignas(64) Slot {{");
    let _ = writeln!(out, "    {class_name} sim;");
    let _ = writeln!(out, "    Slot() noexcept {{ sim.set_threads(1u); }}");
    let _ = writeln!(out, "  }};");
    let _ = writeln!(out, "  size_t n_ = 0;");
    let _ = writeln!(out, "  std::unique_ptr<Slot[]> slots_;");
    let _ = writeln!(out, "  neo_sim::WorkerPool pool_;");
    let _ = writeln!(out, "}};");
}

/// Checks if a domain emits a standalone `step_batch_<clk>_domain_soa` method when `all_independent`.
pub(crate) fn domain_has_soa_batch(
    dom_idx: usize,
    analyzed: &AnalyzedDesign,
    indep: &ClockIndependenceInfo,
) -> bool {
    if !indep.all_independent {
        return false;
    }
    match analyzed.domains[dom_idx].batch_strategy {
        BatchStrategy::OpenLoopVectorized { .. } => true,
        BatchStrategy::ClosedLoopSuperStep { .. } | BatchStrategy::StandardLoop => {
            indep.all_inputs_exclusive
                && (!indep.domain_input_ports[dom_idx].is_empty()
                    || !indep.domain_output_ports[dom_idx].is_empty())
        }
    }
}

const CPP_MT_RUNTIME: &str = r#"#ifndef NEO_SIM_MT_RUNTIME_DEFINED
#define NEO_SIM_MT_RUNTIME_DEFINED
namespace neo_sim {

inline void cpu_relax() noexcept {
#if defined(_MSC_VER) && (defined(_M_X64) || defined(_M_IX86))
  _mm_pause();
#elif defined(__x86_64__) || defined(__i386__)
  __builtin_ia32_pause();
#elif defined(__aarch64__)
  asm volatile("yield" ::: "memory");
#else
  std::this_thread::yield();
#endif
}

#ifdef __linux__
struct SysCpuEntry {
  uint32_t cpu;
  uint32_t sib_group;
  uint64_t cap;
  uint64_t freq;
};

inline bool read_sysfs_uint(const char* path, uint64_t& out) noexcept {
  std::FILE* fp = std::fopen(path, "r");
  if (!fp) return false;
  char buf[64];
  const bool ok = (std::fgets(buf, sizeof(buf), fp) != nullptr);
  std::fclose(fp);
  if (!ok) return false;
  uint64_t val = 0;
  bool any = false;
  for (size_t i = 0; buf[i] != '\0'; ++i) {
    const char ch = buf[i];
    if (ch >= '0' && ch <= '9') {
      val = val * 10u + static_cast<uint64_t>(ch - '0');
      any = true;
    } else if (any) {
      break;
    }
  }
  if (!any) return false;
  out = val;
  return true;
}

inline bool read_min_thread_sibling(uint32_t cpu, uint32_t& out_sib) noexcept {
  char path[128];
  std::snprintf(path, sizeof(path),
                "/sys/devices/system/cpu/cpu%u/topology/thread_siblings_list",
                static_cast<unsigned>(cpu));
  std::FILE* fp = std::fopen(path, "r");
  if (!fp) return false;
  char buf[256];
  const bool ok = (std::fgets(buf, sizeof(buf), fp) != nullptr);
  std::fclose(fp);
  if (!ok) return false;
  uint32_t best = ~0u;
  uint32_t cur = 0;
  bool in_num = false;
  for (size_t i = 0;; ++i) {
    const char ch = buf[i];
    if (ch >= '0' && ch <= '9') {
      cur = cur * 10u + static_cast<uint32_t>(ch - '0');
      in_num = true;
    } else {
      if (in_num) {
        if (cur < best) best = cur;
        cur = 0;
        in_num = false;
      }
      if (ch == '\0') break;
    }
  }
  if (best == ~0u) return false;
  out_sib = best;
  return true;
}

struct HostCpuInfo {
  std::vector<SysCpuEntry> topo;
  cpu_set_t base_mask{};
  bool has_base_mask = false;
};

inline const HostCpuInfo& host_cpu_info() noexcept {
  static const HostCpuInfo* const kInfo = []() {
    auto* info = new HostCpuInfo();
    CPU_ZERO(&info->base_mask);
    info->has_base_mask =
        (pthread_getaffinity_np(pthread_self(), sizeof(cpu_set_t), &info->base_mask) == 0);
    const unsigned hw = std::thread::hardware_concurrency();
    info->topo.reserve(hw > 0u ? hw : 32u);
    for (int c = 0; c < CPU_SETSIZE; ++c) {
      const uint32_t uc = static_cast<uint32_t>(c);
      const bool in_mask = info->has_base_mask && CPU_ISSET(c, &info->base_mask);
      if (!in_mask && (hw == 0u || uc >= hw)) {
        continue;
      }
      uint32_t sib_group = uc;
      const bool has_sib = read_min_thread_sibling(uc, sib_group);
      if (!in_mask && !has_sib) {
        continue;
      }
      uint64_t cap = 0;
      uint64_t freq = 0;
      char path[128];
      std::snprintf(path, sizeof(path), "/sys/devices/system/cpu/cpu%u/cpu_capacity",
                    static_cast<unsigned>(uc));
      (void)read_sysfs_uint(path, cap);
      std::snprintf(path, sizeof(path), "/sys/devices/system/cpu/cpu%u/cpufreq/cpuinfo_max_freq",
                    static_cast<unsigned>(uc));
      (void)read_sysfs_uint(path, freq);
      info->topo.push_back(SysCpuEntry{uc, sib_group, cap, freq});
    }
    std::sort(info->topo.begin(), info->topo.end(),
              [](const SysCpuEntry& a, const SysCpuEntry& b) noexcept {
                if (a.cap != b.cap) return a.cap > b.cap;
                if (a.freq != b.freq) return a.freq > b.freq;
                return a.cpu < b.cpu;
              });
    return info;
  }();
  return *kInfo;
}

inline void pin_thread_to_cpu(pthread_t thr, uint32_t cpu) noexcept {
  cpu_set_t set;
  CPU_ZERO(&set);
  if (cpu < static_cast<uint32_t>(CPU_SETSIZE)) {
    CPU_SET(static_cast<int>(cpu), &set);
    (void)pthread_setaffinity_np(thr, sizeof(cpu_set_t), &set);
  }
}

struct SelfPinState {
  uint32_t depth = 0;
  cpu_set_t saved_mask{};
  bool has_saved = false;
};

inline SelfPinState& self_pin_state() noexcept {
  thread_local SelfPinState st{};
  return st;
}

inline std::vector<uint32_t> select_physical_cpus(uint32_t want, const cpu_set_t& orig_mask) noexcept {
  const std::vector<SysCpuEntry>& topo = host_cpu_info().topo;
  std::vector<uint32_t> chosen;
  if (want == 0u) return chosen;
  std::vector<uint32_t> picked_sibs;
  chosen.reserve(want);
  picked_sibs.reserve(want);
  auto contains_cpu = [&](uint32_t c) noexcept {
    return std::find(chosen.begin(), chosen.end(), c) != chosen.end();
  };
  // First pass: one logical thread per physical core (P-cores prioritized).
  for (const SysCpuEntry& cand : topo) {
    if (chosen.size() >= want) break;
    if (cand.cpu >= static_cast<uint32_t>(CPU_SETSIZE) ||
        !CPU_ISSET(static_cast<int>(cand.cpu), &orig_mask)) {
      continue;
    }
    bool seen = false;
    for (uint32_t sg : picked_sibs) {
      if (sg == cand.sib_group) {
        seen = true;
        break;
      }
    }
    if (!seen) {
      picked_sibs.push_back(cand.sib_group);
      chosen.push_back(cand.cpu);
    }
  }
  // Second pass: SMT siblings if requested threads exceed physical core count.
  if (chosen.size() < want) {
    for (const SysCpuEntry& cand : topo) {
      if (chosen.size() >= want) break;
      if (cand.cpu >= static_cast<uint32_t>(CPU_SETSIZE) ||
          !CPU_ISSET(static_cast<int>(cand.cpu), &orig_mask)) {
        continue;
      }
      if (!contains_cpu(cand.cpu)) {
        chosen.push_back(cand.cpu);
      }
    }
  }
  // Fallback pass: scan orig_mask for any CPU omitted from cached topology.
  if (chosen.size() < want) {
    for (int c = 0; c < CPU_SETSIZE; ++c) {
      if (chosen.size() >= want) break;
      if (!CPU_ISSET(c, &orig_mask)) continue;
      const uint32_t uc = static_cast<uint32_t>(c);
      if (!contains_cpu(uc)) {
        chosen.push_back(uc);
      }
    }
  }
  return chosen;
}
#endif

inline void wait_eq(const std::atomic<uint64_t>& atom, uint64_t expected) noexcept {
  constexpr uint32_t kHotSpin = 256u;
  for (uint32_t sp = 0; sp < kHotSpin; ++sp) {
    if (atom.load(std::memory_order_acquire) == expected) return;
  }
  uint32_t sp = 0u;
  while (atom.load(std::memory_order_acquire) != expected) {
    cpu_relax();
    if ((++sp & 65535u) == 0u) {
      std::this_thread::yield();
    }
  }
}

class WorkerPool {
public:
  static constexpr uint32_t kMaxThreads = 65535u;

  explicit WorkerPool(uint32_t threads) noexcept
      : num_threads_(threads < 1u ? 1u : (threads > kMaxThreads ? kMaxThreads : threads)) {
    if (num_threads_ > 1u) {
      const uint32_t n_workers = num_threads_ - 1u;
      acks_ = std::make_unique<WorkerAck[]>(n_workers);
      workers_.reserve(n_workers);
      std::vector<uint32_t> cpu_map;
      bool do_pin = false;
#ifdef __linux__
      const HostCpuInfo& hinfo = host_cpu_info();
      if (hinfo.has_base_mask) {
        cpu_map = select_physical_cpus(num_threads_, hinfo.base_mask);
        do_pin = (cpu_map.size() >= num_threads_);
      }
#endif
      for (uint32_t tid = 1u; tid < num_threads_; ++tid) {
        workers_.emplace_back([this, tid]() noexcept { worker_loop(tid); });
#ifdef __linux__
        if (do_pin) {
          pin_thread_to_cpu(workers_.back().native_handle(), cpu_map[tid]);
        }
#endif
      }
#ifdef __linux__
      if (do_pin) {
        owner_tid_ = pthread_self();
        SelfPinState& ps = self_pin_state();
        if (ps.depth == 0u) {
          CPU_ZERO(&ps.saved_mask);
          ps.has_saved = (pthread_getaffinity_np(owner_tid_, sizeof(cpu_set_t), &ps.saved_mask) == 0);
          pin_thread_to_cpu(owner_tid_, cpu_map[0]);
        }
        ++ps.depth;
        pinned_self_ = true;
      }
#else
      (void)do_pin;
#endif
    }
  }

  WorkerPool(const WorkerPool&) = delete;
  WorkerPool& operator=(const WorkerPool&) = delete;
  WorkerPool(WorkerPool&&) = delete;
  WorkerPool& operator=(WorkerPool&&) = delete;

  ~WorkerPool() noexcept {
    if (!workers_.empty()) {
      stop_.store(true, std::memory_order_release);
      const uint64_t stop_word = pack_dispatch(++dispatch_gen_, 0u);
      disp_.gen.store(stop_word, std::memory_order_seq_cst);
      disp_.gen.notify_all();
      for (auto& w : workers_) {
        if (w.joinable()) w.join();
      }
#ifdef __linux__
      if (pinned_self_ && pthread_equal(pthread_self(), owner_tid_)) {
        SelfPinState& ps = self_pin_state();
        if (ps.depth > 0u) {
          --ps.depth;
          if (ps.depth == 0u && ps.has_saved) {
            (void)pthread_setaffinity_np(owner_tid_, sizeof(cpu_set_t), &ps.saved_mask);
            ps.has_saved = false;
          }
        }
      }
#endif
    }
  }

  uint32_t threads() const noexcept { return num_threads_; }

  void dispatch(uint32_t active_t, void (*fn)(void*, uint32_t) noexcept, void* ctx) noexcept {
    if (active_t > num_threads_) active_t = num_threads_;
    if (active_t <= 1u || num_threads_ <= 1u) {
      fn(ctx, 0u);
      return;
    }
    const uint64_t next_gen_id = ++dispatch_gen_;
    const uint64_t next_word = pack_dispatch(next_gen_id, active_t);
    disp_.fn = fn;
    disp_.ctx = ctx;
    disp_.gen.store(next_word, std::memory_order_seq_cst);
    if (sleeping_cnt_.load(std::memory_order_seq_cst) != 0u) {
      disp_.gen.notify_all();
    }
    fn(ctx, 0u);
    const uint32_t join_workers = active_t - 1u;
    for (uint32_t k = 0; k < join_workers; ++k) {
      wait_eq(acks_[k].gen, next_word);
    }
  }

  template <class Fn>
  void run_slots(uint32_t active_t, Fn&& fn) noexcept {
    using FnT = std::remove_reference_t<Fn>;
    struct Trampoline {
      static void call(void* p, uint32_t tid) noexcept {
        (*static_cast<FnT*>(p))(tid);
      }
    };
    dispatch(active_t, &Trampoline::call, const_cast<void*>(static_cast<const void*>(&fn)));
  }

  template <class Fn>
  void parallel_for_dynamic(size_t total, size_t grain, Fn&& fn) noexcept {
    if (total == 0) return;
    if (num_threads_ <= 1u || total <= 1) {
      for (size_t i = 0; i < total; ++i) fn(i);
      return;
    }
    const size_t step = (grain < 1) ? 1 : grain;
    const uint32_t active = static_cast<uint32_t>(
        std::min<size_t>(num_threads_, (total + step - 1) / step));
    struct alignas(64) Cursor { std::atomic<size_t> v{0}; } cursor;
    run_slots(active, [&](uint32_t) noexcept {
      for (;;) {
        const size_t lo = cursor.v.fetch_add(step, std::memory_order_relaxed);
        if (lo >= total) break;
        const size_t hi = std::min(lo + step, total);
        for (size_t i = lo; i < hi; ++i) fn(i);
      }
    });
  }

private:
  // Upper 48 bits carry monotonic generation id; lower 16 bits carry `active_t`.
  static constexpr uint64_t pack_dispatch(uint64_t gen_id, uint32_t active_t) noexcept {
    return (gen_id << 16) | static_cast<uint64_t>(active_t & 0xFFFFu);
  }
  static constexpr uint64_t unpack_gen_id(uint64_t word) noexcept {
    return word >> 16;
  }
  static constexpr uint32_t unpack_active_t(uint64_t word) noexcept {
    return static_cast<uint32_t>(word & 0xFFFFu);
  }

  struct alignas(64) DispatchState {
    std::atomic<uint64_t> gen{0};
    void (*fn)(void*, uint32_t) noexcept = nullptr;
    void* ctx = nullptr;
  };

  struct alignas(64) WorkerAck {
    std::atomic<uint64_t> gen{0};
  };

  void worker_loop(uint32_t tid) noexcept {
    uint64_t my_gen_id = 0;
    constexpr uint32_t kHotSpinIters = 256u;
    constexpr uint32_t kRelaxSpinIters = 16384u;
    for (;;) {
      uint64_t cur_word = disp_.gen.load(std::memory_order_acquire);
      if (unpack_gen_id(cur_word) == my_gen_id) {
        for (uint32_t sp = 0; sp < kHotSpinIters; ++sp) {
          cur_word = disp_.gen.load(std::memory_order_acquire);
          if (unpack_gen_id(cur_word) != my_gen_id) break;
        }
      }
      if (unpack_gen_id(cur_word) == my_gen_id) {
        for (uint32_t sp = 0; sp < kRelaxSpinIters; ++sp) {
          cur_word = disp_.gen.load(std::memory_order_acquire);
          if (unpack_gen_id(cur_word) != my_gen_id) break;
          cpu_relax();
        }
      }
      if (unpack_gen_id(cur_word) == my_gen_id) {
        sleeping_cnt_.fetch_add(1u, std::memory_order_seq_cst);
        if (stop_.load(std::memory_order_seq_cst)) {
          sleeping_cnt_.fetch_sub(1u, std::memory_order_relaxed);
          return;
        }
        const uint64_t wait_word = disp_.gen.load(std::memory_order_seq_cst);
        if (unpack_gen_id(wait_word) == my_gen_id) {
          disp_.gen.wait(wait_word, std::memory_order_acquire);
          cur_word = disp_.gen.load(std::memory_order_acquire);
        } else {
          cur_word = wait_word;
        }
        sleeping_cnt_.fetch_sub(1u, std::memory_order_relaxed);
      }
      if (stop_.load(std::memory_order_acquire)) return;
      if (unpack_gen_id(cur_word) == my_gen_id) continue;
      my_gen_id = unpack_gen_id(cur_word);
      const uint32_t active_t = unpack_active_t(cur_word);
      if (tid < active_t) {
        disp_.fn(disp_.ctx, tid);
        acks_[tid - 1u].gen.store(cur_word, std::memory_order_release);
      }
    }
  }

  uint32_t num_threads_ = 1;
  uint64_t dispatch_gen_ = 0;
  alignas(64) DispatchState disp_{};
  alignas(64) std::atomic<uint32_t> sleeping_cnt_{0};
  alignas(64) std::atomic<bool> stop_{false};
  std::unique_ptr<WorkerAck[]> acks_;
  std::vector<std::thread> workers_;
#ifdef __linux__
  pthread_t owner_tid_{};
  bool pinned_self_ = false;
#endif
};

}  // namespace neo_sim
#endif
"#;
