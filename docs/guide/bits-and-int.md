# Bits and Int

`Bits(w)` and `Int(w)` are Neo's core bit-vector types. Both take a compile-time width `w: UInt` (including zero-width `Bits(0)` and `Int(0)`).

- `Bits(w)` is a plain bit vector supporting bitwise operations, shifts, concatenation, bit selection, and equality.
- `Int(w)` is a `Bits(w)` that can also do arithmetic (`+`, `-`, `*`, `/`, `%`), unsigned comparisons (`<`, `<=`, `>`, `>=`), signed comparisons (`.slt`, `.slte`, `.sgt`, `.sgte`), and sign extension (`.sextend`). An `Int(w)` can be used anywhere a `Bits(w)` is expected; going the other way requires `.asInt()`.

## Literals and Constants

### 2-State Bit-String Literals

Quoted bit strings create constant values of type `Bits(len)`. Neo uses 2-state logic—only `0` and `1` are allowed (`x` and `z` are rejected at compile time):

```neo
logic nibble: Bits(4) = "1010";
logic empty: Bits(0) = "";
```

### Sized Integer Constants (`value#width`) and Hex Literals

To create a sized `Int(width)` constant, write `value#width`. Both decimal and hexadecimal (`0x...`) literals are supported, and `width` can be any compile-time `UInt` expression (including `0`):

```neo
logic a: Int(32) = 42#32;
logic b: Bits(16) = 0xCAFE#16; // Int(16) coerces to Bits(16)
logic zero_wide: Int(0) = 0#0;
logic param_const: Int(width) = 1#width;
```

If a constant value doesn't fit in `width` bits (or isn't guaranteed to fit for all valid values of a parameterized `width`), Neo rejects it at compile time.

### Bare `0` and `1` Coercion

When a `Bits(1)` or `Int(1)` is expected (such as in assignments, `if` conditions, `&&`/`||`, or struct fields), bare `0` and `1` automatically convert to 1-bit constants:

```neo
logic en(t): Bits(1) = 1;
logic ready(t) = 0;
```

Anywhere else, a bare integer like `2`, `16`, or `0xFF` is a compile-time `UInt` (used for widths, indices, and parameters), not a hardware value. Use `value#width`, `.toBits(w)`, or `.toInt(w)` to turn it into a hardware constant.

## Operators

### Bitwise, Logical, and Reduction Operators

- **Binary bitwise**: `&`, `|`, `^` (operands must have equal width)
- **Unary bitwise NOT**: `~x` (preserves type and width)
- **Unary logical NOT**: `!x` (returns `Bits(1)`)
- **Unary reductions**: `&x` (AND-reduce), `|x` (OR-reduce), `^x` (XOR-reduce) — all return `Bits(1)`
- **1-bit logical**: `&&`, `||` (require 1-bit operands; return `Bits(1)`)
- **Equality**: `==`, `!=` (return `Bits(1)`)

### Shifts

- `<<`: Logical left shift
- `>>`: Logical right shift (zero-fills from the MSB)
- `>>>`: Arithmetic right shift (sign-extends from the MSB)

### Arithmetic and Comparisons (`Int` only)

- Arithmetic: `+`, `-`, `*`, `/`, `%` (results wrap/truncate to operand width)
- Unsigned comparisons: `<`, `<=`, `>`, `>=` (return `Bits(1)`)
- Signed comparisons: `a.slt(b)`, `a.slte(b)`, `a.sgt(b)`, `a.sgte(b)` (require width `>= 1`; return `Bits(1)`)

Bitwise operators return `Int(w)` when both operands are `Int(w)`, and `Bits(w)` otherwise.

### Operator Precedence

Neo only applies precedence where it is unsurprising, and requires parentheses everywhere else:

- `*`, `/`, `%` bind tighter than `+`, `-`.
- Arithmetic, bitwise, and shift operators bind tighter than comparisons (`==`, `<`, ...).
- Comparisons bind tighter than `&&` and `||`.
- Chains of the same operator group left to right (`a + b - c`, `a & b & c`, `a ## b ## c`).

