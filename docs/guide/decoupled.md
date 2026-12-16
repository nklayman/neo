# Interfaces & Decoupled

An interface bundles related signals that flow in both directions, such as a request and its response, into one port. One module *provides* the interface and another *consumes* it. You can declare your own interfaces or use the built-in `Decoupled(T, clk)` ready/valid interface.

## Defining Custom Interfaces

An `interface` lists `input` and `output` fields from the **provider's** point of view. Interfaces can be [parameterized](/guide/parameterization) like modules and structs:

```neo
pub interface MemBus(addr_w: UInt, data_w: UInt, t: Timing) {
  output req_valid(t);               // Defaults to Bits(1)
  output addr(t): Bits(addr_w);
  output wdata(t): Bits(data_w);
  input rdata(t + 1): Bits(data_w);
}
```

Compile-time `let` bindings (such as `let strb_w = (data_w + 7) / 8;`) are also allowed inside an `interface` block to derive field widths or timings from parameters.

## `provides` and `consumes`

A module exposes an interface in its I/O block using `provides` or `consumes`:

- **`provides`**: The module drives the interface's `output` fields and reads its `input` fields.
- **`consumes`**: The reverse: the module drives the `input` fields and reads the `output` fields.

```neo
module Producer(t: Timing) {
  provides bus: MemBus(16, 32, t);
} {
  assign {
    bus.req_valid = 1;
    bus.addr = 0x1000#16;
    bus.wdata = 42#32;
  }
}

module Consumer(t: Timing) {
  consumes bus: MemBus(16, 32, t);
} {
  reg rdata_q(t + 1): Bits(32);
  seq t.clock {
    rdata_q = bus.wdata;
  }
  assign bus.rdata = rdata_q;
}
```

## Connecting Interfaces with `connect(a, b)`

`connect(a, b)` wires up every field of two matching interfaces at once. Use it at the top level of a module body (not inside `comb` or `seq`) in two ways:

- **Between submodules**: connect one submodule's `provides` interface to another's `consumes` interface.
- **Passthrough**: connect a submodule's interface to the same interface on the enclosing module, so the parent exposes the submodule's interface as its own.

```neo
@top
module System(t: Timing) {
  provides ext_bus: MemBus(16, 32, t);
} {
  mod prod = Producer(t);
  mod cons = Consumer(t);
  connect(prod.bus, cons.bus);

  // Passthrough from a submodule to the parent module's own port:
  mod ext_prod = Producer(t);
  connect(ext_prod.bus, ext_bus);
}
```

Neo checks that both sides are the same interface with the same parameters, that their directions are compatible, and that none of the fields are already driven. Leaving any assignable interface field undriven or unconnected is a compile-time error (`undriven_interface_field`).

## Built-In `Decoupled(T, clk)` Interface

For ready/valid handshakes, Neo provides the built-in `Decoupled(T, clk)` interface. The provider sends data and the consumer signals when it can accept it. It is equivalent to:

```neo
interface Decoupled(T: LogicType, clk: Clock) {
  input ready(Dynamic(clk)): Bits(1);    // Driven by consumer
  output req(Dynamic(clk)): Option(T);   // Driven by provider; Valid(data) or Invalid
}
```

Because `req` is an [`Option(T)`](/guide/unions#built-in-option-t), the valid bit and data travel together, and a consumer has to `match` on `req` before it can read the data. Both fields are `Dynamic(clk)` because a handshake can complete on any cycle of `clk`. Modules that only exchange handshakes usually take a `clk: Clock` parameter for this.

### Example: Combinational Pass-Through Stage

```neo
module IncrementStage(clk: Clock) {
  consumes in: Decoupled(Int(32), clk);
  provides out: Decoupled(Int(32), clk);
} {
  assign in.ready = out.ready;

  comb {
    out.req = match in.req {
      Valid(x) => .Valid(x + 1#32),
      Invalid => .Invalid,
    };
  }
}
```

### Example: Priority Arbiter

```neo
module Arbiter(T: LogicType, clk: Clock) {
  consumes a: Decoupled(T, clk);
  consumes b: Decoupled(T, clk);
  provides out: Decoupled(T, clk);
} {
  comb {
    match a.req {
      Valid(x) => {
        out.req = .Valid(x);
        a.ready = out.ready;
        b.ready = 0;
      },
      Invalid => {
        out.req = b.req;
        a.ready = 0;
        b.ready = out.ready;
      },
    }
  }
}
```

Because every branch of a `comb` block must assign the same signals, forgetting to drive `a.ready`, `b.ready`, or `out.req` in either arm is a compile-time error.

### Generated Port Flattening

In generated hardware, each interface field becomes its own port named `<interface>_<field>` (e.g., `in_ready`, `in_req`, `out_ready`, `out_req`).
