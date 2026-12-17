# GPU Simulation Backend (`--format sim-gpu`)

**Status:** Implemented and differentially verified on NVIDIA RTX 5080 (`sm_120`, 84 SMs, 16 GiB VRAM).
**Date:** 2026-12-17

This document summarizes the architecture, optimization pipeline, CLI workflow, controlled ablations, and measured GPU vs CPU vs Verilator performance for GPU-accelerated Neo hardware simulation (`--format sim-gpu`).

## 1. Motivation and Execution Model

Cycle-accurate RTL simulation is fundamentally memory-latency and dependency bound on a single hardware instance. Executing one clock tick of a complex out-of-order CPU such as BOOM requires thousands of dependent combinational and sequential operations before advancing to the next cycle, so parallelizing within one instance across GPU threads hits launch, barrier, and warp-synchronization bottlenecks.

GPU acceleration in `neo-sim` therefore targets the two regimes where Neo designs expose abundant parallelism:

1. **Multi-Instance SIMT Swarm Simulation (`StandardLoop` / custom megakernels):** Running hundreds to tens of thousands of independent DUT instances in parallel, one instance per CUDA thread, organized into 32-lane warp tiles (`AoSoA-32`). Use cases include constrained-random verification with diverse seeds, software test suites across many ELF binaries or initial register states, fault injection, and design-space sweeps.
2. **Time-Parallel `OpenLoopVectorized` Batch Simulation:** For designs whose single clock domain has zero cross-cycle feedback outside structural feed-forward pipelines (`PipelineIsland`s), inputs at cycle `t` can be mapped in parallel across `N` GPU threads in three race-free kernel phases (`drain`, `map`, `refill`).

On single-instance latency (`N=32`, 1 warp), an RTX 5080 reaches `0.34 Mcyc/s` on `BoomCached` vs `0.78 Mcyc/s` on 1 CPU P-core (`0.38 Mcyc/s` on 1 P-core Verilator; `2.3x` slower than 1 P-core `neo-sim` CPU, because GPU clock speed and per-thread `local_bytes` spill latency dominate at low warp occupancy). Once enough instances populate the 84 SMs (`N=10,752` on `BoomCached`, `N=8,192` on `BoomSoc`, `N=65,536` on `processor`), aggregate GPU throughput compared against 8 P-core Verilator 5.020 and 8 P-core `neo-sim` CPU (`clang++-22`) reaches:
- **`examples/advanced/cordic` (`Cordic16`, exhaustive `2^31`-angle sweep, `N=65,536` x `32,768`):** `141,376.17 Mcyc/s` end-to-end over PCIe (`15.19 ms`, `832.6x` over 8 P-core Verilator, `57.0x` over 8 P-core CPU, `336.6x` over 1 P-core CPU; verified to `1.76e-5` max error and bit-for-bit against Verilator).
- **`DeepPipe16` (`OpenLoopVectorized`, `N=16,777,216`):** `50,012.42 Mcyc/s` device-resident (`800.2 GB/s`, `313.1x` over 8 P-core Verilator, `15.6x` over 8 P-core CPU, `99.1x` over 1 P-core CPU) and `900.12 Mcyc/s` end-to-end over PCIe (`5.6x` over 8 P-core Verilator).
- **`WidePipe16` (256-bit, `OpenLoopVectorized`, `N=1,048,576`):** `7,661.17 Mcyc/s` device-resident (`735.5 GB/s`, `53.9x` over 8 P-core Verilator, `19.3x` over 8 P-core CPU, `89.8x` over 1 P-core CPU) and `134.18 Mcyc/s` end-to-end (`0.9x` vs 8 P-core Verilator; at `N=4,194,304`, `8,682.65 Mcyc/s` dev / `157.40 Mcyc/s` e2e = `72.3x` / `1.3x` vs 8 P-core Verilator).
- **`examples/advanced/processor` (`N=65,536`):** `6,673.95 Mcyc/s` (`180.9x` over 8 P-core Verilator, `12.2x` over 8 P-core CPU, `78.9x` over 1 P-core CPU).
- **`BoomCached` (`N=10,752`, lockstep):** `55.89 Mcyc/s` (`27.4x` over 8 P-core Verilator, `13.6x` over 8 P-core `neo-sim` CPU, `71.7x` over 1 P-core CPU). Under 32-way warp divergence (distinct instruction/latency per lane), throughput is `27.16 Mcyc/s` (`N=10,752`, `13.3x` over 8 P-core Verilator, `6.6x` over 8 P-core CPU).
- **`BoomSoc` (`N=8,192`, lockstep):** `36.68 Mcyc/s` on `cache_branch_short` (`23.4x` over 8 P-core Verilator, `8.9x` over 8 P-core CPU, `53.9x` over 1 P-core CPU) and `49.78 Mcyc/s` on `soc_io_short` (`26.8x` over 8 P-core Verilator, `13.2x` over 8 P-core CPU, `61.5x` over 1 P-core CPU; divergent `N=5,376` sustains `45.42 Mcyc/s`, 94.3% of lockstep).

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

