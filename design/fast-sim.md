# Neo-Native Fast Simulator (`neo-sim`)

**Status:** Implemented and differentially tested against Verilator 5.032 (worktree `feat/fast-sim`).
**Date:** 2026-12-14

This design specifies `neo-sim`, a compiled C++20 hardware simulator backend for Neo that uses Neo's compile-time clock domains and structurally verified `SingleCycle` and `Dynamic` pipeline regions to generate faster simulation code than Verilator.

## 1. Motivation

Verilator compiles SystemVerilog into a fast 2-state C++ simulator, but because it operates on general SystemVerilog, it must preserve semantics that Neo has already statically eliminated:

1. **Convergence & trigger loops.** Verilator emits `ico`/`act`/`nba` convergence loops, edge-change detection, and half-cycle evaluation (`clk=0; eval(); clk=1; eval();`).
2. **Per-cycle pipeline register materialization.** Every pipeline stage register must be read from and written back to the model struct (`vlSelf`) every cycle, preventing cross-stage LLVM optimization, inflating memory traffic, and blocking time-parallel SIMD.
3. **L1 I-cache pressure.** Large designs compile into straight-line functions executed once per cycle.
4. **Per-block reset checks.** Every resettable `always_ff` checks `if (rst)` on every cycle.
5. **Per-cycle multi-thread barriers.** Without compile-time clock-domain isolation, multi-threaded simulation requires synchronization barriers every cycle.

Neo's frontend (`neo-check`) and IR verifier (`neo-ir`) enforce:
- Strictly 2-state logic, latch-free combinational blocks, bit-accurate combinational acyclicity, and single-assignment.
- Compile-time `Clock` domains with zero combinational or direct sequential crossings between independent domains.
- Explicit clock-bound resets separated from unreset datapath registers.
- `SingleCycle(trigger, offset, clock)` timing annotations on pipeline stages.

## 2. Preserving Timing Metadata in `neo-ir`

`neo-elab` preserves concrete timing metadata alongside the monomorphized IR without duplicating specialized modules:

- **`IrDesign.module_timing: BTreeMap<ModuleId, IrModuleTiming>`** (backward-compatible optional serde field):
  - `signal_timings: BTreeMap<SignalId, IrTiming>` (`Constant`, `SingleCycle { trigger, offset, clock }`, `Dynamic { clock }`).
  - `instance_bindings: BTreeMap<String, Vec<IrTimingBinding>>`: maps each child module's local trigger IDs to caller-side timings (preserving offset shifts like `Stage(t + 1)` and `Dynamic` instantiations like `Pipe(Dynamic(clk))`).
  - `clocks: Vec<IrClockMeta>`: clock port names and bound reset metadata (`Sync`/`Async`, polarity).

**Important:** `IrTiming` is metadata carried from elaboration — `neo-ir::verify_design` does not re-check it. Fusion soundness does **not** trust `IrTiming` blindly: `neo-sim::analysis` uses `IrTiming` only to group candidate stages, then independently re-verifies every stage-by-stage structural precondition directly on the flattened IR (unconditional full-width writes, previous-stage-only reads, zero external consumers of internal stages, and consistent reset policies).

All existing backends (`neo-sv`, `neo-firrtl`, `neo-dyno`) ignore `module_timing` and produce identical output.

## 3. Simulation Compilation Pipeline (`crates/neo-sim`)

```text
IrDesign (hierarchical, with optional IrModuleTiming)
  │
  ▼  1. flatten.rs
FlatDesign (inlined @top module, global FlatSigIds, global root ClockIds,
            resolved FlatTiming per signal, unified comb/seq graphs)
  │
  ▼  2. analysis.rs
AnalyzedDesign
  ├─ Bit-accurate combinational topological sort (CombNode[])
  ├─ Per-clock register classification:
  │    - Pure feed-forward SingleCycle and Dynamic candidates (unconditionally written across
  │      [0..width), single Posedge seq block, no mixed reset)
  │    - Stateful registers (including feedback and conditional holds)
  ├─ PipelineIsland[] (structurally verified maximal feed-forward sub-runs of
  │                    depth L >= 2; split at external taps, mid-stage inputs,
  │                    skip edges, feedback edges, or reset-policy boundaries)
  ├─ Optional InvalidGuard (conservative partial-constant abstract interpretation
  │                         proving payload-less union tags force constant outputs)
  └─ BatchStrategy selection (OpenLoopVectorized, ClosedLoopSuperStep { k_min },
                              or StandardLoop)
  │
  ▼  3. emit.rs
Self-contained C++20 header (<Top>.sim.hpp)
```

