# Installation & CLI

Neo ships as a single command-line tool (`neo`) for creating projects, checking designs, generating hardware output, and running the editor language server.

## Prerequisites

To build `neo` from source you need:

- **Rust toolchain** (`rustc` and `cargo`)
- **Z3** (`libz3-dev`) and **libclang** (`libclang-dev`)
- **Clang 22+ with `libc++`** (`clang-22`, `libc++-22-dev`, `libc++abi-22-dev`) for compiling the embedded Dyno-IR C++ builder (`third_party/dyno` submodule)

On Ubuntu / Debian:

```bash
sudo apt-get update
sudo apt-get install libz3-dev libclang-dev clang-22 libc++-22-dev libc++abi-22-dev
```

### Optional Hardware Tooling

To simulate or synthesize Neo's generated output, you may also want:

- **Verilator** or **Icarus Verilog (`iverilog`)** for linting and simulating generated SystemVerilog (`--format sv`)
- **CIRCT (`firtool`)** for working with generated FIRRTL (`--format firrtl`)

## Building from Source

```bash
git clone https://github.com/nklayman/neo
cd neo
git submodule update --init third_party/dyno
cargo build --release --bin neo
```

The binary is built at `target/release/neo`. To install it into your Cargo `bin` directory:

```bash
cargo install --path crates/neo-cli
```

Verify the installation:

```bash
neo --help
```

## CLI Commands

### `neo init`

Create a starter project with a `neo.toml` manifest and `src/main.neo`:

```bash
neo init [path] [--force]
```

### `neo check`

Validate a file or project without generating hardware output. See [Static Validation](/language-reference/verification) for the full list of checks.

```bash
neo check [path] [options]
```

`path` is a `.neo` source file, a `neo.toml` manifest, or a project directory (defaults to `.`). When given a project, Neo checks the manifest's entry file and everything it imports (see [Projects & Imports](/guide/projects-and-imports)).

Options shared by `neo check` and `neo build`:

| Option | Description |
| --- | --- |
| `--root <dir>` | Override the source root used to resolve imports. |
| `--deny-warnings` | Exit with a non-zero code if any warnings are reported. |
| `--message-format human\|json` | Print diagnostics for people (default) or as newline-delimited JSON for CI and tooling. |
| `--color auto\|always\|never` | Control colored diagnostic output (default `auto`). |
| `--z3-timeout <ms>` | Time limit for each solver query, in milliseconds (default `2000`). |
| `--z3-rlimit <n>` | Optional resource limit for each solver query, for results that don't depend on machine speed. |

### `neo build`

Validate a design and, if there are no errors, compile it to hardware output:

```bash
neo build [path] [--format <format>] [--out <path>] [--top <module>] [--split-files] [options]
```

`neo build` accepts all of the `neo check` options above, plus:

