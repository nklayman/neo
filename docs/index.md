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
  - title: Fast native simulation built in
    details: Compile directly to standalone C++20 that outperforms Verilator, write typed tests in Rust, and inspect waveforms in VS Code that keep your types.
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

## Fast native simulation, with typed waveforms

Because Neo knows every clock domain, reset policy, array layout, and pipeline stage at compile time, `neo-sim` compiles designs directly to standalone C++20 headers—coalescing gated clock domains, hoisting resets, caching state-only combinational logic, sinking idle logic under runtime guards, folding clocked assertions, compressing sparse bitmask loops, unpacking array registers, fusing verified feed-forward pipelines, and skipping idle `Option(T)` lanes. Pair it with type-safe Rust tests (`neo-test`) and interactive VS Code waveforms that keep enum names, struct fields, and union variants intact. [Read the simulation and testing guide](/guide/simulation-and-testing).

<div class="neo-sim-stats">
<div class="neo-sim-stat">
<div class="neo-sim-metric">10×–49× faster</div>

than Verilator on Neo's out-of-order CPU (4–32 ROB slots, GCC 13 and Clang 22), with **5×–20× shorter build times**.

</div>
<div class="neo-sim-stat">
<div class="neo-sim-metric">Up to 60× faster</div>

on fused and gated pipelines with AVX2 batching and valid-guarded `Option(T)` skipping, while matching Verilator bit-for-bit from cycle 0.

</div>
<div class="neo-sim-stat">
<div class="neo-sim-metric">Zero raw-bit hunting</div>

Record `.neowave` or `.vcd` traces, step forward and backward in VS Code, and view live decoded values inline on your Neo code.

</div>
</div>

| Design | Verilator | `neo-sim` | Speedup | Build speedup |
| --- | ---: | ---: | ---: | ---: |
| Out-of-order CPU (8 ROB slots, GCC 13) | 3.13 Mcyc/s | **47.6 Mcyc/s** | **15.2×** | **8.2×** (0.70 s vs 5.76 s) |
| Out-of-order CPU (16 ROB slots, Clang 22) | 2.04 Mcyc/s | **49.8 Mcyc/s** | **24.4×** | **8.6×** (0.87 s vs 7.46 s) |
| Out-of-order CPU (32 ROB slots, GCC 13) | 0.96 Mcyc/s | **45.8 Mcyc/s** | **47.8×** | **19.6×** (0.70 s vs 13.74 s) |
| 2-stage ALU pipeline (`alu_pipeline.neo`) | 29.9 Mcyc/s | **157.3 Mcyc/s** | **5.3×** | **57×** (0.08 s vs 4.59 s) |
| 8-stage fused pipeline (`OpenLoopVectorized`) | 33.5 Mcyc/s | **2019.2 Mcyc/s** | **60.3×** | **56×** (0.08 s vs 4.58 s) |
| 8-stage gated pipeline (10% bursty) | 34.0 Mcyc/s | **1702.2 Mcyc/s** | **50.0×** | **58×** (0.08 s vs 4.69 s) |
| 16-stage `Option` pipeline (10% bursty) | 30.2 Mcyc/s | **1168.5 Mcyc/s** | **38.7×** | **19.4×** (0.25 s vs 4.85 s) |

<div class="neo-sim-footnote">

Medians of 9 rotating-order trials compiled with identical `-O3 -std=c++20 -march=native -DNDEBUG` flags and verified cycle-by-cycle against Icarus or Verilator. See the [processor benchmarks](/guide/processor#benchmark-simulation-speed) for the full ROB 4–32 tables and reproduction commands, or [play Doom live in your browser](/doom) running on the exact same Neo RV32IM out-of-order CPU compiled with `neo-sim` vs Verilator side by side.

</div>

Click a cycle below to inspect typed waveforms and inline values, just as they appear in Neo's VS Code extension.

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
