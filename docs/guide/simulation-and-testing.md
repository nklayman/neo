# Simulation, Waveforms & Typed Testing

Because Neo knows every signal's exact hardware type, clock domain, and `SingleCycle` pipeline stage at compile time, it doesn't stop at emitting SystemVerilog: it ships with a **native compiled C++20 simulator** (`neo-sim`), a **rich typed waveform format** (`.neowave` + IEEE-1364 `.vcd` export), an **interactive VS Code debugger**, and **type-safe unit-testing bindings** for both Rust (`neo-test`) and C++20 (`--format cpp-test`).

<NeoSimShowcase />

---

## Native C++20 Simulation (`neo sim`)

`neo-sim` compiles elaborated designs directly into a self-contained C++20 header (`.sim.hpp`) with no external runtime dependencies:

- **Clock-domain separation**: each clock domain has its own independent stepping method (`step_<clk>()`, `step_<clk>_reset()`, `step_<clk>_checked()`) with reset logic hoisted out of the steady-state hot path.
- **Gated clock domain coalescing**: combinational cones, synchronous RAM reads/writes, and sequential updates under a gated clock (`clk.gate(en)`) or shared enable coalesce into a single coarse `if (en)` block, with cold gated domains outlined into `noinline` helpers to keep the main stepping loop compact.
- **Guard sinking, sparse folding & assertion batching**: pre-sequential enable guards sink idle combinational logic, unpacked array registers and O(1) bitmask/multi-port one-hot lowering compress wide loops, and repetitive per-slot clocked assertions fold or batch under unlikely branches.
- **Pipeline fusion** combines two or more verified feed-forward stages into a stateless computation and a ring buffer that preserves the original latency. Both `step_batch` and `step_batch_soa` can use this optimization.
- **Valid-guarded `Option(T)` / tagged-union skipping**: when a fused pipeline's input is a tagged union with a provably side-effect-free empty variant (such as `.Invalid` or `.Idle`), batch stepping skips idle chunks and evaluates sparse lanes selectively.
- **Cycle-accurate reference mode**: pass `--sim-no-fuse` (or `SimOptions { fuse_pipelines: false, .. }`) to keep every intermediate pipeline register and internal combinational wire visible for debugging and waveform capture.

### Which pipelines can fuse?

The simulator uses `SingleCycle` offsets to find candidate stages. For `Dynamic(clk)` registers it follows the data dependencies, looking for a linear chain. Each stage must overwrite every bit on every rising edge. After the first stage, each inferred stage must depend only on the preceding register and constants. A hold, feedback path, extra input or change in reset policy can break the chain. An intermediate value used elsewhere stays available at a pipeline boundary.

For example, the following registers can fuse even though their timing is dynamic.

```neo
reg a(Dynamic(clk)): Bits(8) = 0;
reg b(Dynamic(clk)): Bits(8) = 0;
seq clk {
  a = x;
  b = a ^ 5#8;
}
```

