# GPU Simulation Backend (`--format sim-gpu`)

**Status:** Implemented and differentially verified on NVIDIA RTX 5080 (`sm_120`, 84 SMs, 16 GiB VRAM).
**Date:** 2026-12-17

This document summarizes the architecture, optimization pipeline, CLI workflow, controlled ablations, and measured GPU vs CPU vs Verilator performance for GPU-accelerated Neo hardware simulation (`--format sim-gpu`).

## 1. Motivation and Execution Model

Cycle-accurate RTL simulation is fundamentally memory-latency and dependency bound on a single hardware instance. Executing one clock tick of a complex out-of-order CPU such as BOOM requires thousands of dependent combinational and sequential operations before advancing to the next cycle, so parallelizing within one instance across GPU threads hits launch, barrier, and warp-synchronization bottlenecks.

GPU acceleration in `neo-sim` therefore targets the two regimes where Neo designs expose abundant parallelism:

1. **Multi-Instance SIMT Swarm Simulation (`StandardLoop` / custom megakernels):** Running hundreds to tens of thousands of independent DUT instances in parallel, one instance per CUDA thread, organized into 32-lane warp tiles (`AoSoA-32`). Use cases include constrained-random verification with diverse seeds, software test suites across many ELF binaries or initial register states, fault injection, and design-space sweeps.
2. **Time-Parallel `OpenLoopVectorized` Batch Simulation:** For designs whose single clock domain has zero cross-cycle feedback outside structural feed-forward pipelines (`PipelineIsland`s), inputs at cycle `t` can be mapped in parallel across `N` GPU threads in three race-free kernel phases (`drain`, `map`, `refill`).

On single-instance latency (`N=32`, 1 warp), an RTX 5080 reaches `0.34 Mcyc/s` on `BoomCached` vs `0.80 Mcyc/s` on 1 CPU core (`2.4x` slower per single core, because GPU clock speed and per-thread `local_bytes` spill latency dominate at low warp occupancy). Once enough instances populate the 84 SMs (`N=10,752` on `BoomCached`, `N=8,192` on `BoomSoc`, `N=65,536` on `processor`), aggregate GPU throughput reaches:
- **`DeepPipe16` (`OpenLoopVectorized`, `N=16,777,216`):** `49,912.88 Mcyc/s` device-resident (`798.6 GB/s`, `97.0x` over CPU) and `962.05 Mcyc/s` end-to-end over PCIe (`1.9x`).
- **`WidePipe16` (256-bit, `OpenLoopVectorized`, `N=1,048,576`):** `8,484.52 Mcyc/s` device-resident (`814.5 GB/s`, `84.7x` over CPU) and `151.13 Mcyc/s` end-to-end (`1.5x`).
- **`examples/advanced/processor` (`N=65,536`):** `6,785.14 Mcyc/s` (`80.0x` over 1c CPU, `13.5x` over 24c CPU).
- **`BoomCached` (`N=10,752`, lockstep):** `55.55 Mcyc/s` (`185x` over Verilator 5.020 1c, `69.4x` over `neo-sim` 1c, `6.9x` over 16c CPU). Under 32-way warp divergence (distinct instruction/latency per lane), throughput is `26.94 Mcyc/s` (`N=10,752`).
- **`BoomSoc` (`N=8,192`, lockstep):** `36.68 Mcyc/s` on `cache_branch_short` (`4.2x` over 24c CPU, `53.9x` over 1c CPU) and `48.85 Mcyc/s` on `soc_io_short` (`6.8x` over 24c CPU, `64.3x` over 1c CPU; divergent `N=5,376` sustains `41.62 Mcyc/s`, 95.4% of lockstep).

## 2. Architecture (`crates/neo-sim/src/gpu.rs`, `emit.rs`, `lib.rs`)

### 2.1 `WarpTile` AoSoA-32 Memory Layout

Naive Array-of-Structures (`AoS`) places each instance sequentially in global memory, causing adjacent lanes in a 32-thread warp to issue non-coalesced 128-byte cache-line transactions. Structure-of-Arrays (`SoA`) over all `N` instances causes long strides between fields of a single instance when total instance count fluctuates.

