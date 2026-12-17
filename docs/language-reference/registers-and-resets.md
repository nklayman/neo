# Registers & Resets

Every register in Neo is declared as one, runs on a named clock, and states how it is reset. Neo checks that registers which hold state or control decisions are reset, and generates the reset logic for whichever kind of reset each clock has.

## Declaring Registers

Registers are declared with `reg`. A `logic` is always combinational.

```neo
reg count(t + 1): Int(8) = 0#8;              // reset value
reg acc(t + 1): Array(Int(32), n) = 0;       // `0` = all-zero bits, for any type
reg data(t + 1): Bits(64);                   // no reset
reg ctrl(t + 1): Bits(4) noreset;            // explicit opt-out
logic sum(t): Int(8) = a + b;                // always a wire
```

- A register runs on the clock of its timing (`t.clock` for `t + 1`, `clk` for `Dynamic(clk)`). A register with `Constant` timing has no clock and is an error.
- A register can only be assigned inside `seq c { ... }`, where `c` is its clock. Assigning it in `assign` or `comb` is an error.
- Inside `seq`, only registers can be assigned, plus `logic` temporaries declared in the block. Assigning a module-level `logic`, a plain output, or a submodule port in `seq` is an error that suggests the fix.
- Registered outputs are declared `output reg`: `output reg count(t + 1): Int(8) = 0#8`.
- Registers are declared at module level, not inside blocks.
- `Reg(x)` is an anonymous register on `x`'s clock and follows the same rules: `Reg(x)`, `Reg(x, reset: v)`, or `Reg(x, noreset)`. `Reg` of a constant is an error.
- `Reg(x, cycles: n)` delays `x` by `n` cycles with a chain of `n` registers, so a `t` value becomes a `t + n` value. `n` is a compile-time value that must be at least 1 for every valid parameter value, and defaults to 1. A reset value or `noreset` applies to every register in the chain: `Reg(x, cycles: 3, reset: v)`. A chain can have at most 4096 registers.

```neo
module Counter(clk: Clock) {
  input en(Dynamic(clk)): Bits(1);
  output reg count(Dynamic(clk)): Int(8) = 0#8;
} {
  seq clk {
    if en {
      count = count + 1#8;
    };
  }
}
```

## Resets Belong to Clocks

A clock domain is a clock plus an optional reset. Modules never take separate reset inputs.

- Resets are declared where a clock enters the design, on `@top` clock parameters:

  ```neo
  @top
  module Top(
    clk: Clock(reset: async),               // ports: clk, clk_rst (active high)
    io_clk: Clock(reset: sync, active: low), // ports: io_clk, io_clk_rst_n
    aux_clk: Clock,                          // no reset
  ) { ... }
  ```

  `reset: sync` or `reset: async` sets the kind; `active: high` (the default) or `active: low` sets polarity. Declaring a reset on a clock parameter of a non-`@top` module is an error.
- `c.hasReset` is a compile-time `Bool`. A module that requires a reset says so with `where clk.hasReset`, which is checked at every instantiation. A module can also branch on it (`if clk.hasReset { ... } else { ... }`); both branches are checked. Divided clocks (`c.divide(...)`), gated clocks (`c.gate(...)`), and trusted external PLL outputs (`Clock(family: clk_in, divide: k)`) inherit `hasReset` from their source clock, whereas undeclared external clock outputs (`output clk_out: Clock;` in an `external(...)` module) start with `hasReset == false`.
- The kind and polarity only affect code generation and port names. Module bodies never see them, so a module works with any kind of reset.
- Whoever drives the chip's reset pins is responsible for releasing an `@top` async reset in step with its clock.

### Attaching a reset with `withResetFrom`

A clock without a reset can obtain one from another clock using `clk.withResetFrom(other)`:

```neo
@top
module DualResetTop(clk_a: Clock(reset: async), clk_b: Clock) {
  let clk_b_r = clk_b.withResetFrom(clk_a);
  input inc(Dynamic(clk_b)): Bits(1);
  output reg count(Dynamic(clk_b_r)): Int(8) = 0#8;
} {
  seq clk_b_r {
    if inc {
      count = count + 1#8;
    }
  }
}
```

