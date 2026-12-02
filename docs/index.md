---
# https://vitepress.dev/reference/default-theme-home-page
layout: home

hero:
  name: "Neo"
  text: "<div>A modern HDL for building hardware you can trust</div>"
  tagline: Neo checks every parameter value, pipeline stage, and clock domain at compile time, then emits clean SystemVerilog.
  actions:
    - theme: brand
      text: Get Started
      link: /guide/
    - theme: alt
      text: Try It in Your Browser
      link: "#neo-playground-heading"
    - theme: alt
      text: View on GitHub
      link: https://github.com/nklayman/neo

features:
  - title: Verified for every parameter
    details: Neo checks a parameterized module once against every value its parameters can take. Width mismatches, underflows, and out-of-bounds slices are reported in the module itself, before anything instantiates it.
    link: /guide/parameterization
    linkText: Parameterization
  - title: Timing in the type system
    details: Every signal declares the cycle it is valid on. Neo rejects mixing values from different pipeline stages, so a module can't silently have a different pipeline depth than its ports declare.
    link: /language-reference/timing
    linkText: Timing & clock domains
  - title: Clock-domain safety
    details: Every register names its clock and how it is reset, and every signal knows which clock it belongs to. Reading a signal from one clock domain in logic clocked by another is a compile-time error, not a bug found in silicon.
    link: /language-reference/timing#catching-clock-domain-crossings
    linkText: Clock domains
  - title: Safe ready/valid handshakes
    details: The built-in <code>Decoupled(T, clk)</code> interface carries data in an <code>Option(T)</code>, so data can't be read without checking that it's valid, and every branch must drive <code>ready</code>.
    link: /guide/decoupled
    linkText: Interfaces & Decoupled
  - title: Generic hardware, modern syntax
    details: Types are values you can pass as parameters. Build generic structs, tagged unions, and interfaces, and reuse logic with functions and <code>Array.map</code>, all in a language designed for hardware.
    link: /guide/modules
    linkText: Language guide
  - title: Readable output, live feedback
    details: Verified designs compile to readable SystemVerilog or FIRRTL for your existing simulation and synthesis flows. The built-in language server shows errors in your editor as you type.
    link: /guide/installation
    linkText: Installation & CLI
---

## Bugs Neo catches before you simulate

Parameterized hardware hides bugs that only some configurations trigger, and pipeline timing usually lives in comments. Neo makes both part of the language. Every error below is real compiler output.

<div class="neo-catch-grid">
<div class="neo-catch">

### A configuration nobody tested

`len` is a `UInt`, so it can be `0`, and then `len - 1` underflows. Neo reports this in the module itself, even if every current instance uses a nonzero length. Declaring `len: Pos` fixes it.

```neo
module Last(T: LogicType, len: UInt, t: Timing) {
  input data(t): Array(T, len),
  output last(t): T,
} {
  assign last = data[len - 1];
}
```

<div class="neo-catch-error">

```text
error[uint_underflow]: `UInt` subtraction `len - 1` may underflow below 0.
 --> main.neo:5:22
  |
5 |   assign last = data[len - 1];
  |                      ^^^^^^^
  = note: for example, when `len = 0`
```

</div>
</div>
<div class="neo-catch">

### Values from different pipeline stages

`product` is registered, so it's ready one cycle after `acc`. Adding them would combine data from two different inputs. Neo tracks the cycle of every signal and rejects the mismatch.

```neo
module MacStage(t: Timing) {
  input a(t): Int(32),
  input b(t): Int(32),
  input acc(t): Int(32),
  output out(t + 1): Int(32),
} {
  logic product(t + 1): Int(32) = Reg(a * b);
  assign out = product + acc;
}
```

<div class="neo-catch-error">

```text
error[timing_mismatch]: Incompatible timings `t + 1` and `t`.
 --> main.neo:8:16
  |
8 |   assign out = product + acc;
  |                ^^^^^^^^^^^^^
```

</div>
</div>
<div class="neo-catch">

### A forgotten handshake signal

When `a` has data, this arbiter never drives `b.ready`, so `b` can't tell whether its request was accepted. Every branch of a `comb` block must drive the same signals, so Neo catches it.

```neo
module Arbiter(T: LogicType, clk: Clock) {
  consumes a: Decoupled(T, clk),
  consumes b: Decoupled(T, clk),
  provides out: Decoupled(T, clk),
} {
  comb {
    match a.req {
      Valid(x) => {
        out.req = .Valid(x);
        a.ready = out.ready;
      },
      Invalid => {
        out.req = b.req;
        a.ready = 0;
        b.ready = out.ready;
      },
    }
  }
}
```

<div class="neo-catch-error">

```text
error[inconsistent_conditional_assignments]: All branches of a conditional inside `comb` must assign the exact same set of signals.
  --> main.neo:12:18
   |
12 |       Invalid => {
   |                  ^
```

</div>
</div>
<div class="neo-catch">

### A register that powers up anywhere

`armed` decides whether a button press toggles the light, but nothing resets it, so after power-up the first press may or may not count. Neo follows every register into the decisions it controls and asks for a reset value, or an explicit `noreset`.

```neo
module Toggle(clk: Clock) {
  input press(Dynamic(clk)): Bits(1),
  output reg light(Dynamic(clk)): Bits(1) = 0,
} {
  reg armed(Dynamic(clk)): Bits(1);
  seq clk {
    if armed && press {
      light = !light;
    };
    armed = !press;
  }
}
```

<div class="neo-catch-error">

```text
error[unreset_control_register]: `armed` controls the `if` condition on line 7, but has no reset value.
 --> main.neo:5:3
  |
5 |   reg armed(Dynamic(clk)): Bits(1);
  |   ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  = note: give it a reset value (`= v`), or mark it `noreset` if it is always written before it is read
```

</div>
</div>
<div class="neo-catch">

### An accidental clock-domain crossing

`a` runs on `t.clock` and `b` runs on `slow`, so wiring `a`'s output straight into `b` crosses clock domains without a synchronizer, and the value can go metastable. Neo tracks which clock drives every instance and rejects the connection.

```neo
module Stage(t: Timing) {
  input x(t): Bits(8),
  output y(t + 1): Bits(8),
} {
  assign y = Reg(x);
}

module Bridge(t: Timing, slow: Clock) {
  input x(t): Bits(8),
} {
  mod a = Stage(t);
  mod b = Stage(Timing(slow));
  assign a.x = x;
  assign b.x = a.y;
}
```

<div class="neo-catch-error">

```text
error[clock_domain_mismatch]: Clock domain mismatch: target expects clock domain `slow`, but source is in clock domain `t.clock`.
  --> main.neo:14:16
   |
14 |   assign b.x = a.y;
   |                ^^^
```

</div>
</div>
</div>

## Learn More

- **[Guide](/guide/)**: install Neo and learn the language one feature at a time.
- **[Comparison With Other HDLs](/guide/comparison)**: how Neo relates to SystemVerilog, Chisel, ROHD, and Filament.
- **[Language Reference](/language-reference/)**: exact rules, bit layouts, and the complete list of checks.
