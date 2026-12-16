# Type System

Neo has a two-level type system:

1. **Compile-time types** describe parameters and other values that exist only while compiling: `UInt`, `Bool`, `LogicType`, `Timing`, `Clock`, `Range`, lambdas, and logic functions.
2. **Logic types** describe the signals in your circuit: `Bits(w)`, `Int(w)`, enums, structs, unions, `Option(T)`, `Tuple(...)`, and `Array(T, len)`. A logic type is itself a compile-time value of type `LogicType`.

## Compile-Time Types

File-level `let` bindings support `UInt`, `Bool` and `LogicType`. Use [`pub let`](/guide/projects-and-imports#file-level-bindings) to export them. Clock, timing, function and hardware values stay local to the declarations that use them.

### `UInt`

Unbounded non-negative compile-time integer (`>= 0`):

- Supports `+`, `-`, `*`, `/`, `%`, and comparisons (`<`, `<=`, `>`, `>=`, `==`, `!=` returning `Bool`).
- Subtraction `a - b` is checked at compile time to ensure `a >= b` (no underflow).
- Division `a / b` and modulo `a % b` are checked to ensure `b >= 1` (no division by zero).
- Can be `0`, so it can describe zero-width types (`Bits(0)`, `Array(T, 0)`) and constants (`0#0`). Use `where n >= 1` when a declaration requires a strictly positive width or length (for `n - 1`, `clog2(n)`, `.repeat(n)`, `.select`, or `.sextend(w2)`).
- Methods: `.toBits(w: UInt)` -> `Bits(w)` constant, `.toInt(w: UInt)` -> `Int(w)` constant.

### `Bool`

Compile-time boolean with literals `true` and `false`:

- **Unary**: `!b`
- **Binary**: `&&`, `||`, `^`, `==`, `!=`
- **Methods**: `b.toBits()` converts a compile-time `Bool` into a 1-bit `Constant`-timed `Bits(1)` hardware value.
- **Control flow**: `if cond { ... } else { ... }` on a compile-time `Bool` evaluates statically.

### `LogicType`

`LogicType` is the type of logic types. Built-in constructors (`Bits`, `Int`, `Array`, `Option`, `Tuple`) and parameterized `struct`/`union` declarations return a `LogicType`, and an unparameterized `enum`, `struct`, or `union` name is one.

Every `LogicType` has a `.width` property giving its packed bit width as a `UInt`:

```neo
let total_w = MyStruct.width;
```

### `Timing`

A cycle timing (`Constant`, `SingleCycle`, or `Dynamic`). Supports `t + n` (`Timing + UInt`), `t.clock`, `Timing(clk)`, and `Dynamic(clk)`. See [Timing & Clock Domains](/language-reference/timing).

### `Clock`

A clock domain. Clocks come from `clk: Clock` parameters, timings (`t.clock`), and gated clocks (`c.gate(en)`). Clocks are used by `seq clk { ... }`, `Timing(clk)`, `Dynamic(clk)`, and `Decoupled(T, clk)`.

- `c.hasReset`: evaluates to a compile-time `Bool` indicating whether the clock has a reset attached at `@top`.
- `c.gate(en)`: derives a gated clock enabled by the 1-bit signal `en` on `c`.
- Clocks support `==` and `!=` (producing a `Bool`), so they can be related in `where` clauses. A `Clock` is not a logic type: it can't be stored in a signal or used in an expression. See [Timing & Clock Domains](/language-reference/timing#clocks).

### `Range`

Compile-time integer ranges over `UInt` bounds used by `for` generate loops:

- `start..end`: half-open range covering `start <= i < end` (empty when `start >= end`).
- `start..=end`: inclusive range covering `start <= i <= end`.
- Arithmetic binds tighter than `..` / `..=`, so `0..n + 1` parses as `0..(n + 1)`. See [Control Flow & Generate Loops](/language-reference/control-flow#generate-loops-for).

### Interfaces, Modules, and Functions

- **Interfaces**: `interface` declarations and `Decoupled(T, clk)` define directional port bundles used with `provides`, `consumes`, and `connect(a, b)`.
- **Modules**: `mod inst = MyMod(...);` instantiates a submodule whose ports and interfaces are accessed as named fields.
- **Lambdas**: `(a, b) => expr` are functions over compile-time values.
- **Logic functions**: `#[drives](input x(t): T) -> output y(t): U => expr` are reusable pieces of combinational logic, called with `fn#(arg)` or passed to `Array.map(fn)`. `#[...]` lists outer signals the function drives. See [Parameterization](/guide/parameterization#logic-functions).

## Logic Types

Every logic value (port, `logic` signal, register, or expression) has a logic type, a [timing, and a clock domain](/language-reference/timing). Every logic value supports `.castTo(T)`, which reinterprets its bits as `T` when both types have the same width.

| Type | Width | Bit Layout |
| --- | --- | --- |
| `Bits(w)` | `w` | Raw bit vector (`w >= 0`) |
| `Int(w)` | `w` | Integer bit vector (`Int(w) <: Bits(w)`) |
| `Enum` | `max(1, bit_len(max_val))` | Minimum unsigned width (at least 1 bit) |
| `Struct` | `sum(field.width)` | LSB-first field packing |
| `Union` | `tag_w + max(payload.width)` | `[data (MSB), tag (LSB)]`; 1-variant has `tag_w = 0` |
| `Option(T)` | `1 + T.width` | `[payload (MSB), valid_tag (LSB)]` (`Invalid = 0`, `Valid = 1`) |
| `Tuple(T0, ...)` | `sum(Ti.width)` | LSB-first element packing (`.0`, `.1`, ...) |
| `Array(T, len)` | `len * T.width` | LSB-first element packing (`[0]` at LSB) |

### Subtyping and Type Compatibility

- **`Int(w) <: Bits(w)`**: Any `Int(w)` can be used wherever a `Bits(w)` of the same width is expected. Converting `Bits(w)` back to `Int(w)` requires `.asInt()`.
- **Mixed branches**: When the branches of an `if`, `case`, `match`, or `?:` produce `Int(w)` and `Bits(w)`, the result is `Bits(w)`.
- **Declarations are distinct types**: Two different `enum`, `struct`, `union`, or `interface` declarations are never interchangeable, even with identical fields. Use `.castTo(T)` to convert between same-width types explicitly.
