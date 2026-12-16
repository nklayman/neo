# neo

`neo` is a statically-checked hardware description language with symbolic Z3 validation of parameters, bit widths, pipeline timing, clock domains, gated clocks, and reset coverage. It compiles `.neo` designs into a versioned Concrete Hardware IR (`neo-ir`), emitting synthesizable **SystemVerilog**, **FIRRTL 3.3.0** (for CIRCT / `firtool`), **Dyno-IR** (for [Dyno](https://github.com/dyno-ir/dyno)), **ROHD** `ExternalSystemVerilogModule` interop stubs, or a standalone **C++20 native simulator** (`neo-sim`, 10×–49× faster than Verilator on out-of-order CPUs and up to 60× faster on fused/gated pipelines), alongside typed `.neowave` waveforms, type-safe Rust unit tests (`neo-test`), an integrated **LSP server** + VS Code debugger, a WebAssembly browser playground, and a live browser **RV32IM Doom** demo.

## Installation

Install the latest prebuilt `neo` binary with automatic updates enabled:

```sh
# Linux, macOS, and Windows (Git Bash / WSL)
curl -fsSL https://raw.githubusercontent.com/nklayman/neo/main/install.sh | sh
```

```powershell
# Windows (PowerShell)
irm https://raw.githubusercontent.com/nklayman/neo/main/install.ps1 | iex
```

Manage updates anytime with `neo update` (`--check`, `--version <tag>`, `--auto on|off`), or see the [Installation & CLI guide](docs/guide/installation.md) for all installer options.

## Building from Source Prerequisites
- Rust toolchain (`cargo` / `rustc`)
- Z3 development library and `libclang` (`sudo apt-get install libz3-dev libclang-dev` on Ubuntu/Debian)
- Clang 22+ with `libc++` (`clang-22 libc++-22-dev libc++abi-22-dev`) for building the embedded [Dyno](https://github.com/dyno-ir/dyno) C++ IR builder/printer (`third_party/dyno` git submodule; override compiler with `NEO_DYNO_CXX`)
- Optional simulation & RTL tools: Icarus Verilog (`iverilog` / `vvp` for `neo test`), a C++20 compiler (`clang++` or `c++` for `neo sim` and `neo-test`), Verilator, and Yosys

## Building & Testing
```bash
git submodule update --init third_party/dyno
cargo test --workspace
cargo build --release --bin neo
```

## Key Highlights & Examples

- **[Out-of-Order Processor](examples/advanced/processor/src/main.neo)** ([guide](docs/guide/processor.md)): 32-bit core with register renaming, dual issue, reorder buffer, in-order retirement, byte-enabled `Ram`, and clocked assertions. Includes native-vs-Icarus cycle verification and ROB 4–32 Verilator benchmarks:
  ```bash
  cargo build --bin neo
  target/debug/neo test examples/advanced/processor --tb examples/advanced/processor/tb.sv
  python3 scripts/check-processor.py 4 6 8 16
  ```
- **[RV32IM Out-of-Order CPU & Doom](examples/advanced/riscv_cpu/src/main.neo)** ([guide](docs/guide/riscv-cpu.md)): 16-entry SoA ROB, `AgeArbiter`, 3-stage RV32M Mul/Div `FlushPipe`, BHT/RAS/iBTB branch predictors, and a bare-metal Doom WASM harness comparing `neo-sim` vs Verilator:
  ```bash
  target/debug/neo test examples/advanced/riscv_cpu --tb examples/advanced/riscv_cpu/tb.sv
  ./examples/advanced/riscv_cpu/doom/build-wasm.sh
  ```
- **[2-Stage Pipelined ALU](examples/advanced/alu_pipeline/alu_pipeline.neo)** & **[Sync FIFO](examples/advanced/sync_fifo/sync_fifo.neo)**: Showcase cycle-accurate `SingleCycle` pipelines, `clog2`, tagged `Option(T)` / `Decoupled(T, clk)` handshakes, and decoded register writes (`array.write` / `array.select`).
- **Symbolic Static Checks**: Parameterized modules, structs, unions, interfaces, and `for` generate loops are checked once for every allowed parameter configuration—catching width mismatches, [reset gaps](docs/guide/registers-and-resets.md), incomplete drivers, [clock-domain crossings](docs/guide/timing-and-clocks.md), and [loop collisions](docs/guide/parameterization.md#generate-loops-for) before simulation.
- **Native Simulation & Waveforms** ([guide](docs/guide/simulation-and-testing.md)): `neo-sim` emits standalone C++20 headers with gated-clock coalescing (`clk.gate(en)`), pipeline fusion, valid-guarded `Option(T)` skipping, and fused `run()` loops, paired with `.neowave` traces, `neo-test` panic-replay waveforms, and the [VS Code extension](vscode-extension/README.md).

## Usage
```bash
# Scaffold a new Neo project (neo.toml + src/main.neo)
cargo run --bin neo -- init my-project

# Type-, width-, timing-, reset-, and clock-check a file or neo.toml project
cargo run --bin neo -- check examples/simple/imports/src/main.neo
cargo run --bin neo -- check examples/advanced/alu_pipeline/alu_pipeline.neo --deny-warnings --message-format json

# Build SystemVerilog (default), FIRRTL 3.3.0, Dyno-IR, C++20 simulator, Rust test bindings, HW-IR JSON, layout JSON, or ROHD stubs
cargo run --bin neo -- build examples/simple/imports/src/main.neo --format sv
cargo run --bin neo -- build examples/simple/imports/src/main.neo --format sv --split-files --out build/
cargo run --bin neo -- build examples/simple/imports/src/main.neo --format firrtl
cargo run --bin neo -- build examples/simple/imports/src/main.neo --format dyno
cargo run --bin neo -- build examples/advanced/alu_pipeline/alu_pipeline.neo --format sim --sim-trace --out build/alu.sim.hpp
cargo run --bin neo -- build examples/advanced/alu_pipeline/alu_pipeline.neo --format rust-test --out build/alu.sim.rs
cargo run --bin neo -- build examples/simple/imports/src/main.neo --format ir
cargo run --bin neo -- build examples/advanced/processor --format layout --out layout.json
cargo run --bin neo -- build examples/simple/imports/src/main.neo --format rohd-stub

# Run native C++20 simulation and inspect/convert typed .neowave waveforms
cargo run --bin neo -- sim examples/advanced/alu_pipeline/alu_pipeline.neo --cycles 16 --wave build/alu.neowave
cargo run --bin neo -- wave build/alu.neowave --start 0 --count 16
cargo run --bin neo -- wave build/alu.neowave --to-vcd build/alu.vcd

# Run a self-checking SystemVerilog testbench with Icarus Verilog
cargo run --bin neo -- test examples/advanced/processor --tb examples/advanced/processor/tb.sv

# Override @top selection or tune Z3 solver limits
cargo run --bin neo -- build examples/simple/imports/src/main.neo --top Top --z3-timeout 5000

# Start the Language Server (stdio JSON-RPC 2.0)
cargo run --bin neo -- lsp
```

## Documentation

The full user guide, language reference, interactive browser playground, and live RV32IM Doom comparison live in [`docs/`](docs/index.md) (built with VitePress):

```bash
cd docs
npm install
npm run dev
```

## Workspace Crates
- `neo-diag`: Unified diagnostics, spans, and CLI rendering
- `neo-syntax`: UTF-8 lexer, partial-order precedence parser, and AST
- `neo-z3`: Safe RAII wrapper over `z3-sys`
- `neo-workspace`: `SourceProvider`, `neo.toml` manifests, module-path resolution, and incremental dependency graph
- `neo-check`: Unified symbolic type, width, timing, clock, assignability, reset, and exhaustiveness checker
- `neo-ir`: Versioned post-monomorphization Concrete Hardware IR (`schema_version = 4`) + verifier
- `neo-elab`: Compile-time evaluator and monomorphizer lowering to `neo-ir`
- `neo-sv`: IEEE 1800-2012/2017 SystemVerilog emitter + ROHD `ExternalSystemVerilogModule` stub generator
- `neo-firrtl`: FIRRTL 3.3.0 emitter with partial-LValue bit splitting
- `neo-dyno`: Dyno-IR (`.dyno`) backend built directly on [Dyno](https://github.com/dyno-ir/dyno)'s C++ `HWInstrBuilder`, `CheckPass`, and `HWCtxPrinter`
- `neo-sim`: Native C++20 compiled simulator emitter, pipeline fusion, `.neowave`/`.vcd` trace runtime, and Rust binding generator
- `neo-test`: Type-safe Rust unit-testing runtime with in-process `dlopen` simulation and automatic panic-triggered `.neowave`/`.vcd` replay
- `neo-test-macros`: `neo_test::neo_dut!` proc-macro generating Rust types and DUT handles from `.neo` files or inline RTL
- `neo-lsp`: JSON-RPC 2.0 Language Server Protocol implementation
- `neo-wasm`: In-memory compiler and LSP C-ABI facade for Emscripten WebAssembly (used by the browser playground)
- `neo-cli`: Unified `neo` CLI driver
