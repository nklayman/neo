# Unions & Option

A `union` (tagged union) holds exactly one of several named variants, each of which can carry a typed payload. The built-in `Option(T)` union represents data that may or may not be valid.

## Defining a Union

```neo
union MemReq(addr_w: UInt, data_w: UInt) {
  Read(Bits(addr_w)),
  Write(Tuple(Bits(addr_w), Bits(data_w))),
  Fence, // Payload-less variant
}
```

In generated hardware, a union is a tag in the low bits followed by the payload in the high bits. The tag numbers variants `0, 1, ...` in declaration order, and the payload area is as wide as the widest payload. `MemReq(16, 32)` above has a 2-bit tag and a 48-bit payload area. See the [Unions reference](/language-reference/logic-types/unions) for the exact layout.

## Constructing Union Values

Each variant is accessed through the union type, or with leading-dot shorthand when the expected union type is known:

```neo
logic req(t): MemReq(16, 32);

// Explicit type
assign req = MemReq(16, 32).Read(addr);

// Leading-dot shorthand (type inferred from `req`)
assign req = .Write((addr, wdata));

// Payload-less variants work with or without `()`
assign req = .Fence;
assign req = .Fence();
```

A variant with a payload inherits its payload's timing; a payload-less variant has `Constant` timing.

## Default Reset Variant (`@reset`)

One payload-less variant can be marked `@reset`. A register of the union's type with no reset value resets to that variant, and only its tag bits are reset:

```neo
union Slot {
  @reset Empty,
  Full(Bits(32)),
}

reg slot(t + 1): Slot;   // resets to .Empty when the clock's reset is active
```

`Option(T)` resets to `.Invalid` by default. See [Registers & Resets](/language-reference/registers-and-resets#default-reset-variants-reset).

## Built-In `Option(T)`

`Option(T)` is a built-in union with two variants, `Invalid` (tag `0`) and `Valid(T)` (tag `1`). It is `1 + T.width` bits wide: bit `0` is the valid bit and the payload sits above it.

```neo
logic maybe_val(t): Option(Int(32)) = if en {
  .Valid(x)
} else {
  .Invalid
};
```

## Pattern Matching with `match`

Use `match` to read a union or `Option(T)`. Each arm handles one variant and can bind its payload to a read-only name, so you can only read a payload when its variant is active:

```neo
comb {
  out = match maybe_val {
    Valid(v) => v + 1#32,
    Invalid => 0#32,
  };
}
```

Use `_` to ignore a payload, or as a catch-all arm:

```neo
comb {
  is_read = match req {
    Read(_) => 1,
    _ => 0,
  };
}
```

A `match` must cover every variant (or have a `_` arm). Neo also rejects duplicate arms, more than one `_` arm, and payload bindings on variants that have no payload.
