# Type System

Neo has a two-level type system:

1. **Compile-time types** govern parameters and compile-time expressions (`UInt`, `Pos`, `Bool`, `LogicType`, `Timing`, lambdas, and logic functions).
2. **Hardware logic types** (`LogicType`) describe the actual signals, ports, wires, and registers in your circuit (`Bits(w)`, `Int(w)`, `Clock`, `Enum`, `Struct`, `Union`, `Option(T)`, `Tuple(...)`, `Array(T, len)`).

## Compile-Time Types

### `UInt` and `Pos`

Neo provides two non-negative compile-time integer types:

- **`UInt`** (`>= 0`): Non-negative integer.
  - Supports `+`, `-`, `*`, `/`, `%`, and comparisons (`<`, `<=`, `>`, `>=`, `==`, `!=` returning `Bool`).
  - Subtraction `a - b` is checked at compile time to ensure `a >= b` (no underflow).
  - Division `a / b` and modulo `a % b` are checked to ensure `b >= 1` (no division by zero).
  - Supports zero-based array indexing (`arr[0]`), zero-width types (`Bits(0)`, `Int(0)`, `Array(T, 0)`), and zero-width constants (`0#0`).
  - Methods: `.toBits(w: UInt)` -> `Bits(w)` constant, `.toInt(w: UInt)` -> `Int(w)` constant.
- **`Pos`** (`>= 1`): Strictly positive integer.
  - Assumed `>= 1` inside the declaration body and checked `>= 1` at every call site.
  - Useful for non-empty widths and lengths: `Array(T, len)` with `data[len - 1]`, `clog2(n)`, `.repeat(n)`, and `.sextend(w2)`.

### `Bool`

Compile-time boolean with literals `true` and `false`:

- **Unary**: `!b`
- **Binary**: `&&`, `||`, `^`, `==`, `!=`
- **Methods**: `b.toBits()` converts a compile-time `Bool` into a 1-bit `Constant`-timed `Bits(1)` hardware value.
- **Control flow**: `if cond { ... } else { ... }` on a compile-time `Bool` evaluates statically.

### `LogicType`

`LogicType` represents a hardware type treated as a first-class compile-time value. Built-in constructors (`Bits`, `Int`, `Array`, `Option`, `Tuple`) and parameterized `struct`/`union` declarations return a `LogicType`.

Every `LogicType` has a `.width` property giving its packed bit width as a `UInt`:

```neo
let total_w = MyStruct.width;
```

### `Timing`

Represents a cycle-accurate timing value (`Constant`, `SingleCycle`, or `Dynamic`). Supports `t + n` (`Timing + UInt`), `Timing()`, `Timing(clk)`, and `Dynamic(clk)`. See [Timing & Clock Domains](/language-reference/timing).

### Hardware Values

Every hardware signal, port, wire, register, or combinational expression carries:

- A hardware type (`LogicType`)
- A cycle timing and clock domain

Every hardware value supports `.castTo(T: LogicType)`, which reinterprets its packed bits as `T` whenever both types have the same total bit width.

### `Clock`

`Clock` is a built-in 1-bit `LogicType` representing a clock wire. Each `Clock`-typed port or wire identifies its own clock domain for use with `Timing(clk)`, `Dynamic(clk)`, and `seq clk { ... }`.

### Interfaces, Modules, and Functions

- **Interfaces**: `interface` declarations and `Decoupled(T)` define directional port bundles used with `provides`, `consumes`, and `connect(a, b)`.
- **Modules**: `mod inst = MyMod(...);` instantiates a submodule whose ports and interfaces are accessed as named fields.
- **Compile-time lambdas**: `(a, b) => expr` abstract over compile-time expressions.
- **Hardware logic functions**: `#[caps](input x(t): T) -> output y(t): U => expr` abstract over combinational hardware logic, invoked via `fn#(arg)` or passed to `Array.map(fn)`.

## Hardware Logic Types & Subtyping

| Hardware Type | Packed Width | Bit Layout |
| --- | --- | --- |
| `Bits(w)` | `w` | Raw bit vector (`w >= 0`) |
| `Int(w)` | `w` | Integer bit vector (`Int(w) <: Bits(w)`) |
| `Clock` | `1` | Single clock wire with its own clock domain |
| `Enum` | `max(1, bit_len(max_val))` | Minimum unsigned width (at least 1 bit) |
| `Struct` | `sum(field.width)` | LSB-first field packing |
| `Union` | `tag_w + max(payload.width)` | `[data (MSB), tag (LSB)]`; 1-variant has `tag_w = 0` |
| `Option(T)` | `1 + T.width` | `[payload (MSB), valid_tag (LSB)]` (`Invalid = 0`, `Valid = 1`) |
| `Tuple(T0, ...)` | `sum(Ti.width)` | LSB-first element packing (`.0`, `.1`, ...) |
| `Array(T, len)` | `len * T.width` | LSB-first element packing (`[0]` at LSB) |

### Subtyping and Type Joins

- **`Int(w) <: Bits(w)`**: Any `Int(w)` can be used wherever a `Bits(w)` of the same width is expected. Converting `Bits(w)` back to `Int(w)` requires `.asInt()`.
- **Branch type joins**: When branches of `if`, `case`, `match`, or ternary `?:` produce `Int(w)` and `Bits(w)` of equal width, the combined result has type `Bits(w)`.
- **Nominal identity**: Distinct `enum`, `struct`, `union`, and `interface` declarations are distinct types and cannot be implicitly interchanged (use `.castTo(T)` for explicit same-width bit reinterpretation).
