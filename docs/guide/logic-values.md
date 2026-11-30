# Logic Values & Control Flow

Logic values represent hardware wires and registers in Neo. Unlike Verilog's untyped bit vectors, every logic value carries a strong type, a cycle timing, and a clock domain.

## Declaring Logic Values

Declare internal signals with the `logic` keyword:

```neo
logic flag(t);                    // Defaults to Bits(1)
logic bus(t): Bits(32);           // Uninitialized wire (must be assigned once)
logic sum(t): Int(32) = a + b;    // Declared with an inline initializer
logic mask: Bits(4) = "1010";     // Omitted timing => Constant
```

Local `logic` declarations can appear at the top level of a module, inside `assign { ... }` blocks, or inside `comb` and `seq` blocks.

## Continuous Assignments (`assign`)

Static combinational wiring uses either a single `assign` statement or a grouped `assign { ... }` block:

```neo
assign out = a + b;

assign {
  sub.a = a;
  sub.b = b;
  out = sub.out;
}
```

Inside `assign`, the source timing must match the target's timing without advancing cycles (e.g., `t` to `t`, or `Constant` to anything).

## Combinational Blocks (`comb`)

Use `comb` for conditional combinational logic (similar to `always_comb` in SystemVerilog):

```neo
comb {
  if sel {
    out_a = x;
    out_b = y;
  } else {
    out_a = y;
    out_b = x;
  }
}
```

Neo enforces strict safety rules in `comb` blocks:

1. **Single assignment**: Every signal (or disjoint struct field, tuple element, bit slice, or array element) may be assigned at most once in a module. Driving the same signal twice is a compile-time error.
2. **Consistent branch assignments (latch prevention)**: Every branch of an `if`, `case`, or `match` inside `comb` must assign the exact same set of signals, and every `if` inside `comb` must have an `else` branch. This guarantees latch-free combinational hardware.
3. **Write-before-read ordering**: Within a `comb` block, you cannot read a signal and then assign to it later in the same block.

### Operator Precedence

To prevent subtle hardware bugs, Neo requires explicit parentheses for potentially ambiguous operator combinations. Standard rules (`*`/`/`/`%` before `+`/`-`, arithmetic/bitwise/shifts before comparisons `<`/`==`, and comparisons before `&&`/`||`) work automatically, while mixing `&`, `|`, and `^` with each other or with `+`/`-`, or mixing `&&` with `||`, requires parentheses.

## Sequential Blocks (`seq` and `seq clk`)

Use `seq` for edge-triggered flip-flop logic (similar to `always_ff @(posedge ...)`):

```neo
seq {
  if en {
    reg_out = next_val;
  }
  // Optional `else`: when omitted, `reg_out` holds its previous value.
}
```

To clock a sequential block with an explicit `Clock` port or wire instead of the default clock, pass the clock name after `seq`:

```neo
seq fast_clk {
  // Reads and writes are checked against `fast_clk`'s clock domain
  fast_reg = fast_in;
}
```

Key `seq` rules:

- **+1 cycle advancement**: Assigning a value of timing `t` to a register inside `seq` advances the timing by `+1` cycle, matching a target of timing `t + 1`.
- **Optional `else` for hold**: Unlike `comb`, an `if` inside `seq` can omit `else` (or assign different registers in different branches); unassigned registers keep their previous value.
- **Local combinational temporaries**: A `logic` variable declared *inside* a `seq` block acts as a combinational temporary (no `+1` cycle delay), making intermediate calculations easy to write without adding extra registers. If an uninitialized local is assigned conditionally (for example, inside an `if` without `else`), it defaults to `0` when the branch is not taken:

```neo
seq {
  logic sum(t): Int(32) = a + b;
  out = sum + c; // `out` has timing `t + 1`
}
```

- **Clock-domain checking**: Reading from or writing to a signal in an incompatible clock domain inside `seq` is a compile-time error.

## Expression-Based Control Flow

`if`, `case`, `match`, and the ternary operator `cond ? a : b` are all expressions in Neo and can produce values directly:

```neo
assign out = sel ? a : b;

comb {
  out = if sel { a } else { b };
}
```

### `case` Expressions & Exhaustiveness

`case` matches on `Enum`, `Bits`, or `Int` values:

```neo
comb {
  out = case mode {
    "00" => a + b,
    "01" => a - b,
    "10" => a & b,
    _ => 0#32,
  };
}
```

Neo checks `case` expressions for completeness at compile time:

- For `Enum` types, every variant must be handled unless a `_` wildcard arm is included.
- For `Bits(w)` and `Int(w)` with concrete width `w <= 8`, Neo checks whether all `2^w` values are covered; wider or parameterized widths require a `_` wildcard arm.
- Duplicate patterns, unreachable `_` wildcards (when all values are already covered), and `_` arms placed before the final arm produce warnings.

### `match` Expressions

`match` destructures tagged `union` and `Option(T)` values exhaustively. See [Unions & Option](/guide/unions) for details.
