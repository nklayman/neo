# Parameterization

Modules, Structs, Unions, and Interfaces can all be parameterized. To do so, include a parameter list after the name in its declaration:

```neo
// This module has a single parameter "width", which is a natural number
module MyAdder(width: Nat) {
  input a: Int(width),
  input b: Int(width),
  output out: Int(width),
} {
  assign out = a + b;
}

// This struct has a logic type parameter "t"
struct MyStruct(t: LogicType) {
  a: t,
  b: t,
}
```

Then, pass a value for each parameter when instantiating it:

```neo
mod adder = MyAdder(32);
// adder.a, .b, and .out are all Int(32)

logic my_struct: MyStruct(Bits(64));
// my_struct.a and .b are both Bits(64)
```

Using parameterized modules and types may look like function calls, and that's because they are. You can learn more about that in the [language reference](/language-reference/type-system#logic-types).
