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
      text: Try Playground
      link: /playground

heroDetails: Neo checks pipeline timing, clock domains, resets, and parameterized modules for every allowed value as you type—then compiles to readable SystemVerilog, FIRRTL, Dyno-IR, or a native C++20 simulator.

featuresHeader:
  eyebrow: Core guarantees
  title: Hardware invariants enforced before simulation
  lead: Neo moves timing, reset, width, and clock-domain rules out of conventions and into the compiler—then emits readable RTL or fast C++20.

features:
  - icon: '<svg xmlns="http://www.w3.org/2000/svg" width="20" height="20" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M12 22s8-4 8-10V5l-8-3-8 3v7c0 6 8 10 8 10z"/><path d="m9 12 2 2 4-4"/></svg>'
    title: Checked for every parameter
    details: Neo checks a module against every allowed parameter value, not just the ones you instantiate. Width mismatches and out-of-bounds slices are reported in the module itself.
    link: /guide/parameterization
    linkText: Parameterization & loops
  - icon: '<svg xmlns="http://www.w3.org/2000/svg" width="20" height="20" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><circle cx="12" cy="12" r="9"/><polyline points="12 7 12 12 15.5 14"/></svg>'
    title: Timing in the type system
    details: Every signal declares the cycle it is valid on. Mixing values from different pipeline stages is a compile error.
    link: /guide/timing-and-clocks
    linkText: Timing & clock domains
  - icon: '<svg xmlns="http://www.w3.org/2000/svg" width="20" height="20" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><rect x="4" y="11" width="16" height="10" rx="2"/><path d="M8 11V7a4 4 0 0 1 8 0v4"/></svg>'
    title: Clock-domain safety
    details: Every signal belongs to a clock. Reading it from logic on another clock is a compile error, not a bug you find in silicon.
    link: /guide/timing-and-clocks#clock-domain-safety
    linkText: Clock domains
  - icon: '<svg xmlns="http://www.w3.org/2000/svg" width="20" height="20" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M8 3 4 7l4 4"/><path d="M4 7h16"/><path d="m16 21 4-4-4-4"/><path d="M20 17H4"/></svg>'
    title: Safe ready/valid handshakes
    details: The built-in <code>Decoupled</code> interface won't let you read data without checking that it's valid, or forget to drive <code>ready</code>.
    link: /guide/decoupled
    linkText: Interfaces and Decoupled
  - icon: '<svg xmlns="http://www.w3.org/2000/svg" width="20" height="20" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><polygon points="12 2 2 7 12 12 22 7 12 2"/><polyline points="2 12 12 17 22 12"/><polyline points="2 17 12 22 22 17"/></svg>'
    title: Generic hardware
    details: Types are values you can pass as parameters. Build generic structs, tagged unions, and interfaces, and reuse logic with functions.
    link: /guide/modules
    linkText: Language guide
  - icon: '<svg xmlns="http://www.w3.org/2000/svg" width="20" height="20" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><polygon points="13 2 3 14 12 14 11 22 21 10 12 10 13 2"/></svg>'
    title: Fast native simulation built in
    details: Compile directly to standalone C++20 that outperforms Verilator, write typed tests in Rust, and inspect waveforms in VS Code that keep your types.
    link: /guide/simulation-and-testing
    linkText: Simulation and testing
---

<section class="neo-band">

<div class="neo-band-head">

<p class="neo-eyebrow">Static validation</p>

## Bugs Neo catches before you simulate

Rules about resets, handshakes, and clock domains usually live in comments and conventions. Neo makes them part of the language. Every error below is real compiler output.

</div>

<div class="neo-catch-grid">

<article class="neo-catch">

<div class="neo-catch-info">

### A multi-driver bug in a generate loop

This bank swizzle passes for every power of two, so typical tests miss it. When `n` is a multiple of 3, two loop iterations drive the same output; Neo checks every valid `n` and reports a colliding pair.

<p class="neo-catch-link"><a href="/guide/parameterization#generate-loops-for">Generate loops &amp; symbolic bounds →</a></p>

</div>

<div class="neo-catch-code">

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

</article>

<article class="neo-catch">

<div class="neo-catch-info">

### An unreset control register

If `full` powers up as `1`, this skid buffer sends garbage downstream. Neo requires a reset on `full` because it controls an `if`, while leaving `data` alone so you don't pay for reset fanout on a wide bus.

<p class="neo-catch-link"><a href="/guide/registers-and-resets">Registers &amp; resets →</a></p>

</div>

<div class="neo-catch-code">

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

</article>

<article class="neo-catch">

<div class="neo-catch-info">

### A forgotten handshake signal

When `a` has data, this arbiter never drives `b.ready`, so `b` can't tell whether its request was accepted. Neo enforces latch-free completeness by requiring every `comb` branch to drive the same signals.

<p class="neo-catch-link"><a href="/guide/decoupled">Interfaces &amp; Decoupled →</a></p>

</div>

<div class="neo-catch-code">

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

</article>

<article class="neo-catch">

<div class="neo-catch-info">

### An accidental clock-domain crossing

`count` is updated on `fast` and read on `slow` without a synchronizer, risking metastability and torn reads. Neo tracks the clock domain of every signal and register and rejects the cross-domain read.

<p class="neo-catch-link"><a href="/guide/timing-and-clocks#clock-domain-safety">Timing &amp; clock domains →</a></p>

</div>

