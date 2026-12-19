# Out-of-order processor

The project in `examples/advanced/processor` demonstrates a 32-bit core with a small custom instruction set. It dispatches one instruction per cycle, issues up to two ready instructions and retires in program order. The example focuses on dependencies, speculation and recovery. It has no exceptions, caches, interrupts or virtual memory.

> [!TIP]
> Looking for a full RISC-V core? Neo also includes a synthesizable **RV32IM out-of-order CPU** in `examples/advanced/riscv_cpu` that boots Doom—see the [RV32IM CPU & Doom guide](/guide/riscv-cpu) or [play it live in your browser](/doom).

## Running the example

Run these commands from the repository root with Neo and Icarus Verilog on your path.

```bash
neo test examples/advanced/processor --tb examples/advanced/processor/tb.sv
neo build examples/advanced/processor --format layout --out layout.json
```

The bench compares every retirement against a sequential model, including the PC, destination, result and redirect. A directed sequence exercises dependent instructions, repeated destinations, stores, loads and a taken branch. A deterministic generated program adds stalls and repeatedly reuses tags. The bench requires a dual issue, a younger issue ahead of an unfinished head and a redirect. A cycle limit catches deadlock.

### Compare native simulation with Icarus

Run `cargo test -p neo-cli --test cli_tests native_processor_matches_icarus_every_cycle` with Icarus and a C++20 compiler (`c++`) on your path. The test enables `NEO_CPU_TRACE` in `tb.sv`. The bench logs the instruction, fetch validity and observable outputs at each rising edge before state updates. The [native simulator](/guide/simulation-and-testing) replays those inputs through `tests/compare.cpp` after the same three reset edges.

The fast simulator fuses the three payload stages in the multiplier's `FlushPipe`. It still updates each validity bit on every edge so a redirect can cancel all in-flight products immediately. The replay also runs `step_batch` with the same inputs and checks every post-edge output against scalar stepping.

The comparison with Icarus checks the PC, fetch readiness, dual issue, out-of-order issue, commit and redirect every cycle. It also checks the retiring PC, destination and value whenever commit is high. A mismatch prints both rows and fails the test. The bench still checks each retirement against its sequential model.

For a size sweep, build the debug binary with `cargo build --bin neo` and run `python3 scripts/check-processor.py 4 6 8 16`. The script modifies a temporary copy of the project. It repeats the native comparison for each configuration, runs Verilator lint and Yosys synthesis, and reports build time, emitted bytes, generic cell counts and the longest combinational path in logic levels. Yosys measures the path with `ltp -noff` after flattened synthesis. Use the same tool versions when comparing changes. Estimating clock speed requires timing analysis for a specific target.

### Benchmark simulation speed

On Linux, install Icarus Verilog, Verilator, a C++20 compiler, Make, Python 3 and GNU time (`/usr/bin/time`). From the repository root, run

```bash
cargo build --release --locked --bin neo
python3 scripts/bench-processor.py --json target/processor-benchmark.json
```

The default sweep uses 4, 8, 16 and 32 reorder buffer slots. For a quick check, run `python3 scripts/bench-processor.py --trials 3 --replays 8 8`. Use `--cxx clang++` to change the compiler for every model.

The script builds separate executables for unfused Neo stepping, fused Neo stepping, fused Neo batch stepping and Verilator. Icarus generates a fresh trace for each depth. The bench saves the instruction before the rising edge and records all nine outputs after the edge. Every replay checks every output, including cycles with no retirement.

The table reports median **millions of simulated clock cycles per second** across nine trials. Each trial warms up with one trace, then times 64 replays. Each replay starts with fresh RAM and three reset edges. Timing includes input drive, simulation and output capture. Model construction, reset, trace parsing and verification happen outside the timer. Batch mode receives an entire recorded input trace at once. A testbench that computes the next input from the current output should use the scalar results.

Build time covers Neo code generation through linking each executable, with one build job. The memory columns show peak resident memory in MiB during the build and during replay. They include the compiler or replay harness overhead. The JSON file includes individual trial timings in nanoseconds per cycle.

#### Reference measurements

Measured on 1 P-core of an Intel Core i9-13900 (Linux WSL2, pinned with `taskset -c 2`), Verilator 5.020, `-O3 -std=c++20 -march=native -DNDEBUG`, median of 9 rotating-order trials × 64 replays per depth.

**GCC 13.3.0 (`c++`)**

