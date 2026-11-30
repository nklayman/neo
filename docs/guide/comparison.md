# Comparison With Other HDLs

Neo draws inspiration from modern software languages, embedded HDLs, and timing-checked hardware languages to address common pain points in RTL design.

## Neo vs. SystemVerilog

- **Parameter verification up front**: SystemVerilog `parameter` bugs often only show up when a specific instantiation is elaborated or simulated. Neo checks parameterized modules once across all valid inputs (`UInt`, `Pos`, `Bool`, `LogicType`, `Timing`, and `where` constraints).
- **Safe, latch-free RTL**: Neo rejects `x`/`z` bit literals, enforces single assignment per signal, requires consistent branch assignments in `comb` blocks, checks `match`/`case` exhaustiveness, and warns about undriven signals.
- **Cycle timing & clock-domain safety**: Neo tracks signal cycle offsets and clock domains directly in the language, catching pipeline off-by-one bugs and accidental clock-domain crossings at compile time.
- **Clean interop**: Neo emits readable SystemVerilog with preserved module and signal names, so existing simulation, synthesis, and verification flows work without friction.

## Neo vs. Embedded HDLs (Chisel, ROHD, SpinalHDL)

- **Dedicated syntax and diagnostics**: Embedded HDLs inherit the host language's syntax, type system, and split compile-time/runtime error reporting. Neo is a standalone language with concise hardware syntax, clear error messages, and a built-in language server (`neo lsp`).
- **Pre-instantiation verification**: Hardware generators only catch width or wiring bugs for the parameter combinations you actually run. Neo proves width, bounds, and timing correctness symbolically for all valid parameters.
- **Flexible output**: Neo compiles to SystemVerilog, FIRRTL (for CIRCT), and ROHD wrapper stubs, so Neo modules drop cleanly into existing verification and synthesis flows.

## Neo vs. Filament

Neo's cycle-accurate timing annotations are inspired by [Filament](https://filamenthdl.com/). Neo combines single-cycle pipeline timing with dynamic `(*)` / `Dynamic(clk)` signals, static clock-domain crossing checks, `Decoupled(T)` / `Option(T)` interfaces, and symbolic parameterization in a general-purpose RTL language.
