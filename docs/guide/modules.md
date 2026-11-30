# Modules

Modules are the basic building blocks of a Neo design. Each module can take optional compile-time parameters, declare ports and interfaces, and contain internal signals, submodules, and logic blocks.

## Defining and Instantiating Modules

```neo
// @top marks a module as an entry point for code generation.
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

`neo build` emits every module marked `@top` in the entry file, plus every module they instantiate.

- A `@top` module can only take `Timing` parameters (e.g., `module Top`, `module Top(t: Timing)`, or `module Dual(t_a: Timing, t_b: Timing)`), because the generated top-level module can't be specialized for widths or types.
- Other modules can take any compile-time parameters (`UInt`, `Pos`, `Bool`, `LogicType`, `Timing`), optionally constrained with `where` clauses. See [Parameterization](/guide/parameterization).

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

If `: Type` is omitted, the port type defaults to `Bits(1)`. If the timing annotation is omitted, the signal has `Constant` timing (it never changes). `(t)`, `(t + 1)`, and `(*)` are explained in [Timing & Clock Domains](/language-reference/timing).

## Automatic Clock Wiring

You don't need to declare a clock for ordinary sequential logic. If a module uses `seq { ... }`, `Reg(...)`, or a submodule that does, Neo adds an `__defaultClock` input to the generated module and wires it through the hierarchy. Purely combinational modules get no clock port.

To run a submodule on a different clock, pass it a timing on that clock: `mod s = Adder(32, Timing(fast_clk))` clocks all of `s`'s registers with `fast_clk`. See [Choosing a Module's Clock](/language-reference/timing#choosing-a-module-s-clock).

For designs with several clocks, declare explicit `Clock` ports (e.g., `input fast_clk: Clock`) and use them with `seq fast_clk { ... }`. See [Timing & Clock Domains](/language-reference/timing).

## Undriven Signal Warnings

Neo warns when something in a module is left undriven:

- A module `output` port is never assigned.
- An assignable field on a module interface is never assigned or connected via `connect(...)`.
- An input port or assignable interface field on a submodule is never driven.
- A local `logic` signal declared without an initializer is never assigned.
