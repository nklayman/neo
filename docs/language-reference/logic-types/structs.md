# Structs

A `struct` is a named, optionally parameterized type that packs its fields **LSB-first**, with optional read-only computed `get` getters.

## Syntax

```neo
pub struct Word(w: Pos) {
  lo: Int(w),
  hi: Int(w),
  get sum: Int(w) => lo + hi,
  get same => this.lo == this.hi,   // Omitted return type defaults to Bits(1)
}
```

## Bit Layout (LSB-First)

Fields are packed tightly in declaration order from **LSB to MSB**:

- Field 0 occupies `[w0 - 1 : 0]`.
- Field 1 occupies `[w0 + w1 - 1 : w0]`.
- Field `k` occupies `[offset_k + wk - 1 : offset_k]`.
- Total width `S.width` is the sum of all field widths.

## Rules

- **Field access & partial assignment**: Individual fields can be read or assigned independently (`s.field = ...`), as long as no field is driven twice. Leaving a field undriven triggers a warning.
- **Struct literals**: Both explicit `MyStruct.{ a: x, b: y }` and inferred `.{ a: x, b: y }` (plus field punning `.{ a, b }`) must specify every declared field exactly once. The literal combines the timings of all its fields.
- **Getters (`get`)**:
  - Inside a getter body, `this` (of the struct type), all fields, and sibling getters are in scope.
  - Getters are read-only and inherit the receiver's timing.
  - Direct and mutual recursion between getters is rejected.
- **Parameterization**: Structs may take `UInt`, `Pos`, `Bool`, `LogicType`, and `Timing` parameters with `where` invariants. Two struct types match when they come from the same declaration with equal parameter arguments.

## Hardware Output

In generated SystemVerilog (`--format sv`), a struct lowers to a single packed bit vector of width `S.width` with LSB-first field slicing and MSB-first concatenation (`{hi, lo}`).

### Example

Source:

```neo
struct Pair {
  a: Int(32),
  b: Int(32),
}

@top
module PassPair(t: Timing) {
  input in(t): Pair,
  output out(t): Pair,
} {
  assign out = .{ a: in.a, b: in.b };
}
```

Generated SystemVerilog (combinational-only, so no `__defaultClock` port is emitted):

```verilog
module PassPair (
  input logic [63:0] in,
  output logic [63:0] out
);
  assign out = {in[63:32], in[31:0]};
endmodule
```

In FIRRTL (`--format firrtl`), partial field assignments (such as `assign out.a = ...; assign out.b = ...;`) are automatically combined into valid whole-signal connections. In ROHD stubs (`--format rohd-stub`), helper methods are generated for packing struct ports in Dart.
