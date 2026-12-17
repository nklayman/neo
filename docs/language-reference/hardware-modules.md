# Memory & External Modules

Use a [register array](/guide/arrays-and-tuples#decoded-register-writes) for a bank of flip-flops with a decoded write. Use `memory` for storage with explicit read and write ports, byte enables and a specified read latency. Use `external` when another SystemVerilog source supplies the implementation.

Each directive must be the only statement in its module body. Declare ordinary ports, including plain outputs. The directive implements the entire module. Callers still have to drive every input with the right type and timing.

Both directives require SystemVerilog for hardware generation. The [hardware IR](/language-reference/code-generation#hardware-ir-format-ir) records the implementation. FIRRTL and Dyno reject either directive (use [`AsyncFifo`](/language-reference/timing#asynchronous-fifo-asyncfifo) for a dual-clock buffer that also targets FIRRTL).

## Memory

Neo supports both single-clock `memory(clk, depth, synchronous[, initial_word])` and dual-clock `memory(wr_clk, rd_clk, depth, synchronous[, initial_word])`.

The processor example defines a reusable single-clock module in `examples/advanced/processor/src/memory.neo`:

```neo
pub module Ram(depth: UInt, bytes: UInt, reads: UInt, writes: UInt, sync_read: Bool, clk: Clock)
where depth >= 1, bytes >= 1, reads >= 1, writes >= 1 {
  input raddr(Dynamic(clk)): Array(Bits(clog2(depth)), reads);
  output rdata(Dynamic(clk)): Array(Bits(8 * bytes), reads);
  input waddr(Dynamic(clk)): Array(Bits(clog2(depth)), writes);
  input wdata(Dynamic(clk)): Array(Bits(8 * bytes), writes);
  input wmask(Dynamic(clk)): Array(Bits(bytes), writes);
} {
  memory(clk, depth, sync_read, 0);
}
```

In single-clock form, the first three arguments are the clock, the positive number of words and a compile-time boolean selecting synchronous reads. In dual-clock form, the first two arguments are `wr_clk` and `rd_clk` (`memory(wr_clk, rd_clk, depth, sync_read[, initial_word])`), followed by `depth`, `sync_read`, and the optional initialization word. An optional final argument initializes every word once. Supply a constant of the word width or bare `0` to clear all bits. Omitting it leaves the contents uninitialized. Clock reset does not clear memory. Check that the target synthesis flow supports initial contents.

### Port contract

All five named ports are required. Each is an array of `Bits` with `Dynamic` timing on its domain clock (`waddr`, `wdata`, and `wmask` on `wr_clk`; `raddr` and `rdata` on `rd_clk`, or all on `clk` in single-clock form). Read and write counts can differ. Each must be positive. A word is a positive multiple of eight bits.

| Port | Direction | One element per | Element width |
| --- | --- | --- | --- |
| `raddr` | Input | Reader | `clog2(depth)` |
| `rdata` | Output | Reader | Word width |
| `waddr` | Input | Writer | `clog2(depth)` |
| `wdata` | Input | Writer | Word width |
| `wmask` | Input | Writer | Bytes per word |

For `Ram(6, 4, 1, 2, true, clk)`, read port zero takes a three-bit word address and returns 32 bits. Each writer also takes a three-bit address, a 32-bit word and four byte enables. In `ram.waddr[1] = address`, the bracket chooses a fixed write port. The value of `address` chooses the word at runtime.

### Reads, writes and collisions

Neo checks the read mode at each RAM instance. For a synchronous read, the output register breaks the path from `raddr` to `rdata`, so a result can feed the next address. For an asynchronous read, that connection creates a combinational loop. If the mode is a parameter, feedback requires a constraint that guarantees synchronous reads.

- With `sync_read = true`, the rising edge samples the read address. The output after that edge contains the old word, including when the same edge writes that address.
- With `sync_read = false`, the read is combinational and follows the address and stored contents. A write becomes visible after the edge.
- On each rising edge, bit `j` of a writer's mask enables byte `j` of its data. Bit zero controls bits 7 through 0. An all-zero mask disables the write.
- When several writers target one word, the highest numbered enabled port wins **for each byte**. For example, port 0 writing `0xAABBCCDD` with mask `1110` and port 1 writing `0x11223344` with mask `0011` produce `0xAABB3344`.
- Unused address codes read as zero and ignore writes. A one-word memory uses zero-width addresses. The SystemVerilog emitter omits those ports.

A memory can run on a [gated clock](/language-reference/timing#gated-clocks), for example `Ram(16, 4, 1, 1, true, clk.gate(go))`, or on independent gated write and read clocks in dual-clock form. A write port writes only when its write clock enable is 1, and a synchronous read port samples `raddr` only when its read clock enable is 1; on disabled edges the read output holds. Asynchronous reads (`sync_read = false`) remain combinational on `raddr` and the stored contents.

Native simulation supports both read modes. With no initializer, the two-state simulator starts each word at zero. Specify an explicit initial value when the design depends on startup contents. A reset edge still performs enabled writes. Use SystemVerilog for external modules.

The SystemVerilog emitter generates an unpacked word array. The synthesis tool decides how to implement that array on the target. The processor's memory bench exercises both read modes and byte collisions.

```bash
neo test examples/advanced/processor/tests/ram_test.neo \
  --tb examples/advanced/processor/tests/ram_tb.sv
```

## External modules

Declare a child with a fixed port layout. Only `Timing` and `Clock` parameters are allowed. Save this example as `main.neo`.

```neo
module Flip(t: Timing) {
  input x(t): Bits(8);
  output y(t): Bits(8);
} {
  external();
}

@top module Top(t: Timing) {
  input d(t): Bits(8);
  output q(t): Bits(8);
} {
  mod flip = Flip(t);
  assign flip.x = d;
  assign q = flip.y;
}
```

Neo emits the instance and leaves its definition to the external source. Supply the module under its Neo declaration name with the usual [generated port names and bit layout](/language-reference/code-generation). For a clocked implementation, pass the clocks that need physical ports, for example `external(clk);`. A timing annotation alone does not create a clock input. The declared timing must describe the implementation's latency. Neo cannot verify the internals of external RTL.

Save the implementation as `flip.sv`.

```system-verilog
module Flip(input wire [7:0] x, output wire [7:0] y);
  assign y = {x[3:0], x[7:4]};
endmodule
```

Save the bench as `tb.sv`.

```system-verilog
module tb;
  wire [7:0] q;
  Top dut(.d(8'h56), .q(q));
  initial begin
    #1;
    if (q !== 8'h65) $fatal(1, "unexpected nibble order");
    $display("PASS");
    $finish;
  end
endmodule
```

Run the design and bench together. For synthesis, include `flip.sv` alongside the output from `neo build`. Split-file output also omits the external definition.

```bash
neo test main.neo --tb flip.sv --tb tb.sv
```
