# Installation & CLI

Neo ships as a single command-line tool (`neo`) for creating projects, checking designs, generating hardware output, and running the editor language server.

## Quick Install

Install the latest prebuilt `neo` binary with a single command (all dependencies, including Z3 and the Dyno-IR C++ library, are bundled statically).

**Linux, macOS, and Windows (Git Bash / WSL):**

```sh
curl -fsSL https://neo-hdl.dev/install.sh | sh
```

**Windows (PowerShell):**

```powershell
irm https://neo-hdl.dev/install.ps1 | iex
```

The installer:

- Detects your OS and CPU architecture (`x86_64` / `aarch64` Linux, Apple Silicon / Intel macOS, `x86_64` / `aarch64` Windows)
- Verifies the download against `checksums.txt` (SHA-256)
- Installs `neo` into `~/.neo/bin` (or `%USERPROFILE%\.neo\bin` on Windows) and adds it to your `PATH`
- Enables automatic background updates

### Installer Options

Both installers support flags (`install.sh`) and environment variables to customize installation:

| Flag (`install.sh`) | Environment Variable | Description |
| --- | --- | --- |
| `--version <TAG>` | `NEO_VERSION` | Install a specific release tag (default: `latest`). |
| `--install-dir <DIR>` | `NEO_INSTALL_DIR` | Override the destination directory (default: `~/.neo/bin`). |
| `--state-dir <DIR>` | `NEO_STATE_DIR` | Override the update state directory (default: `~/.neo`). |
| `--no-modify-path` | `NEO_NO_MODIFY_PATH=1` | Skip modifying shell profile files or User `PATH`. |
| `--no-auto-update` | `NEO_NO_AUTO_UPDATE=1` | Disable automatic background updates after install. |

For example, to install a pinned version without modifying your shell profile:

```sh
curl -fsSL https://neo-hdl.dev/install.sh | sh -s -- --version v0.1.0 --no-modify-path
```

## Automatic Updates

Prebuilt `neo` binaries automatically check for new releases in the background at most once every 24 hours:

- The check spawns a detached background process so `neo` commands start with zero network latency.
- Downloads are SHA-256 verified against the release manifest and smoke-tested (`neo --version`) before replacing the installed binary atomically.
- Automatic checks are skipped in CI (`CI` environment variable set), when `NEO_NO_AUTO_UPDATE=1` is set, or when running local Cargo builds from `target/`.
- When a background update finishes, the next interactive terminal invocation prints a short notice to `stderr` (never in `neo lsp`, `--message-format json`, `--interactive`, or piped scripts).

