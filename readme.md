# neo

`neo` is a statically-checked hardware description language with symbolic Z3 parameter, bit-width, and pipeline-timing verification. It compiles `.neo` designs into a versioned Concrete Hardware IR (`neo-ir`), emitting synthesizable **SystemVerilog**, **FIRRTL 3.3.0** (for CIRCT / `firtool`), or **ROHD** `ExternalSystemVerilogModule` interop stubs, and ships an integrated **LSP server**.

## Prerequisites
- Rust toolchain (`cargo` / `rustc`)
- Z3 development library and `libclang` (`sudo apt-get install libz3-dev libclang-dev` on Ubuntu/Debian)

## Building & Testing
```bash
cargo test --workspace
cargo build --release --bin neo
```

## Usage
```bash
# Type-, width-, and timing-check a file or neo.toml project
cargo run --bin neo -- check examples/simple/imports/src/main.neo

# Build SystemVerilog (default), FIRRTL 3.3.0, Concrete HW-IR JSON, or ROHD Dart stubs
cargo run --bin neo -- build examples/simple/imports/src/main.neo --format sv
cargo run --bin neo -- build examples/simple/imports/src/main.neo --format firrtl
cargo run --bin neo -- build examples/simple/imports/src/main.neo --format ir
cargo run --bin neo -- build examples/simple/imports/src/main.neo --format rohd-stub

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
- `neo-cli`: Unified `neo` CLI and LSP server
