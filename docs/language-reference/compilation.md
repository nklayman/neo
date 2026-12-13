# Compilation Overview

Neo checks your entire design, for every valid parameter value, before it generates any hardware.

## How Compilation Works

`neo build` runs four stages:

1. **Parse & resolve imports**: Neo reads your `neo.toml` manifest (if present), parses the entry file and any imported `.neo` files, and checks that there are no circular file imports.
2. **Validation**: Neo evaluates [file-level bindings](/guide/projects-and-imports#file-level-bindings) in source order. Every `enum`, `struct`, `union`, `interface`, and `module` is checked once for *all* valid parameter values. See [Static Validation](/language-reference/verification).
3. **Specialization**: If there are no errors, Neo starts from your `@top` modules, substitutes concrete parameter values, creates one module per distinct set of parameters, and flattens composite types into bit vectors.
4. **Output**: Neo emits SystemVerilog, FIRRTL, Dyno-IR, JSON hardware IR, signal layout JSON or ROHD wrapper stubs. See [Code Generation](/language-reference/code-generation).

`neo check` runs only stages 1 and 2. [`neo test`](/guide/installation#neo-test) runs all four stages with SystemVerilog output, compiles the supplied bench with Icarus and runs it with `vvp`.

## Why Validate Symbolically First?

In traditional hardware generators, a bug inside a parameterized module might stay hidden until someone happens to instantiate it with the right combination of parameters.

Neo instead checks each declaration against its parameter types and `where` constraints, treating parameters as unknowns rather than trying specific values:

- **Errors appear where the bug is**: If a width calculation can underflow or a bit slice can go out of bounds for *any* allowed parameter value, Neo reports it in the declaration, even if nothing instantiates it yet.
- **Checking cost doesn't grow with instantiations**: A parameterized module is checked once, no matter how many configurations use it.
- **Fast editor feedback**: Because checking doesn't require building the whole design, the language server can report errors as you type.
