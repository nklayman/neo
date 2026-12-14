---
# https://vitepress.dev/reference/default-theme-home-page
layout: home

hero:
  name: "Neo"
  tagline: A modern HDL for building hardware you can trust
  actions:
    - theme: brand
      text: Get Started
      link: /guide/
    - theme: alt
      text: Interactive Waveform Demo
      link: "#neo-sim-showcase"
    - theme: alt
      text: Try It in Your Browser
      link: "#neo-playground-heading"
    - theme: alt
      text: View on GitHub
      link: https://github.com/nklayman/neo

heroDetails: Neo checks pipeline timing, clock domains, and register resets as you write, and uses symbolic validation to check parameterized modules for every valid parameter value. Validated designs compile to readable SystemVerilog, FIRRTL, Dyno-IR, or a native C++20 simulator with typed <code>.neowave</code> waveforms, VS Code live debugging, and Rust unit tests.

features:
  - title: Validated for every parameter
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
  - title: Fast simulation & typed waveforms
    details: Compile verified designs to a fused C++20 simulator with typed <code>.neowave</code> waveforms (plus <code>.vcd</code> export), Pipeline-Aligned VS Code debugging with inline value overlays, and type-safe Rust unit tests with automatic failure-replay traces.
    link: /guide/simulation-and-testing
    linkText: Simulation & Rust testing
---

## Bugs Neo catches before you simulate

Generate-loop collisions, reset discipline, handshakes, and clock domains usually live in comments and conventions. Neo makes them part of the language. Every error below is real compiler output.

<div class="neo-catch-grid">
<div class="neo-catch">

### A multi-driver bug in a generate loop

Strided bank swizzling works for every power of two (`2, 4, 8, 16, 32, …`), so typical tests never trip it. Whenever `n` is a multiple of 3, two different iterations short-circuit onto the same output slot. Neo checks the loop symbolically across all `n` and hands back the colliding iterations.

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

If `full` powers up as `1`, this skid buffer immediately emits garbage `data` downstream. Neo flags `full` because it controls the `if` mux — while leaving the datapath register `data` alone so you don't pay reset fanout on wide buses.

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

When `a` has data, this arbiter never drives `b.ready`, so `b` can't tell whether its request was accepted. Every branch of a `comb` block must drive the same signals, so Neo catches it.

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

`count` is incremented on `fast` and read straight into `snapshot` on `slow` without a synchronizer, which causes metastability and torn multi-bit reads. Neo tracks which clock domain owns every register and rejects the cross-domain read.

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

## Learn more

<div class="neo-learn-grid">
<div>

[Guide](/guide/)

Install Neo and learn the language one feature at a time.

</div>
<div>

[Simulation, Waveforms & Rust Testing](/guide/simulation-and-testing)

Run fused C++20 simulations, inspect typed `.neowave` traces in VS Code, and write Rust unit tests.

</div>
<div>

[Language reference](/language-reference/)

Exact rules, bit layouts, and the complete list of checks.

</div>
</div>
