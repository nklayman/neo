# Arrays & Tuples

`Array(T, len)` is a fixed-size list of values of one type, and `Tuple(T0, T1, ...)` is a fixed group of values of different types. Both pack their elements **LSB-first**: element `0` is in the lowest bits.

## Arrays: `Array(T, len)`

`Array(T, len)` holds `len` elements of type `T` and is `len * T.width` bits wide.

### Static Indexing (`arr[i]`)

`arr[i]` takes a compile-time index. Neo proves `i < len` for every valid parameter value:

```neo
module LastElement(T: LogicType, len: UInt, t: Timing)
where len >= 1 {
  input data(t): Array(T, len);
  output last(t): T;
} {
  // Because `where len >= 1` guarantees `len` is non-zero, Neo proves `len - 1`
  // cannot underflow and `0 <= len - 1 < len`.
  assign last = data[len - 1];
}
```

You can also assign individual elements with `arr[i] = ...`, as long as every element is driven exactly once.

### Dynamic Indexing (`.select(idx)`)

To pick an element using a hardware signal, use `.select(idx)`, which builds a multiplexer:

```neo
module Mux(T: LogicType, len: UInt, t: Timing)
where len >= 1 {
  input table(t): Array(T, len);
  input idx(t): Bits(clog2(len));
  output out(t): T;
} {
  assign out = table.select(idx);
}
```

- The array must be non-empty, and `idx` must be exactly `clog2(len)` bits wide (`Bits` or `Int`).
- If `len` isn't a power of two, out-of-range indices produce `0`.

### Decoded register writes

Brackets are reserved for compile-time indices, including parameters and loop variables. A dynamic write requires decoding hardware. Request it explicitly on a register array inside `seq`.

```neo
module Bank(clk: Clock) {
  input idx(Dynamic(clk)): Bits(2);
  input data(Dynamic(clk)): Int(8);
  input enable(Dynamic(clk));
  output q(Dynamic(clk)): Int(8);
} {
  reg rows(Dynamic(clk)): Array(Int(8), 3) = 0;
  seq clk {
    if enable { rows.write(idx, data); };
  }
  assign q = rows.select(idx);
}
```

The address width is `clog2(len)`, including zero bits for one row. At the clock edge the selected row takes a complete element. The remaining rows hold. For address 3 in this example the write does nothing and the read returns zero.

A write claims the entire array for driver checking. Put competing writes in mutually exclusive branches or use a [memory with explicit ports](/language-reference/hardware-modules#memory). A second simultaneous write or a conflicting static assignment is an error.

### Functional Mapping (`.map(fn)`)

`.map(fn)` applies a [logic function](/guide/parameterization#logic-functions) to every element and returns a new array:

```neo
module IncrementAll(len: UInt, t: Timing) {
  input xs(t): Array(Int(16), len);
  output ys(t): Array(Int(16), len);
} {
  let inc = #(input x(t): Int(16)) -> output y(t): Int(16) => x + 1#16;
  assign ys = xs.map(inc);
}
```

The function must take one input and declare an output. It can read other signals, but can't drive any (no `#[...]` list).

### Working across lanes

In this example each lane adds its index to its input. A balanced addition tree combines the adjusted values, and `zip` preserves the original and adjusted values side by side.

```neo
@top module Lanes(t: Timing) {
  input xs(t): Array(Int(8), 4);
  output pairs(t): Array(Tuple(Int(8), Int(8)), 4);
  output total(t): Int(8);
  output remaining(t): Int(8);
} {
  let adjust = #(input i(t): Bits(2), input x(t): Int(8))
    -> output y(t): Int(8) => x + i.zextend(8).asInt();
  let add = #(input a(t): Int(8), input b(t): Int(8))
    -> output y(t): Int(8) => a + b;
  let sub = #(input a(t): Int(8), input b(t): Int(8))
    -> output y(t): Int(8) => a - b;

  logic adjusted(t): Array(Int(8), 4) = xs.mapIndexed(adjust);
  assign pairs = xs.zip(adjusted);
  assign total = adjusted.reduce(add);
  assign remaining = adjusted.fold(100#8, sub);
}
```

Given input lanes 1, 2, 3 and 4, the adjusted lanes are 1, 3, 5 and 7. The total is 16 and the fold subtracts each lane from an initial 100, leaving 84. Both results wrap at eight bits.

For a grant mask, `xs.selectOneHot(grant)` selects rows with one bit per lane. The hardware ORs all selected rows. Use [`firstOne`](/guide/bits-and-int#picking-a-ready-lane) on a request mask to grant only the lowest ready lane. See the [array reference](/language-reference/logic-types/collections#one-hot-selection-and-pairing) for the exact types and ordering.

## Tuples: `Tuple(T0, T1, ...)`

A tuple groups values without declaring a struct. Elements are accessed by position: `.0`, `.1`, and so on.

```neo
module Swap(A: LogicType, B: LogicType, t: Timing) {
  input pair(t): Tuple(A, B);
  output swapped(t): Tuple(B, A);
} {
  assign swapped = (pair.1, pair.0);
}
```

- Build a tuple with `(e0, e1, ...)`.
- Read or assign individual elements with `.0`, `.1`, etc.
- `Tuple(A, B).width` is `A.width + B.width`.

## Bit-Width Reinterpretation (`.castTo(T)`)

Any logic value (arrays, tuples, structs, unions, enums, `Bits`, and `Int`) can be reinterpreted as another type of the same total width with `.castTo(T)`. The bits are unchanged:

```neo
logic bytes(t): Array(Bits(8), 4) = word.castTo(Array(Bits(8), 4)); // word: Bits(32)
```
