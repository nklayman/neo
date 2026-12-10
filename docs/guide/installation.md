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
| `ir` | `.neo.ir.json` | Concrete hardware IR in JSON format |
| `rohd-stub` | `.rohd.dart` | Dart wrapper stubs for integrating with ROHD |

- `--out <path>`: Write output to a file, or into a directory (an existing directory, or any path ending in `/`) using a file named after the top module. Without `--out`, output goes to `stdout`.
- `--top <module>`: Build this module from the entry file instead of the `@top` modules.
- `--split-files`: With `--format sv` and a directory `--out`, write one `.sv` file per module.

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

# Emit ROHD wrapper stubs
neo build src/main.neo --format rohd-stub --out build/design.rohd.dart
```

### `neo lsp`

Start Neo's language server (over stdio) for editor integration:

```bash
neo lsp
```

The VS Code extension starts `neo lsp` automatically. Any editor with LSP support can use it too. It provides:

- Live errors and warnings as you type, with links to related declarations or constraints
- Hover information for types, timings, and declarations
- Go to definition
- Find all references
- Document outline
- Context-aware completions
