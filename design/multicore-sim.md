# Multicore CPU Parallelization for `neo-sim`

`neo-sim` extends its single-threaded C++20 hardware simulation backend (`design/fast-sim.md`) with a unified CPU multicore architecture enabled via `--sim-threads <N>` (CLI) or `SimOptions::threads` (Rust API). When `threads <= 1` (the default), emitted headers are byte-for-byte identical to the single-threaded backend with zero `<thread>`, `<atomic>`, or runtime overhead. When `threads > 1`, `neo-sim` shares a persistent C++20 worker pool across four orthogonal parallelization axes: time-parallel open-loop batching, multi-clock independent domain execution, `<ClassName>Swarm` multi-instance concurrency, and RepCut-style single-barrier/cycle intra-cycle partitioning.

---

## 1. Architecture Overview

| Axis | Target Workload | Mechanism | Barrier / Sync Model |
| :--- | :--- | :--- | :--- |
| **1. Time-parallel batching** | `OpenLoopVectorized` pipelines (ungated, `InvalidGuard`, or gated/stallable) | Splits the main vectorized window across `WorkerPool::parallel_for_dynamic` chunks | 1 dispatch per `step_batch*` call |
| **2. Multi-clock independent domains** | `clocks >= 2` with provably disjoint state, memories, resets, and combinational cones | Domain-aligned fields, `step_domains_parallel(...)`, `step_batch_domains_soa(...)` | 1 dispatch across clock domains per batch/invocation |
| **3. Multi-instance `<Class>Swarm`** | Sweeps, fuzzing, regression suites, multi-core test runs | Emits `<ClassName>Swarm` owning `N` padded simulator slots and one shared pool | Lock-free dynamic work stealing across instances |
| **4. RepCut intra-cycle partitioning** | Large single-clock stateful / coupled designs (`StandardLoop` / `ClosedLoopSuperStep`) | Partitioned state + replicated combinational cones + double-buffered `BoundaryBank` | 1 fork-join barrier per clock cycle |

### Single-Thread Zero-Overhead Invariant (`threads <= 1`)

- No `<thread>`, `<atomic>`, `<memory>`, `neo_sim::WorkerPool`, or `<ClassName>Swarm` types are emitted.
- Single-threaded single-cycle `step_<clk>()`, `run_<clk>(io, n)`, and `step_batch_<clk>_soa(...)` loops, state layout, and `eval_state_comb()` caches remain unchanged.

---

## 2. Shared C++20 Runtime: `neo_sim::WorkerPool`

Located in [`crates/neo-sim/src/mt.rs`](../crates/neo-sim/src/mt.rs) and emitted once under `#ifndef NEO_SIM_MT_RUNTIME_DEFINED`:

- **Single-cache-line broadcast (`DispatchState`) & isolated acks (`WorkerAck`)**: Stored via `std::unique_ptr<WorkerAck[]>` (`alignas(64)` per worker slot `acks_[tid - 1]`) alongside `alignas(64) DispatchState disp_` (`gen`, `fn`, `ctx`, `active_t`). The coordinator writes work metadata and publishes `disp_.gen` once (`seq_cst`) instead of touching `N - 1` separate wakeup cache lines.
- **Zero-allocation dispatch (`dispatch`)**: Takes a raw function pointer `void (*fn)(void*, uint32_t) noexcept` and opaque `void* ctx`, with a zero-overhead typed wrapper `run_slots(active_t, Fn&&)`. Only workers with `tid < active_t` execute work; thread `0` always executes on the calling thread, and the join loop spins `256` hot iterations before `cpu_relax()` with periodic `std::this_thread::yield()` every `65536` waits to avoid livelock when oversubscribed.
- **Dekker wakeup protocol (`seq_cst` handshake + tiered spin/futex)**:
  1. Main thread stores `disp_.fn`, `disp_.ctx`, `disp_.active_t`, publishes `disp_.gen.store(next_gen, std::memory_order_seq_cst)`, and calls `disp_.gen.notify_all()` only when `sleeping_cnt_.load(std::memory_order_seq_cst) != 0u`.
  2. Idle workers check `disp_.gen` across `kHotSpinIters = 256` tight loads, then `kRelaxSpinIters = 16384` `cpu_relax()` iterations (`__builtin_ia32_pause` on x86_64, `yield` on aarch64), before incrementing `sleeping_cnt_` (`seq_cst`), re-checking `stop_` and `disp_.gen` (`seq_cst`), and sleeping via C++20 `disp_.gen.wait(my_gen, acquire)`.