Each `.gpu.hpp` emits built-in `extern "C" NEO_GPU_KERNEL` entry points wrapped in `#if defined(__NVPTX__) || defined(__CUDACC__)` (so host translation units defining `NEO_GPU_HOST_DRIVER` skip compiling device kernels to x86-64) and guarded by `#ifndef NEO_GPU_NO_DEFAULT_KERNELS`:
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

Measured with `cargo run --release -p neo-sim --example bench_gpu` (`sm_120`, RTX 5080, `clang-22`). Both `neo-sim` CPU and Verilator 5.020 runs were compiled with `clang++-22 -O3 -std=c++20 -march=native -DNDEBUG` and measured on 1 core and across 8 parallel single-threaded instances on the 8 P-cores of an Intel Core i9-13900 (excluding E-cores).

### 5.1 `OpenLoopVectorized` Time-Parallel Pipelines

`examples/advanced/cordic` (`Cordic16`, 16-stage Q2.30 circular CORDIC `sin`/`cos`) sweeps all `2^31` (`2,147,483,648`) fixed-point angles in `[-pi/2, pi/2)` across `N` independent angle streams (`32,768` angles/stream) and reduces per-stream checksums on-device (verified to `1.760e-5` max error and bit-for-bit against Verilator). GPU stats: `compile=0.248s`, `jit=0.095s`, `regs=18`, `local=0`, `max_blks_128=12`.

| Engine / Config | Workload / Streams `N` | Throughput (`Mcyc/s`) | GPU E2E Time |
| :--- | :--- | :--- | :--- |
| Verilator 5.020 (1 P-core) | Single batch (`1,048,576`) | `28.55` | - |
| CPU 1 P-core `neo-sim` | Single batch (`1,048,576`) | `420.07` (`14.7x`) | - |
| Verilator 5.020 (8 P-cores) | `N=256` (`8.39M`) | `169.80` | - |
| CPU 8 P-cores `neo-sim` | `N=1,024` (`33.55M`) | `2,480.14` (`14.6x`) | - |
| GPU (end-to-end) | `N=256` (`8.39M`) | `1,904.64` | `4.404 ms` |
| GPU (end-to-end) | `N=4,096` (`134.22M`) | `30,557.19` | `4.392 ms` |
| GPU (end-to-end) | `N=16,384` (`536.87M`) | `101,078.85` | `5.311 ms` |
| GPU (end-to-end) | `N=65,536` (`2,147.48M`, all `2^31` angles) | **`141,376.17`** (`832.6x` vs V8c, `57.0x` vs CPU8c) | `15.190 ms` |

For synthetic device-resident SoA streaming baselines, CPU and Verilator 8 P-core baselines split the stream across 8 overlapped chunks (16 warmup cycles for `DeepPipe16` and `WidePipe16`).

| Benchmark | Batched Cycles `N` | Verilator (1c / 8 P-cores) | CPU `neo-sim` (1c / 8 P-cores) | GPU Device-Resident | GPU Bandwidth | Dev vs V8c / CPU8c | GPU End-to-End (H2D+D2H) | E2E vs V8c |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| `DeepPipe16` | `1,048,576` | `29.46` / `186.02 Mcyc/s` | `534.55` / `1,735.76 Mcyc/s` | `28,306.23 Mcyc/s` | `452.9 GB/s` | `152.2x` / `16.3x` | `963.00 Mcyc/s` | `5.2x` |
| `DeepPipe16` | `16,777,216` | `24.56` / `159.73 Mcyc/s` | `504.54` / `3,212.47 Mcyc/s` | `50,012.42 Mcyc/s` | `800.2 GB/s` | `313.1x` / `15.6x` | `900.12 Mcyc/s` | `5.6x` |
| `WidePipe16` (256-bit) | `1,048,576` | `23.21` / `142.23 Mcyc/s` | `85.31` / `396.25 Mcyc/s` | `7,661.17 Mcyc/s` | `735.5 GB/s` | `53.9x` / `19.3x` | `134.18 Mcyc/s` | `0.9x` |
| `WidePipe16` (256-bit) | `4,194,304` | `19.78` / `120.03 Mcyc/s` | `93.55` / `552.46 Mcyc/s` | `8,682.65 Mcyc/s` | `833.5 GB/s` | `72.3x` / `15.7x` | `157.40 Mcyc/s` | `1.3x` |

