# Code Generation

When verification passes with no errors, `neo build` specializes your parameterized design and emits the chosen output format.

## Specialization & Lowering

1. **Entry points**: Neo builds all `@top` modules in the entry file (or the single module named by `--top <MODULE>`). A `@top` module may take any number of `Timing` parameters, and no other parameter types.
2. **Parameter specialization**: Every submodule instantiation evaluates its compile-time arguments concretely. Identical parameter sets share a single generated module definition; distinct parameter sets produce separate modules with deterministic names.
3. **Bit-vector flattening (LSB-first)**: Composite types are lowered into packed bit vectors with deterministic layouts:
   - `Struct`, `Tuple`, and `Array` pack **LSB-first** (the first field, `.0`, or `[0]` starts at bit `0`).
   - `Union` and `Option(T)` pack as **`[data (MSB), tag (LSB)]`**.
   - Interface ports flatten into `<interface>_<field>` ports with matching directions.
4. **Automatic `__defaultClock`**:
   - Modules with only combinational logic or explicit `Clock` ports emit **no** `__defaultClock` port.
   - Modules using a default-clocked `seq { ... }`, `Reg(...)`, or a clocked submodule automatically add and wire `input logic __defaultClock`.
5. **Zero-width elision**: `Bits(0)`, `Int(0)`, and zero-width aggregates are cleanly omitted from generated hardware without invalid `[0:-1]` declarations.

## Output Formats

### SystemVerilog (`--format sv`, default)

Emits clean, readable, synthesizable SystemVerilog (`.sv`):

- Preserves module hierarchy, port names, and local signal names (renaming only when needed to avoid reserved keywords).
- Emits `assign` statements, latch-safe `always_comb` blocks, and `always_ff @(posedge <clk>)` blocks.
- Translates signed comparisons (`.slt`, `.slte`, `.sgt`, `.sgte`) and arithmetic right shift (`>>>`) using `$signed(...)`.
- Translates `Array.select(idx)` into bounds-safe multiplexing that returns `0` for out-of-range indices when the array length is not a power of two.

### FIRRTL (`--format firrtl`)

Emits FIRRTL (`.fir`) ready for CIRCT (`firtool`):

- Automatically splits and recombines partial assignments (struct fields, tuple elements, array elements, and bit slices) into valid whole-signal FIRRTL connections.
- Maps `Clock` ports and `__defaultClock` to FIRRTL `Clock` types, `seq` blocks to registers, and `comb` blocks to `when`/`else` combinational logic.

### Hardware IR (`--format ir`)

Writes the elaborated, concrete hardware graph as pretty-printed JSON (`.neo.ir.json`). Useful for custom analysis scripts, external tooling, or golden testing.

### ROHD Stubs (`--format rohd-stub`)

For teams using [Intel's ROHD](https://intel.github.io/rohd-website/) for simulation or system integration, `--format rohd-stub` generates Dart wrapper classes (`.rohd.dart`) for every `@top` module:

- Adds matching input/output bindings with exact bit widths and output getters.
- Includes comments documenting the LSB-first bit layout of each port.
- Generates helper methods for packing `Struct`-typed ports in Dart.

## Build Options

- `--top <MODULE>`: Build a specific module in the entry file as the top module (overriding `@top`).
- `--split-files`: With `--format sv --out <DIR>`, write one `<Module>.sv` file per generated module.
- `--message-format json`: Print diagnostics as newline-delimited JSON for CI and tooling.
- `--deny-warnings`: Fail with a non-zero exit code if any warnings are emitted.
- `--z3-timeout <MS>` / `--z3-rlimit <N>`: Adjust per-query solver limits.