- **Linux physical P-core pinning with cached host topology (`host_cpu_info`)**: On Linux, a process-wide lazy singleton (`host_cpu_info()`) captures the process's initial `pthread_getaffinity_np` mask once and scans `/sys/devices/system/cpu/cpu*/{topology/thread_siblings_list,cpu_capacity,cpufreq/cpuinfo_max_freq}` once per process. `select_physical_cpus()` ranks distinct physical cores (`cap` desc, `freq` desc, `cpu` asc) so threads map to separate P-cores before SMT siblings. Workers `tid = 1..num_threads_-1` are spawned first and moved via `pthread_setaffinity_np(workers_.back().native_handle(), ...)` before refcounted thread-local pinning (`SelfPinState`) pins and cleanly restores thread `0`.
- **Lazy pool creation & runtime thread scaling (`ensure_pool`)**: `<ClassName>` owns `uint32_t mt_threads_ = kDefaultThreads;` and constructs `mt_pool_` lazily in `ensure_pool()`. Partitioned non-open-loop designs cap `WorkerPool` construction at `std::min(mt_threads_, K)` so oversized thread requests do not allocate idle workers. Calling `sim.set_threads(t)` updates `mt_threads_` and resets `mt_pool_`, and `<ClassName>Swarm` slots (`Slot()` calls `sim.set_threads(1u)`) never spawn nested pools.

---

## 3. Axis 1: Time-Parallel `OpenLoopVectorized` Batching

In [`crates/neo-sim/src/emit.rs`](../crates/neo-sim/src/emit.rs), open-loop feed-forward pipelines with `BatchStrategy::OpenLoopVectorized` have Phase 2 chunks (`warm_len..n`) that depend only on `(in[i - depth], ..., in[i])`:

- **Small-`n` serial fast path**: Below a tuned batch threshold, `step_batch*` stays on thread 0 to avoid wakeup latency on short bursts.
- **Parallel Phase 2 (`n` large)**: Chunks of iterations are dispatched dynamically via `WorkerPool::parallel_for_dynamic`, preserving identical SIMD inner loops per chunk:
  - Ungated pipelines: direct stateless vectorized chunk evaluation into disjoint `out[chunk_lo..chunk_hi]`.
  - `InvalidGuard` (`Option` / `Union`) pipelines: chunk-local short-circuiting of invalid lanes (`_mm256_movemask_epi8` / scalar fast skip) remains intact per worker.
  - Gated/stallable pipelines: gated islands require compacting enabled cycles per worker chunk and tracking exact prefix state; multi-clock open-loop methods expose `step_batch_<clk>_domain_soa_impl(..., bool _allow_mt)` so `step_batch_domains_soa` can disable nested inner parallelism while keeping single-clock `step_batch_<clk>_domain_soa` multithreaded.

---

## 4. Axis 2: Multi-Clock Independent Domain Parallelism

[`analyze_clock_independence`](../crates/neo-sim/src/mt.rs) proves statically when a multi-clock design (`flat.clocks.len() >= 2`) has zero cross-domain coupling:

1. Zero clocked assertions (`flat.assertions.is_empty()`), preventing unsynchronized failure captures across threads.
2. Zero `cascaded_async_reset_stmts`.
3. Every memory is single-clock (`!ram.is_dual_clock() && ram.clock == ram.read_clock`) and used exclusively by its owning clock domain (no dual-clock RAMs or cross-domain combinational readers).
4. Each clock domain reads only its own registers, memories, `PipelineIsland` rings, reset pin, and data inputs (never foreign domains' registers, reset signals, or outputs).
5. Top-level output ports are partitioned by backward combinational cone (`writers`) into `domain_output_ports[d]`, keeping `all_outputs_exclusive` and `all_inputs_exclusive` flags exact.

When `all_independent == true` and `threads > 1`:
- Per-domain ports (`domain_input_ports`, `domain_output_ports`), memories (`ram_{i}`), and stateful register blocks are `alignas(64)` separated in `<ClassName>`.
- `eval_domain_comb_<clk>()` and `step_domain_<clk>()` evaluate only domain `<clk>`.
- `step_domains_parallel(n_clk0, n_clk1, ...)` executes each domain's cycle count concurrently across worker threads (followed by `eval_comb()` if `!all_outputs_exclusive`).
- When `all_inputs_exclusive && all_outputs_exclusive` and all domains support domain-isolated SoA batching (across `OpenLoopVectorized`, `ClosedLoopSuperStep`, and `StandardLoop`), `step_batch_domains_soa(...)` steps all domains' SoA arrays concurrently in one `parallel_for_dynamic` call.
- Designs with `Synchronize` CDC primitives or dual-clock memories cleanly report `independent_clock_domains == false` and omit cross-domain parallel entry points.

---

## 5. Axis 3: Multi-Instance `<ClassName>Swarm`

[`emit_cpu_swarm_class`](../crates/neo-sim/src/mt.rs) emits `class <ClassName>Swarm` whenever `threads > 1`:

- Each instance lives in `struct alignas(64) Slot { <ClassName> sim; Slot() noexcept { sim.set_threads(1u); } };` allocated in a cache-line-aligned array `std::unique_ptr<Slot[]> slots_`.
- One shared `neo_sim::WorkerPool pool_(threads)` distributes work dynamically via `parallel_for_dynamic(n_, grain, ...)`:
  - `for_each_parallel(Fn&& fn, size_t grain = 1)`: initializes inputs, custom stimulus, or reductions across all `N` instances.
  - For single-clock tops:
    - `reset_all(uint64_t cycles = 1, size_t grain = 1)`
    - `step_all(uint64_t cycles, size_t grain = 1)`
    - `run_all(IoFactory&& make_io, uint64_t max_cycles, uint64_t* out_cycles = nullptr, size_t grain = 1)` when `fused_run_eligible()` holds (`std::move`/functor per instance index).

---

## 6. Axis 4: RepCut Intra-Cycle Partitioning (1 Barrier / Cycle)

When a large single-clock design (`StandardLoop` or `ClosedLoopSuperStep`) has tightly coupled registers, synchronous/asynchronous RAMs, or `PipelineIsland`s, [`crates/neo-sim/src/partition.rs`](../crates/neo-sim/src/partition.rs) and [`emit_partitioned_clock_methods`](../crates/neo-sim/src/emit.rs) parallelize each clock edge across `K` partitions with **only one fork-join barrier per cycle**.

### Partitioning Pipeline (`partition.rs`)

1. **`CombGraph` & Backward Cones**: Computes cost weights (`width_factor` + op counts) and `BitSet` backward combinational dependency cones over `analyzed.comb_topo` (excluding nodes owned inside `PipelineIsland` internals).
2. **Atomic `StateUnit` Construction**: Splits coarse multi-register sequential statements above `split_thresh = max(0.25 * total_seq_cost / threads, 12.0)` per target register via `analysis::filter_stmts_for_regs`. Uses Union-Find to merge:
   - Statements/items writing overlapping register targets (one partition owns each register).
   - Asynchronous RAMs (`!ram.synchronous`) with every sequential consumer / writer in that RAM's read cone (sync RAMs have registered `q` outputs and do not force merging).
3. **Coarsening, Packing, and Local Refinement**:
   - **Phase A0 (`O(U)` Hierarchy-Aware Coarsening)**: `build_hierarchy_info` walks `flat.hierarchy` (`FlatScope`) and maps each `StateUnit` to the deepest common scope containing its written registers. Above `(k * 8).max(32)` clusters, bottom-up passes from `max_depth` down to `depth = 1` greedily merge sibling clusters within the same RTL module instance up to `hier_cap = 0.92 * total_unique_work / k`, collapsing intra-tile logic cleanly before global matching.
   - **Phase A1 (Batched / Fine-Grained Agglomerative Coarsening)**: When `clusters.len() > (k * 4).max(160)`, performs `O(n_c)` batched heavy-edge matching (indexing `writes_regs`, `reg_reads`, and low-degree combinational nodes) up to `cap = 0.55 * total_unique_work / k`, then finishes with exact greedy pairwise merges down to `<= 4 * k`.
   - **Phase B (Balanced K-way Greedy Packing)**: Assigns heaviest clusters first to minimize makespan `seq_cost + comb_cost(union_cone)` including replicated combinational cost (`union_cost_delta`).
   - **Phase C (Local Move Refinement)**: Up to 8 passes moving individual clusters off the bottleneck partition when total makespan strictly improves (examining the top-64 heaviest clusters on the bottleneck when `clusters.len() > 256` and the bottleneck exceeds 64 clusters).
4. **Phase D (Ownership & Boundary Classification)**: Any state owned by partition `k` and read by `j != k` is classified into `boundary_regs`, `boundary_sync_rams`, or `boundary_islands`.
5. **Phase E (Profitability Gate)**: Searches candidate `K` in `[max_k, max_k/2, ..., 2]` (or `[max_k]` when `SimOptions::force_partition` is true) and keeps the candidate with the highest `predicted_speedup`. Unless `force_partition` is enabled, declines partitioning when:
   - `predicted_speedup < 1.15`, where `predicted_speedup = total_unique_work / (max_partition_work + 20000 + 1.4 * boundary_bytes)` (see [Gate calibration](#gate-calibration)), or
   - `comb_replication_ratio > 2.2` (`sum(part.comb_cost) / total_unique_comb_cost`).
6. **Phase F (Output Classification)**: Top-level output ports whose backward cone reads zero `PortInput`s and references state from only a single partition `k` (and writes no non-owned `PortOutput`s) become parallel `owned_outputs` on `PartOut_{k}`; all remaining outputs run post-barrier on the main thread.

#### Gate calibration

Balanced work alone does not predict wall-clock speedup. `BoomSoc` divides its work `2.69x` at `K=4` but runs at `0.74x`, because every cycle also pays for the barrier, for single-thread optimizations that do not apply across partitions, and for moving boundary state between cores. The gate charges a fixed `20000` work units per cycle (about `1 us`) plus `1.4` units per boundary register byte. The byte term also stops it from splitting inside a tile just because more threads are available: `QuadBoomChip` is faster at `K=4` than at `K=8`.

| Design | `K` | `total / max_p` | Boundary | Predicted | Measured | Gate |
| :--- | :---: | :---: | :---: | :---: | :---: | :--- |
| `BoomSoc` | `2` | `1.87x` | `3055 B` | `0.74x` | `0.71x` | declined |
| `BoomSoc` | `4` | `2.69x` | `4203 B` | `0.81x` | `0.74x` | declined |
| `DualBoomChip` | `2` | `1.98x` | `692 B` | `1.17x` | `1.44x` | accepted |
| `DualBoomChip` | `4` | `3.74x` | `9449 B` | `1.21x` | `1.59x` | accepted |
| `TripleBoomChip` | `2` | `1.54x` | `12045 B` | `0.94x` | `1.00x` | declined |
| `TripleBoomChip` | `3` | `2.94x` | `2688 B` | `1.65x` | `1.81x` | accepted |
| `TripleBoomChip` | `4` | `3.01x` | `7331 B` | `1.49x` | `1.83x` | accepted |
| `TripleBoomChip` | `8` | `5.61x` | `14811 B` | `1.58x` | `1.84x` | accepted |
| `QuadBoomChip` | `2` | `1.98x` | `1377 B` | `1.45x` | `1.52x` | accepted |
| `QuadBoomChip` | `4` | `3.88x` | `4044 B` | `2.11x` | `2.42x` | accepted |
| `QuadBoomChip` | `8` | `6.69x` | `22852 B` | `1.71x` | `1.93x` | accepted, but `K=4` wins |

Measured on the i9-13900 host described in [Benchmarks](#9-benchmarks), relative to the `T=1` simulator. `DualBoomChip` and `TripleBoomChip` are `QuadBoomChip` with two and one tiles removed. `TripleBoomChip` was not used to choose the constants. They are fitted to one host, so a machine with slower core-to-core communication may need a higher cost.

### Double-Buffered C++ Execution & Per-Partition Outlining (`emit.rs`)

```text
  step_<clk>() / run_<clk>(io, n):  (hoists `_pool` + `_active` before loop in `run_<clk>`)
    +-- [Parallel Dispatch: step_<clk>_parallel_dispatch_pool(_pool, _active)] -----------------+
    | Worker _tid handles partitions _p = _tid, _tid + _active, ... (`step_part_{p}`) :          |
    |   1. Eval part[p].base_pre_nodes (reading private state + boundary_[_cur])                 |
    |   2. Evaluate partition's folded assertions -> record min assert_idx in part_{p}_          |
    |   3. Pre-copy conditional boundary regs & gated sync-RAM q (_cur -> _nxt)                  |
    |   4. Snapshot cross-group shadows; execute gated groups (`step_part_{p}_gated_{g_idx}`)    |
    |   5. Unconditionally copy gated boundary_[_nxt].p{p}.pipe_out_{id} after gated groups      |
    |   6. Run remaining base memories, islands, private_shadows, base seq_stmts, island commits |
    |   7. Compute part[p].owned_outputs into part_out_{p}_ (reading _nxt + private state)       |
    +------------------------------------------ BARRIER -----------------------------------------+
    +-- [Main Thread Serial Post-Barrier] -------------------------------------------------------+
    | 1. Check min failing assert_idx across partitions -> fprintf + std::exit on fail           |
    | 2. parity_ = _nxt                                                                          |
    | 3. eval_post_barrier_outputs(): copy part_out_{p}_ -> outputs + eval post-barrier cone     |
    +--------------------------------------------------------------------------------------------+
```

- **Per-partition gated-domain outlining (`plan_steady_for_subset` & `step_part_{k}_gated_{g_idx}`)**: Each partition builds a `DomainSteadyPlan` restricted to its `PartitionSubset` (using `private_regs ∪ boundary_regs` for WAW safety and `private_regs` alone for internal WAR shadows, since `boundary_regs` already read `_cur` and write `_nxt`). Outlined helpers (`step_part_{k}_gated_{g_idx}(uint32_t _cur, uint32_t _nxt, ...)`) keep large control-gated blocks (such as LSU queues and functional-unit commit paths) cold out-of-line for instruction-cache efficiency while keeping `root_en` constant-folded to `1` and base pre-written wire definitions aligned with planning.
- **Hoisted loop dispatch**: `run_<clk>(io, n)` hoists `_active` and `WorkerPool* const _pool` outside the cycle loop and invokes `step_<clk>_parallel_dispatch_pool(_pool, _active)` directly on each steady step.

### Key Soundness Invariants

- **Conditional vs unconditional boundary registers**: Every `boundary_reg` without guaranteed full-width coverage across every control path (`!boundary_reg_uncond[r]`) is pre-copied `boundary_[_nxt].p{k}.r_{name} = boundary_[_cur].p{k}.r_{name}` before `seq_stmts` executes.
- **Synchronous RAM enables & gated islands**: Sync RAMs with `enable` / `read_enable` pre-copy `ram_q_{i}` from `_cur` to `_nxt` before `emit_memory_edge_for_clock`. Boundary `PipelineIsland`s copy `pipe_ring_{id}[pipe_head_{id}]` to `boundary_[_nxt].p{k}.pipe_out_{id}` unconditionally outside any `if (_pipe_en)` enable guard.
- **Unshadowed private wire expansion**: Inside `step_part_{k}`, `wire_defs` treats only unshadowed `private_regs` as hazard-prone (`boundary_regs` read `_cur` and write `_nxt`, so re-expanding wires reading boundary regs is always safe).
- **Deterministic assertion ordering & capture fallback**: Each partition runs `plan_folded_assertions_subset` over its own disjoint assertion subset (`first_global_idx`), recording failures into `part_{k}_.{assert_fail, assert_idx}` without calling `std::exit` inside workers. After the barrier, the smallest global failing index wins. When `neo_capture_assertions` is set at runtime, `step_<clk>()` and `run_<clk>()` branch to `step_<clk>_serial()` so pre-failure state matches single-threaded `neo_capture_assertions` behavior cycle-for-cycle.
- **Runtime thread scaling & resets**: `step_<clk>_parallel_dispatch()` loops `_p` by stride `_active = min(mt_threads_, K)`, so calling `sim.set_threads(1)` or `sim.set_threads(2)` on a `K=4` binary works cleanly. `step_<clk>_reset()`, `apply_async_reset_<clk>()`, `eval_comb()`, and `init_pipe_{id}()` run in `PartitionEmitMode::Serial` against `boundary_[parity_]`, allowing arbitrary interleaving of sync/async resets and parallel steady steps.
- **`ClosedLoopSuperStep` exclusion & `run_<clk>` fusion**: When partitioned, `step_batch*` forces scalar stepping (avoiding superstep conflict with partitioned state), while `fused_run_eligible()` stays enabled whenever outputs depend solely on state so `<Class>::run_<clk>(io, n)` works directly on large partitioned SoCs like `BoomCached` and `BoomSoc`.

---

## 7. CLI & API Reference

- **CLI (`neo build`)**:
  - `--sim-threads <N>` (default `1`): sets `SimOptions::threads`. Values `< 1` fail cleanly; `--sim-threads > 1` is only supported with `--format sim` and rejected when combined with `--sim-trace` or other output formats.
- **Rust (`crates/neo-sim`)**:
  - `SimOptions { threads: usize, force_partition: bool, .. }`: `force_partition` bypasses the Phase E speedup/replication gate (useful for small test harnesses).
  - `SimReport`: includes `threads`, `independent_clock_domains`, and `intra_cycle_partitions: Vec<(String, PartitionReport)>` where `PartitionReport` reports `requested_threads`, `num_partitions`, `applied`, `skip_reason`, `total_unique_work`, `max_partition_work`, `predicted_speedup`, `comb_replication_ratio`, `boundary_regs`, `boundary_bytes`, `boundary_sync_rams`, `boundary_islands`, `parallel_outputs`, and `post_barrier_outputs`.
- **Generated C++20 API (`threads > 1`)**:
  - `<Class>::kDefaultThreads` (`static constexpr uint32_t`)
  - `<Class>::set_threads(uint32_t)` / `<Class>::threads()`
  - `step_domains_parallel(...)` / `step_batch_<clk>_domain_soa(...)` / `step_batch_domains_soa(...)` (when `independent_clock_domains == true`)
  - `class <Class>Swarm` with `for_each_parallel`, `reset_all`, `step_all`, and `run_all`

---

## 8. Limitations & Performance Guidance

- **Thread-wakeup & spawn amortization (`OpenLoopVectorized` and `Multi-Clock`)**: Short batches (`n <= 4096`) where pool creation/wakeup dominates a few microseconds of compute run slower multi-threaded (`0.07x-0.24x`), crossing over around `n ~ 64k` (`1.21x-1.29x` on 2-clock `OpenLoop` / `StandardLoop`) and scaling up to `3.10x` (`4-clk OpenLoop`) and `4.61x` (`WidePipe16`) at `n = 1M`. Reusing one simulator instance across repeated `step_batch*` calls keeps the pinned `WorkerPool` warm and avoids repeated thread creation overhead.
- **RepCut intra-cycle scaling vs single-core latency**: RepCut requires one full cross-core thread barrier **every clock cycle** (`~350-500 ns` on x86_64 cache-coherency fabrics).
  - For single-core / fine-grained designs where `neo-sim` already executes a cycle in `~0.15-1.5 us` (`4CoreCluster` at `6.62 MHz`, `BoomCached` at `746.4 kcyc/s`, `BoomSoc` at `647.7 kcyc/s`), per-cycle barrier latency and partitioning state duplication (`K=2@1T` is `0.67x` on `BoomSoc`) make RepCut slower than one thread (`0.36x-0.90x`). The automatic gate therefore leaves these designs single-threaded, and the RepCut rows for them below use `force_partition`. Instead, `<Class>Swarm` scales independent instances cleanly (`5.17x-5.79x` at `T=8`).
  - Once per-cycle compute significantly exceeds barrier latency (`QuadBoomChip` integrating four coupled `BoomSoc` tiles at `140.6 kcyc/s`, ~`7.1 us/cycle` single-thread), hierarchy-aware Phase A0 coarsening isolates the four tiles cleanly (`comb_rep = 1.01x-1.03x`, only `121-248` boundary registers, `0` boundary sync RAMs, `K=4@1T` single-thread partitioning overhead only `0.92x`), and RepCut delivers **`1.64x` at `T=2`** and **`2.63x` wall speedup at `T=4`** (`370.1 kcyc/s`, `1.48 M tile-cyc/s` vs `0.56 M tile-cyc/s` at `T=1`) running identically cycle-for-cycle.
- **Swarm & OpenLoop compatibility**: Multi-instance `<Class>Swarm` (`T=4` or `T=8`), time-parallel `OpenLoopVectorized` (`n >= 64k`), and hierarchical multi-tile SoCs (`QuadBoomChip` under RepCut) provide complementary multicore speedups depending on whether workload parallelism is across instances, feed-forward time, or intra-cycle hardware blocks.

---

## 9. Benchmarks

Measured via `cargo run --release -p neo-sim --example bench_multicore` (`crates/neo-sim/examples/bench_multicore.rs`).
- **Host CPU**: 13th Gen Intel Core i9-13900 (32 hardware threads: 8 hyperthreaded P-cores `0-15`, 16 E-cores `16-31`)
- **Compiler**: `clang++-22` (`Ubuntu clang version 22.1.8`, `-std=c++20 -O3 -march=native -DNDEBUG -pthread`)
- **Methodology**: 1 warmup + 5 alternating trials (median reported); every multicore configuration (`T=1`, `K=2@1T`, `T=2`, `K=4@1T`, `T=4`, `T=8`) verified bit-for-bit against single-threaded `T=1` execution (and 1-thread Verilator on `4CoreCluster`). `QuadBoomChip` composes 4 `BoomSoc` tiles with a 4-to-1 AXI4 arbiter (`Axi4Arb4`) and registered 4-bit commit ring (`ext_irq`) via an in-memory `OverlaySourceProvider` with zero edits to `../boom-neo`.

### Axis 1: OpenLoopVectorized Time-Parallel Batching (`N = 1,048,576`)

| Benchmark | `T=1` | `T=2` | `T=4` | `T=8` |
| :--- | :---: | :---: | :---: | :---: |
| `DeepPipe16` (32b, 16-stage) | `196.6 MHz` | `387.8 MHz` (`1.97x`) | `721.8 MHz` (`3.67x`) | `765.8 MHz` (`3.90x`) |
| `WidePipe16` (256b, 16-stage) | `18.4 MHz` | `44.0 MHz` (`2.39x`) | `84.9 MHz` (`4.61x`) | `82.7 MHz` (`4.49x`) |
| `GatedPipe16` (75% active) | `483.3 MHz` | `608.9 MHz` (`1.26x`) | `1137.7 MHz` (`2.35x`) | `1034.1 MHz` (`2.14x`) |

### Axis 2: Multi-Clock Independent Domains (`step_batch_domains_soa`)

| Benchmark | `n` | `T=1` | Multi-thread (`T = #clocks`) | Speedup |
| :--- | :---: | :---: | :---: | :---: |
| `DualOpenBench` (2-clk `OpenLoop`) | `4,096` | `986.3 Mdom-cyc/s` | `163.7 Mdom-cyc/s` (`T=2`) | `0.17x` |
| `DualOpenBench` (2-clk `OpenLoop`) | `65,536` | `1000.9 Mdom-cyc/s` | `1215.4 Mdom-cyc/s` (`T=2`) | `1.21x` |
| `DualOpenBench` (2-clk `OpenLoop`) | `1,048,576` | `896.3 Mdom-cyc/s` | `1576.6 Mdom-cyc/s` (`T=2`) | `1.76x` |
| `QuadOpenBench` (4-clk `OpenLoop`) | `4,096` | `939.0 Mdom-cyc/s` | `65.3 Mdom-cyc/s` (`T=4`) | `0.07x` |
| `QuadOpenBench` (4-clk `OpenLoop`) | `65,536` | `844.8 Mdom-cyc/s` | `633.1 Mdom-cyc/s` (`T=4`) | `0.75x` |
| `QuadOpenBench` (4-clk `OpenLoop`) | `1,048,576` | `837.8 Mdom-cyc/s` | `2598.0 Mdom-cyc/s` (`T=4`) | `3.10x` |
| `DualStdBench` (2-clk `StandardLoop`) | `4,096` | `770.9 Mdom-cyc/s` | `185.7 Mdom-cyc/s` (`T=2`) | `0.24x` |
| `DualStdBench` (2-clk `StandardLoop`) | `65,536` | `774.3 Mdom-cyc/s` | `997.9 Mdom-cyc/s` (`T=2`) | `1.29x` |
| `DualStdBench` (2-clk `StandardLoop`) | `1,048,576` | `683.9 Mdom-cyc/s` | `1261.1 Mdom-cyc/s` (`T=2`) | `1.84x` |

### Axis 3: Multi-Instance `<Class>Swarm`

| Benchmark | `T=1` | `T=2` | `T=4` | `T=8` |
| :--- | :---: | :---: | :---: | :---: |
| `ProcSwarm` (`N=512`, `2,000 cyc`) | `52.45 Minst-cyc/s` | `99.88 Minst-cyc/s` (`1.90x`) | `188.45 Minst-cyc/s` (`3.59x`) | `303.57 Minst-cyc/s` (`5.79x`) |
| `BoomCachedSwarm` (`N=16`, `98,734 cyc`) | `0.44 Minst-cyc/s` | `0.83 Minst-cyc/s` (`1.87x`) | `1.56 Minst-cyc/s` (`3.53x`) | `2.29 Minst-cyc/s` (`5.17x`) |

### Axis 4: RepCut Intra-Cycle Partitioning (Partition Metrics & Throughput)

| Design | `K` | Work (`max_p`) | `total / max_p` | Comb Rep | Boundary State | `par / post` Out |
| :--- | :---: | :---: | :---: | :---: | :---: | :---: |
| `4CoreCluster` (`force K=2`) | `2` | `1824` (`912`) | `2.00x` | `1.00x` | `20` regs (`160 B`), `4` sram | `0 / 1` |
| `4CoreCluster` (`force K=4`) | `4` | `1824` (`456`) | `4.00x` | `1.00x` | `20` regs (`160 B`), `4` sram | `0 / 1` |
| `BoomCached` (`force K=2`) | `2` | `27510` (`14739`) | `1.87x` | `1.04x` | `106` regs (`3224 B`), `0` sram | `13 / 12` |
| `BoomCached` (`force K=4`) | `4` | `27510` (`13175`) | `2.09x` | `2.23x` | `158` regs (`6276 B`), `24` sram | `10 / 15` |
| `BoomSoc` (`force K=2`) | `2` | `29777` (`15921`) | `1.87x` | `1.03x` | `110` regs (`3055 B`), `0` sram | `30 / 18` |
| `BoomSoc` (`force K=4`) | `4` | `29777` (`11065`) | `2.69x` | `1.69x` | `181` regs (`4203 B`), `0` sram | `29 / 19` |
| `QuadBoomChip` (auto, `14.90s` codegen) | `2` | `119166` (`60147`) | `1.98x` | `1.01x` | `121` regs (`1377 B`), `0` sram | `24 / 18` |
| `QuadBoomChip` (auto, `14.44s` codegen) | `4` | `119166` (`30737`) | `3.88x` | `1.03x` | `248` regs (`4044 B`), `0` sram | `24 / 18` |

| Benchmark | Workload / Cycles | `T=1` (`neo-sim`) | `K=2@1T` | `T=2` (`neo-sim`) | `K=4@1T` | `T=4` (`neo-sim`) |
| :--- | :--- | :---: | :---: | :---: | :---: | :---: |
| `4CoreCluster` | `200,000 cyc` (Verilator `1T`: `972.7 kcyc/s`) | `6617.1 kcyc/s` | `6245.0 kcyc/s` (`0.94x`) | `2469.0 kcyc/s` (`0.37x`) | `6061.1 kcyc/s` (`0.92x`) | `2412.2 kcyc/s` (`0.36x`, `2.48x` vs V) |
| `BoomCached` | `cache_branch_short` (`98,734 cyc`, `52,216 ret`) | `746.4 kcyc/s` | `N/A` | `489.2 kcyc/s` (`0.66x`) | `N/A` | `454.1 kcyc/s` (`0.61x`) |
| `BoomSoc` | `cache_branch_short` (`167,736 cyc`, `52,221 ret`) | `647.7 kcyc/s` | `435.3 kcyc/s` (`0.67x`) | `508.0 kcyc/s` (`0.78x`) | `353.6 kcyc/s` (`0.55x`) | `584.6 kcyc/s` (`0.90x`) |
| `QuadBoomChip` | `4x cache_branch_short` (`wall=183,851 cyc`, `208,884 ret`; tile cyc `183,779/183,803/183,827/183,851`) | `140.6 kcyc/s` (`0.56 M tile-cyc/s`) | `129.3 kcyc/s` (`0.92x`) | `230.1 kcyc/s` (`1.64x`) | `128.9 kcyc/s` (`0.92x`) | `370.1 kcyc/s` (`2.63x`, `1.48 M tile-cyc/s`) |
