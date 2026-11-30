# Neo: A Hardware Design Language

Neo is a standalone hardware description language (HDL) designed to make writing safe, parameterized RTL straightforward. It pairs a modern, expression-based syntax with symbolic verification that checks parameterized designs **before** they are even instantiated.

## Why Neo?

- **Verify parameterized designs up front**: Parameterized modules, structs, unions, and interfaces are checked once across all valid parameter values and constraints. Bit-width mismatches, underflows, division by zero, and out-of-bounds slices are caught at definition time.
- **Cycle-accurate timing & clock-domain safety**: Signals carry cycle timing and clock-domain information, catching pipeline misalignment and accidental clock-domain crossings (CDC) at compile time.
- **Safe, latch-free RTL by default**: Neo uses 2-state logic (no unknown or high-impedance states), enforces single assignment and exhaustive pattern matching, prevents accidental latches in combinational blocks, and warns about undriven signals and outputs.
- **Clean hardware output**: Compile verified designs to readable **SystemVerilog**, **FIRRTL**, or **ROHD** wrappers.
- **Built-in editor support**: The CLI includes a language server providing live diagnostics, hover info, go-to-definition, find-references, document outlines, and completions.

## Quick Example

```neo
@top
module PipelinedAdd(t: Timing) {
  input a(t): Int(32),
  input b(t): Int(32),
  output sum(t + 1): Int(32),
} {
  seq {
    sum = a + b;
  }
}
```

Compile it to SystemVerilog (`neo build` verifies your design first; use `neo check` to verify without generating output):

```bash
neo build main.neo --format sv --out PipelinedAdd.sv
```

## Where to Go Next

- Follow the [Installation & CLI](/guide/installation) guide to install `neo` and set up your editor.
- Walk through the language starting with [Modules](/guide/modules) and [Logic Values & Control Flow](/guide/logic-values).
- Explore the full specification in the [Language Reference](/language-reference/).
