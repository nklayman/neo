# Comparison With Other HDLs

Neo takes inspiration from modern software languages, embedded HDLs, and timing-checked hardware languages to address common pain points in RTL development.

## Neo vs. SystemVerilog

- **Symbolic parameterization**: SystemVerilog `parameter` errors often surface only when a specific instantiation is elaborated or simulated. Neo validates parameterized modules once with Z3 across all legal inputs (`UInt`, `Pos`, `Bool`, `LogicType`, `Timing`, and `where` invariants).
- **Strict 2-state, latch-free RTL**: Neo rejects `x`/`z` bit literals, enforces single-assignment per signal, checks consistent branch assignments in `comb` blocks, checks `match`/`case` exhaustiveness, and warns on undriven sinks.
- **Cycle timing & CDC safety**: Neo tracks signal cycle offsets and clock domains directly in the type system, catching pipeline off-by-one bugs and accidental clock-domain crossings at compile time.
- **Clean interop**: Neo emits readable IEEE 1800-2012/2017 SystemVerilog with preserved module and signal names so existing simulation, synthesis, and verification flows work without friction.

## Neo vs. Embedded HDLs (Chisel, ROHD, SpinalHDL)

- **Dedicated syntax and diagnostics**: Embedded HDLs inherit the host language's syntax, type system, and split compile-time/runtime error reporting. Neo is a standalone language with a single unified frontend, crisp span-accurate diagnostics, and an integrated LSP server (`neo lsp`).
- **Pre-instantiation verification**: Embedded generators only catch width or wiring bugs for parameter sets you actually execute. Neo's Z3 frontend proves width, bounds, and timing correctness symbolically for all valid parameters.
- **Multi-backend & ROHD interop**: Neo emits SystemVerilog, FIRRTL 3.3.0 (compatible with CIRCT/`firtool`), and Dart ROHD `ExternalSystemVerilogModule` stubs (`--format rohd-stub`) so Neo modules can be dropped directly into ROHD testbenches or CIRCT flows.

## Neo vs. Filament

Neo's cycle-accurate timing annotations are inspired by [Filament](https://filamenthdl.com/). Neo combines single-cycle pipeline timing with dynamic `(*)` / `Dynamic(clk)` signals, explicit `ClockDomain` CDC verification, `Decoupled(T)` / `Option(T)` interfaces, and Z3-checked symbolic parameterization in a general-purpose RTL language.
