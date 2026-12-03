# Static Validation

Neo checks every `enum`, `struct`, `union`, `interface`, and `module` at compile time, using the [Z3](https://github.com/Z3Prover/z3) SMT solver to reason about parameters.

If a declaration passes `neo check` with no errors, **every** valid instantiation of it is well-typed, in bounds, latch-free, driven at most once per signal, and correct with respect to timing and clock domains.

Neo does not check that a module computes the right result. Use simulation or formal verification for that.

## What Neo Checks

### 1. Parameter Constraints & Arithmetic

- `UInt` parameters are assumed `>= 0`; `Pos` parameters are assumed `>= 1` inside the declaration and checked `>= 1` at every call site.
- `where` clauses are assumed inside the declaration and checked at every instantiation. A `where` clause that no parameter values can satisfy is an error.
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

### 3. Array & Bit-Select Bounds

- Static array indexing `arr[i]` verifies `0 <= i < len` for all valid parameters.
- Dynamic `arr.select(idx)` verifies `len >= 1` and that `idx` has width `clog2(len)`.
- Bit selections `x{hi:lo}` verify all indices lie within `[0, width - 1]`.

### 4. Single Assignment & Latch Prevention

- Each hardware location (whole signal, struct field, tuple element, array element, or bit slice) may be assigned at most once. For parameterized array indices and bit slices, Neo verifies that multiple assignments are disjoint.
- Inside `comb` blocks, every branch of an `if`, `case`, or `match` must assign exactly the same set of targets, an `if` that assigns anything must have an `else`, and a signal can't be read before it is assigned later in the same block.
- Inside `seq` blocks, `else` is optional (unassigned registers hold their previous value). A `logic` declared inside `seq` is a combinational temporary and is `0` on paths that don't assign it.
- `assign`, `comb`, and `seq` blocks can't be nested inside one another.
- A logic function must list every outer signal it drives in `#[...]`; listing a signal it never drives is a warning.

### 5. Timing & Clock Domains

- Assignments must follow Neo's timing rules (`Constant <= SingleCycle <= Dynamic`).
- Assigning a `Dynamic` value to a `SingleCycle` target is rejected.
- Cross-domain reads and writes between incompatible clocks are rejected. See [Timing & Clock Domains](/language-reference/timing).
- Every register runs on a named clock: `seq c { ... }` names it, and `Reg(x)` uses `x`'s clock (`Reg` of a constant is rejected).
- Different timing and clock parameters are different clocks unless a `where` clause relates them (`where tb: tb.clock == ta.clock`). These clauses are checked at every instantiation.
- Generated clock and reset port names (`clk`, `t_clk`, `clk_rst`) must not collide with the module's ports.

### 5a. Registers & Resets

- Only registers (`reg`, `output reg`) are assigned in `seq`, and registers are only assigned in `seq` on their own clock.
- A register whose type holds state (an enum, or a union with no `@reset` variant) or whose value reaches an `if`/`?:`/`case`/`match` decision in its module must have a reset value or `noreset`.
- Reset values must be constants of the register's type; resets are only declared on `@top` clocks, and `where clk: clk.hasReset` is checked at every instantiation.

See [Registers & Resets](/language-reference/registers-and-resets) for the exact rules and their known gaps.

### 6. `match` and `case` Exhaustiveness

- `match` on a `union` or `Option(T)` requires every variant to be covered unless a `_` wildcard is present, rejects duplicate variant arms and multiple wildcards, and checks that payload-less variants don't bind a payload variable.
- `case` on an `Enum`, `Bits(w)`, or `Int(w)` checks full coverage (all enum variants, or all `2^w` values when `w <= 8`; wider or parameterized widths require `_`).
- Duplicate patterns, unreachable `_` arms (when all values are already covered), and `_` arms placed before the final arm produce warnings.

### 7. Undriven Signal Warnings

Neo warns if any of the following are never driven:

- A module `output` port is never assigned.
- An assignable field on a module interface is neither assigned nor connected via `connect(...)`.
- An input port or assignable interface field on a submodule is never driven.
- A local `logic` signal declared without an initializer is never assigned.

### 8. Interfaces & Visibility

- `connect(a, b)` checks that both sides are the same interface with the same parameter values, have compatible directions, are in the same clock domain, and haven't already been driven.
- Imports enforce `pub` visibility, check that imported names exist, reject duplicate declarations, and forbid circular file imports.

## Solver Limits

If the solver can't decide a check within its time limit (default `2000 ms` per query), Neo reports an error instead of accepting a design it couldn't prove. Raise the limit with `--z3-timeout`, or use `--z3-rlimit` for limits that don't depend on machine speed (see [CLI options](/guide/installation#neo-check)).
