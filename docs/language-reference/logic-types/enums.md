# Enums

An `enum` defines a distinct, unparameterized logic type with named variants mapped to explicit non-negative integer values. For variants that carry typed payloads, see [Unions & Option](/language-reference/logic-types/unions).

## Syntax

```neo
pub enum State {
  Idle = 0,
  Busy = 1,
  Done = 2,
}
```

## Width & Bit Representation

- The bit width of an enum is `max(1, bit_length(max_variant_value))`.
- A **1-value enum** (e.g., `enum Single { Only = 0 }`) has width **`1`**, never `0`.
- Query at compile time via `State.width`.

## Rules

- Enums are nominally typed: an enum value can only be assigned to or compared with (`==`, `!=`) values of the same enum type.
- Variant accessors (`State.Idle` or inferred `.Idle`) produce `Constant`-timed values of type `State`.
- `case` expressions on an enum must cover all variants unless a `_` wildcard is present. Duplicate variants, unreachable `_` arms, and non-trailing `_` arms produce warnings.
- Enums must have at least one variant, unique variant values, and values that fit in a 64-bit unsigned integer.
- `.castTo(T)` is supported whenever `State.width == T.width`.

## Hardware Output

In generated SystemVerilog and FIRRTL, enum signals lower to packed bit vectors of width `State.width`. Referenced variant constants emit `localparam` definitions in SystemVerilog and sized constant literals with variant name comments in FIRRTL.
