# Logic Values & Control Flow

Logic values are the wires and registers of a Neo design. Unlike Verilog's untyped bit vectors, every logic value has a type, a cycle timing, and a clock domain, and Neo checks all three wherever values are combined or assigned.

## Declaring Logic Values

Declare internal signals with the `logic` keyword:

```neo
logic flag(t);                    // Defaults to Bits(1)
logic bus(t): Bits(32);           // No initializer: assign it exactly once elsewhere
logic sum(t): Int(32) = a + b;    // Declared with an inline initializer
logic mask: Bits(4) = "1010";     // Omitted timing => Constant
```

Local `logic` declarations can appear at the top level of a module, inside `assign { ... }` blocks, or inside `comb` and `seq` blocks. A `logic` is always combinational.

## Declaring Registers

Registers are declared with `reg` (or `output reg` for a registered output), and can only be assigned inside a `seq` block on their clock:

```neo
reg count(t + 1): Int(8) = 0#8;   // reset to 0 when the clock's reset is active
reg data(t + 1): Bits(64);        // datapath value: not reset
output reg valid(t + 1);          // in a module's I/O block
```

A register's clock is the clock of its timing. Registers that hold state or control decisions must say how they are reset; see [Registers & Resets](/language-reference/registers-and-resets).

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

`assign` never adds a register, so the value's timing must match the target's (e.g., `t` to `t`, or a constant to anything).

## Single Assignment

Every signal can be driven at most once in a module, whether by an initializer, `assign`, `comb`, `seq`, or `connect`. Different parts of one signal (struct fields, tuple elements, array elements, or bit slices) can be driven separately as long as they don't overlap. Driving the same bits twice is a compile-time error, and leaving a signal undriven is a warning (see [Modules](/guide/modules#undriven-signal-warnings)).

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

To guarantee that `comb` blocks never infer latches, Neo enforces two rules:

1. **Every branch assigns the same signals**: Each branch of an `if`, `case`, or `match` must assign exactly the same set of signals, and an `if` that assigns anything must have an `else`.
2. **Write before read**: You can't read a signal and then assign it later in the same block.

## Sequential Blocks (`seq c`)

Use `seq c` for edge-triggered flip-flop logic clocked by `c` (similar to `always_ff @(posedge c)`). The clock is any `Clock` value, usually a timing's clock (`t.clock`) or a `clk: Clock` parameter:

```neo
seq t.clock {
  if en {
    reg_out = next_val;  // `reg_out` is declared `reg reg_out(t + 1): ...`
  }
  // Optional `else`: when omitted, `reg_out` holds its previous value.
}
```

```neo
seq fast_clk {
  // Reads and writes are checked against `fast_clk`'s clock domain
  fast_reg = fast_in;
}
```

Key `seq` rules:

- **Only registers are assigned**: Targets in `seq` must be declared with `reg` (or `output reg`), apart from `logic` temporaries declared inside the block.
- **Registers add one cycle**: Assigning a value with timing `t` inside `seq` produces a register output with timing `t + 1`, so the target must be declared with timing `t + 1`.
- **Branches may hold**: Unlike `comb`, an `if` inside `seq` can omit `else`, and different branches can assign different registers. A register that isn't assigned keeps its previous value.
- **Clock domains are checked**: Reading or writing a signal on a different clock inside `seq c` is a compile-time error.

A `logic` declared *inside* a `seq` block is a combinational temporary, not a register: it adds no cycle of delay, so you can name intermediate results without adding pipeline stages. If such a temporary is only assigned in some branches, it is `0` when no branch assigns it.

```neo
seq t.clock {
  logic sum(t): Int(32) = a + b; // combinational, still timing `t`
  out = sum + c;                 // registered: `out` has timing `t + 1`
}
```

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
- For `Bits(w)` and `Int(w)` with a concrete width `w <= 8`, Neo checks whether all `2^w` values are covered. Wider or parameterized widths always need a `_` arm.
- Duplicate patterns, a `_` arm when every value is already covered, and a `_` arm that isn't last produce warnings.

### `match` Expressions

`match` destructures tagged `union` and `Option(T)` values exhaustively. See [Unions & Option](/guide/unions) for details.
