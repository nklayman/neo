---
# https://vitepress.dev/reference/default-theme-home-page
layout: home

hero:
  name: "Neo"
  tagline: A modern HDL for building hardware you can trust
  actions:
    - theme: brand
      text: Get started
      link: /guide/
    - theme: alt
      text: Try it in your browser
      link: "#neo-playground-heading"

heroDetails: Neo checks pipeline timing, clock domains, and resets as you type, and checks parameterized modules for every value their parameters can take. It compiles to readable SystemVerilog, so it fits the tools you already use.

features:
  - title: Checked for every parameter
    details: Neo checks a module against every allowed parameter value, not just the ones you instantiate. Width mismatches and out-of-bounds slices are reported in the module itself.
    link: /guide/parameterization
    linkText: Parameterization
  - title: Timing in the type system
    details: Every signal declares the cycle it is valid on. Mixing values from different pipeline stages is a compile error.
    link: /language-reference/timing
    linkText: Timing
  - title: Clock-domain safety
    details: Every signal belongs to a clock. Reading it from logic on another clock is a compile error, not a bug you find in silicon.
    link: /language-reference/timing#catching-clock-domain-crossings
    linkText: Clock domains
  - title: Safe ready/valid handshakes
    details: The built-in <code>Decoupled</code> interface won't let you read data without checking that it's valid, or forget to drive <code>ready</code>.
    link: /guide/decoupled
    linkText: Interfaces and Decoupled
  - title: Generic hardware
    details: Types are values you can pass as parameters. Build generic structs, tagged unions, and interfaces, and reuse logic with functions.
    link: /guide/modules
    linkText: Language guide
  - title: Simulation and testing built in
    details: Simulate with a compiled C++ model, write tests in Rust, and debug waveforms in VS Code that keep your types.
    link: /guide/simulation-and-testing
    linkText: Simulation and testing
---

## Bugs Neo catches before you simulate

Rules about resets, handshakes, and clock domains usually live in comments and conventions. Neo makes them part of the language. Every error below is real compiler output.

<div class="neo-catch-grid">
<div class="neo-catch">

### A multi-driver bug in a generate loop

This bank swizzle works for every power of two, so typical tests pass. When `n` is a multiple of 3, two iterations drive the same output. Neo checks the loop for all `n` and reports a pair that collides.

```neo
module BankSwizzle(T: LogicType, n: UInt, t: Timing)
where n >= 2 {
  input inp(t): Array(T, n);
  output out(t): Array(T, n);
} {
  for i in 0..n {
    assign out[(i * 3) % n] = inp[i];
  }
}
```

<div class="neo-catch-error">

```neo-diag
error[multi_assignment]: Signal `out[3 * i % n]` may be assigned by multiple iterations of `for` loop.
 --> main.neo:6:3
  |
6 |   for i in 0..n {
  |   ^^^^^^^^^^^^^^^
  = note: for example, when `n = 3`, `i = 1`, `i' = 2`
```

</div>
</div>
<div class="neo-catch">

### An unreset control register

If `full` powers up as `1`, this skid buffer sends garbage downstream. Neo requires a reset for `full` because it controls an `if`. It leaves `data` alone, so you don't pay for reset fanout on a wide bus.

```neo
module SkidBuf(T: LogicType, clk: Clock) {
  consumes inp: Decoupled(T, clk);
  provides out: Decoupled(T, clk);
} {
  reg full(Dynamic(clk)): Bits(1);
  reg data(Dynamic(clk)): T;
  assign inp.ready = !full || out.ready;
  comb {
    out.req = if full { .Valid(data) } else { inp.req };
  }
  seq clk {
    if inp.ready {
      match inp.req {
        Valid(x) => { full = !out.ready; data = x; },
        Invalid => { if out.ready { full = 0; }; },
      };
    };
  }
}
```

<div class="neo-catch-error">

```neo-diag
error[unreset_control_register]: `full` controls the `if` condition on line 9, but has no reset value.
 --> main.neo:5:3
  |
5 |   reg full(Dynamic(clk)): Bits(1);
  |   ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  = note: give it a reset value (`= v`), or mark it `noreset` if it is always written before it is read
```

</div>
</div>
<div class="neo-catch">

### A forgotten handshake signal

When `a` has data, this arbiter never drives `b.ready`, so `b` can't tell whether its request was accepted. Neo requires every branch of a `comb` block to drive the same signals.

```neo
module Arbiter(T: LogicType, clk: Clock) {
  consumes a: Decoupled(T, clk);
  consumes b: Decoupled(T, clk);
  provides out: Decoupled(T, clk);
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

```neo-diag
error[inconsistent_conditional_assignments]: `match` arm inside `comb` does not assign `b.ready`.
 --> main.neo:8:7
  |
8 |       Valid(x) => {
  |       ^^^^^^^^
note: `b.ready` is assigned in another arm here
  --> main.neo:15:9
   |
15 |         b.ready = out.ready;
   |         -------
```

</div>
</div>
<div class="neo-catch">

### An accidental clock-domain crossing

`count` is updated on `fast` and read on `slow` without a synchronizer, which risks metastability and torn reads. Neo tracks the clock domain of every register and rejects the read.

```neo
module EventCounter(fast: Clock, slow: Clock) {
  input event(Dynamic(fast)): Bits(1);
  output reg snapshot(Dynamic(slow)): Int(16) = 0#16;
} {
  reg count(Dynamic(fast)): Int(16) = 0#16;
  seq fast {
    if event {
      count = count + 1#16;
    };
  }
  seq slow {
    snapshot = count;
  }
}
```

<div class="neo-catch-error">

```neo-diag
error[clock_domain_mismatch]: Cannot read signal in clock domain `fast` inside `seq` block clocked by `slow`.
  --> main.neo:12:16
   |
12 |     snapshot = count;
   |                ^^^^^
```

</div>
</div>
</div>

## Waveforms that keep your types

Neo's simulator records enum names, struct fields, and union variants instead of raw bits. This is the waveform viewer from Neo's VS Code extension. Click a cycle and the values appear in your code, just as they do in the editor. [Read the simulation and testing guide](/guide/simulation-and-testing).

<div class="neo-wide neo-sim">
<NeoSimShowcase />
</div>

## Learn more

<div class="neo-learn-grid">
<div>

[Guide](/guide/)

Install Neo and learn the language one feature at a time.

</div>
<div>

[Comparison with other HDLs](/guide/comparison)

How Neo relates to SystemVerilog, Chisel, ROHD, and Filament.

</div>
<div>

[Language reference](/language-reference/)

Exact rules, bit layouts, and the complete list of checks.

</div>
</div>
