# Timing & Clock Domains

In SystemVerilog, nothing stops you from adding a stage-1 wire to a stage-2 wire, or reading a register clocked by `clk_a` inside logic clocked by `clk_b`. Neo prevents both classes of bugs at compile time by making **cycle timing** and **clock domains** part of every signal's type.

Neo has **no implicit clock**. Purely combinational modules have no clock ports at all, and every register names the clock it runs on.

## Three Kinds of Timing

Every port, `logic`, and `reg` carries a timing in parentheses after its name (omitting it means `Constant`):

1. **`Constant`**: Never changes—literals (`42#32`, `"1010"`), enum variants, and signals with no timing annotation. Compatible with any timing and any clock.
2. **`SingleCycle` (`t`, `t + 1`, `t + n`)**: Valid on a specific cycle relative to a `t: Timing` parameter. Ideal for pipelines where stage alignment matters.
3. **`Dynamic(clk)`**: May change on any cycle of clock `clk`. Ideal for FSMs, ready/valid [`Decoupled`](/guide/decoupled) handshakes, memory ports, and control signals.

## Building Cycle-Checked Pipelines

Inside a module parameterized by `t: Timing`, combinational logic preserves timing (`t` stays `t`), while registers advance timing by one cycle (`t` becomes `t + 1`). Both `seq t.clock { ... }` and `Reg(x)` advance a value by one cycle on `t`'s clock:

```neo
@top
module MacPipeline(t: Timing) {
  input a(t): Int(16);
  input b(t): Int(16);
  input c(t): Int(32);
  output out(t + 2): Int(32);
} {
  reg prod(t + 1): Int(32);
  reg c_d1(t + 1): Int(32);

  seq t.clock {
    prod = a.fullMul(b);
    c_d1 = c;
  }

  assign out = Reg(prod + c_d1);
}
```

If you tried to compute `prod + c` directly, Neo would reject it immediately because `prod` is valid at `t + 1` while `c` is valid at `t`.

You can also delay a signal by multiple cycles at once with `Reg(x, cycles: n)`, and compute latencies in the I/O block with `let`:

```neo
module DelayLine(latency: UInt, t: Timing)
where latency >= 1 {
  input x(t): Int(32);
  output y(t + latency): Int(32);
} {
  assign y = Reg(x, cycles: latency);
}
```

## Clock-domain safety

Modules with multiple clocks take `Clock` parameters (or multiple `Timing` parameters). Each `Clock` parameter identifies an independent clock domain:

```neo
module Stage(w: UInt, t: Timing)
where w >= 1 {
  input d(t): Int(w);
  output y(t + 1): Int(w);
} {
  assign y = Reg(d + 1#w);
}

@top
module DualClock(clk_a: Clock, clk_b: Clock) {
  input in_a(Dynamic(clk_a)): Int(16);
  output out_a(Dynamic(clk_a)): Int(16);
  input in_b(Dynamic(clk_b)): Int(8);
  output out_b(Dynamic(clk_b)): Int(8);
} {
  mod sa = Stage(16, Dynamic(clk_a));
  mod sb = Stage(8, Dynamic(clk_b));
  assign {
    sa.d = in_a;
    sb.d = in_b;
    out_a = sa.y;
    out_b = sb.y;
  }
}
```

Notice how `Stage` is written once with `t: Timing`, then instantiated with `Dynamic(clk_a)` and `Dynamic(clk_b)` to run on two separate clocks.

Neo rejects any accidental crossing between unrelated clocks:

- Reading a `clk_a` signal inside `seq clk_b { ... }` or combining signals from different clocks in one expression is an error (`clock_domain_mismatch`).
- Assigning a `clk_a` register inside `seq clk_b { ... }` is an error.
- Separate `Timing` parameters (`ta: Timing, tb: Timing`) are treated as distinct clocks unless constrained with `where tb.clock == ta.clock`:

```neo
module SharedClock(ta: Timing, tb: Timing)
where tb.clock == ta.clock {
  input a(ta): Int(8);
  output reg y(ta + 1): Int(8);
} {
  seq tb.clock {
    y = a;
  }
}
```

## Gated Clocks

`clk.gate(en)` derives a clock that ticks only on edges where the 1-bit signal `en` is `1`. Any pipeline or module instantiated on `Dynamic(clk.gate(en))` stalls when `en` is `0` without rewriting its internal stage logic:

```neo
module Stages(t: Timing) {
  input x(t): Int(32);
  output y(t + 2): Int(32);
} {
  reg a(t + 1): Int(32);
  reg b(t + 2): Int(32);
  seq t.clock {
    a = x * 3#32;
    b = a + 1#32;
  }
  assign y = b;
}

@top
module Stallable(clk: Clock(reset: sync)) {
  input stall(Dynamic(clk));
  input x(Dynamic(clk)): Int(32);
  output y(Dynamic(clk)): Int(32);
} {
  logic go(Dynamic(clk)) = !stall;
  mod p = Stages(Dynamic(clk.gate(go)));
  assign p.x = x;
  assign y = p.y;
}
```

Neo generates gated clocks in **enable mode** (updating registers under `if (en)` on the root clock, with an extra `<clock>_en` port on specialized submodules—no gated clock trees or latches), and keeps resets ungated so resetting `Stallable` still clears or initializes `p` even when `stall` is high.

## Crossing Clock Domains (`Synchronize`)

To move a 1-bit control or handshake signal safely from `clk_a` to `clk_b`, wrap it in `Synchronize`:

```neo
@top
module Bridge(clk_a: Clock(reset: async), clk_b: Clock) {
  let clk_b_r = clk_b.withResetFrom(clk_a);
  input pulse_a(Dynamic(clk_a)): Bits(1);
  output reg seen_b(Dynamic(clk_b_r)): Bits(1) = 0#1;
  output seen_b3(Dynamic(clk_b)): Bits(1);
} {
  assign seen_b3 = Synchronize(pulse_a, clk_b, stages: 3);
  seq clk_b_r {
    seen_b = Synchronize(pulse_a, clk_b); // default 2 stages
  }
}
```

`Synchronize(x, clk)` creates a chain of unreset flip-flops on `clk` (2 stages by default, or `stages: n` where Z3 can prove `n >= 2`) and produces a `Dynamic(clk)` signal. Only 1-bit scalar values (`Bits(1)` or `Int(1)`) are accepted, and constants do not need synchronization.

## Attaching Resets Across Domains (`withResetFrom`)

When a secondary clock enters a `@top` module without its own reset pin, `clk_b.withResetFrom(clk_a)` generates a 2-stage asynchronous-assert, synchronous-release reset synchronizer on `clk_b` driven by `clk_a`'s reset (like `clk_b_r` above). Registers and child modules on `clk_b_r` interoperate freely with signals on `clk_b`, while gaining a valid synchronized reset.

For exact subtyping rules (`Constant <= SingleCycle <= Dynamic`), `Synchronize`, generated clock port naming, and gated-clock crossing rules, see the [Timing & Clock Domains Reference](/language-reference/timing) and [Registers & Resets Reference](/language-reference/registers-and-resets).