| ROB | Mode | Mcycles/s | ns/cycle | vs Verilator | Build (s) | Build MiB | Run MiB |
| ---: | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 4 (770 cyc) | unfused | 54.494 | 18.4 | 6.45× | 0.77 | 165.4 | 3.5 |
| | fused | 54.425 | 18.4 | 6.44× | 0.72 | 165.3 | 3.5 |
| | batch | 53.624 | 18.6 | 6.35× | 0.69 | 165.3 | 3.5 |
| | verilator | 8.447 | 118.4 | 1.00× | 5.11 | 308.1 | 4.0 |
| 8 (721 cyc) | unfused | 49.924 | 20.0 | 8.75× | 0.74 | 165.5 | 3.5 |
| | fused | 47.293 | 21.1 | 8.29× | 0.74 | 165.2 | 3.5 |
| | batch | 45.515 | 22.0 | 7.98× | 0.70 | 165.4 | 3.5 |
| | verilator | 5.705 | 175.3 | 1.00× | 5.45 | 306.9 | 4.0 |
| 16 (693 cyc) | unfused | 44.298 | 22.6 | 14.13× | 0.71 | 164.9 | 3.3 |
| | fused | 44.496 | 22.5 | 14.20× | 0.70 | 164.9 | 3.3 |
| | batch | 44.072 | 22.7 | 14.06× | 0.70 | 165.1 | 3.3 |
| | verilator | 3.134 | 319.1 | 1.00× | 6.19 | 306.3 | 4.0 |
| 32 (693 cyc) | unfused | 43.843 | 22.8 | 29.72× | 0.72 | 164.8 | 3.3 |
| | fused | 42.276 | 23.7 | 28.66× | 0.72 | 164.8 | 3.3 |
| | batch | 43.363 | 23.1 | 29.39× | 0.70 | 164.8 | 3.3 |
| | verilator | 1.475 | 677.9 | 1.00× | 11.43 | 329.5 | 4.0 |

**Clang 22.1.8 (`clang++-22`)**

| ROB | Mode | Mcycles/s | ns/cycle | vs Verilator | Build (s) | Build MiB | Run MiB |
| ---: | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 4 (770 cyc) | unfused | 58.757 | 17.0 | 6.92× | 0.82 | 186.4 | 3.5 |
| | fused | 59.520 | 16.8 | 7.01× | 0.81 | 186.4 | 3.2 |
| | batch | 57.525 | 17.4 | 6.77× | 0.88 | 186.5 | 3.4 |
| | verilator | 8.491 | 117.8 | 1.00× | 4.68 | 213.8 | 4.0 |
| 8 (721 cyc) | unfused | 52.825 | 18.9 | 8.33× | 0.81 | 186.1 | 3.5 |
| | fused | 51.615 | 19.4 | 8.13× | 0.83 | 186.1 | 3.5 |
| | batch | 50.564 | 19.8 | 7.97× | 0.82 | 185.9 | 3.5 |
| | verilator | 6.345 | 157.6 | 1.00× | 4.80 | 214.6 | 4.0 |
| 16 (693 cyc) | unfused | 50.909 | 19.6 | 11.24× | 0.84 | 186.5 | 3.2 |
| | fused | 49.238 | 20.3 | 10.87× | 0.84 | 186.4 | 3.2 |
| | batch | 49.049 | 20.4 | 10.83× | 0.88 | 186.4 | 3.2 |
| | verilator | 4.530 | 220.7 | 1.00× | 5.06 | 214.4 | 4.0 |
| 32 (693 cyc) | unfused | 50.095 | 20.0 | 20.99× | 0.82 | 186.1 | 3.2 |
| | fused | 48.930 | 20.4 | 20.50× | 0.83 | 186.5 | 3.2 |
| | batch | 48.816 | 20.5 | 20.45× | 0.83 | 186.1 | 3.2 |
| | verilator | 2.387 | 418.9 | 1.00× | 7.16 | 213.2 | 4.0 |

On this core, `neo-sim` coalesces gated clock domains into coarse `if (en)` blocks, compresses the per-slot ROB wakeup and update loops into sparse `std::countr_zero` bit-scans, caches state-only combinational outputs, sinks idle combinational logic under pre-sequential guards, folds and batches clocked assertions, lowers `priorityEncode`/`selectOneHot`/decoded writes to O(1) operations, and unpacks eligible `Array` registers into native `std::array` storage while keeping 1-bit arrays as packed bitmasks. As a result, native throughput stays nearly flat (~42–53 Mcycles/s) and build times stay around 0.7–0.9 s from ROB 8 through ROB 32, scaling from **6.3×–7.0×** faster than Verilator at ROB 4 up to **20.4×–29.7×** faster at ROB 32 with **5.3×–16.3×** shorter build times.

## Reusable modules

Import these definitions from `blocks` in the processor project. Each module takes its clock last. The stateful blocks require `clk.hasReset`. Sizes and read-port counts must be positive.

