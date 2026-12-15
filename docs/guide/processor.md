# Out-of-order processor

The project in `examples/advanced/processor` demonstrates a 32-bit core with a small custom instruction set. It dispatches one instruction per cycle, issues up to two ready instructions and retires in program order. The example focuses on dependencies, speculation and recovery. It has no exceptions, caches, interrupts or virtual memory.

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

Measured on an Intel Core i9-13900 (Linux WSL2, pinned to one core with `taskset -c 2`), Verilator 5.020, `-O3 -std=c++20 -march=native -DNDEBUG`, median of 9 rotating-order trials × 64 replays per depth.

**GCC 13.3.0 (`c++`)**

| ROB | Mode | Mcycles/s | ns/cycle | vs Verilator | Build (s) | Build MiB | Run MiB |
| ---: | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 4 (770 cyc) | unfused | 61.224 | 16.3 | 12.32× | 0.70 | 165.4 | 3.3 |
| | fused | 60.629 | 16.5 | 12.20× | 0.72 | 165.3 | 3.5 |
| | batch | 60.781 | 16.5 | 12.23× | 0.72 | 165.3 | 3.5 |
| | verilator | 4.971 | 201.2 | 1.00× | 5.30 | 306.2 | 4.0 |
| 8 (721 cyc) | unfused | 53.708 | 18.6 | 16.69× | 0.70 | 165.2 | 3.5 |
| | fused | 53.243 | 18.8 | 16.54× | 0.71 | 165.3 | 3.5 |
| | batch | 52.502 | 19.0 | 16.31× | 0.70 | 165.0 | 3.5 |
| | verilator | 3.218 | 310.7 | 1.00× | 5.67 | 308.2 | 4.0 |
| 16 (693 cyc) | unfused | 41.109 | 24.3 | 31.61× | 0.79 | 165.0 | 3.3 |
| | fused | 40.717 | 24.6 | 31.31× | 0.76 | 164.8 | 3.3 |
| | batch | 40.987 | 24.4 | 31.52× | 0.70 | 164.7 | 3.3 |
| | verilator | 1.301 | 768.9 | 1.00× | 10.32 | 306.2 | 4.0 |
| 32 (693 cyc) | unfused | 52.109 | 19.2 | 52.24× | 0.82 | 164.7 | 3.3 |
| | fused | 51.156 | 19.5 | 51.28× | 0.73 | 164.8 | 3.3 |
| | batch | 51.445 | 19.4 | 51.57× | 0.75 | 164.6 | 3.3 |
| | verilator | 0.998 | 1002.5 | 1.00× | 13.91 | 307.8 | 4.2 |

**Clang 22.1.8 (`clang++-22`)**

| ROB | Mode | Mcycles/s | ns/cycle | vs Verilator | Build (s) | Build MiB | Run MiB |
| ---: | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 4 (770 cyc) | unfused | 57.244 | 17.5 | 9.71× | 0.84 | 187.3 | 3.5 |
| | fused | 55.649 | 18.0 | 9.44× | 0.82 | 187.8 | 3.5 |
| | batch | 56.871 | 17.6 | 9.65× | 0.80 | 187.5 | 3.5 |
| | verilator | 5.895 | 169.6 | 1.00× | 4.43 | 213.1 | 4.0 |
| 8 (721 cyc) | unfused | 49.669 | 20.1 | 14.08× | 0.87 | 187.9 | 3.5 |
| | fused | 49.978 | 20.0 | 14.16× | 0.91 | 187.6 | 3.5 |
| | batch | 49.558 | 20.2 | 14.05× | 0.85 | 187.7 | 3.4 |
| | verilator | 3.528 | 283.4 | 1.00× | 4.73 | 213.5 | 4.0 |
| 16 (693 cyc) | unfused | 48.254 | 20.7 | 23.51× | 0.81 | 187.7 | 3.2 |
| | fused | 45.668 | 21.9 | 22.25× | 0.79 | 188.0 | 3.2 |
| | batch | 47.420 | 21.1 | 23.10× | 0.81 | 188.2 | 3.2 |
| | verilator | 2.053 | 487.1 | 1.00× | 7.45 | 214.8 | 4.0 |
| 32 (693 cyc) | unfused | 47.647 | 21.0 | 46.33× | 0.82 | 187.5 | 3.2 |
| | fused | 47.448 | 21.1 | 46.14× | 0.81 | 187.8 | 3.4 |
| | batch | 48.749 | 20.5 | 47.40× | 0.82 | 188.0 | 3.4 |
| | verilator | 1.028 | 972.3 | 1.00× | 9.61 | 213.7 | 4.3 |

