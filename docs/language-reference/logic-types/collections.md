# Arrays, Tuples & Interfaces

This page covers arrays, tuples, interfaces, and the operations every logic type supports.

## `Array(T, len)`

- **Constructor**: `Array(elem: LogicType, len: UInt)` (requires `len >= 0`).
- **Bit layout (LSB-first)**: Element `i` occupies `[i * T.width + T.width - 1 : i * T.width]`. Total width is `len * T.width`.
- **Static indexing `arr[i]`**:
  - `i` must be `UInt`, verified at compile time to satisfy `0 <= i < len`.
  - Individual elements can be assigned independently as long as their indices are provably disjoint.
- **Dynamic indexing `arr.select(idx)`**:
  - Requires `len >= 1`.
  - `idx` must be `Bits(clog2(len))` or `Int(clog2(len))`.
  - Returns `T` with the combined timing of `arr` and `idx`.
  - Out-of-range runtime indices (`idx >= len` when `len` is not a power of two) evaluate to all-zeros (`0`).
- **Decoded write** `arr.write(idx, value)` claims a single register-array write port in `seq`. The address follows the same width rule as `select`. The selected element receives a complete value. An out-of-range address leaves all rows unchanged.
- **Functional mapping `arr.map(fn)`**:
  - `fn` must be a logic function `#(input x(...): T) -> output y(...): U => ...` with one input, a declared output, and no `#[...]` list (it may read outer signals but not drive them).
  - Returns `Array(U, len)` with the output timing of `fn`.

### Write ports

`arr.write(idx, value);` is a statement inside `seq` on the register array's clock. The array must have at least one row. Supply a complete element of type `T` and an address of exactly `clog2(len)` bits. The payload, address and enclosing conditions are subject to timing and clock checks. The address is a [control decision](/language-reference/registers-and-resets).

The call generates a decoder and a write enable per row. The selected row updates at the edge. A read on the same edge observes the old register value unless you implement forwarding. A write to a one-row array takes a zero-width address such as `""`.

The call claims the array for assignment checking. Two calls in separate `if` statements conflict, even when their addresses are different. Choose a single writer with `if` and `else` or use [memory ports](/language-reference/hardware-modules#memory) for concurrent writes. The [bank example](/guide/arrays-and-tuples#decoded-register-writes) shows the single-port form.

### One-hot selection and pairing

| Expression | Result | Constraints |
| --- | --- | --- |
| `xs.selectOneHot(mask)` | `T` | `len >= 1` and a mask of exactly `len` bits |
| `xs.zip(ys)` | `Array(Tuple(T, U), len)` | `ys` has type `Array(U, len)` |

Both calls combine input timings. Mask bit `i` selects `xs[i]`. The hardware ORs the packed values of all selected rows, returning all zeros for a zero mask. Multiple selections can produce an invalid encoding for a tagged type. Use `mask.firstOne()` to select exactly one row whenever any bit is set.

In `xs.zip(ys)[i]`, field `.0` comes from `xs` and occupies the low bits. Field `.1` comes from `ys`.

### Indexed mapping, reduction and folding

Each operation takes a [logic function](/guide/parameterization#logic-functions) with two inputs, one declared output and no captured writes. The function's input and output timings must be compatible with the values it consumes and produces. These operations expand the function at elaboration time.

| Call | Function signature | Result | Order |
| --- | --- | --- | --- |
| `xs.mapIndexed(f)` | `(Bits(clog2(len)), T) → U` | `Array(U, len)` | Index first, element second |
| `xs.reduce(f)` | `(T, T) → T` | `T` | Pair adjacent elements at each level and carry an odd last element forward |
| `xs.fold(init, f)` | `(A, T) → A` | `A` | Start with `init` and pass the accumulator first, from index zero upward |

`mapIndexed` and `reduce` require nonempty arrays. Mapping a singleton passes a zero-width index. Reducing a singleton returns its element. Folding an empty array returns `init`. For four elements, the reduction is `f(f(x0, x1), f(x2, x3))`. The fold is `f(f(f(f(init, x0), x1), x2), x3)`. Choose a fold if the order of operations matters.

## `Tuple(T0, T1, ...)`

- **Constructor**: `Tuple(T0: LogicType, T1: LogicType, ...)` (any number of element types, including empty `Tuple()`).
- **Bit layout (LSB-first)**: Element `.0` sits at bit `0`, element `.1` immediately above it, etc. Total width is `sum(Ti.width)`.
- **Literals**: `(e0, e1, ...)`; combines the timings of all elements.
- **Element access**: `tup.0`, `tup.1`, ... (bounds-checked at compile time). Individual elements can be assigned independently.

## Interfaces & `Decoupled(T, clk)`

### User-Defined Interfaces

```neo
pub interface Stream(T: LogicType, t: Timing) {
  output data(t): T;
  input ack(t): Bits(1);
}
```

- Declared with `interface Name(params...) [where ...] { (input|output) field(timing)[: Type], ... }`.
- Directions in the `interface` body are written from the **provider's** perspective:
  - In a `provides` module, `output` fields are assignable and `input` fields are read-only.
  - In a `consumes` module, directions flip (`input` fields are assignable, `output` fields are read-only).
  - From the parent module, a submodule's interface (`sub.intf`) is seen from the other side: the parent drives the fields the submodule reads, and reads the fields it drives.
- **`connect(a, b)`**:
  - Valid at module top level (not inside `comb`/`seq`).
  - Requires both sides to have the same interface type and matching parameter values.
  - Requires compatible directions, so it works both between submodules (`connect(prod.bus, cons.bus)`) and for passthrough to the parent's own interface (`connect(sub.bus, parent_bus)`).
  - Marks all assignable fields on both sides as driven so they cannot be assigned a second time.

### Built-In `Decoupled(T, clk)`

`Decoupled(T: LogicType, clk: Clock)` is a built-in interface equivalent to:

```neo
interface Decoupled(T: LogicType, clk: Clock) {
  input ready(Dynamic(clk)): Bits(1);
  output req(Dynamic(clk)): Option(T);
}
```

- Both fields are `Dynamic(clk)`. A `Decoupled` stage usually takes the clock as a `clk: Clock` parameter, so each instance runs on whatever clock its caller passes (see [Timing & Clock Domains](/language-reference/timing#timing-parameters-assume-nothing)).
- Works with `provides`, `consumes`, and `connect(a, b)` just like user-defined interfaces.
- Flattens in generated hardware to `<name>_ready` (1 bit) and `<name>_req` (`1 + T.width` bits).

## Universal Properties & Methods

- **`T.width`**: The bit width of any logic type `T` as a compile-time `UInt`, including type parameters (`T: LogicType`).
- **`val.castTo(T: LogicType)`**: Reinterprets any hardware value as `T` while preserving its timing, provided both types have the same total bit width.