`neo-sim` emits an `AoSoA-WARP` layout parameterized by `warp_size` (default `32`, configurable power of two in `1..=64`):

- **`WarpScalar<T, WARP>`:** Stores `T data[WARP]`. When warp lanes access the same register simultaneously, accesses coalesce into contiguous transactions.
- **`WarpWide<W, WARP>` / `WarpWideSlot`:** Stores wide (`>64`-bit) values across exact 32-bit limbs as `uint32_t words[NL][WARP]`, so all 32 lanes read limb `k` from a single coalesced 128-byte sector.
- **`WarpArr<ElemW, N, WARP, Scalar>`:** Unpacked register arrays stored with `[elem][lane]` or `[elem][limb][lane]` minor-lane indexing for coalesced element reads.
- **`WarpMem<Width, Depth, Reads, WARP>`:** Synchronous and combinational memories stored word-major across `[addr][limb][lane]` so lockstep word accesses coalesce across warp lanes.
- **`WarpPipeRing<W, Depth, WARP>`:** Coalesced ring buffers backing fused `PipelineIsland` stages.
- **Hot-to-cold field ordering & thin handle:** Scalars, small wide vectors, cached combinational wires, and ring buffers are placed first in `WarpTile`, while large unpacked arrays and SRAMs come last. The simulator handle class (`<Top>GpuSim`) stores only `_tile` (`WarpTile*`), `_lane` (`uint32_t`), and the device assertion flag pointer (`_asserted`), keeping I/O structs and ports out of device persistent state to avoid bloating register/local pressure.

### 2.2 Native 32-bit `BitVec<W>` Arithmetic

NVIDIA PTX executes native 32-bit integer instructions (`add.cc`, `addc`, `mad.lo.u32`). Setting `GpuSimOptions::limbs_32bit = true` (default) switches `neo_sim::BitVec<W>` in `.gpu.hpp` from `uint64_t` limbs (used by host CPU `.sim.hpp`) to `uint32_t` limbs (`W` rounded up to 32-bit words). As shown in Section 4, 32-bit limbs compile faster (`15.72s` vs `19.91s` on `BoomCached`), use fewer local stack bytes (`5,984 B` vs `6,096 B`), and run faster (`55.74` vs `54.51 Mcyc/s`) than 64-bit limbs.

### 2.3 Zero-Toolkit NVPTX Compilation and CUDA Driver Runtime

Generated `.gpu.hpp` headers are freestanding C++20 for NVPTX: they require neither `<iostream>`/`<cstring>` nor CUDA Toolkit headers (`cuda_runtime.h` or `nvcc`). When `GpuSimOptions::emit_host_driver` is `true` (default), wrapping host code with `#define NEO_GPU_HOST_DRIVER` before `#include "<Top>.gpu.hpp"` exposes:
- **`CudaDriver`:** Dynamically loads `libcuda.so.1` via `dlopen`, queries GPU compute capability (`sm_arch()` / `ptx_feature()`), and invokes `clang-22` (overridable via `NEO_GPU_CLANG`, falling back through `clang-21`..`clang-18`, `clang`) with `--target=nvptx64-nvidia-cuda -O3 -S` to produce PTX at runtime or ahead of time (`compile_cpp_to_ptx`).
- **`CudaModule`, `FuncStats`, `DeviceBuffer`:** RAII wrappers over `CUmodule` (`load_ptx`, `get_function`, `try_get_function`), `CUfunction` (`cuFuncGetAttribute` for `num_regs`, `local_size_bytes`, `max_threads_per_block`), and device allocations.
- **`neo_gpu::<Top>GpuSimRunner`:** High-level host harness wrapping `init()`, `reset(...)`, and `step(...)` kernel launches over a `DeviceBuffer` of `WarpTile`s.

Note a key ABI rule: because `<Top>.sim.hpp` (CPU) uses 64-bit `BitVec` limbs and `<Top>.gpu.hpp` uses 32-bit `BitVec` limbs under the same `NEO_SIM_RUNTIME_DEFINED` include guard, **do not `#include` both `.sim.hpp` and `.gpu.hpp` in the same C++ translation unit**. Keep CPU reference drivers and GPU host drivers in separate `.cpp` translation units linked together.

