# Language Reference

The **Language Design** section explains Neo's compilation model, type system, control flow, timing and reset semantics, static checks, and code generation:

- [Compilation Overview](/language-reference/compilation): How Neo validates parameterized designs and compiles them to hardware and native simulation.
- [Type System](/language-reference/type-system): Compile-time parameter types (`UInt`, `Bool`, `LogicType`, `Timing`, `Clock`, `Range`) and hardware logic types.
- [Control Flow & Generate Loops](/language-reference/control-flow): `assign`, `comb`, and `seq` blocks, conditionals, `case`/`match` patterns, `for` loops, and operator precedence.
- [Timing & Clock Domains](/language-reference/timing): Cycle-accurate timing rules, gated clocks, and static clock-domain crossing (CDC) checks.
- [Registers & Resets](/language-reference/registers-and-resets): Register declarations, clock-bound resets, `@reset` union defaults, and control-reset analysis.
- [Static Validation](/language-reference/verification): Complete list of compile-time Z3 and structural checks, plus clocked properties (`assert`, `assume`, `cover`).
- [Memory & External Modules](/language-reference/hardware-modules): Typed `memory` ports and linking `external` SystemVerilog modules.
- [Code Generation](/language-reference/code-generation): Specialization, bit packing, and output formats (SystemVerilog, FIRRTL, Dyno-IR, C++20 CPU and GPU `neo-sim`, Rust `neo-test`, C++20 `cpp-test`, Hardware IR, signal layout, and ROHD stubs).

The **Logic Types Reference** documents exact bit layouts, operators, and methods for every hardware type:

- [Bits](/language-reference/logic-types/bits)
- [Int](/language-reference/logic-types/int)
- [Enums](/language-reference/logic-types/enums)
- [Structs](/language-reference/logic-types/structs)
- [Unions & Option](/language-reference/logic-types/unions)
- [Arrays, Tuples & Interfaces](/language-reference/logic-types/collections)