## 4. Core Structural Optimizations

### 4.1 Direct Clock Stepping & Hoisted Reset
Each top-level clock `clk` emits:
- `void step_<clk>()` — steady-state cycle step: no edge checks, no convergence loops, no `if (rst)` branches.
- `void step_<clk>_reset()` — invoked while reset is active, applying exact reset values (and re-initializing resettable fused pipeline rings).
- `void step_<clk>_checked()` — checks the reset pin and dispatches to `step_<clk>_reset()` or `step_<clk>()`.
- `void eval_comb()` — evaluates combinational outputs from current ports and state.

### 4.2 Pipeline Stage Fusion (Temporal Collapse)
The simulator groups `SingleCycle` registers by trigger and offset. For `Dynamic` registers it follows single-predecessor dependencies through combinational logic, stopping at branches and skipping cycles. In fast models, `delay.rs` first exposes the elements of a packed shift register if only the last element is observed. Both paths use the same full-write, reset and external-consumer checks.

A register written only as `if gate { <full write> }`, with no else, is checked as its inner write and keeps `gate` as its enable. Registers on a gated clock (`c.gate(en)`) arrive in this form: elaboration lowers them in enable mode, and in a submodule on a gated clock the enable is the flattened `<port>_en` input wired to the caller's gate. Adjacent stages join an island only if their enables are structurally identical, and the enable may not read the island's registers. A gated island samples its enable before the edge and evaluates the kernel and rotates its ring only when it is true, so the ring holds the next $L$ outputs in enabled edges rather than in cycles. Open-loop batching of a gated island packs the inputs of enabled edges into a chunk, maps the kernel over them, and gives each edge the entry indexed by its running enable count. A gated island never uses closed-loop super-stepping, which assumes every ring rotates on every edge.

RAM outputs are sampled inputs to a pure kernel. RAM address, data and mask inputs and assertion predicates act as external consumers. A domain with these effects uses an ordered loop for the effects, including the first phase of a single-clock super-step. Captured assertions use scalar stepping so that a failure leaves all earlier edges committed.

For each structurally verified `PipelineIsland` of depth $L \ge 2$:
- Stages `0 .. L-1` are collapsed into a pure stateless `eval_pipe_k(...)` function keeping all intermediate stage values in CPU registers.
- All $L - 1$ internal stages' registers are removed from the simulator state struct and replaced by an `alignas(64)` $L$-entry output ring buffer (`pipe_ring_k[L]`).
- `init_pipe_k(bool from_reset)` pre-populates `pipe_ring_k[0..L-1]` with the exact hardware warmup sequence `[R_0, R_1, ..., R_{L-1}]` at construction and on reset, so `step()` has zero warmup branches and matches Verilator bit-for-bit from cycle 0 onward.

### 4.3 Vectorized Batching (`step_batch_<clk>_soa`) & Closed-Loop Super-Stepping
- **Open-loop vectorized pipelines (`OpenLoopVectorized`)**: emits `step_batch_<clk>_soa(...)` (and AoS `step_batch_<clk>`) draining $L - 1$ pre-buffered ring entries, running a pure loop-carried-dependency-free map loop `out[i + L - 1] = F(in[i])` for `i = 0 .. n - L` (auto-vectorized by Clang/GCC), and refilling the $L$-entry ring for seamless continuation.
- **Closed-loop & multi-tap super-stepping (`ClosedLoopSuperStep { k_min }`)**: for one or more fused islands paired with stateful `Dynamic` registers, mid-stage taps, or combinational bypasses, let $k_{\min} = \min_j L_j \ge 2$. Phase 1 runs stateful logic and captures island inputs for $k_{\min}$ cycles off the pre-buffered rings; Phase 2 evaluates every fused island across all $k_{\min}$ lanes in a vectorized loop into contiguous stack buffers before committing back to each ring.
- **Multi-clock domain-isolated batching**: independent open-loop clock domains emit thread-safe `step_batch_<clk>_domain_soa(...)` methods operating on `alignas(64)` disjoint state so domains can execute concurrently across cores without locks or per-cycle barriers.