### 2.4 Built-In Kernels and Custom Testbench Megakernels

Each `.gpu.hpp` emits built-in `extern "C" NEO_GPU_KERNEL` entry points guarded by `#ifndef NEO_GPU_NO_DEFAULT_KERNELS`:
- `neo_gpu_layout`: reports `sizeof(WarpTile)`, field counts, and instance sizing.
- `neo_gpu_init`, `neo_gpu_eval_comb`, `neo_gpu_async_reset_<clk>`, `neo_gpu_reset_<clk>`.
- **`neo_gpu_step_<clk>`:** Uses a unified `uint32_t io_mode` parameter dispatching `io_mode == 0` (no inputs/outputs), `1` (inputs only), `2` (outputs per cycle), and `3` (both inputs and outputs) around a single inlined `run_<clk>` loop. This prevents instantiating multiple copies of the full state-machine body in PTX.
- **`neo_gpu_batch_open_loop_<clk>_{soa,aos}_{small,drain,map,refill}`:** Launches 3 race-free phases for `OpenLoopVectorized` designs: (1) drain initial ring entries `0..L`, (2) map `idx = L..N` purely statelessly in parallel across all threads, and (3) refill final ring entries `N-L..N` into `WarpTile`.

Testbenches with off-chip memory models or custom MMIO peripherals (such as `BoomCached` and `BoomSoc`) `#define NEO_GPU_NO_DEFAULT_KERNELS` when compiling device code so clang compiles only the custom testbench kernel, cutting PTX compile time nearly in half (`<Top>GpuSimRunner` uses `try_get_function` for built-in step/reset kernels so custom-only modules load cleanly).

### 2.5 GPU Combinational Local-Memory Optimizations (`crates/neo-sim/src/emit.rs`)

Large designs like `BoomCached` declare hundreds of wide intermediate wires (`>64`-bit up to `1232`-bit). Zero-initializing all depth-0 `w_*` temporaries at the top of `step` / `eval_state_comb` extends their LLVM live ranges across the entire function, forcing `clang`/NVPTX to allocate gigabyte-per-second local stack frames (`6,432 B/thread` on `BoomCached`). Three GPU-gated passes in `emit.rs` (`self.is_gpu()`) eliminate redundant locals:

1. **`plan_gpu_wide_wire_aliases`:** Runs in both `emit_clustered_comb_nodes` and `emit_eval_state_comb_body`. Single-writer, wide (`>64`-bit), whole-wire copy assignments (`w_dst = src;`) whose `dst` has `first_access` at the assignment position are elided when `src` is a live local variable (`w_src`, depth-0 wire; or `c_src` when `as_locals`; or `base_overrides`/`PortInput` in clustered blocks), propagating `alias_src_sig` so externally live aliased sources stay in outer scope.
2. **Inner lifetime `{ ... }` blocks:** Both `emit_clustered_comb_nodes` and `emit_eval_state_comb_body` (when `as_locals`) emit `external_uses`, `PortOutput`, `c_*` cached wires, and externally referenced `alias_src_sig` roots outside `{ ... }`, closing temporary `w_*` lifetimes before `io(_o, _in)` or the next phase runs.
3. **`plan_gpu_deferred_depth0` + `emit_inline_gpu_whole_assign`:** Delays non-external depth-0 `w_*` declarations from the top of the block to just before their `first_access` position (using `find_open_pos` and an `on_depth0` hook in `transition_guard_stack`), and emits `Type w_foo = rhs;` in place when the first access is an unguarded non-self-reading whole-wire assignment.

All three optimizations are gated strictly on `self.is_gpu()`, leaving CPU `emit_sim` output unchanged.

### 2.6 Warp-Tiled External DRAM Pattern

