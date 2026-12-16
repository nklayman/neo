# Simulation, Waveforms & Rust Testing

Because Neo knows every signal's exact hardware type, clock domain, and `SingleCycle` pipeline stage at compile time, it doesn't stop at emitting SystemVerilog — it ships with a **native compiled C++20 simulator** (`neo-sim`), a **rich typed waveform format** (`.neowave` + IEEE-1364 `.vcd` export), an **interactive VS Code debugger**, and a **type-safe Rust unit-testing library** (`neo-test`).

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

The simulator evaluates [clocked assertions](/language-reference/verification#clocked-properties) before updating state, on the clock named by the enclosing `seq`. It skips checks during reset and in inactive branches. On failure, `neo sim` reports the Neo source location and message and exits with a nonzero status. Interactive stepping reports an error and keeps the last successful state. In `neo-test`, a clocked assertion triggers a Rust panic and follows the configured waveform replay policy.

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