### 4.4 Conservative `Option(T)` / Tagged-Union Valid-Guarded Skipping
`analysis.rs` runs a conservative partial-constant abstract interpretation on each `PipelineIsland` for any union input that has a payload-less variant (such as `Option::Invalid` = 0 or a non-zero payload-less tag like `Idle` = 1). Leaving all upper payload bits and all other inputs `Unknown`, it checks whether every output register resolves to an exact constant.
- Because the analysis is conservative, expressions where only one operand is constant (e.g., `unknown & 0`) evaluate to `Unknown`; it may miss a valid guard but never accepts an unsound one.
- When a guard is proved, `emit.rs` emits both a branchless `eval_pipe_k_raw(...)` (lowering 1-bit 2-arm `Case` statements to ternary expressions for AVX2 `vpblendvb` vectorization) and an adaptive 8-lane chunked batch loop (`valid_mask == 0` skips all 8 lanes; `popcount <= 2` evaluates only active lanes; `popcount >= 3` runs full 8-wide branchless SIMD).

## 5. Contract & Limitations

**Guaranteed by `neo-sim`:**
- Exact 2-state cycle-by-cycle equivalence with `neo-sv` + Verilator (`--x-initial 0 --x-assign 0`) on all top-level output ports from cycle 0 onward, including startup warmup cycles, synchronous/asynchronous resets, and arbitrary mixes of scalar `step()` and batched `step_batch_*()` calls.
- Fusion soundness does not rely on `IrTiming` being valid: `analysis.rs` rejects or splits any island with feedback, skip edges, mid-stage inputs, conditional holds other than a shared enable, external taps, or mixed reset policies even under forged IR timing metadata.

**Outside the contract / current limitations:**
- **Internal observability & waveforms:** In fused mode (`SimOptions::fuse_pipelines = true`), eliminated intermediate registers do not exist in the simulator struct and cannot be inspected or dumped to VCD/FST. Use reference mode (`--sim-no-fuse` / `fuse_pipelines = false`) for full internal observability.
- **Interactive vs. precomputed batches:** Peak SIMD speedups (`step_batch_*_soa`) require pre-buffered input batches; interactive cycle-by-cycle testbenches calling `step()` one cycle at a time primarily benefit from dropping Verilator's `eval()` overhead and hoisted resets (and, in closed-loop pipelines, reduced register state traffic). Single-cycle fused stepping on open-loop pipelines typically gains little over the unfused reference kernel (and can be slightly slower than unfused OoO ILP on short pipelines).
- **Multi-clock scope:** Multi-clock parallel batching (`step_batch_<clk>_domain_soa`) currently applies only to independent open-loop fused domains; multi-clock designs with cross-domain `Synchronize` chains or derived clocks (`divide`/`gate`) await Phases 3–4 of [clocks-and-resets.md](./clocks-and-resets.md).
- **Reset scope for fused islands:** A fused island must either have zero resettable registers or full constant reset on every register in the island; mixed reset/unreset runs on a reset-bearing clock are automatically split at the reset boundary.

## 6. CLI Integration

`neo build --format sim` emits `<Top>.sim.hpp`. Pass `--sim-no-fuse` to emit reference cycle-by-cycle mode (`SimOptions::fuse_pipelines = false`).

## 7. Measured Results (Medians over 9 Rotating Trials)

Benchmarked via `cargo run --release -p neo-sim --example bench_vs_verilator` (both Verilator 5.032 and `neo-sim` compiled with `clang++ 21.1.8 -O3 -std=c++20 -march=native -DNDEBUG`, 1 warmup + 9 rotating-order trials, output buffers poisoned with `~reference` before each run and verified element-by-element against Verilator outside the timed region).

Steady-state medians at `n = 1,048,576` (`1M`) cycles (`n = 16,384` shown in parentheses where notably higher due to L1 cache residency):

