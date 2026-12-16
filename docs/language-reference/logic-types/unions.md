# Unions & Option

A `union` is a named, optionally parameterized tagged union with packed layout **`[data (MSB), tag (LSB)]`**. Neo also provides the built-in `Option(T)` union.

## Syntax

```neo
pub union Packet(T: LogicType) {
  Empty,
  Word(Int(32)),
  Custom(T),
}
```

## Bit Layout (`[data (MSB), tag (LSB)]`)

For a union with `N >= 1` variants:

- **Tag field (LSB)**:
  - `tag_width = 0` when `N == 1` (1-variant union).
  - `tag_width = clog2(N)` when `N >= 2`.
  - Tag values are assigned `0, 1, ..., N - 1` in declaration order.
  - Occupies bits `[tag_width - 1 : 0]`.
- **Data field (MSB)**:
  - `data_width = max(payload_i.width)` across all variants with payloads (or `0` for a **tag-only union** where no variant has a payload).
  - Occupies bits `[tag_width + data_width - 1 : tag_width]`.
  - Payloads narrower than `data_width` are placed at the LSB of the data region (`[tag_width + pw - 1 : tag_width]`) and zero-padded in the upper bits.
- **Total width**: `tag_width + data_width` (queryable via `Packet(T).width`).
- Unions must declare at least one variant.
- At most one payload-less variant may be marked `@reset`; it is the default reset value of registers of this type (only the tag bits are reset). `Option(T)` behaves as if `Invalid` were marked `@reset`. See [Registers & Resets](/language-reference/registers-and-resets).

### Built-In `Option(T)`

`Option(T)` is a built-in 2-variant union with fixed encoding:

| Variant | Tag | Payload |
| --- | --- | --- |
| `Invalid` | `0` (`1'b0`) | None |
| `Valid(T)` | `1` (`1'b1`) | `T` |

- `tag_width = 1`, `data_width = T.width`, total width `1 + T.width`.
- Bit `0` is the validity bit; bits `[T.width : 1]` carry the payload `T`.

## Rules

- **Construction**:
  - Payload variant: `U.Var(expr)` or inferred `.Var(expr)`. Inherits `expr`'s timing.
  - Payload-less variant: `U.Var` or `U.Var()` (and `.Var` / `.Var()`). Has `Constant` timing.
- **Pattern matching (`match`)**:
  - The matched value must be a `union` or `Option(T)`.
  - Each arm matches either a variant (`Var` or `Var(binding)`) or the catch-all wildcard `_`.
  - A binding such as `Var(x)` makes `x` a read-only value with the variant's payload type and the matched value's timing.
  - Checked for exhaustiveness, duplicate variant arms, multiple wildcards, and unexpected bindings on payload-less variants.
  - Inside `comb`, all `match` arms must assign the exact same set of signals.

## Hardware Output

### Example

Source:

```neo
union MyUnion(T: LogicType) {
  A,
  B(Int(32)),
  C(T),
}

@top
module UnionMux(t: Timing) {
  input in(t): MyUnion(Bits(1));
  output out(t): Int(32);
} {
  comb {
    out = match in {
      A => 1#32,
      B(x) => x,
      C(x) => if x { 42#32 } else { 0#32 },
    };
  }
}
```

In generated SystemVerilog:

- `in` has width `2 + 32 = 34` bits: `in[1:0]` is the tag (`A = 0`, `B = 1`, `C = 2`) and `in[33:2]` is the data region (`B`'s payload is `in[33:2]`, `C`'s 1-bit payload is `in[2]`).
- `match` becomes a `case (in[1:0])` statement inside `always_comb`, with referenced union tag encodings emitted as `localparam` constants in SystemVerilog.
