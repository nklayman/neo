# Code Generation

When validation passes with no errors, `neo build` specializes your parameterized design and emits the chosen output format. See [`neo build`](/guide/installation#neo-build) for command-line options.

## Specialization & Lowering

1. **Entry points**: Neo builds all `@top` modules in the entry file (or the single module named by `--top`). `@top` modules can only take `Timing` and `Clock` parameters.
2. **Parameter specialization**: Each submodule instantiation is evaluated with concrete arguments. Instantiations with the same arguments share one generated module; different arguments produce separate modules, named deterministically.
3. **Bit-vector flattening (LSB-first)**: Composite types are lowered into packed bit vectors with deterministic layouts:
   - `Struct`, `Tuple`, and `Array` pack **LSB-first** (the first field, `.0`, or `[0]` starts at bit `0`).
   - `Union` and `Option(T)` pack as **`[data (MSB), tag (LSB)]`**.
   - Interface ports flatten into `<interface>_<field>` ports with matching directions.
4. **Clock ports**: Each clock a module uses (in a `seq` block, a `Reg(...)`, or a submodule that uses it) becomes a clock input port: `clk` for a `clk: Clock` parameter and `t_clk` for the clock of a `t: Timing` parameter. Parameters whose clocks a `where` clause makes equal share one port, named after the first. Clock ports come first, in parameter order. Purely combinational modules get no clock port. Each instance's clock ports are connected to the caller's clocks for those parameters.
5. **Reset ports and reset logic**: A clock with a reset gets a reset input port next to its clock port (`clk_rst`, active high; `@top` may declare `clk_rst_n`, active low, inverted at the port). Modules are specialized per reset kind of each clock. Reset registers go in their own `always_ff` with `if (rst)` (synchronous) or `posedge rst` in the sensitivity list (asynchronous); unreset registers on the same clock get a separate block. See [Registers & Resets](/language-reference/registers-and-resets#code-generation).
6. **Zero-width signals**: `Bits(0)`, `Int(0)`, and other zero-width values are left out of the generated hardware.

## Output Formats

### SystemVerilog (`--format sv`, default)

Emits clean, readable, synthesizable SystemVerilog (`.sv`):

- Keeps the module hierarchy, port names, and local signal names (renaming only to avoid SystemVerilog keywords).
- Uses `assign`, `always_comb`, and `always_ff @(posedge <clk>)`.
- Uses `$signed(...)` for signed comparisons and `>>>`.

### FIRRTL (`--format firrtl`)

Emits FIRRTL (`.fir`) ready for CIRCT (`firtool`):

- Assignments to parts of a signal (struct fields, array elements, bit slices) are combined into whole-signal connections, since FIRRTL requires them.
- Clocks become FIRRTL `Clock`s, `seq` blocks become registers, and `comb` blocks become `when`/`else` logic.

### Dyno-IR (`--format dyno`)

Emits textual [Dyno-IR](https://github.com/dyno-ir/dyno) (`.dyno`) targeting Dyno's `core`, `op`, and `hw` dialects:

- Emits modules in topological order (`MODULE_DEF`, `INPUT_REGISTER_DEF`, `OUTPUT_REGISTER_DEF`, `REGISTER_DEF`, `TRIGGER_DEF`, `INSTANCE`).
- Lowers continuous assigns and `comb` blocks to `COMB_PROCESS_DEF` with `STORE`, `IF`, and `SWITCH`/`CASE`, and lowers `seq` blocks (with sync or async resets) to `SEQ_PROCESS_DEF` with `STORE_DEFER`.
- Preserves structured control flow, bit-slice `LOAD`/`STORE` offsets, and exact operand width invariants expected by Dyno's `CheckPass` and synthesis pipeline (`dyno-opt`).

### Native C++20 Simulator (`--format sim`)

Emits a self-contained C++20 simulator header (`.sim.hpp`) with zero external dependencies:

- Exploits compile-time clock domains to emit per-clock stepping methods (`step_<clk>()`, `step_<clk>_reset()`, `step_<clk>_checked()`) with reset checks hoisted out of the steady-state hot path.
- Independently re-verifies `SingleCycle` pipeline islands stage-by-stage and fuses pure feed-forward chains (depth $\ge 2$) into stateless kernels plus compact output ring buffers, unlocking time-parallel SIMD batch loops (`step_batch` / `step_batch_soa`) and multi-island super-stepping.
- Supports `--sim-no-fuse` (cycle-accurate unfused reference mode) and `--sim-trace` (adds `.neowave` / `.vcd` waveform writers and POD state snapshots).

### Typed Rust Test Bindings (`--format rust-test`)

Emits a self-contained Rust module (`.sim.rs`) compatible with the `neo-test` crate:

- Generates Rust `enum`, `struct`, tagged `enum` (for Neo `union`s), `HwOption<T>` (for `Option(T)`), and `WideBits<W>` / `WideInt<W>` types with bit-exact LSB-first packing/unpacking.
- Embeds a dual `FastSim` + `TraceSim` C++20 C-ABI wrapper supporting zero-overhead fast execution on passing tests and automatic panic-triggered `.neowave` / `.vcd` replay on test failure.

See [Simulation, Waveforms & Rust Testing](/guide/simulation-and-testing) for full usage examples.

### Hardware IR (`--format ir`)

Writes the fully specialized hardware as JSON (`.neo.ir.json`), for custom analysis scripts and other tooling.

### ROHD Stubs (`--format rohd-stub`)

For teams using [Intel's ROHD](https://intel.github.io/rohd-website/) for simulation or system integration, `--format rohd-stub` generates a Dart wrapper class (`.rohd.dart`) for every `@top` module:

- Declares each input and output with its exact bit width.
- Documents the bit layout of each port in comments.
- Generates helper methods for packing struct-typed ports.

Each class is a ROHD `ExternalSystemVerilogModule`, so use it together with the SystemVerilog from `--format sv`.
