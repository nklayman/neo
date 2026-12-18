# Comparison With Other HDLs

Neo checks **every valid configuration of a module** before you instantiate it. The compiler verifies bit widths, array bounds, [pipeline timing and clock domains](/guide/timing-and-clocks), and [register resets](/guide/registers-and-resets) across the full range of [allowed parameters](/guide/parameterization).

## At a Glance

| | Neo | SystemVerilog | Chisel / SpinalHDL / ROHD | Filament |
| --- | --- | --- | --- | --- |
| **Language** | Standalone HDL | Standalone HDL | Library in Scala / Dart | Standalone HDL |
| **Widths & bounds** | Checked for all configurations | Checked per instance | Checked per instance | Checked per instance |
| **Pipeline timing** | Checked, fixed and variable latency | Not checked | Not checked | Checked, fixed latency only |
| **Clock domains** | Checked, multiple domains and gated clocks | Not checked (external CDC tools) | Not checked | One implicit clock |
| **Drivers & latches** | Checked for all configurations | Lint warnings | Checked per instance | Checked per instance |
| **Resets** | Checked on state and control registers | Not checked | Not checked | Not checked |
| **Logic values** | 2-state, tagged unions | 4-state (`x`, `z`) | 2-state | 2-state |
| **Simulation** | Built in, compiled C++20 (CPU and GPU) | External (Verilator, VCS, …) | External (Verilator, …) or built-in Dart (ROHD) | External (Verilator) |
| **Output** | SystemVerilog, FIRRTL | — | SystemVerilog, Verilog, VHDL, FIRRTL | Verilog (via Calyx) |

## What Neo Does That None of Them Do

These differences hold against every language on this page.

### Every configuration is checked, not just the ones you build

