# Structs

A `struct` is a named, optionally parameterized type that packs its fields **LSB-first**, with optional read-only computed `get` getters.

## Syntax

```neo
pub struct Word(w: UInt) {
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

- **Field access & partial assignment**: Individual fields can be read or assigned independently (`s.field = ...`), as long as no field is driven twice. Leaving a field undriven is an error.
- **Struct literals**: Both explicit `MyStruct.{ a: x, b: y }` and inferred `.{ a: x, b: y }` (plus field punning `.{ a, b }`) must specify every declared field exactly once. The literal combines the timings of all its fields.
- **Getters (`get`)**:
  - Inside a getter body, `this` (of the struct type), all fields, and sibling getters are in scope.
  - Getters are read-only and inherit the receiver's timing.
  - Direct and mutual recursion between getters is rejected.
- **Parameterization**: Structs may take `UInt`, `Bool`, `LogicType`, `Timing`, and `Clock` parameters with `where` invariants. Two struct types match when they come from the same declaration with equal parameter arguments.

## Hardware Output

In generated SystemVerilog, a struct becomes a single bit vector of width `S.width`. Field reads become slices, and struct literals become concatenations (written MSB-first, so the last field comes first).

### Example

Source:

```neo
struct Pair {
  a: Int(32),
  b: Int(32),
}

@top
module SwapPair(t: Timing) {
  input in(t): Pair;
  output out(t): Pair;
} {
  assign out = .{ a: in.b, b: in.a };
}
```

Generated SystemVerilog:

```verilog
// source: swap_pair.neo:6:1
module SwapPair (
  input logic [63:0] in,  // Pair { a[31:0], b[63:32] }
  output logic [63:0] out  // Pair { a[31:0], b[63:32] }
);
  assign out = {in[31:0], in[63:32]};  // in.a, in.b
endmodule
```

In FIRRTL output, separate field assignments (such as `assign out.a = ...; assign out.b = ...;`) are combined into one connection to `out`. ROHD stubs include helper methods for packing struct ports.