A stallable pipeline can also fuse when every stage holds under the same enable. The simplest way to write one is on a [gated clock](/language-reference/timing#gated-clocks), which applies one enable to every register on it:

```neo
let g = clk.gate(go);
reg a(Dynamic(g)): Bits(8) = 0;
reg b(Dynamic(g)): Bits(8) = 0;
seq g {
  a = x;
  b = a ^ 5#8;
}
```

The same holds for a cycle-timed pipeline module instantiated on the gated clock, such as `Stages(Dynamic(clk.gate(go)))`. An equivalent `if go { ... }` around the stages fuses too, as long as each stage is written only inside it, with no `else`, and every stage tests the same condition. In either form, `go` must not read the pipeline's own registers. The fused pipeline then advances only on edges where `go` is true. When `go` and the pipeline's inputs come from input ports, `step_batch` and `step_batch_soa` run the stages only for enabled edges, as a vectorizable loop. Outside feed-forward pipelines, gated clocks also coalesce general combinational logic, synchronous RAM accesses, and sequential updates into a single `if (en)` block so idle subsystems cost only an enable check.

Fast simulation also recognizes packed arrays that unconditionally shift by one element each edge and expose only the final element. Tracing keeps the packed representation. Use `--sim-no-fuse` to inspect all individual registers.

### RAM and clocked assertions

The native simulator models [byte-enabled RAM](/language-reference/hardware-modules#memory). Synchronous reads sample the previous word before any write on that edge. Asynchronous reads follow the address. The debugger includes memory contents and synchronous read outputs in each snapshot, so long sessions with large memories can use substantial memory.

The simulator evaluates [clocked assertions](/language-reference/verification#clocked-properties) before updating state, on the clock named by the enclosing `seq`. It skips checks during reset and in inactive branches. On failure, `neo sim` reports the Neo source location and message and exits with a nonzero status. Interactive stepping reports an error and keeps the last successful state. In `neo-test`, a clocked assertion triggers a Rust panic and follows the configured waveform replay policy; in `--format cpp-test`, it throws `neo_test::AssertionError` (or flushes the failure waveform and aborts under `-fno-exceptions`).

Pipelines can fuse on the same clock as RAM and assertions. A pipeline can sample RAM data at its input. If a RAM address, write mask, write value or assertion depends on an intermediate stage, the simulator keeps that stage observable. Batch stepping processes checks and memory accesses in clock order on every edge, including edges inside a batch. See the [processor regression](/guide/processor#compare-native-simulation-with-icarus) and [simulation benchmarks](/guide/processor#benchmark-simulation-speed) for Icarus verification and Verilator throughput comparisons.

### Driving the model in a loop (`run`)

A design with one clock whose outputs depend only on registers also gets `run(io, n)` (and `run_<clk>(io, n)`). It steps up to `n` edges in a single inlined loop. Before each edge it calls `io(const Outputs&, Inputs&)` with the outputs of the current state; the callback writes that edge's inputs and returns `false` to stop before stepping. `run` returns the number of edges stepped. Reset is not sampled, so use `step_reset()` for reset cycles.

```cpp
TopSim m;
m.step_reset();
uint64_t edges = m.run([&](const TopSim::Outputs& o, TopSim::Inputs& in) {
  in.insn = fetch(o.pc);
  if (o.dmem_we) store(o.dmem_waddr, o.dmem_wdata, o.dmem_wmask);
  return !o.halted;
}, max_cycles);
```

Unlike a `step()` loop, the model keeps its intermediate values in registers between edges, and the compiler drops any output the callback does not read. The [RV32IM Doom harness](/doom) runs 11–18% faster natively and about 9% faster in WebAssembly this way. The output members are refreshed when `run` returns. A clocked assertion captured with `neo_capture_assertions` also ends the loop.

### Running a Quick Simulation from the CLI

```bash
# Compile (cached in temp) and print a typed waveform table to stdout
neo sim examples/advanced/alu_pipeline/alu_pipeline.neo --cycles 16

# Record both rich typed .neowave and standard IEEE-1364 .vcd traces
neo sim examples/advanced/alu_pipeline/alu_pipeline.neo \
  --cycles 64 \
  --wave build/alu.neowave \
  --vcd build/alu.vcd

# Emit a standalone C++20 simulator header (add --sim-trace for waveform hooks)
neo build examples/advanced/alu_pipeline/alu_pipeline.neo \
  --format sim \
  --sim-trace \
  --out build/alu.sim.hpp
```

---

## GPU Simulation (`--format sim-gpu`)

For throughput-oriented workloads with abundant parallelism, `neo build --format sim-gpu` emits a freestanding GPU simulator header (`.gpu.hpp`) targeting NVIDIA PTX.

### When to Choose GPU vs. CPU

- **Single-instance latency (`N = 1` or 1 warp) belongs on CPU:** A single out-of-order core (`BoomCached`) runs at `0.78 Mcyc/s` on 1 CPU P-core (`0.38 Mcyc/s` on Verilator) vs. `0.34 Mcyc/s` in a single 32-lane GPU warp, because cycle-by-cycle stepping is dependency-bound and needs many concurrent warps to hide GPU latency.
- **Multi-instance swarms and time-parallel pipelines thrive on GPU:** Running thousands of independent DUT instances in parallel (multi-seed fuzzing, regression suites, fault injection, or parameter sweeps), or batching `OpenLoopVectorized` feed-forward pipelines across GPU threads, saturates SM occupancy and memory bandwidth cleanly.

### Generating and Running `.gpu.hpp`

```bash
# Emit a standalone GPU simulator header
neo build examples/advanced/processor/src/main.neo --format sim-gpu --out build/processor.gpu.hpp
```

- Supports `--sim-no-fuse` (unfused reference mode); `--sim-trace` is rejected with `--format sim-gpu`.
- Organizes state in coalesced 32-lane warp tiles (`AoSoA-32` `WarpTile`) with native 32-bit `BitVec` limbs (`limbs_32bit: true`), thin per-lane handles (`_tile`, `_lane`), and per-lane assertion flags.
- Defining `NEO_GPU_HOST_DRIVER` before including `.gpu.hpp` compiles PTX with Clang (`clang++ --target=nvptx64-nvidia-cuda`, overridable with `NEO_GPU_CLANG`) and dynamically loads `libcuda.so.1`, requiring no CUDA Toolkit headers (`nvcc` or `cuda_runtime.h`).
- Define `NEO_GPU_NO_DEFAULT_KERNELS` when embedding a `.gpu.hpp` header inside custom testbench kernels (for example, external DRAM/MMIO harnesses) so Clang compiles only your custom kernel.
- **Separate translation units rule:** Do not `#include` both `.sim.hpp` (64-bit `BitVec` limbs) and `.gpu.hpp` (32-bit `BitVec` limbs) in the same C++ translation unit, as they share the `NEO_SIM_RUNTIME_DEFINED` guard.

```cpp
#define NEO_GPU_HOST_DRIVER
#include "build/processor.gpu.hpp"

int main() {
  neo_gpu::CudaDriver drv;
  std::string ptx = drv.compile_cpp_to_ptx(
      /* build/processor.gpu.hpp source (with optional custom kernels) */);
  neo_gpu::CudaModule mod;
  mod.load_ptx(&drv, ptx);

  neo_gpu::TopGpuSimRunner runner(drv, mod, /*n_inst=*/4096);
  runner.init();
  runner.reset(/*d_in=*/0, /*d_out=*/0, /*cycles=*/10);
  runner.step(/*d_in=*/0, /*d_out=*/0, /*cycles=*/2000, /*io_mode=*/0);
  drv.sync();
}
```

### Measured Throughput (`NVIDIA RTX 5080`, `sm_120`)

Reproducible locally with `cargo run --release -p neo-sim --example bench_gpu` (with `clang-22` and `libcuda.so.1` available; BOOM benchmarks require `../boom-neo`). Both `neo-sim` CPU and Verilator 5.020 baselines run 8 parallel single-threaded instances on the 8 P-cores of an Intel Core i9-13900 (`clang++-22 -O3 -std=c++20 -march=native -DNDEBUG`).

| Design | Workload / Mode | Verilator (8 P-cores) | `neo-sim` CPU (8 P-cores) | `neo-sim` GPU (`RTX 5080`) | vs. Verilator | vs. `neo-sim` CPU |
| --- | --- | --- | --- | --- | --- | --- |
| `examples/advanced/cordic` (`Cordic16`) | Angle sweep (`N=524,288`) | `133.8 Mcyc/s` | `2,039 Mcyc/s` | `175,545 Mcyc/s` e2e | `1,312x` | `86.1x` |
| `examples/advanced/processor` (`8 ROB`) | Multi-instance (`N=524,288`, `2,000` cyc) | `40.1 Mcyc/s` | `504 Mcyc/s` | `7,944 Mcyc/s` | `198x` | `15.8x` |
| `examples/advanced/processor` (`32 ROB`) | Multi-instance (`N=65,536`, `2,000` cyc) | `14.3 Mcyc/s` | `432 Mcyc/s` | `5,388 Mcyc/s` | `377x` | `12.5x` |
| `BoomCached` | `cache_branch_short` (`N=10,752`, lockstep) | `2.04 Mcyc/s` | `4.10 Mcyc/s` | `55.89 Mcyc/s` (`19.0s`) | `27.4x` | `13.6x` |
| `BoomCached` | `cache_branch_short` (`N=10,752`, 32-way div) | `2.04 Mcyc/s` | `4.10 Mcyc/s` | `27.16 Mcyc/s` (`44.0s`) | `13.3x` | `6.6x` |
| `BoomSoc` | `soc_io_short` (`N=16,384`, lockstep) | `1.79 Mcyc/s` | `5.19 Mcyc/s` | `90.1 Mcyc/s` (`21.8s`) | `50.3x` | `17.4x` |
| `BoomSoc` | `cache_branch_short` (`N=16,384`, lockstep) | `1.62 Mcyc/s` | `4.32 Mcyc/s` | `69.7 Mcyc/s` (`39.4s`) | `43.0x` | `16.1x` |
| `DeepPipe16` | `OpenLoopVectorized` (`16.8M` cycles) | `130 Mcyc/s` | `2,649 Mcyc/s` | `49,759 Mcyc/s` dev (`879` e2e) | `383x` dev (`6.8x` e2e) | `18.8x` dev |
| `WidePipe16` (256b) | `OpenLoopVectorized` (`1.05M` cycles) | `133.7 Mcyc/s` | `448 Mcyc/s` | `8,350 Mcyc/s` dev (`144` e2e) | `62.5x` dev (`1.1x` e2e) | `18.6x` dev |

### Measured Build Times

Build times from Neo source to a runnable binary with 1 and 8 parallel jobs, using `clang++-22 -O3` on an Intel Core i9-13900 against Verilator 5.020 (medians of 3). All rows except the 4-core BOOM are reproducible with `cargo run --release -p neo-sim --example bench_compile`:

| Design | Verilator (`-j 1`) | Verilator (`-j 8`) | `neo-sim` CPU (`-j 1`) | `neo-sim` CPU (`-j 8`) |
| --- | --- | --- | --- | --- |
| `examples/advanced/cordic` (`Cordic16`) | `4.10 s` | `2.28 s` | `0.13 s` | `0.19 s` |
| `examples/advanced/processor` (`8 ROB`) | `4.37 s` | `2.38 s` | `0.25 s` | `0.32 s` |
| `examples/advanced/processor` (`32 ROB`) | `6.81 s` | `2.56 s` | `0.26 s` | `0.32 s` |
| `BoomCached` | `18.77 s` | `5.86 s` | `5.23 s` | `1.46 s` |
| `BoomSoc` (`RV64IMAC`) | `21.16 s` | `6.51 s` | `6.92 s` | `1.72 s` |
| 4-core BOOM (4 simulation threads) | `72.3 s` | `20.8 s` | `32.9 s` | `8.27 s` |

The `neo-sim` `-j 8` column and every BOOM row use `--split-files`. Small designs build fastest as a single file, so leave `--split-files` off for them.

| Design | `neo-sim` GPU (AOT) | `neo-sim` GPU (cold total) |
| --- | --- | --- |
| `examples/advanced/cordic` (`Cordic16`) | `0.96 s` | `1.08 s` |
| `examples/advanced/processor` (`8 ROB`) | `1.06 s` | `1.22 s` |
| `examples/advanced/processor` (`32 ROB`) | `1.12 s` | `1.31 s` |
| `BoomSoc` (`RV64IMAC`) | `12.77 s` | `19.99 s` |

`neo-sim` GPU (AOT) sums `neo build --format sim-gpu`, Clang NVPTX compilation (`sm_120`), and host driver compilation (`NEO_GPU_HOST_DRIVER`). The cold total also includes first-run CUDA driver PTX-to-SASS compilation (`CUDA_CACHE_DISABLE=1`), which the driver caches on subsequent launches.

---

## Typed `.neowave` Waveforms & `.vcd` Export

Standard `.vcd` files flatten every signal into raw bitstrings (`b100110101...`), discarding struct fields, enum variant names, signedness, tagged-union discriminants, and pipeline timing offsets.

Neo's **`.neowave`** format is a lightweight newline-delimited JSON (NDJSON) trace format:

- **Line 1 (header)**: full design metadata, clock domains, every traced signal's complete `HwType` (`Struct`, `Enum`, tagged `Union`/`Option`, `Tuple`, `Array`, signed `Int(w)`, unsigned `Bits(w)`), `SingleCycle` stage offsets, and the full module instance `hierarchy` tree (instance names, elaborated and source module names, source locations, and per-scope ports and local signals aliasing the underlying value streams without duplicating frame data).
- **Lines 2+ (frames)**: delta-compressed per-cycle value updates encoded as minimal lowercase hex strings (lossless for arbitrary bit widths, including `>128`-bit buses).

Because the format preserves Neo's hierarchy, type, and timing metadata:

- **Full module hierarchy**: viewers and `.vcd` exports preserve nested module instances (`Top` → `alu : PipelinedAlu_16`), exact unmangled signal/port names, and aliased submodule ports without duplicating per-cycle deltas.
- **Empty union variants hide stale payload bits**: when an `Option(Req)` or `Packet` signal is `.Invalid` / `.Idle`, decoders show only the variant name instead of misleading leftover register bits.
- **Pipeline-Aligned (`SingleCycle`) view**: viewers know that `req` is at `t + 0`, `s1` is at `t + 1`, and `out` is at `t + 2`, so toggling **Align Pipeline** shifts stage rows left by `-offset` to line up each transaction vertically.
- **100% `.vcd` interoperability**: convert any `.neowave` file to standard hierarchical IEEE-1364 `.vcd` (with nested `$scope` / `$upscope` blocks) for GTKWave, Surfer, or other tools at any time:

```bash
# Pretty-print typed decoded values in your terminal
neo wave build/alu.neowave --start 0 --count 16

# Convert .neowave to standard .vcd (or use `-` for stdout)
neo wave build/alu.neowave --to-vcd build/alu.vcd
```

---

## Interactive Debugging in VS Code

The Neo VS Code extension (`vscode-extension/`) integrates `.neowave` viewing and live stepping directly into the editor:

- **`.neowave` Custom Waveform Viewer**: opening any `*.neowave` file launches a native VS Code viewer featuring:
  - Collapsible module instance hierarchy alongside expandable composite signal trees (`Struct`, `Union`/`Option`, `Tuple`, `Array`)
  - Color-coded tagged unions, with `.Invalid` hatched and dimmed for `Option(T)`. Variants of your own unions, such as `.Idle`, are shown like any other value
  - One-click **Align Pipeline (`SingleCycle`)** toggle
  - Cycle scrubbing (`←`/`→` or click), zoom, signal search, radix picker (`Auto`/`Dec`/`Hex`/`Bin`), and **Export `.vcd`**
- **Live Interactive Debugger (`Neo: Start Interactive Simulation`)**:
  - Click the play button in the `.neo` editor title bar (or run **Neo: Start Interactive Simulation** from the Command Palette) to spawn `neo sim <file.neo> --interactive`.
  - Edit inputs using auto-generated typed controls (variant dropdowns for `Enum`/`Union`/`Option`, labeled fields for `Struct`, signed decimal/hex/binary for `Int`/`Bits`).
  - Step `+1`, `+10`, `Reset`, or **time-travel backwards and forwards** (`◀ Back` / `Fwd ▶`) via in-memory state snapshots — even branching history from an earlier cycle — and save the session to `.neowave` or `.vcd`.
- **Live Inline `.neo` Overlays**: as you scrub cycles in either the `.neowave` viewer or live debugger, open `.neo` editors automatically display trailing inline value annotations (e.g. `[UnionPipe c=4] = .Valid(-15)`) on matching port, register, and `logic` declarations scoped to their enclosing module. Different modules with the same signal name resolve independently; if a module has multiple instances, its declarations show no value since each instance has its own. Clear them anytime with **Neo: Clear Inline Simulation Values**.

---

## Type-Safe Rust Unit Testing (`neo-test`)

The `neo-test` crate lets you write fast, native Rust `#[test]` testbenches using **compile-time generated Rust types** that mirror your Neo design — including real Rust tagged `enum`s for Neo `union`s and `HwOption<T>` for `Option(T)` — with **automatic waveform generation on failure**.

### Generated Hardware Type Mapping

| Neo `HwType` | Generated Rust Type | Notes |
| --- | --- | --- |
| `Bits(1)` | `bool` | Ergonomic flags (`zero`, `valid`, `ready`) |
| `Bits(2..=128)` | `u8` / `u16` / `u32` / `u64` / `u128` | Masked to exact Neo bit width |
| `Int(1..=128)` | `i8` / `i16` / `i32` / `i64` / `i128` | Two's-complement sign-extended on unpack (including odd widths like `Int(12)`) |
| `Bits(w)` / `Int(w)` ($w > 128$) | `neo_test::WideBits<w>` / `WideInt<w>` | Fixed-size `Copy` bitvectors with `from_hex` / `to_hex` |
| `enum Op { Add, Sub }` | `pub enum Op { Add, Sub }` | Exact discriminant encoding |
| `struct Req { ... }` | `pub struct Req { pub ... }` | Exact LSB-first bit packing |
| `union Packet { Idle, Cmd(AluCmd), Err(Bits(3)) }` | `pub enum Packet { Idle, Cmd(AluCmd), Err(u8) }` | Tagged union; `PartialEq` ignores dead payload bits |
| `Option(T)` | `neo_test::HwOption<T>` | `HwOption::Invalid` / `HwOption::Valid(T)` with `From<Option<T>>` |
| `Array(T, N)` / `Tuple(...)` | `[T; N]` / `(...)` | Recursive LSB-first packing |

### Zero-Boilerplate Tests with `neo_dut!`

Use the `neo_test::neo_dut!` proc-macro to generate all hardware types and the `<TopName>Dut` handle directly in your test file (external `.neo` files are automatically tracked via `include_bytes!` so Cargo rebuilds when you edit hardware):

```rust
use neo_test::HwOption;

mod alu {
    neo_test::neo_dut!("examples/advanced/alu_pipeline/alu_pipeline.neo");
}

#[test]
fn alu_pipeline_add_and_sub() {
    use alu::{AluOp, AluReq, AluResp, TopDut};

    let mut dut = TopDut::new(); // zero trace overhead on passing runs!

    dut.set_req(AluReq { op: AluOp::Add, a: -120, b: 350, shamt: 0 }).step();
    dut.set_req(AluReq { op: AluOp::Sub, a: 42, b: 42, shamt: 0 }).step();

    assert_eq!(dut.resp(), AluResp { result: 230, zero: false, lt_signed: true });

    dut.step();
    assert_eq!(dut.resp(), AluResp { result: 0, zero: true, lt_signed: false });
}
```

You can also embed small designs inline with `neo_test::neo_dut!(inline = r#"..."#)` for self-contained unit tests, or generate a standalone `.rs` file ahead of time using `neo_test::Builder` in `build.rs` or `neo build --format rust-test`:

```rust
// build.rs
fn main() {
    neo_test::Builder::new("src/alu_pipeline.neo")
        .build()
        .expect("failed to generate Neo test bindings");
}
```

### Dynamic Waveform Generation on Failure

Every `<TopName>Dut` embeds **both** a fused `FastSim` and an unfused `TraceSim` inside a hash-cached in-process C++20 shared library (loaded via `dlopen` with zero subprocess IPC overhead):

1. **Passing tests** execute purely on fused `FastSim` while recording only a compact in-memory stimulus log. No waveform files are written.
2. **When an assertion fails and unwinds**, `Drop` detects `std::thread::panicking()`, automatically replays the recorded stimulus through unfused `TraceSim` (preserving every internal pipeline stage register and `SingleCycle` offset), writes `<target>/neo-waves/<test_name>.neowave`, and prints the path to `stderr`:

```text
[neo-test] Test panicked at cycle 4 (UnionPipe):
  .neowave: target/neo-waves/union_pipe_add_and_sub.neowave
  Inspect:  neo wave target/neo-waves/union_pipe_add_and_sub.neowave
```

Control waveform behavior either per-DUT via `<TopName>Dut::builder()` or globally via environment variables:

| Environment Variable | Values | Effect |
| --- | --- | --- |
| `NEO_WAVE` | `1` / `always` | Dump `.neowave` even when tests pass |
| `NEO_WAVE` | `0` / `never` | Disable stimulus recording and waveform generation completely |
| `NEO_WAVE` | `fail` (default) | Dump `.neowave` automatically only when a test panics |
| `NEO_VCD` | `1` / `true` | Also emit standard `.vcd` alongside `.neowave` |
| `NEO_WAVE_DIR` | `<path>` | Override output directory (default: `target/neo-waves`) |

```rust
// Per-test configuration via the fluent builder API:
let mut dut = UnionPipeDut::builder()
    .wave_on_failure()       // or .always_wave() / .never_wave()
    .also_vcd(true)          // also write a .vcd alongside .neowave
    .wave_dir("target/waves")
    .build();

// Or export explicitly at any point during a passing test:
dut.save_neowave("target/waves/manual.neowave")?;
dut.save_vcd("target/waves/manual.vcd")?;
```

---

## Type-Safe C++20 Unit Testing (`--format cpp-test`)

For C++20 testbenches, `neo build --format cpp-test` generates a single self-contained `.test.hpp` header with typed C++20 wrappers for every port and composite type in your design, plus `<TopName>Dut` and `<TopName>DutBuilder`. Unlike `neo-test`, it instantiates `FastSim` and `TraceSim` directly in C++20 with zero FFI, `dlopen`, or external runtime dependencies:

```bash
# Emit a self-contained C++20 test header
neo build examples/advanced/alu_pipeline/alu_pipeline.neo \
  --format cpp-test \
  --out build/AluPipeline.test.hpp
```

### Generated C++20 Type Mapping

| Neo `HwType` | Generated C++20 Type | Notes |
| --- | --- | --- |
| `Bits(1)` | `bool` | Ergonomic flags (`zero`, `valid`, `ready`) |
| `Bits(2..=64)` | `uint8_t` / `uint16_t` / `uint32_t` / `uint64_t` | Masked to exact Neo bit width |
| `Bits(65..=128)` | `neo_sim::u128_t` | Masked 128-bit unsigned integer |
| `Int(1..=64)` | `int8_t` / `int16_t` / `int32_t` / `int64_t` | Two's-complement sign-extended on unpack (including odd widths like `Int(12)`) |
| `Int(65..=128)` | `neo_sim::i128_t` | Two's-complement sign-extended 128-bit signed integer |
| `Bits(w)` / `Int(w)` ($w > 128$) | `neo_test::WideBits<w>` / `neo_test::WideInt<w>` | Arbitrary-width wrappers with `from_hex`, `to_hex`, `from_u64`/`from_i64`, `operator==`, and `operator<<` |
| `enum Op { Add, Sub }` | `enum class Op : uint8_t` | Sized to enum width, with `to_string` and `operator<<` |
| `struct AluReq { ... }` | `struct AluReq` | C++20 aggregate supporting designated initializers, `operator==`, and `operator<<` |
| `union Packet { Idle, Cmd(AluCmd), Err(Bits(3)) }` | `struct Packet` | `std::variant`-backed tagged union with `Tag` enum, static factories, `is_*`/`as_*`/`try_*`, `operator==`, and `operator<<` |
| `Option(T)` | `std::optional<T>` | `std::nullopt` for `.Invalid` and `T` for `.Valid(T)` |
| `Array(T, N)` / `Tuple(...)` | `std::array<T, N>` / `std::tuple<...>` | Recursive LSB-first bit packing and unpacking |

### Writing C++20 Tests

Include the generated header directly in any C++20 test executable (`-std=c++20`):

```cpp
#include "build/AluPipeline.test.hpp"
#include <cassert>

int main() {
  auto dut = TopDut::builder()
      .wave_on_failure()       // or .always_wave() / .never_wave()
      .also_vcd(true)          // also emit .vcd alongside .neowave
      .wave_dir("build/waves")
      .build();

  dut.set_req(AluReq{.op = AluOp::Add, .a = -120, .b = 350, .shamt = 0}).step();
  dut.set_req({.op = AluOp::Sub, .a = 42, .b = 42, .shamt = 0}).step();

  assert((dut.resp() == AluResp{.result = 230, .zero = false, .lt_signed = true}));

  dut.step();
  assert((dut.resp() == AluResp{.result = 0, .zero = true, .lt_signed = false}));

  // Export explicitly at any point, or access raw FastSim& via dut.raw_sim():
  dut.save_neowave("build/waves/manual.neowave");
  return 0;
}
```

### Namespacing Multiple DUTs (`--cpp-namespace`)

By default, generated user types and `<TopName>Dut` live in the global namespace while `FastSim`, `TraceSim`, and bit-packing helpers stay isolated inside `neo_test_detail_<TopName>`. When a single translation unit includes multiple `.test.hpp` headers (especially when multiple designs define `@top module Top`), pass `--cpp-namespace` (supporting nested namespaces such as `tb::alu`):

```bash
neo build examples/advanced/alu_pipeline/alu_pipeline.neo \
  --format cpp-test --cpp-namespace tb::alu --out build/Alu.test.hpp
neo build examples/advanced/fsm_handshake/fsm_handshake.neo \
  --format cpp-test --cpp-namespace tb::fsm --out build/Fsm.test.hpp
```

### Failure Replay and Environment Overrides

- **Automatic waveform replay**: `~<TopName>Dut()` detects stack unwinding (`std::uncaught_exceptions()`) as well as explicit `dut.mark_failed()` calls (for non-throwing test harnesses), replays the recorded stimulus log through unfused `TraceSim`, and writes `.neowave` (and optional `.vcd`).
- **Clocked assertions**: a failing `assert` inside `seq` throws `neo_test::AssertionError` (exposing `.cycle()` and `.assertion_message()`), or flushes the failure waveform and aborts when compiled with `-fno-exceptions`.
- **Naming and overrides**: when `.test_name(...)` is not specified and `std::source_location` is available, waveform filenames default to the calling function name inside `neo-waves/` (overridable via `NEO_WAVE`, `NEO_VCD`, and `NEO_WAVE_DIR`, just like `neo-test`).
- **Programmatic Rust API**: call `neo_sim::emit_cpp_bindings(&design, &CppBindgenOptions { namespace, include_trace, codegen_threads })` directly (`include_trace: false` omits `TraceSim` when failure replay is not needed).