In large SoC/CPU testbenches (`BoomCached`, `BoomSoc`), storing naive per-instance 128 KiB byte-strided AoS DRAM arrays consumes excessive VRAM and forces non-coalesced loads/stores. Placing read-only ELF `.text` instructions in a single shared device ROM buffer (`ro_text`) while storing writable memory in a coalesced warp-tiled layout (`uint64_t dram[WORDS][WARP]` indexed by `warp * WORDS * 32 + word * 32 + lane`) halves cache misses on lockstep fetches and slashes writable DRAM footprint (`37 KiB/inst` on `BoomCached`, `40 KiB/inst` on `BoomSoc`).

## 3. CLI and API Usage

Generate `.gpu.hpp` from Neo source using `neo-cli`:

```bash
neo build path/to/top.neo --top TopModule --format sim-gpu -o TopModule.gpu.hpp
```

Flags:
- `--format sim-gpu`: emit `<Top>.gpu.hpp` (defaults output extension to `.gpu.hpp`).
- `--sim-no-fuse`: emit un-fused reference GPU simulator without pipeline island collapsing.
- `--sim-trace`: rejected when combined with `--format sim-gpu` (waveform tracing is CPU-only).

Rust API (`crates/neo-sim`):
- `emit_gpu_sim(design: &IrDesign, options: &GpuSimOptions) -> Result<String, SimError>`
- `emit_gpu_sim_with_report(design: &IrDesign, options: &GpuSimOptions) -> Result<(String, GpuSimReport), SimError>`
- `GpuSimOptions`: `fuse_pipelines`, `class_name`, `warp_size`, `emit_host_driver`, `limbs_32bit`.

Minimal host compilation flow (single C++ host TU compiling embedded PTX at runtime via `clang-22` and `libcuda.so.1`, needing only `-ldl`):

```cpp
#define NEO_GPU_HOST_DRIVER
#include "TopModule.gpu.hpp"

int main() {
  neo_gpu::CudaDriver drv;
  std::string src = /* TopModule.gpu.hpp + optional custom __global__ kernel */;
  std::string ptx = drv.compile_cpp_to_ptx(src);
  neo_gpu::CudaModule mod;
  mod.load_ptx(&drv, ptx);
  neo_gpu::TopModuleGpuSimRunner runner(drv, mod, /*n_inst=*/4096);
  runner.init();
  runner.reset(/*d_in=*/0, /*d_out=*/0, /*cycles=*/10);
  runner.step(/*d_in=*/0, /*d_out=*/0, /*cycles=*/1000, /*io_mode=*/0);
  drv.sync();
}
```

## 4. Controlled Ablations (`RTX 5080`, `sm_120`)

Every ablation varies one axis at a time on `BoomCached` (`cache_branch_short`, 98,734 cycles, `N=10,752` instances = 336 warp tiles):

### 4.1 Unified `io_mode` Dispatch vs Separate Step Kernels

Unifying `neo_gpu_step_<clk>` into a single kernel parameterized by `io_mode`:

| Design | Separate Kernels (PTX Compile / Size) | Unified `io_mode` (PTX Compile / Size) | Speedup |
| :--- | :--- | :--- | :--- |
| `BoomCached` | `43.89s` / `5.7 MiB` | `15.77s` / `2.6 MiB` | `2.78x` compile / `2.19x` smaller |
| `BoomSoc` | `58.54s` / `7.0 MiB` | `21.39s` / `3.4 MiB` | `2.74x` compile / `2.06x` smaller |

### 4.2 Codegen, Layout, Loop Inlining, Register Cap, and Block Size (`BoomCached`, `N=10,752` lockstep)

