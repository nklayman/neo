# Control Flow & Generate Loops

Neo separates hardware wiring (`assign`, `comb`, `seq`), expression-based multiplexing (`if`, `?:`, `case`, `match`), and compile-time elaboration (`if` on `Bool`, `for` generate loops).

## Hardware Blocks

Logic blocks cannot be nested inside one another (`assign`, `comb`, `seq` are only valid at module level, or inside module-level compile-time `if` / `for` blocks).

| Block | Allowed Targets | Branch & Timing Rules |
| --- | --- | --- |
| `assign target = expr;` / `assign { ... }` | Outputs, `logic`, submodule inputs, assignable interface fields | Continuous combinational wiring; target timing must accept source timing |
| `comb { ... }` | Outputs, `logic`, submodule inputs, assignable interface fields | Latch-free: every branch of `if`/`case`/`match` must drive the exact same set of locations; `if` assigning anything requires `else`; write before read |
| `seq clk { ... }` | `reg`, `output reg`, and `seq`-local `logic` temporaries | Rising-edge clocked on `clk`; advances `SingleCycle` `t` to `t + 1`; omitted `else` holds register value; branches updating the same register must cover the same locations; `clk` domain checked on all reads/writes |

A `logic` declared inside `seq` is a combinational temporary (no register delay) and must be driven on every path that reaches a use.

## Conditionals (`if` and `?:`)

### Hardware Conditionals

When the condition is a `Bits(1)` or `Int(1)` signal:

- Both `if cond { a } else { b }` and `cond ? a : b` act as expressions returning a value whose type joins the branches (`Int(w)` joined with `Bits(w)` yields `Bits(w)`) and whose timing combines the condition and both branches.
- Inside `comb` or `seq`, `if` can also be used as a statement to assign targets conditionally.

### Compile-Time Conditionals (`Bool`)

When the condition is a compile-time `Bool` (such as a parameter or `clk.hasReset`):

- **Expression-level**: `if cond { a } else { b }` selects one branch at elaboration time and supports `LogicVal`, `UInt`, `Bool`, and `Range` branches.
- **Module-level**: `if cond { ... } else { ... }` can wrap declarations (`logic`, `reg`, `mod`), `assign`/`comb`/`seq` blocks, `connect(...)`, and `for` loops:

```neo
module OptionalPipe(pipelined: Bool, w: UInt, t: Timing) {
  let latency = if pipelined { 1 } else { 0 };
  input x(t): Int(w);
  output y(t + latency): Int(w);
} {
  if pipelined {
    assign y = Reg(x);
  } else {
    assign y = x;
  }
}
```

Neo checks **both** branches symbolically—assuming `cond` is true in the `then` branch and false in the `else` branch—so unused configurations are still type-, bounds-, and driver-checked.

## `case` & Masked Patterns

`case scrutinee { pat => expr_or_block, ... }` matches on `Enum`, `Bits(w)`, or `Int(w)` values.

- **Exact `case`**:
  - On an `Enum`, every variant must appear unless a `_` wildcard is present.
  - On `Bits(w)` or `Int(w)` with concrete `w <= 8`, Neo checks whether all `2^w` patterns are covered; wider or symbolic widths require a `_` arm.
  - Duplicate arms, unreachable `_` arms, and non-trailing `_` arms produce warnings.
- **Masked `case`**:
  - Any quoted bit-string pattern containing `?` (don't-care bit) switches the entire `case` to masked decoding on `Bits(w)` or `Int(w)`.
  - Every arm must be a constant of width `w <= 128` using only `0`, `1`, and `?` in bit strings, or exact sized constants.
  - All non-wildcard patterns must be **mutually disjoint** (verified via Z3; overlaps report `overlapping_case_pattern`), order carries no priority, and a final `_` wildcard arm is mandatory.

## `match` on Unions & `Option(T)`

`match scrutinee { ... }` destructures tagged `union` and `Option(T)` values exhaustively:

- Payload variants bind a read-only payload (`Var(x) => ...` or `Var(_) => ...`) inheriting the scrutinee's timing; payload-less variants take `Var => ...` (no binding).
- Every variant must be covered unless a single `_` catch-all arm is present.
- Inside `comb`, every `match` arm must assign the same set of targets.

## Generate Loops (`for`)

A `for` loop replicates hardware over a compile-time `UInt` `Range` (`start..end` or `start..=end`):

```neo
for i in 0..n {
  assign out[i] = inp[n - 1 - i];
}
```

- **Allowed contexts**: module top level (wrapping `logic`, `mod`, `assign`, `comb`, `seq`, nested `for`, `if`), as well as inside `assign { ... }`, `comb { ... }`, and `seq { ... }`. (Looping directly inside `comb`/`seq` requires disjoint or per-iteration non-conflicting assignments.)
- **Loop variable**: `i` has compile-time type `UInt` constrained by `start <= i < end` (or `start <= i <= end`).
- **Symbolic verification**:
  - Array indices and bit slices inside the body are checked against the loop range for all valid module parameters.
  - Z3 checks that no two distinct iterations `i < i'` write the same signal element or overlapping bit slice (`multi_assignment`, reporting a concrete counterexample).
  - Driver coverage tracks every index visited by the loop to ensure complete assignment.

## Operator Precedence

Neo uses a **partial-order precedence matrix**: operators only associate automatically when precedence is unambiguous, and incompatible combinations are rejected at parse time (`ambiguous_operator_precedence`) until you add parentheses.

| Group | Operators | Associativity / Notes |
| --- | --- | --- |
| Postfix (highest) | `.field`, `[i]`, `(args)`, `#(args)`, `{hi:lo}` | Left-to-right |
| Unary | `!`, `~`, `&`, `\|`, `^` | Prefix; binds tighter than binary operators |
| Multiplicative | `*`, `/`, `%` | Left-to-right; binds tighter than `+`/`-` and `..`/`..=` |
| Additive | `+`, `-` | Left-to-right; binds tighter than comparisons, `&&`, `\|\|`, and `..`/`..=` |
| Range | `..`, `..=` | Non-associative; lower than `+`/`-`/`*`/`/`/`%` |
| Concatenation | `##` | Left-to-right (`a ## b ## c`); ambiguous with all other binary operators |
| Shift | `<<`, `>>`, `>>>` | Non-associative (must parenthesize `(a << b) << c`); binds tighter than comparisons |
| Bitwise | `&`, `\|`, `^` | Each binds left-to-right with itself and tighter than comparisons, `&&`, `\|\|`; mixing `&`, `\|`, `^` with each other, shifts, arithmetic, or `##` requires parentheses |
| Comparison | `==`, `!=`, `<`, `<=`, `>`, `>=` | Non-associative (must parenthesize chained comparisons); binds tighter than `&&` and `\|\|` |
| Logical AND | `&&` | Left-to-right; ambiguous with `\|\|` |
| Logical OR | `\|\|` | Left-to-right; ambiguous with `&&` |
| Ternary (lowest value expr) | `cond ? a : b` | Outer expression level |
