# Neo: A Hardware Design Language

Neo is a standalone, statically-checked hardware description language (HDL) implemented in Rust. It combines an expressive, modern syntax with a Z3-powered symbolic checker that verifies parameterized designs **before** they are even instantiated.

## Why Neo?

- **Symbolic parameter verification**: Parameterized modules, structs, unions, and interfaces are verified once with [Z3](https://github.com/Z3Prover/z3) over all valid parameter inputs (`UInt`, `Pos`, `Bool`, `LogicType`, `Timing`, and `where` invariants). Bit-width mismatches, underflows, division by zero, and out-of-bounds slices are caught at definition time.
- **Cycle-accurate timing & clock-domain safety**: Signals carry cycle timing and clock-domain annotations (`Timing`, `Timing(clk)`, `Dynamic(clk)`, `(*)`), catching pipeline misalignment and accidental clock-domain crossings (CDC) statically.
- **Strict 2-state, latch-free RTL**: Neo enforces strict 2-state logic (`"0101"`, no `x`/`z`), single-assignment checks, consistent branch assignments in `comb` blocks, exhaustive `match`/`case` expressions, and warnings for undriven outputs and signals.
- **Clean multi-backend output**: Verified designs elaborate into a versioned Concrete HW-IR (`neo-ir`) and compile to human-readable **SystemVerilog**, **FIRRTL 3.3.0** (for CIRCT / `firtool`), or **Dart ROHD** `ExternalSystemVerilogModule` stubs.
- **First-class editor experience**: The `neo` binary includes an integrated Language Server (`neo lsp`) powering diagnostics with related spans, hover info, go-to-definition, find-references, document symbols, and completions.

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

Check and compile it to SystemVerilog:

```bash
neo check main.neo
neo build main.neo --format sv --out PipelinedAdd.sv
```

## Where to Go Next

- Follow the [Installation & CLI](/guide/installation) guide to build `neo` and configure your editor.
- Learn how multi-file projects work in [Projects & Imports](/guide/projects-and-imports).
- Walk through the language starting with [Modules](/guide/modules) and [Logic Values & Control Flow](/guide/logic-values).
- Dive into the compiler internals in the [Language Reference](/language-reference/).
