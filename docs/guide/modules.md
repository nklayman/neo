# Modules

Modules are the basic building blocks of a Neo design. Each module can take optional compile-time parameters, declare ports and interfaces, and contain internal signals, submodules, and logic blocks.

## Defining and Instantiating Modules

```neo
// @top marks a module as an entry point for code generation.
@top
module MyModule(t: Timing) {
  // Inputs and outputs declare a timing annotation and a logic type
  input a(t): Int(32);
  input b(t): Int(32);
  output out(t + 1): Int(32);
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

// Parameterized module using UInt and Timing
module Adder(width: UInt, t: Timing) {
  input a(t): Int(width);
  input b(t): Int(width);
  output out(t + 1): Int(width);
} {
  assign out = Reg(a + b);
}
```

## `@top` Modules

`neo build` emits every module marked `@top` in the entry file, plus every module they instantiate.

- A `@top` module can only take `Timing` and `Clock` parameters (e.g., `module Top`, `module Top(t: Timing)`, or `module Dual(clk_a: Clock, clk_b: Clock)`), because the generated top-level module can't be specialized for widths or types. Their clocks become top-level clock ports. A `@top` clock declares its reset: `clk: Clock(reset: sync)` or `clk: Clock(reset: async, active: low)` (see [Registers & Resets](/language-reference/registers-and-resets)).
- Other modules can take any compile-time parameters (`UInt`, `Bool`, `LogicType`, `Timing`, `Clock`), optionally constrained with `where` clauses. See [Parameterization](/guide/parameterization).

## Ports and Default Types

Ports inside the I/O block use `input` or `output` followed by a name, an optional timing annotation, and an optional `: Type`:

```neo
module Example(t: Timing) {
  input en(t);                 // Omitted type defaults to Bits(1)
  input data(t): Bits(16);
  input mode(Dynamic(t.clock)): Bits(2); // may change on any cycle of t.clock
  output valid(t);             // Bits(1)
  output result(t): Bits(16);
} {
  // ...
}
```

If `: Type` is omitted, the port type defaults to `Bits(1)`. If the timing annotation is omitted, the signal has `Constant` timing (it never changes). `(t)`, `(t + 1)`, and `(Dynamic(c))` are explained in [Timing & Clock Domains](/language-reference/timing).

You can also place compile-time `let` bindings inside the I/O block (for example `let latency = if fast { 2 } else { 5 };`) to derive widths or timings once and reuse them across both the ports and the module body.

## Clocks

Neo has no implicit clock. Sequential logic names its clock: `seq t.clock { ... }` for a module with a `t: Timing` parameter, or `seq clk { ... }` for a `clk: Clock` parameter. `Reg(x)` registers on `x`'s clock.

Each clock a module uses becomes a clock input port of the generated module (`t_clk` for `t.clock`, `clk` for `clk`), and Neo connects it at every instantiation. Purely combinational modules get no clock port.

A submodule runs on the clocks its caller passes: `mod s = Adder(32, Timing(fast_clk))` clocks all of `s`'s registers with `fast_clk`. See [Timing & Clock Domains](/language-reference/timing#instantiating-modules-on-a-clock).

## Complete assignments

Every nonempty output, register, local signal, assignable interface field and child input needs a complete driver. A reset value alone does not drive a register. A missing driver is an error, including when only one bit or array element is missing. For parameterized designs the checker proves coverage for every allowed configuration.

You may split a value across disjoint assignments. Every combinational branch must cover the same locations. A sequential branch can hold an entire register by skipping its update. If two branches update it, they must cover the same locations. Write an explicit feedback expression to keep part of a dynamic register, or use the [decoded array write](/guide/arrays-and-tuples#decoded-register-writes) for a selected row. There is no implicit fill or last assignment priority.

### Keeping part of a register

A missing `else` can enable a register update. When a branch replaces only some bits of a value written in full by another branch, explicitly supply the rest. This example uses the current low byte on the feedback path. The register uses `Dynamic(clk)` because its value can feed the next cycle.

```neo
@top module Update(clk: Clock(reset: sync)) {
  input enable(Dynamic(clk));
  input replace_all(Dynamic(clk));
  input incoming(Dynamic(clk)): Bits(16);
  output reg word(Dynamic(clk)): Bits(16) = 0;
} {
  seq clk {
    if enable {
      if replace_all {
        word = incoming;
      } else {
        word = incoming{15:8} ## word{7:0};
      };
    };
  }
}
```

If `enable` is low, the entire register holds. An assignment to `word{15:8}` alone in the inner `else` would leave the two branches with different coverage. A default assignment followed by an override would drive the same bits twice.
