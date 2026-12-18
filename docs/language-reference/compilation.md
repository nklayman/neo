# Compilation Overview

Neo checks your entire design, for every valid parameter value, before it generates any hardware or simulator code.

## How Compilation Works

`neo build` runs four stages:

1. **Parse & resolve imports**: Neo reads your `neo.toml` manifest (if present), parses the entry file and any imported `.neo` files, and checks that there are no circular file imports.
2. **Validation**: Neo evaluates [file-level bindings](/guide/projects-and-imports#file-level-bindings) in source order. Every `enum`, `struct`, `union`, `interface`, and `module` is checked once for *all* valid parameter values. See [Static Validation](/language-reference/verification).
3. **Specialization**: If there are no errors, Neo starts from your `@top` modules (or `--top <module>`), substitutes concrete parameter values, creates one module per distinct set of parameters and clock/reset modes, and lowers composite types into packed bit vectors while preserving `IrModuleTiming` metadata alongside the Concrete IR (`neo-ir`).
4. **Output**: Neo emits SystemVerilog (`sv`), FIRRTL 3.3.0 (`firrtl`), Dyno-IR (`dyno`), standalone C++20 CPU or GPU simulator headers (`sim`, `sim-gpu`), typed Rust or C++20 test bindings (`rust-test`, `cpp-test`), Hardware IR JSON (`ir`), signal layout JSON (`layout`), or ROHD wrapper stubs (`rohd-stub`). See [Code Generation](/language-reference/code-generation).

RTL emitters (`sv`, `firrtl`, `dyno`) rely only on the specialized Hardware IR, whereas `neo-sim`, `neo-test`, and `--format cpp-test` also consume elaborated timing and clock metadata (`IrModuleTiming`) to detect `SingleCycle` pipeline islands and hoist per-clock reset paths, then re-verify every fusion precondition directly on the flattened IR.

## CLI Workflows

- `neo check` runs only stages 1 and 2.
- `neo build` runs stages 1–4 for any target format.
- [`neo sim`](/guide/installation#neo-sim) builds a cached C++20 native executable via `neo-sim` and runs either a batch simulation (printing a decoded table or writing `.neowave` / `.vcd`) or an interactive session (`--interactive`). Use [`neo wave`](/guide/installation#neo-wave) to inspect `.neowave` traces or export `.vcd`.
- [`neo test`](/guide/installation#neo-test) runs stages 1–4 with SystemVerilog output, compiles the supplied testbench with Icarus Verilog, and executes it with `vvp`.
- [`neo-test`](/guide/simulation-and-testing#type-safe-rust-unit-testing-neo-test) embeds generated Rust types and dual fused/traced `neo-sim` shared libraries directly inside Cargo `#[test]` suites, while [`--format cpp-test`](/guide/simulation-and-testing#type-safe-c20-unit-testing-format-cpp-test) generates standalone C++20 headers with the same typed DUT interface and failure waveform replay.

## Why Validate Symbolically First?

In traditional hardware generators, a bug inside a parameterized module might stay hidden until someone happens to instantiate it with the right combination of parameters.

Neo instead checks each declaration against its parameter types and `where` constraints, treating parameters as unknowns rather than trying specific values:

- **Errors appear where the bug is**: If a width calculation can underflow or a bit slice can go out of bounds for *any* allowed parameter value, Neo reports it in the declaration, even if nothing instantiates it yet.
- **Checking cost doesn't grow with instantiations**: A parameterized module is checked once, no matter how many configurations use it.
- **Fast editor feedback**: Because checking doesn't require building the whole design, the language server (`neo lsp`) can report errors as you type.
