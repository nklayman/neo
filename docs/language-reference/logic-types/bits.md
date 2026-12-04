# Bits

`Bits(width)` represents an unsigned, untyped 2-state bit vector of compile-time width `width: UInt` (`>= 0`). When a `: Type` annotation is omitted on a port, interface field, struct field/getter, or `logic` signal, Neo defaults to `Bits(1)`.

## Constructor & Width

- `Bits(width: UInt)` — requires `width >= 0`. `Bits(0)` is valid and omitted from generated hardware.
- `Bits(w).width` — evaluates to `w: UInt`.

## Literals & Coercion

- **Bit-strings**: `"0101"` produces a `Constant`-timed `Bits(4)`. Only `'0'` and `'1'` are allowed (`x` and `z` are rejected). `""` produces `Bits(0)`.
- **Bare `0` / `1`**: Automatically coerce to `Bits(1)` when a 1-bit logic type is expected.
- **From `Int(w)`**: `Int(w) <: Bits(w)`, so any `Int(w)` (including `v#w` and `0xFF#w` constants) can be used where `Bits(w)` is expected.
- **From `UInt` / `Bool`**: `n.toBits(w)` produces `Bits(w)`; `b.toBits()` produces `Bits(1)`.

## Operators

### Binary Operators

| Operator | Operands | Result Type | Semantics |
| --- | --- | --- | --- |
| `&`, `\|`, `^` | Equal-width `Bits(w)` / `Int(w)` | `Int(w)` if both operands are `Int(w)`, else `Bits(w)` | Bitwise AND, OR, XOR |
| `==`, `!=` | Equal-width `Bits(w)` / `Int(w)` | `Bits(1)` | Bitwise equality / inequality |
| `&&`, `\|\|` | `Bits(1)` / `Int(1)` | `Bits(1)` | 1-bit logical AND / OR |
| `<<` | `Bits(w)` / `Int(w)` << `Bits(s)` / `Int(s)` | `Int(w)` if both operands are `Int`, else `Bits(w)` | Logical left shift |
| `>>` | `Bits(w)` / `Int(w)` >> `Bits(s)` / `Int(s)` | `Int(w)` if both operands are `Int`, else `Bits(w)` | Logical right shift (zero-fill) |
| `>>>` | `Bits(w)` / `Int(w)` >>> `Bits(s)` / `Int(s)` | `Int(w)` if both operands are `Int`, else `Bits(w)` | Arithmetic right shift (sign-extend MSB) |
| `##` | `Bits(w1)` / `Int(w1)` ## `Bits(w2)` / `Int(w2)` | `Int(w1 + w2)` if both operands are `Int`, else `Bits(w1 + w2)` | MSB-first concatenation (`lhs` in upper bits, `rhs` in lower bits) |

All binary operators combine their operand timings (see [Timing & Clock Domains](/language-reference/timing)).

### Unary Operators

| Operator | Result Type | Semantics |
| --- | --- | --- |
| `~x` | `Bits(w)` | Bitwise inversion |
| `!x` | `Bits(1)` | Logical negation |
| `&x`, `\|x`, `^x` | `Bits(1)` | Reduction AND, OR, XOR |

### Bit Selection (`x{...}`)

- `x{i}`: Selects single bit `i` (`Bits(1)`).
- `x{hi:lo}`: Selects inclusive range `[hi:lo]` (`Bits(hi - lo + 1)`).
- `x{a:b}` with `a < b`: Reversed bit-select; reverses bit order by concatenating bits `a, a+1, ..., b` MSB-first.
- `x{r1, r2, ...}`: Concatenates multiple bit selections MSB-first.
- All indices are checked at compile time to stay in `[0, w - 1]`. Bit selections may appear on the left-hand side of assignments to drive disjoint bit slices.

## Methods

- `x.asInt()` -> `Int(w)`: Reinterprets `Bits(w)` as `Int(w)`.
- `x.zextend(w2: UInt)` -> `Bits(w2)`: Zero-extends to `w2` (requires `w2 >= w`).
- `x.repeat(n: UInt)` -> `Bits(w * n)`: Concatenates `n` copies of `x` (requires `w >= 1` and `n >= 1`).
- `x.castTo(T: LogicType)` -> `T`: Reinterprets bits as `T` (requires `w == T.width`).
