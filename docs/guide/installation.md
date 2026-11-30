# Installation & CLI

Neo ships as a single command-line tool (`neo`) for creating projects, checking designs, generating hardware output, and running the editor language server.

## Prerequisites

To build `neo` from source you need:

- **Rust toolchain** (`rustc` and `cargo`)
- **Z3** (`libz3-dev`) and **libclang** (`libclang-dev`)

On Ubuntu / Debian:

```bash
sudo apt-get update
sudo apt-get install libz3-dev libclang-dev
```

### Optional Hardware Tooling

To simulate or synthesize Neo's generated output, you may also want:

- **Verilator** or **Icarus Verilog (`iverilog`)** for linting and simulating generated SystemVerilog (`--format sv`)
- **CIRCT (`firtool`)** for working with generated FIRRTL (`--format firrtl`)

## Building from Source

```bash
git clone https://github.com/nklayman/neo
cd neo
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

Verify a file or project (types, bit widths, bounds, timing, clock domains, assignments, and exhaustiveness) without generating hardware output:

```bash
neo check [path] [--root <dir>] [--deny-warnings] [--color auto|always|never]
```

- `path`: A `.neo` source file, a `neo.toml` manifest, or a project directory (defaults to `.`).
- `--root <dir>`: Overrides the source root directory used to resolve imports.
- `--deny-warnings`: Treat warnings as errors.

### `neo build`

Verify a design and compile it to hardware output:

```bash
neo build [path] [--root <dir>] [--format sv|firrtl|ir|rohd-stub] [--out <path>] [--top <module>] [--split-files]
```

| `--format` value | Default extension | Description |
| --- | --- | --- |
| `sv` (default) | `.sv` | Readable, synthesizable SystemVerilog |
| `firrtl` | `.fir` | FIRRTL circuit output (for CIRCT) |
| `ir` | `.neo.ir.json` | Concrete hardware IR in JSON format |
| `rohd-stub` | `.rohd.dart` | Dart wrapper stubs for integrating with ROHD |

- `--out <path>`: Writes output to a file, or into a directory (naming the file after the top module). When omitted, output is printed to `stdout`.
- `--top <module>`: Compiles a specific module in the entry file as the top module instead of `@top`.
- `--split-files`: With `--format sv --out <dir>`, writes one `.sv` file per module.

Examples:

```bash
# Check a project directory containing neo.toml
neo check

# Emit SystemVerilog to stdout
neo build src/main.neo --format sv

# Emit FIRRTL to a file
neo build src/main.neo --format firrtl --out build/design.fir

# Emit hardware IR as JSON
neo build src/main.neo --format ir --out build/design.neo.ir.json

# Emit ROHD wrapper stubs
neo build src/main.neo --format rohd-stub --out build/design.rohd.dart
```

### `neo lsp`

Starts Neo's language server for editor integration:

```bash
neo lsp
```

The VS Code extension starts `neo lsp` automatically and provides:

- Live errors and warnings as you type, with links to related declarations or constraints
- Hover information for types, timings, and declarations
- Go to definition
- Find all references
- Document outline
- Context-aware completions
