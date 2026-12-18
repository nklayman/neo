# Neo: A Hardware Design Language

Neo is a standalone hardware description language (HDL) for writing safe, parameterized RTL. It combines a modern, expression-based syntax with a symbolic Z3 checker that validates each parameterized design once for **every** valid set of parameters, before it is ever instantiated.

## Why Neo?

- **Validate parameterized designs up front**: Parameterized modules, structs, unions, and interfaces are checked against all parameter values that satisfy their constraints. Bit-width mismatches, underflows, division by zero, array-bounds errors, and generate-loop driver collisions are reported where the declaration is written, not where it happens to be instantiated.
- **Cycle-accurate timing, clock domains, and gated clocks**: Signals carry cycle timing and clock-domain information, catching pipeline misalignment and accidental clock-domain crossings (CDC) at compile time—including stallable pipelines on `clk.gate(en)`.
- **Latch-free, reset-checked 2-state RTL**: Neo uses 2-state logic (no `x` or `z`), enforces complete single-assignment coverage and exhaustive pattern matching, prevents accidental latches in `comb`, and verifies resets on state and control registers without forcing reset fanout onto datapaths.
- **Multiple clean hardware backends**: Compile validated designs to readable **SystemVerilog**, **FIRRTL 3.3.0**, **Dyno-IR**, versioned **Hardware IR JSON**, signal **layout JSON**, or **ROHD** wrapper stubs.
- **Fast native simulation & typed testing**: Compile designs directly to standalone C++ simulators (`neo-sim`) that run up to **20× faster** than Verilator on a single core, or to NVIDIA GPU kernels (`--format sim-gpu`) that run thousands of CPU instances up to **377× faster** than Verilator spread across 8 cores, capture typed `.neowave` traces, and write type-safe unit tests in Rust (`neo-test`) or C++20 (`--format cpp-test`).
- **Built-in editor support & live debugger**: The `neo` CLI includes a Language Server Protocol server (`neo lsp`) and interactive simulator (`neo sim --interactive`), paired with a VS Code extension for live diagnostics, typed waveform viewing, and inline signal overlays.

## Quick Example

```neo
@top
module PipelinedAdd(t: Timing) {
  input a(t): Int(32);
  input b(t): Int(32);
  output reg sum(t + 1): Int(32);
} {
  seq t.clock {
    sum = a + b;
  }
}
```

Save it as `main.neo` and compile it to SystemVerilog. `neo build` always validates the design first; `neo check main.neo` runs validation alone, and `neo sim main.neo` simulates it natively.

```bash
neo build main.neo --format sv --out PipelinedAdd.sv
```

## Where to Go Next

- Experiment immediately in the [Browser Playground](/playground) with zero installation.
- Follow [Installation & CLI](/guide/installation) to build `neo` and set up VS Code or another LSP editor.
- Walk through the language starting with [Modules](/guide/modules), [Timing & Clock Domains](/guide/timing-and-clocks), and [Registers & Resets](/guide/registers-and-resets).
- Learn native C++20 simulation, `.neowave` waveforms, and typed Rust or C++20 testing in [Simulation, Waveforms & Typed Testing](/guide/simulation-and-testing).
- Explore real-world CPU designs in the [Out-of-Order Processor](/guide/processor) and [RV32IM CPU & Doom](/guide/riscv-cpu) case studies—or [play Doom live in your browser](/doom).
- Coming from SystemVerilog, Chisel, ROHD, or Filament? See [Comparison With Other HDLs](/guide/comparison).
- Look up exact bit layouts and static check rules in the [Language Reference](/language-reference/).