| Benchmark | Strategy | Clang `-Rpass=loop-vectorize` | Verilator 5.032 | `neo-sim` Ref | `neo-sim` Fused Scalar | `neo-sim` Batch / Optimized | Compile Speedup |
| --- | --- | --- | ---: | ---: | ---: | ---: | ---: |
| **`deep_rejoin_8stage`** (`deep.neo`, 8 elim regs) | `OpenLoopVectorized(L=8)` | **width 8 (AVX2)** | 26.30 M/s | 455.49 M/s (17.3×) | 341.09 M/s (13.0×) | **829.37 M/s (31.5×)** *(16K: 854.9 M/s)* | **34.5×** (7.22s vs 0.21s) |
| **`alu_pipeline_2stage`** (real example, 2 elim regs) | `OpenLoopVectorized(L=2)` | none (8-way `switch`) | 17.85 M/s | 95.48 M/s (5.4×) | 89.33 M/s (5.0×) | **102.22 M/s (5.7×)** *(16K: 103.4 M/s)* | **34.1×** (7.31s vs 0.21s) |
| **`deep_pipe_16stage`** (30 elim regs) | `OpenLoopVectorized(L=16)` | **width 8 (AVX2)** | 16.18 M/s | 46.03 M/s (2.8×) | 64.78 M/s (4.0×) | **212.87 M/s (13.2×)** *(16K: 235.4 M/s)* | **18.6×** (6.98s vs 0.38s) |
| **`hybrid_closed_loop_8stage`** (`Dynamic` FSM + 8-stage pipe) | `ClosedLoopSuperStep(k_min=8)` | **width 8 (AVX2)** | 12.27 M/s | 91.27 M/s (7.4×) | 182.49 M/s (14.9×) | **280.61 M/s (22.9×)** *(16K: 284.8 M/s)* | **33.6×** (7.20s vs 0.21s) |
| **`sync_fifo_dynamic`** (pure `Dynamic` baseline) | `StandardLoop` | none (stateful loop) | 11.83 M/s | — | **44.03 M/s (3.7×)** *(16K: 48.0 M/s)* | — | **33.6×** (7.30s vs 0.22s) |
| **`dual_clock_pipes_2x8`** (2 disjoint 8-stage domains) | `OpenLoopVectorized(L=8) × 2` | **width 8 × 2 (AVX2)** | 15.61 M/s | — | — | **283.59 M/s (18.2×, 1t)** / **501.36 M/s (32.1×, 2t)** | **28.3×** (7.09s vs 0.25s) |
| **`option_pipe_16stage`** (`inv_guard=1`, 10% bursty) | `OpenLoopVectorized(L=16)` | **width 4 (AVX2)** | 18.24 M/s | — | — | **757.53 M/s (41.5×)** *(16K: 785.8 M/s)* | **13.5×** (7.08s vs 0.52s) |
| **`option_pipe_16stage`** (`inv_guard=1`, 10% random) | `OpenLoopVectorized(L=16)` | **width 4 (AVX2)** | 16.27 M/s | — | — | **208.69 M/s (12.8×)** *(16K: 224.9 M/s)* | **13.5×** |
| **`option_pipe_16stage`** (`inv_guard=1`, 100% dense) | `OpenLoopVectorized(L=16)` | **width 4 (AVX2)** | 21.87 M/s | — | — | **100.34 M/s (4.6×)** *(16K: 102.0 M/s)* | **13.5×** |
| **`multitap_split_12stage`** (stage 4 + 12 taps, 2 islands) | `ClosedLoopSuperStep(k_min=4)` | none (unrolled 4-way ILP) | 12.28 M/s | 77.33 M/s (6.3×) | — | **153.81 M/s (12.5×)** *(16K: 155.9 M/s)* | **30.9×** (7.09s vs 0.23s) |
| **`wide_256bit_16stage`** (60 elim 64-bit regs) | `OpenLoopVectorized(L=16)` | **width 4 (AVX2)** | 8.93 M/s | 26.45 M/s (3.0×) | — | **70.41 M/s (7.9×)** *(16K: 75.7 M/s)* | **12.4×** (7.25s vs 0.59s) |

