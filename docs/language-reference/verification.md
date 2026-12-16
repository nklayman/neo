# Static Validation

Neo checks every `enum`, `struct`, `union`, `interface`, and `module` at compile time, using the [Z3](https://github.com/Z3Prover/z3) SMT solver to reason about parameters.

If a declaration passes `neo check` with no errors, **every** valid instantiation of it is well-typed, in bounds, latch-free, driven at most once per signal, and correct with respect to timing and clock domains.

Neo does not check that a module computes the right result. Use simulation or formal verification for that.

## What Neo Checks

### 1. Parameter Constraints & Arithmetic

- `UInt` parameters are assumed `>= 0` inside the declaration and checked `>= 0` at every call site.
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

### 3. Array, Bit-Select & Generate-Loop Bounds

- Static array indexing `arr[i]` verifies `0 <= i < len` for all valid parameters and loop bounds.
- Dynamic `arr.select(idx)` and `arr.write(idx, val)` verify `len >= 1` and that `idx` has width `clog2(len)`.
- Bit selections `x{hi:lo}` verify all indices lie within `[0, width - 1]`.

### 4. Single Assignment & Latch Prevention

- Each hardware location (whole signal, struct field, tuple element, array element, or bit slice) may be assigned at most once. For parameterized array indices, bit slices, and `for` generate loops, Neo verifies via Z3 that assignments across branches and distinct loop iterations (`i < i'`) are disjoint (`multi_assignment`, reporting concrete counterexamples when they collide).
- Inside `comb` blocks, every branch of an `if`, `case`, or `match` must assign exactly the same set of targets, an `if` that assigns anything must have an `else`, and a signal can't be read before it is assigned later in the same block.
- Inside `seq` blocks, `else` is optional (unassigned registers hold their previous value). A `logic` declared inside `seq` is a combinational temporary and requires complete assignment in every branch. Branches that write the same register must cover the same locations.
- `assign`, `comb`, and `seq` blocks can't be nested inside one another.
- A logic function must list every outer signal it drives in `#[...]`; listing a signal it never drives is a warning.

### 5. Timing & Clock Domains

- Assignments must follow Neo's timing rules (`Constant <= SingleCycle <= Dynamic`).
- Assigning a `Dynamic` value to a `SingleCycle` target is rejected.
- Cross-domain reads and writes between incompatible clocks are rejected. See [Timing & Clock Domains](/language-reference/timing).
- Every register runs on a named clock: `seq c { ... }` names it, and `Reg(x)` uses `x`'s clock (`Reg` of a constant is rejected).
- Different timing and clock parameters are different clocks unless a `where` clause relates them (`where tb.clock == ta.clock`). These clauses are checked at every instantiation.
- Generated clock and reset port names (`clk`, `t_clk`, `clk_rst`) must not collide with the module's ports.

### 6. Registers & Resets

- Only registers (`reg`, `output reg`) are assigned in `seq`, and registers are only assigned in `seq` on their own clock.
- A register whose type holds state (an enum, or a union with no `@reset` variant) or whose value reaches an `if`/`?:`/`case`/`match` decision, dynamic address/mask, or gated clock enable, including through a module connection, must have a reset value or `noreset`.
- Reset values must be constants of the register's type; resets are only declared on `@top` clocks, and `where clk.hasReset` is checked at every instantiation.

See [Registers & Resets](/language-reference/registers-and-resets) for the exact rules and their known gaps.

### 7. `match` and `case` Exhaustiveness

- `match` on a `union` or `Option(T)` requires every variant to be covered unless a `_` wildcard is present, rejects duplicate variant arms and multiple wildcards, and checks that payload-less variants don't bind a payload variable.
- `case` on an `Enum`, `Bits(w)`, or `Int(w)` checks full coverage (all enum variants, or all `2^w` values when `w <= 8`; wider or parameterized widths require `_`).
- [Masked cases](/guide/logic-values#masked-cases) require constant, disjoint patterns and a final wildcard. Exact values are checked against every mask.
- In ordinary cases, duplicate patterns, unreachable `_` arms (when all values are already covered), and `_` arms placed before the final arm produce warnings.

### 8. Complete drivers

[Complete assignment](/guide/modules#complete-assignments) is mandatory. A wholly missing driver reports an `undriven_*` error. Missing fields, elements or bits report `incomplete_assignment` with an uncovered path when available. Zero-width values need no driver. There is no warning flag that permits partial assignments.

### 9. Interfaces & Visibility

- `connect(a, b)` checks that both sides are the same interface with the same parameter values, have compatible directions, are in the same clock domain, and haven't already been driven.
- Imports enforce `pub` visibility, check that imported names exist, reject duplicate declarations, and forbid circular file imports.

## Clocked properties

Use `assert`, `assume` and `cover` as statements inside `seq`. Each takes a one-bit condition on the block's clock and a quoted message. Neo checks the arguments and clock domain when compiling. A simulator or verification tool evaluates the condition on the rising edge, before register updates become visible.

```neo
@top module Guard(clk: Clock(reset: sync)) {
  input valid(Dynamic(clk));
  input requests(Dynamic(clk)): Bits(4);
  input grant(Dynamic(clk)): Bits(4);
} {
  seq clk {
    if valid {
      assume(requests != 0#4, "a valid cycle has a request");
      assert(grant == requests.firstOne(), "wrong priority grant");
      cover(requests.popCount() > 1#3, "competing requests");
    };
  }
}
```

| Statement | Meaning when its enclosing branch runs |
| --- | --- |
| `assert(cond, "message")` | Require `cond`. A failure reports the Neo file, line, column and message. SystemVerilog uses `$fatal`. |
| `assume(cond, "message")` | State a constraint on the environment. The generated SystemVerilog uses an immediate `assume`. |
| `cover(cond, "message")` | Mark a condition of interest. The generated SystemVerilog uses an immediate `cover`. |

An inactive branch satisfies assertions and assumptions and never counts as a cover hit. Properties are disabled while the clock's reset is active. The IR preserves all three messages. SystemVerilog includes the message in the assertion failure and leaves assumption and coverage reporting to the tool.

[`neo sim`](/guide/simulation-and-testing#ram-and-clocked-assertions) enforces `assert` and stops before the failing edge changes state. Native simulation does not enforce `assume` or collect `cover` hits.

[`neo test`](/guide/installation#neo-test) runs a simulation. Passing a run only checks the exercised inputs and cycles. Define `SYNTHESIS` in your SystemVerilog flow to exclude the property checks. FIRRTL and Dyno reject designs containing properties.

## Solver Limits

If the solver can't decide a check within its time limit (default `2000 ms` per query), Neo reports an error instead of accepting a design it couldn't prove. Raise the limit with `--z3-timeout`, or use `--z3-rlimit` for limits that don't depend on machine speed (see [CLI options](/guide/installation#neo-check)).
