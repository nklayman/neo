<p align="center">
  <img src="docs/public/logo.svg" alt="" width="72" height="72" />
</p>

<h1 align="center">Neo</h1>

<p align="center"><strong>A modern HDL for building hardware you can trust</strong></p>

<p align="center">
  <a href="https://neo-hdl.dev">Website</a> ·
  <a href="https://neo-hdl.dev/guide/">Guide</a> ·
  <a href="https://neo-hdl.dev/language-reference/">Language Reference</a> ·
  <a href="https://neo-hdl.dev/playground">Playground</a> ·
  <a href="https://neo-hdl.dev/doom">Doom Demo</a> ·
  <a href="https://neo-hdl.dev/guide/comparison">Comparison With Other HDLs</a>
</p>

Neo is a standalone hardware description language for writing safe, parameterized RTL. A symbolic Z3 checker validates every parameterized module once for **every** valid set of parameters, catching width, timing, clock-domain, and reset bugs as you type. Neo then compiles the design to readable SystemVerilog, FIRRTL, or a native C++20 simulator.

```neo
@top
module PipelinedAdd(t: Timing) {
  input a(t): Int(32);
  input b(t): Int(32);
  output reg sum(t + 1): Int(32);
} {
  seq t.clock {
    sum = a + b;
  }
}
```

```sh
neo build main.neo --format sv --out PipelinedAdd.sv
```

## Why Neo?

- **Validate parameterized designs up front.** Modules, structs, unions, and interfaces are checked against all parameter values that satisfy their constraints. Width mismatches, underflows, division by zero, out-of-bounds indexing, and generate-loop driver collisions are reported where the declaration is written, not where it happens to be instantiated.
- **Cycle-accurate timing and clock domains.** Signals carry their cycle timing (`t`, `t + 1`, `Dynamic(clk)`) and clock domain in their types, so pipeline misalignment and accidental clock-domain crossings are compile errors. This includes stallable pipelines on gated clocks (`clk.gate(en)`).
- **Latch-free, reset-checked 2-state RTL.** No `x` or `z`. Neo enforces complete drivers and exhaustive matches, prevents inferred latches in `comb`, and requires resets on control registers without forcing reset fanout onto wide datapaths.
- **Readable output, no lock-in.** Emit synthesizable **SystemVerilog**, **FIRRTL 3.3.0** (for CIRCT), **Dyno-IR**, versioned hardware IR JSON, signal layout JSON, or **ROHD** wrapper stubs. Module hierarchy, reset policies, and signal names are preserved.
- **Fast native simulation and typed tests.** `neo-sim` compiles designs to standalone C++ simulators that run up to **20× faster than Verilator** on a single core, and to NVIDIA GPU kernels (`--format sim-gpu`) that run thousands of CPU instances up to **377× faster** than Verilator spread across 8 cores. Waveforms are typed `.neowave` traces, and typed unit tests can be written in Rust (`neo-test`) or C++20 (`--format cpp-test`).
- **Editor support built in.** `neo lsp` provides live diagnostics, hovers, go-to-definition, rename, and inlay hints. The VS Code extension adds a typed waveform viewer and a live interactive simulator.

### Bugs Neo catches before you simulate

This bank swizzle works for every power of two, so typical tests miss the bug. When `n` is a multiple of 3, two iterations drive the same output. Neo checks every valid `n` and reports a concrete colliding pair:

```neo
module BankSwizzle(T: LogicType, n: UInt, t: Timing)
where n >= 2 {
  input inp(t): Array(T, n);
  output out(t): Array(T, n);
} {
  for i in 0..n {
    assign out[(i * 3) % n] = inp[i];
  }
}
```

```text
error[multi_assignment]: Signal `out[3 * i % n]` may be assigned by multiple iterations of `for` loop.
 --> main.neo:6:3
  |
6 |   for i in 0..n {
  |   ^^^^^^^^^^^^^^^
  = note: for example, when `n = 3`, `i = 1`, `i' = 2`
