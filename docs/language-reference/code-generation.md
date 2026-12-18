# Code Generation

When validation passes with no errors, `neo build` specializes your parameterized design and emits the chosen output format. See [`neo build`](/guide/installation#neo-build) for command-line options.

## Specialization & Lowering

1. **Entry points**: Neo builds all `@top` modules in the entry file (or the single module named by `--top`). `@top` modules can only take `Timing` and `Clock` parameters.
2. **Parameter specialization**: Each submodule instantiation is evaluated with concrete arguments. Instantiations with the same arguments share one generated module; different arguments produce separate modules, named deterministically.
3. **Bit-vector flattening (LSB-first)**: Composite types are lowered into packed bit vectors with deterministic layouts:
   - `Struct`, `Tuple`, and `Array` pack **LSB-first** (the first field, `.0`, or `[0]` starts at bit `0`).
   - `Union` and `Option(T)` pack as **`[data (MSB), tag (LSB)]`**.
   - Interface ports flatten into `<interface>_<field>` ports with matching directions.
4. **Clock, derived-clock, and reset ports (`--clock-mode`)**: Each clock a module uses (in a `seq` block, `Reg(...)`, `memory(...)`, `external(...)` or a submodule that uses it) becomes a clock input port: `clk` for a `clk: Clock` parameter and `t_clk` for the clock of a `t: Timing` parameter. Parameters whose clocks a `where` clause makes equal share one port, named after the first. Clock ports come first, in parameter order. Purely combinational modules get no clock port.
   - Under `--clock-mode enable` (default), derived clocks (`divide`, `gate`) run on the root clock with enable signals, and specialized submodules taking gated/divided clocks receive an extra `<clock port>_en` input; RTL submodules exporting `output c_out: Clock = ...` use `<c_out>_en` passthrough ports (while `@top` and `external(...)` modules export physical `HwType::Clock` ports).
   - Under `--clock-mode clock`, derived clocks materialize as `Clock` wires driven by `neo_clock_gate(clk, en, gclk)` instances (`en | rst` when using a synchronous reset). Native simulation (`neo sim` / `--format sim` / `--format sim-gpu` / `--format rust-test` / `--format cpp-test`) and `--format firrtl` / `--format dyno` require `--clock-mode enable`.
5. **Reset ports and reset logic**: A clock with a reset gets a reset input port next to its clock port (`clk_rst`, active high; `@top` may declare `clk_rst_n`, active low, inverted at the port). Modules are specialized per reset kind of each clock. Reset registers go in their own `always_ff` with `if (rst)` (synchronous) or `posedge rst` in the sensitivity list (asynchronous); unreset registers on the same clock get a separate block. See [Registers & Resets](/language-reference/registers-and-resets#code-generation).
6. **Zero-width signals**: `Bits(0)`, `Int(0)`, and other zero-width values are left out of the generated hardware.

## Backend support

| Feature | SystemVerilog | FIRRTL and Dyno | `neo-sim` (`sim`, `sim-gpu`) & `rust-test` / `cpp-test` |
| --- | --- | --- | --- |
| Fixed projections, decoded register writes and vector or array operations | Supported | Lowered through shared IR | Supported (with O(1) / bit-scan lowering) |
| Masked `case` | Disjoint comparisons | Disjoint comparisons | Disjoint comparisons |
| Derived clocks (`clk.divide(...)`, `clk.gate(...)`, clock outputs) | Enable-mode (`--clock-mode enable`, default) or clock-mode (`neo_clock_gate` via `--clock-mode clock`) | Enable-mode only | Enable-mode only (coalesced + fused) |
| CDC primitives (`Synchronize`, `GraySync`, `HandshakeSync`, `AsyncFifo`, `UnsafeCross`) | Supported (`always_ff` / RTL modules) | Supported (pure RTL lowering) | Supported (multi-clock stepping) |
| `memory` (single-clock or dual-clock) | Supported | Rejected | Supported (single/dual-clock, sync/async + gated enable) |
| `external` modules | Supported | Rejected | Rejected (requires SystemVerilog) |
| `assert`, `assume` and `cover` | Omitted when `SYNTHESIS` is defined | Rejected | `assert` enforced; `assume`/`cover` ignored |

Files containing [memory or external modules](/language-reference/hardware-modules) or [clocked properties](/language-reference/verification#clocked-properties) can still be inspected with `--format ir` and `--format layout`. ROHD stubs describe the top-level ports. They rely on a separately compiled SystemVerilog design.

## Output Formats

### SystemVerilog (`--format sv`, default)

Emits clean, readable, synthesizable SystemVerilog (`.sv`):

- Preserves hierarchy and allocates unique, legal identifiers for modules, ports and local signals. Use the layout output to look up generated names.
- Uses `assign`, `always_comb`, and `always_ff @(posedge <clk>)`.
- Uses `$signed(...)` for signed comparisons and `>>>`.

### FIRRTL (`--format firrtl`)

Emits FIRRTL (`.fir`) ready for CIRCT (`firtool`):

- Assignments to parts of a signal (struct fields, array elements, bit slices) are combined into whole-signal connections, since FIRRTL requires them.
- Clocks become FIRRTL `Clock`s, `seq` blocks become registers, and `comb` blocks become `when`/`else` logic.

### Dyno-IR (`--format dyno`)

Emits textual [Dyno-IR](https://github.com/dyno-ir/dyno) (`.dyno`) targeting Dyno's `core`, `op`, and `hw` dialects. Dyno-IR is bundled in prebuilt `neo` releases and enabled in source builds with `--features dyno` (requiring the `third_party/dyno` submodule and Clang 22+ with `libc++`):

- Emits modules in topological order (`MODULE_DEF`, `INPUT_REGISTER_DEF`, `OUTPUT_REGISTER_DEF`, `REGISTER_DEF`, `TRIGGER_DEF`, `INSTANCE`).
- Lowers continuous assigns and `comb` blocks to `COMB_PROCESS_DEF` with `STORE`, `IF`, and `SWITCH`/`CASE`, and lowers `seq` blocks (with sync or async resets) to `SEQ_PROCESS_DEF` with `STORE_DEFER`.
- Preserves structured control flow, bit-slice `LOAD`/`STORE` offsets, and exact operand width invariants expected by Dyno's `CheckPass` and synthesis pipeline (`dyno-opt`).

### Native C++20 Simulator (`--format sim`)

Emits a self-contained C++20 simulator header (`.sim.hpp`) with zero external dependencies:

- Exploits compile-time clock domains to emit per-clock stepping methods (`step_<clk>()`, `step_<clk>_reset()`, `step_<clk>_checked()`) with reset checks hoisted out of the steady-state hot path.
- [Fuses verified pipelines](/guide/simulation-and-testing#which-pipelines-can-fuse) of two or more stages using `SingleCycle` offsets or inferred `Dynamic` register dependencies. The generated kernels preserve latency with output ring buffers and support both batch APIs.
- Models synchronous and asynchronous RAM and checks clocked assertions. Fused batches still process each memory access and assertion in edge order. External modules need a SystemVerilog model.
- Supports `--sim-no-fuse` (cycle-accurate unfused reference mode) and `--sim-trace` (adds `.neowave` / `.vcd` waveform writers and state snapshots).
- Supports `--sim-threads <N>` (default `1`, only supported with `--format sim` and incompatible with `--sim-trace`) to emit `neo_sim::WorkerPool` multicore parallelism (`<Class>Swarm`, time-parallel `OpenLoopVectorized` batching, independent multi-clock domain execution, and RepCut 1-barrier/cycle partitioning; compile generated C++20 headers with `-pthread`).

### GPU Simulator (`--format sim-gpu`)

Emits a freestanding C++20 GPU simulator header (`.gpu.hpp`) compilable to NVIDIA PTX via Clang (`clang++ --target=nvptx64-nvidia-cuda`) or `nvcc`:

- Organizes device state into warp-coalesced `AoSoA-32` tiles (`WarpScalar`, `WarpWide`, `WarpWideSlot`, `WarpArr`, `WarpMem`, and `<Class>WarpPipeRing_<id>` pipeline rings) backed by native 32-bit `BitVec<W>` limbs (`limbs_32bit: true` default) and a thin per-lane handle (`_tile`, `_lane`, `_asserted`).
- Emits built-in device kernels (`neo_gpu_layout`, `neo_gpu_init`, `neo_gpu_eval_comb`, `neo_gpu_async_reset_<clk>`, `neo_gpu_reset_<clk>`, unified `io_mode` `neo_gpu_step_<clk>`, and race-free 3-phase `neo_gpu_batch_open_loop_<clk>_{soa,aos}_{small,drain,map,refill}`) behind `#ifndef NEO_GPU_NO_DEFAULT_KERNELS` so custom testbench megakernels can omit unused kernels.
- Captures per-lane clocked assertions in device flags and propagates host-side reporting via `assert_count`.
- When included with `#define NEO_GPU_HOST_DRIVER`, provides zero-toolkit host wrappers dynamically loading `libcuda.so.1` (`neo_gpu::CudaDriver`, `neo_gpu::CudaModule`, `neo_gpu::DeviceBuffer`, `neo_gpu::FuncStats`, and `neo_gpu::<Top>GpuSimRunner`).
- Supports `--sim-no-fuse` and rejects `--sim-trace`. Do not `#include` both `.sim.hpp` (64-bit `BitVec` limbs) and `.gpu.hpp` (32-bit `BitVec` limbs) in the same C++ translation unit, as both share the `NEO_SIM_RUNTIME_DEFINED` guard with incompatible limb widths.

### Typed Rust Test Bindings (`--format rust-test`)

Emits a self-contained Rust module (`.sim.rs`) compatible with the `neo-test` crate:

- Generates Rust `enum`, `struct`, tagged `enum` (for Neo `union`s), `HwOption<T>` (for `Option(T)`), and `WideBits<W>` / `WideInt<W>` types with bit-exact LSB-first packing/unpacking.
- Embeds a dual `FastSim` + `TraceSim` C++20 C-ABI wrapper supporting zero-overhead fast execution on passing tests and automatic panic-triggered `.neowave` / `.vcd` replay on test failure.

### Typed C++20 Test Header (`--format cpp-test`)

Emits a self-contained C++20 testbench header (`.test.hpp`) with zero external dependencies:

- Maps `enum`, `struct`, tagged `union`, `Option(T)` (`std::optional<T>`), `Tuple` (`std::tuple`), `Array` (`std::array`), and wide `>128`-bit vectors (`neo_test::WideBits<W>` / `WideInt<W>`) with exact LSB-first bit packing and `operator==` / `operator<<` support.
- Instantiates `FastSim` and `TraceSim` directly in C++20 behind `<Top>Dut` and `<Top>DutBuilder`, supporting `--cpp-namespace <ns>`, `std::uncaught_exceptions()` and `mark_failed()` waveform replay, and `neo_test::AssertionError` (or abort under `-fno-exceptions`).

See [Simulation, Waveforms & Typed Testing](/guide/simulation-and-testing#type-safe-c20-unit-testing-format-cpp-test) for full usage examples.

### Hardware IR (`--format ir`)

Writes the fully specialized hardware as JSON (`.neo.ir.json`). Check the top-level `schema_version` before consuming this file. Version 4 records two additions to each module.

- `implementation` identifies ordinary `Rtl`, an `External` definition or a `Memory` description with a clock, depth, word width, port counts, read mode, optional initial word and, on a gated clock, the enable signal.
- `properties` records the check kind, predicate and clock signal IDs, optional reset, message and source location. The field is omitted when the module has no properties.

### Signal layout (`--format layout`)

Use the layout file to interpret packed waveform values or connect a testbench. It lists nonzero-width signals in each specialized module, including internal signals.

```bash
neo build examples/advanced/processor --format layout --out layout.json
```

The JSON array includes this entry for the default eight-slot processor.

```json
{
  "module": "Top",
  "signal": "pipe_result",
  "fields": [
    { "path": "pipe_result.tag", "lo": 0, "width": 3 },
    { "path": "pipe_result.value", "lo": 3, "width": 32 }
  ]
}
```

`module` and `signal` use generated identifiers. Each `path` uses the IR signal name followed by field names, tuple positions or array indices. Bit offsets start at zero at the least significant end. The inclusive high bit is `lo + width - 1`, so the product occupies bits 34 through 3. A union's `.tag` and variant payloads appear separately. Alternative payloads overlap, so inspect the tag before interpreting one.

### ROHD Stubs (`--format rohd-stub`)

For teams using [Intel's ROHD](https://intel.github.io/rohd-website/) for simulation or system integration, `--format rohd-stub` generates a Dart wrapper class (`.rohd.dart`) for every `@top` module:

- Declares each input and output with its exact bit width.
- Documents the bit layout of each port in comments.
- Generates helper classes for packing struct-typed ports and defining enum variant constants.

Each class is a ROHD `ExternalSystemVerilogModule`, so use it together with the SystemVerilog from `--format sv`.