### 5.2 Multi-Instance CPU (`examples/advanced/processor`, 2,000 cycles/instance)

GPU stats: `compile=0.17s`, `jit=0.00s`, `tile=16,384 B` (`0.50 KiB/inst`), `regs=56`, `local=40 B`, `max_blks_128=9`.

| Engine / Config | Instances `N` | Throughput (`Mcyc/s`) | GPU Kernel Time |
| :--- | :--- | :--- | :--- |
| Verilator 5.020 (1-thread) | `64` | `7.08` | - |
| Verilator 5.020 (8 P-cores) | `512` | `36.90` | - |
| CPU 1-thread `neo-sim` | `64` | `84.60` | - |
| CPU 8 P-cores `neo-sim` | `512` | `544.95` | - |
| GPU | `32` | `14.71` | `4.352 ms` |
| GPU | `256` | `116.42` | `4.398 ms` |
| GPU | `1,024` | `463.00` | `4.423 ms` |
| GPU | `4,096` | `1,855.32` | `4.415 ms` |
| GPU | `16,384` | `5,173.33` | `6.334 ms` |
| GPU | `65,536` | **`6,673.95`** | `19.639 ms` |

Peak GPU speedup on `processor`: `180.9x` vs 8 P-core Verilator, `12.2x` vs 8 P-core `neo-sim` CPU (`78.9x` vs 1 P-core `neo-sim` CPU).

### 5.3 `BoomCached` (`cache_branch_short`: 98,734 cycles, 52,216 retired)

GPU stats: `compile=17.17s`, `jit=0.01s` (driver-cached; cold `8.59s`), `ptx=2.54 MiB`, `tile=2,469,504 B` (`75.36 KiB/inst`), `regs=255`, `local=5,888 B`, `blks128=2`, `blks64=4`.

| Engine / Mode | Instances `N` | Throughput (`Mcyc/s`) | Elapsed Time | vs Verilator (8 P-cores) | vs CPU `neo-sim` (8 P-cores) |
| :--- | :--- | :--- | :--- | :--- | :--- |
| Verilator 5.020 (1c) | `1` | `0.38` | `261.8 ms` | `0.2x` | `0.09x` |
| Verilator 5.020 (8 P-cores) | `16` | `2.04` | - | `1.0x` | `0.50x` |
| CPU `neo-sim` (1c) | `1` | `0.78` | `127.2 ms` | `0.4x` | `0.19x` |
| CPU `neo-sim` (8 P-cores) | `16` | `4.10` | - | `2.0x` | `1.0x` |
| GPU (lockstep) | `32` | `0.34` | `9.252s` | `0.2x` | `0.08x` |
| GPU (lockstep) | `256` | `2.26` | `11.204s` | `1.1x` | `0.55x` |
| GPU (lockstep) | `1,024` | `9.00` | `11.231s` | `4.4x` | `2.2x` |
| GPU (lockstep) | `2,688` | `23.46` | `11.313s` | `11.5x` | `5.7x` |
| GPU (divergent, 32-way) | `2,688` | `12.95` | `23.034s` | `6.3x` | `3.2x` |
| GPU (lockstep) | `5,376` | `43.95` | `12.076s` | `21.5x` | `10.7x` |
| GPU (lockstep) | **`10,752`** | **`55.89`** | `18.994s` | **`27.4x`** | **`13.6x`** |
| GPU (divergent, 32-way) | `10,752` | `27.16` | `43.970s` | `13.3x` | `6.6x` |
| GPU (lockstep) | `21,504` | `52.81` | `40.206s` | `25.9x` | `12.9x` |
| GPU (divergent, 32-way) | `21,504` | `24.17` | `98.827s` | `11.8x` | `5.9x` |
| GPU (lockstep) | `43,008` | `53.06` | `80.036s` | `26.0x` | `12.9x` |

### 5.4 `BoomSoc` (`cache_branch_short` + `soc_io_short`)

GPU stats: `compile=21.77s`, `jit=0.01s` (driver-cached; cold `11.95s`), `ptx=3.34 MiB`, `tile=30,851,712 B` (`941.52 KiB/inst`), `regs=255`, `local=6,360 B`, `blks128=2`.