- **Source requirement**: `other` must have a reset proven by Z3 (`other.hasReset`); otherwise Neo emits `clock_has_no_reset`. In a non-`@top` module, constrain the source parameter with `where other.hasReset`.
- **Target requirement**: `clk` must not already have a reset (`clock_already_has_reset`). Calling `clk.withResetFrom(other)` more than once on different target expressions with the same source reset deduplicates to the same reset synchronizer.
- **Resulting clock**: `clk.withResetFrom(other)` has `hasReset == true`, satisfies `where c.hasReset`, and suppresses `ineffective_reset`. You can bind it in the module's I/O block (`let clk_b_r = clk_b.withResetFrom(clk_a);`) so ports and registers in the signature can reference `clk_b_r`.
- **Same physical clock**: `clk` and `clk.withResetFrom(other)` run on the same physical clock, so `SingleCycle` and `Dynamic` signals interoperate freely between them. In `where` clauses, however, `c1 == c2` compares both clock and reset attachment, so `clk` and `clk.withResetFrom(other)` are not equal.
- **Composability**: `withResetFrom` composes with `.gate(en)` in either order (`clk.gate(en).withResetFrom(other)` and `clk.withResetFrom(other).gate(en)`) and can be chained across domains (`clk_c.withResetFrom(clk_b.withResetFrom(clk_a))`).

## Reset Values

- `= v` means "while this clock's reset is active, this register becomes `v`". A reset value on a clock known to have no reset has no effect and produces a warning.
- `v` must be a constant of the register's type. `0` is accepted for any type and means all-zero bits.
- **Tag-only reset.** If `v` is a union variant with no payload (such as `.Invalid`), only the union's tag bits are reset. A `match` can access the payload only after a later write selects a variant with data. A raw `castTo` exposes all bits, including any uninitialized payload. In a struct or tuple literal the rule applies separately to each field. For example, after `= .{ flag: 0, data: .Invalid }`, a branch may test `flag` or use `match` on `data`. Testing the raw bits of `data` or of the entire struct would read the uninitialized payload and is an error.
- For a packed constant cast to a struct, tuple or array, the tag bits select which payloads reset. The checker treats unknown tags conservatively and groups array indices together. Use bare `= 0` when every bit must reset to zero.

## Default Reset Variants (`@reset`)

A union may mark one payload-less variant as its default reset value:

```neo
union MemReq(addr_w: UInt) {
  @reset Idle,
  Read(Bits(addr_w)),
  Write(Tuple(Bits(addr_w), Bits(32))),
}

reg req(t + 1): MemReq(16);   // resets to .Idle (tag bits only)
```

- At most one variant may be marked `@reset`, and it must have no payload.
- `Option(T)` resets to `.Invalid` by default, as if declared with `@reset Invalid`.
- A register with no reset value and no `noreset` takes the `@reset` variant of its type. This also applies to such unions inside structs, tuples, and arrays, as long as they aren't inside another union's payload. An array of such unions resets the tag of every element; use `noreset` for large arrays that don't need it.
- Enums can't use `@reset`. A default enum value would be a state machine's starting state, which belongs at the register.

## When a Reset Decision Is Required

After default reset variants are applied, a register that has neither a reset value nor `noreset` is an error when either of these holds:

