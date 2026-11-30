# Enums

Enums define a custom type with named variants mapped to explicit integer values. Enums support `==`, `!=`, and exhaustive `case` expressions. For variants that carry typed payloads, see [Unions & Option](/guide/unions).

## Definition

```neo
pub enum AluOp {
  Add = 0,
  Sub = 1,
  And = 2,
  Or = 3,
}
```

An enum is as wide as its largest variant value needs, and at least 1 bit (so `enum Unit { Only = 0 }` is 1 bit wide). `AluOp` above is 2 bits; `AluOp.width` gives the width at compile time.

## Usage

An enum name can be used directly as a type, and its variants are accessed with `EnumName.Variant` (or leading-dot shorthand `.Variant` when the expected type is known):

```neo
module Alu(t: Timing) {
  input op(t): AluOp,
  input a(t): Int(32),
  input b(t): Int(32),
  output out(t): Int(32),
} {
  comb {
    out = case op {
      .Add => a + b,
      .Sub => a - b,
      .And => a & b,
      .Or => a | b,
    };
  }
}
```

You can also compare enum values with `==` and `!=`:

```neo
logic is_add(t): Bits(1) = op == AluOp.Add;
```

## Exhaustiveness Checking

A `case` on an enum must handle every variant or include a `_` arm. Missing variants are a compile-time error that lists them; repeated variants and an unnecessary `_` arm produce warnings.