| Program | Engine / Mode | Instances `N` | Throughput (`Mcyc/s`) | Elapsed Time |
| :--- | :--- | :--- | :--- | :--- |
| `cache_branch_short` (`167,736` cyc) | Verilator 5.020 (1c / 8 P-cores) | `1` / `16` | `0.31` / `1.57` | `535.7 ms` (1c) |
| `cache_branch_short` | CPU `neo-sim` (1c / 8 P-cores) | `1` / `16` | `0.68` / `4.11` | `248.1 ms` (1c) |
| `cache_branch_short` | GPU (lockstep) | `32` / `256` / `1,024` / `2,688` | `0.27` / `1.89` / `7.56` / `19.98` | `19.70s`..`22.72s` |
| `cache_branch_short` | GPU (lockstep / divergent) | `5,376` | `33.70` / `18.64` | `26.760s` / `48.365s` |
| `cache_branch_short` | GPU (lockstep) | **`8,192`** | **`36.68`** | `37.465s` (`23.4x` vs V8c, `8.9x` vs CPU8c) |
| `soc_io_short` (`120,089` cyc, UART+WFI) | Verilator 5.020 (1c / 8 P-cores) | `1` / `16` | `0.34` / `1.86` | `352.6 ms` (1c) |
| `soc_io_short` | CPU `neo-sim` (1c / 8 P-cores) | `1` / `16` | `0.81` / `3.78` | `148.1 ms` (1c) |
| `soc_io_short` | GPU (lockstep) | `32` / `256` / `1,024` / `2,688` | `0.34` / `2.37` / `9.52` / `24.84` | `11.21s`..`12.99s` |
| `soc_io_short` | GPU (lockstep / divergent) | `5,376` | `48.14` / `45.42` | `13.411s` / `14.213s` |
| `soc_io_short` | GPU (lockstep) | **`8,192`** | **`49.78`** | `19.762s` (`26.8x` vs V8c, `13.2x` vs CPU8c) |

### 5.5 End-to-End Build Times (`-j 1`)

Median of 3 single-job (`-j 1`) runs per stage using `neo build --format sim-gpu`, `clang-22 --target=nvptx64-nvidia-cuda -march=sm_120 +ptx87 -O3 -S`, `clang++-22 -O3 -std=c++20 -march=native -DNDEBUG` on the `NEO_GPU_HOST_DRIVER` host harness, and `cuModuleLoadDataEx` (`CUDA_CACHE_DISABLE=1` for cold PTX-to-SASS JIT, second uncached-env load for warm driver cache):

| Design | `neo` emit | Clang PTX | Host driver | GPU AOT | Cold JIT | GPU cold total | Warm JIT | PTX size | CPU `-j 1` | Verilator `-j 1` |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| `Cordic16` | `0.029s` | `0.297s` | `0.855s` | `1.18s` | `0.130s` | **`1.31s`** | `0.001s` | `55.0 KiB` | `0.41s` | `3.96s` |
| `processor` (`8 ROB`) | `0.057s` | `0.217s` | `0.777s` | `1.05s` | `0.180s` | **`1.23s`** | `0.001s` | `82.0 KiB` | `0.85s` | `5.00s` |
| `processor` (`32 ROB`) | `0.068s` | `0.259s` | `0.796s` | `1.13s` | `0.251s` | **`1.38s`** | `0.001s` | `129.0 KiB` | `0.86s` | `10.01s` |
| `DeepPipe16` | `0.025s` | `0.171s` | `0.831s` | `1.02s` | `0.126s` | **`1.15s`** | `0.001s` | `45.0 KiB` | `0.24s` | `4.45s` |
| `BoomSoc` | `1.502s` | `22.170s` | `3.179s` | `26.85s` | `12.374s` | **`39.28s`** | `0.013s` | `3.35 MiB` | `14.97s` | `21.46s` |

## 6. Verification and Future Work

Differential CPU-vs-GPU equivalence is verified in [gpu_equiv.rs](../crates/neo-sim/tests/gpu_equiv.rs) across 12 test suites covering synchronous and asynchronous resets across divergent warp lanes, wide `BitVec` operations (`72..1024`-bit), unpacked arrays, combinational and synchronous memories up to `520`-bit width, race-free 3-phase open-loop SoA/AoS kernels, fused gated islands, multi-clock domains, per-lane GPU assertions, `examples/advanced/processor`, `BoomCached` (`64` lockstep + `64` divergent instances, `98,734` cycles), and `BoomSoc` (`cache_branch_short` + `soc_io_short`, `32` lockstep + `32` divergent instances including UART FIFO bytes and `wfi`). CLI integration is verified in [cli_tests.rs](../crates/neo-cli/tests/cli_tests.rs).

Potential next optimizations beyond the current implementation:
- **Shared-memory hot-state staging:** Staging the hottest warp-scalar fields inside CUDA `__shared__` memory on designs where tile working sets exceed L1 cache.
- **Persistent work-stealing queues:** Grouping instances with variable program lengths dynamically across warps to prevent tail-effect idling in heterogeneous verification swarms.
- **Multi-GPU sharding:** Partitioning independent swarm tiles or `OpenLoopVectorized` chunks across multiple CUDA contexts with `libcuda.so.1`.