1. **Its type holds state** (`unreset_state_register`): an enum, or a union with no `@reset` variant, that isn't inside another union's payload.
2. **Its value reaches a control decision** (`unreset_control_register`): the condition of an `if` or `?:`, a `case` scrutinee or pattern, the scrutinee of a `match`, or a dynamic address or select mask. The checker follows wires, registers, logic function arguments, module ports, interface connections, and [`Synchronize`](/language-reference/timing#crossing-clock-domains-synchronize) calls. The synchronizer flip-flops inside `Synchronize` are themselves unreset and exempt from this check, while an unreset source-domain register reaching a destination control decision through `Synchronize` still triggers `unreset_control_register`. If a [fold](/language-reference/logic-types/collections#indexed-mapping-reduction-and-folding) branches on its accumulator, the check follows the initial value on the first iteration and the preceding result on later iterations. An empty fold makes no calls.

The address check applies to `select`, `write`, `selectBit` and `selectSlice`. It also covers the index decoded by `oneHot`, the mask passed to `selectOneHot`, and the address and byte-enable inputs of a [memory](/language-reference/hardware-modules#memory). A compile-time `arr[i]` has no address register to trace.

For example, if a child module exports an unreset register as `child.index` and its parent reads `rows.select(child.index)`, the checker points to the child's register and the parent's selection. The check also works in the other direction when a parent supplies a control input to a child. A reset annotation on a clock proven to lack reset produces `ineffective_reset`. Use `where clk.hasReset` for modules that rely on initialization.

Reads of a `match` payload binding are guarded by the match on the tag, so they don't require the matched register itself to be reset beyond its tag. Neo still follows the payload back to whatever was written into it:

```neo
struct Insn { op: Bits(2), arg: Bits(6) }

module Decode(clk: Clock) {
  input in(Dynamic(clk)): Option(Insn);
  output y(Dynamic(clk)): Bits(6);
} {
  reg stage(Dynamic(clk)): Option(Insn);   // resets to .Invalid by default
  seq clk {
    stage = in;
  }
  comb {
    y = match stage {
      Valid(x) => case x.op { 0#2 => x.arg, _ => "000000" },  // OK: guarded by the tag
      Invalid => "000000",
    };
  }
}
```

If `stage` were instead written from an unreset register (`stage = .Valid(raw)`), `raw` would reach the `case` through the payload and need a reset decision.

The error names the decision:

```neo-diag
error[unreset_control_register]: `state` controls the `case` on line 12, but has no reset value.
  = note: give it a reset value (`= v`), or mark it `noreset` if it is always written before it is read
```

`noreset` is meant to be rare, like Rust's `unsafe`: an assertion the checker can't verify. Expected uses are designs that reset by flushing, registers a reset state machine always loads before reading, and very wide control registers where reset logic is too expensive.

Every other register (datapath values) needs no annotation and is not reset.

## Code Generation

- Each clock that has a reset gets a reset input port next to its clock port: `clk_rst` below `@top` (active high), and `clk_rst` or `clk_rst_n` at `@top` as declared. Active-low resets are inverted at the `@top` port. Neo creates the port when a register, a [clocked property](/language-reference/verification#clocked-properties) or a child module needs the reset.
- A module is specialized for the reset kind of each of its clocks, since the generated registers differ (for example `Counter_sync` and `Counter_async`).
- Synchronous reset: `always_ff @(posedge clk) if (clk_rst) ... else ...`.
- Asynchronous reset: `always_ff @(posedge clk or posedge clk_rst)`. FIRRTL output uses `regreset` with an `AsyncReset`.
- Derived clocks in `--clock-mode clock` (`neo_clock_gate`): when a derived clock's source uses a synchronous reset, `neo_clock_gate` receives `en | rst` so registers reset immediately on the first clock edge even if the gate or divider enable is `0`.
- Divided external PLLs (`output clk_out: Clock(family: clk_in, divide: k)`): when `clk_in` uses a synchronous reset, Neo emits a reset stretcher (`_<clk>_rst_stretch_cnt` / `_<clk>_rst_stretched`) holding the active-high reset for `k` source clock cycles so even a 1-cycle reset pulse captures on `clk_out`.
- Reset synchronizers (`clk.withResetFrom(other)`): Neo generates a deduplicated 2-stage reset synchronizer (`_<clk>_rst_sync_0` and `_<clk>_rst_sync_1`) clocked by `clk` that asserts asynchronously on `other`'s reset and releases synchronously over two rising edges of `clk`. Registers on `clk.withResetFrom(other)` reset asynchronously from `_<clk>_rst_sync_1` (even when `other`'s own reset is synchronous), and child modules are specialized accordingly.
- Registers without a reset (and registers with distinct reset sources on the same clock) are emitted in separate `always_ff` blocks on that clock, so unreset data registers and synchronizer chains don't pick up resets in their sensitivity list or logic.
- Tag-only resets reset just the tag bits of a union register (for example `pipe_q[0] <= 1'b0`).

## Guarantees and Known Gaps

Neo guarantees:

- Every register runs on a named clock.
- Every register whose type holds state, or whose value reaches a decision, has a reset value (explicit, or its type's `@reset` variant) or an explicit `noreset`.

Known gaps:

- **Data-only registers.** An unreset register that only flows into data (an accumulator, a checksum) is not flagged. Its value is wrong after power-up, but it never reaches a decision.
- **Union payloads.** A default tag reset permits a match on the tag. A raw decision on the reinterpreted bits of a tag-only register needs a full reset, such as `= 0`. Prefer guarded payload access through `match`.
- **Aggregate flow.** The checker distinguishes field projections. Computed aggregate values and array indices may conservatively combine multiple sources.
- **External modules.** Neo cannot inspect the implementation behind an external port.
- **`noreset`** is an unchecked assertion.
