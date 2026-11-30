# Arrays, Tuples & Interfaces

This page covers arrays, tuples, `Clock`, interfaces, and the operations every logic type supports.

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
- **Functional mapping `arr.map(fn)`**:
  - `fn` must be a logic function `#(input x(...): T) -> output y(...): U => ...` with one input, a declared output, and no `#[...]` list (it may read outer signals but not drive them).
  - Returns `Array(U, len)` with the output timing of `fn`.

## `Tuple(T0, T1, ...)`

- **Constructor**: `Tuple(T0: LogicType, T1: LogicType, ...)` (any number of element types, including empty `Tuple()`).
- **Bit layout (LSB-first)**: Element `.0` sits at bit `0`, element `.1` immediately above it, etc. Total width is `sum(Ti.width)`.
- **Literals**: `(e0, e1, ...)`; combines the timings of all elements.
- **Element access**: `tup.0`, `tup.1`, ... (bounds-checked at compile time). Individual elements can be assigned independently.

## `Clock`

- Built-in 1-bit `LogicType` (`Clock.width == 1`).
- Every `Clock`-typed port or wire identifies its own clock domain for use with `Timing(clk)`, `Dynamic(clk)`, and `seq clk { ... }`.
- See [Timing & Clock Domains](/language-reference/timing).

## Interfaces & `Decoupled(T)`

### User-Defined Interfaces

```neo
pub interface Stream(T: LogicType, t: Timing) {
  output data(t): T,
  input ack(t): Bits(1),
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

### Built-In `Decoupled(T)`

`Decoupled(T: LogicType)` is a built-in interface equivalent to:

```neo
interface Decoupled(T: LogicType) {
  input ready(*): Bits(1),
  output req(*): Option(T),
}
```

- Both fields have `(*)` dynamic timing on the module's default clock. To put a `Decoupled` stage on another clock, give the module a `t: Timing` parameter and instantiate it with a timing on that clock (see [Choosing a Module's Clock](/language-reference/timing#choosing-a-module-s-clock)).
- Works with `provides`, `consumes`, and `connect(a, b)` just like user-defined interfaces.
- Flattens in generated hardware to `<name>_ready` (1 bit) and `<name>_req` (`1 + T.width` bits).

## Universal Properties & Methods

- **`T.width`**: The bit width of any logic type `T` as a compile-time `UInt`, including type parameters (`T: LogicType`).
- **`val.castTo(T: LogicType)`**: Reinterprets any hardware value as `T` while preserving its timing, provided both types have the same total bit width.