| Module | Contract |
| --- | --- |
| `Arbiter(n, clk)` | Selects the lowest numbered request. Check `valid` before using `index`. An idle arbiter grants zero. |
| `RoundRobin(n, clk)` | Advances priority only when `accept` coincides with a nonzero grant. |
| `FreeList(n, clk)` | Allocates at most one slot per cycle. Released slots become available next cycle. Releasing an unused slot fails an assertion. |
| `FlushPipe(T, n, clk)` | Delays payload and validity by `n` stages. Flush clears every validity bit, including the incoming one. Use `result` when `ready` is high. |
| `Elastic(T, clk)` | Buffers one `Decoupled` item. Flush cancels both transfers and empties the slot. |
| `RegFile(T, n, readers, bypass, clk)` | Provides independent reads and one decoded write. Enable `bypass` to forward a simultaneous write to a matching read address. |

The core uses `Arbiter`, `FlushPipe` and `RegFile`. Run the companion benches to check the other blocks and the [RAM](/language-reference/hardware-modules#memory) in isolation.

```bash
neo test examples/advanced/processor/tests/blocks_test.neo --tb examples/advanced/processor/tests/blocks_tb.sv
neo test examples/advanced/processor/tests/ram_test.neo --tb examples/advanced/processor/tests/ram_tb.sv
```

## Data flow

1. Fetch supplies `insn` for the word address `pc`. A transfer occurs when `fetch_valid && fetch_ready`. The next predicted PC is the following word.
2. Dispatch allocates the tail of the reorder buffer. Each slot doubles as a reservation station. Register zero always reads zero. The rename table identifies the latest outstanding writer of each other register.
3. A source takes its value from a completed producer or the register file. A waiting consumer captures a retiring producer's value before that tag can be reused. A newer rename survives retirement of an older writer to the same destination.
4. Two arbiters select ready slots, preferring the lowest numbered slot. The multiplier uses a three-stage pipeline. The other lane executes integer operations, branches and memory operations. Loads and stores wait for the head. A store modifies memory at retirement.
5. Retirement updates the register file. A taken branch redirects fetch and invalidates younger slots, rename entries and in-flight products together.

Every slot checks its producer tags against the one-bit completion flags. Each lane then uses its one-hot grant to select two producer tags and saved operands. Only those two tags drive wide reads from the result array. This keeps operand reads at four per cycle across both lanes, independent of buffer depth. The tradeoff is a longer combinational path through arbitration and operand selection.

The default buffer has eight entries. File-level bindings in `src/config.neo` share widths and types. Define bindings in source order with `let` or `pub let`. The supported values are `UInt`, `Bool` and `LogicType`.

```neo
pub let XLen = 32;
pub let Word = Int(XLen);
pub let Depth = 8;
pub let Tag = Int(clog2(Depth));
```

A different source file can use `import config::{Word, Depth, Tag};`. The example assumes 32-bit words and at least three slots for its issue coverage checks.

## Instruction encoding

Bits 31 through 29 select the opcode, 28 through 24 name the destination, 23 through 19 and 18 through 14 select sources A and B, and 13 through 0 carry a signed immediate. Arithmetic wraps at 32 bits. Data memory has 16 words and uses the low four address bits.

| Opcode | Operation | Architectural effect |
| --- | --- | --- |
| 0 | ADD | Write A + B |
| 1 | ADDI | Write A + immediate |
| 2 | XOR | Write A xor B |
| 3 | MUL | Write low 32 bits of A × B |
| 4 | LOAD | Read word at A + immediate |
| 5 | STORE | Write B at A + immediate |
| 6 | BEQ | Jump to PC + immediate if A equals B |
| 7 | NOP | Advance the PC |

The core uses vector and array operations (`popCount`, `firstOne`, `priorityEncode`, `oneHot`, `selectOneHot`, `sdiv`, `srem`) documented in [Bits and Int](/guide/bits-and-int) and [Arrays & Tuples](/guide/arrays-and-tuples), and decodes a fixed 3-bit opcode field (for pattern matching with ignored bits, see [Masked cases](/guide/logic-values#masked-cases)).

## Memory and assertions in this core

- **`src/memory.neo`** wraps Neo's built-in `memory(clk, depth, sync_read, 0)` primitive in a reusable `Ram` module with byte write masks (`wmask`) and separate read/write port counts. See [Memory & External Modules](/language-reference/hardware-modules#memory).
- **`seq clk { assert(count <= Depth.toInt(clog2(Depth + 1)), "ROB overflow"); }`** checks ROB bounds on every rising edge outside reset. See [Clocked properties](/language-reference/verification#clocked-properties).
- Because `memory` and clocked properties require SystemVerilog (or `neo-sim`), FIRRTL and Dyno reject this project, while `--format ir` (v4) and `--format layout` preserve implementation metadata and packed bit offsets (see [Code Generation](/language-reference/code-generation)).
