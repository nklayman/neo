# Static Verification

Neo verifies every `enum`, `struct`, `union`, `interface`, and `module` symbolically at compile time using the [Z3](https://github.com/Z3Prover/z3) SMT solver.

If a module passes `neo check` with zero errors, **every** valid instantiation of its parameters is proven to be well-typed, in-bounds, latch-free, single-assigned, and safe with respect to timing and clock domains.

## What Neo Checks

### 1. Parameter Constraints & Arithmetic

- `UInt` parameters are assumed `>= 0`; `Pos` parameters are assumed `>= 1` inside the declaration and checked `>= 1` at every call site.
- `where` clauses on `module`, `struct`, `union`, and `interface` declarations are checked for satisfiability, assumed inside the declaration body, and verified at every instantiation site.
- `UInt` subtraction checks `a >= b` (no underflow); `/` and `%` check `b >= 1` (no division by zero).
- `clog2(n)` requires `n >= 1` and automatically proves standard width properties (such as `n <= 2^clog2(n)`).

### 2. Types, Widths & 2-State Literals

- All operators, assignments, function arguments, and aggregate constructors are strictly type- and width-checked, including for parameterized widths.
- Bit-string literals `"..."` allow only `0` and `1` characters (no `x` or `z`).
- Sized constants (`v#w`, `n.toBits(w)`, `n.toInt(w)`) are rejected if the value cannot be proven to fit in `w` bits.
- Hardware `Int(w)` division `/` and modulo `%` reject constant zero divisors.
- `.castTo(T)` requires both types to have the exact same total bit width.
- Direct or mutual recursion in struct getters, types, or modules is rejected.
- Enums must be non-empty, have unique variant values, and fit in a 64-bit unsigned integer.
- User declarations cannot shadow the reserved `__defaultClock` identifier.

### 3. Array & Bit-Select Bounds

- Static array indexing `arr[i]` verifies `0 <= i < len` for all valid parameters.
- Dynamic `arr.select(idx)` verifies `len >= 1` and that `idx` has width `clog2(len)`.
- Bit selections `x{hi:lo}` verify all indices lie within `[0, width - 1]`.

### 4. Single Assignment & Latch Prevention

- Each hardware location (whole signal, struct field, tuple element, array element, or bit slice) may be assigned at most once. For parameterized array indices and bit slices, Neo verifies that multiple assignments are disjoint.
- Inside `comb` blocks, every branch of an `if`, `case`, or `match` must assign the exact same set of targets, `if` must include an `else` branch, and reading a signal before writing it in the same block is rejected.
- Inside `seq` blocks, `else` is optional (unassigned registers hold their previous value), while `seq`-local `logic` signals act as combinational temporaries that default to `0` when written conditionally.
- Logic blocks (`assign`, `comb`, `seq`) cannot be nested inside one another, and unused `#[...]` captures in logic functions produce a warning.

### 5. Timing & Clock Domains

- Assignments must follow Neo's timing rules (`Constant <= SingleCycle <= Dynamic`).
- Assigning a `Dynamic` value to a `SingleCycle` target is rejected.
- Cross-domain reads and writes between incompatible clocks are rejected. See [Timing & Clock Domains](/language-reference/timing).

### 6. `match` and `case` Exhaustiveness

- `match` on a `union` or `Option(T)` requires every variant to be covered unless a `_` wildcard is present, rejects duplicate variant arms and multiple wildcards, and checks that payload-less variants don't bind a payload variable.
- `case` on an `Enum`, `Bits(w)`, or `Int(w)` checks full coverage (all enum variants, or all `2^w` values when `w <= 8`; wider or parameterized widths require `_`).
- Duplicate patterns, unreachable `_` arms (when all values are already covered), and `_` arms placed before the final arm produce warnings.

### 7. Undriven Signal Warnings

At the end of checking a module (and at the end of blocks for uninitialized locals), Neo warns if any of the following are left undriven:

- A module `output` port is never assigned.
- An assignable field on a module interface is neither assigned nor connected via `connect(...)`.
- An input port or assignable interface field on a submodule is never driven.
- A local `logic` signal declared without an initializer is never assigned.

### 8. Interfaces & Visibility

- `connect(a, b)` checks that both sides use the same interface type with matching parameter values, have opposite directions, and haven't already been driven.
- Imports enforce `pub` visibility, check that imported names exist, reject duplicate declarations, and forbid circular file imports.

## Solver Limits

If a symbolic constraint is too complex to decide within the solver timeout (default `2000 ms`), Neo reports an error rather than silently accepting an unproven design. You can adjust limits with `--z3-timeout <MS>` and `--z3-rlimit <N>`.
