# Neo: A Hardware Design Language

Neo is a standalone hardware description language (HDL) for writing safe, parameterized RTL. It combines a modern, expression-based syntax with a validator that checks each parameterized design once for **every** valid set of parameters, before it is ever instantiated.

## Why Neo?

- **Validate parameterized designs up front**: Parameterized modules, structs, unions, and interfaces are checked against all parameter values that satisfy their constraints. Bit-width mismatches, underflows, division by zero, and out-of-bounds slices are reported where the declaration is written, not where it happens to be instantiated.
- **Cycle-accurate timing & clock-domain safety**: Signals carry cycle timing and clock-domain information, catching pipeline misalignment and accidental clock-domain crossings (CDC) at compile time.
- **Safe, latch-free RTL by default**: Neo uses 2-state logic (no unknown or high-impedance states), enforces single assignment and exhaustive pattern matching, prevents accidental latches in combinational blocks, and rejects undriven and partially driven signals and outputs.
- **Clean hardware output**: Compile validated designs to readable **SystemVerilog** or **FIRRTL**, or generate **ROHD** wrapper stubs for Dart-based testbenches.
- **Built-in editor support**: The `neo` CLI includes a language server, so errors show up in your editor as you type.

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

Save it as `main.neo` and compile it to SystemVerilog. `neo build` always validates the design first; `neo check main.neo` runs validation alone.

```bash
neo build main.neo --format sv --out PipelinedAdd.sv
```

## Where to Go Next

- Follow the [Installation & CLI](/guide/installation) guide to install `neo` and set up your editor.
- Walk through the language starting with [Modules](/guide/modules) and [Logic Values & Control Flow](/guide/logic-values).
- Coming from another HDL? See [Comparison With Other HDLs](/guide/comparison).
- Look up exact rules and bit layouts in the [Language Reference](/language-reference/).

- Run the [out-of-order processor](/guide/processor) against its sequential reference model.
