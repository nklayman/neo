# neo

`neo` is a statically-checked hardware description language with symbolic Z3 parameter, bit-width, and pipeline-timing validation. It compiles `.neo` designs into a versioned Concrete Hardware IR (`neo-ir`), emitting synthesizable **SystemVerilog**, **FIRRTL 3.3.0** (for CIRCT / `firtool`), **Dyno-IR** (for [Dyno](https://github.com/dyno-ir/dyno)), or **ROHD** `ExternalSystemVerilogModule` interop stubs, and ships an integrated **LSP server**.

## Prerequisites
- Rust toolchain (`cargo` / `rustc`)
- Z3 development library and `libclang` (`sudo apt-get install libz3-dev libclang-dev` on Ubuntu/Debian)
- Clang 22+ with `libc++` (`clang-22 libc++-22-dev libc++abi-22-dev`) for building the embedded [Dyno](https://github.com/dyno-ir/dyno) C++ IR builder/printer (`third_party/dyno` git submodule; override compiler with `NEO_DYNO_CXX`)

## Building & Testing
```bash
git submodule update --init third_party/dyno
cargo test --workspace
cargo build --release --bin neo
```

## Processor example

The [32-bit processor](examples/advanced/processor/src/main.neo) uses register renaming, two issue ports, a reorder buffer and in-order retirement. The [guide](docs/guide/processor.md) explains the instruction set, decoded writes, memory and verification flow. Incomplete drivers are compile errors. Use `array[i]` for compile-time selection and `array.select(address)` or `array.write(address, value)` for hardware addresses.

```bash
cargo build --bin neo
target/debug/neo test examples/advanced/processor --tb examples/advanced/processor/tb.sv
python3 scripts/check-processor.py 4 6 8 16
```

Simulation uses Icarus Verilog. The size sweep also requires Verilator and Yosys.

## Language and tool updates

- [Complete assignment](docs/guide/modules.md#complete-assignments) is mandatory. The checker reports missing leaves and follows [reset dependencies](docs/language-reference/registers-and-resets.md) across module connections.
- [File-level bindings](docs/guide/projects-and-imports.md#file-level-bindings) share widths, options and types. [Masked cases](docs/guide/logic-values.md#masked-cases) decode disjoint instruction patterns.
- [Vector and arithmetic methods](docs/guide/bits-and-int.md) and [array operations](docs/guide/arrays-and-tuples.md) cover selection, arbitration, indexing and reductions.
- [Memory, external modules](docs/language-reference/hardware-modules.md) and [clocked properties](docs/language-reference/verification.md#clocked-properties) require the SystemVerilog backend. [Hardware IR version 4 and layout JSON](docs/language-reference/code-generation.md) expose implementation metadata and packed offsets.

## Usage
```bash
# Scaffold a new Neo project (neo.toml + src/main.neo)
cargo run --bin neo -- init my-project

# Type-, width-, and timing-check a file or neo.toml project
cargo run --bin neo -- check examples/simple/imports/src/main.neo
cargo run --bin neo -- check examples/advanced/alu_pipeline/alu_pipeline.neo --deny-warnings --message-format json

# Build SystemVerilog (default), FIRRTL 3.3.0, Dyno-IR, Concrete HW-IR JSON, or ROHD Dart stubs
cargo run --bin neo -- build examples/simple/imports/src/main.neo --format sv
cargo run --bin neo -- build examples/simple/imports/src/main.neo --format sv --split-files --out build/
cargo run --bin neo -- build examples/simple/imports/src/main.neo --format firrtl
cargo run --bin neo -- build examples/simple/imports/src/main.neo --format dyno
cargo run --bin neo -- build examples/simple/imports/src/main.neo --format ir
cargo run --bin neo -- build examples/simple/imports/src/main.neo --format rohd-stub

# Inspect packed signals or run a self-checking SystemVerilog bench
cargo run --bin neo -- build examples/advanced/processor --format layout --out layout.json
cargo run --bin neo -- test examples/advanced/processor --tb examples/advanced/processor/tb.sv

# Override @top selection or tune Z3 solver limits
cargo run --bin neo -- build examples/simple/imports/src/main.neo --top Top --z3-timeout 5000

# Start the Language Server (stdio JSON-RPC 2.0)
cargo run --bin neo -- lsp
```

## Workspace Crates
- `neo-diag`: Unified diagnostics, spans, and CLI rendering
- `neo-syntax`: UTF-8 lexer, partial-order precedence parser, and AST
- `neo-z3`: Safe RAII wrapper over `z3-sys`
- `neo-workspace`: `SourceProvider`, `neo.toml` manifests, module-path resolution, and incremental dependency graph
- `neo-check`: Unified symbolic type, width, timing, clock, assignability, and exhaustiveness checker
- `neo-ir`: Versioned post-monomorphization Concrete Hardware IR + verifier
- `neo-elab`: Compile-time evaluator and monomorphizer lowering to `neo-ir`
- `neo-sv`: IEEE 1800-2012/2017 SystemVerilog emitter + ROHD `ExternalSystemVerilogModule` stub generator
- `neo-firrtl`: FIRRTL 3.3.0 emitter with partial-LValue bit splitting
- `neo-dyno`: Dyno-IR (`.dyno`) backend built directly on [Dyno](https://github.com/dyno-ir/dyno)'s C++ `HWInstrBuilder`, `CheckPass`, and `HWCtxPrinter`
- `neo-lsp`: JSON-RPC 2.0 Language Server Protocol implementation
- `neo-cli`: Unified `neo` CLI driver
