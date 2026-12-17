# Timing & Clock Domains

Inspired by [Filament](https://filamenthdl.com/), every logic value in Neo has a **cycle timing** (the cycle when it is valid) and a **clock**. This lets Neo catch pipeline misalignment (such as adding a cycle-`t` signal to a cycle-`t + 1` signal) and accidental clock-domain crossings (CDC) at compile time.

In a port or `logic` declaration, the timing goes in parentheses after the name: `input a(t)`, `output y(t + 2)`, `input ready(Dynamic(clk))`. Leaving it out means `Constant`.

Neo has no implicit clock. Every register names the clock it runs on, and a purely combinational module has no clock at all.

## Clocks

`Clock` is a compile-time type, like `UInt`, `Bool`, `LogicType`, and `Timing`. A `Clock` value identifies a clock domain. It is not a logic type: it can't be used in expressions, stored in a `logic`, or read as data.

A clock comes from:

| Source | Example |
| --- | --- |
| A `Clock` parameter | `module M(clk: Clock)` |
| A timing's clock | `t.clock` |
| A [gated clock](#gated-clocks) | `clk.gate(en)` |

Input clocks are always parameters. Writing `input clk: Clock` is an error.

Clocks support `==` and `!=`, which produce a compile-time `Bool`, so they can appear in `where` clauses.

## Kinds of Timing

There are three kinds of timing, ordered from most to least specific:

```text
Constant  <=  SingleCycle(trigger, offset, clock)  <=  Dynamic(clock)
```

### 1. `Constant` (Bottom)

- Written by omitting the timing annotation (e.g., `logic mask: Bits(4) = "1010";`). Literals (`42#32`, `"0101"`, `0`, `1`), enum variants, payload-less union variants, and `b.toBits()` are also `Constant`.
- Can be used with **any** timing and on **any** clock, because the value never changes.
- A `Constant` target can only be assigned a `Constant` value.

### 2. `SingleCycle(trigger, offset, clock)`

- A value that is valid on one particular cycle: `offset` cycles of `clock` after the cycle `trigger`. In source code this is written `t`, `t + 1`, etc.
- Created by:
  - A `t: Timing` module or interface parameter. It has its own trigger and its own clock, `t.clock`.
  - `Timing(c)`, which creates a fresh trigger on clock `c`.
  - Arithmetic `t + n` where `t: Timing` and `n: UInt`: `n` cycles of `t.clock` after `t`.
- A target with timing `t + n` accepts a `Constant`, or a value with exactly the same timing `t + n` on the same clock. To get from `t` to `t + 1`, go through a register (see [below](#cycle-advancement-seq-and-reg)).
- A `Dynamic` value can never be assigned to a `SingleCycle` target, because it isn't known to be valid on that cycle.

### 3. `Dynamic(c)` (Top on clock `c`)

- A value that may change on any cycle of clock `c`. Written `(Dynamic(c))`, for example `input ready(Dynamic(clk))` or `input ready(Dynamic(t.clock))`.
- Used for handshakes (such as `Decoupled(T, c)`'s `ready` and `req`), state machines, and control signals that aren't tied to a fixed pipeline cycle.
- Accepts a value of any timing on the same clock.

## Combining Timings

When an expression combines several values (operators like `a + b` or `a ## b`, struct and tuple literals, `Array.select(idx)`, or the branches of `if`/`case`/`match`), its timing is the least specific of their timings:

- A `Constant` combined with anything takes the other value's timing.
- Two `SingleCycle` values must have exactly the same timing (e.g., both `t + 1`); otherwise it's a timing mismatch error.
- If either value is `Dynamic`, the result is `Dynamic`.
- Combining non-constant values on different clocks is an error.

## Cycle Advancement (`seq` and `Reg`)

Registers are the only way to move a value to a later cycle:

- `seq c { ... }` is a block of registers clocked by `c`, where `c` is any `Clock` expression, such as `seq clk { ... }` or `seq t.clock { ... }`. Only registers (declared with `reg` or `output reg`, see [Registers & Resets](/language-reference/registers-and-resets)) can be assigned in it. Assigning to a register adds one cycle: a `t` value drives a `t + 1` target. (`Constant` and `Dynamic` values stay `Constant` and `Dynamic`.) Every value read or written inside the block must be on `c`.
- A `logic` declared *inside* a `seq` block is a combinational temporary and does **not** add a cycle.
- `Reg(x)` registers `x` on `x`'s own clock, so its result is one cycle later than `x`. `Reg` of a constant is an error, because a constant has no clock. `Reg(x, cycles: n)` delays it by `n` cycles instead. `Reg(x, reset: v)` and `Reg(x, noreset)` set its reset.

```neo
@top
module Pipeline(t: Timing) {
  input x(t): Int(32);
  output y(t + 2): Int(32);
} {
  reg s1(t + 1): Int(32);

  seq t.clock {
    logic doubled(t): Int(32) = x + x; // seq-local combinational temp
    s1 = doubled;                      // t -> t + 1
  }

  assign y = Reg(s1);                  // t + 1 -> t + 2, on t.clock
}
```

## Timing Parameters Assume Nothing

Inside a module, values on two different timing parameters are on different clocks, even if a caller happens to pass the same clock to both. A module that needs two parameters to share a clock declares it, and Neo checks it at every instantiation:

```neo
module Dual(ta: Timing, tb: Timing)
where tb.clock == ta.clock {
  input a(ta): Int(8);
  input b(tb): Int(8);
  output reg y(ta + 1): Int(8);
} {
  seq tb.clock {
    y = a; // OK: `tb.clock` is `ta.clock`
  }
}
```

Without the `where` clause, `seq tb.clock { y = a; }` is a clock-domain error. Instantiating `Dual(Timing(clk_a), Timing(clk_b))` fails the `where` check.

A `clk: Clock` parameter provides a clock with no trigger, for modules that only need a clock, such as handshake stages:

```neo
module Inc(clk: Clock) {
  consumes in: Decoupled(Int(8), clk);
  provides out: Decoupled(Int(8), clk);
} {
  assign in.ready = out.ready;
  comb {
    out.req = match in.req {
      Valid(x) => .Valid(x + 1#8),
      Invalid => .Invalid,
    };
  }
}
```

## Instantiating Modules on a Clock

A module's clocks are whatever its caller passes. Each instance's ports are on the clocks of its `Timing` and `Clock` arguments:

```neo
module Stage(t: Timing) {
  input x(t): Int(8);
  output y(t + 1): Int(8);
} {
  assign y = Reg(x);
}

@top
module Top(clk_a: Clock, clk_b: Clock) {
  // ...
} {
  mod sa = Stage(Timing(clk_a)); // sa's registers run on clk_a
  mod sb = Stage(Timing(clk_b)); // sb's registers run on clk_b
}
```

`sa`'s ports are on `clk_a` and `sb`'s are on `clk_b`, so connecting one to the other is a clock-domain crossing error. A module can have cycle-timed ports on any number of clocks, one per timing parameter.

## Gated Clocks

`c.gate(en)` is the clock `c`, ticking only on the edges where the 1-bit signal `en` is 1. Registers on a gated clock hold their value on every other edge, so one gated clock stalls a whole pipeline:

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
  input stall(Dynamic(clk)): Bits(1);
  input x(Dynamic(clk)): Int(32);
  output y(Dynamic(clk)): Int(32);
} {
  logic go(Dynamic(clk)) = !stall;
  mod p = Stages(Dynamic(clk.gate(go))); // `p` advances only when `go` is 1
  assign p.x = x;
  assign y = p.y;
}
```

`Stages` is checked once against its own signature, as for any clock: `y` is two edges of `t.clock` after `x`. On a gated clock those are two *enabled* edges.

- `en` must be a named 1-bit signal on `c` (a port, `logic` or register). For an expression, declare a `logic` first, as `go` above. Its value just before an edge decides whether that edge ticks.
- `c.gate(en)` written twice is the same clock. Gating different signals gives different clocks. A gated clock can be gated again: `c.gate(a).gate(b)` ticks when both are 1.
- A gated clock has its source's reset, and reset is not gated: while it is active, registers on the gated clock reset on every edge of the source.
- The enable is a control decision for the [reset rules](/language-reference/registers-and-resets), so a register that drives it needs a reset value or `noreset`.
- A [clocked assertion](/language-reference/verification#clocked-properties) in `seq c.gate(en)` is checked only on enabled edges.
- `let g = clk.gate(go);` names a gated clock for reuse.

### Crossing between a clock and its gated clocks

A clock and the clocks gated from it are synchronous, since every edge of a gated clock is an edge of its source. Neo doesn't know *which* edges tick, so cycle offsets on one can't be compared with offsets on another:

- A `Dynamic` target on either clock accepts a value from the other, of any timing. In the example, `p.x` (`Dynamic` on the gated clock) is driven from `x` (`Dynamic(clk)`), and `p.y` drives `y`.
- A `SingleCycle` target never accepts a value from the other clock (`clock_domain_mismatch`).
- Combining values of different clocks in one family, such as `p.y + x`, gives a `Dynamic` value on the ungated source clock.
- A `seq` block on either clock may read values of the other. The assignment rules above still apply.

### Hardware

By default (`--clock-mode enable`), gated and divided clocks are lowered in *enable mode*: registers run on the root source clock and update under `if (en)` (or a shared divider phase enable), so no derived clock net or latch is created. A module that receives a gated clock is specialized with one extra input per gated clock, `<clock port>_en` (for example `t_clk_en` in `Stages_gated_t_sync`), and its instances are connected to the caller's enable. An RTL child module returning `output clk_out: Clock = ...` exports an `<clk_out>_en` enable wire in enable mode, whereas passing `--clock-mode clock` materializes derived clocks as `neo_clock_gate(clk, en, gclk)` clock nets (with synchronous resets ORed into `en`). A [memory](/language-reference/hardware-modules#memory) on a gated or divided clock writes and samples synchronous reads only on enabled edges. An `external` module can't run on a gated input clock yet.

The [native simulator](/guide/simulation-and-testing#which-pipelines-can-fuse) requires enable mode (`--clock-mode enable`, the default), fusing pipelines on gated/divided clocks and coalescing combinational cones, synchronous RAM accesses, and sequential updates under each enable condition.

## Divided Clocks and Module Clock Outputs

- `c.divide(k)` and `c.divide(k, phase: p)`: returns a clock in `c`'s synchronous family ticking every `k`-th edge of `c` at `phase: p` (default `0`, with `1 <= k <= 1 << 24` and `0 <= p < k`). Nested `.divide(...)` calls compose lazily using `(k1 * k2, k1 * p2 + p1)`.
- `t.on(c2)`: views a `SingleCycle` timing `t` as a cycle offset on another clock `c2` of the same family, scaling offsets automatically in `t.clock`'s root-cycle grid.
- **Aligned crossing verification**: when sequential capture or timing projection crosses clocks in the same family without converting to `Dynamic`, Z3 checks cleanly in quantifier-free integer arithmetic (`offset % k == phase`) that the source instant lands on an edge of the destination clock, or rejects the crossing with `unaligned_clock_crossing`.
- **Module clock outputs**:
  - `output clk_out: Clock = <clock_expr>;` on an RTL module exports a derived clock accessed as `inst.clk_out`.
  - `output clk_out: Clock(family: clk_in, divide: k [, phase: p]);` on an `external(...)` module declares a trusted relationship (such as a PLL output) within `clk_in`'s family.
  - `output clk_out: Clock;` on an `external(...)` module starts an unrelated clock family with `hasReset == false`.
- Inter-module clock constraints in `where` clauses (such as `where slow == fast.divide(2)` or `where c1 ~ c2`) are verified symbolically at every instantiation.

## Generated Clock Ports

Each clock a module actually uses becomes an input port of the generated hardware:

- A `clk: Clock` parameter becomes port `clk`.
- The clock of timing parameter `t` becomes port `t_clk`.
- Parameters whose clocks a `where` clause makes equal share one port, named after the first of them.
- A clock becomes a port when a `seq` block, `Reg`, `memory` or child module uses it, or when an [external module](/language-reference/hardware-modules#external-modules) explicitly requests it. A purely combinational module has no clock ports.
- A generated name that collides with a port of the module is a compile-time error (`clock_port_collision`), whether or not the clock is used.

At each instantiation, Neo connects each clock port to the caller's clock. `@top` modules may take `Timing` and `Clock` parameters; their clocks become top-level ports the same way.

## Crossing Clock Domains (`Synchronize`)

`Synchronize(x, clk)` or `Synchronize(x, clk, stages: n)` synchronizes a 1-bit signal `x` from any clock domain into `Dynamic(clk)` through an unreset flip-flop chain on `clk`:

```neo
@top
module SyncPulse(clk_a: Clock(reset: async), clk_b: Clock) {
  input req_a(Dynamic(clk_a)): Bits(1);
  output reg req_b(Dynamic(clk_b)): Bits(1) noreset;
  output req_b3(Dynamic(clk_b)): Bits(1);
} {
  let clk_b_r = clk_b.withResetFrom(clk_a);
  assign req_b3 = Synchronize(req_a, clk_b, stages: 3);
  seq clk_b {
    req_b = Synchronize(req_a, clk_b);
  }
}
```

- **1-bit scalar only**: `x` must be a 1-bit `Bits(1)` or `Int(1)` signal (for a symbolic width `w`, Z3 must prove `w == 1`). Multi-bit signals and non-scalar types are rejected with `type_mismatch`.
- **Stage count**: `stages` is optional and defaults to `2`. When provided, it must be a compile-time `UInt` proven `stages >= 2` by Z3 (`argument_invariant_error`), and at most `4096` stages during elaboration.
- **No constants**: passing a `Constant` value is rejected (`synchronize_of_constant`), since constants already cross clock domains without a synchronizer.
- **Usable in combinational or sequential contexts**: `Synchronize(x, clk)` breaks combinational paths across domains, so it may appear in `assign`, `comb`, or even inside `seq clk { ... }` while reading `x` from another clock.
- **Gated destination clocks**: `Synchronize(x, clk.gate(en))` updates its flop chain only on enabled edges of `clk` and returns `Dynamic(clk.gate(en))`.
- **Reset rule interaction**: the synchronizer flops themselves are unreset and exempt from the [reset rules](/language-reference/registers-and-resets#when-a-reset-decision-is-required), while unreset control registers in the source domain that flow through `Synchronize` into destination control decisions still trigger `unreset_control_register`.
- **Reset crossings**: to bring a reset from another clock domain into a resetless clock, use [`clk.withResetFrom(other)`](/language-reference/registers-and-resets#attaching-a-reset-with-withresetfrom).

## Multi-bit Clock-Domain Crossings

`Synchronize` intentionally stays 1-bit so multi-bit buses cannot accidentally be synchronized bit-by-bit. Neo provides four dedicated primitives for wider crossings:

### Unchecked Crossing (`UnsafeCross`)

`UnsafeCross(x, clk)` or `UnsafeCross(x, clk, stages: n)` converts any `LogicType` value from another clock domain into `Dynamic(clk)`:

- **`stages` default `0`**: `n >= 0` (`argument_invariant_error` otherwise). With `stages: 0`, no registers are inserted and combinational paths through `UnsafeCross` remain visible to combinational loop detection. With `stages >= 1`, unreset registers on `clk` are inserted and combinational paths are broken.
- **No constants**: passing a `Constant` value is rejected (`unsafe_cross_of_constant`).
- **Control-reset propagation**: unreset source registers still trace through `UnsafeCross` to downstream control decisions (`unreset_control_register`).

### Gray-Code Synchronizer (`GraySync`)

`GraySync(x, clk)` or `GraySync(x, clk, stages: n)` transfers counters or pointers whose value changes by at most one step per source clock edge:

- **Scalar types only**: accepts `Bits(w)` or `Int(w)` with Z3-proven `w >= 1` (`type_mismatch` otherwise, and `graysync_of_constant` for constants).
- **Stage count**: optional `stages: n` with Z3-proven `n >= 2` (default `2`).
- **Hardware structure**: registers the binary-to-Gray encoding on `x`'s source clock (so combinational glitches are never sampled downstream), passes the Gray vector through `stages` unreset synchronizer flops on `clk`, and decodes Gray-to-binary in logarithmic-depth combinational logic.

### Closed-Loop Toggle Handshake (`HandshakeSync`)

`mod hs = HandshakeSync(T, src_clk, dst_clk)` or `HandshakeSync(T, src_clk, dst_clk, stages: n)` instantiates a single-item ready/valid cross-domain bridge:

- **Interfaces**: `consumes enq: Decoupled(T, src_clk)` and `provides deq: Decoupled(T, dst_clk)`. Any `LogicType` `T` (including structs, arrays, and zero-width types like `Bits(0)`) is supported.
- **Stage count and resets**: `stages` defaults to `2` (`n >= 2`). Both `src_clk` and `dst_clk` must have resets (`clock_has_no_reset`, so parametric clocks need `where src_clk.hasReset && dst_clk.hasReset`).
- **Control-reset tracking**: `enq.req` (tag) and `deq.ready` are treated as control decisions, and payload data flows into `deq.req` for downstream reset checks.

### Asynchronous FIFO (`AsyncFifo`)

`mod fifo = AsyncFifo(T, depth, wr_clk, rd_clk)` or `AsyncFifo(T, depth, wr_clk, rd_clk, stages: n)` instantiates a Gray-coded dual-clock FIFO for streaming multi-bit transfers:

- **Parameters**: `T` is any `LogicType`, `depth` must be proven by Z3 to be a power of two `>= 2` (`argument_invariant_error`, up to `4096` entries during elaboration), and `stages` defaults to `2` (`n >= 2`). Both `wr_clk` and `rd_clk` must have resets (`clock_has_no_reset`).
- **Interfaces**: `consumes enq: Decoupled(T, wr_clk)` and `provides deq: Decoupled(T, rd_clk)`. Supports gated or divided clocks seamlessly via Neo's clock-enable ports and synthesizes cleanly in both SystemVerilog and FIRRTL (`firtool`).

## Catching Clock-Domain Crossings

Neo reports an error for unguarded crossings between unrelated clocks:

1. **Cross-domain reads**: Reading a `clk_a` signal inside `seq clk_b { ... }` (outside `Synchronize(..., clk_b)`) or in `Reg(...)` on another clock, or combining signals from different clocks in one expression.
2. **Cross-domain writes**: Assigning a `clk_a` register inside `seq clk_b { ... }`.
3. **Cross-domain connections**: Driving a submodule port, or `connect`ing an interface, with a value on another clock.

```neo
@top
module DualClock(clk_a: Clock, clk_b: Clock) {
  input in_a(Dynamic(clk_a)): Bits(8);
  output reg out_a(Dynamic(clk_a)): Bits(8);
  input in_b(Dynamic(clk_b)): Bits(8);
  output reg out_b(Dynamic(clk_b)): Bits(8);
} {
  seq clk_a {
    out_a = in_a; // OK: clk_a -> clk_a
    // out_a = in_b; // ERROR: reading clk_b inside seq clk_a
    // out_b = in_a; // ERROR: writing clk_b inside seq clk_a
  }

  seq clk_b {
    out_b = in_b; // OK: clk_b -> clk_b
  }
}
```

Crossings across unrelated clock families use `Synchronize` (1-bit), `GraySync`, `HandshakeSync`, `AsyncFifo`, `UnsafeCross`, or a dual-clock [`memory`](/language-reference/hardware-modules#memory). Clocks derived from one source follow the [gated clock rules](#crossing-between-a-clock-and-its-gated-clocks) and [divided clock rules](#divided-clocks-and-module-clock-outputs).
