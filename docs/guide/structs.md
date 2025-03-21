# Structs

Structs group related wires together, enforcing identical timing and, when used as module IO, direction. They can also be parameterized.

## Definition

Structs are defined using the `struct` keyword, followed by the name and map of fields. Fields are of the form `name: type`, where `type` is an expression that resolves to a `LogicType` value. <!-- TODO: explain parameterization or at least link to page -->

Example:
```neo
struct MyStruct {
  a: Bits(32),
  b: Bits(32),
}

struct MyParameterizedStruct(t: LogicType) {
  a: Bits(32),
  b: t,
}
```

## Use

For unparameterized structs, the name becomes a `LogicType` value and can be used directly. For parameterized structs, the name is a function reference to be called with values for the parameters.

Example:
```neo
// Unparameterized
logic val: MyStruct;

// Parameterized
logic val: MyParameterizedStruct(Int(32));
```
