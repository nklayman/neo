---
title: Live RV32IM Doom Simulator Comparison
description: Play Doom live in your browser on the exact same Neo RV32IM out-of-order CPU RTL compiled with neo-sim vs Verilator to WebAssembly, side by side.
sidebar: false
aside: false
outline: false
prev: false
next: false
pageClass: neo-doom-page
---

# Live RV32IM Doom: `neo-sim` vs Verilator

Both panels below are running **Doom in real time inside your browser** on the exact same synthesizable **Neo RV32IM out-of-order CPU RTL**, compiled to WebAssembly by **`neo-sim`** on the left and **Verilator** on the right. Every simulated clock cycle executes real 32-bit RISC-V instructions—fetch, branch prediction, out-of-order issue, memory-mapped VGA output, and in-order retirement—in parallel Web Workers.

<div class="neo-wide">
  <DoomCompare />
</div>

## What both simulators are running

This is not an emulator or a simplified behavioral model—both WebAssembly binaries simulate the same cycle-accurate Neo RTL design (`examples/advanced/riscv_cpu`) executing the exact same bare-metal RV32IM Doom firmware (`doom.bin`) and WAD data (`freedoom_demo.wad`):

- **Out-of-order RV32IM core**: 16-entry reorder buffer (`Depth = 16`) in Structure-of-Arrays layout, single-issue dispatch, out-of-order issue with Tomasulo operand capture, and in-order retirement.
- **Dual-issue execution**: One ALU/branch/load-store lane plus a 3-stage pipelined multiplier/divider (`FlushPipe`) with speculative flush recovery.
- **Branch prediction**: 64-entry 2-bit saturating BHT, 8-entry Return Address Stack (RAS) with architectural checkpointing on redirect, direct `JAL` target prediction, and a 16-entry indirect BTB (`iBTB`) for `JALR` targets.
- **Memory-mapped peripherals**: 32 MiB RAM, read-only WAD window, 320×200 8-bit palettized VGA framebuffer presentation register, cycle-derived millisecond timer (`45,000 cycles/ms`), keyboard FIFO, and serial UART boot log.

## Why `neo-sim` runs so much faster

Because Neo preserves high-level structure—clock domains, reset policies, array layouts, and typed unions—through code generation, `neo-sim` emits a compact standalone C++20 model (compiling to ~25 KB of WebAssembly vs ~132 KB for Verilator) rather than flattening everything to generic bit-vector evaluation:

- **Sparse ROB bit-scans & O(1) lowering**: Per-slot wakeup, issue, and update loops compress to `std::countr_zero` bitmask scans, O(1) priority encoders, and unpacked `std::array` storage instead of scanning every ROB slot every cycle.
- **State-only combinational caching & guard sinking**: Combinational outputs depending only on registers are cached once per edge, while decode, ALU, and Mul/Div switch arms are sunk under their exact enable guards.
- **Pipeline fusion**: Multi-stage feed-forward pipelines like the 3-stage `FlushPipe` collapse into fused ring-buffer evaluations, eliminating redundant per-cycle stage shifts.

Use **Neo-Sim Only** in the toolbar above to pause Verilator and give `neo-sim` a dedicated CPU core for maximum interactive framerate, or click **Load Custom WAD** to drop in your own `DOOM1.WAD` or `DOOM.WAD`.

Want to dig into the CPU design and native C++20 benchmarks? Read the [Out-of-Order Processor guide](/guide/processor) and [Simulation, Waveforms & Rust Testing](/guide/simulation-and-testing).

## Attribution & licenses

- **Freedoom**: Ships with a compact demo WAD built from [Freedoom](https://freedoom.github.io/), licensed under the 3-clause BSD license (`Copyright © 2001-2024 Contributors to the Freedoom project`).
- **Doom engine**: Built from [doomgeneric](https://github.com/ozkl/doomgeneric) (based on Chocolate Doom / id Software's Doom source release), licensed under the GNU General Public License v2.0.