Everything else is an error until you add parentheses, including:

- Mixing `&`, `|`, and `^` with each other, with arithmetic, or with shifts: `(a & b) | c`, `(a + b) & c`.
- Mixing shifts with arithmetic, or chaining shifts: `a << (b + c)`, `(a << b) << c`.
- Mixing `##` with any other operator: `(a + b) ## c`.
- Chaining comparisons, or mixing `&&` with `||`: `(x && y) || z`.

## Concatenation (`##`)

The `##` operator concatenates two `Bits` or `Int` values MSB-first (`left` occupies the upper bits, `right` occupies the lower bits):

```neo
logic word(t): Bits(64) = hi_32 ## lo_32;
```

## Bit Selection (`{...}`)

Use curly braces to extract single bits, inclusive ranges, or multiple concatenated slices:

```neo
logic bit0(t): Bits(1) = val{0};         // Single bit
logic low_byte(t): Bits(8) = val{7:0};   // Inclusive slice [7:0] (MSB:LSB)
logic rev_byte(t): Bits(8) = val{0:7};   // Reversed range (a < b): flips bit order
logic packed(t): Bits(4) = val{1, 5:3};  // Concatenates bit 1 (MSB) with bits 5..3
```

All bit indices are verified at compile time to stay within `[0, width - 1]`. Bit selections can also appear on the left-hand side of assignments to drive disjoint bit slices of a wire.

## Picking a ready lane

Use `firstOne` when the next operation needs a grant mask, and `priorityEncode` when it needs an index. An empty request produces a zero grant and an invalid index, keeping a request for lane zero distinguishable from an idle cycle.

```neo
@top module Pick(t: Timing) {
  input ready(t): Bits(4);
  input lanes(t): Array(Int(8), 4);
  output count(t): Int(3);
  output selected(t): Option(Bits(2));
  output value(t): Int(8);
} {
  assign count = ready.popCount();
  assign selected = ready.priorityEncode();
  assign value = lanes.selectOneHot(ready.firstOne());
}
```

For `ready = "1100"` the count is two, the selected index is `.Valid("10")`, and `value` comes from lane 2. Decode a two-bit index back into a four-bit mask with `idx.oneHot(4)`.

## Choosing widths

Fixed projections use braces. A hardware position needs a selector such as `word.selectBit(offset)` or `word.selectSlice(offset, 8)`. The latter returns eight bits and fills any positions above the word with zeros.

For two `Int(8)` values, `a + b` returns eight bits, `a.wideAdd(b)` returns nine, and `a.fullMul(b)` returns sixteen. Use `product.truncate(8)` to discard the high byte explicitly. For two's-complement division use `a.sdiv(b)` and `a.srem(b)`. See [signed arithmetic](/language-reference/logic-types/int#widening-and-signed-arithmetic) for rounding and overflow.

## Methods and Type Width

- `x.asInt()`: Reinterprets a `Bits(w)` (or `Int(w)`) as `Int(w)`.
- `x.zextend(w2)`: Zero-extends `Bits(w)` or `Int(w)` to width `w2` (requires `w2 >= w`).
- `x.sextend(w2)`: Sign-extends `Int(w)` to width `w2` (requires `w >= 1` and `w2 >= w`).
- `x.repeat(n)`: Concatenates `n` copies of `x` (requires `w >= 1` and `n >= 1`, returning width `w * n`).
- `x.castTo(T)`: Reinterprets any logic value as `T` when both types have the same total bit width.
- `<LogicType>.width`: Evaluates to the compile-time `UInt` bit width of any logic type (e.g., `Int(32).width` is `32`).

For the full operator and method specification, see the [Bits Reference](/language-reference/logic-types/bits) and [Int Reference](/language-reference/logic-types/int).
