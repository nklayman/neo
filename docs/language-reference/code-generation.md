# Code Generation

When verification passes with no errors, `neo build` specializes your parameterized design and emits the chosen output format. See [`neo build`](/guide/installation#neo-build) for command-line options.

## Specialization & Lowering

1. **Entry points**: Neo builds all `@top` modules in the entry file (or the single module named by `--top`). `@top` modules can only take `Timing` parameters.
2. **Parameter specialization**: Each submodule instantiation is evaluated with concrete arguments. Instantiations with the same arguments share one generated module; different arguments produce separate modules, named deterministically.
3. **Bit-vector flattening (LSB-first)**: Composite types are lowered into packed bit vectors with deterministic layouts:
   - `Struct`, `Tuple`, and `Array` pack **LSB-first** (the first field, `.0`, or `[0]` starts at bit `0`).
   - `Union` and `Option(T)` pack as **`[data (MSB), tag (LSB)]`**.
   - Interface ports flatten into `<interface>_<field>` ports with matching directions.
4. **Default clock**: Modules that use `seq { ... }`, `Reg(...)`, or a submodule that needs the default clock get an `__defaultClock` input. Other modules get no clock port. Each instance's `__defaultClock` is connected to the clock of its `Timing` arguments, or to the parent's default clock if they don't name one.
5. **Zero-width signals**: `Bits(0)`, `Int(0)`, and other zero-width values are left out of the generated hardware.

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

### Hardware IR (`--format ir`)

Writes the fully specialized hardware as JSON (`.neo.ir.json`), for custom analysis scripts and other tooling.

### ROHD Stubs (`--format rohd-stub`)

For teams using [Intel's ROHD](https://intel.github.io/rohd-website/) for simulation or system integration, `--format rohd-stub` generates a Dart wrapper class (`.rohd.dart`) for every `@top` module:

- Declares each input and output with its exact bit width.
- Documents the bit layout of each port in comments.
- Generates helper methods for packing struct-typed ports.

Each class is a ROHD `ExternalSystemVerilogModule`, so use it together with the SystemVerilog from `--format sv`.