SystemVerilog and the embedded HDLs check widths and wiring at elaboration, one instantiation at a time, so a bug in an edge-case configuration stays hidden until someone builds that configuration. Filament checks symbolically, but only its pipeline timelines. Neo checks the whole of a parameterized module, struct, union, or interface once, with Z3, for every parameter value its [`where` constraints](/guide/parameterization#where-invariants) allow:

- **Widths and arithmetic**: expression widths match, `UInt` subtractions can't underflow, and `/` and `%` can't divide by zero.
- **Bounds and generate loops**: every array index and bit slice stays in bounds, and no two iterations of a [`for` loop](/guide/parameterization#generate-loops-for) can drive the same element. If they can, Neo reports a concrete colliding configuration.
- **Complete drivers**: every wire, register, struct field, array element, and bit slice is driven exactly once.
- **Clock and reset requirements**: constraints like `where tb.clock == ta.clock` or `where clk.hasReset` are checked at every instantiation.

Because the checks don't need concrete parameters, the language server (`neo lsp`) reports these errors in your editor as you type, including errors in configurations you haven't instantiated yet.

### Fixed and variable latency in one module

Neo signals are typed with either a cycle-relative timing (`t`, `t + 1`, `t + n`) or `Dynamic(clk)`, and the two mix freely in one module. You can build a fixed-latency datapath next to ready/valid control and FSMs, and the compiler checks stage alignment on the timed side and clock-domain membership on both. In SystemVerilog and the embedded HDLs, cycle alignment is a convention you maintain by hand. Filament checks it, but only for static cycle intervals.

### Clock domains are part of the type

Neo has no implicit clock: every register names its clock, a module that uses several clocks takes them as `Clock` parameters, and reading a signal from another domain is a compile error. None of the other languages reject an accidental crossing at compile time. In SystemVerilog every signal is just a wire, and crossings are left to external CDC tools. The embedded HDLs let you switch clock domains, but they don't check what crosses between them. Filament gives every component one implicit clock.

### Stallable pipelines that keep their timing checks

A `SingleCycle` pipeline can run on a [gated clock (`clk.gate(en)`)](/guide/timing-and-clocks#gated-clocks). A stall pauses the whole pipeline without breaking its `t`, `t + 1`, … alignment, you don't have to rewrite any stage logic, and Neo keeps checking it.

### Tagged unions you can't misread

In Neo, a [`union`](/guide/unions) keeps its tag and payload together in one type, and the compiler requires an exhaustive `match` before you can read the payload. You can't read stale data out of an empty `Option(T)`. The built-in [`Decoupled(T, clk)`](/guide/decoupled) interface carries an `Option(T)` instead of separate `valid` and `bits` wires that can drift apart. SystemVerilog comes closest with `union tagged`, but synthesis tools rarely support it and it doesn't require exhaustive matching. The other languages have no synthesizable tagged unions.

### Resets checked where they matter

[Resets belong to clocks](/guide/registers-and-resets#resets-belong-to-clocks) (`Clock(reset: sync)`, `Clock(reset: async, active: low)`), so a submodule can stay reset-agnostic or require one with `where clk.hasReset`. Neo then traces every register's output through expressions and submodule boundaries. Two kinds of register without a reset are rejected: state registers (enums, and unions without a `@reset` variant), and any register whose value reaches a control decision, such as an `if` condition, a `case` or `match` scrutinee, a dynamic index, or a gated-clock enable. Pure datapath registers can still skip reset, and an `Option(T)` register resets only its tag bit.

### Native simulation and typed tests

SystemVerilog, Chisel, SpinalHDL, and Filament hand the design to an external simulator, usually Verilator, and ROHD's built-in simulator runs as Dart. Neo compiles hardware [directly to standalone C++20 headers](/guide/simulation-and-testing) (`neo-sim`) that preserve clock domains, reset policies, gated clocks, array layouts, and `SingleCycle` pipeline structure. In [Neo's out-of-order processor benchmarks](/guide/processor#benchmark-simulation-speed), `neo-sim` ran **6–30 times as many cycles per second** as Verilator on a single core. Its [GPU backend](/guide/simulation-and-testing#gpu-simulation-format-sim-gpu) (`--format sim-gpu`, no CUDA Toolkit required) runs 65,536 copies of the 32-slot version **377× faster** than Verilator spread across 8 cores. You can watch the two simulators run side by side in the [live RV32IM Doom demo](/doom).

The tooling around it stays typed as well:

- `.neowave` waveforms keep the module hierarchy, structs, enums, and unions, and they can line pipeline stages up by their `t + n` offsets. You can export them to `.vcd`.
- The VS Code debugger can step backwards and forwards through a live simulation.
- `neo-test` and `--format cpp-test` generate Rust and C++20 types that mirror your structs, enums, and tagged unions, so you write tests against your design's types rather than raw bit vectors. When an assertion fails, both replay the stimulus and write a `.neowave` trace.

## Neo vs. SystemVerilog

**Two-state logic instead of four.** SystemVerilog values can be `x` or `z`. That leads to `x`-optimism in `if` and `case`, simulation results that synthesis doesn't match, and `x` being used as an informal "invalid" marker. Every Neo bit is `0` or `1`, and data that might be absent goes in an [`Option(T)`](/guide/unions#built-in-option-t).

**Errors where SystemVerilog gives lint warnings.** An `always_comb` block can still infer a latch, and undriven or multiply driven wires usually surface only as warnings from a separate linter, or as contention in simulation. Neo rejects incomplete `comb` branches that would infer latches, as well as incomplete or overlapping drivers.

**Stricter types.** SystemVerilog silently truncates or extends mismatched widths, mixes signed and unsigned arithmetic through `$signed`, and lets packed structs convert to and from bit vectors implicitly. Neo requires matching widths, separates [`Bits(w)` from `Int(w)`](/guide/bits-and-int) with explicit signed operations (`.slt`, `.sextend`, `.sdiv`), requires parentheses wherever operator precedence would be surprising, and treats each declared type as distinct. Converting a struct to raw bits takes an explicit `.castTo(T)`.

**Generic types that synthesize.** SystemVerilog's `parameter type` lets a module take a type, but a `typedef struct` can't take parameters without `virtual class` workarounds (which synthesis tools support unevenly) or macros, and a type parameter is only checked when each instantiation is elaborated. In Neo, [structs, unions, and interfaces take parameters](/guide/parameterization#logictype-parameters-and-width) just like modules, including types (`T: LogicType`) and clock domains (`clk: Clock`). Types are compile-time values, so you can bind them with `let`, branch on them, and read `T.width`. Library types like `Option(T)` and `Decoupled(T, clk)` are ordinary Neo declarations. A generic module is checked once for every type and width it allows, so it doesn't break when someone passes a new struct.

**It fits into your existing flow.** Neo emits readable, [synthesizable SystemVerilog](/language-reference/code-generation) and wraps existing SystemVerilog as [`external` modules](/language-reference/hardware-modules#external-modules). Its [clocked `assert`, `assume`, and `cover`](/language-reference/verification#clocked-properties) statements are emitted too, so your existing synthesis, lint, formal, and testbench tools keep working. Neo targets synthesizable 2-state RTL, so tri-state pads, analog and behavioral models, and UVM testbenches stay in SystemVerilog.

## Neo vs. Embedded HDLs (Chisel, SpinalHDL, ROHD)

Chisel and SpinalHDL are Scala libraries, and ROHD is a Dart library. All three share Neo's 2-state logic model. The difference is what the compiler knows.

**One language instead of two.** In an embedded HDL, every file mixes two languages: host-language types and control flow (`if`, `for`, Scala's `Int` and `Option`) alongside hardware types and control flow (`when`, `UInt`, `Logic`). Neo has one syntax and one type system, and it compiles with a native binary, with no JVM or Dart runtime.

**Hardware errors in the editor, not at elaboration.** The host compiler and IDE (Metals, the Dart analyzer) check only the host language. Hardware errors such as width mismatches, out-of-bounds slices, and wiring mistakes only appear when you run the generator with concrete parameters, often as runtime exceptions. Neo's compiler and `neo lsp` report them at the line that caused them, as you type.

**Safety rules are enforced, not conventional.** Embedded HDLs leave latch avoidance and complete driving to library conventions and checks that run during elaboration. Neo enforces complete, single drivers at compile time.

**The metaprogramming tradeoff.** Embedded HDLs are the better fit when elaboration needs arbitrary code: parsing config files, calling host libraries, or running graph algorithms to build a netlist. Neo deliberately limits its compile-time layer to [`UInt`, `Bool`, `LogicType`, `Timing`, and `Clock` parameters, `where` constraints, lambdas, logic functions, and generate loops](/guide/parameterization). In exchange, the compiler can check every allowed configuration, rather than only the ones a generator happens to run.

**Interop with the same toolchains.** Neo emits FIRRTL 3.3.0 for CIRCT and `firtool` flows (the same path Chisel uses). It also generates [ROHD wrapper stubs](/language-reference/code-generation#rohd-stubs-format-rohd-stub) that let ROHD simulation or system integration use a Neo design through its generated SystemVerilog.

## Neo vs. Filament

[Filament](https://filamenthdl.com/) is the closest relative on this page. Like Neo, it is a standalone 2-state HDL that uses an SMT solver to check parameterized, cycle-indexed pipelines, and it directly inspired Neo's `SingleCycle` checks. The differences come from what each language gives up:

- **Variable latency alongside fixed latency.** Filament's timelines describe statically scheduled pipelines, where every signal's arrival cycle is fixed. Variable-latency control (caches, arbiters, FSMs, out-of-order issue) and ready/valid handshakes fall outside that model. Neo adds `Dynamic(clk)` timing, so FSMs, memory ports, and [`Decoupled`](/guide/decoupled) handshakes live in the same module as fixed-latency pipelines, without leaving the type system.
- **Clocks and resets as language features.** Filament adds a single `clk` and `reset` port to every component when it lowers the design. Registers are library components whose reset is a plain wire, so Filament has no multiple clock domains, reset kinds, or reset checks. In Neo, clocks are typed parameters that carry their reset kind. `Decoupled(T, clk)` interfaces carry their clock, so each handshake connection is checked for the right domain. Gated clocks let a timed pipeline stall without giving up its timing checks (see [above](#stallable-pipelines-that-keep-their-timing-checks)).
- **Symbolic driver checks.** Filament checks that each port is assigned exactly once, but only after monomorphization, one configuration at a time. Neo checks drivers symbolically, across every configuration.
- **Single-cycle offsets instead of intervals (a tradeoff).** Filament tracks multi-cycle availability intervals (such as `[G, G+k]`) and initiation intervals, which lets it rule out structural hazards when overlapping pipeline invocations share a component. Neo tracks single-cycle offsets (`t`, `t + n`) instead. It gives up that static hazard checking for a lighter timing model that works with stateful `comb` and `seq` blocks and scales to full processor designs.
- **Different backends.** Filament compiles to Verilog and Calyx. Neo targets SystemVerilog and FIRRTL, plus ROHD stubs, and it simulates natively rather than through Verilator.
