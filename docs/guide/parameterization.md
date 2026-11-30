# Parameterization

Modules, structs, unions, and interfaces can all be parameterized at compile time. Because Neo verifies parameterized declarations symbolically, a module or type that passes `neo check` is proven valid for **all** legal parameter combinations—not just the ones instantiated in a testbench.

## Compile-Time Parameter Types

Declarations accept the following compile-time parameter types:

| Parameter Type | Meaning | Typical Uses |
| --- | --- | --- |
| `UInt` | Non-negative integer (`>= 0`) | Zero-based indices, `Bits(w)`, `Array(T, n)`, `0#0` |
| `Pos` | Strictly positive integer (`>= 1`) | Non-empty widths/lengths (`data[len - 1]`, `clog2(n)`, `.repeat(n)`) |
| `Bool` | Compile-time boolean (`true` / `false`) | Conditional hardware generation (`if use_reg { ... } else { ... }`) |
| `LogicType` | First-class hardware type value | Generic data containers, FIFOs, arbiters, pipelines |
| `Timing` | Symbolic single-cycle timing trigger | Reusable cycle-accurate pipeline stages |

### `UInt` vs `Pos`

- **`UInt`** is guaranteed `>= 0`. Subtraction `a - b` is checked against underflow (`a >= b`), and `/` and `%` are checked against division by zero (`b >= 1`). `UInt` values also provide `.toBits(w)` and `.toInt(w)` to create hardware constants.
- **`Pos`** is guaranteed `>= 1` inside the declaration body and checked at every call site. Using `Pos` lets expressions like `len - 1`, `clog2(len)`, and `x.repeat(n)` pass verification without extra `where` clauses.

```neo
module ShiftReg(T: LogicType, width: Pos, t: Timing) {
  input data(t): Array(T, width),
  output head(t): T,
  output tail(t): T,
} {
  assign head = data[0];
  assign tail = data[width - 1]; // Safe: width >= 1
}
```

### `Bool` Parameters and Compile-Time `if`

`Bool` supports `true`, `false`, `!`, `&&`, `||`, `^`, `==`, `!=`, and `.toBits()` (converting to a 1-bit `Constant` `Bits(1)`). Comparing two `UInt` values with `<`, `<=`, `>`, `>=`, `==`, or `!=` also produces a `Bool`.

When an `if` condition is a compile-time `Bool`, Neo evaluates it statically and tracks the condition during verification:

```neo
module OptionalInvert(invert: Bool, w: Pos, t: Timing) {
  input x(t): Bits(w),
  output y(t): Bits(w),
} {
  assign y = if invert { ~x } else { x };
}
```

## `where` Invariants

When parameter constraints go beyond `UInt` (`>= 0`) and `Pos` (`>= 1`), attach a `where` clause to any parameterized `module`, `struct`, `union`, or `interface`:

```neo
module SliceHigh(w: Pos, lo: UInt, t: Timing)
where lo: lo < w {
  input x(t): Bits(w),
  output y(t): Bits(w - lo),
} {
  assign y = x{w - 1 : lo};
}
```

- Multiple constraints on the same parameter can be grouped with brackets: `where lo: [lo < w, lo % 2 == 0]`.
- Inside the body of `SliceHigh`, Neo assumes `lo < w`, so `w - lo` cannot underflow and `x{w - 1 : lo}` is proven in bounds.
- At every call site (e.g., `SliceHigh(16, 8, t)`), Neo checks that the `where` invariant holds and points back to the invariant if it can be violated.

## `LogicType` Parameters and `.width`

Types in Neo are first-class compile-time values (`LogicType`). Passing `Bits(32)`, `Int(w)`, `MyStruct`, or `Option(T)` works just like passing any other argument:

```neo
struct Tagged(T: LogicType, tag_w: Pos) {
  tag: Bits(tag_w),
  payload: T,
}

module Serializer(T: LogicType, t: Timing) {
  input in(t): T,
  output raw(t): Bits(T.width),
} {
  assign raw = in.castTo(Bits(T.width));
}
```

## Compile-Time Lambdas and Logic Functions

- **Compile-time lambdas** `(a, b) => a + b` abstract over compile-time values (`UInt`, `Bool`, `LogicType`, `Timing`).
- **Hardware logic functions** `#[captures](input x(t): T) -> output y(t): U => expr` abstract over hardware logic expressions and can be invoked with `fn#(arg)` or passed to `Array.map(fn)`.

## How Parameters Are Compiled

Parameters are evaluated completely at compile time. Each distinct combination of concrete arguments becomes its own specialized module in the generated SystemVerilog or FIRRTL, with no SystemVerilog parameters needed.