**Key takeaways from the multi-size & vectorization sweep:**
- **Where the speedups come from:** Dropping Verilator's per-edge `eval()` + convergence loop accounts for **2.8×–17.3×** (`ref` vs Verilator); auto-vectorized batching adds another **2×–5×** when Clang vectorizes the loop (`width 8` for 32-bit, `width 4` for 64-bit); and adaptive `Option(T)` valid-mask skipping adds another **2×–7.5×** on sparse/bursty traffic.
- **Scalar fused vs. unfused:** On short or pure open-loop pipelines (`alu_pipeline_2stage`, `deep_rejoin_8stage`), scalar `fused` is slightly slower than scalar `ref` (because `ref` exposes cross-stage OoO ILP while scalar `fused` serializes the $L$-stage chain); the payoff of fusion is in **vectorized batching** and **closed-loop hybrids** (`hybrid_closed_loop_8stage`: 14.9× scalar fused vs 7.4× ref).
- **Thread-spawn crossover (`dual_clock_pipes_2x8`):** Spawning a `std::thread` per call makes 2-thread execution slower at `n = 257` (0.43×) and `n = 16,384` (14.6× vs 21.9× single-thread), paying off for large batches (`n = 1M`: 32.1× vs 18.2× single-thread) or persistent worker threads.

### Out-of-Order Processor Benchmark

End-to-end stateful CPU benchmark via `python3 scripts/bench-processor.py` (`examples/advanced/processor`, 1 P-core of an Intel Core i9-13900 on Linux WSL2 pinned with `taskset -c 2`, Verilator 5.020, `-O3 -std=c++20 -march=native -DNDEBUG`, median of 9 rotating trials × 64 replays, every post-edge output verified against Icarus). State-only combinational caching (`eval_state_comb`), O(1) strided/priority/one-hot lowering, sparse `ctz` bit-scan loops, demand-driven pre-seq guards, WAR-reducing shadow minimization, and native `std::array` register unpacking keep `neo-sim` throughput and compile time nearly flat as ROB depth scales from 4 to 32.

| ROB Depth | Compiler | Verilator 5.020 | `neo-sim` Unfused | `neo-sim` Fused Scalar | `neo-sim` Batch | Build Time (Fused vs V) |
| ---: | --- | ---: | ---: | ---: | ---: | ---: |
| 4 (770 cyc) | GCC 13.3 | 4.787 M/s | **56.072 M/s (11.71×)** | 54.494 M/s (11.38×) | 54.169 M/s (11.31×) | **0.87s** vs 6.50s (7.5×) |
| 8 (721 cyc) | GCC 13.3 | 2.351 M/s | **39.577 M/s (16.83×)** | 37.917 M/s (16.13×) | 34.453 M/s (14.65×) | **0.82s** vs 7.84s (9.6×) |
| 16 (693 cyc) | GCC 13.3 | 1.282 M/s | 39.976 M/s (31.18×) | **40.642 M/s (31.70×)** | 38.018 M/s (29.65×) | **1.07s** vs 13.37s (12.5×) |
| 32 (693 cyc) | GCC 13.3 | 0.819 M/s | 39.848 M/s (48.68×) | 41.993 M/s (51.30×) | **45.720 M/s (55.85×)** | **0.98s** vs 17.09s (17.4×) |
| 4 (770 cyc) | Clang 22.1 | 4.716 M/s | **47.830 M/s (10.14×)** | 46.772 M/s (9.92×) | 47.438 M/s (10.06×) | **1.16s** vs 6.23s (5.4×) |
| 8 (721 cyc) | Clang 22.1 | 3.096 M/s | 44.211 M/s (14.28×) | 41.882 M/s (13.53×) | **45.906 M/s (14.83×)** | **1.11s** vs 6.59s (5.9×) |
| 16 (693 cyc) | Clang 22.1 | 1.773 M/s | 43.004 M/s (24.25×) | 42.598 M/s (24.03×) | **44.438 M/s (25.06×)** | **1.07s** vs 9.72s (9.1×) |
| 32 (693 cyc) | Clang 22.1 | 0.886 M/s | 43.804 M/s (49.46×) | 44.086 M/s (49.78×) | **44.358 M/s (50.09×)** | **1.15s** vs 12.89s (11.2×) |

See [docs/guide/processor.md](../docs/guide/processor.md#benchmark-simulation-speed) for full build/runtime memory figures and reproduction steps.
