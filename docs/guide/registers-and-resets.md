# Registers & Resets

In SystemVerilog, resetting every flip-flop wastes area and routing, while forgetting to reset an FSM state register or valid flag causes hard-to-reproduce power-up bugs. Neo ties resets directly to clocks and requires reset values where uninitialized state can affect control flow—while leaving datapath registers untouched.

## `reg` vs. `logic`

- **`logic`** is always combinational (a wire), even when declared inside a `seq` block.
- **`reg`** (or **`output reg`**) declares a flip-flop clocked by its timing's clock (`t.clock` for `t + 1`, `clk` for `Dynamic(clk)`), and can only be assigned inside `seq` on that clock.
- **`Reg(x)`** creates an inline anonymous register on `x`'s clock (`Reg(x)`, `Reg(x, cycles: n)`, `Reg(x, reset: v)`, or `Reg(x, noreset)`).

## Resets Belong to Clocks

Modules never take raw reset pins as separate `input` ports. Instead, `@top` modules declare resets on their clock parameters:

```neo
@top
module Top(clk: Clock(reset: async, active: low)) {
  input set(Dynamic(clk));
  input clr(Dynamic(clk));
  output flag(Dynamic(clk));
} {
  mod f = SafeFlag(clk);
  assign {
    f.set = set;
    f.clr = clr;
    flag = f.flag;
  }
}

module SafeFlag(clk: Clock)
where clk.hasReset {
  input set(Dynamic(clk));
  input clr(Dynamic(clk));
  output reg flag(Dynamic(clk)) = 0;
} {
  seq clk {
    if set { flag = 1; } else if clr { flag = 0; };
  }
}
```

- Use `Clock(reset: sync)` or `Clock(reset: async)`, and optionally `active: low` (default is `active: high`).
- Submodules like `SafeFlag` stay independent of reset kind and polarity. If a submodule needs a resettable clock, it constrains `where clk.hasReset` (checked at every instantiation) or branches at compile time on `if clk.hasReset { ... }`.

## Which Registers Need a Reset?

Neo enforces resets on registers whose uninitialized power-up value could corrupt control behavior, while allowing datapath registers to omit reset logic:

```neo
enum State { Idle = 0, Busy = 1 }

union Packet {
  @reset Empty,
  Data(Bits(32)),
}

@top
module Controller(clk: Clock(reset: sync)) {
  input start(Dynamic(clk));
  input payload(Dynamic(clk)): Bits(32);
  output reg count(Dynamic(clk)): Int(8) = 0#8;
  output busy(Dynamic(clk));
} {
  reg state(Dynamic(clk)): State = .Idle; // enum state: reset required
  reg staged(Dynamic(clk)): Packet;       // defaults to @reset Empty (tag bits only)
  reg scratch(Dynamic(clk)): Bits(32);    // datapath only: no reset required

  assign busy = state == .Busy;

  seq clk {
    scratch = payload;
    case state {
      .Idle => {
        if start {
          state = .Busy;
          staged = .Data(payload);
          count = count + 1#8;
        };
      },
      .Busy => {
        state = .Idle;
        staged = .Empty;
      },
    };
  }
}
```

A register with neither a reset value nor `noreset` is a compile-time error when:

1. **Its type holds state**: an `enum`, or a `union` without a `@reset` variant (`unreset_state_register`).
2. **Its value reaches a control decision** (`unreset_control_register`): an `if` or `?:` condition, a `case` or `match` scrutinee, a dynamic index/mask (`select`, `write`, `oneHot`, `selectOneHot`, memory address/mask), or a gated clock enable—even across submodule ports and interface connections.

## Tag-Only Resets (`@reset` and `Option(T)`)

On a tagged union, marking one payload-less variant with `@reset` makes it the default reset value for registers of that type (`Option(T)` defaults to `.Invalid`). Only the tag bits are reset; the wider payload bits are left unreset, and Neo ensures you can only read the payload through a `match` arm after a valid write.

## Explicit Opt-Out (`noreset`)

If a control register is always flushed or written before it is read after power-up, you can mark it `noreset`:

```neo
reg ptr(Dynamic(clk)): Int(4) noreset;
```

Treat `noreset` as a rare unchecked assertion—prefer explicit reset values or `@reset` union variants wherever possible. For full rules, tag-only edge cases, and generated SystemVerilog/FIRRTL reset blocks, see the [Registers & Resets Reference](/language-reference/registers-and-resets).
