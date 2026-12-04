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

You can also assign individual elements with `arr[i] = ...`, as long as no element is driven twice.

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