| Configuration | Compile | PTX | Regs | Local Stack (B) | Blks/SM (`128`) | Wall Time | Throughput (`Mcyc/s`) |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| `aos_dram`, `limbs32`, `run_clk`, `mr=0`, `blk=128` | `16.13s` | `2.53 MiB` | `255` | `6,432` | `2` | `19.585s` | `54.20` |
| `warp_dram`, `limbs32`, `run_clk`, `mr=0`, `blk=128` | `15.72s` | `2.54 MiB` | `255` | `5,984` | `2` | `19.045s` | `55.74` |
| `warp_dram`, **`limbs64`**, `run_clk`, `mr=0`, `blk=128` | `19.91s` | `2.54 MiB` | `255` | `6,096` | `2` | `19.473s` | `54.51` |
| `warp_dram`, `limbs32`, **`step_loop`**, `mr=0`, `blk=128` | `9.28s` | `2.15 MiB` | `255` | `5,600` | `2` | `24.677s` | `43.02` |
| `warp_dram`, `limbs32`, `run_clk`, `mr=128`, `blk=128` | `16.00s` | `2.54 MiB` | `128` | `6,800` | `4` | `21.730s` | `48.85` |
| `warp_dram`, `limbs32`, `run_clk`, `mr=96`, `blk=128` | `16.00s` | `2.54 MiB` | `96` | `6,976` | `5` | `22.730s` | `46.70` |
| `warp_dram`, `limbs32`, `run_clk`, `mr=80`, `blk=128` | `16.00s` | `2.54 MiB` | `80` | `7,120` | `6` | `24.109s` | `44.03` |
| `warp_dram`, `limbs32`, `run_clk`, `mr=64`, `blk=128` | `16.00s` | `2.54 MiB` | `64` | `7,168` | `8` | `24.848s` | `42.72` |
| `warp_dram`, `limbs32`, `run_clk`, `mr=0`, `blk=32` | `16.05s` | `2.54 MiB` | `255` | `5,984` | `8` (at 32) | `19.081s` | `55.64` |
| `warp_dram`, `limbs32`, `run_clk`, `mr=0`, `blk=64` | `16.05s` | `2.54 MiB` | `255` | `5,984` | `4` (at 64) | `19.323s` | `54.94` |
| `warp_dram`, `limbs32`, `run_clk`, `mr=0`, `blk=256` | `16.05s` | `2.54 MiB` | `255` | `5,984` | `1` (at 256) | `20.437s` | `51.94` |
| **+ Deferred decls & alias elision** (`warp_dram`, `mr=0`, `blk=128`) | `16.16s` | `2.54 MiB` | `255` | **`5,888`** | `2` | **`19.112s`** | **`55.55`** |

Key takeaways from the ablations:
- **`warp_dram` vs `aos_dram`:** Shared read-only `.text` + warp-tiled DRAM reduces stack pressure (`6,432 -> 5,984 B`), improves speed (`54.20 -> 55.74 Mcyc/s`), and shrinks per-instance DRAM footprint (`128 KiB -> 37 KiB`).
- **32-bit limbs vs 64-bit limbs:** Native 32-bit limbs cut PTX compile time by 21% (`19.91s -> 15.72s`) and improve throughput (`54.51 -> 55.74 Mcyc/s`).
- **Inlined `run_clk` vs `step_loop`:** Keeping the cycle loop inside the device kernel (`run_clk`) outperforms a per-cycle device call (`step_clk`) by `+29.6%` (`55.74` vs `43.02 Mcyc/s`), because live registers avoid repeated prologue/epilogue loads.
- **Artificial register caps (`mr=128..64`) hurt monotonically:** Raising SM occupancy from 2 to 8 blocks at `mr=64` spikes `local_bytes` from `5,984 B` to `7,168 B` and drops throughput from `55.74` to `42.72 Mcyc/s` (`-23.4%`), proving `local_bytes` spill traffic rather than occupancy limits `BoomCached`.
- **Deferred depth-0 declarations + inner lifetime scopes + `eval_state_comb` alias elision:** Directly cuts `local_bytes` (`BoomCached` `warp_dram`: `5,984 -> 5,888 B`; `BoomCached` `aos` in `gpu_equiv`: `6,448 -> 6,256 B`; `BoomSoc` `warp_dram`: `6,520 -> 6,360 B`) while raising or matching throughput across large sweeps (`BoomCached opt_warp_dram` `N=10,752`: `54.34 -> 55.55 Mcyc/s`, `N=43,008`: `52.19 -> 53.16 Mcyc/s`; `BoomSoc cache_branch_short N=5,376`: `30.63 -> 32.04 Mcyc/s`).

## 5. Final Benchmark Results (RTX 5080 vs CPU vs Verilator)

