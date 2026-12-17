# Clocks, Resets, and Registers

**Status:** Phases 1 (clocks), 2 (registers and resets), 3 (1-bit crossings & `withResetFrom`), 4 (clock families, module clock outputs, clock-mode codegen), and multi-bit CDC (`UnsafeCross`, `GraySync`, `HandshakeSync`, `AsyncFifo`, dual-clock `memory`) implemented. Only validity windows from §9 remain open.
**Date:** 2026-11-30

This spec replaces Neo's implicit default clock with explicit compile-time clocks. It adds derived clocks whose relationships Neo checks with Z3, resets bundled with clocks, and explicit register declarations.

## 1. Motivation

Problems with the current design:

1. **Implicit default clock.** `seq { }`, `Reg(...)`, `Timing()`, `(*)`, and `Decoupled(T)` all use a hidden `__defaultClock`. Which physical clock that is depends on how the module is instantiated, and purely combinational modules still conceptually have one.
2. **No cycle-timed ports on a second clock.** A `t: Timing` parameter is always on the default clock, and each `Timing(clk)` in a port list creates a new trigger. So a module with two clocks can only use `Dynamic(clk)` ports on the second one, which gives up cycle checking. This hits exactly the modules where timing matters most: async FIFOs, synchronizers, and bridges.
3. **Clocks are hardware values, but the checker treats them as compile-time identities.** It follows clock identities through `assign c2 = clk_a` and `assign s.clk = clk_b`. Making clocks compile-time values matches what the checker already does.
4. **No legitimate clock-domain crossing.** Crossings are rejected, but Neo has no synchronizer primitive to cross correctly.
5. **No reset concept.** Resets are ordinary data inputs used in `if rst { ... }`. Nothing ties a reset to a clock, there are no asynchronous resets, and nothing catches state registers that are never reset.
6. **Whether a signal is a register depends on where it is assigned.** A `logic` assigned in `seq` is a register, unless it is declared inside the `seq` block, in which case it is a combinational temporary.

