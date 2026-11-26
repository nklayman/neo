# Language Reference

The **Language Design** section documents the architecture and formal semantics of the Rust Neo compiler:

- [Compiler Architecture](/language-reference/interpreter-architecture): Overview of the Rust workspace crates and end-to-end compilation pipeline.
- [Type System](/language-reference/type-system): Neo's two-level type system—compile-time meta types (`UInt`, `Pos`, `Bool`, `LogicType`, `Timing`, ...) and hardware logic types.
- [Symbolic Validator](/language-reference/validator): Z3-powered symbolic verification checks, exhaustiveness rules, and diagnostic codes.
- [Elaboration & Backends](/language-reference/generator): Monomorphization into versioned Concrete HW-IR (`neo-ir`), SystemVerilog, FIRRTL 3.3.0, and Dart ROHD stubs.
- [Timing & Clock Domains](/language-reference/timing): The timing lattice (`Constant <= SingleCycle <= Dynamic`) and static clock-domain crossing (CDC) verification.

The **Logic Types Reference** provides exact rules, bit layouts, operators, and methods for each hardware type:

- [Bits](/language-reference/logic-types/bits)
- [Int](/language-reference/logic-types/int)
- [Enums](/language-reference/logic-types/enums)
- [Structs](/language-reference/logic-types/structs)
- [Unions & Option](/language-reference/logic-types/unions)
- [Arrays, Tuples & Interfaces](/language-reference/logic-types/collections)
