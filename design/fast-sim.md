# Neo-Native Fast Simulator (`neo-sim`)

**Status:** In progress (worktree `feat/fast-sim`).
**Date:** 2026-12-14

This design specifies `neo-sim`, a compiled C++20 hardware simulator backend for Neo that exploits Neo's compile-time clock domains and Z3-verified `SingleCycle` pipeline handoff guarantees to generate structurally faster simulation code than Verilator.

## 1. Motivation

Verilator compiles SystemVerilog into a fast 2-state C++ simulator, but because it operates on general SystemVerilog, it must preserve semantics that Neo has already statically eliminated:

1. **Convergence & trigger loops.** Verilator emits `ico`/`act`/`nba` convergence loops, edge-change detection, and half-cycle evaluation (`clk=0; eval(); clk=1; eval();`).
2. **Per-cycle pipeline register materialization.** Every pipeline stage register must be read from and written back to the model struct (`vlSelf`) every cycle, preventing cross-stage LLVM optimization, inflating memory traffic, and blocking time-parallel SIMD.
3. **L1 I-cache thrashing.** Large designs compile into huge straight-line functions executed once per cycle.
4. **Per-block reset checks.** Every resettable `always_ff` checks `if (rst)` on every cycle.
5. **Per-cycle multi-thread barriers.** Without compile-time clock-domain isolation, multi-threaded simulation requires synchronization barriers every cycle.

Neo's checker (`neo-check`) and IR verifier (`neo-ir`) already prove:
- Strictly 2-state logic, latch-free combinational blocks, bit-accurate combinational acyclicity, and single-assignment.
- Compile-time `Clock` domains with zero combinational or direct sequential crossings between independent domains.
- Explicit clock-bound resets separated from unreset datapath registers.
- `SingleCycle(trigger, offset, clock)` timing proofs: no `Dynamic` signal can feed into a `SingleCycle` signal, and sequential assignments strictly advance `offset` by `+1`.
- `Option(T)` / tagged-union safety: payloads are only read via `match` on a valid tag, and `@reset Invalid` initializes only the tag bit.

## 2. Preserving Timing Metadata in `neo-ir`

Previously, `neo-elab` erased `SingleCycle(trigger, offset, clock)` vs. `Dynamic(clock)` when lowering to `neo-ir`. To enable timing-aware simulation without duplicating monomorphized modules:

- **`IrSignal.timing: Option<IrTiming>`** (backward-compatible serde field):
  - `IrTiming::Constant`
  - `IrTiming::SingleCycle { trigger: u32, offset: i64, clock: String }`
  - `IrTiming::Dynamic { clock: String }`
- **`IrInstance.timing_bindings: Vec<IrTimingBinding>`**:
  Maps each child module's local trigger IDs (from `Timing` parameters) to the caller's `IrTiming` (preserving offset shifts like `Stage(t + 1)` and `Dynamic` instantiations like `DomainAlu(16, Dynamic(clk_a))`).
- **`IrModule.clock_ports` / `IrSeqBlock`**:
  Already preserve clock `SignalId`, `ClockEdge::Posedge`, and explicit `Option<IrReset>` (`Sync` or `Async`).

All existing backends (`neo-sv`, `neo-firrtl`, `neo-dyno`) ignore these optional fields and produce identical output.

## 3. Simulation Compilation Pipeline (`crates/neo-sim`)

```text
IrDesign (hierarchical, with IrTiming + IrTimingBinding)
  │
  ▼  1. flatten.rs
FlatDesign (inlined top module, global SignalIds, global root Clocks,
            global resolved IrTiming per signal, unified comb/seq graphs)
  │
  ▼  2. analysis.rs
AnalyzedDesign
  ├─ ClockDomainInfo[] (per top-level clock: reset port, kind, active-low)
  ├─ Register classification:
  │    - PureFeedForward { trigger, offset, clock } (unconditionally assigned in seq,
  │      all reads from offset - 1 or Constant)
  │    - Stateful (Dynamic, or conditional SingleCycle without else)
  └─ PipelineIsland[] (maximal connected feed-forward SingleCycle subgraphs
                       spanning [min_off .. max_off], depth L, min feedback tap k_min)
  │
  ▼  3. schedule.rs
SimPlan
  ├─ DomainPlan per root clock:
  │    - PipelineStageFusion plan (collapsed F(x) + power-of-2 ring buffer of length L
  │      on narrower boundary, plus reset-validity tracking)
  │    - TemporalBatch plan (SoA auto-vectorizable batch kernel; open-loop W-wide
  │      or closed-loop k_min-wide super-step)
  │    - Stateful / Dynamic topological schedule (reverse-order zero-copy NBA where safe)
  │    - Option(T) valid-guard hints for wide payload skipping
  └─ Reference (unfused) plan for golden equivalence self-checks
  │
  ▼  4. emit.rs
Self-contained C++20 header (<Top>.sim.hpp)
```

## 4. Core Structural Optimizations

