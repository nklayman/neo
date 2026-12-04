# Parameterization

Modules, structs, unions, and interfaces can all take compile-time parameters. Neo checks a parameterized declaration once for **all** parameter values allowed by its types and constraints, not just the ones you happen to instantiate, so a module that passes `neo check` works for every valid configuration.

## Compile-Time Parameter Types

Declarations accept the following compile-time parameter types:

| Parameter Type | Meaning | Typical Uses |
| --- | --- | --- |
| `UInt` | Non-negative integer (`>= 0`) | Zero-based indices, `Bits(w)`, `Array(T, n)`, `0#0` |
| `Pos` | Strictly positive integer (`>= 1`) | Non-empty widths/lengths (`data[len - 1]`, `clog2(n)`, `.repeat(n)`) |
| `Bool` | Compile-time boolean (`true` / `false`) | Conditional hardware generation (`if use_reg { ... } else { ... }`) |
| `LogicType` | First-class hardware type value | Generic data containers, FIFOs, arbiters, pipelines |
| `Timing` | A cycle timing chosen by the caller (see [Timing](/language-reference/timing)) | Reusable cycle-accurate pipeline stages |

### `UInt` vs `Pos`

- **`UInt`** can be `0`. Neo checks that every subtraction `a - b` can't go below zero and that every `/` and `%` can't divide by zero.
- **`Pos`** is at least `1`. Neo checks this at every instantiation, and inside the declaration it lets expressions like `len - 1`, `clog2(len)`, and `x.repeat(n)` pass without extra `where` clauses.

```neo
module HeadTail(T: LogicType, len: Pos, t: Timing) {
  input data(t): Array(T, len);
  output head(t): T;
  output tail(t): T;
} {
  assign head = data[0];
  assign tail = data[len - 1]; // OK: len >= 1. With `len: UInt` this is an error.
}
```

### `Bool` Parameters and Compile-Time `if`

`Bool` supports `true`, `false`, `!`, `&&`, `||`, `^`, `==`, `!=`, and `.toBits()` (a constant `Bits(1)`). Comparing two `UInt` values also produces a `Bool`.

An `if` on a compile-time `Bool` chooses which hardware to generate; only the selected branch is emitted. Neo still checks both branches, and inside each one it knows whether the condition is true or false:

```neo
module OptionalInvert(invert: Bool, w: Pos, t: Timing) {
  input x(t): Bits(w);
  output y(t): Bits(w);
} {
  assign y = if invert { ~x } else { x };
}
```

## `where` Invariants

For constraints beyond `UInt` and `Pos`, add a `where` clause to a `module`, `struct`, `union`, or `interface`:

```neo
module SliceHigh(w: Pos, lo: UInt, t: Timing)
where lo: lo < w {
  input x(t): Bits(w);
  output y(t): Bits(w - lo);
} {
  assign y = x{w - 1 : lo};
}
```

- Inside `SliceHigh`, Neo assumes `lo < w`, so `w - lo` can't underflow and `x{w - 1 : lo}` is in bounds.
- At every instantiation (e.g., `SliceHigh(16, 8, t)`), Neo checks that the constraint holds, and the error points back to the `where` clause if it doesn't.
- Group several constraints on one parameter with brackets: `where lo: [lo < w, lo % 2 == 0]`.

## `LogicType` Parameters and `.width`

Types are compile-time values, so a declaration can take a type as a parameter (`T: LogicType`) and you can pass `Bits(32)`, `Int(w)`, `MyStruct`, or `Option(T)` like any other argument. `T.width` gives a type's width in bits:

```neo
struct Tagged(T: LogicType, tag_w: Pos) {
  tag: Bits(tag_w),
  payload: T,
}

module Serializer(T: LogicType, t: Timing) {
  input in(t): T;
  output raw(t): Bits(T.width);
} {
  assign raw = in.castTo(Bits(T.width));
}
```

## Lambdas

`let` binds a compile-time value, and `(args) => expr` creates a compile-time function over `UInt`, `Bool`, `LogicType`, or `Timing` values:

```neo
let double = (n) => n * 2;
logic wide(t): Bits(double(w)) = x.zextend(double(w));
```

## Logic Functions

A logic function, written with a leading `#`, packages a piece of combinational hardware so it can be reused. Declare its input ports and an output, then call it with `fn#(args)`:

```neo
let add_k = #(input x(t): Int(32)) -> output y(t): Int(32) => x + k;
assign out = add_k#(a);
```

Logic functions can read signals in the surrounding module (like `k` above). To let a function drive outer signals instead of returning a value, list them in `#[...]`:

```neo
let drive_out = #[out](input a(t): Int(32)) => {
  out = a + 1#32
};
comb {
  drive_out#(in);
}
```

Logic functions can also be passed to [`Array.map`](/guide/arrays-and-tuples#functional-mapping-map-fn).

## How Parameters Are Compiled

Parameters are fully evaluated at compile time; they don't become SystemVerilog `parameter`s. Each distinct set of arguments produces its own module in the generated output.
