# Compilation Overview

Unlike embedded HDLs (where compile-time errors and hardware-generation errors happen in separate phases), Neo checks your entire design symbolically before generating any hardware.

## How Compilation Works

When you run `neo build`, your project moves through four stages:

1. **Parse & resolve imports**: Neo reads your `neo.toml` manifest (if present), parses the entry file and any imported `.neo` files, and checks that there are no circular file imports.
2. **Symbolic verification**: Every `enum`, `struct`, `union`, `interface`, and `module` is checked once across *all* valid parameter values. Neo verifies types, bit widths, array and slice bounds, parameter constraints, single-assignment rules, latch freedom, pattern exhaustiveness, pipeline timing, and clock domains.
3. **Specialization & lowering**: If checking succeeds with no errors, Neo starts from your `@top` modules, evaluates all compile-time parameters to concrete values, specializes each unique module instantiation, and flattens composite types into packed bit vectors.
4. **Output generation**: Finally, Neo emits the requested format—SystemVerilog, FIRRTL, JSON hardware IR, or ROHD wrapper stubs.

Running `neo check` runs only stages 1 and 2, giving fast feedback without generating output files.

## Why Verify Symbolically First?

In traditional hardware generators, a bug inside a parameterized module might stay hidden until someone happens to instantiate it with the right combination of parameters.

Because Neo checks each declaration symbolically using its parameter constraints (`UInt >= 0`, `Pos >= 1`, and `where` clauses):

- **Errors are caught at definition time**: If a width calculation can underflow or a bit slice can go out of bounds for *any* legal parameter value, Neo flags it immediately—even if the module isn't instantiated yet.
- **Checking scales with code size, not instantiation count**: A parameterized module is verified once regardless of how many different widths or configurations use it.
- **Fast editor feedback**: The built-in language server (`neo lsp`) re-checks only edited files and the files that depend on them, providing live diagnostics, hover info, go-to-definition, find-references, and completions as you type.

See [Static Verification](/language-reference/validator) and [Code Generation](/language-reference/generator) for details on each stage.