An interim fix (Timing arguments choose a submodule's default clock, plus a `timing_clock_mismatch` error) was removed by phase 1.

### Goals

- Every register states which clock it runs on and whether it is reset.
- A module can have cycle-timed ports on any number of clocks.
- Every crossing between clocks is either proven safe or goes through a synchronizer.
- Each module is still checked once, against its own signature and `where` clauses.

### Non-goals

- Electrical timing: setup/hold, skew, and recovery/removal remain the job of static timing analysis (STA).
- Proving that every register is written before it is read after reset. That needs sequential model checking (see §8).
- Clock muxes (deferred, §9).
- Multi-cycle validity windows (deferred, §9).

## 2. Clocks

### 2.1 `Clock` is a compile-time type

`Clock` joins `UInt`, `Pos`, `Bool`, `LogicType`, and `Timing` as a compile-time type. A `Clock` value identifies a clock domain. It is not a logic type: it can't be used in expressions, stored in a `logic`, or read as data.

Clocks come from:

| Source | Example |
| --- | --- |
| A `Clock` parameter | `module M(clk: Clock)` |
| A timing's clock | `t.clock` |
| A module instance's clock output | `pll.clk_out` (§4.4) |
| A derived-clock operation | `clk.divide(2)`, `clk.gate(en)` (§4) |

Input clocks are always parameters. The `input clk: Clock` port form is removed. Output clocks remain ports (`output clk_out: Clock`), because the instance creates them.

Clocks support `==` and `!=`, which produce a compile-time `Bool`, so they can appear in `where` clauses.

### 2.2 Timings carry a clock

A single-cycle timing is a trigger, an offset, and a clock, as the checker already represents it.

- `Timing(clk)` creates a new trigger on `clk`.
- `t.clock` is the clock of timing `t`.
- `t + n` is `n` cycles of `t.clock` after `t`.
- `Dynamic(clk)` is a value that may change on any cycle of `clk`.

### 2.3 Parameters assume nothing

Each `t: Timing` parameter has its own trigger **and its own clock**. Inside the body, values on two different timing parameters are in different clock domains, even if a caller happens to pass the same clock to both. Shared clocks are a constraint, so they are declared:

```neo
module Dual(ta: Timing, tb: Timing)
where tb: tb.clock == ta.clock {
  ...
}
```

A `clk: Clock` parameter provides a clock with no trigger. This is for modules that only need a clock, such as handshake stages.

### 2.4 No default clock

Removed:

| Removed | Replacement |
| --- | --- |
| `seq { ... }` | `seq c { ... }`, where `c` is any `Clock` expression, e.g. `seq t.clock { ... }` |
| `Timing()` | `Timing(c)` |
| `(*)` | `Dynamic(c)` |
| `Decoupled(T)` | `Decoupled(T, c)`. Both fields are `Dynamic(c)` |
| `__defaultClock` | One clock port per clock used (§2.5) |
| `input clk: Clock` | A `clk: Clock` parameter |

`Reg(x)` registers on `x`'s clock. `Reg` of a constant is an error.

A purely combinational module has no clock.

### 2.5 Generated clock ports

Each clock a module actually uses becomes an input port:

- A `clk: Clock` parameter becomes port `clk`.
- The clock of timing parameter `t` becomes port `t_clk`.
- Timing parameters constrained to share a clock (`where tb: tb.clock == ta.clock`) share one port, named after the first parameter.
- Unused clocks produce no port.
- A generated name that collides with a user port is a compile-time error.

At each instantiation, Neo connects each clock port to the caller's clock.

### 2.6 `@top` modules

`@top` modules may take `Timing` and `Clock` parameters, which become ports as in §2.5. A `@top` clock declares its reset (§5.2).

```neo
@top
module DualClock(clk_a: Clock(reset: async), clk_b: Clock) {
  ...
}
```

## 3. Clock-domain crossings

The rules for a value moving from clock `c1` to clock `c2`:

| Relationship between `c1` and `c2` | Single-cycle values | `Dynamic` values |
| --- | --- | --- |
| Same clock | Normal timing rules | Allowed |
| Same family, aligned (§4.2) | Allowed if Z3 proves the crossing is on a shared edge at the cycle the value is valid (§4.3) | Allowed (synchronous) |
| Same family, gated (§4.2) | Only into a `Dynamic` target | Allowed (synchronous) |
| Different families | Error | Error, unless through `Synchronize` |

### 3.1 Synchronizers

```neo
logic flag_b(Dynamic(clk_b)) = Synchronize(flag_a, clk_b);             // 2 flops by default
logic flag_b3(Dynamic(clk_b)) = Synchronize(flag_a, clk_b, stages: 3);
```

- `Synchronize(x, c)` takes a 1-bit value on any clock and returns `Dynamic(c)`.
- It generates a flop chain on `c` (2 stages by default). The flops are not reset and are exempt from the reset rules (§6.4).
- Multi-bit values are rejected by `Synchronize`. For wider crossings, Neo provides:
  - `UnsafeCross(x, c[, stages: n])` (`stages >= 0`, default `0`): unchecked crossing of any `LogicType` into `Dynamic(c)` (combinational when `0`, unreset flop chain when `>= 1`).
  - `GraySync(x, c[, stages: n])` (`stages >= 2`, default `2`): registers binary-to-Gray on `x`'s clock, synchronizes through `n` unreset flops on `c`, and decodes Gray-to-binary in log-depth combinational logic for `Bits(w)`/`Int(w)` (`w >= 1`).
  - `HandshakeSync(T, src_clk, dst_clk[, stages: n])` (`stages >= 2`, default `2`): closed-loop toggle-handshake module with `consumes enq: Decoupled(T, src_clk)` and `provides deq: Decoupled(T, dst_clk)` requiring resets on both clocks.
  - `AsyncFifo(T, depth, wr_clk, rd_clk[, stages: n])` (`depth >= 2` power of two, `stages >= 2`, default `2`): Gray-coded dual-clock FIFO module with `enq: Decoupled(T, wr_clk)` and `deq: Decoupled(T, rd_clk)` requiring resets on both clocks.
  - Dual-clock `memory(wr_clk, rd_clk, depth, synchronous[, initial_word])`: write ports on `Dynamic(wr_clk)`, read ports on `Dynamic(rd_clk)`.

## 4. Derived clocks

### 4.1 Families

Every clock belongs to a **family** with a **root** clock, and has a known relationship to that root. Roots are:

- `Clock` parameters and timing-parameter clocks, unless a `where` clause relates them to another clock (§4.5)
- `@top` clocks
- Clock outputs of module instances that don't declare a relationship (§4.4)

### 4.2 Operations

| Operation | Relationship to source | Edges, in root cycles `n` | Generated hardware |
| --- | --- | --- | --- |
| `c.divide(k)` | Aligned | `n mod k == 0` | Divider (§4.6) |
| `c.divide(k, phase: p)` | Aligned | `n mod k == p` | Divider (§4.6) |
| `c.gate(en)` | Gated | Unknown subset of `c`'s edges | Clock-gating primitive (§4.6) |

- `k: Pos`, `p: UInt`, and `p < k` is checked.
- `en` must be a named 1-bit signal on `c` (a port, `logic` or register), so that `c.gate(en)` written twice is the same clock. The enable is a control decision for §6.4.

Relationships compose:

- **Aligned of aligned is aligned.** Dividing `(k1, p1)` by `(k2, p2)` gives `(k1·k2, k1·p2 + p1)`.
- **Anything involving a gated clock is gated.**

### 4.3 Timings in a family (aligned crossings only)

All single-cycle timings in a family are measured in root cycles, so Z3 can compare them:

- `Timing(c)` on an aligned clock `(k, p)` creates a trigger `τ`, with the assumption `τ mod k == p`. The trigger falls on an edge of `c`.
- `t + n` on clock `(k, p)` is `n·k` root cycles after `t`.
- `t.on(c2)` is the same instant viewed on clock `c2`. Z3 must prove the instant falls on an edge of `c2`, i.e. `(τ + offset) mod k2 == p2`. Otherwise `.on` is an error.
- A register on `c` adds one cycle of `c`, which is `k` root cycles.

**Crossing rule:** a register on `c2` may capture a value valid at root instant `m` only if Z3 proves that `m` is an edge of `c2`. The register's output timing is `m` plus one `c2` cycle. Reads in combinational logic require the instants to be equal, as today.

```neo
module Downsample(ts: Timing, fast: Clock)
where ts: ts.clock == fast.divide(2) {
  input x(ts.on(fast)): Int(8),        // fast-domain value, valid on a slow edge
  output reg y(ts + 1): Int(8) = 0,
} {
  seq ts.clock {
    y = x;   // OK: `x` is valid at instant `ts`, which is a slow edge
  }
}
```

The trigger `ts` is on the slow clock, so it falls on a slow edge by construction. If `x` were declared `x(ts.on(fast) + 1)`, it would be valid one fast cycle after a slow edge, which is never a slow edge, and Z3 would reject the capture.

With a symbolic divisor (`k` a parameter), `mod` is nonlinear arithmetic. Z3 usually handles it, but a check it can't decide is reported as an error, as with every other check.

### 4.4 Clock outputs and trusted relationships

A module may output a clock:

```neo
module ClockDiv(clk_in: Clock) {
  output clk_out: Clock = clk_in.divide(4);
} {}
```

Each instance's `clk_out` belongs to the family its definition implies. Neo can't analyze vendor PLLs or other black boxes, so `external(...)` modules declare the relationship as a trusted assumption:

```neo
module Pll(clk_in: Clock) {
  output clk_out: Clock(family: clk_in, divide: 2);
} {
  external(clk_in, clk_out);
}
```

An undeclared external clock output (`output clk_out: Clock;`) starts a new family with `hasReset == false`.

### 4.5 Relationships across module boundaries

A module that takes related clocks states the relationship in `where`. Neo checks it at each instantiation by comparing the relationships symbolically:

```neo
module Resample(fast: Clock, slow: Clock)
where slow: slow == fast.divide(2) {
  ...
}
```

### 4.6 Code generation

- **Dividers** are emitted in one of two modes, chosen by `--clock-mode`:
  - **Enable mode (`--clock-mode enable`, default)** (typical for FPGAs and required for native simulation / FIRRTL): divided domains run on the root clock with shared deduplicated counters and phase enables (`<name>_en` passthrough on RTL child modules), so no extra clock net is created.
  - **Clock mode (`--clock-mode clock`)** (typical for ASICs): a counter drives a derived `Clock` net through `neo_clock_gate(clk, en, gclk)` (and real `Clock` output ports on child clock dividers).

  Checked behavior is identical in both modes.
- **Gating** has the same two modes:
  - **Enable mode (default)**: registers on `c.gate(en)` run on `c` and update under `if (en)`. Resets are not gated. A module that receives a gated clock is specialized (`M_gated_<param>`) with one extra input per gated clock, `<clock port>_en`, connected at each instance to the caller's enable. Gating a gated clock ANDs the enables. Clocked properties on a gated clock are checked only on enabled edges. A `memory` on a gated clock records the enable (`Implementation::Memory { enable }`): it writes and samples synchronous reads only on enabled edges, so a synchronous read output holds otherwise. `external` implementations reject gated clocks.
  - **Clock mode (`--clock-mode clock`)**: emits a named primitive module, `neo_clock_gate`, which users can replace with their library's clock-gating cell. The standard implementation contains a latch (`always_latch`), so it is the one place where Neo's output uses a latch-based ICG. Its enable is ORed with synchronous reset (`en | rst`) to keep resets ungated.

## 5. Resets

### 5.1 Resets belong to clocks

A clock domain is a clock plus an optional reset. Modules never take separate reset arguments.

- `c.hasReset` is a compile-time `Bool`.
- A module that requires a reset says so: `where t: t.clock.hasReset`. This is checked at each instantiation.
- A module may branch on it: `if t.clock.hasReset { ... } else { ... }`. Both branches are checked.

### 5.2 Declaring resets

Resets are declared where the clock enters the design, on `@top` clock parameters:

```neo
@top
module Top(
  clk: Clock(reset: async),              // ports: clk, clk_rst (active-high)
  io_clk: Clock(reset: sync, active: low),// ports: io_clk, io_clk_rst_n
  aux_clk: Clock,                         // no reset
) { ... }
```

- `reset: sync` or `reset: async` sets the reset kind. `active: high` (the default) or `active: low` sets polarity.
- The kind and polarity affect only code generation and port names. Module bodies never see them, so a module works with any kind of reset.
- Whoever drives the chip's reset pins is responsible for releasing an `@top` async reset in step with its clock.

### 5.3 Resets of derived clocks

- **Aligned and gated clocks** inherit their source's reset. The generated divider stretches a synchronous reset so it lasts at least one full cycle of the derived clock.
- **Clocks from undeclared outputs** have no reset. To attach one, use `c.withResetFrom(other)`. It takes `other`'s reset and generates a reset synchronizer for `c` (asynchronous assert, synchronous release). Attaching an unsynchronized reset is not possible.

## 6. Registers

### 6.1 `reg` declarations

Registers are declared with `reg`. `logic` is always combinational.

```neo
reg count(t + 1): Int(8) = 0#8;              // reset value
reg acc(t + 1): Array(Int(32), n) = 0;       // `0` = all-zero bits, for any type
reg data(t + 1): Bits(64);                   // no reset
reg ctrl(t + 1): Bits(4) noreset;            // explicit opt-out (§6.4)
logic sum(t): Int(8) = a + b;                // always a wire, wherever declared
```

- A register's clock is its timing's clock. A register with `Constant` timing is an error.
- A register can only be assigned inside `seq c { }`, where `c` is its clock. Assigning a register under a different clock is an error.
- Assigning a `logic` inside `seq` is a combinational temporary, as today. Declaring a `logic` outside `seq` and assigning it inside is an error that suggests `reg`.
- Likewise, a plain output (suggests `output reg`), a submodule input, or an interface field can't be assigned in `seq`; only registers and `seq`-local temporaries can.
- Registered outputs are declared `output reg count(t + 1): Int(8) = 0#8`.
- `Reg(x)` follows the same rules: `Reg(x)`, `Reg(x, reset: v)`, or `Reg(x, noreset)`.

### 6.2 Reset values

- `= v` means "when this clock's reset is active, this register becomes `v`". On a clock proven to have no reset, it has no effect and triggers an `ineffective_reset` warning.
- `v` must be a constant of the register's type. `0` is accepted for any type and means all-zero bits.
- **Tag-only reset.** If `v` is a union variant with no payload (such as `.Invalid`), only the tag bits are reset. A payload read through a `match` on a `Valid`-like variant requires a later write. A raw control decision on the payload bits requires a full reset or an explicit `noreset`. This also avoids reset logic on wide payloads. A struct reset value applies this rule to each of its union-typed fields.

### 6.3 Default reset variants (`@reset`)

A union may mark one variant as its default reset value:

```neo
union MemReq(addr_w: Pos) {
  @reset Idle,
  Read(Bits(addr_w)),
  Write(Tuple(Bits(addr_w), Bits(32))),
}

reg req(t + 1): MemReq(16);   // resets to .Idle (tag bits only)
```

- At most one variant per union may be marked `@reset`, and it must have no payload. A default therefore always means "holds nothing", and tag-only reset (§6.2) always applies.
- `Option(T)` is the built-in case. It is defined with `@reset Invalid`, so `Option` registers reset to `.Invalid` by default. There is no separate rule for `Option`.
- A register with no reset value and no `noreset` takes the `@reset` variant of its type. This also applies to such unions inside structs and arrays, as long as they aren't inside another union's payload. An explicit `= v` or `noreset` overrides it.
- An array of such unions resets the tag of every element. Use `noreset` for large arrays that don't need it.
- The language server shows the implied value on hover ("resets to `.Idle`").
- Enums can't use `@reset`. A default union variant means "empty", which is safe by construction. A default enum variant would be a state machine's starting state, a behavioral choice that belongs at the register (see §9).

### 6.4 When a reset decision is required

After default reset variants (§6.3) are applied, a register that still has neither a reset value nor `noreset` is an error when either of these holds:

1. **Its type contains state:** an enum, or a union with no `@reset` variant, that is not inside another union's payload.
2. **Its value reaches a control decision** such as a conditional, a case pattern, a matched tag, a hardware address or a selection mask. The checker follows these dependencies through wires, registers, function arguments, module ports and interface connections.

Reads through a `match` on a reset tag are guarded and don't count. In `match stage { Valid(x) => case x.op { ... } }`, `op` is not flagged, because `stage` resets to `.Invalid` by default.

The error names the reason:

```text
error[unreset_control_register]: `state` controls the `case` on line 12, but has no reset value.
  help: give it a reset value (`= .Idle`), or mark it `noreset` if it is always written before it is read
```

`noreset` is meant to be rare, like Rust's `unsafe`: an assertion the checker can't verify. Expected uses are designs that reset by flushing, registers a reset state machine always loads before reading, and very wide control registers where reset logic is too expensive.

Every other register (datapath values) needs no annotation and is not reset.

### 6.5 Code generation

- Synchronous reset: `always_ff @(posedge clk) if (rst) ... else ...`.
- Asynchronous reset: `always_ff @(posedge clk or posedge rst)`.
- Active-low resets are inverted at the port.
- Each clock with a reset gets a reset port next to its clock port: `<clock port>_rst` (active high) below `@top`, and `_rst` or `_rst_n` at `@top`. A reset register, a clocked property or a child module can require this port. Its name is reserved for the collision check of §2.5.
- A module is specialized per reset kind of each clock parameter (e.g. `Counter_sync`, `Counter_async`), since the generated registers differ.
- `@top` timing parameters carry no reset.
- Registers without reset are emitted in a separate `always_ff` from reset registers on the same clock, so data registers don't pick up the reset in their sensitivity list or logic.

## 7. Examples

**Counter**

```neo
module Counter(t: Timing) {
  input en(t): Bits(1),
  output reg count(t + 1): Int(8) = 0#8,
} {
  seq t.clock {
    if en { count = count + 1#8; }
  }
}
```

**Pipeline stage with a tag-only reset**

```neo
module DecodeStage(t: Timing) {
  input in(t): Option(Insn),
  output reg out(t + 1): Option(Decoded),  // resets to .Invalid by default: valid bit only
} {
  seq t.clock {
    out = match in {
      Valid(i) => .Valid(decode#(i)),
      Invalid => .Invalid,
    };
  }
}
```

**Handshake stage on an explicit clock**

```neo
module Inc(clk: Clock) {
  consumes in: Decoupled(Int(8), clk),
  provides out: Decoupled(Int(8), clk),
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

**Per-domain instances and a synchronizer**

```neo
@top
module Top(clk_a: Clock(reset: async), clk_b: Clock(reset: async)) {
  input go(Dynamic(clk_a)): Bits(1),
  output done(Dynamic(clk_b)): Bits(1),
} {
  mod ca = Counter(Timing(clk_a));
  mod cb = Counter(Timing(clk_b));
  assign done = Synchronize(go, clk_b);
  ...
}
```

## 8. Guarantees and known gaps

Neo guarantees:

- Every register runs on a named clock.
- Every crossing between clocks is on a proven shared edge, synchronous but untimed (into a `Dynamic` target), or through `Synchronize` / `GraySync` / `HandshakeSync` / `AsyncFifo` / `UnsafeCross` / dual-clock `memory`.
- Every register whose type holds state, or that controls a decision, has a reset value (explicit, or its type's `@reset` variant) or an explicit `noreset`.
- Matching a reset tag guards access to a union or `Option` payload.
- Every derived or attached reset is synchronized to its clock.

Known gaps:

- **Data-only registers.** An unreset register that only flows into data (an accumulator, a checksum) is not flagged. Its value is wrong after power-up, but it never reaches a decision.
- **External modules.** The checker cannot follow reset dependencies through an implementation supplied separately in SystemVerilog.
- **`noreset` and trusted clock relationships** (§4.4) are unchecked assertions.
- **Electrical timing** is out of scope.

## 9. Open questions and TODOs

- **TODO: validity windows.** A value on a slow clock is valid for several fast cycles. Add an optional second timing argument, `x(t, t + k)` for "valid from `t` through `t + k`", and allow fast-domain reads anywhere in the window. Until then, crossings are aligned-only (§4.3).
- **Multi-bit crossings.** Implemented via `UnsafeCross`, `GraySync`, `HandshakeSync`, `AsyncFifo`, and dual-clock `memory` while keeping `Synchronize` strictly 1-bit (§3.1).
- **Clock muxes.** A glitch-free mux of two clocks. The result is probably a new family.
- **Clock as data.** Reading a clock signal as a value is not supported. Decide whether any use case needs it.
- **Partial struct reset values.** Whether a struct reset value may leave some fields unreset.
- **`@reset` on enums.** Excluded for now (§6.3). Easy to allow later if writing state machines' starting states at every register proves too noisy.
- **Written-before-read proofs.** Bounded model checking could close the data-only gap.
- **Compile-time `Option`.** Not needed here (`hasReset` covers it). Revisit if another use appears.

## 10. Migration

Every multi-clock and sequential design changes. Mechanical rewrites:

| Before | After |
| --- | --- |
| `seq { ... }` in a module with `t: Timing` | `seq t.clock { ... }` |
| `seq clk { ... }` with `input clk: Clock` | `clk: Clock` parameter, `seq clk { ... }` |
| `logic x(t + 1): T;` assigned in `seq` | `reg x(t + 1): T;` plus a reset decision if required |
| `x(*)` | `x(Dynamic(c))` |
| `Decoupled(T)` | `Decoupled(T, c)` |
| `Timing()` | `Timing(c)` |
| `if rst { ... }` with an `rst` input | A reset on the clock and register reset values |

All examples, playground examples, docs pages, and the landing page need updating.

## 11. Implementation plan

1. **Clocks** (done). Compile-time `Clock`, `t.clock`, independent timing-parameter clocks, `where` on clocks, removing the default clock, `seq c`, `Dynamic(c)`, `Decoupled(T, c)`, `@top` clock parameters, and clock-port generation. Migrate examples and docs.
2. **Registers and resets** (done). `reg`, reset values, `noreset`, `hasReset`, `@top` reset declarations, `@reset` union variants (with `Option` defined using it), the §6.4 rule, tag-only reset, and reset code generation.
3. **Crossings** (done). `Synchronize` and `withResetFrom`.
4. **Clock families** (done). `divide` and `gate`, `.on(c)`, aligned crossing checks in Z3, divider and gating code generation (`--clock-mode enable|clock` with `neo_clock_gate`), module clock outputs, trusted external PLL relationships (including sync reset stretching), and undeclared external clock outputs.
5. **Multi-bit crossings** (done). `UnsafeCross`, `GraySync`, `HandshakeSync`, `AsyncFifo`, and dual-clock `memory`.
6. **Later:** validity windows and the remaining §9 items.