Measured with `cargo run --release -p neo-sim --example bench_gpu` (`sm_120`, RTX 5080, `clang-22`). CPU runs were compiled with `clang++-22 -O3 -std=c++20`.

### 5.1 `OpenLoopVectorized` Time-Parallel Pipelines

| Benchmark | Batched Cycles `N` | CPU `neo-sim` | GPU Device-Resident | GPU Bandwidth | Dev Speedup | GPU End-to-End (H2D+D2H) | E2E Speedup |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| `DeepPipe16` | `1,048,576` | `539.99 Mcyc/s` | `30,713.10 Mcyc/s` | `491.4 GB/s` | `56.9x` | `1,017.72 Mcyc/s` | `1.9x` |
| `DeepPipe16` | `16,777,216` | `514.49 Mcyc/s` | `49,912.88 Mcyc/s` | `798.6 GB/s` | `97.0x` | `962.05 Mcyc/s` | `1.9x` |
| `WidePipe16` (256-bit) | `1,048,576` | `100.17 Mcyc/s` | `8,484.52 Mcyc/s` | `814.5 GB/s` | `84.7x` | `151.13 Mcyc/s` | `1.5x` |
| `WidePipe16` (256-bit) | `4,194,304` | `100.20 Mcyc/s` | `7,573.13 Mcyc/s` | `727.0 GB/s` | `75.6x` | `159.21 Mcyc/s` | `1.6x` |

### 5.2 Multi-Instance CPU (`examples/advanced/processor`, 2,000 cycles/instance)

GPU stats: `compile=0.17s`, `jit=0.00s`, `tile=16,384 B` (`0.50 KiB/inst`), `regs=56`, `local=40 B`, `max_blks_128=9`.

| Engine / Config | Instances `N` | Throughput (`Mcyc/s`) | GPU Kernel Time |
| :--- | :--- | :--- | :--- |
| CPU 1-thread `neo-sim` | `64` | `84.88` | - |
| CPU 16-thread `neo-sim` | `512` | `457.81` | - |
| CPU 24-thread `neo-sim` | `512` | `504.31` | - |
| GPU | `32` | `14.61` | `4.379 ms` |
| GPU | `256` | `115.55` | `4.431 ms` |
| GPU | `1,024` | `462.18` | `4.431 ms` |
| GPU | `4,096` | `1,841.96` | `4.447 ms` |
| GPU | `16,384` | `5,173.60` | `6.334 ms` |
| GPU | `65,536` | **`6,785.14`** | `19.318 ms` |

Peak GPU speedup on `processor`: `80.0x` vs 1-thread CPU, `13.5x` vs 24-thread CPU.

### 5.3 `BoomCached` (`cache_branch_short`: 98,734 cycles, 52,216 retired)

GPU stats: `compile=16.16s`, `jit=8.59s`, `ptx=2.54 MiB`, `tile=2,469,504 B` (`75.36 KiB/inst`), `regs=255`, `local=5,888 B`, `blks128=2`, `blks64=4`.

| Engine / Mode | Instances `N` | Throughput (`Mcyc/s`) | Elapsed Time | Speedup vs Verilator 1c | Speedup vs CPU 1c |
| :--- | :--- | :--- | :--- | :--- | :--- |
| Verilator 5.020 (1c) | `1` | `0.30` | `327.3 ms` | `1.0x` | `0.38x` |
| CPU `neo-sim` (1c) | `1` | `0.80` | `123.8 ms` | `2.7x` | `1.0x` |
| CPU `neo-sim` (16c) | `16` | `8.05` | - | `26.8x` | `10.1x` |
| CPU `neo-sim` (32c) | `32` | `8.22` (up to `11.99` in isolated ablate run) | - | `27.4x` | `10.3x` |
| GPU (lockstep) | `32` | `0.34` | `9.284s` | `1.1x` | `0.43x` |
| GPU (lockstep) | `256` | `2.25` | `11.228s` | `7.5x` | `2.8x` |
| GPU (lockstep) | `1,024` | `8.99` | `11.243s` | `30.0x` | `11.2x` |
| GPU (lockstep) | `2,688` | `23.49` | `11.296s` | `78.3x` | `29.4x` |
| GPU (divergent, 32-way) | `2,688` | `13.20` | `22.601s` | `44.0x` | `16.5x` |
| GPU (lockstep) | `5,376` | `42.20` | `12.579s` | `140.7x` | `52.8x` |
| GPU (lockstep) | **`10,752`** | **`55.55`** | `19.112s` | **`185.2x`** | **`69.4x`** |
| GPU (divergent, 32-way) | `10,752` | `26.94` | `44.324s` | `89.8x` | `33.7x` |
| GPU (lockstep) | `21,504` | `52.89` | `40.142s` | `176.3x` | `66.1x` |
| GPU (divergent, 32-way) | `21,504` | `24.10` | `99.114s` | `80.3x` | `30.1x` |
| GPU (lockstep) | `43,008` | `53.16` | `79.882s` | `177.2x` | `66.5x` |

