# Modules

Modules are the basic building blocks of a Neo design. Each module can take optional compile-time parameters, declare ports and interfaces, and contain internal signals, submodules, and logic blocks.

## Defining and Instantiating Modules

```neo
// @top marks a module as an entry point for code generation.
// Non-@top modules are only emitted when instantiated by a @top hierarchy.
@top
module MyModule(t: Timing) {
  // Inputs and outputs declare a timing annotation and a logic type
  input a(t): Int(32),
  input b(t): Int(32),
  output out(t + 1): Int(32),
} {
  // Instantiate parameterized submodules with `mod`
  mod adder = Adder(32, t);

  // Module instances expose their ports and interfaces as fields
  assign {
    adder.a = a;
    adder.b = b;
    out = adder.out;
  }
}

// Parameterized module using Pos (positive integer >= 1) and Timing
module Adder(width: Pos, t: Timing) {
  input a(t): Int(width),
  input b(t): Int(width),
  output out(t + 1): Int(width),
} {
  assign out = Reg(a + b);
}
```

## `@top` Modules

Modules marked with `@top` in the entry file are the top-level modules emitted by `neo build`:

- A `@top` module may take any number of **`Timing` parameters**, and no other parameter types (e.g., `module Top`, `module Top(t: Timing)`, or `module Dual(t_a: Timing, t_b: Timing)`).
- Non-`@top` modules may take any number of parameters (`UInt`, `Pos`, `Bool`, `LogicType`, `Timing`), optionally constrained with `where` clauses. See [Parameterization](/guide/parameterization).

## Ports and Default Types

Ports inside the I/O block use `input` or `output` followed by a name, an optional timing annotation, and an optional `: Type`:

```neo
module Example(t: Timing) {
  input en(t),                 // Omitted type defaults to Bits(1)
  input data(t): Bits(16),
  input mode(*): Bits(2),      // Dynamic (*) timing
  output valid(t),             // Bits(1)
  output result(t): Bits(16),
} {
  // ...
}
```

If `: Type` is omitted, Neo defaults the port type to `Bits(1)`. If the timing annotation is omitted, the signal has `Constant` timing.

## Automatic Clock Wiring

Neo adds a default clock port only when a module actually needs one:

- Modules that only contain combinational logic (`assign` and `comb`) or only use explicit `Clock` ports emit **no** `__defaultClock` port in the generated hardware.
- Modules that use a default-clocked `seq { ... }` block, `Reg(...)`, or a submodule that needs a clock automatically receive an `input logic __defaultClock` port wired through the hierarchy.
- Modules can also declare explicit `Clock` ports (e.g., `input fast_clk: Clock`) and use them with `seq fast_clk { ... }`. See [Timing & Clock Domains](/language-reference/timing).

## How Parameters Are Compiled

Because Neo parameters can include types (`LogicType`), booleans (`Bool`), and arbitrary compile-time expressions, parameters are resolved at compile time rather than emitted as SystemVerilog parameters. Each unique combination of parameter values becomes its own concrete module in the generated output.

## Undriven Signal Warnings

Neo checks that every signal and port in a module is driven, and warns you if anything is left unconnected:

- A module `output` port is never assigned.
- An assignable field on a module interface is never assigned or connected via `connect(...)`.
- An input port or assignable interface field on a submodule is never driven.
- A local `logic` signal declared without an initializer is never assigned.
