# Timing & Clock Domains

Inspired by [Filament](https://filamenthdl.com/), every hardware value in Neo carries both a **cycle timing** and a **clock domain**. This lets Neo catch pipeline misalignment (such as combining a cycle-`t` signal with a cycle-`t + 1` signal) and accidental clock-domain crossings (CDC) at compile time.

## The Timing Lattice

Neo's timings form a three-level ordering:

```text
Constant  <=  SingleCycle(trigger, offset, clock)  <=  Dynamic(clock)
```

### 1. `Constant` (Bottom)

- Written by omitting the timing annotation (e.g., `logic mask: Bits(4) = "1010";`), or produced by literals (`42#32`, `"0101"`, `0`, `1`, enum variants, payload-less union variants, `b.toBits()`).
- Compatible with **every** timing and crosses **every** clock domain safely because constant values never change.
- A `Constant`-timed target can only be assigned from a `Constant` source.

### 2. `SingleCycle(trigger, offset, clock)`

- Represents a value valid at `trigger + offset` cycles relative to `clock`.
- Created by:
  - A `t: Timing` module or interface parameter (polymorphic over the caller's clock domain).
  - `Timing()` — creates a fresh single-cycle trigger on the default clock.
  - `Timing(clk)` — creates a fresh single-cycle trigger bound to an explicit `Clock` signal `clk`.
  - Arithmetic `t + n` where `t: Timing` and `n: UInt`.
- A `SingleCycle(t1, o1, c1)` target accepts:
  - `Constant`, or
  - `SingleCycle(t2, o2, c2)` when `t1 == t2`, `c1` and `c2` are compatible clock domains, and `o1 == o2`.
- **`SingleCycle <- Dynamic` is forbidden**: you cannot assign an untimed `Dynamic` value into a cycle-timed `SingleCycle` signal.

### 3. `Dynamic(clock)` (Top within a clock domain)

- Written `(*)` for clock-polymorphic dynamic timing, or `(Dynamic(clk))` to bind a dynamic signal to a specific `Clock` signal `clk`.
- Useful for handshakes (such as `Decoupled(T)`'s `ready` and `req`), state machines, and control signals not tied to a fixed pipeline cycle.
- Accepts `Constant`, `SingleCycle`, or `Dynamic` values in a compatible clock domain.

## Combining Timings

When combining signals in binary operators (`a + b`, `a & b`, `a == b`), concatenation (`a ## b`), struct literals (`.{ a, b }`), tuple literals (`(a, b)`), `Array.select(idx)`, or `if`/`case`/`match` branches, Neo takes the **least upper bound (LUB)** of their timings:

- `join(Constant, x) = x`
- `join(Dynamic(c1), x(c2)) = Dynamic(merge(c1, c2))` (when clocks are compatible)
- `join(SingleCycle(t1, o1, c1), SingleCycle(t2, o2, c2)) = SingleCycle(t1, o1, merge(c1, c2))` when `t1 == t2`, clocks are compatible, and `o1 == o2` (otherwise a timing mismatch error is reported).
- Combining non-constant signals from incompatible clock domains is a compile-time error.

## Cycle Advancement (`seq` and `Reg`)

- Inside a `seq` or `seq clk` block, assigning an expression to a register advances its timing by **`+1` cycle** (`t` becomes `t + 1`; `Constant` and `Dynamic` stay unchanged).
- A local `logic` signal declared *inside* a `seq` block is a combinational temporary and does **not** advance cycles.
- `Reg(expr)` registers `expr` on the default clock and returns a value advanced by `+1` cycle.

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

Every non-constant timing belongs to one of three clock-domain categories:

- **Default clock**: The module's implicit `__defaultClock` (used by `Timing()`, `seq { ... }`, and `Reg(...)`).
- **Explicit clock**: A specific `Clock`-typed port or wire (used by `Timing(clk)`, `Dynamic(clk)`, and `seq clk { ... }`).
- **Polymorphic**: Domain-independent timing (`(*)` or a `t: Timing` parameter), which works with any single clock domain and narrows to a concrete clock when combined with one.

Two clock domains are compatible if either is polymorphic or both refer to the exact same clock.

### Catching Clock-Domain Crossings

Neo catches clock-domain crossings automatically:

1. **Cross-domain reads**: Reading a signal from `clk_a` inside `seq clk_b { ... }` (or inside default-clocked `seq { ... }` / `Reg(...)`), or combining signals from different clock domains in an expression.
2. **Cross-domain writes**: Assigning to a register belonging to `clk_a` inside a `seq clk_b { ... }` block.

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
  // No __defaultClock is emitted because only explicit clocks are used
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

Because `DualClock` uses only explicit `clk_a` and `clk_b` (no implicit `seq { ... }` or `Reg(...)`), no `__defaultClock` port is emitted in the generated hardware.
