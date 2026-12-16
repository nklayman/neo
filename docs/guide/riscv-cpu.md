# RV32IM CPU & Doom

`examples/advanced/riscv_cpu` is a synthesizable **RV32IM out-of-order RISC-V processor** written in Neo that boots bare-metal **Doom**. You can run it live in your browser on the [Doom Demo page](/doom), where `neo-sim` and Verilator execute the exact same Neo RTL side by side in WebAssembly.

## Microarchitecture

The core extends the design ideas from the [Out-of-Order Processor](/guide/processor) to the full 32-bit RV32IM instruction set (plus `ECALL`/`EBREAK` halt decoding):

- **16-entry Structure-of-Arrays (SoA) ROB (`Depth = 16`)**: Single-issue dispatch and in-order retirement with Tomasulo operand capture, register renaming across 32 architectural registers (`x0` hardwired to zero), and branch/redirect flush recovery.
- **Dual out-of-order issue with `AgeArbiter`**:
  - **Lane 0 (ALU, branch, jump, load/store)**: Executes RV32I arithmetic, shifts, branchless 3-comparator branch resolution, `JAL`/`JALR`, byte/half/word loads (issued at ROB head), and store address/data capture (committed to memory at retirement).
  - **Lane 1 (3-stage RV32M Mul/Div `FlushPipe`)**: Shares a 32×32→64 multiplier (`MUL`, `MULH`, `MULHSU`, `MULHU`) and signed/unsigned divider/remainder unit (`DIV`, `DIVU`, `REM`, `REMU`) with speculative flush cancellation.
  - `AgeArbiter(n, clk)` arbitrates oldest-first relative to the circular ROB `head` pointer using `oneHot` and `firstOne` rather than priority-only slot-0 bias.
- **Branch and jump prediction**:
  - **64-entry 2-bit saturating Branch History Table (`bht_msb`, `bht_lsb`)** initialized to weakly taken.
  - **8-entry Return Address Stack (`ras`)** with speculative `ras_sp` and architectural checkpoint `arch_ras_sp` restored on mispredicts.
  - **Direct `JAL` target calculation** at dispatch and a **16-entry indirect BTB (`ibtb`)** for non-return `JALR` targets.
- **Pure state-only memory & fetch outputs**: `pc`, `fetch_ready`, `dmem_re`, `dmem_raddr`, `dmem_we`, `dmem_waddr`, `dmem_wdata`, `dmem_wmask`, `commit`, `redirect`, and `halted` depend only on register state, letting `neo-sim` emit its fused `run(io, n)` loop driver.

## Project Files

| Path | Contents |
| --- | --- |
| `examples/advanced/riscv_cpu/src/config.neo` | Word width (`XLen = 32`), ROB depth (`Depth = 16`), and internal 6-bit opcodes |
| `examples/advanced/riscv_cpu/src/decode.neo` | Combinational RV32IM decoder (`Decode`) with single-switch `case` dispatch |
| `examples/advanced/riscv_cpu/src/blocks.neo` | Reusable `Arbiter`, `AgeArbiter`, `FlushPipe`, and `RegFile` building blocks |
| `examples/advanced/riscv_cpu/src/main.neo` | Top-level `@top module Top(clk: Clock(reset: sync))` core |
| `examples/advanced/riscv_cpu/tb.sv` | Self-checking SystemVerilog bench with sequential RV32IM reference model |
| `examples/advanced/riscv_cpu/tests/rv32im_test.cpp` | C++20 verification & benchmark harness comparing `neo-sim` vs Verilator across 6 suites |
| `examples/advanced/riscv_cpu/doom/` | Bare-metal RV32IM Doom firmware builder, Freedoom demo WAD, C++20 harness, and Emscripten WASM build |

## Running Checks & Simulation Locally

```bash
# Type-, width-, reset-, and clock-check the project
neo check examples/advanced/riscv_cpu

# Run the self-checking SystemVerilog testbench with Icarus Verilog
neo test examples/advanced/riscv_cpu --tb examples/advanced/riscv_cpu/tb.sv

# Generate SystemVerilog or the native C++20 simulator header
neo build examples/advanced/riscv_cpu --format sv --out Top.sv
neo build examples/advanced/riscv_cpu --format sim --out Top.sim.hpp
```

To rebuild the browser WASM demo (`docs/public/doom/`) with Emscripten and Verilator installed:

```bash
./examples/advanced/riscv_cpu/doom/build-wasm.sh
```

## Why `neo-sim` Runs Doom Faster Than Verilator

In the browser demo, `neo-sim` compiles `examples/advanced/riscv_cpu` to ~25 KB of WebAssembly versus ~132 KB for Verilator 5.020:

- **Fused `run()` loop (`doom_harness.cpp`)**: Because the CPU uses one clock and state-only outputs, `TopSim::run(...)` keeps intermediate values in host registers across clock edges and dead-strips unread status outputs.
- **Structural lowering**: Per-slot ROB wakeup, broadcast capture, and `AgeArbiter` bit-scans lower to `std::countr_zero`, unpacked `std::array` storage, and O(1) bit operations; the 3-stage `FlushPipe` collapses into a ring buffer; and decode/ALU/MulDiv switches sink under their enable guards.

See [Simulation, Waveforms & Rust Testing](/guide/simulation-and-testing) for details on `run()` and `neo-sim` optimizations, or launch the [Live RV32IM Doom Demo](/doom).
