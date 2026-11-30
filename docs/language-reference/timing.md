# Timing & Clock Domains

Inspired by [Filament](https://filamenthdl.com/), every logic value in Neo has a **cycle timing** (the cycle when it is valid) and a **clock domain**. This lets Neo catch pipeline misalignment (such as adding a cycle-`t` signal to a cycle-`t + 1` signal) and accidental clock-domain crossings (CDC) at compile time.

In a port or `logic` declaration, the timing goes in parentheses after the name: `input a(t)`, `output y(t + 2)`, `input ready(*)`. Leaving it out means `Constant`.

## Kinds of Timing

There are three kinds of timing, ordered from most to least specific:

```text
Constant  <=  SingleCycle(trigger, offset, clock)  <=  Dynamic(clock)
```

### 1. `Constant` (Bottom)

- Written by omitting the timing annotation (e.g., `logic mask: Bits(4) = "1010";`). Literals (`42#32`, `"0101"`, `0`, `1`), enum variants, payload-less union variants, and `b.toBits()` are also `Constant`.
- Can be used with **any** timing and in **any** clock domain, because the value never changes.
- A `Constant` target can only be assigned a `Constant` value.

### 2. `SingleCycle(trigger, offset, clock)`

- A value that is valid on one particular cycle: `offset` cycles after the cycle `trigger`, on `clock`. In source code this is written `t`, `t + 1`, etc.
- Created by:
  - A `t: Timing` module or interface parameter (in whatever clock domain the caller uses).
  - `Timing()` — creates a fresh single-cycle trigger on the default clock.
  - `Timing(clk)` — creates a fresh single-cycle trigger bound to an explicit `Clock` signal `clk`.
  - Arithmetic `t + n` where `t: Timing` and `n: UInt`.
- A target with timing `t + n` accepts a `Constant`, or a value with exactly the same timing `t + n` in a compatible clock domain. To get from `t` to `t + 1`, go through a register (see [below](#cycle-advancement-seq-and-reg)).
- A `Dynamic` value can never be assigned to a `SingleCycle` target, because it isn't known to be valid on that cycle.

### 3. `Dynamic(clock)` (Top within a clock domain)

- A value that may change on any cycle. Written `(*)` (works in any one clock domain) or `(Dynamic(clk))` (tied to the `Clock` signal `clk`).
- Used for handshakes (such as `Decoupled(T)`'s `ready` and `req`), state machines, and control signals that aren't tied to a fixed pipeline cycle.
- Accepts a value of any timing in a compatible clock domain.

## Combining Timings

When an expression combines several values (operators like `a + b` or `a ## b`, struct and tuple literals, `Array.select(idx)`, or the branches of `if`/`case`/`match`), its timing is the least specific of their timings:

- A `Constant` combined with anything takes the other value's timing.
- Two `SingleCycle` values must have exactly the same timing (e.g., both `t + 1`); otherwise it's a timing mismatch error.
- If either value is `Dynamic`, the result is `Dynamic`.
- Combining non-constant values from incompatible clock domains is an error.

## Cycle Advancement (`seq` and `Reg`)

Registers are the only way to move a value to a later cycle:

- Inside a `seq` or `seq clk` block, assigning to a register adds one cycle: a `t` value drives a `t + 1` target. (`Constant` and `Dynamic` values stay `Constant` and `Dynamic`.)
- A `logic` declared *inside* a `seq` block is a combinational temporary and does **not** add a cycle.
- `Reg(expr)` registers `expr` on the default clock, so its result is one cycle later than `expr`.

```neo
@top
module Pipeline(t: Timing) {
  input x(t): Int(32),
  output y(t + 2): Int(32),
} {
  logic s1(t + 1): Int(32);

  seq {
    logic doubled(t): Int(32) = x + x; // seq-local combinational temp
    s1 = doubled;                      // t -> t + 1
  }

  assign y = Reg(s1);                  // t + 1 -> t + 2
}
```

## Clock Domains & CDC Verification

Every non-constant value is in one of three kinds of clock domain:

- **Default clock**: The module's implicit clock, used by `Timing()`, `seq { ... }`, and `Reg(...)`.
- **Explicit clock**: A specific `Clock` port or wire, used by `Timing(clk)`, `Dynamic(clk)`, and `seq clk { ... }`.
- **Polymorphic**: `(*)` or a `t: Timing` parameter. These work with any single clock domain, and take on a specific clock once combined with a value that has one.

Two clock domains are compatible if either is polymorphic or both are the same clock.

### Catching Clock-Domain Crossings

Neo reports an error for:

1. **Cross-domain reads**: Reading a `clk_a` signal inside `seq clk_b { ... }` (or in the default-clocked `seq { ... }` or `Reg(...)`), or combining signals from different clock domains in one expression.
2. **Cross-domain writes**: Assigning a `clk_a` register inside `seq clk_b { ... }`.

```neo
@top
module DualClock {
  input clk_a: Clock,
  input clk_b: Clock,
  input in_a(Dynamic(clk_a)): Bits(8),
  output out_a(Dynamic(clk_a)): Bits(8),
  input in_b(Dynamic(clk_b)): Bits(8),
  output out_b(Dynamic(clk_b)): Bits(8),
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

Because `DualClock` only uses its explicit clocks, its generated module has no `__defaultClock` port.
