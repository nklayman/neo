# Int

`Int(width)` is a subtype of `Bits(width)` (`Int(w) <: Bits(w)`) that adds integer arithmetic, unsigned comparisons, signed comparisons, and sign extension.

## Constructor & Constants

- `Int(width: UInt)` — requires `width >= 0`. `Int(0)` is valid.
- `Int(w).width` — evaluates to `w: UInt`.
- **Sized constants**: `value#width` (decimal or hexadecimal `0x...#width`, including `0#0`) creates a `Constant`-timed `Int(width)`. If `value` does not fit (or cannot be proven to fit) in `width` bits, Neo rejects it at compile time.
- **Bare `0` / `1`**: Coerce to `Int(1)` when `Int(1)` is expected.
- **From `UInt`**: `n.toInt(w)` constructs an `Int(w)` constant.
- **From `Bits(w)`**: `b.asInt()` converts `Bits(w)` to `Int(w)`.

## Operators

`Int(w)` supports all `Bits(w)` operators (`&`, `|`, `^`, `~`, `!`, reduction `&`/`|`/`^`, `&&`/`||` for width 1, `==`, `!=`, `<<`, `>>` logical right shift, `>>>` arithmetic right shift, `##`, and `{...}` bit selection) plus:

| Operator | Operands | Result Type | Semantics |
| --- | --- | --- | --- |
| `+`, `-`, `*`, `/`, `%` | Equal-width `Int(w)` | `Int(w)` | Wrapping / truncated arithmetic (result width matches operand width) |
| `<`, `<=`, `>`, `>=` | Equal-width `Int(w)` | `Bits(1)` | Unsigned integer comparisons |

Note on bit selection: selecting more than 1 bit from an `Int` produces `Int(res_w)`, while selecting a single bit produces `Bits(1)`.

## Methods

`Int(w)` supports the [vector methods](/language-reference/logic-types/bits#methods), including priority encoding and hardware selection. Zero extension, repetition and truncation preserve the `Int` type family. The following methods also apply to integers.

- `x.sextend(w2: UInt)` -> `Int(w2)`: Sign-extends `x` to width `w2` (requires `w >= 1` and `w2 >= w`).
- `x.slt(other: Int(w))` -> `Bits(1)`: Signed less-than comparison (requires `w >= 1`).
- `x.slte(other: Int(w))` -> `Bits(1)`: Signed less-than-or-equal comparison (requires `w >= 1`).
- `x.sgt(other: Int(w))` -> `Bits(1)`: Signed greater-than comparison (requires `w >= 1`).
- `x.sgte(other: Int(w))` -> `Bits(1)`: Signed greater-than-or-equal comparison (requires `w >= 1`).

All comparison methods combine the timings of `x` and `other`.

## Widening and signed arithmetic

Both operands must be `Int(w)` with the same positive width. The result combines the operand timings.

| Expression | Result | Semantics |
| --- | --- | --- |
| `a.wideAdd(b)` | `Int(w + 1)` | Add zero-extended operands, retaining the carry. |
| `a.fullMul(b)` | `Int(2 * w)` | Return the full unsigned product. |
| `a.sdiv(b)` | `Int(w)` | Interpret both inputs as two's complement and round the quotient toward zero. |
| `a.srem(b)` | `Int(w)` | Return the remainder with the dividend's sign, or zero for exact division. |

For 8-bit operands, `0xFF#8` represents 255 in the widening operations and −1 in the signed operations. Signed overflow wraps to the result width. The most negative value divided by −1 therefore returns the same bit pattern. Neo rejects a known zero divisor. Give a dynamic zero divisor an explicit architectural result, as in `if b == 0#8 { 0#8 } else { a.sdiv(b) }`.
