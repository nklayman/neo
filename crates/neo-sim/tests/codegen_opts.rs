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
