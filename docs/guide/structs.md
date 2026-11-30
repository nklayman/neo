# Structs

Structs group related values into a single named type. A struct signal has one timing and, as a port, one direction (use an [interface](/guide/decoupled) when fields need different directions). Fields can be read and assigned individually, structs can declare computed `get` properties, and they can be [parameterized](/guide/parameterization).

## Definition

```neo
struct Packet {
  valid,                // Omitted type defaults to Bits(1)
  addr: Bits(16),
  data: Int(32),
}

struct Pair(T: LogicType) {
  left: T,
  right: T,
}
```

In generated hardware, a struct is one bit vector with fields packed **LSB-first**: the first field (`valid`) is in the lowest bits and later fields are above it. `Packet.width` is the sum of the field widths (here `1 + 16 + 32 = 49`).

## Instantiating and Using Structs

Use an unparameterized struct by name; pass arguments to a parameterized one:

```neo
logic pkt(t): Packet;
logic pair(t): Pair(Int(32));
```

### Struct Literals and `.{...}` Shorthand

Build a struct value with `Packet.{ ... }`, or just `.{ ... }` when the struct type is known from context. Every field must be given exactly once:

```neo
assign pkt = .{
  valid: 1,
  addr: 0x0010#16,
  data: 42#32,
};
```

Field-name punning is supported when a variable in scope has the same name as the field:

```neo
assign pkt = .{ valid, addr, data };
```

A struct literal combines the timings of its fields (see [Timing & Clock Domains](/language-reference/timing)).

### Reading and Assigning Fields

Fields can be read or assigned individually (as long as each field is driven at most once), or the struct can be assigned as a whole:

```neo
assign pair.left = a;
assign pair.right = b;

logic sum(t): Int(32) = pair.left + pair.right;
```

## Struct Getters (`get`)

Structs can declare read-only computed properties using `get`. Inside a getter body, `this` refers to the struct value and all declared fields and sibling getters are directly in scope:

```neo
struct AluPair {
  a: Int(32),
  b: Int(32),
  get sum: Int(32) => a + b,
  get is_equal => this.a == this.b,   // Omitted return type defaults to Bits(1)
}
```

Getters are purely combinational and read-only (they cannot be assigned to). Direct or mutual recursion between getters is not allowed.
