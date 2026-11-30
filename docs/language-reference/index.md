# Language Reference

The **Language Design** section explains Neo's core concepts, static checks, and output formats:

- [Compilation Overview](/language-reference/interpreter-architecture): How Neo verifies parameterized designs and compiles them to hardware.
- [Type System](/language-reference/type-system): Compile-time parameter types (`UInt`, `Pos`, `Bool`, `LogicType`, `Timing`) and hardware logic types.
- [Static Verification](/language-reference/validator): The compile-time checks Neo runs for widths, bounds, assignments, timing, and exhaustiveness.
- [Code Generation](/language-reference/generator): Specialization, bit packing, output formats (SystemVerilog, FIRRTL, JSON IR, ROHD stubs), and build flags.
- [Timing & Clock Domains](/language-reference/timing): Cycle-accurate timing rules and static clock-domain crossing (CDC) checks.

The **Logic Types Reference** documents exact bit layouts, operators, and methods for every hardware type:

- [Bits](/language-reference/logic-types/bits)
- [Int](/language-reference/logic-types/int)
- [Enums](/language-reference/logic-types/enums)
- [Structs](/language-reference/logic-types/structs)
- [Unions & Option](/language-reference/logic-types/unions)
- [Arrays, Tuples & Interfaces](/language-reference/logic-types/collections)