```

Unreset control registers, forgotten handshake signals, and clock-domain crossings get the same treatment. See [Static Validation](https://neo-hdl.dev/language-reference/verification) for the full list of checks.

## Installation

Install the latest prebuilt `neo` binary. Z3 and Dyno are statically bundled, so there's nothing else to install.

```sh
# Linux, macOS, and Windows (Git Bash / WSL)
curl -fsSL https://neo-hdl.dev/install.sh | sh
```

```powershell
# Windows (PowerShell)
irm https://neo-hdl.dev/install.ps1 | iex
```

The installer puts `neo` in `~/.neo/bin`, adds it to your `PATH`, and turns on automatic background updates. Run `neo update` to update manually (`--check`, `--version <tag>`, `--auto on|off`). Projects can pin a CLI version in `neo.toml` or a `.neo-version` file. See [Installation & CLI](https://neo-hdl.dev/guide/installation) for installer options and version pinning.

You can also try Neo without installing anything in the [browser playground](https://neo-hdl.dev/playground).

## Quick Start

```sh
neo init my-project && cd my-project   # neo.toml + src/main.neo
neo check                              # validate types, widths, timing, clocks, and resets
neo build --format sv --out build/     # emit SystemVerilog
neo sim --cycles 16                    # simulate natively and print a typed waveform table
```

## CLI Overview

| Command | Description |
| --- | --- |
| `neo init [path]` | Create a project with a `neo.toml` manifest and `src/main.neo`. |
| `neo check [path]` | Validate a file or project without generating output. |
| `neo build [path] --format <fmt>` | Validate, then compile to hardware output (see below). |
| `neo sim [path]` | Compile and run a native C++20 simulation, optionally writing `.neowave` / `.vcd` traces or starting an interactive session. |
| `neo wave <trace.neowave>` | Print a typed waveform in the terminal or convert it to `.vcd`. |
| `neo test [path] --tb <bench.sv>` | Run a self-checking SystemVerilog testbench with Icarus Verilog. |
| `neo lsp` | Start the language server over stdio. |
| `neo update` | Update the installed binary or configure automatic updates. |

`neo check` and `neo build` accept `--deny-warnings`, `--message-format json` for CI, and `--z3-timeout <ms>` / `--z3-rlimit <n>` to tune solver limits.

### Output formats

| `--format` | Output |
| --- | --- |
| `sv` (default) | Readable, synthesizable SystemVerilog (`--split-files` for one file per module) |
| `firrtl` | FIRRTL 3.3.0 for CIRCT / `firtool` |
| `dyno` | Textual [Dyno](https://github.com/dyno-ir/dyno) IR (prebuilt binaries, or source builds with `--features dyno`) |
| `sim` | Self-contained C++20 simulator header (`--sim-trace` adds waveform hooks, `--sim-threads <N>` enables CPU multicore) |
| `sim-gpu` | Self-contained GPU simulator header (`.gpu.hpp`, NVIDIA PTX via Clang and `libcuda.so.1`) |
| `rust-test` | Typed Rust bindings for `neo-test` |
| `cpp-test` | Self-contained C++20 typed testbench header (`.test.hpp`, optional `--cpp-namespace`) |
| `ir` | Concrete hardware IR as JSON |
| `layout` | Generated signal names with packed leaf paths, offsets, and widths |
| `rohd-stub` | Dart wrapper stubs for [ROHD](https://intel.github.io/rohd-website/) |

See [Code Generation](https://neo-hdl.dev/language-reference/code-generation) for details on each format.

## Simulation & Testing

Neo knows every clock domain, reset policy, array layout, and pipeline stage at compile time, so `neo-sim` compiles designs directly to compact C++20 headers. It skips Verilator's multi-pass settle loops and bit-flattening overhead, fuses `SingleCycle` pipeline stages, coalesces gated clocks, and skips idle `Option(T)` cycles. The headers build in under a second and match Verilator bit-for-bit.

```sh
neo sim design.neo --cycles 1000 --wave build/trace.neowave
neo wave build/trace.neowave --start 0 --count 16
neo wave build/trace.neowave --to-vcd build/trace.vcd
```

`neo-test` and `--format cpp-test` generate Rust and C++20 types that mirror your structs, enums, and tagged unions, so you can unit-test hardware with typed DUT handles (`<Top>Dut`). When a test or assertion fails, both replay the stimulus and write a typed waveform of the failure. See [Simulation, Waveforms & Typed Testing](https://neo-hdl.dev/guide/simulation-and-testing).

For high-throughput swarm verification and time-parallel pipeline batches, `neo build --format sim-gpu` emits a freestanding `.gpu.hpp` header using coalesced 32-lane warp tiles (`AoSoA-32`) and native 32-bit `BitVec` limbs, compiling to NVIDIA PTX with Clang and loading `libcuda.so.1` dynamically without the CUDA Toolkit. See [GPU Simulation](https://neo-hdl.dev/guide/simulation-and-testing#gpu-simulation-format-sim-gpu).

## Editor Support

Any LSP-capable editor can run `neo lsp`. The [VS Code extension](vscode-extension/README.md) adds syntax highlighting, automatic language server setup, a `.neowave` waveform viewer that decodes structs, enums, and unions, and a live interactive simulator that shows signal values inline in your source.

## Examples

| Example | Highlights |
| --- | --- |
| [Out-of-order processor](examples/advanced/processor/src/main.neo) | 32-bit core with register renaming, dual issue, a reorder buffer, and clocked assertions. [Guide](https://neo-hdl.dev/guide/processor) |
| [RV32IM CPU & Doom](examples/advanced/riscv_cpu/src/main.neo) | Out-of-order RISC-V core with branch prediction and a pipelined multiply/divide unit that runs Doom. [Guide](https://neo-hdl.dev/guide/riscv-cpu) · [Live demo](https://neo-hdl.dev/doom) |
| [Pipelined ALU](examples/advanced/alu_pipeline/alu_pipeline.neo) | Two-stage cycle-timed pipeline (`t -> t + 2`) with generic structs and enums |
| [Sync FIFO](examples/advanced/sync_fifo/sync_fifo.neo) | `Decoupled` ready/valid handshakes and register arrays |
| [Multi-clock](examples/advanced/multi_clock/multi_clock.neo) | Explicit clock domains |
| [`examples/simple`](examples/simple) | Small, focused examples of each language feature |

```sh
neo test examples/advanced/processor --tb examples/advanced/processor/tb.sv
neo sim examples/advanced/alu_pipeline/alu_pipeline.neo --cycles 16
```

## Documentation

The [guide](https://neo-hdl.dev/guide/) walks through the language, starting with [Modules](https://neo-hdl.dev/guide/modules), [Timing & Clock Domains](https://neo-hdl.dev/guide/timing-and-clocks), and [Registers & Resets](https://neo-hdl.dev/guide/registers-and-resets). The [language reference](https://neo-hdl.dev/language-reference/) covers exact bit layouts and static check rules. If you're coming from SystemVerilog, Chisel, ROHD, or Filament, start with [Comparison With Other HDLs](https://neo-hdl.dev/guide/comparison).

Full documentation lives at [neo-hdl.dev](https://neo-hdl.dev). The site, playground, and Doom demo are built with VitePress from [`docs/`](docs). To run it locally:

```sh
cd docs
npm install
npm run dev
```

## Building From Source

Prerequisites:

- Rust toolchain (`rustc` and `cargo`)
- Z3 and libclang (`libz3-dev`, `libclang-dev`)

```sh
git clone https://github.com/nklayman/neo
cd neo
cargo build --release --bin neo      # binary at target/release/neo
cargo test --workspace
```

Optional Dyno-IR support (`--format dyno`, bundled in prebuilt releases) is gated behind the `dyno` Cargo feature. It requires the `third_party/dyno` git submodule and Clang 22+ with `libc++` (`clang-22`, `libc++-22-dev`, `libc++abi-22-dev`; set `NEO_DYNO_CXX` to override the compiler):

```sh
git submodule update --init third_party/dyno
cargo build --release -p neo-cli --features dyno --bin neo
cargo test --workspace --all-features
```

Optional tools: a C++20 compiler (`clang++` or `c++`) for `neo sim`, `neo-test`, and `--format cpp-test`, Clang with the NVPTX target and the NVIDIA driver (`libcuda.so.1`) for `--format sim-gpu`, Icarus Verilog (`iverilog`, `vvp`) for `neo test`, and Verilator, Yosys, or CIRCT (`firtool`) for working with generated output.

### Workspace crates

| Crate | Purpose |
| --- | --- |
| `neo-cli` | The `neo` command-line driver |
| `neo-syntax` | Lexer, parser, and AST |
| `neo-diag` | Diagnostics, spans, and terminal rendering |
| `neo-workspace` | `neo.toml` manifests, module resolution, and the incremental dependency graph |
| `neo-check` | Symbolic type, width, timing, clock, reset, and exhaustiveness checker |
| `neo-z3` | Safe wrapper over `z3-sys` |
| `neo-elab` | Compile-time evaluation and monomorphization into `neo-ir` |
| `neo-ir` | Versioned concrete hardware IR and verifier |
| `neo-sv` | SystemVerilog emitter and ROHD stub generator |
| `neo-firrtl` | FIRRTL 3.3.0 emitter |
| `neo-dyno` | Optional Dyno-IR backend built on Dyno's C++ builder (`--features dyno`) |
| `neo-sim` | CPU and GPU C++20 simulator emitters, `.neowave` / `.vcd` trace runtime, and Rust/C++20 test binding generators |
| `neo-test` / `neo-test-macros` | Rust unit-testing runtime and the `neo_dut!` macro |
| `neo-lsp` | Language server |
| `neo-wasm` | WebAssembly build of the compiler and language server for the browser playground |