<div class="neo-catch-code">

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

</article>

</div>

</section>

<section class="neo-band neo-band--tinted">

<div class="neo-band-head">

<p class="neo-eyebrow">Native simulation</p>

## Fast native simulation

Because Neo knows every clock domain, reset policy, array layout, and pipeline stage at compile time, `neo-sim` compiles designs directly to standalone C++20 headers without Verilator's convergence loops or bit-flattening overhead. Pair it with type-safe Rust unit tests (`neo-test`) and interactive VS Code waveforms that preserve enum names, struct fields, and union variants. [Read the simulation and testing guide](/guide/simulation-and-testing).

</div>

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

<p class="neo-table-scroll-hint" aria-hidden="true">Swipe table horizontally to view all columns →</p>

<div class="neo-table-wrap">

| Design | Verilator | `neo-sim` | Speedup | Build speedup |
| --- | ---: | ---: | ---: | ---: |
| Out-of-order CPU (8 ROB slots, GCC 13) | 3.13 Mcyc/s | **47.6 Mcyc/s** | **15.2×** | **8.2×** (0.70 s vs 5.76 s) |
| Out-of-order CPU (16 ROB slots, Clang 22) | 2.04 Mcyc/s | **49.8 Mcyc/s** | **24.4×** | **8.6×** (0.87 s vs 7.46 s) |
| Out-of-order CPU (32 ROB slots, GCC 13) | 0.96 Mcyc/s | **45.8 Mcyc/s** | **47.8×** | **19.6×** (0.70 s vs 13.74 s) |
| 8-stage fused pipeline (vectorized batch) | 33.5 Mcyc/s | **2019.2 Mcyc/s** | **60.3×** | **56×** (0.08 s vs 4.58 s) |
| 8-stage gated pipeline (10% bursty) | 34.0 Mcyc/s | **1702.2 Mcyc/s** | **50.0×** | **58×** (0.08 s vs 4.69 s) |

</div>

<div class="neo-sim-footnote">

Medians of 9 rotating-order trials compiled with identical `-O3 -std=c++20 -march=native -DNDEBUG` flags and verified cycle-by-cycle against Icarus or Verilator. See the [processor benchmarks](/guide/processor#benchmark-simulation-speed) for the full ROB 4–32 tables, 2-stage ALU pipeline (5.3×), 16-stage `Option` pipeline (38.7×), and reproduction commands.

</div>

<div class="neo-doom-callout">
  <div class="neo-doom-callout-text">
    <p class="neo-doom-callout-title">Play Doom live on Neo RTL in your browser</p>
    <p class="neo-doom-callout-body">Watch Neo's synthesizable RV32IM out-of-order CPU run real Doom in parallel Web Workers—<code>neo-sim</code> (~25 KB WASM) side by side against Verilator (~132 KB WASM).</p>
  </div>
  <div class="neo-doom-callout-actions">
    <a class="neo-btn-brand" href="/doom">Launch Doom Demo</a>
    <a class="neo-callout-link" href="/guide/riscv-cpu">RV32IM CPU architecture →</a>
  </div>
</div>

</section>

<section class="neo-band">

<div class="neo-band-head">

<p class="neo-eyebrow">Waveforms &amp; Rust tests</p>

## Inspect typed waveforms, not raw bitstrings

Click any cycle below to inspect decoded structs, enums, tagged unions, and inline source values just as they appear in Neo's VS Code extension.

</div>

<div class="neo-wide neo-sim">
<NeoSimShowcase />
</div>

</section>

<section class="neo-band neo-band--tinted neo-band--last">

<div class="neo-band-head">

<p class="neo-eyebrow">Next steps</p>

## Explore Neo

Jump into the interactive playground, follow the guide, or browse the full specification.

</div>

<div class="neo-learn-grid">
  <a class="neo-learn-card" href="/playground">
    <span class="neo-learn-card-head">
      <span class="neo-learn-card-title">Browser Playground</span>
      <span class="neo-learn-card-arrow" aria-hidden="true">→</span>
    </span>
    <span class="neo-learn-card-desc">Edit Neo live with Z3 validation, LSP autocomplete, and SystemVerilog, FIRRTL, Dyno-IR, and HW-IR output.</span>
  </a>
  <a class="neo-learn-card" href="/guide/">
    <span class="neo-learn-card-head">
      <span class="neo-learn-card-title">Guide</span>
      <span class="neo-learn-card-arrow" aria-hidden="true">→</span>
    </span>
    <span class="neo-learn-card-desc">Install Neo and learn modules, timing, resets, parameterization, and simulation step by step.</span>
  </a>
  <a class="neo-learn-card" href="/guide/comparison">
    <span class="neo-learn-card-head">
      <span class="neo-learn-card-title">Comparison with other HDLs</span>
      <span class="neo-learn-card-arrow" aria-hidden="true">→</span>
    </span>
    <span class="neo-learn-card-desc">How Neo compares to SystemVerilog, Chisel, SpinalHDL, ROHD, and Filament.</span>
  </a>
  <a class="neo-learn-card" href="/language-reference/">
    <span class="neo-learn-card-head">
      <span class="neo-learn-card-title">Language Reference</span>
      <span class="neo-learn-card-arrow" aria-hidden="true">→</span>
    </span>
    <span class="neo-learn-card-desc">Exact syntax, bit layouts, static checks, and code generation backends.</span>
  </a>
</div>

</section>