Use [`neo update`](#neo-update) to check manually, install a specific version, or toggle automatic updates:

```bash
neo update --check
neo update
neo update --auto off
```

## Project-Specific Versions

You can pin a specific `neo` CLI version for a repository or individual project using `neo.toml`, a `.neo-version` file, or the `NEO_VERSION` environment variable:

1. **In `neo.toml`**:
   ```toml
   [project]
   neo = "0.2.0"
   root = "src"
   entry = "src/main.neo"
   ```
2. **In `.neo-version`** (at a project or monorepo root, blank lines and `#` comments allowed):
   ```text
   0.2.0
   ```
3. **Via environment variable** (highest precedence):
   ```bash
   NEO_VERSION=0.2.0 neo build
   ```

When you run `neo` (`check`, `build`, `sim`, `test`, `wave`, `--version`, or `neo lsp` from an editor such as VS Code), `neo` walks upward from the target path (or current directory) to find the nearest version pin:

- Precedence order: `NEO_VERSION` -> nearest `.neo-version` -> nearest `neo.toml` `[project].neo` -> global `neo` binary.
- If the pinned version is not already cached in `~/.neo/versions/v<version>/` (or `%USERPROFILE%\.neo\versions\v<version>\`), `neo` downloads, SHA-256 verifies, caches it automatically, and delegates execution to it.
- Cached pinned binaries do not auto-update themselves, while your global `neo` binary continues tracking the latest release (and `neo update` always manages the global binary).
- Set `NEO_VERSION=system` or `NEO_NO_TOOLCHAIN=1` to bypass project version pins temporarily.

## Building from Source

### Prerequisites

You only need these dependencies if you are compiling `neo` from source (prebuilt binaries from the quick installer are self-contained):

- **Rust toolchain** (`rustc` and `cargo`)
- **Z3** (`libz3-dev`) and **libclang** (`libclang-dev`)

On Ubuntu / Debian:

```bash
sudo apt-get update
sudo apt-get install libz3-dev libclang-dev
```

```bash
git clone https://github.com/nklayman/neo
cd neo
cargo build --release --bin neo
```

The binary is built at `target/release/neo`. To install it into your Cargo `bin` directory:

```bash
cargo install --path crates/neo-cli
```

To enable optional Dyno-IR emission (`--format dyno`, bundled in prebuilt releases) when building from source, initialize the `third_party/dyno` submodule, install Clang 22+ with `libc++` (`clang-22`, `libc++-22-dev`, `libc++abi-22-dev`; set `NEO_DYNO_CXX` to override), and pass `--features dyno`:

```bash
git submodule update --init third_party/dyno
cargo build --release -p neo-cli --features dyno --bin neo
# or: cargo install --path crates/neo-cli --features dyno
```

Verify the installation:

```bash
neo --help
```

### Optional Hardware Tooling

To simulate or synthesize Neo's generated output, you may also want:

- **Verilator** or **Icarus Verilog (`iverilog`)** for linting and simulating generated SystemVerilog (`--format sv`)
- **CIRCT (`firtool`)** for working with generated FIRRTL (`--format firrtl`)
- **Clang (NVPTX target)** and the **NVIDIA GPU driver (`libcuda.so.1`)** for compiling and running `--format sim-gpu` headers (no CUDA Toolkit required)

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
| `dyno` | `.dyno` | Textual Dyno-IR (for [Dyno](https://github.com/dyno-ir/dyno); bundled in prebuilt binaries, opt-in via `--features dyno` when building from source) |
| `sim` | `.sim.hpp` | Self-contained C++20 compiled hardware simulator |
| `sim-gpu` | `.gpu.hpp` | Self-contained GPU simulator header (NVIDIA PTX and `libcuda.so.1` host driver) |
| `rust-test` | `.sim.rs` | Type-safe Rust hardware types and `neo-test` DUT bindings |
| `cpp-test` | `.test.hpp` | Self-contained C++20 header with typed hardware wrappers and `<Top>Dut` |
| `ir` | `.neo.ir.json` | Concrete hardware IR in JSON format |
| `layout` | `.layout.json` | [Generated signal names and packed leaf paths, offsets and widths](/language-reference/code-generation#signal-layout-format-layout) |
| `rohd-stub` | `.rohd.dart` | Dart wrapper stubs for integrating with ROHD |

- `--out <path>`: Write output to a file, or into a directory (an existing directory, or any path ending in `/`) using a file named after the top module. Without `--out`, output goes to `stdout`.
- `--top <module>`: Build this module from the entry file instead of the `@top` modules.
- `--split-files`: With `--format sv` and a directory `--out`, write one `.sv` file per module.
- `--sim-no-fuse`: With `--format sim` or `--format sim-gpu`, disable `SingleCycle` and `Dynamic` pipeline fusion (cycle-accurate reference mode keeping all internal pipeline registers).
- `--sim-trace`: With `--format sim`, include `.neowave` / `.vcd` waveform writers and state snapshot hooks (rejected with `--format sim-gpu` and `--format cpp-test`).
- `--sim-threads <N>`: With `--format sim` (and without `--sim-trace`), target CPU thread count `N >= 1` for multicore C++20 simulation (default `1`, single-threaded with zero threading runtime). A single design instance is split across threads only when the predicted speedup outweighs the cost of synchronizing every cycle, so small and single-core designs keep running on one thread.
- `--cpp-namespace <NAMESPACE>`: With `--format cpp-test`, wrap generated C++20 types and `<Top>Dut` in `<NAMESPACE>` (supports nested `a::b` namespaces).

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

# Emit multicore C++20 simulator header (4 worker threads; compile with -pthread)
neo build src/main.neo --format sim --sim-threads 4 --out build/design.sim.hpp

# Emit GPU simulator header (NVIDIA PTX + libcuda.so.1 host driver)
neo build src/main.neo --format sim-gpu --out build/design.gpu.hpp

# Emit typed Rust unit-test bindings
neo build src/main.neo --format rust-test --out build/design.sim.rs

# Emit typed C++20 unit-test header (optionally inside a namespace)
neo build src/main.neo --format cpp-test --cpp-namespace tb --out build/design.test.hpp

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

See [Simulation, Waveforms & Typed Testing](/guide/simulation-and-testing) for details on `.neowave`, VS Code live debugging, `neo-test`, and `--format cpp-test`.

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

### `neo update`

Update the installed `neo` binary to the latest GitHub release or configure automatic background updates:

```bash
neo update [--check] [--version <TAG>] [--force] [--quiet] [--auto on|off]
```

- `--check`: Check whether a newer release is available without modifying the installed binary.
- `--version <TAG>`: Install a specific release tag or version (for example `v0.2.0` or `0.2.0`).
- `--force`: Reinstall even if already running the target version.
- `--quiet`: Suppress non-error status output.
- `--auto on|off`: Enable or disable automatic 24-hour background updates (also disable temporarily with `NEO_NO_AUTO_UPDATE=1`).

### VS Code Extension

The extension in `vscode-extension/` (`neo-tooling`) bundles syntax highlighting, automatic `neo lsp` integration, a custom `.neowave` waveform viewer, live interactive simulation (**Neo: Start Interactive Simulation**), and inline signal value overlays inside `.neo` editors (**Neo: Clear Inline Simulation Values**, **Neo: Restart Language Server**).

Key extension settings:

- `neoTooling.binaryPath`: Path to the `neo` executable (defaults to `"neo"` on `PATH`).
- `neoTooling.options`: Initialization options object, e.g. `{"z3TimeoutMs": 5000, "z3Rlimit": 100000, "inlayHints": true}`.
- `neoTooling.enable` / `neoTooling.trace.server`: Enablement and JSON-RPC trace verbosity.