On this core, `neo-sim` compresses the per-slot ROB wakeup and update loops into sparse `std::countr_zero` bit-scans, caches state-only combinational outputs, guards idle issue/dispatch paths, lowers `priorityEncode`/`selectOneHot`/decoded writes to O(1) operations, and unpacks eligible `Array` registers into native `std::array` storage while keeping 1-bit arrays as packed bitmasks. As a result, native throughput stays nearly flat (~41–54 Mcycles/s) and build times stay around 0.7–0.9 s from ROB 8 through ROB 32, scaling from **9.4×–12.3×** faster than Verilator at ROB 4 up to **46.1×–52.2×** faster at ROB 32 with **5.2×–19.2×** shorter build times.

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

## Operations

Use [fixed indices and explicit decoded ports](/guide/arrays-and-tuples#decoded-register-writes) to distinguish elaboration from hardware selection. The following operations are expressions and leave their inputs unchanged.

| Expression | Hardware semantics |
| --- | --- |
| `x.popCount()` | Population count as `Int(clog2(w + 1))` |
| `x.firstOne()` | Isolate the lowest set bit, or return zero |
| `x.priorityEncode()` | Lowest set index as `Option(Bits(clog2(w)))`, or `.Invalid` on zero |
| `i.oneHot(n)` | Decode a `clog2(n)`-bit index, zero for an unused code |
| `x.selectBit(i)`, `x.selectSlice(i, n)` | Select from low bit `i`, padding past the high end with zeros. Index width is `clog2(w)` |
| `x.truncate(n)` | Keep the low `n` bits, preserving Bits or Int |
| `a.wideAdd(b)`, `a.fullMul(b)` | Unsigned equal-width integer operations returning `w + 1` or `2 * w` bits |
| `a.sdiv(b)`, `a.srem(b)` | Signed division toward zero and signed remainder at the original width. Guard runtime zero divisors |
| `xs.selectOneHot(mask)` | Bitwise OR of the selected elements, zero for an empty mask. Multiple bits do not imply priority |
| `xs.zip(ys)` | Pair corresponding elements of equal-length arrays in tuples |
| `xs.mapIndexed(f)` | Apply a logic function to each index and element. The first argument is `Bits(clog2(len))` |
| `xs.reduce(f)` | Combine adjacent pairs in a balanced tree. Requires a nonempty array |
| `xs.fold(init, f)` | Apply `f(accumulator, element)` from element zero upward. An empty array returns `init` |

All three higher-order operations use binary logic functions with an output and no captured writes. Use a reduction for associative operators. A fold creates a dependency chain. See the [array reference](/language-reference/logic-types/collections#indexed-mapping-reduction-and-folding) for function signatures and empty-array behavior.

## Masked instruction decode

The core uses an exact three-bit opcode. For instruction formats with ignored fields, [masked cases](/guide/logic-values#masked-cases) can decode a wider pattern. Inside a `case` pattern, `?` ignores a bit. Patterns must have the scrutinee width and fit in 128 bits. Every pattern in a masked case must be constant and disjoint, including ordinary exact values. End with a wildcard. Hardware values remain two-state.

```neo
assign kind = case opcode {
  "0??1" => 1#2,
  "1?0?" => 2#2,
  _ => 0#2,
};
```

## Memory and external modules

`src/memory.neo` declares a typed RAM with an entire module body of `memory(clk, depth, sync_read, 0);`. Omit the last argument for uninitialized storage. The optional constant initializes every word once. Reset does not clear memory.

The five ports use `Dynamic(clk)` and arrays of Bits. Each read port has a `clog2(depth)`-bit address in `raddr` and a byte-aligned word in `rdata`. Each write port has `waddr`, `wdata` and one `wmask` bit per byte, low bit first. Enabled bytes write on the rising edge. The highest numbered port wins a collision on the same byte. Synchronous reads return the pre-write value at the edge. Asynchronous reads follow the current word. Invalid addresses read zero and ignore writes.

For a complete [external module and testbench](/language-reference/hardware-modules#external-modules), see the module reference. For fixed-layout vendor IP, declare a child module with an ordinary port list and the sole statement `external();`. Pass clock arguments such as `external(clk);` to request physical clock ports. Only timing and clock parameters are supported. Supply the corresponding SystemVerilog module when compiling the design. Use another `--tb` argument to include its simulation model.

## Clocked checks and backend support

```neo
seq clk {
  assert(count <= 8#4, "ROB overflow");
  assume(valid, "input protocol");
  cover(full, "buffer filled");
}
```

These statements sample a one-bit condition at the rising edge under their surrounding guards and are disabled during reset. A failed assertion stops simulation with a source location. Assumptions and coverage use the simulator's SystemVerilog support. Define `SYNTHESIS` to omit these checks.

Memory, external modules and clocked properties require SystemVerilog for hardware output. FIRRTL and Dyno report an error for these features. Concrete IR version 4 retains the implementation and properties. The [layout format](/language-reference/code-generation#signal-layout-format-layout) reports packed leaf offsets from the least significant bit, including overlapping union payloads.
