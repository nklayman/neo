# Language Reference

The **Language Design** section explains Neo's core concepts, static checks, and output formats:

- [Compilation Overview](/language-reference/compilation): How Neo validates parameterized designs and compiles them to hardware.
- [Type System](/language-reference/type-system): Compile-time parameter types (`UInt`, `Bool`, `LogicType`, `Timing`, `Clock`) and hardware logic types.
- [Static Validation](/language-reference/verification): The compile-time checks Neo runs for widths, bounds, assignments, timing, and exhaustiveness.
- [Code Generation](/language-reference/code-generation): Specialization, bit packing, and output formats (SystemVerilog, FIRRTL, Dyno-IR, JSON IR, layout JSON and ROHD stubs).
- [Timing & Clock Domains](/language-reference/timing): Cycle-accurate timing rules and static clock-domain crossing (CDC) checks.
- [Registers & Resets](/language-reference/registers-and-resets) covers assignment, reset requirements and control flow across module boundaries.
- [Memory & External Modules](/language-reference/hardware-modules) describes typed memory ports and linking external SystemVerilog.
- [Clocked Properties](/language-reference/verification#clocked-properties) explains assertions, assumptions and coverage.

The **Logic Types Reference** documents exact bit layouts, operators, and methods for every hardware type:

- [Bits](/language-reference/logic-types/bits)
- [Int](/language-reference/logic-types/int)
- [Enums](/language-reference/logic-types/enums)
- [Structs](/language-reference/logic-types/structs)
- [Unions & Option](/language-reference/logic-types/unions)
- [Arrays, Tuples & Interfaces](/language-reference/logic-types/collections)
