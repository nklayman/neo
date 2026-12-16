# Comparison With Other HDLs

Neo checks **every valid configuration of a module** before you instantiate it. The compiler verifies bit widths, array bounds, [pipeline timing and clock domains](/guide/timing-and-clocks), and [register resets](/guide/registers-and-resets) across the full range of [allowed parameters](/guide/parameterization).

## At a Glance

| Feature | Neo | SystemVerilog | Chisel / SpinalHDL / ROHD | Filament |
| --- | --- | --- | --- | --- |
| **Language model** | Standalone typed HDL | Hardware description language | Embedded DSL (Scala / Dart) | Standalone HDL |
| **Parameter checks** | Symbolic (Z3) for all valid configs at once | Elaboration time per instantiation | Elaboration time per instantiation | Symbolic timeline checks |
| **Pipeline timing** | Static `SingleCycle` + `Dynamic(clk)` mixed freely | Manual cycle counting | Manual (or pipeline helpers) | Static cycle intervals |
| **Clock domains & CDC** | Compile-time `Clock` parameters & `clk.gate(en)` | Lint / external CDC tools | Runtime checks / clock domains | Single/multi-clock timelines |
| **Latch & reset safety** | Complete drivers & control-reset checks enforced | Lint warnings (`always_comb` can still latch) | Host-language conventions | Enforced on timelines |
| **Logic model** | 2-state (`0`/`1`), explicit `Option(T)` & unions | 4-state (`0`/`1`/`x`/`z`) | 2-state | 2-state |
| **Built-in simulation** | Native C++20 `neo-sim`, `.neowave`, `neo-test` | External simulators (Verilator, Icarus, VCS) | Treadle / Verilator / Dart sim | Verilator backend |
| **Hardware output** | SystemVerilog, FIRRTL, Dyno-IR, HW-IR, ROHD stubs | Native | FIRRTL / SystemVerilog | Verilog / Calyx |

## Neo vs. SystemVerilog

Neo uses **two-state logic**. Every bit is either `0` or `1`. When data might be absent, a [tagged union](/guide/unions) like `Option(T)` carries a valid bit alongside the data, and the compiler requires a `match` before you can read the payload.

Neo also rejects incomplete drivers, overlapping generate-loop assignments, unreset control registers, and incomplete `comb` branches that would infer latches. It emits [synthesizable SystemVerilog](/language-reference/code-generation), so you can keep your existing synthesis, lint, and testbench tools.

## Neo vs. Embedded HDLs (Chisel, ROHD, SpinalHDL)

Chisel and SpinalHDL use Scala to generate hardware; ROHD uses Dart. Because generators only check widths and wiring when they run with concrete parameters, bugs in edge-case configurations stay hidden until you instantiate them. Neo is a standalone HDL with symbolic Z3 checking and a built-in language server (`neo lsp`), so wiring, width, and parameter errors appear in your editor as you type—even for configurations you haven't built yet.

## Neo vs. Filament

[Filament](https://filamenthdl.com/) inspired Neo's cycle-indexed timing checks. Neo extends the model so you can mix **fixed-latency pipelines (`t`, `t + 1`) and variable-latency control (`Dynamic(clk)`)** in the same module, stall cycle-timed pipelines with [gated clocks (`clk.gate(en)`)](/guide/timing-and-clocks#gated-clocks), and connect [ready/valid handshakes (`Decoupled`)](/guide/decoupled) across explicit clock domains.

## Native Simulation and Testing

Instead of only handing SystemVerilog to an external simulator, Neo compiles hardware [directly to standalone C++20 headers](/guide/simulation-and-testing) (`neo-sim`) that preserve clock domains, reset policies, array layouts, and `SingleCycle` pipeline structure. In [Neo's out-of-order processor benchmarks](/guide/processor#benchmark-simulation-speed), `neo-sim` ran **10–49 times as many cycles per second** as Verilator—and you can watch the two simulators run side by side in the [live RV32IM Doom demo](/doom).

Neo also generates Rust types (`neo-test`) that mirror your structs, enums, and tagged unions. When a Rust assertion fails, `neo-test` automatically replays the stimulus to emit a typed `.neowave` waveform.
