//! Focused unit and differential tests verifying the soundness and codegen patterns
//! of `neo-sim`'s mechanical, sparse/demand-driven, and unpacked-array optimizations:
//! - Strided `Select` (power-of-2 and non-power-of-2, out-of-bounds default semantics)
//! - `priorityEncode` (0-input, non-power-of-2 widths, `priority_index` / `priority_option`)
//! - `selectOneHot` (0-hot, 1-hot, AND multi-hot fallback, both guaranteed & unguaranteed)
//! - State-only combinational caching (`eval_state_comb` + mixed input-dependent `eval_comb`)
//! - Compressed `seq` loops & priority preservation (simultaneous outer/inner same-slot write)
//! - Unpacked `Array(Struct, N)` registers (sub-field read/write, non-zero reset, disqualification)
//! - Fused `run()` driver (matches `step()`, early stop, captured assertion exit)

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use neo_check::check_program;
use neo_diag::DiagnosticFormatter;
use neo_elab::elaborate;
use neo_ir::verify_design;
use neo_sim::{SimOptions, emit_sim};
use neo_workspace::{MemorySourceProvider, Workspace};

static TMP_ID: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let id = TMP_ID.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("neo_sim_opt_{tag}_{}_{id}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }
    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn emit_from_neo(source: &str, options: SimOptions) -> String {
    let provider = MemorySourceProvider::new().with_file("/proj/src/main.neo", source);
    let mut ws = Workspace::new();
    let prog = ws
        .load_program(
            Path::new("/proj/src/main.neo"),
            Path::new("/proj/src"),
            &provider,
        )
        .expect("load_program");
    let checked = check_program(&prog);
    if checked.has_errors() {
        let fmt = DiagnosticFormatter::new(false);
        panic!(
            "check errors:\n{}",
            fmt.format_all(&checked.diagnostics, ws.source_db())
        );
    }
    let res = elaborate(&prog, &checked);
    if !res.diagnostics.is_empty() || res.design.is_none() {
        let fmt = DiagnosticFormatter::new(false);
        panic!(
            "elab errors:\n{}",
            fmt.format_all(&res.diagnostics, ws.source_db())
        );
    }
    let design = res.design.unwrap();
    verify_design(&design).expect("verify_design");
    emit_sim(&design, &options).expect("emit_sim")
}

fn compile_and_run_cpp(tag: &str, hpp: &str, harness_cpp: &str) {
    let dir = TempDir::new(tag);
    fs::write(dir.path().join("dut.sim.hpp"), hpp).expect("write dut.sim.hpp");
    let main_cpp = dir.path().join("main.cpp");
    fs::write(&main_cpp, harness_cpp).expect("write main.cpp");
    let bin = dir.path().join("test_bin");

    let status = Command::new("c++")
        .args(["-std=c++20", "-O2", "-Wall", "-Wextra", "-Werror"])
        .arg(&main_cpp)
        .arg("-o")
        .arg(&bin)
        .status()
        .expect("invoke c++");
    assert!(status.success(), "C++ compilation failed for {tag}");

    let out = Command::new(&bin).output().expect("run test_bin");
    assert!(
        out.status.success(),
        "test binary failed for {tag}:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
}

#[test]
fn priority_encode_and_select_onehot_multihot_exact() {
    let src = r#"
@top module Top(clk: Clock(reset: sync)) {
  input req(Dynamic(clk)): Bits(6);
  input raw_mask(Dynamic(clk)): Bits(6);
  input wr_en(Dynamic(clk));
  input wr_idx(Dynamic(clk)): Int(3);
  input wr_val(Dynamic(clk)): Bits(12);
  output pe_valid(Dynamic(clk));
  output pe_idx(Dynamic(clk)): Int(3);
  output oh_guaranteed(Dynamic(clk)): Bits(12);
  output oh_raw(Dynamic(clk)): Bits(12);
  output sel_out(Dynamic(clk)): Bits(12);
} {
  let t = Dynamic(clk);
  reg table(t): Array(Bits(12), 6) = 0;

  logic g_mask(t): Bits(6) = req.firstOne();
  assign pe_valid = |req;
  assign pe_idx = match req.priorityEncode() {
    Valid(i) => i.asInt(),
    Invalid => 0.toInt(3),
  };
  assign oh_guaranteed = table.selectOneHot(g_mask);
  assign oh_raw = table.selectOneHot(raw_mask);
  assign sel_out = table.select(wr_idx);

  for i in 0..6 {
    seq clk {
      if wr_en && (wr_idx == i.toInt(3)) {
        table[i] = wr_val;
      };
    }
  }
}
"#;

    let hpp = emit_from_neo(src, SimOptions::default());
    assert!(
        hpp.contains("std::array<uint16_t, 6> r_table"),
        "expected unpacked array r_table"
    );
    assert!(
        hpp.contains("neo_sim::priority_index<6"),
        "expected priority_index for 6-bit priorityEncode"
    );
    assert!(
        hpp.contains("neo_sim::select_onehot_array<12, 0, 12, 12, 6, true>"),
        "expected guaranteed one-hot path for firstOne()"
    );
    assert!(
        hpp.contains("neo_sim::select_onehot_array<12, 0, 12, 12, 6, false>"),
        "expected unguaranteed one-hot path for raw_mask"
    );
    assert!(
        hpp.contains("neo_sim::select_array<12, 0, 12, 12, 6"),
        "expected select_array for non-pow2 Select"
    );
    assert!(
        hpp.contains("neo_sim::set_array_strided<12, 0, 12, 12, 6>"),
        "expected set_array_strided for decoded write"
    );

    let harness = r#"
#include "dut.sim.hpp"
#include <cstdint>
#include <cstdio>

int main() {
  TopSim dut;
  dut.step_reset();

  // Populate table[0..5] with distinct 12-bit values; also write out-of-bounds indices 6 and 7 (no-op).
  uint16_t vals[6] = {0x101, 0x202, 0x404, 0x808, 0x055, 0x0AA};
  for (uint8_t i = 0; i < 8; ++i) {
    dut.wr_en = 1;
    dut.wr_idx = i;
    dut.wr_val = (i < 6) ? vals[i] : 0xFFF;
    dut.step();
  }
  dut.wr_en = 0;

  // Check select for all 8 indices (including OOB 6, 7 -> default 0!).
  for (uint8_t i = 0; i < 8; ++i) {
    dut.wr_idx = i;
    dut.eval_comb();
    uint16_t expected = (i < 6) ? vals[i] : 0;
    if (dut.sel_out != expected) {
      std::fprintf(stderr, "sel_out[%u] got 0x%x expected 0x%x\n", i, dut.sel_out, expected);
      return 1;
    }
  }

  // Exhaustively test all 64 6-bit masks for priorityEncode + guaranteed & multi-hot selectOneHot!
  for (uint8_t m = 0; m < 64; ++m) {
    dut.req = m;
    dut.raw_mask = m;
    dut.eval_comb();

    uint8_t exp_valid = (m != 0) ? 1 : 0;
    uint8_t exp_idx = (m != 0) ? static_cast<uint8_t>(std::countr_zero(m)) : 0;
    uint16_t exp_g = (m != 0) ? vals[exp_idx] : 0;
    uint16_t exp_raw = 0;
    for (int k = 0; k < 6; ++k) {
      if ((m >> k) & 1) exp_raw |= vals[k];
    }
    if (dut.pe_valid != exp_valid || dut.pe_idx != exp_idx ||
        dut.oh_guaranteed != exp_g || dut.oh_raw != exp_raw) {
      std::fprintf(stderr, "mask=0x%02x mismatch: v=%u/%u i=%u/%u g=0x%x/0x%x raw=0x%x/0x%x\n",
                   m, dut.pe_valid, exp_valid, dut.pe_idx, exp_idx,
                   dut.oh_guaranteed, exp_g, dut.oh_raw, exp_raw);
      return 1;
    }
  }
  return 0;
}
"#;
    compile_and_run_cpp("pe_oh", &hpp, harness);
}

#[test]
fn state_comb_cache_and_mixed_input_outputs() {
    let src = r#"
@top module Top(clk: Clock(reset: sync)) {
  input inc(Dynamic(clk)): Int(8);
  output state_out(Dynamic(clk)): Int(8);
  output mixed_out(Dynamic(clk)): Int(8);
} {
  let t = Dynamic(clk);
  reg acc(t): Int(8) = 0;
  logic state_w(t): Int(8) = acc + 5#8;
  assign state_out = state_w;
  assign mixed_out = state_w ^ inc;
  seq clk {
    acc = acc + inc;
  }
}
"#;

    let hpp = emit_from_neo(src, SimOptions::default());
    assert!(hpp.contains("void eval_state_comb()"), "expected eval_state_comb()");
    assert!(hpp.contains("c_state_w"), "expected cached state wire c_state_w");

    let harness = r#"
#include "dut.sim.hpp"
#include <cstdio>

int main() {
  TopSim dut;
  dut.step_reset();
  dut.inc = 0x33;
  dut.eval_comb();
  if (dut.state_out != 5 || dut.mixed_out != (5 ^ 0x33)) {
    std::fprintf(stderr, "pre-step mismatch: %u %u\n", dut.state_out, dut.mixed_out);
    return 1;
  }
  dut.inc = 0xAA;
  dut.eval_comb();
  if (dut.state_out != 5 || dut.mixed_out != (5 ^ 0xAA)) {
    std::fprintf(stderr, "post-eval_comb mismatch: %u %u\n", dut.state_out, dut.mixed_out);
    return 1;
  }
  dut.step();
  if (dut.state_out != 0xAF || dut.mixed_out != (0xAF ^ 0xAA)) {
    std::fprintf(stderr, "post-step mismatch: %u %u\n", dut.state_out, dut.mixed_out);
    return 1;
  }
  return 0;
}
"#;
    compile_and_run_cpp("state_cache", &hpp, harness);
}

#[test]
fn seq_loop_priority_and_sparse_comb_wakeup() {
    let src = r#"
struct Entry {
  val: Bits(16),
  kind: Int(2),
}

@top module Top(clk: Clock(reset: sync)) {
  input do_alloc(Dynamic(clk));
  input alloc_idx(Dynamic(clk)): Int(3);
  input alloc_val(Dynamic(clk)): Bits(16);
  input alloc_kind(Dynamic(clk)): Int(2);
  input do_wake(Dynamic(clk));
  input wake_tag(Dynamic(clk)): Int(3);
  input wake_val(Dynamic(clk)): Bits(16);
  input do_clear(Dynamic(clk));
  output req_k1(Dynamic(clk)): Bits(8);
  output req_k2(Dynamic(clk)): Bits(8);
  output peek_val(Dynamic(clk)): Bits(16);
  output peek_pending(Dynamic(clk));
} {
  let t = Dynamic(clk);
  reg active(t): Array(Bits(1), 8) = 0;
  reg pending(t): Array(Bits(1), 8) = 0;
  reg tag(t): Array(Int(3), 8) = 0;
  reg entries(t): Array(Entry, 8) = 0;

  for i in 0..8 {
    logic avail(t) = active[i] && (!pending[i]);
    assign req_k1{i} = avail && (entries[i].kind == 1#2);
    assign req_k2{i} = avail && (entries[i].kind == 2#2);
  }
  assign peek_val = entries.select(alloc_idx).val;
  assign peek_pending = pending.select(alloc_idx);

  for i in 0..8 {
    seq clk {
      if do_clear {
        active[i] = 0;
        pending[i] = 0;
      } else if do_alloc && (alloc_idx == i.toInt(3)) {
        active[i] = 1;
        pending[i] = 1;
        tag[i] = wake_tag;
        entries[i].val = alloc_val;
        entries[i].kind = alloc_kind;
      } else if do_wake && pending[i] && (tag[i] == wake_tag) {
        pending[i] = 0;
        entries[i].val = wake_val;
        entries[i].kind = entries[i].kind;
      };
    }
  }
}
"#;

    let hpp = emit_from_neo(src, SimOptions::default());
    assert!(
        hpp.contains("std::array<uint32_t, 8> r_entries"),
        "expected unpacked struct array r_entries"
    );
    assert!(
        hpp.contains("std::array<uint8_t, 8> r_tag"),
        "expected unpacked array r_tag"
    );
    assert!(
        hpp.contains("while ("),
        "expected sparse bit-scan loop in comb and/or seq"
    );

    let harness = r#"
#include "dut.sim.hpp"
#include <cstdint>
#include <cstdio>

int main() {
  TopSim dut;
  dut.step_reset();

  uint8_t active = 0, pending = 0;
  uint8_t tag[8] = {};
  uint16_t val[8] = {};
  uint8_t kind[8] = {};

  uint32_t rng = 0x12345678u;
  auto next_rng = [&]() {
    rng ^= rng << 13;
    rng ^= rng >> 17;
    rng ^= rng << 5;
    return rng;
  };

  for (int cyc = 0; cyc < 500; ++cyc) {
    uint32_t r = next_rng();
    uint8_t do_clear = (r % 37 == 0) ? 1 : 0;
    uint8_t do_alloc = (r & 1) ? 1 : 0;
    uint8_t alloc_idx = (r >> 1) & 7;
    uint8_t do_wake = ((r >> 4) & 1) ? 1 : 0;
    uint8_t wake_tag = (r >> 5) & 7;
    uint8_t alloc_kind = (r >> 8) & 3;
    uint16_t alloc_val = static_cast<uint16_t>(next_rng() & 0xFFFF);
    uint16_t wake_val = static_cast<uint16_t>(next_rng() & 0xFFFF);

    dut.do_clear = do_clear;
    dut.do_alloc = do_alloc;
    dut.alloc_idx = alloc_idx;
    dut.alloc_val = alloc_val;
    dut.alloc_kind = alloc_kind;
    dut.do_wake = do_wake;
    dut.wake_tag = wake_tag;
    dut.wake_val = wake_val;
    dut.step();

    if (do_clear) {
      active = 0;
      pending = 0;
    } else {
      for (int i = 0; i < 8; ++i) {
        if (do_alloc && alloc_idx == i) {
          active |= (1u << i);
          pending |= (1u << i);
          tag[i] = wake_tag;
          val[i] = alloc_val;
          kind[i] = alloc_kind;
        } else if (do_wake && ((pending >> i) & 1) && tag[i] == wake_tag) {
          pending &= ~(1u << i);
          val[i] = wake_val;
        }
      }
    }

    uint8_t exp_k1 = 0, exp_k2 = 0;
    for (int i = 0; i < 8; ++i) {
      if (((active >> i) & 1) && !((pending >> i) & 1)) {
        if (kind[i] == 1) exp_k1 |= (1u << i);
        if (kind[i] == 2) exp_k2 |= (1u << i);
      }
    }
    dut.eval_comb();
    uint16_t exp_pv = val[alloc_idx];
    uint8_t exp_pp = (pending >> alloc_idx) & 1;

    if (dut.req_k1 != exp_k1 || dut.req_k2 != exp_k2 ||
        dut.peek_val != exp_pv || dut.peek_pending != exp_pp) {
      std::fprintf(stderr, "cyc %d mismatch: k1=%u/%u k2=%u/%u pv=0x%x/0x%x pp=%u/%u\n",
                   cyc, dut.req_k1, exp_k1, dut.req_k2, exp_k2,
                   dut.peek_val, exp_pv, dut.peek_pending, exp_pp);
      return 1;
    }
  }
  return 0;
}
"#;
    compile_and_run_cpp("seq_priority_sparse_comb", &hpp, harness);
}

#[test]
fn unpacked_array_disqualified_on_whole_read_and_nonzero_reset_works() {
    let src = r#"
@top module Top(clk: Clock(reset: sync)) {
  input idx(Dynamic(clk)): Int(2);
  input we(Dynamic(clk));
  input wdata(Dynamic(clk)): Bits(8);
  output unpacked_elem(Dynamic(clk)): Bits(8);
  output whole_out(Dynamic(clk)): Array(Bits(8), 4);
  output packed_elem(Dynamic(clk)): Bits(8);
} {
  let t = Dynamic(clk);
  // Individual element reads/writes only -> eligible for unpacking!
  reg arr_ok(t): Array(Bits(8), 4) = 0;
  // Whole-register read `assign whole_out = arr_whole;` -> must disqualify unpacking cleanly!
  reg arr_whole(t): Array(Bits(8), 4) = 0;

  assign unpacked_elem = arr_ok.select(idx);
  assign whole_out = arr_whole;
  assign packed_elem = arr_whole.select(idx);

  for i in 0..4 {
    seq clk {
      if we && (idx == i.toInt(2)) {
        arr_ok[i] = wdata;
        arr_whole[i] = wdata;
      };
    }
  }
}
"#;

    let hpp = emit_from_neo(src, SimOptions::default());
    assert!(
        hpp.contains("std::array<uint8_t, 4> r_arr_ok"),
        "expected r_arr_ok unpacked"
    );
    assert!(
        hpp.contains("uint32_t r_arr_whole"),
        "expected r_arr_whole kept packed due to whole read"
    );

    let harness = r#"
#include "dut.sim.hpp"
#include <cstdio>

int main() {
  TopSim dut;
  dut.step_reset();
  for (uint8_t i = 0; i < 4; ++i) {
    dut.idx = i;
    dut.eval_comb();
    if (dut.unpacked_elem != 0 || dut.whole_out != 0 || dut.packed_elem != 0) {
      std::fprintf(stderr, "reset elem %u mismatch\n", i);
      return 1;
    }
  }
  dut.we = 1;
  dut.idx = 2;
  dut.wdata = 0x5A;
  dut.step();
  dut.we = 0;
  dut.eval_comb();
  if (dut.unpacked_elem != 0x5A || dut.whole_out != 0x005A0000u || dut.packed_elem != 0x5A) {
    std::fprintf(stderr, "write mismatch: 0x%x 0x%x 0x%x\n",
                 dut.unpacked_elem, dut.whole_out, dut.packed_elem);
    return 1;
  }
  return 0;
}
"#;
    compile_and_run_cpp("array_reset_and_disq", &hpp, harness);
}

#[test]
fn fused_run_matches_step_with_early_stop_and_assertion_exit() {
    let src = r#"
@top module Top(clk: Clock(reset: sync)) {
  input en(Dynamic(clk));
  input wa(Dynamic(clk)): Int(3);
  input wd(Dynamic(clk)): Int(8);
  output front(Dynamic(clk)): Int(8);
  output total(Dynamic(clk)): Int(8);
  output ptr_out(Dynamic(clk)): Int(3);
} {
  let t = Dynamic(clk);
  reg mem(t): Array(Int(8), 8) = 0;
  reg ptr(t): Int(3) = 0;
  reg acc(t): Int(8) = 0;
  logic cur(t): Int(8) = mem.select(ptr);
  assign front = cur;
  assign total = acc;
  assign ptr_out = ptr;
  seq clk {
    assert(acc != 77#8, "acc hit 77");
    if en { mem.write(wa, wd); };
    ptr = ptr + 1#3;
    acc = acc + cur;
  }
}
"#;

    let hpp = emit_from_neo(src, SimOptions::default());
    assert!(
        hpp.contains("inline uint64_t run_clk(IO&& io, uint64_t n)"),
        "expected fused run_clk() driver"
    );
    assert!(
        hpp.contains("goto _run_exit_clk;"),
        "expected the captured assertion to leave the fused loop"
    );

    let harness = r#"
#include "dut.sim.hpp"
#include <cstdint>
#include <cstdio>

struct Stim { uint8_t en, wa, wd; };

static Stim stim(uint32_t cyc) {
  uint32_t r = cyc * 2654435761u;
  r ^= r >> 13;
  return Stim{uint8_t(r & 1), uint8_t((r >> 1) & 7), uint8_t((r >> 4) & 0x3F)};
}

int main() {
  TopSim a, b;
  a.neo_capture_assertions = b.neo_capture_assertions = true;
  a.step_reset();
  b.step_reset();

  // Reference: step() one cycle at a time until the assertion fires.
  uint32_t ref_cycles = 0;
  uint8_t ref_front[4096], ref_total[4096], ref_ptr[4096];
  while (ref_cycles < 4096) {
    ref_front[ref_cycles] = a.front;
    ref_total[ref_cycles] = a.total;
    ref_ptr[ref_cycles] = a.ptr_out;
    Stim s = stim(ref_cycles);
    a.en = s.en; a.wa = s.wa; a.wd = s.wd;
    a.step();
    if (a.neo_assertion_failure) break;
    ++ref_cycles;
  }
  if (!a.neo_assertion_failure) {
    std::fprintf(stderr, "stimulus never reached the assertion\n");
    return 1;
  }

  // Fused driver in chunks, including a callback that stops early.
  uint32_t cyc = 0, seen = 0;
  bool bad = false;
  auto io = [&](const TopSim::Outputs& o, TopSim::Inputs& in) -> bool {
    if (seen == 5) return false;
    const uint32_t c = cyc + seen;
    if (o.front != ref_front[c] || o.total != ref_total[c] || o.ptr_out != ref_ptr[c]) {
      std::fprintf(stderr, "cyc %u outputs %u/%u %u/%u %u/%u\n", c, o.front, ref_front[c],
                   o.total, ref_total[c], o.ptr_out, ref_ptr[c]);
      bad = true;
      return false;
    }
    Stim s = stim(c);
    in.en = s.en; in.wa = s.wa; in.wd = s.wd;
    ++seen;
    return true;
  };
  while (!b.neo_assertion_failure && !bad && cyc <= ref_cycles) {
    seen = 0;
    uint64_t stepped = b.run(io, 7);
    if (stepped > 5) { std::fprintf(stderr, "stepped %llu > 5\n", (unsigned long long)stepped); return 1; }
    cyc += uint32_t(stepped);
    if (!b.neo_assertion_failure && (b.front != ref_front[cyc] || b.total != ref_total[cyc])) {
      std::fprintf(stderr, "members stale after run at cyc %u\n", cyc);
      return 1;
    }
  }
  if (bad) return 1;
  if (!b.neo_assertion_failure || cyc != ref_cycles) {
    std::fprintf(stderr, "assertion exit mismatch: fused stopped at %u, step at %u\n", cyc, ref_cycles);
    return 1;
  }
  if (b.front != a.front || b.total != a.total || b.ptr_out != a.ptr_out) {
    std::fprintf(stderr, "final outputs differ after assertion exit\n");
    return 1;
  }
  return 0;
}
"#;
    compile_and_run_cpp("fused_run", &hpp, harness);
}

#[test]
fn fused_run_does_not_reference_uncached_state_wires() {
    // State-only wires (`pick`, `pick_valid`) live inside `eval_state_comb()` and are not
    // cached unless directly read outside it. Neither `plan_pre_seq_guards` (via `red_or`)
    // nor `seq_opt` (via `wire_defs` expansion) may emit references to those uncached wires
    // inside `step_clk()` / `run_clk()`.
    let src = r#"
@top module Top(clk: Clock(reset: sync)) {
  input in_en(Dynamic(clk));
  input in_mask(Dynamic(clk)): Bits(8);
  input in_val(Dynamic(clk)): Int(8);
  output any_valid(Dynamic(clk));
  output acc_out(Dynamic(clk)): Int(8);
} {
  let t = Dynamic(clk);
  reg mask(t): Bits(8) = 0;
  reg slots(t): Array(Int(8), 8) = 0;
  reg acc(t): Int(8) = 0;

  logic pick(t): Bits(8) = mask.firstOne();
  logic pick_valid(t) = |pick;
  logic grant(t): Bits(8) = pick;
  logic grant_valid(t) = pick_valid;

  // Input-dependent pre-seq logic that reads `grant` (cached) so guard analysis considers
  // `pick_valid = red_or(pick)` as a candidate guard.
  logic picked_val(t): Int(8) = slots.selectOneHot(grant);
  logic masked_val(t): Int(8) = if in_en && grant_valid { picked_val ^ in_val } else { 0#8 };

  assign any_valid = pick_valid;
  assign acc_out = acc;

  for i in 0..8 {
    seq clk {
      if grant_valid && (grant{i}) {
        mask{i} = 0;
      } else if in_en && (in_mask{i}) {
        mask{i} = 1;
        slots[i] = in_val;
      };
    }
  }
  seq clk {
    if in_en && grant_valid {
      acc = acc + masked_val;
    };
  }
}
"#;
    let hpp = emit_from_neo(src, SimOptions::default());
    assert!(
        hpp.contains("uint64_t run_clk("),
        "expected fused run_clk() for state-only outputs"
    );

    let harness = r#"
#include "dut.sim.hpp"
#include <cstdint>
#include <cstdio>

int main() {
  TopSim a, b;
  a.step_reset();
  b.step_reset();
  for (uint32_t c = 0; c < 64; ++c) {
    uint8_t en = (c & 1) ? 1 : 0;
    uint8_t m = uint8_t(1u << (c & 7));
    uint8_t v = uint8_t((c * 37u + 11u) & 0xFFu);
    a.in_en = en; a.in_mask = m; a.in_val = v;
    a.step();
  }
  uint32_t cyc = 0;
  b.run([&](const TopSim::Outputs&, TopSim::Inputs& in) -> bool {
    in.in_en = (cyc & 1) ? 1 : 0;
    in.in_mask = uint8_t(1u << (cyc & 7));
    in.in_val = uint8_t((cyc * 37u + 11u) & 0xFFu);
    ++cyc;
    return true;
  }, 64);
  if (a.any_valid != b.any_valid || a.acc_out != b.acc_out) {
    std::fprintf(stderr, "mismatch: step=(%u,%u) run=(%u,%u)\n",
                 a.any_valid, a.acc_out, b.any_valid, b.acc_out);
    return 1;
  }
  return 0;
}
"#;
    compile_and_run_cpp("fused_run_uncached_state_wire", &hpp, harness);
}

#[test]
fn non_pow2_sparse_array_select_does_not_mask_index() {
    let src = r#"
@top module Top(clk: Clock(reset: sync)) {
  input we(Dynamic(clk));
  input widx(Dynamic(clk)): Int(3);
  input wval(Dynamic(clk)): Int(8);
  input target(Dynamic(clk)): Int(8);
  output hits(Dynamic(clk)): Bits(6);
} {
  let t = Dynamic(clk);
  reg active(t): Bits(6) = 0;
  reg vals(t): Array(Int(8), 6) = 0;
  for i in 0..6 {
    assign hits{i} = active{i} && (vals[i] == target);
  }
  seq clk {
    if we && (widx < 6#3) {
      active = active | widx.oneHot(6);
      vals.write(widx, wval);
    };
  }
}
"#;
    let hpp = emit_from_neo(src, SimOptions::default());
    let harness = r#"
#include "dut.sim.hpp"
#include <cstdint>
#include <cstdio>

int main() {
  TopSim sim;
  sim.step_reset();
  for (uint8_t i = 0; i < 6; ++i) {
    sim.we = 1;
    sim.widx = i;
    sim.wval = static_cast<uint8_t>((i + 1) * 10);
    sim.target = 0;
    sim.step();
  }
  sim.we = 0;
  for (uint8_t i = 0; i < 6; ++i) {
    sim.target = static_cast<uint8_t>((i + 1) * 10);
    sim.eval_comb();
    const uint8_t expected = static_cast<uint8_t>(1u << i);
    if (sim.hits != expected) {
      std::fprintf(stderr, "slot %u target %u: expected hits=0x%02x, got 0x%02x\n",
                   i, sim.target, expected, sim.hits);
      return 1;
    }
  }
  return 0;
}
"#;
    compile_and_run_cpp("non_pow2_sparse_array", &hpp, harness);
}

#[test]
fn demoted_or_mask_and_negated_mask_executes_accurately() {
    let src = r#"
@top module Top(clk: Clock(reset: sync)) {
  input idx(Dynamic(clk)): Int(2);
  input a(Dynamic(clk)): Array(Bits(1), 4);
  input b(Dynamic(clk)): Array(Bits(1), 4);
  input busy(Dynamic(clk)): Array(Bits(1), 4);
  input valid(Dynamic(clk)): Array(Bits(1), 4);
  input clr(Dynamic(clk));
  output out_si(Dynamic(clk)): Array(Bits(1), 4);
  output out_bm(Dynamic(clk)): Array(Bits(1), 4);
} {
  let t = Dynamic(clk);
  reg r_si(t): Array(Bits(1), 4) = 0;
  reg r_bm(t): Array(Bits(1), 4) = 0;
  assign out_si = r_si;
  assign out_bm = r_bm;

  for i in 0..4 {
    seq clk {
      if clr {
        r_si[i] = 0;
        r_bm[i] = 0;
      } else {
        if (a[i] || b[i]) && (idx == i.toInt(2)) {
          r_si[i] = 1;
        };
        if (!busy[i]) && valid[i] {
          r_bm[i] = 1;
        };
      };
    }
  }
}
"#;
    let hpp = emit_from_neo(src, SimOptions::default());
    let harness = r#"
#include "dut.sim.hpp"
#include <cstdint>
#include <cstdio>

int main() {
  TopSim dut;
  dut.step_reset();

  for (uint8_t idx = 0; idx < 4; ++idx) {
    for (uint8_t a = 0; a < 16; ++a) {
      for (uint8_t b = 0; b < 16; ++b) {
        dut.clr = 1;
        dut.step();
        dut.clr = 0;
        dut.idx = idx;
        dut.a = a;
        dut.b = b;
        dut.busy = a;
        dut.valid = b;
        dut.step();
        uint8_t exp_si = (((a | b) >> idx) & 1u) ? (1u << idx) : 0u;
        uint8_t exp_bm = static_cast<uint8_t>((~a) & b & 0xFu);
        if (dut.out_si != exp_si || dut.out_bm != exp_bm) {
          std::fprintf(stderr,
                       "mismatch idx=%u a=0x%x b=0x%x: out_si=0x%x/0x%x out_bm=0x%x/0x%x\n",
                       idx, a, b, dut.out_si, exp_si, dut.out_bm, exp_bm);
          return 1;
        }
      }
    }
  }
  return 0;
}
"#;
    compile_and_run_cpp("demoted_or_mask_slot_guards", &hpp, harness);
}

#[test]
fn cross_slot_war_waw_and_nba_mask_preserve_hardware_semantics() {
    let src = r#"
@top module Top(clk: Clock) {
  input init_en(Dynamic(clk));
  input init_val(Dynamic(clk)): Array(Bits(1), 5);
  input idx(Dynamic(clk)): Int(2);
  input en(Dynamic(clk)): Array(Bits(1), 4);
  input mask(Dynamic(clk)): Array(Bits(1), 4);
  input alloc(Dynamic(clk)): Array(Bits(1), 4);
  output out_si(Dynamic(clk)): Array(Bits(1), 4);
  output out_bm1(Dynamic(clk)): Array(Bits(1), 4);
  output out_bm2(Dynamic(clk)): Array(Bits(1), 4);
  output out_b(Dynamic(clk)): Array(Bits(1), 4);
  output out_mask_nba(Dynamic(clk)): Array(Bits(1), 5);
  output out_valid_same(Dynamic(clk)): Array(Bits(1), 4);
} {
  let t = Dynamic(clk);
  reg sig_si(t): Array(Bits(1), 5) = 0;
  reg r_out_si(t): Array(Bits(1), 4) = 0;

  reg sig_bm1(t): Array(Bits(1), 5) = 0;
  reg r_out_bm1(t): Array(Bits(1), 4) = 0;

  reg sig_bm2(t): Array(Bits(1), 5) = 0;
  reg r_out_bm2(t): Array(Bits(1), 4) = 0;

  reg arr_a(t): Array(Bits(1), 5) = 0;
  reg arr_b(t): Array(Bits(1), 4) = 0;

  reg mask_nba(t): Array(Bits(1), 5) = 0;
  reg valid_same(t): Array(Bits(1), 4) = 0;

  assign out_si = r_out_si;
  assign out_bm1 = r_out_bm1;
  assign out_bm2 = r_out_bm2;
  assign out_b = arr_b;
  assign out_mask_nba = mask_nba;
  assign out_valid_same = valid_same;

  seq clk {
    if init_en {
      for i in 0..4 {
        sig_si[i] = init_val[i];
        r_out_si[i] = 0;
        sig_bm1[i] = init_val[i];
        r_out_bm1[i] = 0;
        sig_bm2[i] = init_val[i];
        r_out_bm2[i] = 0;
        arr_a[i] = init_val[i];
        arr_b[i] = 0;
        mask_nba[i + 1] = init_val[i + 1];
        valid_same[i] = init_val[i];
      }
    } else {
      for i in 0..4 {
        // 1. SingleIndex + else WAR
        if idx == i.toInt(2) {
          r_out_si[i] = sig_si[i + 1];
        } else if en[i] {
          sig_si[i] = 1;
        };

        // 2a. BitmaskScan + else WAR (StridedSlice)
        if mask[i] {
          sig_bm1[i] = 0;
        } else if en[i] {
          r_out_bm1[i] = sig_bm1[i + 1];
        };

        // 2b. BitmaskScan + else WAR (MaskSlice)
        if mask[i] {
          sig_bm2[i] = 0;
        } else if sig_bm2[i + 1] {
          r_out_bm2[i] = 1;
        };

        // 3. try_decompose_bitmask_then StridedSlice WAR
        if mask[i] {
          arr_a[i] = 0;
          if en[i] {
            arr_b[i] = arr_a[i + 1];
          };
        };

        // 5a. NBA mask_sig self-shift write
        if mask_nba[i] {
          mask_nba[i + 1] = 0;
        };

        // 5b. Same-slot disjoint
        if valid_same[i] {
          valid_same[i] = 0;
        } else if alloc[i] {
          valid_same[i] = 1;
        };
      }
    };
  }
  seq clk {
    if init_en {
      sig_si[4] = init_val[4];
      sig_bm1[4] = init_val[4];
      sig_bm2[4] = init_val[4];
      arr_a[4] = init_val[4];
      mask_nba[0] = init_val[0];
    };
  }
}
"#;
    let hpp = emit_from_neo(src, SimOptions::default());
    let harness = r#"
#include "dut.sim.hpp"
#include <cstdint>
#include <cstdio>

int main() {
  TopSim dut;

  // Case 1 & 5b: idx=0, sig_si=0, en=0b1111 -> out_si[0]==0, valid_same==0b1010
  dut.init_en = 1;
  dut.init_val = 0b00000;
  dut.step();
  dut.init_en = 0;
  dut.idx = 0;
  dut.en = 0b1111;
  dut.mask = 0;
  dut.alloc = 0b1010;
  dut.step();
  if ((dut.out_si & 1u) != 0u) {
    std::fprintf(stderr, "SingleIndex+else WAR failed: out_si=0x%x\n", dut.out_si);
    return 1;
  }
  if (dut.out_valid_same != 0b1010u) {
    std::fprintf(stderr, "Same-slot disjoint failed: out_valid_same=0x%x\n", dut.out_valid_same);
    return 1;
  }

  // Case 2a & 2b: mask=0b0010, sig=0b0010, en=0b0001 -> out_bm1[0]==1, out_bm2[0]==1
  dut.init_en = 1;
  dut.init_val = 0b00010;
  dut.step();
  dut.init_en = 0;
  dut.mask = 0b0010;
  dut.en = 0b0001;
  dut.step();
  if ((dut.out_bm1 & 1u) != 1u || (dut.out_bm2 & 1u) != 1u) {
    std::fprintf(stderr, "BitmaskScan+else WAR failed: bm1=0x%x bm2=0x%x\n",
                 dut.out_bm1, dut.out_bm2);
    return 1;
  }

  // Case 3: try_decompose_bitmask_then WAR: mask=0b0011, a=0b0010, en=0b0001 -> b[0]==1
  dut.init_en = 1;
  dut.init_val = 0b00010;
  dut.step();
  dut.init_en = 0;
  dut.mask = 0b0011;
  dut.en = 0b0001;
  dut.step();
  if ((dut.out_b & 1u) != 1u) {
    std::fprintf(stderr, "decompose_bitmask_then WAR failed: out_b=0x%x\n", dut.out_b);
    return 1;
  }

  // Case 5a: NBA semantics on mask_nba[i] { mask_nba[i+1] = 0; }: 0b0111 -> 0b0001 (NOT 0b0101)
  dut.init_en = 1;
  dut.init_val = 0b00111;
  dut.step();
  dut.init_en = 0;
  dut.step();
  if (dut.out_mask_nba != 0b00001u) {
    std::fprintf(stderr, "NBA mask_nba failed: got 0x%x expected 0x1\n", dut.out_mask_nba);
    return 1;
  }

  return 0;
}
"#;
    compile_and_run_cpp("cross_slot_war_nba", &hpp, harness);
}

#[test]
fn cross_slot_waw_ir_sim_preserves_nba_order() {
    use neo_ir::{
        BinaryOp, BitConst, ClockEdge, Expr, HwType, IR_SCHEMA_VERSION, IrAssign, IrClockMeta,
        IrDesign, IrModule, IrModuleTiming, IrPort, IrSeqBlock, IrSignal, IrTiming, LValue,
        ModuleId, PortDir, SignalId, SignalKind, Stmt,
    };
    use std::collections::BTreeMap;

    let clk = SignalId(0);
    let idx = SignalId(1);
    let en = SignalId(2);
    let sig = SignalId(3);
    let out = SignalId(4);

    let seq_stmts: Vec<Stmt> = (0..4u32)
        .map(|i| Stmt::If {
            cond: Expr::Binary {
                op: BinaryOp::Eq,
                lhs: Box::new(Expr::Signal { id: idx, width: 2 }),
                rhs: Box::new(Expr::Const(BitConst::from_u64(u64::from(i), 2))),
                width: 1,
            },
            then_stmts: vec![Stmt::Assign {
                lhs: LValue::Slice {
                    signal: sig,
                    lo: i + 1,
                    width: 1,
                },
                rhs: Expr::Const(BitConst::from_u64(1, 1)),
            }],
            else_stmts: vec![Stmt::If {
                cond: Expr::Slice {
                    operand: Box::new(Expr::Signal { id: en, width: 4 }),
                    hi: i,
                    lo: i,
                },
                then_stmts: vec![Stmt::Assign {
                    lhs: LValue::Slice {
                        signal: sig,
                        lo: i,
                        width: 1,
                    },
                    rhs: Expr::Const(BitConst::zero(1)),
                }],
                else_stmts: vec![],
            }],
        })
        .collect();

    let mut sig_timings = BTreeMap::new();
    let dyn_t = IrTiming::Dynamic {
        clock: "clk".to_string(),
    };
    sig_timings.insert(clk, IrTiming::Constant);
    sig_timings.insert(idx, dyn_t.clone());
    sig_timings.insert(en, dyn_t.clone());
    sig_timings.insert(sig, dyn_t.clone());
    sig_timings.insert(out, dyn_t);

    let mut module_timing = BTreeMap::new();
    module_timing.insert(
        ModuleId(0),
        IrModuleTiming {
            signal_timings: sig_timings,
            instance_bindings: BTreeMap::new(),
            clocks: vec![IrClockMeta {
                clock_port: "clk".to_string(),
                reset_port: None,
                reset_kind: None,
                reset_active_low: false,
            }],
        },
    );

    let design = IrDesign {
        schema_version: IR_SCHEMA_VERSION,
        top_modules: vec![ModuleId(0)],
        modules: vec![IrModule {
            id: ModuleId(0),
            name: "Top".to_string(),
            source_name: "Top".to_string(),
            is_top: true,
            ports: vec![
                IrPort {
                    signal: clk,
                    name: "clk".to_string(),
                    dir: PortDir::Input,
                },
                IrPort {
                    signal: idx,
                    name: "idx".to_string(),
                    dir: PortDir::Input,
                },
                IrPort {
                    signal: en,
                    name: "en".to_string(),
                    dir: PortDir::Input,
                },
                IrPort {
                    signal: out,
                    name: "y".to_string(),
                    dir: PortDir::Output,
                },
            ],
            interfaces: vec![],
            signals: vec![
                IrSignal {
                    id: clk,
                    name: "clk".to_string(),
                    kind: SignalKind::PortInput,
                    width: 1,
                    hw_type: HwType::Clock,
                },
                IrSignal {
                    id: idx,
                    name: "idx".to_string(),
                    kind: SignalKind::PortInput,
                    width: 2,
                    hw_type: HwType::Bits { width: 2 },
                },
                IrSignal {
                    id: en,
                    name: "en".to_string(),
                    kind: SignalKind::PortInput,
                    width: 4,
                    hw_type: HwType::Bits { width: 4 },
                },
                IrSignal {
                    id: sig,
                    name: "sig".to_string(),
                    kind: SignalKind::Reg,
                    width: 5,
                    hw_type: HwType::Bits { width: 5 },
                },
                IrSignal {
                    id: out,
                    name: "y".to_string(),
                    kind: SignalKind::PortOutput,
                    width: 5,
                    hw_type: HwType::Bits { width: 5 },
                },
            ],
            instances: vec![],
            assigns: vec![IrAssign {
                lhs: LValue::Whole { signal: out },
                rhs: Expr::Signal { id: sig, width: 5 },
            }],
            comb_blocks: vec![],
            seq_blocks: vec![IrSeqBlock {
                name: None,
                clock: clk,
                edge: ClockEdge::Posedge,
                reset: None,
                stmts: seq_stmts,
            }],
            properties: vec![],
            implementation: Default::default(),
        }],
        module_locs: BTreeMap::new(),
        module_timing,
        module_debug: Default::default(),
    };

    let hpp = emit_sim(&design, &SimOptions::default()).expect("emit_sim");
    let harness = r#"
#include "dut.sim.hpp"
#include <cstdio>

int main() {
  TopSim dut;
  dut.idx = 0;
  dut.en = 0b1111;
  dut.step();
  if (((dut.y >> 1) & 1u) != 0u) {
    std::fprintf(stderr, "Cross-slot WAW failed: y=0x%x (expected bit 1 == 0)\n", dut.y);
    return 1;
  }
  return 0;
}
"#;
    compile_and_run_cpp("cross_slot_waw_ir", &hpp, harness);
}

#[test]
fn sparse_comb_loop_unary_widths_and_wide_bitvec_equiv() {
    let src = r#"
@top module Top(clk: Clock(reset: sync)) {
  input load(Dynamic(clk));
  input load_slot(Dynamic(clk)): Int(2);
  input in_mask(Dynamic(clk)): Bits(4);
  input in_4(Dynamic(clk)): Bits(4);
  input in_16(Dynamic(clk)): Bits(16);
  input in_80(Dynamic(clk)): Bits(80);
  input in_160(Dynamic(clk)): Bits(160);
  input in_idx(Dynamic(clk)): Int(2);
  input in_inv160(Dynamic(clk)): Bits(160);
  output out_red_and4(Dynamic(clk)): Bits(4);
  output out_red_xor16(Dynamic(clk)): Bits(4);
  output out_red_xor80(Dynamic(clk)): Bits(4);
  output out_dyn_lognot160(Dynamic(clk)): Bits(4);
  output out_dyn_redor160(Dynamic(clk)): Bits(4);
  output out_inv_lognot160(Dynamic(clk)): Bits(4);
  output out_inv_redor160(Dynamic(clk)): Bits(4);
} {
  let t = Dynamic(clk);
  reg mask(t): Bits(4) = 0;
  reg arr4(t): Array(Bits(4), 4) = 0;
  reg arr16(t): Array(Bits(16), 4) = 0;
  reg arr80(t): Array(Bits(80), 4) = 0;
  reg tbl160(t): Array(Bits(160), 4) = 0;
  reg idx(t): Array(Int(2), 4) = 0;
  reg inv160(t): Bits(160) = 0;

  for i in 0..4 {
    assign out_red_and4{i} = mask{i} && (&arr4[i]);
    assign out_red_xor16{i} = mask{i} && (^arr16[i]);
    assign out_red_xor80{i} = mask{i} && (^arr80[i]);
    assign out_dyn_lognot160{i} = mask{i} && !(tbl160.select(idx[i]));
    assign out_dyn_redor160{i} = mask{i} && |(tbl160.select(idx[i]));
    assign out_inv_lognot160{i} = mask{i} && ((!inv160) ^ (&arr4[i]));
    assign out_inv_redor160{i} = mask{i} && ((|inv160) ^ (^arr16[i]));
  }

  seq clk {
    if load {
      mask = in_mask;
      inv160 = in_inv160;
      arr4.write(load_slot, in_4);
      arr16.write(load_slot, in_16);
      arr80.write(load_slot, in_80);
      tbl160.write(load_slot, in_160);
      idx.write(load_slot, in_idx);
    };
  }
}
"#;

    let fast_hpp = emit_from_neo(
        src,
        SimOptions {
            fuse_pipelines: true,
            class_name: Some("FastSim".to_string()),
            enable_trace: false,
            ..SimOptions::default()
        },
    );
    let ref_hpp = emit_from_neo(
        src,
        SimOptions {
            fuse_pipelines: false,
            class_name: Some("RefSim".to_string()),
            enable_trace: true,
            ..SimOptions::default()
        },
    );

    assert!(
        fast_hpp.contains("neo_sim::red_and<4>("),
        "expected red_and<4> in sparse loop:\n{fast_hpp}"
    );
    assert!(
        fast_hpp.contains("neo_sim::red_xor<16>("),
        "expected red_xor<16> in sparse loop:\n{fast_hpp}"
    );
    assert!(
        fast_hpp.contains("neo_sim::red_xor<80>("),
        "expected red_xor<80> in sparse loop:\n{fast_hpp}"
    );
    assert!(
        fast_hpp.contains("neo_sim::log_not<160>("),
        "expected log_not<160> in sparse loop:\n{fast_hpp}"
    );
    assert!(
        fast_hpp.contains("neo_sim::red_or<160>("),
        "expected red_or<160> in sparse loop:\n{fast_hpp}"
    );

    let dir = TempDir::new("sparse_comb_unary_widths");
    fs::write(dir.path().join("Fast.sim.hpp"), &fast_hpp).unwrap();
    fs::write(dir.path().join("Ref.sim.hpp"), &ref_hpp).unwrap();
    let main_cpp = dir.path().join("main.cpp");
    let bin = dir.path().join("test_bin");
    let harness = r#"
#include "Fast.sim.hpp"
#include "Ref.sim.hpp"
#include <cstdint>
#include <cstdio>

static neo_sim::BitVec<160> bv160(uint64_t w0, uint64_t w1, uint64_t w2) {
  return neo_sim::BitVec<160>::from_words({w0, w1, w2});
}

int main() {
  FastSim fast;
  RefSim ref;
  fast.step_reset();
  ref.step_reset();

  auto push = [&](uint8_t mask, uint8_t slot, uint8_t v4, uint16_t v16,
                  neo_sim::u128_t v80, neo_sim::BitVec<160> v160,
                  uint8_t idx, neo_sim::BitVec<160> inv160) {
    fast.load = ref.load = 1;
    fast.load_slot = ref.load_slot = slot;
    fast.in_mask = ref.in_mask = mask;
    fast.in_4 = ref.in_4 = v4;
    fast.in_16 = ref.in_16 = v16;
    fast.in_80 = ref.in_80 = v80;
    fast.in_160 = ref.in_160 = v160;
    fast.in_idx = ref.in_idx = idx;
    fast.in_inv160 = ref.in_inv160 = inv160;
    fast.step();
    ref.step();
  };

  // Slot 0: v4 = 4'b0001 (red_and MUST be 0), v16 = 16'h0100 (red_xor MUST be 1),
  // v80 has bit 70 set (red_xor = 1), tbl160[0] = 0, inv160 has bit 140 set (nonzero!).
  push(0b0001, 0, 0b0001, 0x0100u, (neo_sim::u128_t(1) << 70),
       bv160(0, 0, 0), 0, bv160(0, 0, 1ULL << 12));

  // Slot 1: v4 = 4'b1111 (red_and = 1), v16 = 16'h0101 (red_xor = 0),
  // v80 = bit 79 ^ bit 0 (red_xor = 0), tbl160[1] has bit 150 set (nonzero!).
  push(0b0011, 1, 0b1111, 0x0101u, (neo_sim::u128_t(1) << 79) | 1ULL,
       bv160(0, 0, 1ULL << 22), 1, bv160(0, 0, 1ULL << 12));

  // Slot 2: dynamic select points to slot 1 (nonzero!), inv160 becomes 0!
  push(0b0111, 2, 0b0001, 0x8000u, (neo_sim::u128_t(1) << 64),
       bv160(0, 0, 0), 1, bv160(0, 0, 0));

  // Slot 3: dynamic select points to slot 0 (zero!), v4 = 4'b1111, v16 = 16'h0003 (even parity = 0).
  push(0b1111, 3, 0b1111, 0x0003u, (neo_sim::u128_t(1) << 75) | (neo_sim::u128_t(1) << 65),
       bv160(1, 0, 0), 0, bv160(0, 0, 0));

  // Differential check against RefSim and explicit expectations.
  // Expected with final mask=0b1111, inv160=0:
  //   red_and4: slot0(0001)=0, slot1(1111)=1, slot2(0001)=0, slot3(1111)=1 -> 0b1010
  //   red_xor16: slot0(0100)=1, slot1(0101)=0, slot2(8000)=1, slot3(0003)=0 -> 0b0101
  //   red_xor80: slot0(1bit)=1, slot1(2bit)=0, slot2(1bit)=1, slot3(2bit)=0 -> 0b0101
  //   dyn_lognot160: idx=[0,1,1,0] -> tbl160=[0,nz,0,nz] -> [0,nz,nz,0] -> lognot=[1,0,0,1] -> 0b1001
  //   dyn_redor160: redor=[0,1,1,0] -> 0b0110
  //   inv_lognot160: (!0 = 1) ^ red_and4 -> 1 ^ 0b1010 = 0b0101
  //   inv_redor160: (|0 = 0) ^ red_xor16 -> 0 ^ 0b0101 = 0b0101
  auto check = [&](const char* tag) -> int {
    if (fast.out_red_and4 != ref.out_red_and4 ||
        fast.out_red_xor16 != ref.out_red_xor16 ||
        fast.out_red_xor80 != ref.out_red_xor80 ||
        fast.out_dyn_lognot160 != ref.out_dyn_lognot160 ||
        fast.out_dyn_redor160 != ref.out_dyn_redor160 ||
        fast.out_inv_lognot160 != ref.out_inv_lognot160 ||
        fast.out_inv_redor160 != ref.out_inv_redor160) {
      std::fprintf(stderr, "%s: FastSim vs RefSim mismatch\n", tag);
      return 1;
    }
    return 0;
  };

  if (check("after_slot3")) return 1;
  if (fast.out_red_and4 != 0b1010u ||
      fast.out_red_xor16 != 0b0101u ||
      fast.out_red_xor80 != 0b0101u ||
      fast.out_dyn_lognot160 != 0b1001u ||
      fast.out_dyn_redor160 != 0b0110u ||
      fast.out_inv_lognot160 != 0b0101u ||
      fast.out_inv_redor160 != 0b0101u) {
    std::fprintf(stderr, "unexpected outputs: ra4=%u rx16=%u rx80=%u lnd=%u rod=%u lni=%u roi=%u\n",
                 fast.out_red_and4, fast.out_red_xor16, fast.out_red_xor80,
                 fast.out_dyn_lognot160, fast.out_dyn_redor160,
                 fast.out_inv_lognot160, fast.out_inv_redor160);
    return 1;
  }

  // Also test nonzero inv160 transition and confirm FastSim == RefSim.
  push(0b1111, 0, 0b1111, 0x0100u, neo_sim::u128_t(0),
       bv160(0, 1ULL << 10, 0), 0, bv160(0, 1ULL << 5, 0));
  if (check("nonzero_inv160")) return 1;

  return 0;
}
"#;
    fs::write(&main_cpp, harness).unwrap();
    let status = Command::new("c++")
        .args(["-std=c++20", "-O2", "-Wall", "-Wextra", "-Werror"])
        .arg(&main_cpp)
        .arg("-o")
        .arg(&bin)
        .status()
        .expect("invoke c++");
    assert!(status.success(), "C++ compilation failed for sparse_comb_unary_widths");
    let out = Command::new(&bin).output().expect("run test_bin");
    assert!(
        out.status.success(),
        "test binary failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
}

fn compile_and_run_diff_cpp(tag: &str, fast_hpp: &str, ref_hpp: &str, harness_cpp: &str) {
    let dir = TempDir::new(tag);
    fs::write(dir.path().join("Fast.sim.hpp"), fast_hpp).expect("write Fast.sim.hpp");
    fs::write(dir.path().join("Ref.sim.hpp"), ref_hpp).expect("write Ref.sim.hpp");
    let main_cpp = dir.path().join("main.cpp");
    fs::write(&main_cpp, harness_cpp).expect("write main.cpp");
    let bin = dir.path().join("test_bin");

    let status = Command::new("c++")
        .args(["-std=c++20", "-O2", "-Wall", "-Wextra", "-Werror"])
        .arg(&main_cpp)
        .arg("-o")
        .arg(&bin)
        .status()
        .expect("invoke c++");
    assert!(status.success(), "C++ compilation failed for {tag}");

    let out = Command::new(&bin).output().expect("run test_bin");
    assert!(
        out.status.success(),
        "test binary failed for {tag}:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
}

#[test]
fn priority_valid_leaf_bitreverse_highest_one_and_slice_mux() {
    use neo_ir::{
        BinaryOp, BitConst, Expr, HwType, IR_SCHEMA_VERSION, IrAssign, IrClockMeta, IrDesign,
        IrModule, IrModuleTiming, IrPort, IrSignal, IrTiming, LValue, ModuleId, PortDir, SignalId,
        SignalKind, UnaryOp,
    };
    use std::collections::BTreeMap;

    let clk = SignalId(0);
    let x = SignalId(1);
    let rev_in = SignalId(2);
    let mux_en = SignalId(3);
    let mux_idx = SignalId(4);
    let mux_val = SignalId(5);
    let src_vec = SignalId(6);
    let dst_vec = SignalId(7);
    let r_latch = SignalId(8);
    let out_pv = SignalId(9);
    let out_rev = SignalId(10);
    let out_h1 = SignalId(11);
    let out_mux = SignalId(12);

    let sig_bit = |sig: SignalId, w: u32, b: u32| Expr::Slice {
        operand: Box::new(Expr::Signal { id: sig, width: w }),
        hi: b,
        lo: b,
    };
    let expr_bit = |e: &Expr, b: u32| Expr::Slice {
        operand: Box::new(e.clone()),
        hi: b,
        lo: b,
    };

    // Simplified PriorityKind::Valid Mux tree: 1-bit leaves are bare Slice(x, b, b).
    let pv_expr = Expr::Mux {
        cond: Box::new(Expr::Unary {
            op: UnaryOp::RedOr,
            operand: Box::new(Expr::Slice {
                operand: Box::new(Expr::Signal { id: x, width: 4 }),
                hi: 1,
                lo: 0,
            }),
            width: 1,
        }),
        then_val: Box::new(Expr::Mux {
            cond: Box::new(sig_bit(x, 4, 0)),
            then_val: Box::new(sig_bit(x, 4, 0)),
            else_val: Box::new(sig_bit(x, 4, 1)),
            width: 1,
        }),
        else_val: Box::new(Expr::Mux {
            cond: Box::new(sig_bit(x, 4, 2)),
            then_val: Box::new(sig_bit(x, 4, 2)),
            else_val: Box::new(sig_bit(x, 4, 3)),
            width: 1,
        }),
        width: 1,
    };

    let rev_expr = Expr::Concat {
        parts: (0..8u32).map(|b| sig_bit(rev_in, 8, b)).collect(),
        width: 8,
    };
    let neg_rev = Expr::Binary {
        op: BinaryOp::Sub,
        lhs: Box::new(Expr::Const(BitConst::zero(8))),
        rhs: Box::new(rev_expr.clone()),
        width: 8,
    };
    let rev_low = Expr::Binary {
        op: BinaryOp::BitAnd,
        lhs: Box::new(rev_expr.clone()),
        rhs: Box::new(neg_rev),
        width: 8,
    };
    let h1_expr = Expr::Concat {
        parts: (0..8u32).map(|b| expr_bit(&rev_low, b)).collect(),
        width: 8,
    };

    let mut assigns = vec![
        IrAssign {
            lhs: LValue::Whole { signal: out_pv },
            rhs: pv_expr,
        },
        IrAssign {
            lhs: LValue::Whole { signal: out_rev },
            rhs: rev_expr,
        },
        IrAssign {
            lhs: LValue::Whole { signal: out_h1 },
            rhs: h1_expr,
        },
    ];
    for i in 0..4u32 {
        assigns.push(IrAssign {
            lhs: LValue::Slice {
                signal: dst_vec,
                lo: i * 16,
                width: 16,
            },
            rhs: Expr::Mux {
                cond: Box::new(Expr::Binary {
                    op: BinaryOp::BitAnd,
                    lhs: Box::new(Expr::Signal {
                        id: mux_en,
                        width: 1,
                    }),
                    rhs: Box::new(Expr::Binary {
                        op: BinaryOp::Eq,
                        lhs: Box::new(Expr::Signal {
                            id: mux_idx,
                            width: 2,
                        }),
                        rhs: Box::new(Expr::Const(BitConst::from_u64(u64::from(i), 2))),
                        width: 1,
                    }),
                    width: 1,
                }),
                then_val: Box::new(Expr::Signal {
                    id: mux_val,
                    width: 16,
                }),
                else_val: Box::new(Expr::Slice {
                    operand: Box::new(Expr::Signal {
                        id: src_vec,
                        width: 64,
                    }),
                    hi: i * 16 + 15,
                    lo: i * 16,
                }),
                width: 16,
            },
        });
    }
    assigns.push(IrAssign {
        lhs: LValue::Whole { signal: out_mux },
        rhs: Expr::Signal {
            id: r_latch,
            width: 64,
        },
    });

    let dyn_t = IrTiming::Dynamic {
        clock: "clk".to_string(),
    };
    let mut sig_timings = BTreeMap::new();
    sig_timings.insert(clk, IrTiming::Constant);
    for s in [
        x, rev_in, mux_en, mux_idx, mux_val, src_vec, dst_vec, r_latch, out_pv, out_rev, out_h1,
        out_mux,
    ] {
        sig_timings.insert(s, dyn_t.clone());
    }
    let mut module_timing = BTreeMap::new();
    module_timing.insert(
        ModuleId(0),
        IrModuleTiming {
            signal_timings: sig_timings,
            instance_bindings: BTreeMap::new(),
            clocks: vec![IrClockMeta {
                clock_port: "clk".to_string(),
                reset_port: None,
                reset_kind: None,
                reset_active_low: false,
            }],
        },
    );

    let sig_def = |id, name: &str, kind, width, hw_type| IrSignal {
        id,
        name: name.to_string(),
        kind,
        width,
        hw_type,
    };
    let design = {
        use neo_ir::{ClockEdge, IrSeqBlock, Stmt};
        IrDesign {
            schema_version: IR_SCHEMA_VERSION,
            top_modules: vec![ModuleId(0)],
            modules: vec![IrModule {
                id: ModuleId(0),
                name: "Top".to_string(),
                source_name: "Top".to_string(),
                is_top: true,
                ports: vec![
                    IrPort { signal: clk, name: "clk".to_string(), dir: PortDir::Input },
                    IrPort { signal: x, name: "x".to_string(), dir: PortDir::Input },
                    IrPort { signal: rev_in, name: "rev_in".to_string(), dir: PortDir::Input },
                    IrPort { signal: mux_en, name: "mux_en".to_string(), dir: PortDir::Input },
                    IrPort { signal: mux_idx, name: "mux_idx".to_string(), dir: PortDir::Input },
                    IrPort { signal: mux_val, name: "mux_val".to_string(), dir: PortDir::Input },
                    IrPort { signal: src_vec, name: "src_vec".to_string(), dir: PortDir::Input },
                    IrPort { signal: out_pv, name: "out_pv".to_string(), dir: PortDir::Output },
                    IrPort { signal: out_rev, name: "out_rev".to_string(), dir: PortDir::Output },
                    IrPort { signal: out_h1, name: "out_h1".to_string(), dir: PortDir::Output },
                    IrPort { signal: out_mux, name: "out_mux".to_string(), dir: PortDir::Output },
                ],
                interfaces: vec![],
                signals: vec![
                    sig_def(clk, "clk", SignalKind::PortInput, 1, HwType::Clock),
                    sig_def(x, "x", SignalKind::PortInput, 4, HwType::Bits { width: 4 }),
                    sig_def(rev_in, "rev_in", SignalKind::PortInput, 8, HwType::Bits { width: 8 }),
                    sig_def(mux_en, "mux_en", SignalKind::PortInput, 1, HwType::Bits { width: 1 }),
                    sig_def(mux_idx, "mux_idx", SignalKind::PortInput, 2, HwType::Bits { width: 2 }),
                    sig_def(mux_val, "mux_val", SignalKind::PortInput, 16, HwType::Bits { width: 16 }),
                    sig_def(src_vec, "src_vec", SignalKind::PortInput, 64, HwType::Bits { width: 64 }),
                    sig_def(dst_vec, "dst_vec", SignalKind::Wire, 64, HwType::Bits { width: 64 }),
                    sig_def(r_latch, "r_latch", SignalKind::Reg, 64, HwType::Bits { width: 64 }),
                    sig_def(out_pv, "out_pv", SignalKind::PortOutput, 1, HwType::Bits { width: 1 }),
                    sig_def(out_rev, "out_rev", SignalKind::PortOutput, 8, HwType::Bits { width: 8 }),
                    sig_def(out_h1, "out_h1", SignalKind::PortOutput, 8, HwType::Bits { width: 8 }),
                    sig_def(out_mux, "out_mux", SignalKind::PortOutput, 64, HwType::Bits { width: 64 }),
                ],
                instances: vec![],
                assigns,
                comb_blocks: vec![],
                seq_blocks: vec![IrSeqBlock {
                    name: None,
                    clock: clk,
                    edge: ClockEdge::Posedge,
                    reset: None,
                    stmts: vec![Stmt::Assign {
                        lhs: LValue::Whole { signal: r_latch },
                        rhs: Expr::Signal {
                            id: dst_vec,
                            width: 64,
                        },
                    }],
                }],
                properties: vec![],
                implementation: Default::default(),
            }],
            module_locs: BTreeMap::new(),
            module_timing,
            module_debug: Default::default(),
        }
    };
    verify_design(&design).expect("verify_design");

    let fast_hpp = emit_sim(
        &design,
        &SimOptions {
            fuse_pipelines: true,
            class_name: Some("FastSim".to_string()),
            enable_trace: false,
            ..SimOptions::default()
        },
    )
    .expect("emit fast");
    let ref_hpp = emit_sim(
        &design,
        &SimOptions {
            fuse_pipelines: false,
            class_name: Some("RefSim".to_string()),
            enable_trace: false,
            ..SimOptions::default()
        },
    )
    .expect("emit ref");

    assert!(
        fast_hpp.contains("neo_sim::bitreverse<8>("),
        "expected bitreverse<8> folding:\n{fast_hpp}"
    );
    assert!(
        fast_hpp.contains("neo_sim::highest_one<8>("),
        "expected highest_one<8> folding:\n{fast_hpp}"
    );
    assert!(
        fast_hpp.contains("out_pv = uint8_t(static_cast<uint64_t>(x) != 0);"),
        "expected PriorityKind::Valid leaf fold:\n{fast_hpp}"
    );
    assert!(
        fast_hpp.contains("neo_sim::set_slice_strided<64, 0, 16, 16, 4, true>(")
            && fast_hpp.contains("= src_vec;"),
        "expected CombSliceMuxUpdate copy + set_slice_strided:\n{fast_hpp}"
    );

    let harness = r#"
#include "Fast.sim.hpp"
#include "Ref.sim.hpp"
#include <cstdint>
#include <cstdio>

int main() {
  FastSim fast;
  RefSim ref;
  for (uint32_t xv = 0; xv < 16; ++xv) {
    for (uint32_t rv = 0; rv < 256; ++rv) {
      fast.x = ref.x = uint8_t(xv);
      fast.rev_in = ref.rev_in = uint8_t(rv);
      fast.mux_en = ref.mux_en = uint8_t(rv & 1);
      fast.mux_idx = ref.mux_idx = uint8_t((rv >> 1) & 3);
      fast.mux_val = ref.mux_val = uint16_t(0xA000u + rv);
      uint64_t src = 0x1122334455667788ULL ^ (uint64_t(rv) * 0x0101010101010101ULL);
      fast.src_vec = ref.src_vec = src;
      fast.step();
      ref.step();
      if (fast.out_pv != ref.out_pv || fast.out_rev != ref.out_rev ||
          fast.out_h1 != ref.out_h1 || fast.out_mux != ref.out_mux) {
        std::fprintf(stderr, "Mismatch at xv=%u rv=%u\n", xv, rv);
        return 1;
      }
      uint8_t exp_pv = (xv != 0) ? 1 : 0;
      uint8_t exp_h1 = 0;
      for (int b = 7; b >= 0; --b) {
        if ((rv >> b) & 1u) { exp_h1 = uint8_t(1u << b); break; }
      }
      if (fast.out_pv != exp_pv || fast.out_h1 != exp_h1) {
        std::fprintf(stderr, "Formula mismatch at xv=%u rv=%u\n", xv, rv);
        return 1;
      }
    }
  }
  return 0;
}
"#;
    compile_and_run_diff_cpp("pv_rev_h1_slicemux", &fast_hpp, &ref_hpp, harness);
}

#[test]
fn negated_skip_assert_and_late_write_seq_opt() {
    use neo_ir::{
        BinaryOp, BitConst, ClockEdge, Expr, HwType, IR_SCHEMA_VERSION, IrAssign, IrClockMeta,
        IrCombBlock, IrDesign, IrLoc, IrModule, IrModuleTiming, IrPort, IrProperty, IrReset,
        IrResetKind, IrSeqBlock, IrSignal, IrTiming, LValue, ModuleId, PortDir, PropertyKind,
        SignalId, SignalKind, Stmt, UnaryOp,
    };
    use std::collections::BTreeMap;

    let clk = SignalId(0);
    let rst = SignalId(1);
    let en0 = SignalId(2);
    let en1 = SignalId(3);
    let idx = SignalId(4);
    let skip = SignalId(5);
    let din = SignalId(6);
    let r_cross = SignalId(7);
    let r_late = SignalId(8);
    let r_slots = SignalId(9);
    let w_slots = [SignalId(10), SignalId(11), SignalId(12), SignalId(13)];
    let preds = [SignalId(14), SignalId(15), SignalId(16), SignalId(17)];
    let out_slots = SignalId(18);
    let out_cross = SignalId(19);
    let out_late = SignalId(20);

    let mut assigns = Vec::new();
    for (i, &w) in w_slots.iter().enumerate() {
        assigns.push(IrAssign {
            lhs: LValue::Whole { signal: w },
            rhs: Expr::Binary {
                op: BinaryOp::BitXor,
                lhs: Box::new(Expr::Slice {
                    operand: Box::new(Expr::Signal {
                        id: r_cross,
                        width: 8,
                    }),
                    hi: i as u32,
                    lo: i as u32,
                }),
                rhs: Box::new(Expr::Slice {
                    operand: Box::new(Expr::Signal {
                        id: r_late,
                        width: 16,
                    }),
                    hi: i as u32,
                    lo: i as u32,
                }),
                width: 1,
            },
        });
    }
    assigns.push(IrAssign {
        lhs: LValue::Whole { signal: out_slots },
        rhs: Expr::Signal { id: r_slots, width: 4 },
    });
    assigns.push(IrAssign {
        lhs: LValue::Whole { signal: out_cross },
        rhs: Expr::Signal { id: r_cross, width: 8 },
    });
    assigns.push(IrAssign {
        lhs: LValue::Whole { signal: out_late },
        rhs: Expr::Slice {
            operand: Box::new(Expr::Signal { id: r_late, width: 16 }),
            hi: 7,
            lo: 0,
        },
    });

    let comb_blocks: Vec<IrCombBlock> = preds
        .iter()
        .enumerate()
        .map(|(i, &pred)| IrCombBlock {
            name: None,
            stmts: vec![
                Stmt::Assign {
                    lhs: LValue::Whole { signal: pred },
                    rhs: Expr::Const(BitConst::from_u64(1, 1)),
                },
                Stmt::If {
                    cond: Expr::Unary {
                        op: UnaryOp::LogNot,
                        operand: Box::new(Expr::Slice {
                            operand: Box::new(Expr::Signal { id: skip, width: 4 }),
                            hi: i as u32,
                            lo: i as u32,
                        }),
                        width: 1,
                    },
                    then_stmts: vec![Stmt::If {
                        cond: Expr::Binary {
                            op: BinaryOp::BitAnd,
                            lhs: Box::new(Expr::Signal { id: en1, width: 1 }),
                            rhs: Box::new(Expr::Binary {
                                op: BinaryOp::Eq,
                                lhs: Box::new(Expr::Signal { id: idx, width: 2 }),
                                rhs: Box::new(Expr::Const(BitConst::from_u64(i as u64, 2))),
                                width: 1,
                            }),
                            width: 1,
                        },
                        then_stmts: vec![Stmt::Assign {
                            lhs: LValue::Whole { signal: pred },
                            rhs: Expr::Binary {
                                op: BinaryOp::Neq,
                                lhs: Box::new(Expr::Slice {
                                    operand: Box::new(Expr::Signal {
                                        id: r_cross,
                                        width: 8,
                                    }),
                                    hi: 0,
                                    lo: 0,
                                }),
                                rhs: Box::new(Expr::Const(BitConst::from_u64(1, 1))),
                                width: 1,
                            },
                        }],
                        else_stmts: vec![],
                    }],
                    else_stmts: vec![],
                },
            ],
        })
        .collect();

    let mut seq_stmts = vec![Stmt::If {
        cond: Expr::Signal { id: en0, width: 1 },
        then_stmts: vec![Stmt::Assign {
            lhs: LValue::Whole { signal: r_cross },
            rhs: Expr::Signal { id: din, width: 8 },
        }],
        else_stmts: vec![],
    }];
    for (i, &w) in w_slots.iter().enumerate() {
        seq_stmts.push(Stmt::If {
            cond: Expr::Binary {
                op: BinaryOp::BitAnd,
                lhs: Box::new(Expr::Signal { id: en1, width: 1 }),
                rhs: Box::new(Expr::Binary {
                    op: BinaryOp::Eq,
                    lhs: Box::new(Expr::Signal { id: idx, width: 2 }),
                    rhs: Box::new(Expr::Const(BitConst::from_u64(i as u64, 2))),
                    width: 1,
                }),
                width: 1,
            },
            then_stmts: vec![Stmt::Assign {
                lhs: LValue::Slice {
                    signal: r_slots,
                    lo: i as u32,
                    width: 1,
                },
                rhs: Expr::Signal { id: w, width: 1 },
            }],
            else_stmts: vec![],
        });
    }
    seq_stmts.push(Stmt::Assign {
        lhs: LValue::Whole { signal: r_late },
        rhs: Expr::Binary {
            op: BinaryOp::Add,
            lhs: Box::new(Expr::Signal {
                id: r_late,
                width: 16,
            }),
            rhs: Box::new(Expr::Const(BitConst::from_u64(1, 16))),
            width: 16,
        },
    });

    let reset_stmts = vec![
        Stmt::Assign {
            lhs: LValue::Whole { signal: r_cross },
            rhs: Expr::Const(BitConst::zero(8)),
        },
        Stmt::Assign {
            lhs: LValue::Whole { signal: r_late },
            rhs: Expr::Const(BitConst::zero(16)),
        },
        Stmt::Assign {
            lhs: LValue::Whole { signal: r_slots },
            rhs: Expr::Const(BitConst::zero(4)),
        },
    ];

    let properties: Vec<IrProperty> = preds
        .iter()
        .map(|&pred| IrProperty {
            kind: PropertyKind::Assert,
            predicate: pred,
            clock: clk,
            reset: Some(rst),
            message: "negated skip live slot check".to_string(),
            loc: IrLoc {
                file: "test.neo".to_string(),
                line: 1,
                col: 1,
            },
        })
        .collect();

    let dyn_t = IrTiming::Dynamic {
        clock: "clk".to_string(),
    };
    let mut sig_timings = BTreeMap::new();
    sig_timings.insert(clk, IrTiming::Constant);
    for i in 1..=20u32 {
        sig_timings.insert(SignalId(i), dyn_t.clone());
    }
    let mut module_timing = BTreeMap::new();
    module_timing.insert(
        ModuleId(0),
        IrModuleTiming {
            signal_timings: sig_timings,
            instance_bindings: BTreeMap::new(),
            clocks: vec![IrClockMeta {
                clock_port: "clk".to_string(),
                reset_port: Some("rst".to_string()),
                reset_kind: Some(IrResetKind::Sync),
                reset_active_low: false,
            }],
        },
    );

    let sig_def = |id, name: &str, kind, width, hw_type| IrSignal {
        id,
        name: name.to_string(),
        kind,
        width,
        hw_type,
    };
    let design = IrDesign {
        schema_version: IR_SCHEMA_VERSION,
        top_modules: vec![ModuleId(0)],
        modules: vec![IrModule {
            id: ModuleId(0),
            name: "Top".to_string(),
            source_name: "Top".to_string(),
            is_top: true,
            ports: vec![
                IrPort { signal: clk, name: "clk".to_string(), dir: PortDir::Input },
                IrPort { signal: rst, name: "rst".to_string(), dir: PortDir::Input },
                IrPort { signal: en0, name: "en0".to_string(), dir: PortDir::Input },
                IrPort { signal: en1, name: "en1".to_string(), dir: PortDir::Input },
                IrPort { signal: idx, name: "idx".to_string(), dir: PortDir::Input },
                IrPort { signal: skip, name: "skip".to_string(), dir: PortDir::Input },
                IrPort { signal: din, name: "din".to_string(), dir: PortDir::Input },
                IrPort { signal: out_slots, name: "out_slots".to_string(), dir: PortDir::Output },
                IrPort { signal: out_cross, name: "out_cross".to_string(), dir: PortDir::Output },
                IrPort { signal: out_late, name: "out_late".to_string(), dir: PortDir::Output },
            ],
            interfaces: vec![],
            signals: vec![
                sig_def(clk, "clk", SignalKind::PortInput, 1, HwType::Clock),
                sig_def(rst, "rst", SignalKind::PortInput, 1, HwType::Bits { width: 1 }),
                sig_def(en0, "en0", SignalKind::PortInput, 1, HwType::Bits { width: 1 }),
                sig_def(en1, "en1", SignalKind::PortInput, 1, HwType::Bits { width: 1 }),
                sig_def(idx, "idx", SignalKind::PortInput, 2, HwType::Bits { width: 2 }),
                sig_def(skip, "skip", SignalKind::PortInput, 4, HwType::Bits { width: 4 }),
                sig_def(din, "din", SignalKind::PortInput, 8, HwType::Bits { width: 8 }),
                sig_def(r_cross, "r_cross", SignalKind::Reg, 8, HwType::Bits { width: 8 }),
                sig_def(r_late, "r_late", SignalKind::Reg, 16, HwType::Bits { width: 16 }),
                sig_def(r_slots, "r_slots", SignalKind::Reg, 4, HwType::Bits { width: 4 }),
                sig_def(w_slots[0], "w_slot0", SignalKind::Wire, 1, HwType::Bits { width: 1 }),
                sig_def(w_slots[1], "w_slot1", SignalKind::Wire, 1, HwType::Bits { width: 1 }),
                sig_def(w_slots[2], "w_slot2", SignalKind::Wire, 1, HwType::Bits { width: 1 }),
                sig_def(w_slots[3], "w_slot3", SignalKind::Wire, 1, HwType::Bits { width: 1 }),
                sig_def(preds[0], "pred0", SignalKind::Wire, 1, HwType::Bits { width: 1 }),
                sig_def(preds[1], "pred1", SignalKind::Wire, 1, HwType::Bits { width: 1 }),
                sig_def(preds[2], "pred2", SignalKind::Wire, 1, HwType::Bits { width: 1 }),
                sig_def(preds[3], "pred3", SignalKind::Wire, 1, HwType::Bits { width: 1 }),
                sig_def(out_slots, "out_slots", SignalKind::PortOutput, 4, HwType::Bits { width: 4 }),
                sig_def(out_cross, "out_cross", SignalKind::PortOutput, 8, HwType::Bits { width: 8 }),
                sig_def(out_late, "out_late", SignalKind::PortOutput, 8, HwType::Bits { width: 8 }),
            ],
            instances: vec![],
            assigns,
            comb_blocks,
            seq_blocks: vec![IrSeqBlock {
                name: None,
                clock: clk,
                edge: ClockEdge::Posedge,
                reset: Some(IrReset {
                    signal: rst,
                    kind: IrResetKind::Sync,
                    stmts: reset_stmts,
                }),
                stmts: seq_stmts,
            }],
            properties,
            implementation: Default::default(),
        }],
        module_locs: BTreeMap::new(),
        module_timing,
        module_debug: Default::default(),
    };
    verify_design(&design).expect("verify_design");

    let fast_hpp = emit_sim(
        &design,
        &SimOptions {
            fuse_pipelines: true,
            class_name: Some("FastSim".to_string()),
            enable_trace: false,
            ..SimOptions::default()
        },
    )
    .expect("emit fast");
    let ref_hpp = emit_sim(
        &design,
        &SimOptions {
            fuse_pipelines: false,
            class_name: Some("RefSim".to_string()),
            enable_trace: false,
            ..SimOptions::default()
        },
    )
    .expect("emit ref");

    assert_eq!(
        fast_hpp.matches("negated skip live slot check").count(),
        2,
        "expected negated-skip assertions to fold into 1 check per driver (step + run):\n{fast_hpp}"
    );
    assert!(
        !fast_hpp.contains("_old_r_late"),
        "expected late-written r_late NOT to be shadowed:\n{fast_hpp}"
    );
    assert!(
        !fast_hpp.contains("w_w_slot0"),
        "expected position-aware seq_opt to fold w_slot loop:\n{fast_hpp}"
    );

    let harness = r#"
#include "Fast.sim.hpp"
#include "Ref.sim.hpp"
#include <cstdint>
#include <cstdio>

int main() {
  FastSim fast;
  RefSim ref;
  fast.neo_capture_assertions = ref.neo_capture_assertions = true;
  fast.step_reset();
  ref.step_reset();

  // Phase 1: run 32 cycles with assertions suppressed (either en1==0 or skip bit set).
  for (uint32_t c = 0; c < 32; ++c) {
    uint8_t idx = uint8_t(c & 3u);
    uint8_t en0 = uint8_t((c >> 1) & 1u);
    uint8_t en1 = uint8_t(c & 1u);
    uint8_t din = uint8_t((c * 17u + 3u) | 1u); // odd when din updates r_cross, suppressed via skip!
    uint8_t skip = uint8_t(1u << idx);
    fast.en0 = ref.en0 = en0;
    fast.en1 = ref.en1 = en1;
    fast.idx = ref.idx = idx;
    fast.skip_ = ref.skip_ = skip;
    fast.din = ref.din = din;
    fast.step();
    ref.step();
    if (fast.neo_assertion_failure || ref.neo_assertion_failure) {
      std::fprintf(stderr, "Unexpected assertion failure at c=%u\n", c);
      return 1;
    }
    if (fast.out_slots != ref.out_slots || fast.out_cross != ref.out_cross ||
        fast.out_late != ref.out_late) {
      std::fprintf(stderr, "State mismatch at c=%u\n", c);
      return 1;
    }
  }

  // Phase 2: unskip slot 2 while r_cross is odd (bit 0 == 1) -> assertion must fire identically.
  fast.en0 = ref.en0 = 0;
  fast.en1 = ref.en1 = 1;
  fast.idx = ref.idx = 2;
  fast.skip_ = ref.skip_ = 0;
  fast.step();
  ref.step();
  if (!fast.neo_assertion_failure || !ref.neo_assertion_failure) {
    std::fprintf(stderr, "Expected assertion failure when unskipped (fast=%d ref=%d)\n",
                 fast.neo_assertion_failure != nullptr,
                 ref.neo_assertion_failure != nullptr);
    return 1;
  }
  return 0;
}
"#;
    compile_and_run_diff_cpp("negskip_assert_late_seq", &fast_hpp, &ref_hpp, harness);
}

#[test]
fn write_masked_bytes_mem_widths_equiv() {
    let src = r#"
module MaskedRam(bytes: UInt, clk: Clock)
where bytes >= 1 {
  input raddr(Dynamic(clk)): Array(Bits(2), 1);
  output rdata(Dynamic(clk)): Array(Bits(8 * bytes), 1);
  input waddr(Dynamic(clk)): Array(Bits(2), 1);
  input wdata(Dynamic(clk)): Array(Bits(8 * bytes), 1);
  input wmask(Dynamic(clk)): Array(Bits(bytes), 1);
} {
  memory(clk, 4, true, 0);
}

@top module Top(clk: Clock(reset: sync)) {
  input raddr(Dynamic(clk)): Bits(2);
  input waddr(Dynamic(clk)): Bits(2);
  input d32(Dynamic(clk)): Bits(32);
  input m32(Dynamic(clk)): Bits(4);
  input d128(Dynamic(clk)): Bits(128);
  input m128(Dynamic(clk)): Bits(16);
  input d256(Dynamic(clk)): Bits(256);
  input m256(Dynamic(clk)): Bits(32);
  output q32(Dynamic(clk)): Bits(32);
  output q128(Dynamic(clk)): Bits(128);
  output q256(Dynamic(clk)): Bits(256);
} {
  mod ram32 = MaskedRam(4, clk);
  mod ram128 = MaskedRam(16, clk);
  mod ram256 = MaskedRam(32, clk);
  comb {
    ram32.raddr[0] = raddr;
    ram32.waddr[0] = waddr;
    ram32.wdata[0] = d32;
    ram32.wmask[0] = m32;

    ram128.raddr[0] = raddr;
    ram128.waddr[0] = waddr;
    ram128.wdata[0] = d128;
    ram128.wmask[0] = m128;

    ram256.raddr[0] = raddr;
    ram256.waddr[0] = waddr;
    ram256.wdata[0] = d256;
    ram256.wmask[0] = m256;
  }
  assign {
    q32 = ram32.rdata[0];
    q128 = ram128.rdata[0];
    q256 = ram256.rdata[0];
  }
}
"#;

    let fast_hpp = emit_from_neo(
        src,
        SimOptions {
            fuse_pipelines: true,
            class_name: Some("FastSim".to_string()),
            enable_trace: false,
            ..SimOptions::default()
        },
    );
    let ref_hpp = emit_from_neo(
        src,
        SimOptions {
            fuse_pipelines: false,
            class_name: Some("RefSim".to_string()),
            enable_trace: false,
            ..SimOptions::default()
        },
    );

    assert!(
        fast_hpp.contains("neo_sim::write_masked_bytes<32>("),
        "expected write_masked_bytes<32>:\n{fast_hpp}"
    );
    assert!(
        fast_hpp.contains("neo_sim::write_masked_bytes<128>("),
        "expected write_masked_bytes<128>:\n{fast_hpp}"
    );
    assert!(
        fast_hpp.contains("neo_sim::write_masked_bytes<256>("),
        "expected write_masked_bytes<256>:\n{fast_hpp}"
    );

    let harness = r#"
#include "Fast.sim.hpp"
#include "Ref.sim.hpp"
#include <cstdint>
#include <cstdio>

static neo_sim::u128_t mk128(uint64_t hi, uint64_t lo) {
  return (neo_sim::u128_t(hi) << 64) | lo;
}

static neo_sim::BitVec<256> mk256(uint64_t w0, uint64_t w1, uint64_t w2, uint64_t w3) {
  return neo_sim::BitVec<256>::from_words({w0, w1, w2, w3});
}

int main() {
  FastSim fast;
  RefSim ref;

  // Exercise full-word, partial-byte, alternating-byte, and single-byte writes across 4 rows.
  for (uint32_t c = 0; c < 32; ++c) {
    uint8_t wa = uint8_t(c & 3u);
    uint8_t ra = uint8_t((c + 3u) & 3u);
    uint32_t d32 = 0x11223344u ^ (c * 0x01030507u);
    uint8_t m32 = (c % 5 == 0) ? 0xFu : uint8_t((1u << (c & 3u)) | ((c & 1u) ? 0xAu : 0u));
    neo_sim::u128_t d128 = mk128(0xAAAABBBBCCCCDDDDULL + c, 0x0123456789ABCDEFULL ^ c);
    uint16_t m128 = (c % 6 == 0) ? 0xFFFFu : uint16_t(0x00FFu ^ (c * 0x1357u));
    neo_sim::BitVec<256> d256 = mk256(0x1000ULL + c, 0x2000ULL + c, 0x3000ULL + c, 0x4000ULL + c);
    uint32_t m256 = (c % 7 == 0) ? 0xFFFFFFFFu : (0x01020408u ^ (c * 0x01010101u));

    fast.raddr = ref.raddr = ra;
    fast.waddr = ref.waddr = wa;
    fast.d32 = ref.d32 = d32;
    fast.m32 = ref.m32 = m32;
    fast.d128 = ref.d128 = d128;
    fast.m128 = ref.m128 = m128;
    fast.d256 = ref.d256 = d256;
    fast.m256 = ref.m256 = m256;

    fast.step();
    ref.step();
    if (fast.q32 != ref.q32 || fast.q128 != ref.q128 || fast.q256 != ref.q256) {
      std::fprintf(stderr, "Memory masked write mismatch at c=%u\n", c);
      return 1;
    }
  }
  return 0;
}
"#;
    compile_and_run_diff_cpp("write_masked_bytes_widths", &fast_hpp, &ref_hpp, harness);
}

#[test]
fn long_300_else_if_chain_simulates_accurately() {
    use std::fmt::Write;

    let mut src = String::from(
        "@top module Top(clk: Clock(reset: sync)) {\n  input sel(Dynamic(clk)): Int(10);\n  output y_expr(Dynamic(clk)): Int(10);\n  output y_comb(Dynamic(clk)): Int(10);\n  output y_seq(Dynamic(clk)): Int(10);\n} {\n  let t = Dynamic(clk);\n  reg r(t): Int(10) = 0;\n  assign y_expr = ",
    );
    for i in 0..300 {
        let _ = write!(src, "if sel == {i}#10 {{ {}#10 }} else ", (i * 2 + 1) & 1023);
    }
    src.push_str("{ 1000#10 };\n  comb {\n    ");
    for i in 0..300 {
        let _ = write!(src, "if sel == {i}#10 {{ y_comb = {}#10; }} else ", (i * 3 + 5) & 1023);
    }
    src.push_str("{ y_comb = 777#10; };\n  }\n  seq clk {\n    ");
    for i in 0..300 {
        let _ = write!(src, "if sel == {i}#10 {{ r = {}#10; }} else ", (i + 17) & 1023);
    }
    src.push_str("{ r = 888#10; };\n  }\n  assign y_seq = r;\n}\n");

    let hpp = emit_from_neo(&src, SimOptions::default());
    let harness = r#"
#include "dut.sim.hpp"
#include <cstdint>
#include <cstdio>

int main() {
  TopSim dut;
  dut.step_reset();
  const uint16_t sels[] = {0, 1, 149, 298, 299, 300, 511};
  for (uint16_t s : sels) {
    dut.sel = s;
    dut.step();
    uint16_t exp_expr = (s < 300) ? uint16_t((s * 2 + 1) & 1023) : 1000;
    uint16_t exp_comb = (s < 300) ? uint16_t((s * 3 + 5) & 1023) : 777;
    uint16_t exp_seq  = (s < 300) ? uint16_t((s + 17) & 1023) : 888;
    if (dut.y_expr != exp_expr || dut.y_comb != exp_comb || dut.y_seq != exp_seq) {
      std::fprintf(stderr, "Mismatch at sel=%u: expr=%u/%u comb=%u/%u seq=%u/%u\n",
                   s, dut.y_expr, exp_expr, dut.y_comb, exp_comb, dut.y_seq, exp_seq);
      return 1;
    }
  }
  return 0;
}
"#;
    compile_and_run_cpp("long_300_else_if", &hpp, harness);
}

#[test]
fn decoded_256_slot_seq_array_write_uses_set_array_strided() {
    let src = r#"
@top module Top(clk: Clock(reset: sync)) {
  input wr_en(Dynamic(clk));
  input wr_idx(Dynamic(clk)): Int(8);
  input rd_idx(Dynamic(clk)): Int(8);
  input wr_val(Dynamic(clk)): Bits(16);
  output rd_val(Dynamic(clk)): Bits(16);
} {
  let t = Dynamic(clk);
  reg mem(t): Array(Bits(16), 256) = 0;
  assign rd_val = mem.select(rd_idx);
  for i in 0..256 {
    seq clk {
      if wr_en && (wr_idx == i.toInt(8)) {
        mem[i] = wr_val;
      };
    }
  }
}
"#;

    let hpp = emit_from_neo(src, SimOptions::default());
    assert!(
        hpp.contains("neo_sim::set_array_strided"),
        "expected lifted SingleIndex set_array_strided for 256-slot array:\n{}",
        &hpp[..hpp.len().min(4096)]
    );

    let harness = r#"
#include "dut.sim.hpp"
#include <cstdint>
#include <cstdio>

int main() {
  TopSim dut;
  dut.wr_en = 0;
  dut.wr_idx = 0;
  dut.rd_idx = 0;
  dut.wr_val = 0;
  dut.step_reset();

  for (uint32_t i = 0; i < 256; ++i) {
    dut.wr_en = 1;
    dut.wr_idx = static_cast<uint8_t>(i);
    dut.wr_val = static_cast<uint16_t>(0xA000u ^ (i * 0x0103u));
    dut.rd_idx = static_cast<uint8_t>((i + 255u) & 255u);
    dut.step();
    if (i > 0) {
      uint16_t prev_exp = static_cast<uint16_t>(0xA000u ^ ((i - 1u) * 0x0103u));
      if (dut.rd_val != prev_exp) {
        std::fprintf(stderr, "Mismatch after write i=%u: got=0x%04x exp=0x%04x\n",
                     i, dut.rd_val, prev_exp);
        return 1;
      }
    }
  }

  dut.wr_en = 0;
  dut.wr_idx = 42;
  dut.wr_val = 0xFFFF;
  for (uint32_t i = 0; i < 256; ++i) {
    dut.rd_idx = static_cast<uint8_t>(i);
    dut.eval_comb();
    uint16_t exp = static_cast<uint16_t>(0xA000u ^ (i * 0x0103u));
    if (dut.rd_val != exp) {
      std::fprintf(stderr, "Readback mismatch at i=%u: got=0x%04x exp=0x%04x\n",
                   i, dut.rd_val, exp);
      return 1;
    }
  }
  return 0;
}
"#;
    compile_and_run_cpp("decoded_256_array_write", &hpp, harness);
}

#[test]
fn massive_comb_block_independent_and_waw_war_exact() {
    use std::fmt::Write;

    let mut src = String::from(
        "@top module Top(clk: Clock(reset: sync)) {\n\
           input en0(Dynamic(clk)): Bits(64);\n\
           input en1(Dynamic(clk)): Bits(64);\n\
           input x(Dynamic(clk)): Bits(16);\n\
           output out_indep(Dynamic(clk)): Bits(16);\n\
           output out_waw(Dynamic(clk)): Bits(16);\n\
           output out_war_src(Dynamic(clk)): Bits(16);\n\
           output out_war_dst(Dynamic(clk)): Bits(8);\n\
         } {\n\
           let t = Dynamic(clk);\n",
    );
    for i in 0..128 {
        let _ = writeln!(src, "  logic w_{i}(t): Bits(16);");
    }
    src.push_str(
        "  logic out_waw_tmp(t): Bits(16);\n\
           logic war_dst(t): Bits(8);\n\
           comb {\n",
    );
    for i in 0..128 {
        let en = if i < 64 { "en0" } else { "en1" };
        let bit = i % 64;
        let _ = writeln!(
            src,
            "    if ({en}{{{bit}}}) {{ w_{i} = x ^ {}#16; }} else {{ w_{i} = {}#16; }};",
            (i * 13 + 7) & 0xFFFF,
            (i * 5 + 3) & 0xFFFF
        );
    }
    src.push_str(
        "    out_waw_tmp{7:0} = x{7:0} ^ 0x5A#8;\n\
           war_dst = out_waw_tmp{7:0} ^ 0x3C#8;\n\
           out_waw_tmp{15:8} = (en0{0} ? w_0{15:8} : 0xA5#8) ^ x{15:8};\n",
    );
    src.push_str("    out_indep = ");
    for i in 0..128 {
        if i > 0 {
            src.push_str(" ^ ");
        }
        let _ = write!(src, "w_{i}");
    }
    src.push_str(
        ";\n\
           out_waw = out_waw_tmp;\n\
           out_war_src = out_waw_tmp ^ 0x00FF#16;\n\
           out_war_dst = war_dst ^ 0x11#8;\n\
         }\n\
         }\n",
    );

    let hpp = emit_from_neo(&src, SimOptions::default());
    let harness = r#"
#include "dut.sim.hpp"
#include <cstdint>
#include <cstdio>

int main() {
  TopSim dut;
  for (uint32_t c = 0; c < 32; ++c) {
    uint64_t e0 = 0x0123456789ABCDEFULL ^ (uint64_t(c) * 0x1020304050607081ULL);
    uint64_t e1 = 0xFEDCBA9876543210ULL ^ (uint64_t(c) * 0x0F0E0D0C0B0A0908ULL);
    uint16_t x = static_cast<uint16_t>((c * 0x3D1u) ^ 0x55A3u);
    dut.en0 = e0;
    dut.en1 = e1;
    dut.x = x;
    dut.eval_comb();

    uint16_t exp_indep = 0;
    uint16_t w0 = 0;
    for (uint32_t i = 0; i < 128; ++i) {
      uint64_t word = (i < 64) ? e0 : e1;
      bool bit = ((word >> (i % 64)) & 1ULL) != 0;
      uint16_t wi = bit ? static_cast<uint16_t>(x ^ ((i * 13u + 7u) & 0xFFFFu))
                        : static_cast<uint16_t>((i * 5u + 3u) & 0xFFFFu);
      exp_indep ^= wi;
      if (i == 0) w0 = wi;
    }
    uint8_t lo = static_cast<uint8_t>((x & 0xFFu) ^ 0x5Au);
    uint8_t war_d = static_cast<uint8_t>(lo ^ 0x3Cu);
    uint8_t hi = static_cast<uint8_t>((((e0 & 1ULL) ? (w0 >> 8) : 0xA5u) ^ (x >> 8)) & 0xFFu);
    uint16_t exp_waw = static_cast<uint16_t>((uint16_t(hi) << 8) | lo);
    uint16_t exp_war_src = static_cast<uint16_t>(exp_waw ^ 0x00FFu);
    uint8_t exp_war_dst = static_cast<uint8_t>(war_d ^ 0x11u);

    if (dut.out_indep != exp_indep || dut.out_waw != exp_waw ||
        dut.out_war_src != exp_war_src || dut.out_war_dst != exp_war_dst) {
      std::fprintf(stderr, "Mismatch at c=%u: indep=%x/%x waw=%x/%x src=%x/%x dst=%x/%x\n",
                   c, dut.out_indep, exp_indep, dut.out_waw, exp_waw,
                   dut.out_war_src, exp_war_src, dut.out_war_dst, exp_war_dst);
      return 1;
    }
  }
  return 0;
}
"#;
    compile_and_run_cpp("massive_comb_waw_war", &hpp, harness);
}

#[test]
fn scalarized_disjoint_slices_and_outlined_submodule_equiv() {
    let src = r#"
module SmallRam(clk: Clock) {
  input raddr(Dynamic(clk)): Array(Bits(4), 1);
  output rdata(Dynamic(clk)): Array(Bits(32), 1);
  input waddr(Dynamic(clk)): Array(Bits(4), 1);
  input wdata(Dynamic(clk)): Array(Bits(32), 1);
  input wmask(Dynamic(clk)): Array(Bits(4), 1);
} {
  memory(clk, 16, true, 0);
}

module BigTile(clk: Clock) where clk.hasReset {
  input en(Dynamic(clk));
  input op(Dynamic(clk)): Bits(2);
  input x(Dynamic(clk)): Int(32);
  input y(Dynamic(clk)): Int(32);
  output out(Dynamic(clk)): Int(32);
} {
  let d = Dynamic(clk);
  reg acc(d): Int(32) = 1#32;
  reg tag(d): Int(32) = 0#32;
  mod mem = SmallRam(clk);
  logic prod(d): Int(32) = (x ^ 0xA5A5#32) + y;
  logic mix(d): Int(32) = if op == 0#2 { prod ^ acc } else if op == 1#2 { prod + tag } else { acc - y };
  assign mem.raddr[0] = (x{3:0}).castTo(Bits(4));
  assign mem.waddr[0] = (y{3:0}).castTo(Bits(4));
  assign mem.wdata[0] = mix.castTo(Bits(32));
  assign mem.wmask[0] = if en { 0xF#4 } else { 0#4 };
  seq clk {
    if en {
      acc = mix ^ mem.rdata[0].asInt();
      tag = tag + 1#32;
    };
  }
  assign out = acc ^ mem.rdata[0].asInt();
}

@top module Top(clk: Clock(reset: sync)) {
  input en(Dynamic(clk));
  input op(Dynamic(clk)): Bits(2);
  input x(Dynamic(clk)): Int(32);
  input y(Dynamic(clk)): Int(32);
  output sum_out(Dynamic(clk)): Int(32);
  output tap_out(Dynamic(clk)): Int(32);
} {
  let d = Dynamic(clk);
  logic outs(d): Array(Int(32), 16);
  for i in 0..16 {
    mod tile = BigTile(clk);
    assign tile.en = en;
    assign tile.op = op;
    assign tile.x = x + i.toInt(32);
    assign tile.y = y ^ (i * 17).toInt(32);
    assign outs[i] = tile.out;
  }
  assign sum_out = outs[0] + outs[1] + outs[5] + outs[11] + outs[15];
  assign tap_out = outs[7] ^ outs[12];
}
"#;

    let fast_hpp = emit_from_neo(
        src,
        SimOptions {
            fuse_pipelines: true,
            class_name: Some("FastSim".to_string()),
            enable_trace: false,
            ..SimOptions::default()
        },
    );
    let ref_hpp = emit_from_neo(
        src,
        SimOptions {
            fuse_pipelines: false,
            class_name: Some("RefSim".to_string()),
            enable_trace: true,
            ..SimOptions::default()
        },
    );

    assert!(
        !fast_hpp.contains("BitVec<512>"),
        "expected scalarization to eliminate BitVec<512> packed outs:\n{}",
        &fast_hpp[..fast_hpp.len().min(6000)]
    );
    assert!(
        ref_hpp.contains("BitVec<512>"),
        "expected ref_hpp (traced) to keep unscalarized BitVec<512>"
    );
    assert!(
        fast_hpp.contains("struct _SubMod_0_"),
        "expected outlined _SubMod_0_ template struct in fast header"
    );
    assert!(
        fast_hpp.contains("_SubMod_0_ sub_0_[16];"),
        "expected 16-element _SubMod_0_ array in TopSim"
    );

    let harness = r#"
#include "Fast.sim.hpp"
#include "Ref.sim.hpp"
#include <cstdint>
#include <cstdio>

int main() {
  FastSim fast;
  RefSim ref;
  fast.en = 0; fast.op = 0; fast.x = 0; fast.y = 0;
  ref.en = 0; ref.op = 0; ref.x = 0; ref.y = 0;
  fast.step_reset();
  ref.step_reset();
  fast.eval_comb();
  ref.eval_comb();
  if (fast.sum_out != ref.sum_out || fast.tap_out != ref.tap_out) {
    std::fprintf(stderr, "Reset mismatch: sum=%d/%d tap=%d/%d\n",
                 fast.sum_out, ref.sum_out, fast.tap_out, ref.tap_out);
    return 1;
  }

  for (uint32_t cyc = 0; cyc < 48; ++cyc) {
    uint8_t en = (cyc % 5 != 0) ? 1 : 0;
    uint8_t op = uint8_t(cyc & 3u);
    int32_t x = int32_t(0x13572468u ^ (cyc * 0x01010103u));
    int32_t y = int32_t(0x00246813u + (cyc * 0x00010305u));
    fast.en = ref.en = en;
    fast.op = ref.op = op;
    fast.x = ref.x = x;
    fast.y = ref.y = y;
    fast.eval_comb();
    ref.eval_comb();
    if (fast.sum_out != ref.sum_out || fast.tap_out != ref.tap_out) {
      std::fprintf(stderr, "Pre-edge mismatch at cyc=%u: sum=%d/%d tap=%d/%d\n",
                   cyc, fast.sum_out, ref.sum_out, fast.tap_out, ref.tap_out);
      return 1;
    }
    fast.step();
    ref.step();
    if (fast.sum_out != ref.sum_out || fast.tap_out != ref.tap_out) {
      std::fprintf(stderr, "Post-edge mismatch at cyc=%u: sum=%d/%d tap=%d/%d\n",
                   cyc, fast.sum_out, ref.sum_out, fast.tap_out, ref.tap_out);
      return 1;
    }
  }
  return 0;
}
"#;
    compile_and_run_diff_cpp("scalarized_and_submod_16", &fast_hpp, &ref_hpp, harness);
}

#[test]
fn outlined_mealy_async_reset_submodule_equiv() {
    let src = r#"
module MealyTile(clk: Clock) where clk.hasReset {
  input en(Dynamic(clk));
  input mode(Dynamic(clk)): Bits(2);
  input din(Dynamic(clk)): Int(32);
  output q_out(Dynamic(clk)): Int(32);
  output mealy_out(Dynamic(clk)): Int(32);
} {
  let d = Dynamic(clk);
  reg q0(d): Int(32) = 0x10203040#32;
  reg q1(d): Int(32) = 0x05060708#32;
  reg q2(d): Int(32) = 0x11223344#32;
  logic k0(d): Int(32) = din ^ 0x5A5A5A5A#32;
  logic k1(d): Int(32) = if mode == 0#2 { q0 + k0 } else if mode == 1#2 { q1 ^ din } else { q2 - k0 };
  logic k2(d): Int(32) = (k1 + (q0 & 0xFFFF#32)) ^ q2;
  comb {
    q_out = (q0 ^ q1) + q2;
    if mode == 0#2 {
      mealy_out = (din + q0) ^ q1;
    } else {
      mealy_out = (din ^ q2) + q0;
    };
  }
  seq clk {
    if en {
      q0 = k2;
      q1 = q0 + 7#32;
      q2 = q1 ^ k0;
    };
  }
}

@top module Top(clk: Clock(reset: async, active: high)) {
  input en(Dynamic(clk));
  input mode(Dynamic(clk)): Bits(2);
  input din(Dynamic(clk)): Int(32);
  output q_agg(Dynamic(clk)): Int(32);
  output mealy_agg(Dynamic(clk)): Int(32);
} {
  let d = Dynamic(clk);
  logic q_vec(d): Array(Int(32), 8);
  logic m_vec(d): Array(Int(32), 8);
  for i in 0..8 {
    mod tile = MealyTile(clk);
    assign tile.en = en;
    assign tile.mode = mode;
    assign tile.din = din + (i * 29).toInt(32);
    assign q_vec[i] = tile.q_out;
    assign m_vec[i] = tile.mealy_out;
  }
  assign q_agg = q_vec[0] ^ q_vec[2] ^ q_vec[5] ^ q_vec[7];
  assign mealy_agg = m_vec[1] + m_vec[3] + m_vec[4] + m_vec[6];
}
"#;

    let fast_hpp = emit_from_neo(
        src,
        SimOptions {
            fuse_pipelines: true,
            class_name: Some("FastSim".to_string()),
            enable_trace: false,
            ..SimOptions::default()
        },
    );
    let ref_hpp = emit_from_neo(
        src,
        SimOptions {
            fuse_pipelines: false,
            class_name: Some("RefSim".to_string()),
            enable_trace: true,
            ..SimOptions::default()
        },
    );

    assert!(
        fast_hpp.contains("struct _SubMod_0_"),
        "expected outlined _SubMod_0_ in Mealy async-reset header"
    );
    assert!(
        fast_hpp.contains("eval_state_out("),
        "expected StateOut method eval_state_out in _SubMod_0_"
    );
    assert!(
        fast_hpp.contains("eval_comb_out("),
        "expected CombOut method eval_comb_out in _SubMod_0_"
    );
    assert!(
        fast_hpp.contains("apply_async_reset("),
        "expected async reset method apply_async_reset in _SubMod_0_"
    );

    let harness = r#"
#include "Fast.sim.hpp"
#include "Ref.sim.hpp"
#include <cstdint>
#include <cstdio>

static int check(const char* phase, uint32_t cyc, const FastSim& f, const RefSim& r) {
  if (f.q_agg != r.q_agg || f.mealy_agg != r.mealy_agg) {
    std::fprintf(stderr, "Mismatch at %s cyc=%u: q=%d/%d mealy=%d/%d\n",
                 phase, cyc, f.q_agg, r.q_agg, f.mealy_agg, r.mealy_agg);
    return 1;
  }
  return 0;
}

int main() {
  FastSim fast;
  RefSim ref;
  fast.clk_rst = ref.clk_rst = 1;
  fast.apply_async_reset_clk();
  ref.apply_async_reset_clk();
  fast.en = ref.en = 1;
  fast.mode = ref.mode = 1;
  fast.din = ref.din = 0x12345;
  fast.eval_comb();
  ref.eval_comb();
  if (check("init_async", 0, fast, ref)) return 1;

  fast.step_reset();
  ref.step_reset();
  if (check("step_reset", 0, fast, ref)) return 1;

  fast.clk_rst = ref.clk_rst = 0;
  for (uint32_t cyc = 0; cyc < 20; ++cyc) {
    fast.en = ref.en = (cyc % 3 != 0) ? 1 : 0;
    fast.mode = ref.mode = uint8_t(cyc & 3u);
    fast.din = ref.din = int32_t(cyc * 0x01020304u + 17u);
    fast.eval_comb();
    ref.eval_comb();
    if (check("pre", cyc, fast, ref)) return 1;
    fast.step();
    ref.step();
    if (check("post", cyc, fast, ref)) return 1;

    if (cyc == 9) {
      fast.clk_rst = ref.clk_rst = 1;
      fast.apply_async_reset_clk();
      ref.apply_async_reset_clk();
      fast.din = ref.din = 0x7654321;
      fast.eval_comb();
      ref.eval_comb();
      if (check("mid_async", cyc, fast, ref)) return 1;
      fast.clk_rst = ref.clk_rst = 0;
    }
  }
  return 0;
}
"#;
    compile_and_run_diff_cpp("mealy_async_submod_8", &fast_hpp, &ref_hpp, harness);
}
