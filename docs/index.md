---
# https://vitepress.dev/reference/default-theme-home-page
layout: home

hero:
  name: "Neo"
  text: "<div>A modern HDL for building hardware you can trust</div>"
  actions:
    - theme: brand
      text: Get Started
      link: /guide/
    - theme: alt
      text: Language Reference
      link: /language-reference/

features:
  - title: Modern Features and Syntax
    details: Neo combines expression-based hardware design with first-class parameterizable types—structs with getters, tagged unions, Option, tuples, arrays, and directional interfaces—so complex RTL stays concise and safe.
  - title: Instant Symbolic Z3 Verification
    details: Neo's unified Rust frontend uses Z3 symbolic execution to verify parameter invariants, bit widths, array bounds, single-assignment rules, pipeline timing, clock domains, and pattern exhaustiveness for all possible instantiations—directly in your editor via LSP.
  - title: Multi-Backend Hardware Compilation
    details: Neo elaborates verified designs into a versioned Concrete HW-IR and emits human-readable IEEE 1800 SystemVerilog, FIRRTL 3.3.0 for CIRCT (firtool), or Dart ROHD ExternalSystemVerilogModule interop stubs.
---
