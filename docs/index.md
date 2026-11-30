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
    details: Expression-based hardware design with first-class parameterizable types—structs with getters, tagged unions, Option, tuples, arrays, and directional interfaces—so complex RTL stays concise and readable.
  - title: Instant Static Verification
    details: Check parameter invariants, bit widths, array bounds, single-assignment rules, pipeline timing, clock domains, and pattern exhaustiveness across every valid parameter combination—right in your editor.
  - title: Clean Hardware Output
    details: Compile verified designs to readable SystemVerilog, FIRRTL, or ROHD wrappers that drop straight into your existing simulation and synthesis flows.
---