| `--format` value | Default extension | Description |
| --- | --- | --- |
| `sv` (default) | `.sv` | Readable, synthesizable SystemVerilog |
| `firrtl` | `.fir` | FIRRTL circuit output (for CIRCT) |
| `dyno` | `.dyno` | Textual Dyno-IR (for [Dyno](https://github.com/dyno-ir/dyno)) |
| `sim` | `.sim.hpp` | Self-contained C++20 compiled hardware simulator |
| `rust-test` | `.sim.rs` | Type-safe Rust hardware types and `neo-test` DUT bindings |
| `ir` | `.neo.ir.json` | Concrete hardware IR in JSON format |
| `layout` | `.layout.json` | [Generated signal names and packed leaf paths, offsets and widths](/language-reference/code-generation#signal-layout-format-layout) |
| `rohd-stub` | `.rohd.dart` | Dart wrapper stubs for integrating with ROHD |

- `--out <path>`: Write output to a file, or into a directory (an existing directory, or any path ending in `/`) using a file named after the top module. Without `--out`, output goes to `stdout`.
- `--top <module>`: Build this module from the entry file instead of the `@top` modules.
- `--split-files`: With `--format sv` and a directory `--out`, write one `.sv` file per module.
- `--sim-no-fuse`: With `--format sim`, disable `SingleCycle` and `Dynamic` pipeline fusion (cycle-accurate reference mode keeping all internal pipeline registers).
- `--sim-trace`: With `--format sim`, include `.neowave` / `.vcd` waveform writers and state snapshot hooks.

See [Code Generation](/language-reference/code-generation) for details on each format.

Examples:

```bash
# Check a project directory containing neo.toml
neo check

# Emit SystemVerilog to stdout
neo build src/main.neo --format sv

# Emit FIRRTL to a file
neo build src/main.neo --format firrtl --out build/design.fir

# Emit Dyno-IR to a file
neo build src/main.neo --format dyno --out build/design.dyno

# Emit hardware IR as JSON
neo build src/main.neo --format ir --out build/design.neo.ir.json

# Emit C++20 simulator header with waveform tracing hooks
neo build src/main.neo --format sim --sim-trace --out build/design.sim.hpp

# Emit typed Rust unit-test bindings
neo build src/main.neo --format rust-test --out build/design.sim.rs

# Emit ROHD wrapper stubs
neo build src/main.neo --format rohd-stub --out build/design.rohd.dart
```

### `neo sim`

Compile and run a Neo design natively using `neo-sim` (compiled binaries are cached by source hash in `<temp>/neo-sim-cache`):

```bash
neo sim [path] [--top <module>] [--cycles <n>] [--reset-cycles <n>] [--clock <clk>] [--cxx <compiler>] [--wave <out.neowave>] [--vcd <out.vcd>] [--interactive]
```

- `--clock <clk>`: Clock domain to step in batch mode (defaults to the first clock domain).
- `--cxx <compiler>`: C++20 compiler to invoke (defaults to `clang++`, falling back to `c++`).
- Without `--wave` or `--vcd`, `neo sim` prints a decoded typed waveform table directly to `stdout`.
- With `--interactive`, `neo sim` starts an NDJSON stdin/stdout interactive session (`info`, `set`, `step`, `reset`, `goto` time-travel, `export`, `quit`) used by the VS Code live debugger.

### `neo wave`

Inspect a `.neowave` typed waveform in the terminal or convert it to standard IEEE-1364 `.vcd`:

```bash
neo wave trace.neowave [--start <cycle>] [--count <n>]
neo wave trace.neowave --to-vcd trace.vcd
```

See [Simulation, Waveforms & Rust Testing](/guide/simulation-and-testing) for details on `.neowave`, VS Code live debugging, and `neo-test`.

### `neo test`

Compile a design to SystemVerilog and run a self-checking bench with Icarus Verilog. Install `iverilog` and `vvp` on your path.

```bash
neo test examples/advanced/processor --tb examples/advanced/processor/tb.sv
```

Use `neo test [path] --tb <source.sv> [--tb <more.sv>] [--bench <root>] [--top <module>]`. The path defaults to the current project. All `neo check` options are available. Repeat `--tb` for additional sources such as [external module definitions](/language-reference/hardware-modules#external-modules). The simulation root defaults to `tb`. Use `--bench` to change it and `--top` to select a Neo module. Compiler and simulation failures produce a nonzero exit status. Use `$fatal` or a [clocked assertion](/language-reference/verification#clocked-properties) to fail a self-checking bench. Include a cycle limit when the design can stall. Neo removes its temporary compiler and simulation outputs at the end of the run.

### `neo lsp`

Start Neo's language server over stdio (`--stdio` is also accepted for LSP client compatibility):

```bash
neo lsp [--stdio]
```

Any editor with LSP support can run `neo lsp`. It provides:

- Live errors and warnings as you type, with links to related declarations or constraints
- Hover information for types, timings, reset defaults, and declarations
- Go to definition, find all references, and document highlights
- Rename symbol across files
- Hierarchical document symbols and workspace symbol search
- Inlay hints for inferred types and timings
- Context-aware completions and signature help for vector and collection methods. Register arrays offer `write(idx, value)` for use in `seq`. The checker suggests `select` or `write` if a hardware address appears in brackets.

### VS Code Extension

The extension in `vscode-extension/` (`neo-tooling`) bundles syntax highlighting, automatic `neo lsp` integration, a custom `.neowave` waveform viewer, live interactive simulation (**Neo: Start Interactive Simulation**), and inline signal value overlays inside `.neo` editors (**Neo: Clear Inline Simulation Values**, **Neo: Restart Language Server**).

Key extension settings:

- `neoTooling.binaryPath`: Path to the `neo` executable (defaults to `"neo"` on `PATH`).
- `neoTooling.options`: Initialization options object, e.g. `{"z3TimeoutMs": 5000, "z3Rlimit": 100000, "inlayHints": true}`.
- `neoTooling.enable` / `neoTooling.trace.server`: Enablement and JSON-RPC trace verbosity.