### 5.4 `BoomSoc` (`cache_branch_short` + `soc_io_short`)

GPU stats: `compile=21.27s`, `jit=11.95s`, `ptx=3.34 MiB`, `tile=30,851,712 B` (`941.52 KiB/inst`), `regs=255`, `local=6,360 B`, `blks128=2`.

| Program | Engine / Mode | Instances `N` | Throughput (`Mcyc/s`) | Elapsed Time |
| :--- | :--- | :--- | :--- | :--- |
| `cache_branch_short` (`167,736` cyc) | CPU `neo-sim` (1c / 16c / 24c) | `1` / `16` / `24` | `0.68` / `6.47` / `8.64` | `246.4 ms` (1c) |
| `cache_branch_short` | GPU (lockstep) | `32` / `256` / `1,024` / `2,688` | `0.27` / `1.89` / `7.72` / `19.80` | `19.74s`..`22.77s` |
| `cache_branch_short` | GPU (lockstep / divergent) | `5,376` | `32.04` / `18.40` | `28.144s` / `49.005s` |
| `cache_branch_short` | GPU (lockstep) | **`8,192`** | **`36.68`** | `37.461s` |
| `soc_io_short` (`120,089` cyc, UART+WFI) | CPU `neo-sim` (1c / 16c / 24c) | `1` / `16` / `24` | `0.76` / `5.55` / `7.19` | `157.9 ms` (1c) |
| `soc_io_short` | GPU (lockstep) | `32` / `256` / `1,024` / `2,688` | `0.34` / `2.37` / `9.53` / `24.89` | `11.18s`..`12.97s` |
| `soc_io_short` | GPU (lockstep / divergent) | `5,376` | `43.61` / `41.62` | `14.804s` / `15.513s` |
| `soc_io_short` | GPU (lockstep) | **`8,192`** | **`48.85`** | `20.137s` |

## 6. Verification and Future Work

Differential CPU-vs-GPU equivalence is verified in [gpu_equiv.rs](../crates/neo-sim/tests/gpu_equiv.rs) across 12 test suites covering synchronous and asynchronous resets across divergent warp lanes, wide `BitVec` operations (`72..1024`-bit), unpacked arrays, combinational and synchronous memories up to `520`-bit width, race-free 3-phase open-loop SoA/AoS kernels, fused gated islands, multi-clock domains, per-lane GPU assertions, `examples/advanced/processor`, `BoomCached` (`64` lockstep + `64` divergent instances, `98,734` cycles), and `BoomSoc` (`cache_branch_short` + `soc_io_short`, `32` lockstep + `32` divergent instances including UART FIFO bytes and `wfi`). CLI integration is verified in [cli_tests.rs](../crates/neo-cli/tests/cli_tests.rs).

Potential next optimizations beyond the current implementation:
- **Shared-memory hot-state staging:** Staging the hottest warp-scalar fields inside CUDA `__shared__` memory on designs where tile working sets exceed L1 cache.
- **Persistent work-stealing queues:** Grouping instances with variable program lengths dynamically across warps to prevent tail-effect idling in heterogeneous verification swarms.
- **Multi-GPU sharding:** Partitioning independent swarm tiles or `OpenLoopVectorized` chunks across multiple CUDA contexts with `libcuda.so.1`.