### 4.1 Direct Clock Stepping & Hoisted Reset
Each top-level clock `clk` emits:
- `void step_<clk>()` — steady-state cycle step: zero edge checks, zero convergence loops, zero `if (rst)` branches.
- `void step_<clk>_reset()` — invoked when reset is active, applying exact reset values (and flushing fused pipeline delay rings).
- `void eval_comb()` — pure combinational update for observing combinational outputs before a clock edge.

### 4.2 Pipeline Stage Fusion (Temporal Collapse)
For a pure feed-forward `SingleCycle` island of depth $L \ge 2$ (`in` at `offset = 0`, `out` at `offset = L`, no intermediate taps, or split at intermediate taps):
- Collapse stages `0 -> 1 -> ... -> L` into a single straight-line C++ function `eval_pipe_k(in) -> out`.
- Eliminate all intermediate pipeline registers from the simulator state struct.
- Maintain exact cycle-accurate external latency with a compact ring buffer of depth $L$ (rounded up to power-of-2 mask) storing **whichever boundary has smaller bit width** (inputs or outputs).
  - *Input-buffered mode* (when `width(in) <= width(out)`): push `in` at cycle $n$, evaluate `F(ring[n - L])` to produce `out[n]`.
  - *Output-buffered mode* (when `width(out) < width(in)` or when feeding a closed-loop `Dynamic` super-step): evaluate `F(in[n])` into `ring[n + L]`, read `out[n] = ring[n]`.
- **Exact reset semantics**: track `uint32_t valid_cycles` (or per-slot valid/reset state) on the ring buffer. For the first $L$ cycles after reset, outputs return the exact hardware post-reset behavior (evaluating reset values propagated through subsequent stages, computed statically at codegen time!).

### 4.3 Temporal Batching & SIMD Vectorization (`step_batch_<clk>`)
- **Open-loop pure pipelines** (e.g., `PipelinedAlu`, DSP/crypto filters):
  Emit `step_batch_<clk>(const Inputs* in, Outputs* out, size_t n)` (and SoA variant) that executes the fused kernel `F` across `n` cycles in a tight, branch-free loop with `#pragma clang loop vectorize(enable)` / `restrict` pointers. LLVM auto-vectorizes across time (AVX2/AVX-512) and keeps the entire loop inside L1 I-cache.
- **Closed-loop `Dynamic` + `SingleCycle` hybrids** (with minimum tap latency $k_{\min} \ge 2$):
  Emit a $k_{\min}$-cycle super-step:
  1. Run the `Dynamic` FSM for $k_{\min}$ cycles using pre-buffered pipeline outputs `y[0 .. k_min - 1]`, recording inputs `x[0 .. k_min - 1]`.
  2. Run `eval_pipe_batch` once for $k_{\min}$ lanes to refill `y[0 .. k_min - 1]`.

### 4.4 Independent Multi-Clock Domains
Each root clock domain owns a disjoint state sub-struct (`Domain_<clk>`), so `step_<clk_a>()` and `step_<clk_b>()` (and their batch variants) operate on completely disjoint memory with zero false sharing and zero per-cycle synchronization.

### 4.5 Reference Mode & Verification
`SimOptions::fuse_pipelines` toggles between:
- **Fast mode (`true`, default)**: pipeline stage fusion + hoisted reset + temporal batching.
- **Reference mode (`false`)**: exact cycle-by-cycle register materialization with reverse-order zero-copy NBA.

Every design is verified bit-for-bit across randomized inputs and reset sequences:
`Verilator (--format sv) == neo-sim (reference) == neo-sim (fused scalar) == neo-sim (batched SIMD)`.

## 5. CLI Integration

Add `--format sim` to `neo build` (emitting `<Top>.sim.hpp`), plus an optional `--sim-no-fuse` flag (or programmatic `SimOptions`) for reference/debugging mode.

## 6. Phased Implementation Plan

1. **Phase 1 — IR Timing Metadata**: Preserve `IrTiming` and `IrTimingBinding` through `neo-elab` -> `neo-ir`. Verify all existing workspace tests pass unchanged.
2. **Phase 2 — `neo-sim` Core (Flatten, Analyze, Reference + Fast Fused + Batched C++20 Emitter)**: Implement full expression/statement lowering (<=64-bit native, 65..128-bit `__uint128_t`, >128-bit `BitVec<W>`), clock-domain separation, hoisted reset, pipeline stage fusion with exact post-reset semantics, and temporal batch/SIMD kernels.
3. **Phase 3 — CLI Integration & Verilator Equivalence Suite**: Add `--format sim` to `neo-cli` and build an automated test suite compiling Neo examples to both Verilator 5.032 and `neo-sim` and asserting 100% cycle-accurate bit-for-bit equality.
4. **Phase 4 — Benchmarks vs. Verilator 5.032**: Measure and report real wall-clock throughput (Mcycles/sec) and compile time across:
   - Shallow & deep `SingleCycle` pipelines (2-stage ALU, 8-stage and 16-stage wide datapath pipelines)
   - Hybrid `Dynamic` FSM + `SingleCycle` pipeline (closed-loop $k_{\min} = 4, 8$)
   - Multi-clock design (`multi_clock.neo` + scaled dual-clock pipeline)
   - Pure `Dynamic(clk)` baseline (`sync_fifo.neo`)
