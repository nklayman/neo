//! Differential equivalence tests comparing `neo-sim` (reference, fused scalar,
//! AoS batch, and SoA SIMD batch) bit-for-bit against Verilator 5.032.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use neo_check::check_program;
use neo_diag::DiagnosticFormatter;
use neo_elab::elaborate;
use neo_ir::{IrDesign, verify_design};
use neo_sim::{BatchStrategy, SimOptions, SimReport, emit_sim_with_report};
use neo_sv::{SvOptions, emit_sv};
use neo_workspace::{MemorySourceProvider, PhysicalSourceProvider, Workspace};

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Self {
        let id = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let path = std::env::temp_dir().join(format!("neo_fast_sim_{prefix}_{pid}_{id}"));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }
    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn compile_source(source: &str) -> (IrDesign, String, String, String, SimReport) {
    let provider = MemorySourceProvider::new().with_file("/proj/src/main.neo", source);
    let mut ws = Workspace::new();
    let prog = ws
        .load_program(
            Path::new("/proj/src/main.neo"),
            Path::new("/proj/src"),
            &provider,
        )
        .expect("load_program");
    compile_loaded(&ws, &prog)
}

fn compile_file(path: &Path) -> (IrDesign, String, String, String, SimReport) {
    let provider = PhysicalSourceProvider;
    let mut ws = Workspace::new();
    let (_cfg, prog) = ws
        .load_project(path, &provider, None)
        .expect("load_project");
    compile_loaded(&ws, &prog)
}

fn compile_loaded(
    ws: &Workspace,
    prog: &neo_workspace::LoadedProgram,
) -> (IrDesign, String, String, String, SimReport) {
    let checked = check_program(prog);
    if checked.has_errors() {
        let fmt = DiagnosticFormatter::new(false);
        panic!(
            "check errors:\n{}",
            fmt.format_all(&checked.diagnostics, ws.source_db())
        );
    }
    let res = elaborate(prog, &checked);
    if !res.diagnostics.is_empty() || res.design.is_none() {
        let fmt = DiagnosticFormatter::new(false);
        panic!(
            "elab errors:\n{}",
            fmt.format_all(&res.diagnostics, ws.source_db())
        );
    }
    let design = res.design.unwrap();
    verify_design(&design).expect("verify_design");
    let sv = emit_sv(&design, &SvOptions::default());
    let (fused_hpp, report) = emit_sim_with_report(
        &design,
        &SimOptions {
            fuse_pipelines: true,
            class_name: Some("FusedSim".to_string()),
            enable_trace: false,
            ..SimOptions::default()
        },
    )
    .expect("emit_sim fused");
    let (ref_hpp, _) = emit_sim_with_report(
        &design,
        &SimOptions {
            fuse_pipelines: false,
            class_name: Some("RefSim".to_string()),
            enable_trace: false,
            ..SimOptions::default()
        },
    )
    .expect("emit_sim ref");
    (design, sv, fused_hpp, ref_hpp, report)
}

fn run_verilator_compare(
    tag: &str,
    top_module: &str,
    sv: &str,
    fused_hpp: &str,
    ref_hpp: &str,
    harness_cpp: &str,
) -> String {
    let dir = TempDir::new(tag);
    let sv_path = dir.path().join("dut.sv");
    let fused_path = dir.path().join("fused.sim.hpp");
    let ref_path = dir.path().join("ref.sim.hpp");
    let main_path = dir.path().join("main.cpp");
    let obj_dir = dir.path().join("obj");

    fs::write(&sv_path, sv).expect("write dut.sv");
    fs::write(&fused_path, fused_hpp).expect("write fused.sim.hpp");
    fs::write(&ref_path, ref_hpp).expect("write ref.sim.hpp");
    fs::write(&main_path, harness_cpp).expect("write main.cpp");

    let build = Command::new("verilator")
        .current_dir(dir.path())
        .arg("--cc")
        .arg("--exe")
        .arg("--build")
        .arg("-j")
        .arg("4")
        .arg("-O3")
        .arg("--x-initial")
        .arg("0")
        .arg("--x-assign")
        .arg("0")
        .arg("-Wno-DECLFILENAME")
        .arg("-Wno-UNUSEDSIGNAL")
        .arg("-Wno-WIDTHEXPAND")
        .arg("-Wno-WIDTHTRUNC")
        .arg("--Mdir")
        .arg(&obj_dir)
        .arg("--top-module")
        .arg(top_module)
        .arg("-CFLAGS")
        .arg(format!("-O3 -std=c++20 -I{}", dir.path().display()))
        .arg(&sv_path)
        .arg(&main_path)
        .output()
        .expect("run verilator");

    if !build.status.success() {
        panic!(
            "verilator build failed for {tag}:\n=== STDERR ===\n{}\n=== STDOUT ===\n{}\n=== FUSED HPP ===\n{}",
            String::from_utf8_lossy(&build.stderr),
            String::from_utf8_lossy(&build.stdout),
            fused_hpp,
        );
    }

    let exe = obj_dir.join(format!("V{top_module}"));
    let run = Command::new(&exe).output().expect("run compiled test");
    let stdout = String::from_utf8_lossy(&run.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&run.stderr).into_owned();
    if !run.status.success() {
        panic!(
            "equivalence binary failed for {tag} (status {:?}):\n=== STDERR ===\n{stderr}\n=== STDOUT ===\n{stdout}",
            run.status.code()
        );
    }
    stdout
}

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

#[test]
fn equiv_alu_pipeline_against_verilator() {
    let path = repo_root().join("examples/advanced/alu_pipeline/alu_pipeline.neo");
    let (_design, sv, fused_hpp, ref_hpp, report) = compile_file(&path);
    assert_eq!(report.num_clocks, 1);
    assert_eq!(report.fused_islands, 1);
    assert_eq!(report.max_fused_depth, 2);
    assert!(report.eliminated_regs >= 2);
    assert_eq!(
        report.batch_strategies[0].1,
        BatchStrategy::OpenLoopVectorized {
            island_id: 0,
            depth: 2
        }
    );

    let harness = r#"
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <vector>
#include "VTop.h"
#include "fused.sim.hpp"
#include "ref.sim.hpp"

static uint64_t xorshift64(uint64_t& s) {
  s ^= s << 13; s ^= s >> 7; s ^= s << 17; return s;
}

int main() {
  constexpr size_t N = 4096;
  VTop vtop;
  FusedSim fused;
  RefSim ref;

  // Check cycle 0 before any clock edge.
  vtop.t_clk = 0;
  vtop.req = 0;
  vtop.eval();
  if (vtop.resp != fused.resp || vtop.resp != ref.resp) {
    std::fprintf(stderr, "cycle 0 mismatch: v=%u f=%u r=%u\n",
                 (unsigned)vtop.resp, (unsigned)fused.resp, (unsigned)ref.resp);
    return 1;
  }

  std::vector<uint64_t> in_req(N);
  std::vector<FusedSim::Inputs> aos_in(N);
  std::vector<FusedSim::Outputs> aos_out(N);
  std::vector<uint32_t> soa_out(N);
  std::vector<uint32_t> v_out(N);
  uint64_t rng = 0x123456789abcdef0ULL;
  constexpr uint64_t REQ_MASK = (1ULL << 39) - 1;
  for (size_t i = 0; i < N; ++i) {
    in_req[i] = xorshift64(rng) & REQ_MASK;
    aos_in[i].req = in_req[i];
  }

  // Scalar step comparison (Verilator vs FusedSim vs RefSim)
  for (size_t i = 0; i < N; ++i) {
    vtop.req = in_req[i];
    vtop.t_clk = 0; vtop.eval();
    vtop.t_clk = 1; vtop.eval();
    v_out[i] = vtop.resp;

    fused.req = in_req[i];
    fused.step();

    ref.req = in_req[i];
    ref.step();

    if (fused.resp != v_out[i] || ref.resp != v_out[i]) {
      std::fprintf(stderr, "scalar mismatch at cycle %zu: v=%u f=%u r=%u\n",
                   i, (unsigned)v_out[i], (unsigned)fused.resp, (unsigned)ref.resp);
      return 1;
    }
  }

  // Batch AoS comparison (fresh instance, split into 2 batches + scalar tail!)
  FusedSim batch_aos;
  batch_aos.step_batch(aos_in.data(), aos_out.data(), 1000);
  batch_aos.step_batch(aos_in.data() + 1000, aos_out.data() + 1000, N - 1000);
  for (size_t i = 0; i < N; ++i) {
    if (aos_out[i].resp != v_out[i]) {
      std::fprintf(stderr, "batch AoS mismatch at cycle %zu: v=%u b=%u\n",
                   i, (unsigned)v_out[i], (unsigned)aos_out[i].resp);
      return 1;
    }
  }

  // Batch SoA comparison
  FusedSim batch_soa;
  batch_soa.step_batch_soa(in_req.data(), soa_out.data(), N);
  for (size_t i = 0; i < N; ++i) {
    if (soa_out[i] != v_out[i]) {
      std::fprintf(stderr, "batch SoA mismatch at cycle %zu: v=%u s=%u\n",
                   i, (unsigned)v_out[i], (unsigned)soa_out[i]);
      return 1;
    }
  }

  std::printf("OK alu_pipeline (%zu cycles)\n", N);
  return 0;
}
"#;

    let out = run_verilator_compare("alu_pipe", "Top", &sv, &fused_hpp, &ref_hpp, harness);
    assert!(out.contains("OK alu_pipeline"), "{out}");
}

#[test]
fn equiv_deep_16stage_pipeline_with_nonzero_warmup() {
    // 16-stage SingleCycle pipeline where every stage adds a non-zero constant and mixes bits,
    // rigorously testing the exact [R_0 .. R_15] initial warmup ring prefill!
    let src = r#"
module MixStage(k: UInt, t: Timing)
where k < 64 {
  input x(t): Int(32);
  input y(t): Int(32);
  output reg ox(t + 1): Int(32);
  output reg oy(t + 1): Int(32);
} {
  seq t.clock {
    logic c(t): Int(32) = ((k * 0x9e3779b9 + 0x1234567) % 0x100000000).toInt(32);
    logic mixed(t): Int(32) = (x + y + c) ^ ((x << 3#5) | (x >> 29#5));
    ox = mixed;
    oy = (y ^ (mixed >> 7#5)) + (k + 1).toInt(32);
  }
}

@top
module DeepPipe16(t: Timing) {
  input a(t): Int(32);
  input b(t): Int(32);
  output out_x(t + 16): Int(32);
  output out_y(t + 16): Int(32);
} {
  mod s0 = MixStage(0, t);
  mod s1 = MixStage(1, t + 1);
  mod s2 = MixStage(2, t + 2);
  mod s3 = MixStage(3, t + 3);
  mod s4 = MixStage(4, t + 4);
  mod s5 = MixStage(5, t + 5);
  mod s6 = MixStage(6, t + 6);
  mod s7 = MixStage(7, t + 7);
  mod s8 = MixStage(8, t + 8);
  mod s9 = MixStage(9, t + 9);
  mod s10 = MixStage(10, t + 10);
  mod s11 = MixStage(11, t + 11);
  mod s12 = MixStage(12, t + 12);
  mod s13 = MixStage(13, t + 13);
  mod s14 = MixStage(14, t + 14);
  mod s15 = MixStage(15, t + 15);

  assign {
    s0.x = a; s0.y = b;
    s1.x = s0.ox; s1.y = s0.oy;
    s2.x = s1.ox; s2.y = s1.oy;
    s3.x = s2.ox; s3.y = s2.oy;
    s4.x = s3.ox; s4.y = s3.oy;
    s5.x = s4.ox; s5.y = s4.oy;
    s6.x = s5.ox; s6.y = s5.oy;
    s7.x = s6.ox; s7.y = s6.oy;
    s8.x = s7.ox; s8.y = s7.oy;
    s9.x = s8.ox; s9.y = s8.oy;
    s10.x = s9.ox; s10.y = s9.oy;
    s11.x = s10.ox; s11.y = s10.oy;
    s12.x = s11.ox; s12.y = s11.oy;
    s13.x = s12.ox; s13.y = s12.oy;
    s14.x = s13.ox; s14.y = s13.oy;
    s15.x = s14.ox; s15.y = s14.oy;
    out_x = s15.ox;
    out_y = s15.oy;
  }
}
"#;
    let (_design, sv, fused_hpp, ref_hpp, report) = compile_source(src);
    assert_eq!(report.fused_islands, 1);
    assert_eq!(report.max_fused_depth, 16);
    assert_eq!(report.eliminated_regs, 30); // 15 intermediate stages * 2 regs each!
    assert_eq!(
        report.batch_strategies[0].1,
        BatchStrategy::OpenLoopVectorized {
            island_id: 0,
            depth: 16
        }
    );

    let harness = r#"
#include <cstdint>
#include <cstdio>
#include <vector>
#include "VDeepPipe16.h"
#include "fused.sim.hpp"
#include "ref.sim.hpp"

static uint32_t rng32(uint64_t& s) {
  s ^= s << 13; s ^= s >> 7; s ^= s << 17; return static_cast<uint32_t>(s);
}

int main() {
  constexpr size_t N = 2048;
  VDeepPipe16 vtop;
  FusedSim fused;
  RefSim ref;

  std::vector<uint32_t> va(N), vb(N), vx(N), vy(N), sx(N), sy(N);
  uint64_t rng = 0xdeadbeefcafebabeULL;
  for (size_t i = 0; i < N; ++i) {
    va[i] = rng32(rng);
    vb[i] = rng32(rng);
  }

  for (size_t i = 0; i < N; ++i) {
    vtop.a = va[i]; vtop.b = vb[i];
    vtop.t_clk = 0; vtop.eval();
    vtop.t_clk = 1; vtop.eval();
    vx[i] = vtop.out_x; vy[i] = vtop.out_y;

    fused.a = va[i]; fused.b = vb[i]; fused.step();
    ref.a = va[i]; ref.b = vb[i]; ref.step();

    if (fused.out_x != vx[i] || fused.out_y != vy[i] || ref.out_x != vx[i] || ref.out_y != vy[i]) {
      std::fprintf(stderr, "mismatch at cycle %zu: v=(%u,%u) f=(%u,%u) r=(%u,%u)\n",
                   i, vx[i], vy[i], fused.out_x, fused.out_y, ref.out_x, ref.out_y);
      return 1;
    }
  }

  // Test batch SoA split across arbitrary boundaries (including < 16 and > 16!)
  FusedSim batch;
  batch.step_batch_soa(va.data(), vb.data(), sx.data(), sy.data(), 7);
  batch.step_batch_soa(va.data() + 7, vb.data() + 7, sx.data() + 7, sy.data() + 7, 500);
  batch.step_batch_soa(va.data() + 507, vb.data() + 507, sx.data() + 507, sy.data() + 507, N - 507);
  for (size_t i = 0; i < N; ++i) {
    if (sx[i] != vx[i] || sy[i] != vy[i]) {
      std::fprintf(stderr, "batch SoA mismatch at cycle %zu: v=(%u,%u) b=(%u,%u)\n",
                   i, vx[i], vy[i], sx[i], sy[i]);
      return 1;
    }
  }

  std::printf("OK deep16 (%zu cycles)\n", N);
  return 0;
}
"#;
    let out = run_verilator_compare("deep16", "DeepPipe16", &sv, &fused_hpp, &ref_hpp, harness);
    assert!(out.contains("OK deep16"), "{out}");
}

#[test]
fn equiv_closed_loop_hybrid_fsm_and_8stage_pipeline() {
    // Closed-loop hybrid: Dynamic(clk) accumulator FSM feeds an 8-stage SingleCycle pipeline
    // instantiated via `Dynamic(clk)` and consumes its output back into the FSM!
    let src = r#"
module Stage(k: UInt, t: Timing)
where k < 64 {
  input x(t): Int(32);
  output reg y(t + 1): Int(32);
} {
  seq t.clock {
    logic c(t): Int(32) = (k * 0x1111111 + 3).toInt(32);
    y = ((x + c) ^ (x >> 5#5)) + (x << 2#5);
  }
}

module Pipe8(t: Timing) {
  input x(t): Int(32);
  output y(t + 8): Int(32);
} {
  mod s0 = Stage(0, t);
  mod s1 = Stage(1, t + 1);
  mod s2 = Stage(2, t + 2);
  mod s3 = Stage(3, t + 3);
  mod s4 = Stage(4, t + 4);
  mod s5 = Stage(5, t + 5);
  mod s6 = Stage(6, t + 6);
  mod s7 = Stage(7, t + 7);
  assign {
    s0.x = x;
    s1.x = s0.y;
    s2.x = s1.y;
    s3.x = s2.y;
    s4.x = s3.y;
    s5.x = s4.y;
    s6.x = s5.y;
    s7.x = s6.y;
    y = s7.y;
  }
}

@top
module HybridClosedLoop(clk: Clock(reset: sync)) {
  input din(Dynamic(clk)): Int(32);
  output acc_out(Dynamic(clk)): Int(32);
  output pipe_out(Dynamic(clk)): Int(32);
} {
  reg acc(Dynamic(clk)): Int(32) = 0#32;
  mod pipe = Pipe8(Dynamic(clk));

  assign pipe.x = acc ^ din;
  assign acc_out = acc;
  assign pipe_out = pipe.y;

  seq clk {
    acc = acc + pipe.y + din;
  }
}
"#;
    let (_design, sv, fused_hpp, ref_hpp, report) = compile_source(src);
    assert_eq!(report.fused_islands, 1);
    assert_eq!(report.max_fused_depth, 8);
    assert_eq!(report.eliminated_regs, 7);
    assert_eq!(
        report.batch_strategies[0].1,
        BatchStrategy::ClosedLoopSuperStep { k_min: 8 }
    );

    let harness = r#"
#include <cstdint>
#include <cstdio>
#include <vector>
#include "VHybridClosedLoop.h"
#include "fused.sim.hpp"
#include "ref.sim.hpp"

static uint32_t rng32(uint64_t& s) {
  s ^= s << 13; s ^= s >> 7; s ^= s << 17; return static_cast<uint32_t>(s);
}

int main() {
  constexpr size_t N = 2048;
  VHybridClosedLoop vtop;
  FusedSim fused, batch_sim;
  RefSim ref;

  std::vector<uint32_t> din(N), vacc(N), vpipe(N), bacc(N), bpipe(N);
  uint64_t rng = 0xfeedface12345678ULL;
  for (size_t i = 0; i < N; ++i) din[i] = rng32(rng);

  // First 5 cycles with sync reset asserted!
  for (size_t r = 0; r < 5; ++r) {
    vtop.clk_rst = 1; vtop.din = din[r];
    vtop.clk = 0; vtop.eval();
    vtop.clk = 1; vtop.eval();

    fused.clk_rst = 1; fused.din = din[r]; fused.step_checked();
    ref.clk_rst = 1; ref.din = din[r]; ref.step_checked();
    batch_sim.clk_rst = 1; batch_sim.din = din[r]; batch_sim.step_checked();

    if (fused.acc_out != vtop.acc_out || fused.pipe_out != vtop.pipe_out ||
        ref.acc_out != vtop.acc_out || ref.pipe_out != vtop.pipe_out) {
      std::fprintf(stderr, "reset cycle %zu mismatch: v=(%u,%u) f=(%u,%u) r=(%u,%u)\n",
                   r, vtop.acc_out, vtop.pipe_out, fused.acc_out, fused.pipe_out,
                   ref.acc_out, ref.pipe_out);
      return 1;
    }
  }
  vtop.clk_rst = 0; fused.clk_rst = 0; ref.clk_rst = 0; batch_sim.clk_rst = 0;

  // Run N steady-state cycles (including non-multiple-of-8 prefix to test head alignment!)
  for (size_t i = 0; i < N; ++i) {
    vtop.din = din[i];
    vtop.clk = 0; vtop.eval();
    vtop.clk = 1; vtop.eval();
    vacc[i] = vtop.acc_out;
    vpipe[i] = vtop.pipe_out;

    fused.din = din[i]; fused.step();
    ref.din = din[i]; ref.step();
    if (fused.acc_out != vacc[i] || fused.pipe_out != vpipe[i] ||
        ref.acc_out != vacc[i] || ref.pipe_out != vpipe[i]) {
      std::fprintf(stderr, "scalar cycle %zu mismatch: v=(%u,%u) f=(%u,%u) r=(%u,%u)\n",
                   i, vacc[i], vpipe[i], fused.acc_out, fused.pipe_out,
                   ref.acc_out, ref.pipe_out);
      return 1;
    }
  }

  // Test 8-lane closed-loop super-step batch SoA with misaligned split!
  batch_sim.step_batch_soa(din.data(), bacc.data(), bpipe.data(), 3);
  batch_sim.step_batch_soa(din.data() + 3, bacc.data() + 3, bpipe.data() + 3, N - 3);
  for (size_t i = 0; i < N; ++i) {
    if (bacc[i] != vacc[i] || bpipe[i] != vpipe[i]) {
      std::fprintf(stderr, "superstep mismatch at cycle %zu: v=(%u,%u) b=(%u,%u)\n",
                   i, vacc[i], vpipe[i], bacc[i], bpipe[i]);
      return 1;
    }
  }

  std::printf("OK hybrid_closed_loop (%zu cycles)\n", N);
  return 0;
}
"#;
    let out = run_verilator_compare(
        "hybrid_loop",
        "HybridClosedLoop",
        &sv,
        &fused_hpp,
        &ref_hpp,
        harness,
    );
    assert!(out.contains("OK hybrid_closed_loop"), "{out}");
}

/// Stallable pipelines (`if go { a = f(x); b = g(a); .. }`) fuse into a ring that rotates only
/// on enabled edges. Covers reset constants under a gate driven through a comb wire (open-loop
/// batch kernel), a gate that reads FSM state (scalar batch), and unreset stages that keep
/// advancing under their gate while the clock's reset is asserted.
#[test]
fn equiv_gated_pipelines_against_verilator() {
    // Each design is written three ways: an `if go` around the stages, a `seq` on the gated
    // clock `clk.gate(go)`, and a cycle-timed submodule instantiated on that clock.
    let if_form = r#"
@top
module TOP(clk: Clock(reset: sync)) {
  input en(Dynamic(clk));
  input hold(Dynamic(clk));
  input x(Dynamic(clk)): Int(32);
  output y(Dynamic(clk)): Int(32);
  output z(Dynamic(clk)): Int(8);
} {
  reg a(Dynamic(clk)): Int(32) INIT_A;
  reg b(Dynamic(clk)): Int(32) INIT_B;
  reg c(Dynamic(clk)): Int(32) INIT_C;
  reg d(Dynamic(clk)): Int(32) INIT_D;
  reg e(Dynamic(clk)): Int(32) INIT_E;
  KDECL
  logic go(Dynamic(clk)) = GATE;
  seq clk {
    COUNT
    if go {
      a = x * 3#32 + 1#32;
      b = (a ^ 0x5a5a5a5a#32) + a;
      c = b * b - 7#32;
      d = (c >> 3#5) ^ c;
      e = d + 0x1234#32;
    }
  }
  assign y = e;
  assign z = ZEXPR;
}
"#;
    let gate_form = r#"
@top
module TOP(clk: Clock(reset: sync)) {
  input en(Dynamic(clk));
  input hold(Dynamic(clk));
  input x(Dynamic(clk)): Int(32);
  output y(Dynamic(clk)): Int(32);
  output z(Dynamic(clk)): Int(8);
} {
  KDECL
  logic go(Dynamic(clk)) = GATE;
  let g = clk.gate(go);
  reg a(Dynamic(g)): Int(32) INIT_A;
  reg b(Dynamic(g)): Int(32) INIT_B;
  reg c(Dynamic(g)): Int(32) INIT_C;
  reg d(Dynamic(g)): Int(32) INIT_D;
  reg e(Dynamic(g)): Int(32) INIT_E;
  seq clk {
    COUNT
  }
  seq g {
    a = x * 3#32 + 1#32;
    b = (a ^ 0x5a5a5a5a#32) + a;
    c = b * b - 7#32;
    d = (c >> 3#5) ^ c;
    e = d + 0x1234#32;
  }
  assign y = e;
  assign z = ZEXPR;
}
"#;
    let submodule_form = r#"
module Stages(t: Timing) {
  input x(t): Int(32);
  output y(t + 5): Int(32);
} {
  reg a(t + 1): Int(32) INIT_A;
  reg b(t + 2): Int(32) INIT_B;
  reg c(t + 3): Int(32) INIT_C;
  reg d(t + 4): Int(32) INIT_D;
  reg e(t + 5): Int(32) INIT_E;
  seq t.clock {
    a = x * 3#32 + 1#32;
    b = (a ^ 0x5a5a5a5a#32) + a;
    c = b * b - 7#32;
    d = (c >> 3#5) ^ c;
    e = d + 0x1234#32;
  }
  assign y = e;
}

@top
module TOP(clk: Clock(reset: sync)) {
  input en(Dynamic(clk));
  input hold(Dynamic(clk));
  input x(Dynamic(clk)): Int(32);
  output y(Dynamic(clk)): Int(32);
  output z(Dynamic(clk)): Int(8);
} {
  KDECL
  logic go(Dynamic(clk)) = GATE;
  mod p = Stages(Dynamic(clk.gate(go)));
  assign p.x = x;
  seq clk {
    COUNT
  }
  assign y = p.y;
  assign z = ZEXPR;
}
"#;
    let counter = "reg k(Dynamic(clk)): Int(8) = 0#8;";
    let reset_inits = ["= 7#32", "= 1#32", "= 2#32", "= 3#32", "= 4#32"];
    let no_inits = ["noreset"; 5];
    let designs = [
        // (name, inits, gate, has counter, open-loop batch)
        ("GatedOpen", reset_inits, "en && !hold", false, true),
        (
            "GatedByState",
            reset_inits,
            "en && !hold && (k{1:0} != \"11\")",
            true,
            false,
        ),
        ("GatedNoReset", no_inits, "en && !hold", true, false),
    ];
    let forms = [("If", if_form), ("Clk", gate_form), ("Sub", submodule_form)];
    let mut traces: std::collections::HashMap<&str, String> = std::collections::HashMap::new();
    for (form, template) in forms {
        for (name, inits, gate, has_counter, open_loop) in designs {
            let top = format!("{name}{form}");
            let top = top.as_str();
            let zexpr = match (has_counter, form) {
                (true, _) => "k",
                (false, "Sub") => "p.y{7:0}.asInt()",
                (false, _) => "e{7:0}.asInt()",
            };
            let mut src = template
                .replace("TOP", top)
                .replace("GATE", gate)
                .replace("KDECL", if has_counter { counter } else { "" })
                .replace("COUNT", if has_counter { "k = k + 1#8;" } else { "" })
                .replace("ZEXPR", zexpr);
            for (name, init) in ["INIT_A", "INIT_B", "INIT_C", "INIT_D", "INIT_E"]
                .iter()
                .zip(inits)
            {
                src = src.replace(name, init);
            }
            let (_design, sv, fused_hpp, ref_hpp, report) = compile_source(&src);
            assert_eq!(report.fused_islands, 1, "{top}");
            assert_eq!(report.eliminated_regs, 4, "{top}");
            assert_eq!(
                report.batch_strategies[0].1,
                if open_loop {
                    BatchStrategy::OpenLoopVectorized {
                        island_id: 0,
                        depth: 5,
                    }
                } else {
                    BatchStrategy::StandardLoop
                },
                "{top}"
            );

            let harness = r#"
#include <cstdint>
#include <cstdio>
#include <vector>
#include "VTOP.h"
#include "fused.sim.hpp"
#include "ref.sim.hpp"

static uint32_t rng32(uint64_t& s) {
  s ^= s << 13; s ^= s >> 7; s ^= s << 17; return static_cast<uint32_t>(s);
}

int main() {
  constexpr size_t N = 6000;
  std::vector<uint8_t> en(N), hold(N), rst(N);
  std::vector<uint32_t> x(N), vy(N);
  std::vector<uint8_t> vz(N);
  uint64_t rng = 0x0123456789abcdefULL;
  for (size_t i = 0; i < N; ++i) {
    const uint32_t r = rng32(rng);
    // Dense, half, sparse and bursty enables in turn.
    const size_t seg = (i / 512) % 4;
    en[i] = seg == 0 ? 1 : seg == 1 ? (r & 1) : seg == 2 ? ((r % 10) == 0) : ((i / 37) % 3 == 0);
    hold[i] = (r >> 8) % 7 == 0;
    x[i] = rng32(rng);
    rst[i] = i < 3 || i % 1500 == 0;
  }

  // Hash of the Verilator outputs, compared across the three ways of writing each design.
  uint64_t trace = 0xcbf29ce484222325ULL;
  auto mix = [&](uint64_t v) { trace = (trace ^ v) * 0x100000001b3ULL; };

  // 1. Scalar stepping with reset pulses: Verilator vs fused vs reference.
  {
    VTOP vtop;
    FusedSim fused;
    RefSim ref;
    for (size_t i = 0; i < N; ++i) {
      vtop.clk_rst = rst[i]; vtop.en = en[i]; vtop.hold = hold[i]; vtop.x = x[i];
      vtop.clk = 0; vtop.eval();
      vtop.clk = 1; vtop.eval();
      fused.clk_rst = rst[i]; fused.en = en[i]; fused.hold = hold[i]; fused.x = x[i];
      fused.step_checked();
      ref.clk_rst = rst[i]; ref.en = en[i]; ref.hold = hold[i]; ref.x = x[i];
      ref.step_checked();
      mix(vtop.y); mix(vtop.z);
      if (fused.y != vtop.y || ref.y != vtop.y || fused.z != vtop.z || ref.z != vtop.z) {
        std::fprintf(stderr, "scalar cycle %zu: v=(%u,%u) f=(%u,%u) r=(%u,%u)\n", i,
                     vtop.y, vtop.z, fused.y, fused.z, ref.y, ref.z);
        return 1;
      }
    }
  }

  // Reference trace with a single initial reset, for the batch and run() checks.
  {
    VTOP vtop;
    for (size_t i = 0; i < N; ++i) {
      vtop.clk_rst = i < 3; vtop.en = en[i]; vtop.hold = hold[i]; vtop.x = x[i];
      vtop.clk = 0; vtop.eval();
      vtop.clk = 1; vtop.eval();
      vy[i] = vtop.y; vz[i] = vtop.z;
    }
  }

  // 2. Batches of awkward sizes, alternating SoA and AoS, continuing across calls.
  {
    FusedSim s;
    for (size_t i = 0; i < 3; ++i) {
      s.clk_rst = 1; s.en = en[i]; s.hold = hold[i]; s.x = x[i]; s.step_checked();
    }
    s.clk_rst = 0;
    std::vector<uint32_t> by(N);
    std::vector<uint8_t> bz(N);
    std::vector<FusedSim::Inputs> ain(N);
    std::vector<FusedSim::Outputs> aout(N);
    const size_t sizes[] = {1, 4, 5, 6, 255, 256, 257, 513, 1000};
    size_t i = 3, k = 0;
    while (i < N) {
      const size_t m = std::min(sizes[k % 9], N - i);
      if (k % 2 == 0) {
        s.step_batch_soa(en.data() + i, hold.data() + i, x.data() + i, by.data() + i, bz.data() + i, m);
      } else {
        for (size_t j = 0; j < m; ++j) ain[j] = {en[i + j], hold[i + j], x[i + j]};
        s.step_batch(ain.data(), aout.data(), m);
        for (size_t j = 0; j < m; ++j) { by[i + j] = aout[j].y; bz[i + j] = aout[j].z; }
      }
      if (s.y != by[i + m - 1]) { std::fprintf(stderr, "stale member y after batch at %zu\n", i); return 1; }
      i += m; ++k;
    }
    for (size_t j = 3; j < N; ++j) {
      if (by[j] != vy[j] || bz[j] != vz[j]) {
        std::fprintf(stderr, "batch cycle %zu: v=(%u,%u) b=(%u,%u)\n", j, vy[j], vz[j], by[j], bz[j]);
        return 1;
      }
    }
  }

  // 3. run(): the callback sees each edge's pre-edge outputs.
  {
    FusedSim s;
    for (size_t i = 0; i < 3; ++i) {
      s.clk_rst = 1; s.en = en[i]; s.hold = hold[i]; s.x = x[i]; s.step_checked();
    }
    s.clk_rst = 0;
    size_t i = 3;
    bool ok = true;
    s.run([&](const FusedSim::Outputs& o, FusedSim::Inputs& in) {
      if (o.y != vy[i - 1] || o.z != vz[i - 1]) {
        std::fprintf(stderr, "run cycle %zu: v=(%u,%u) r=(%u,%u)\n", i - 1, vy[i - 1], vz[i - 1], o.y, o.z);
        ok = false;
        return false;
      }
      in.en = en[i]; in.hold = hold[i]; in.x = x[i];
      ++i;
      return true;
    }, N - 3);
    if (!ok || s.y != vy[N - 1]) return 1;
  }

  std::printf("TRACE %016llx\n", static_cast<unsigned long long>(trace));
  std::printf("OK TOP\n");
  return 0;
}
"#
        .replace("TOP", top);
            let out = run_verilator_compare(top, top, &sv, &fused_hpp, &ref_hpp, &harness);
            assert!(out.contains(&format!("OK {top}")), "{out}");
            let trace = out
                .lines()
                .find_map(|l| l.strip_prefix("TRACE "))
                .expect("trace hash")
                .to_string();
            // The `if go` form is the reference: the gated-clock forms must behave identically.
            match traces.get(name) {
                Some(expected) => assert_eq!(&trace, expected, "{top} differs from {name}If"),
                None => {
                    traces.insert(name, trace);
                }
            }
        }
    }
}

#[test]
fn equiv_sync_fifo_against_verilator() {
    let path = repo_root().join("examples/advanced/sync_fifo/sync_fifo.neo");
    let (_design, sv, fused_hpp, ref_hpp, report) = compile_file(&path);
    assert_eq!(report.num_clocks, 1);
    assert_eq!(report.fused_islands, 0);

    let harness = r#"
#include <cstdint>
#include <cstdio>
#include "VTop.h"
#include "fused.sim.hpp"
#include "ref.sim.hpp"

static uint64_t xorshift(uint64_t& s) {
  s ^= s << 13; s ^= s >> 7; s ^= s << 17; return s;
}

int main() {
  VTop vtop;
  FusedSim sim;
  uint64_t rng = 0xabcdef0123456789ULL;

  for (size_t i = 0; i < 4096; ++i) {
    uint8_t rst = (i < 4 || (i % 500 == 0)) ? 1 : 0;
    uint32_t enq_req = static_cast<uint32_t>(xorshift(rng) & 0x1FFFFULL);
    uint8_t deq_ready = static_cast<uint8_t>(xorshift(rng) & 1ULL);

    vtop.clk_rst = rst; vtop.enq_req = enq_req; vtop.deq_ready = deq_ready;
    vtop.clk = 0; vtop.eval();
    vtop.clk = 1; vtop.eval();

    sim.clk_rst = rst; sim.enq_req = enq_req; sim.deq_ready = deq_ready;
    sim.step_checked();

    if (sim.enq_ready != vtop.enq_ready || sim.deq_req != vtop.deq_req || sim.count != vtop.count) {
      std::fprintf(stderr, "fifo mismatch at cycle %zu: v=(%u,%u,%u) s=(%u,%u,%u)\n",
                   i, (unsigned)vtop.enq_ready, (unsigned)vtop.deq_req, (unsigned)vtop.count,
                   (unsigned)sim.enq_ready, (unsigned)sim.deq_req, (unsigned)sim.count);
      return 1;
    }
  }
  std::printf("OK sync_fifo\n");
  return 0;
}
"#;
    let out = run_verilator_compare("sync_fifo", "Top", &sv, &fused_hpp, &ref_hpp, harness);
    assert!(out.contains("OK sync_fifo"), "{out}");
}

#[test]
fn equiv_multi_clock_against_verilator() {
    let path = repo_root().join("examples/advanced/multi_clock/multi_clock.neo");
    let (_design, sv, fused_hpp, ref_hpp, report) = compile_file(&path);
    assert_eq!(report.num_clocks, 2);

    let harness = r#"
#include <cstdint>
#include <cstdio>
#include "VDualClockTop.h"
#include "fused.sim.hpp"

static uint64_t xorshift(uint64_t& s) {
  s ^= s << 13; s ^= s >> 7; s ^= s << 17; return s;
}

int main() {
  VDualClockTop vtop;
  FusedSim sim;
  vtop.clk_a = 0; vtop.clk_b = 0;
  vtop.eval();

  uint64_t rng = 0x9988776655443322ULL;
  for (size_t i = 0; i < 4096; ++i) {
    uint64_t r = xorshift(rng);
    uint8_t en_a = r & 1;
    uint16_t in_a = (r >> 1) & 0xFFFF;
    uint8_t en_b = (r >> 17) & 1;
    uint8_t in_b = (r >> 18) & 0xFF;
    uint8_t tick_which = (r >> 26) & 3; // 0: a, 1: b, 2: both, 3: a then b

    vtop.en_a = en_a; vtop.in_a = in_a; vtop.en_b = en_b; vtop.in_b = in_b;
    sim.en_a = en_a; sim.in_a = in_a; sim.en_b = en_b; sim.in_b = in_b;

    if (tick_which == 0 || tick_which == 2 || tick_which == 3) {
      vtop.clk_a = 0; vtop.eval();
      vtop.clk_a = 1; vtop.eval();
      sim.step_clk_a();
    }
    if (tick_which == 1 || tick_which == 2 || tick_which == 3) {
      vtop.clk_b = 0; vtop.eval();
      vtop.clk_b = 1; vtop.eval();
      sim.step_clk_b();
    }

    if (sim.out_a != vtop.out_a || sim.out_b != vtop.out_b) {
      std::fprintf(stderr, "multi_clock mismatch at step %zu: v=(%u,%u) s=(%u,%u)\n",
                   i, (unsigned)vtop.out_a, (unsigned)vtop.out_b,
                   (unsigned)sim.out_a, (unsigned)sim.out_b);
      return 1;
    }
  }
  std::printf("OK multi_clock\n");
  return 0;
}
"#;
    let out = run_verilator_compare(
        "multi_clock",
        "DualClockTop",
        &sv,
        &fused_hpp,
        &ref_hpp,
        harness,
    );
    assert!(out.contains("OK multi_clock"), "{out}");
}

#[test]
fn equiv_resettable_fused_pipeline_and_wide_bitvec() {
    // Tests BOTH:
    // 1. AllConstReset fused pipeline with mid-simulation sync resets (non-zero reset values!),
    // 2. Wide >128-bit arithmetic/shifts/slices via BitVec<192>.
    let src = r#"
@top
module ResetWidePipe(clk: Clock(reset: sync)) {
  input x(Dynamic(clk)): Int(192);
  output y(Dynamic(clk)): Int(192);
} {
  mod p = WidePipe4(Dynamic(clk));
  assign p.in_v = x;
  assign y = p.out_v;
}

module WidePipe4(t: Timing) {
  input in_v(t): Int(192);
  output reg out_v(t + 4): Int(192) = 7#192;
} {
  reg s1(t + 1): Int(192) = 1#192;
  reg s2(t + 2): Int(192) = 2#192;
  reg s3(t + 3): Int(192) = 3#192;

  seq t.clock {
    s1 = in_v + 11#192;
    s2 = (s1 ^ (s1 >> 13#8)) + 23#192;
    s3 = (s2 + (s2 << 7#8)) ^ 0x5555#192;
    out_v = s3 + 37#192;
  }
}
"#;
    let (_design, sv, fused_hpp, ref_hpp, report) = compile_source(src);
    assert_eq!(report.fused_islands, 1);
    assert_eq!(report.max_fused_depth, 4);
    assert_eq!(report.eliminated_regs, 3);

    let harness = r#"
#include <cstdint>
#include <cstdio>
#include "VResetWidePipe.h"
#include "fused.sim.hpp"
#include "ref.sim.hpp"

static uint64_t xorshift(uint64_t& s) {
  s ^= s << 13; s ^= s >> 7; s ^= s << 17; return s;
}

int main() {
  VResetWidePipe vtop;
  FusedSim fused;
  RefSim ref;

  uint64_t rng = 0x1122334455667788ULL;
  for (size_t i = 0; i < 1024; ++i) {
    uint8_t rst = (i < 2 || i == 50 || i == 51 || i == 200) ? 1 : 0;
    uint64_t w0 = xorshift(rng), w1 = xorshift(rng), w2 = xorshift(rng);

    vtop.clk_rst = rst;
    vtop.x[0] = static_cast<uint32_t>(w0);
    vtop.x[1] = static_cast<uint32_t>(w0 >> 32);
    vtop.x[2] = static_cast<uint32_t>(w1);
    vtop.x[3] = static_cast<uint32_t>(w1 >> 32);
    vtop.x[4] = static_cast<uint32_t>(w2);
    vtop.x[5] = static_cast<uint32_t>(w2 >> 32);
    vtop.clk = 0; vtop.eval();
    vtop.clk = 1; vtop.eval();

    auto bv = neo_sim::BitVec<192>::from_words({w0, w1, w2});
    fused.clk_rst = rst; fused.x = bv; fused.step_checked();
    ref.clk_rst = rst; ref.x = bv; ref.step_checked();

    auto vw0 = uint64_t(vtop.y[0]) | (uint64_t(vtop.y[1]) << 32);
    auto vw1 = uint64_t(vtop.y[2]) | (uint64_t(vtop.y[3]) << 32);
    auto vw2 = uint64_t(vtop.y[4]) | (uint64_t(vtop.y[5]) << 32);
    if (fused.y.w[0] != vw0 || fused.y.w[1] != vw1 || fused.y.w[2] != vw2 ||
        ref.y.w[0] != vw0 || ref.y.w[1] != vw1 || ref.y.w[2] != vw2) {
      std::fprintf(stderr, "wide reset mismatch at cycle %zu (rst=%u)\n", i, (unsigned)rst);
      return 1;
    }
  }
  std::printf("OK reset_wide_pipe\n");
  return 0;
}
"#;
    let out = run_verilator_compare(
        "reset_wide",
        "ResetWidePipe",
        &sv,
        &fused_hpp,
        &ref_hpp,
        harness,
    );
    assert!(out.contains("OK reset_wide_pipe"), "{out}");
}

#[test]
fn equiv_option_valid_guarded_pipeline_against_verilator() {
    // 16-stage Option(Int(32)) pipeline: exercises formally proved InvalidGuard short-circuiting
    // across all-invalid (with garbage payload bits!), sparse (1-2/8), and dense (3-8/8 AVX2) chunks!
    let src = r#"
module OptMixStage(k: UInt, t: Timing)
where k < 64 {
  input req(t): Option(Int(32));
  output reg resp(t + 1): Option(Int(32));
} {
  seq t.clock {
    logic c(t): Int(32) = ((k * 0x9e3779b9 + 0x1234567) % 0x100000000).toInt(32);
    resp = match req {
      Valid(x) => .Valid(((x + c) ^ ((x << 5#5) | (x >> 27#5))) + (x << 2#5)),
      Invalid => .Invalid,
    };
  }
}

@top
module OptPipe16(t: Timing) {
  input req(t): Option(Int(32));
  output resp(t + 16): Option(Int(32));
} {
  mod s0 = OptMixStage(0, t);
  mod s1 = OptMixStage(1, t + 1);
  mod s2 = OptMixStage(2, t + 2);
  mod s3 = OptMixStage(3, t + 3);
  mod s4 = OptMixStage(4, t + 4);
  mod s5 = OptMixStage(5, t + 5);
  mod s6 = OptMixStage(6, t + 6);
  mod s7 = OptMixStage(7, t + 7);
  mod s8 = OptMixStage(8, t + 8);
  mod s9 = OptMixStage(9, t + 9);
  mod s10 = OptMixStage(10, t + 10);
  mod s11 = OptMixStage(11, t + 11);
  mod s12 = OptMixStage(12, t + 12);
  mod s13 = OptMixStage(13, t + 13);
  mod s14 = OptMixStage(14, t + 14);
  mod s15 = OptMixStage(15, t + 15);
  assign {
    s0.req = req;
    s1.req = s0.resp; s2.req = s1.resp; s3.req = s2.resp; s4.req = s3.resp;
    s5.req = s4.resp; s6.req = s5.resp; s7.req = s6.resp; s8.req = s7.resp;
    s9.req = s8.resp; s10.req = s9.resp; s11.req = s10.resp; s12.req = s11.resp;
    s13.req = s12.resp; s14.req = s13.resp; s15.req = s14.resp;
    resp = s15.resp;
  }
}
"#;
    let (_design, sv, fused_hpp, ref_hpp, report) = compile_source(src);
    assert_eq!(report.fused_islands, 1);
    assert_eq!(report.invalid_guarded_islands, 1);
    assert_eq!(report.max_fused_depth, 16);
    assert_eq!(report.eliminated_regs, 15);
    assert_eq!(
        report.batch_strategies[0].1,
        BatchStrategy::OpenLoopVectorized {
            island_id: 0,
            depth: 16
        }
    );

    let harness = r#"
#include <cstdint>
#include <cstdio>
#include <vector>
#include "VOptPipe16.h"
#include "fused.sim.hpp"
#include "ref.sim.hpp"

static uint64_t rng64(uint64_t& s) {
  s ^= s << 13; s ^= s >> 7; s ^= s << 17; return s;
}

int main() {
  constexpr size_t N = 2048;
  VOptPipe16 vtop;
  FusedSim fused, batch_soa;
  RefSim ref;

  std::vector<uint64_t> reqs(N), vout(N), bout(N);
  uint64_t rng = 0x7766554433221100ULL;
  // Mix all regimes:
  // [0..256): all-invalid WITH non-zero garbage payload bits!
  // [256..768): ~10% sparse valid
  // [768..1280): ~50% random valid
  // [1280..2048): 100% dense valid
  for (size_t i = 0; i < N; ++i) {
    uint64_t payload = rng64(rng) & 0xFFFFFFFFULL;
    uint64_t valid = 0;
    if (i < 256) valid = 0;
    else if (i < 768) valid = ((rng64(rng) % 10) == 0) ? 1 : 0;
    else if (i < 1280) valid = rng64(rng) & 1;
    else valid = 1;
    reqs[i] = (payload << 1) | valid;
  }

  for (size_t i = 0; i < N; ++i) {
    vtop.req = reqs[i];
    vtop.t_clk = 0; vtop.eval();
    vtop.t_clk = 1; vtop.eval();
    vout[i] = vtop.resp;

    fused.req = reqs[i]; fused.step();
    ref.req = reqs[i]; ref.step();
    if (fused.resp != vout[i] || ref.resp != vout[i]) {
      std::fprintf(stderr, "opt scalar mismatch at %zu: v=%llx f=%llx r=%llx\n",
                   i, (unsigned long long)vout[i], (unsigned long long)fused.resp,
                   (unsigned long long)ref.resp);
      return 1;
    }
  }

  // Test adaptive 8-lane chunked SoA batch with misaligned splits!
  batch_soa.step_batch_soa(reqs.data(), bout.data(), 11);
  batch_soa.step_batch_soa(reqs.data() + 11, bout.data() + 11, 613);
  batch_soa.step_batch_soa(reqs.data() + 624, bout.data() + 624, N - 624);
  for (size_t i = 0; i < N; ++i) {
    if (bout[i] != vout[i]) {
      std::fprintf(stderr, "opt batch mismatch at %zu: v=%llx b=%llx\n",
                   i, (unsigned long long)vout[i], (unsigned long long)bout[i]);
      return 1;
    }
  }
  std::printf("OK option_valid_guarded (%zu cycles)\n", N);
  return 0;
}
"#;
    let out = run_verilator_compare("opt_guard", "OptPipe16", &sv, &fused_hpp, &ref_hpp, harness);
    assert!(out.contains("OK option_valid_guarded"), "{out}");
}

#[test]
fn equiv_multitap_split_pipeline_superstep_against_verilator() {
    // 12-stage SingleCycle pipeline with an intermediate tap at stage 4 AND final output at stage 12,
    // BOTH feeding back into a Dynamic(clk) accumulator FSM!
    // Automatically splits into 2 fused islands (depth 4 + depth 8) and super-steps at k_min = 4!
    let src = r#"
module Stage(k: UInt, t: Timing)
where k < 64 {
  input x(t): Int(32);
  output reg y(t + 1): Int(32);
} {
  seq t.clock {
    logic c(t): Int(32) = (k * 0x1234567 + 9).toInt(32);
    y = ((x + c) ^ (x >> 4#5)) + (x << 3#5);
  }
}

module MultiTapPipe12(t: Timing) {
  input x(t): Int(32);
  output early(t + 4): Int(32);
  output late(t + 12): Int(32);
} {
  mod s0 = Stage(0, t);
  mod s1 = Stage(1, t + 1);
  mod s2 = Stage(2, t + 2);
  mod s3 = Stage(3, t + 3);
  mod s4 = Stage(4, t + 4);
  mod s5 = Stage(5, t + 5);
  mod s6 = Stage(6, t + 6);
  mod s7 = Stage(7, t + 7);
  mod s8 = Stage(8, t + 8);
  mod s9 = Stage(9, t + 9);
  mod s10 = Stage(10, t + 10);
  mod s11 = Stage(11, t + 11);
  assign {
    s0.x = x; s1.x = s0.y; s2.x = s1.y; s3.x = s2.y;
    early = s3.y;
    s4.x = s3.y; s5.x = s4.y; s6.x = s5.y; s7.x = s6.y;
    s8.x = s7.y; s9.x = s8.y; s10.x = s9.y; s11.x = s10.y;
    late = s11.y;
  }
}

@top
module MultiTapClosedLoop(clk: Clock(reset: sync)) {
  input din(Dynamic(clk)): Int(32);
  output acc_out(Dynamic(clk)): Int(32);
  output early_out(Dynamic(clk)): Int(32);
  output late_out(Dynamic(clk)): Int(32);
} {
  reg acc(Dynamic(clk)): Int(32) = 0#32;
  mod pipe = MultiTapPipe12(Dynamic(clk));

  assign pipe.x = acc ^ din;
  assign acc_out = acc;
  assign early_out = pipe.early;
  assign late_out = pipe.late;

  seq clk {
    acc = (acc + pipe.early) ^ (pipe.late + din);
  }
}
"#;
    let (_design, sv, fused_hpp, ref_hpp, report) = compile_source(src);
    assert_eq!(report.fused_islands, 2);
    assert_eq!(report.max_fused_depth, 8);
    assert_eq!(report.eliminated_regs, 10); // 3 in island 0 + 7 in island 1!
    assert_eq!(
        report.batch_strategies[0].1,
        BatchStrategy::ClosedLoopSuperStep { k_min: 4 }
    );

    let harness = r#"
#include <cstdint>
#include <cstdio>
#include <vector>
#include "VMultiTapClosedLoop.h"
#include "fused.sim.hpp"
#include "ref.sim.hpp"

static uint32_t rng32(uint64_t& s) {
  s ^= s << 13; s ^= s >> 7; s ^= s << 17; return static_cast<uint32_t>(s);
}

int main() {
  constexpr size_t N = 2048;
  VMultiTapClosedLoop vtop;
  FusedSim fused, batch_sim;
  RefSim ref;

  std::vector<uint32_t> din(N), vacc(N), vearly(N), vlate(N);
  std::vector<uint32_t> bacc(N), bearly(N), blate(N);
  uint64_t rng = 0x3141592653589793ULL;
  for (size_t i = 0; i < N; ++i) din[i] = rng32(rng);

  // Sync reset for 3 cycles
  for (size_t r = 0; r < 3; ++r) {
    vtop.clk_rst = 1; vtop.din = din[r];
    vtop.clk = 0; vtop.eval(); vtop.clk = 1; vtop.eval();
    fused.clk_rst = 1; fused.din = din[r]; fused.step_checked();
    ref.clk_rst = 1; ref.din = din[r]; ref.step_checked();
    batch_sim.clk_rst = 1; batch_sim.din = din[r]; batch_sim.step_checked();
  }
  vtop.clk_rst = 0; fused.clk_rst = 0; ref.clk_rst = 0; batch_sim.clk_rst = 0;

  for (size_t i = 0; i < N; ++i) {
    vtop.din = din[i];
    vtop.clk = 0; vtop.eval(); vtop.clk = 1; vtop.eval();
    vacc[i] = vtop.acc_out; vearly[i] = vtop.early_out; vlate[i] = vtop.late_out;

    fused.din = din[i]; fused.step();
    ref.din = din[i]; ref.step();
    if (fused.acc_out != vacc[i] || fused.early_out != vearly[i] || fused.late_out != vlate[i] ||
        ref.acc_out != vacc[i] || ref.early_out != vearly[i] || ref.late_out != vlate[i]) {
      std::fprintf(stderr, "multitap scalar mismatch at %zu\n", i);
      return 1;
    }
  }

  // Test multi-island 4-lane super-step across misaligned chunks (3, 17, N-20)!
  batch_sim.step_batch_soa(din.data(), bacc.data(), bearly.data(), blate.data(), 3);
  batch_sim.step_batch_soa(din.data() + 3, bacc.data() + 3, bearly.data() + 3, blate.data() + 3, 17);
  batch_sim.step_batch_soa(din.data() + 20, bacc.data() + 20, bearly.data() + 20, blate.data() + 20, N - 20);
  for (size_t i = 0; i < N; ++i) {
    if (bacc[i] != vacc[i] || bearly[i] != vearly[i] || blate[i] != vlate[i]) {
      std::fprintf(stderr, "multitap superstep mismatch at %zu: v=(%u,%u,%u) b=(%u,%u,%u)\n",
                   i, vacc[i], vearly[i], vlate[i], bacc[i], bearly[i], blate[i]);
      return 1;
    }
  }

  std::printf("OK multitap_split_superstep (%zu cycles)\n", N);
  return 0;
}
"#;
    let out = run_verilator_compare(
        "multitap",
        "MultiTapClosedLoop",
        &sv,
        &fused_hpp,
        &ref_hpp,
        harness,
    );
    assert!(out.contains("OK multitap_split_superstep"), "{out}");
}

#[test]
fn equiv_deep_split_rejoin_8stage_against_verilator() {
    // Ported from `experiments/sim/deep.neo`: splits `x` into two stage-1 registers (`a = x * x`,
    // `b = x + x`), rejoins them at stage 2 (`c = a - b`), then chains dependent multiply-adds
    // across 8 stages total (ending with anonymous `Reg(h * h - h)`).
    let src = r#"
@top
module Pipe(t: Timing) {
  input x(t): Int(32);
  output y(t + 8): Int(32);
} {
  reg a(t + 1): Int(32);
  reg b(t + 1): Int(32);
  reg c(t + 2): Int(32);
  reg d(t + 3): Int(32);
  reg e(t + 4): Int(32);
  reg f(t + 5): Int(32);
  reg g(t + 6): Int(32);
  reg h(t + 7): Int(32);
  seq t.clock {
    a = x * x;
    b = x + x;
    c = a - b;
    d = c * c + c;
    e = d * d - d;
    f = e * e + e;
    g = f * f - f;
    h = g * g + g;
  }
  assign y = Reg(h * h - h);
}
"#;
    let (_design, sv, fused_hpp, ref_hpp, report) = compile_source(src);
    assert_eq!(report.fused_islands, 1);
    assert_eq!(report.max_fused_depth, 8);
    assert_eq!(report.eliminated_regs, 8); // a, b, c, d, e, f, g, h eliminated; Reg(h*h-h) is ring output
    assert_eq!(
        report.batch_strategies[0].1,
        BatchStrategy::OpenLoopVectorized {
            island_id: 0,
            depth: 8
        }
    );

    let harness = r#"
#include <cstdint>
#include <cstdio>
#include <vector>
#include "VPipe.h"
#include "fused.sim.hpp"
#include "ref.sim.hpp"

static uint32_t rng32(uint64_t& s) {
  s ^= s << 13; s ^= s >> 7; s ^= s << 17; return static_cast<uint32_t>(s);
}

int main() {
  constexpr size_t N = 2048;
  VPipe vtop;
  FusedSim fused, batch_soa;
  RefSim ref;

  std::vector<uint32_t> xs(N), vout(N), bout(N);
  uint64_t rng = 0x20261214deadbeefULL;
  for (size_t i = 0; i < N; ++i) xs[i] = rng32(rng);

  for (size_t i = 0; i < N; ++i) {
    vtop.x = xs[i];
    vtop.t_clk = 0; vtop.eval();
    vtop.t_clk = 1; vtop.eval();
    vout[i] = vtop.y;

    fused.x = xs[i]; fused.step();
    ref.x = xs[i]; ref.step();
    if (fused.y != vout[i] || ref.y != vout[i]) {
      std::fprintf(stderr, "deep.neo scalar mismatch at %zu: v=%u f=%u r=%u\n",
                   i, vout[i], fused.y, ref.y);
      return 1;
    }
  }

  batch_soa.step_batch_soa(xs.data(), bout.data(), 5);
  batch_soa.step_batch_soa(xs.data() + 5, bout.data() + 5, 257);
  batch_soa.step_batch_soa(xs.data() + 262, bout.data() + 262, N - 262);
  for (size_t i = 0; i < N; ++i) {
    if (bout[i] != vout[i]) {
      std::fprintf(stderr, "deep.neo batch mismatch at %zu: v=%u b=%u\n",
                   i, vout[i], bout[i]);
      return 1;
    }
  }
  std::printf("OK deep_split_rejoin_8stage (%zu cycles)\n", N);
  return 0;
}
"#;
    let out = run_verilator_compare("deep_rejoin", "Pipe", &sv, &fused_hpp, &ref_hpp, harness);
    assert!(out.contains("OK deep_split_rejoin_8stage"), "{out}");
}

#[test]
fn equiv_comb_bypass_and_nonzero_union_guard_against_verilator() {
    // Verifies bit-for-bit against Verilator:
    // (a) a single fused pipeline alongside a direct combinational input-to-output bypass,
    // (b) a custom union whose payload-less variant (`Idle`) has non-zero tag 1.
    let src = r#"
union Packet {
  Data(Int(32)),
  @reset Idle,
}

module Stage(t: Timing) {
  input req(t): Packet;
  output reg resp(t + 1): Packet;
} {
  seq t.clock {
    resp = match req {
      Data(x) => .Data((x + 7#32) ^ (x << 3#5)),
      Idle => .Idle,
    };
  }
}

@top
module BypassAndUnion(t: Timing) {
  input req(t): Packet;
  output bypass_tag(t): Bits(1);
  output resp(t + 3): Packet;
} {
  mod s0 = Stage(t);
  mod s1 = Stage(t + 1);
  mod s2 = Stage(t + 2);
  assign {
    s0.req = req;
    s1.req = s0.resp;
    s2.req = s1.resp;
    resp = s2.resp;
  }
  comb {
    bypass_tag = match req {
      Data(_) => 1#1,
      Idle => 0#1,
    };
  }
}
"#;
    let (_design, sv, fused_hpp, ref_hpp, report) = compile_source(src);
    assert_eq!(report.fused_islands, 1);
    assert_eq!(report.invalid_guarded_islands, 1);
    assert_eq!(
        report.batch_strategies[0].1,
        BatchStrategy::ClosedLoopSuperStep { k_min: 3 }
    );

    let harness = r#"
#include <cstdint>
#include <cstdio>
#include <vector>
#include "VBypassAndUnion.h"
#include "fused.sim.hpp"
#include "ref.sim.hpp"

static uint64_t rng64(uint64_t& s) {
  s ^= s << 13; s ^= s >> 7; s ^= s << 17; return s;
}

int main() {
  constexpr size_t N = 1024;
  VBypassAndUnion vtop;
  FusedSim fused, batch_soa;
  RefSim ref;

  std::vector<uint64_t> reqs(N), vresp(N), bresp(N);
  std::vector<uint8_t> vtag(N), btag(N);
  uint64_t rng = 0x55aa123498765432ULL;
  for (size_t i = 0; i < N; ++i) {
    uint64_t payload = rng64(rng) & 0xFFFFFFFFULL;
    uint64_t tag = (i % 3 == 0) ? 1 : 0; // tag 1 == Idle (with random garbage payload bits!)
    reqs[i] = (payload << 1) | tag;
  }

  for (size_t i = 0; i < N; ++i) {
    vtop.req = reqs[i];
    vtop.t_clk = 0; vtop.eval();
    vtop.t_clk = 1; vtop.eval();
    vtag[i] = vtop.bypass_tag;
    vresp[i] = vtop.resp;

    fused.req = reqs[i]; fused.step();
    ref.req = reqs[i]; ref.step();
    if (fused.bypass_tag != vtag[i] || fused.resp != vresp[i] ||
        ref.bypass_tag != vtag[i] || ref.resp != vresp[i]) {
      std::fprintf(stderr, "bypass/union scalar mismatch at %zu\n", i);
      return 1;
    }
  }

  batch_soa.step_batch_soa(reqs.data(), btag.data(), bresp.data(), N);
  for (size_t i = 0; i < N; ++i) {
    if (btag[i] != vtag[i] || bresp[i] != vresp[i]) {
      std::fprintf(stderr, "bypass/union batch mismatch at %zu: v=(%u,%llx) b=(%u,%llx)\n",
                   i, (unsigned)vtag[i], (unsigned long long)vresp[i],
                   (unsigned)btag[i], (unsigned long long)bresp[i]);
      return 1;
    }
  }
  std::printf("OK bypass_and_nonzero_union (%zu cycles)\n", N);
  return 0;
}
"#;
    let out = run_verilator_compare(
        "bypass_union",
        "BypassAndUnion",
        &sv,
        &fused_hpp,
        &ref_hpp,
        harness,
    );
    assert!(out.contains("OK bypass_and_nonzero_union"), "{out}");
}

#[test]
fn equiv_gated_memories_against_verilator() {
    // A RAM on `clk.gate(go)` must behave like an ungated RAM whose writes are masked by `go`
    // and whose synchronous read is captured only when `go` is 1 (an asynchronous-read RAM
    // read before the edge gives the old word, as a synchronous read does).
    let ram = r#"
module Ram(depth: UInt, bytes: UInt, reads: UInt, writes: UInt, sync_read: Bool, clk: Clock)
where depth >= 1, bytes >= 1, reads >= 1, writes >= 1 {
  input raddr(Dynamic(clk)): Array(Bits(clog2(depth)), reads);
  output rdata(Dynamic(clk)): Array(Bits(8 * bytes), reads);
  input waddr(Dynamic(clk)): Array(Bits(clog2(depth)), writes);
  input wdata(Dynamic(clk)): Array(Bits(8 * bytes), writes);
  input wmask(Dynamic(clk)): Array(Bits(bytes), writes);
} {
  memory(clk, depth, sync_read, 0);
}
"#;
    let top = r#"
@top
module TOP(clk: Clock) {
  input go(Dynamic(clk));
  input ra(Dynamic(clk)): Bits(3);
  input wa0(Dynamic(clk)): Bits(3);
  input wa1(Dynamic(clk)): Bits(3);
  input wd0(Dynamic(clk)): Bits(16);
  input wd1(Dynamic(clk)): Bits(16);
  input wm0(Dynamic(clk)): Bits(2);
  input wm1(Dynamic(clk)): Bits(2);
  output q(Dynamic(clk)): Bits(16);
} {
  BODY
}
"#;
    let gated = r#"
  mod ram = Ram(6, 2, 1, 2, SYNC, clk.gate(go));
  comb {
    ram.raddr[0] = ra;
    ram.waddr[0] = wa0;
    ram.waddr[1] = wa1;
    ram.wdata[0] = wd0;
    ram.wdata[1] = wd1;
    ram.wmask[0] = wm0;
    ram.wmask[1] = wm1;
  }
  assign q = ram.rdata[0];
"#;
    let by_hand = r#"
  mod ram = Ram(6, 2, 1, 2, false, clk);
  comb {
    ram.raddr[0] = ra;
    ram.waddr[0] = wa0;
    ram.waddr[1] = wa1;
    ram.wdata[0] = wd0;
    ram.wdata[1] = wd1;
    ram.wmask[0] = if go { wm0 } else { "00" };
    ram.wmask[1] = if go { wm1 } else { "00" };
  }
  OUT
"#;
    let harness = r#"
#include <cstdint>
#include <cstdio>
#include "VTOP.h"
#include "fused.sim.hpp"
#include "ref.sim.hpp"

static uint32_t rng32(uint64_t& s) {
  s ^= s << 13; s ^= s >> 7; s ^= s << 17; return static_cast<uint32_t>(s);
}

int main() {
  VTOP v;
  FusedSim f;
  RefSim r;
  uint64_t rng = 0x9e3779b97f4a7c15ULL, trace = 0xcbf29ce484222325ULL;
  for (size_t i = 0; i < 20000; ++i) {
    const uint32_t a = rng32(rng), b = rng32(rng);
    // Dense, half, sparse and bursty enables in turn.
    const size_t seg = (i / 512) % 4;
    const uint8_t go = seg == 0 ? 1 : seg == 1 ? (a & 1) : seg == 2 ? ((a % 10) == 0) : ((i / 37) % 3 == 0);
    const uint8_t ra = (a >> 1) & 7, wa0 = (a >> 4) & 7, wa1 = (a >> 7) & 7;
    const uint16_t wd0 = b & 0xffff, wd1 = b >> 16;
    const uint8_t wm0 = (a >> 10) & 3, wm1 = (a >> 12) & 3;
#define DRIVE(m) m.go = go; m.ra = ra; m.wa0 = wa0; m.wa1 = wa1; m.wd0 = wd0; m.wd1 = wd1; m.wm0 = wm0; m.wm1 = wm1;
    DRIVE(v) DRIVE(f) DRIVE(r)
    v.clk = 0; v.eval();
    f.eval_comb(); r.eval_comb();
    if (f.q != v.q || r.q != v.q) {
      std::fprintf(stderr, "cycle %zu: v=%u f=%u r=%u\n", i, v.q, f.q, r.q);
      return 1;
    }
    trace = (trace ^ v.q) * 0x100000001b3ULL;
    v.clk = 1; v.eval();
    f.step();
    r.step();
  }
  std::printf("TRACE %016llx\n", static_cast<unsigned long long>(trace));
  std::printf("OK TOP\n");
  return 0;
}
"#;
    for sync in [true, false] {
        let out_by_hand = if sync {
            "reg held(Dynamic(clk)): Bits(16) noreset; seq clk { if go { held = ram.rdata[0]; }; } assign q = held;"
        } else {
            "assign q = ram.rdata[0];"
        };
        let mut traces = Vec::new();
        for (form, body) in [("Gated", gated), ("ByHand", by_hand)] {
            let name = format!("{form}Ram{}", if sync { "Sync" } else { "Async" });
            let body = body
                .replace("SYNC", if sync { "true" } else { "false" })
                .replace("OUT", out_by_hand);
            let src = format!("{ram}{}", top.replace("TOP", &name).replace("BODY", &body));
            let (_design, sv, fused_hpp, ref_hpp, _report) = compile_source(&src);
            if form == "Gated" {
                assert!(sv.contains("_en)"), "{sv}");
            }
            let out = run_verilator_compare(
                &name,
                &name,
                &sv,
                &fused_hpp,
                &ref_hpp,
                &harness.replace("TOP", &name),
            );
            assert!(out.contains(&format!("OK {name}")), "{out}");
            traces.push(
                out.lines()
                    .find_map(|l| l.strip_prefix("TRACE "))
                    .expect("trace hash")
                    .to_string(),
            );
        }
        assert_eq!(
            traces[0], traces[1],
            "gated RAM (sync = {sync}) differs from gating by hand"
        );
    }
}

#[test]
fn equiv_synchronize_and_with_reset_from_against_verilator() {
    // 1. Async active-low `@top` reset source driving `clk_b.withResetFrom(clk_a)`,
    //    child async reset counter, Synchronize (default 2-stage, 3-stage, gated),
    //    and a clocked `assert(...)` suppressed throughout synchronized reset + 2-cycle release.
    let async_src = r#"
module ResettableCounter(clk: Clock) where clk.hasReset {
  input inc(Dynamic(clk)): Bits(1);
  output reg cnt(Dynamic(clk)): Int(8) = 0#8;
} {
  seq clk {
    if inc {
      cnt = cnt + 1#8;
    }
  }
}

@top
module AsyncCrossEquiv(
  clk_a: Clock(reset: async, active: low),
  clk_b: Clock,
) {
  let clk_b_r = clk_b.withResetFrom(clk_a);
  input flag_in(Dynamic(clk_a)): Bits(1);
  input en_b(Dynamic(clk_b)): Bits(1);
  input inc_b(Dynamic(clk_b)): Bits(1);
  input assert_ok(Dynamic(clk_b)): Bits(1);
  output reg sync2_q(Dynamic(clk_b)): Bits(1) noreset;
  output reg sync3_q(Dynamic(clk_b)): Bits(1) noreset;
  output reg syncg_q(Dynamic(clk_b)): Bits(1) noreset;
  output reg local_r(Dynamic(clk_b_r)): Int(8) = 5#8;
  output child_cnt(Dynamic(clk_b)): Int(8);
} {
  reg src_reg(Dynamic(clk_a)): Bits(1) = 0#1;
  mod counter = ResettableCounter(clk_b_r);
  assign counter.inc = inc_b;
  assign child_cnt = counter.cnt;

  let g_b = clk_b.gate(en_b);
  seq clk_a {
    src_reg = flag_in;
  }
  seq clk_b {
    sync2_q = Synchronize(src_reg, clk_b);
    sync3_q = Synchronize(src_reg, clk_b, stages: 3);
    syncg_q = Synchronize(src_reg, g_b);
  }
  seq clk_b_r {
    assert(assert_ok == 1#1, "assert must be gated during synchronized reset");
    if inc_b {
      local_r = local_r + 1#8;
    }
  }
}
"#;
    let (_design, sv, fused_hpp, ref_hpp, _report) = compile_source(async_src);
    let async_harness = r#"
#include <cstdint>
#include <cstdio>
#include "VAsyncCrossEquiv.h"
#include "fused.sim.hpp"
#include "ref.sim.hpp"

static uint64_t xorshift(uint64_t& s) {
  s ^= s << 13; s ^= s >> 7; s ^= s << 17; return s;
}

static bool outputs_match(const VAsyncCrossEquiv& v, const FusedSim& f, const RefSim& r) {
  return f.sync2_q == v.sync2_q && r.sync2_q == v.sync2_q
      && f.sync3_q == v.sync3_q && r.sync3_q == v.sync3_q
      && f.syncg_q == v.syncg_q && r.syncg_q == v.syncg_q
      && f.local_r == v.local_r && r.local_r == v.local_r
      && f.child_cnt == v.child_cnt && r.child_cnt == v.child_cnt;
}

int main() {
  VAsyncCrossEquiv v;
  FusedSim f;
  RefSim r;
  f.neo_capture_assertions = true;
  r.neo_capture_assertions = true;

  auto drive = [&](uint8_t rst_n, uint8_t flag_in, uint8_t en_b, uint8_t inc_b, uint8_t assert_ok) {
    v.clk_a_rst_n = rst_n; v.flag_in = flag_in; v.en_b = en_b; v.inc_b = inc_b; v.assert_ok = assert_ok;
    f.clk_a_rst_n = rst_n; f.flag_in = flag_in; f.en_b = en_b; f.inc_b = inc_b; f.assert_ok = assert_ok;
    r.clk_a_rst_n = rst_n; r.flag_in = flag_in; r.en_b = en_b; r.inc_b = inc_b; r.assert_ok = assert_ok;
  };
  auto assert_async_reset = [&]() {
    v.clk_a_rst_n = 0; v.eval();
    f.clk_a_rst_n = 0; f.apply_async_reset_clk_a();
    r.clk_a_rst_n = 0; r.apply_async_reset_clk_a();
  };
  auto step_a = [&]() {
    v.clk_a = 0; v.eval(); v.clk_a = 1; v.eval(); v.clk_a = 0; v.eval();
    f.step_clk_a_checked();
    r.step_clk_a_checked();
  };
  auto step_b = [&]() {
    v.clk_b = 0; v.eval(); v.clk_b = 1; v.eval(); v.clk_b = 0; v.eval();
    f.step_clk_b();
    r.step_clk_b();
  };

  v.clk_a = 0; v.clk_b = 0;
  drive(1, 0, 1, 0, 0);
  v.eval();

  // Phase 1: Assert async reset and release across 2 clk_b release edges.
  // Keep assert_ok=0 throughout held reset and both release edges to verify assertion gating.
  drive(0, 0, 1, 1, 0);
  assert_async_reset();
  if (!outputs_match(v, f, r) || f.local_r != 5 || f.child_cnt != 0) {
    std::fprintf(stderr, "async assert mismatch\n");
    return 1;
  }
  step_b();
  step_b();
  if (!outputs_match(v, f, r) || f.local_r != 5 || f.child_cnt != 0) {
    std::fprintf(stderr, "reset held mismatch\n");
    return 1;
  }
  // Release rst_n: 2 clk_b rising edges keep clk_b_r reset active, then 3rd releases it.
  drive(1, 0, 1, 1, 0);
  step_b();
  if (!outputs_match(v, f, r) || f.local_r != 5 || f.child_cnt != 0) {
    std::fprintf(stderr, "release edge 1 mismatch: local_r=%u cnt=%u\n", f.local_r, f.child_cnt);
    return 1;
  }
  step_b();
  if (!outputs_match(v, f, r) || f.local_r != 5 || f.child_cnt != 0) {
    std::fprintf(stderr, "release edge 2 mismatch: local_r=%u cnt=%u\n", f.local_r, f.child_cnt);
    return 1;
  }
  // Before 3rd edge, reset has now released cleanly, so assert_ok must be 1 for edge 3+.
  drive(1, 0, 1, 1, 1);
  step_b();
  if (!outputs_match(v, f, r) || f.local_r != 6 || f.child_cnt != 1) {
    std::fprintf(stderr, "release edge 3 mismatch: local_r=%u cnt=%u\n", f.local_r, f.child_cnt);
    return 1;
  }
  if (f.neo_assertion_failure || r.neo_assertion_failure) {
    std::fprintf(stderr, "unexpected assertion failure during release\n");
    return 1;
  }

  // Phase 2: Randomized interleaved clk_a / clk_b / mid-run async reset pulses.
  // Track how many clk_b edges remain in synchronous release so assert_ok is 0 while in reset.
  uint64_t rng = 0x51a7c0debeef1234ULL;
  int release_remaining = 0;
  for (size_t i = 0; i < 2048; ++i) {
    uint64_t x = xorshift(rng);
    bool do_rst = (i % 97) == 50 || (i % 97) == 51;
    uint8_t flag_in = (x >> 1) & 1;
    uint8_t en_b = (x >> 2) & 1;
    uint8_t inc_b = (x >> 3) & 1;
    uint8_t which = (x >> 4) & 3;
    if (do_rst) {
      release_remaining = 2;
      drive(0, flag_in, en_b, inc_b, 0);
      assert_async_reset();
    } else {
      drive(1, flag_in, en_b, inc_b, release_remaining == 0 ? 1 : 0);
    }
    if (which == 0 || which == 2 || which == 3) step_a();
    if (which == 1 || which == 2 || which == 3) {
      step_b();
      if (!do_rst && release_remaining > 0) --release_remaining;
    }
    v.eval(); f.eval_comb(); r.eval_comb();
    if (!outputs_match(v, f, r)) {
      std::fprintf(stderr, "async cross mismatch at iter %zu\n", i);
      return 1;
    }
    if (f.neo_assertion_failure || r.neo_assertion_failure) {
      std::fprintf(stderr, "unexpected assertion failure at iter %zu: %s\n",
                   i, f.neo_assertion_failure ? f.neo_assertion_failure : r.neo_assertion_failure);
      return 1;
    }
  }
  std::printf("OK AsyncCrossEquiv\n");
  return 0;
}
"#;
    let out_async = run_verilator_compare(
        "async_cross",
        "AsyncCrossEquiv",
        &sv,
        &fused_hpp,
        &ref_hpp,
        async_harness,
    );
    assert!(out_async.contains("OK AsyncCrossEquiv"), "{out_async}");

    // 2. Sync active-high `@top` reset source driving `clk_b.withResetFrom(clk_a)`:
    //    asserting `clk_a_rst = 1` + `apply_async_reset_clk_a()` immediately resets `clk_b_r`
    //    while `q_a` waits for `clk_a` posedge.
    let sync_src = r#"
@top
module SyncCrossEquiv(clk_a: Clock(reset: sync), clk_b: Clock) {
  let clk_b_r = clk_b.withResetFrom(clk_a);
  input flag_in(Dynamic(clk_a)): Bits(1);
  input d_a(Dynamic(clk_a)): Int(8);
  output reg q_a(Dynamic(clk_a)): Int(8) = 1#8;
  output reg q_b(Dynamic(clk_b_r)): Int(8) = 9#8;
  output reg sync_b(Dynamic(clk_b)): Bits(1) noreset;
} {
  reg flag_r(Dynamic(clk_a)): Bits(1) = 0#1;
  seq clk_a {
    q_a = d_a;
    flag_r = flag_in;
  }
  seq clk_b_r {
    q_b = q_b + 1#8;
  }
  seq clk_b {
    sync_b = Synchronize(flag_r, clk_b);
  }
}
"#;
    let (_sdesign, ssv, sfused, sref, _sreport) = compile_source(sync_src);
    let sync_harness = r#"
#include <cstdint>
#include <cstdio>
#include "VSyncCrossEquiv.h"
#include "fused.sim.hpp"
#include "ref.sim.hpp"

static uint64_t xorshift(uint64_t& s) {
  s ^= s << 13; s ^= s >> 7; s ^= s << 17; return s;
}

static bool outputs_match(const VSyncCrossEquiv& v, const FusedSim& f, const RefSim& r) {
  return f.q_a == v.q_a && r.q_a == v.q_a
      && f.q_b == v.q_b && r.q_b == v.q_b
      && f.sync_b == v.sync_b && r.sync_b == v.sync_b;
}

int main() {
  VSyncCrossEquiv v;
  FusedSim f;
  RefSim r;
  v.clk_a = 0; v.clk_b = 0;
  v.clk_a_rst = 0; v.flag_in = 0; v.d_a = 10; v.eval();

  auto drive = [&](uint8_t rst, uint8_t flag_in, uint8_t d_a) {
    v.clk_a_rst = rst; v.flag_in = flag_in; v.d_a = d_a;
    f.clk_a_rst = rst; f.flag_in = flag_in; f.d_a = d_a;
    r.clk_a_rst = rst; r.flag_in = flag_in; r.d_a = d_a;
  };
  auto assert_rst = [&]() {
    v.clk_a_rst = 1; v.eval();
    f.clk_a_rst = 1; f.apply_async_reset_clk_a();
    r.clk_a_rst = 1; r.apply_async_reset_clk_a();
  };
  auto step_a = [&]() {
    v.clk_a = 0; v.eval(); v.clk_a = 1; v.eval(); v.clk_a = 0; v.eval();
    f.step_clk_a_checked();
    r.step_clk_a_checked();
  };
  auto step_b = [&]() {
    v.clk_b = 0; v.eval(); v.clk_b = 1; v.eval(); v.clk_b = 0; v.eval();
    f.step_clk_b();
    r.step_clk_b();
  };

  // Drive q_a to 42 first so we can verify q_b resets immediately while q_a waits for clk_a.
  drive(0, 1, 42);
  step_a();
  if (!outputs_match(v, f, r) || f.q_a != 42) {
    std::fprintf(stderr, "initial step_a mismatch\n");
    return 1;
  }
  drive(1, 1, 55);
  assert_rst();
  // q_b must be 9 immediately via async assert, while q_a remains 42 until clk_a posedge.
  if (!outputs_match(v, f, r) || f.q_b != 9 || f.q_a != 42) {
    std::fprintf(stderr, "sync-src immediate reset mismatch: q_a=%u q_b=%u\n", f.q_a, f.q_b);
    return 1;
  }
  step_a();
  if (!outputs_match(v, f, r) || f.q_a != 1) {
    std::fprintf(stderr, "q_a sync reset mismatch: q_a=%u\n", f.q_a);
    return 1;
  }

  uint64_t rng = 0xfeedfacecafe9876ULL;
  for (size_t i = 0; i < 2048; ++i) {
    uint64_t x = xorshift(rng);
    uint8_t rst = ((i % 73) == 10 || (i % 73) == 11) ? 1 : 0;
    uint8_t flag_in = (x >> 1) & 1;
    uint8_t d_a = static_cast<uint8_t>((x >> 8) & 0xff);
    uint8_t which = (x >> 2) & 3;
    drive(rst, flag_in, d_a);
    if (rst) {
      assert_rst();
    }
    if (which == 0 || which == 2 || which == 3) step_a();
    if (which == 1 || which == 2 || which == 3) step_b();
    v.eval(); f.eval_comb(); r.eval_comb();
    if (!outputs_match(v, f, r)) {
      std::fprintf(stderr, "sync cross mismatch at iter %zu: v=(%u,%u,%u) f=(%u,%u,%u) r=(%u,%u,%u)\n",
                   i, (unsigned)v.q_a, (unsigned)v.q_b, (unsigned)v.sync_b,
                   (unsigned)f.q_a, (unsigned)f.q_b, (unsigned)f.sync_b,
                   (unsigned)r.q_a, (unsigned)r.q_b, (unsigned)r.sync_b);
      return 1;
    }
  }
  std::printf("OK SyncCrossEquiv\n");
  return 0;
}
"#;
    let out_sync = run_verilator_compare(
        "sync_cross",
        "SyncCrossEquiv",
        &ssv,
        &sfused,
        &sref,
        sync_harness,
    );
    assert!(out_sync.contains("OK SyncCrossEquiv"), "{out_sync}");
}

#[test]
fn equiv_divided_clocks_and_aligned_crossings_against_verilator() {
    let src = r#"
module Downsample(ts: Timing, fast: Clock)
where ts.clock == fast.divide(2) {
  input x(ts.on(fast)): Int(8);
  output reg y(ts + 1): Int(8) = 0#8;
} {
  seq ts.clock {
    y = x;
  }
}

module Upsample(ts: Timing, fast: Clock)
where ts.clock == fast.divide(2) {
  input x(ts): Int(8);
  output reg y(ts.on(fast) + 1): Int(8) = 0#8;
  output comb_out(ts.on(fast)): Int(8);
} {
  seq fast {
    y = x;
  }
  assign comb_out = x;
}

module DivRam(clk: Clock) {
  input raddr(Dynamic(clk)): Array(Bits(2), 1);
  output rdata(Dynamic(clk)): Array(Bits(8), 1);
  input waddr(Dynamic(clk)): Array(Bits(2), 1);
  input wdata(Dynamic(clk)): Array(Bits(8), 1);
  input wmask(Dynamic(clk)): Array(Bits(1), 1);
} {
  memory(clk, 4, true, 0);
}

@top
module DivEquiv(fast: Clock(reset: sync)) {
  let slow = fast.divide(2);
  let ts = Timing(slow);
  input en(Dynamic(fast)): Bits(1);
  input x(Dynamic(fast)): Int(8);
  input x_s(ts.on(fast)): Int(8);
  input addr(Dynamic(fast)): Bits(2);
  input wen(Dynamic(fast)): Bits(1);
  output out_down(Dynamic(fast)): Int(8);
  output out_up_reg(Dynamic(fast)): Int(8);
  output out_up_comb(Dynamic(fast)): Int(8);
  output out_p1(Dynamic(fast)): Int(8);
  output out_m3(Dynamic(fast)): Int(8);
  output out_c4(Dynamic(fast)): Int(8);
  output out_d4_p2(Dynamic(fast)): Int(8);
  output out_dg(Dynamic(fast)): Int(8);
  output out_gd(Dynamic(fast)): Int(8);
  output out_reg(Dynamic(fast)): Int(8);
  output out_ram(Dynamic(fast)): Bits(8);
} {
  mod down = Downsample(ts, fast);
  assign down.x = x_s;

  mod up = Upsample(ts + 1, fast);
  assign up.x = down.y;

  let d2_p1 = fast.divide(2, phase: 1);
  reg r_p1(Dynamic(d2_p1)): Int(8) = 0#8;
  seq d2_p1 { r_p1 = x; }

  let m3 = fast.divide(3, phase: 1);
  reg r_m3(Dynamic(m3)): Int(8) = 0#8;
  seq m3 {
    assert(r_m3 == r_m3, "m3 tautology");
    r_m3 = x + 3#8;
  }

  let c4 = slow.divide(2);
  reg r_c4(Dynamic(c4)): Int(8) = 0#8;
  seq c4 { r_c4 = x; }

  let d4_p2 = fast.divide(4, phase: 2);
  reg r_d4_p2(Dynamic(d4_p2)): Int(8) = 0#8;
  seq d4_p2 { r_d4_p2 = r_d4_p2 + 1#8; }

  let dg = slow.gate(en);
  let gd = fast.gate(en).divide(2);
  reg r_dg(Dynamic(dg)): Int(8) = 0#8;
  reg r_gd(Dynamic(gd)): Int(8) = 0#8;
  seq dg { r_dg = x; }
  seq gd { r_gd = x; }

  logic slow_in(ts): Int(8) = x_s;
  assign out_reg = Reg(slow_in, reset: 0#8);

  mod ram = DivRam(slow);
  comb {
    ram.raddr[0] = addr;
    ram.waddr[0] = addr;
    ram.wdata[0] = x.castTo(Bits(8));
    ram.wmask[0] = wen;
  }

  assign {
    out_down = down.y;
    out_up_reg = up.y;
    out_up_comb = up.comb_out;
    out_p1 = r_p1;
    out_m3 = r_m3;
    out_c4 = r_c4;
    out_d4_p2 = r_d4_p2;
    out_dg = r_dg;
    out_gd = r_gd;
    out_ram = ram.rdata[0];
  }
}
"#;
    let (_design, sv, fused_hpp, ref_hpp, _report) = compile_source(src);
    let harness = r#"
#include <cstdint>
#include <cstdio>
#include "VDivEquiv.h"
#include "fused.sim.hpp"
#include "ref.sim.hpp"

static uint64_t xorshift(uint64_t& s) {
  s ^= s << 13; s ^= s >> 7; s ^= s << 17; return s;
}

static bool outputs_match(const VDivEquiv& v, const FusedSim& f, const RefSim& r) {
  return f.out_down == v.out_down && r.out_down == v.out_down
      && f.out_up_reg == v.out_up_reg && r.out_up_reg == v.out_up_reg
      && f.out_up_comb == v.out_up_comb && r.out_up_comb == v.out_up_comb
      && f.out_p1 == v.out_p1 && r.out_p1 == v.out_p1
      && f.out_m3 == v.out_m3 && r.out_m3 == v.out_m3
      && f.out_c4 == v.out_c4 && r.out_c4 == v.out_c4
      && f.out_d4_p2 == v.out_d4_p2 && r.out_d4_p2 == v.out_d4_p2
      && f.out_dg == v.out_dg && r.out_dg == v.out_dg
      && f.out_gd == v.out_gd && r.out_gd == v.out_gd
      && f.out_reg == v.out_reg && r.out_reg == v.out_reg
      && f.out_ram == v.out_ram && r.out_ram == v.out_ram;
}

int main() {
  VDivEquiv v;
  FusedSim f;
  RefSim r;
  f.neo_capture_assertions = true;
  r.neo_capture_assertions = true;

  auto drive = [&](uint8_t rst, uint8_t en, int8_t x, int8_t x_s, uint8_t addr, uint8_t wen) {
    uint8_t ux = static_cast<uint8_t>(x);
    uint8_t uxs = static_cast<uint8_t>(x_s);
    v.fast_rst = rst; v.en = en; v.x = ux; v.x_s = uxs; v.addr = addr; v.wen = wen;
    f.fast_rst = rst; f.en = en; f.x = ux; f.x_s = uxs; f.addr = addr; f.wen = wen;
    r.fast_rst = rst; r.en = en; r.x = ux; r.x_s = uxs; r.addr = addr; r.wen = wen;
  };
  auto step = [&]() {
    v.fast = 0; v.eval(); v.fast = 1; v.eval(); v.fast = 0; v.eval();
    f.step_fast_checked();
    r.step_fast_checked();
  };

  v.fast = 0;
  drive(1, 0, 0, 0, 0, 0);
  v.eval();
  step();

  uint64_t rng = 0x123456789abcdef0ULL;
  for (size_t i = 0; i < 12000; ++i) {
    uint64_t w = xorshift(rng);
    uint8_t rst = (i % 257 == 100 || i % 257 == 101) ? 1 : 0;
    size_t seg = (i / 256) % 4;
    uint8_t en = (seg == 0) ? 1 : (seg == 1) ? ((w >> 1) & 1) : (seg == 2) ? ((w % 5) == 0) : ((i % 3) != 0);
    int8_t x = static_cast<int8_t>((w >> 8) & 0xff);
    int8_t x_s = static_cast<int8_t>((w >> 16) & 0xff);
    uint8_t addr = (w >> 2) & 3;
    uint8_t wen = (w >> 4) & 1;

    drive(rst, en, x, x_s, addr, wen);
    step();
    v.eval(); f.eval_comb(); r.eval_comb();
    if (!outputs_match(v, f, r)) {
      std::fprintf(stderr,
        "div equiv mismatch at cycle %zu:\n"
        "  down=(%lld,%lld,%lld) up_r=(%lld,%lld,%lld) up_c=(%lld,%lld,%lld)\n"
        "  p1=(%lld,%lld,%lld) m3=(%lld,%lld,%lld) c4=(%lld,%lld,%lld) d4p2=(%lld,%lld,%lld)\n"
        "  dg=(%lld,%lld,%lld) gd=(%lld,%lld,%lld) reg=(%lld,%lld,%lld) ram=(%lld,%lld,%lld)\n",
        i,
        (long long)v.out_down, (long long)f.out_down, (long long)r.out_down,
        (long long)v.out_up_reg, (long long)f.out_up_reg, (long long)r.out_up_reg,
        (long long)v.out_up_comb, (long long)f.out_up_comb, (long long)r.out_up_comb,
        (long long)v.out_p1, (long long)f.out_p1, (long long)r.out_p1,
        (long long)v.out_m3, (long long)f.out_m3, (long long)r.out_m3,
        (long long)v.out_c4, (long long)f.out_c4, (long long)r.out_c4,
        (long long)v.out_d4_p2, (long long)f.out_d4_p2, (long long)r.out_d4_p2,
        (long long)v.out_dg, (long long)f.out_dg, (long long)r.out_dg,
        (long long)v.out_gd, (long long)f.out_gd, (long long)r.out_gd,
        (long long)v.out_reg, (long long)f.out_reg, (long long)r.out_reg,
        (long long)v.out_ram, (long long)f.out_ram, (long long)r.out_ram);
      return 1;
    }
    if (f.neo_assertion_failure || r.neo_assertion_failure) {
      std::fprintf(stderr, "unexpected assertion failure at cycle %zu: %s\n",
                   i, f.neo_assertion_failure ? f.neo_assertion_failure : r.neo_assertion_failure);
      return 1;
    }
  }
  std::printf("OK DivEquiv (12000 cycles)\n");
  return 0;
}
"#;
    let out = run_verilator_compare("div_equiv", "DivEquiv", &sv, &fused_hpp, &ref_hpp, harness);
    assert!(out.contains("OK DivEquiv"), "{out}");
}

#[test]
fn equiv_module_clock_outputs_against_verilator() {
    let src = r#"
module ClockDiv(clk_in: Clock) {
  output clk4: Clock = clk_in.divide(4);
  output clk4_p2: Clock = clk_in.divide(4, phase: 2);
  output reg tick_cnt(Dynamic(clk4)): Int(8) = 0#8;
} {
  seq clk4 { tick_cnt = tick_cnt + 1#8; }
}

@top
module ModClockOutEquiv(fast: Clock(reset: sync)) {
  let t4 = Timing(fast.divide(4));
  input x(Dynamic(fast)): Int(8);
  input x_s(t4.on(fast)): Int(8);
  output out_cap4(Dynamic(fast)): Int(8);
  output out_p2(Dynamic(fast)): Int(8);
  output out_cnt(Dynamic(fast)): Int(8);
} {
  mod div = ClockDiv(fast);
  reg cap4(t4 + 1): Int(8) = 0#8;
  seq div.clk4 { cap4 = x_s; }

  reg rp2(Dynamic(div.clk4_p2)): Int(8) = 0#8;
  seq div.clk4_p2 { rp2 = x ^ 0x3c#8; }

  assign {
    out_cap4 = cap4;
    out_p2 = rp2;
    out_cnt = div.tick_cnt;
  }
}
"#;
    let (_design, sv, fused_hpp, ref_hpp, _report) = compile_source(src);
    let harness = r#"
#include <cstdint>
#include <cstdio>
#include "VModClockOutEquiv.h"
#include "fused.sim.hpp"
#include "ref.sim.hpp"

static uint64_t xorshift(uint64_t& s) {
  s ^= s << 13; s ^= s >> 7; s ^= s << 17; return s;
}

int main() {
  VModClockOutEquiv v;
  FusedSim f;
  RefSim r;
  f.neo_capture_assertions = true;
  r.neo_capture_assertions = true;

  auto drive = [&](uint8_t rst, uint8_t x, uint8_t x_s) {
    v.fast_rst = rst; v.x = x; v.x_s = x_s;
    f.fast_rst = rst; f.x = x; f.x_s = x_s;
    r.fast_rst = rst; r.x = x; r.x_s = x_s;
  };
  auto step = [&]() {
    v.fast = 0; v.eval(); v.fast = 1; v.eval(); v.fast = 0; v.eval();
    f.step_fast_checked();
    r.step_fast_checked();
  };

  v.fast = 0;
  drive(1, 0, 0);
  v.eval();
  step();

  uint64_t rng = 0xfeedfacecafebeefULL;
  for (size_t i = 0; i < 4000; ++i) {
    uint64_t w = xorshift(rng);
    uint8_t rst = (i % 199 == 50) ? 1 : 0;
    uint8_t x = static_cast<uint8_t>(w & 0xff);
    uint8_t x_s = static_cast<uint8_t>((w >> 8) & 0xff);
    drive(rst, x, x_s);
    step();
    v.eval(); f.eval_comb(); r.eval_comb();
    if (f.out_cap4 != v.out_cap4 || r.out_cap4 != v.out_cap4 ||
        f.out_p2 != v.out_p2 || r.out_p2 != v.out_p2 ||
        f.out_cnt != v.out_cnt || r.out_cnt != v.out_cnt) {
      std::fprintf(stderr, "mismatch at %zu\n", i);
      return 1;
    }
  }
  std::printf("OK ModClockOutEquiv (4000 cycles)\n");
  return 0;
}
"#;
    let out = run_verilator_compare(
        "mod_clock_outs",
        "ModClockOutEquiv",
        &sv,
        &fused_hpp,
        &ref_hpp,
        harness,
    );
    assert!(out.contains("OK ModClockOutEquiv"), "{out}");
}

#[test]
fn equiv_multibit_cdc_against_verilator() {
    let src = r#"
struct Pair {
  hi: Bits(3),
  lo: Int(5),
}

module DualRam(wr_clk: Clock, rd_clk: Clock, sync_rd: Bool) {
  input raddr(Dynamic(rd_clk)): Array(Bits(3), 1);
  output rdata(Dynamic(rd_clk)): Array(Bits(16), 1);
  input waddr(Dynamic(wr_clk)): Array(Bits(3), 1);
  input wdata(Dynamic(wr_clk)): Array(Bits(16), 1);
  input wmask(Dynamic(wr_clk)): Array(Bits(2), 1);
} {
  memory(wr_clk, rd_clk, 8, sync_rd, 0);
}

@top
module MultibitCdcEquiv(clk_a: Clock(reset: async), clk_b: Clock(reset: sync)) {
  input en_a(Dynamic(clk_a)): Bits(1);
  input in_hi(Dynamic(clk_a)): Bits(3);
  input in_lo(Dynamic(clk_a)): Int(5);
  input hs_push(Dynamic(clk_a)): Bits(1);
  input hs_rdy_b(Dynamic(clk_b)): Bits(1);
  input f4_push(Dynamic(clk_a)): Bits(1);
  input f4_d(Dynamic(clk_a)): Int(8);
  input f4_rdy_b(Dynamic(clk_b)): Bits(1);
  input f2_push(Dynamic(clk_a)): Bits(1);
  input f2_d(Dynamic(clk_a)): Bits(4);
  input f2_rdy_b(Dynamic(clk_b)): Bits(1);
  input wa(Dynamic(clk_a)): Bits(3);
  input wd(Dynamic(clk_a)): Bits(16);
  input wm(Dynamic(clk_a)): Bits(2);
  input ra(Dynamic(clk_b)): Bits(3);

  output uc0_hi(Dynamic(clk_b)): Bits(3);
  output uc0_lo(Dynamic(clk_b)): Int(5);
  output uc2_hi(Dynamic(clk_b)): Bits(3);
  output uc2_lo(Dynamic(clk_b)): Int(5);
  output g8(Dynamic(clk_b)): Int(8);
  output g1(Dynamic(clk_b)): Bits(1);
  output hs_enq_rdy(Dynamic(clk_a)): Bits(1);
  output hs_vld(Dynamic(clk_b)): Bits(1);
  output hs_out_hi(Dynamic(clk_b)): Bits(3);
  output hs_out_lo(Dynamic(clk_b)): Int(5);
  output f4_enq_rdy(Dynamic(clk_a)): Bits(1);
  output f4_vld(Dynamic(clk_b)): Bits(1);
  output f4_out_d(Dynamic(clk_b)): Int(8);
  output f2_enq_rdy(Dynamic(clk_a)): Bits(1);
  output f2_vld(Dynamic(clk_b)): Bits(1);
  output f2_out_d(Dynamic(clk_b)): Bits(4);
  output ram_s_q(Dynamic(clk_b)): Bits(16);
  output ram_c_q(Dynamic(clk_b)): Bits(16);
} {
  let g_a = clk_a.gate(en_a);
  reg src_pair(Dynamic(clk_a)): Pair = Pair.{ hi: 0#3, lo: 0#5 };
  reg cnt8(Dynamic(clk_a)): Int(8) = 0#8;
  reg bit1(Dynamic(clk_a)): Bits(1) = 0#1;
  seq clk_a {
    src_pair = Pair.{ hi: in_hi, lo: in_lo };
    cnt8 = cnt8 + 1#8;
    bit1 = ~bit1;
  }

  let uc0 = UnsafeCross(src_pair, clk_b);
  reg uc2(Dynamic(clk_b)): Pair noreset;
  seq clk_b {
    uc2 = UnsafeCross(src_pair, clk_b, stages: 2);
  }
  assign {
    uc0_hi = uc0.hi;
    uc0_lo = uc0.lo;
    uc2_hi = uc2.hi;
    uc2_lo = uc2.lo;
    g8 = GraySync(cnt8, clk_b);
    g1 = GraySync(bit1, clk_b, stages: 3);
  }

  mod hs = HandshakeSync(Pair, g_a, clk_b);
  assign {
    hs.enq.req = if hs_push { .Valid(Pair.{ hi: in_hi, lo: in_lo }) } else { .Invalid };
    hs.deq.ready = hs_rdy_b;
    hs_enq_rdy = hs.enq.ready;
    hs_vld = match hs.deq.req { Valid(_) => 1#1, Invalid => 0#1 };
    hs_out_hi = match hs.deq.req { Valid(p) => p.hi, Invalid => 0#3 };
    hs_out_lo = match hs.deq.req { Valid(p) => p.lo, Invalid => 0#5 };
  }

  mod f4 = AsyncFifo(Int(8), 4, clk_a, clk_b);
  assign {
    f4.enq.req = if f4_push { .Valid(f4_d) } else { .Invalid };
    f4.deq.ready = f4_rdy_b;
    f4_enq_rdy = f4.enq.ready;
    f4_vld = match f4.deq.req { Valid(_) => 1#1, Invalid => 0#1 };
    f4_out_d = match f4.deq.req { Valid(x) => x, Invalid => 0#8 };
  }

  mod f2 = AsyncFifo(Bits(4), 2, clk_a, clk_b, stages: 3);
  assign {
    f2.enq.req = if f2_push { .Valid(f2_d) } else { .Invalid };
    f2.deq.ready = f2_rdy_b;
    f2_enq_rdy = f2.enq.ready;
    f2_vld = match f2.deq.req { Valid(_) => 1#1, Invalid => 0#1 };
    f2_out_d = match f2.deq.req { Valid(x) => x, Invalid => 0#4 };
  }

  mod ram_s = DualRam(clk_a, clk_b, true);
  mod ram_c = DualRam(clk_a, clk_b, false);
  comb {
    ram_s.waddr[0] = wa;
    ram_s.wdata[0] = wd;
    ram_s.wmask[0] = wm;
    ram_s.raddr[0] = ra;
    ram_c.waddr[0] = wa;
    ram_c.wdata[0] = wd;
    ram_c.wmask[0] = wm;
    ram_c.raddr[0] = ra;
  }
  assign {
    ram_s_q = ram_s.rdata[0];
    ram_c_q = ram_c.rdata[0];
  }
}
"#;
    let (_design, sv, fused_hpp, ref_hpp, _report) = compile_source(src);
    let harness = r#"
#include <cstdint>
#include <cstdio>
#include "VMultibitCdcEquiv.h"
#include "fused.sim.hpp"
#include "ref.sim.hpp"

static uint64_t xorshift(uint64_t& s) {
  s ^= s << 13; s ^= s >> 7; s ^= s << 17; return s;
}

static bool outputs_match(const VMultibitCdcEquiv& v, const FusedSim& f, const RefSim& r) {
  return f.uc0_hi == v.uc0_hi && r.uc0_hi == v.uc0_hi
      && f.uc0_lo == v.uc0_lo && r.uc0_lo == v.uc0_lo
      && f.uc2_hi == v.uc2_hi && r.uc2_hi == v.uc2_hi
      && f.uc2_lo == v.uc2_lo && r.uc2_lo == v.uc2_lo
      && f.g8 == v.g8 && r.g8 == v.g8
      && f.g1 == v.g1 && r.g1 == v.g1
      && f.hs_enq_rdy == v.hs_enq_rdy && r.hs_enq_rdy == v.hs_enq_rdy
      && f.hs_vld == v.hs_vld && r.hs_vld == v.hs_vld
      && f.hs_out_hi == v.hs_out_hi && r.hs_out_hi == v.hs_out_hi
      && f.hs_out_lo == v.hs_out_lo && r.hs_out_lo == v.hs_out_lo
      && f.f4_enq_rdy == v.f4_enq_rdy && r.f4_enq_rdy == v.f4_enq_rdy
      && f.f4_vld == v.f4_vld && r.f4_vld == v.f4_vld
      && f.f4_out_d == v.f4_out_d && r.f4_out_d == v.f4_out_d
      && f.f2_enq_rdy == v.f2_enq_rdy && r.f2_enq_rdy == v.f2_enq_rdy
      && f.f2_vld == v.f2_vld && r.f2_vld == v.f2_vld
      && f.f2_out_d == v.f2_out_d && r.f2_out_d == v.f2_out_d
      && f.ram_s_q == v.ram_s_q && r.ram_s_q == v.ram_s_q
      && f.ram_c_q == v.ram_c_q && r.ram_c_q == v.ram_c_q;
}

int main() {
  VMultibitCdcEquiv v;
  FusedSim f;
  RefSim r;
  f.neo_capture_assertions = true;
  r.neo_capture_assertions = true;

  auto drive = [&](uint8_t rst_a, uint8_t rst_b, uint8_t en_a,
                   uint8_t in_hi, uint8_t in_lo,
                   uint8_t hs_push, uint8_t hs_rdy_b,
                   uint8_t f4_push, uint8_t f4_d, uint8_t f4_rdy_b,
                   uint8_t f2_push, uint8_t f2_d, uint8_t f2_rdy_b,
                   uint8_t wa, uint16_t wd, uint8_t wm, uint8_t ra) {
    v.clk_a_rst = rst_a; v.clk_b_rst = rst_b; v.en_a = en_a;
    v.in_hi = in_hi; v.in_lo = in_lo;
    v.hs_push = hs_push; v.hs_rdy_b = hs_rdy_b;
    v.f4_push = f4_push; v.f4_d = f4_d; v.f4_rdy_b = f4_rdy_b;
    v.f2_push = f2_push; v.f2_d = f2_d; v.f2_rdy_b = f2_rdy_b;
    v.wa = wa; v.wd = wd; v.wm = wm; v.ra = ra;

    f.clk_a_rst = rst_a; f.clk_b_rst = rst_b; f.en_a = en_a;
    f.in_hi = in_hi; f.in_lo = in_lo;
    f.hs_push = hs_push; f.hs_rdy_b = hs_rdy_b;
    f.f4_push = f4_push; f.f4_d = f4_d; f.f4_rdy_b = f4_rdy_b;
    f.f2_push = f2_push; f.f2_d = f2_d; f.f2_rdy_b = f2_rdy_b;
    f.wa = wa; f.wd = wd; f.wm = wm; f.ra = ra;

    r.clk_a_rst = rst_a; r.clk_b_rst = rst_b; r.en_a = en_a;
    r.in_hi = in_hi; r.in_lo = in_lo;
    r.hs_push = hs_push; r.hs_rdy_b = hs_rdy_b;
    r.f4_push = f4_push; r.f4_d = f4_d; r.f4_rdy_b = f4_rdy_b;
    r.f2_push = f2_push; r.f2_d = f2_d; r.f2_rdy_b = f2_rdy_b;
    r.wa = wa; r.wd = wd; r.wm = wm; r.ra = ra;
  };
  auto step_a = [&]() {
    v.clk_a = 0; v.eval(); v.clk_a = 1; v.eval(); v.clk_a = 0; v.eval();
    f.step_clk_a_checked();
    r.step_clk_a_checked();
  };
  auto step_b = [&]() {
    v.clk_b = 0; v.eval(); v.clk_b = 1; v.eval(); v.clk_b = 0; v.eval();
    f.step_clk_b_checked();
    r.step_clk_b_checked();
  };

  v.clk_a = 0; v.clk_b = 0;
  drive(1, 1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0);
  v.eval();
  f.apply_async_reset_clk_a();
  r.apply_async_reset_clk_a();
  step_a(); step_b(); step_a(); step_b();
  drive(0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0);
  v.eval(); f.eval_comb(); r.eval_comb();
  if (!outputs_match(v, f, r)) {
    std::fprintf(stderr, "post-reset mismatch\n");
    return 1;
  }

  uint64_t rng = 0x9e3779b97f4a7c15ULL;
  for (size_t i = 0; i < 4000; ++i) {
    uint64_t w0 = xorshift(rng);
    uint64_t w1 = xorshift(rng);
    uint8_t rst_a = (i % 500 == 120) ? 1 : 0;
    uint8_t rst_b = (i % 500 == 121) ? 1 : 0;
    uint8_t en_a = (w0 >> 0) & 1;
    uint8_t in_hi = (w0 >> 1) & 0x7;
    uint8_t in_lo = (w0 >> 4) & 0x1f;
    uint8_t hs_push = (w0 >> 9) & 1;
    uint8_t hs_rdy_b = (w0 >> 10) & 1;
    uint8_t f4_push = (w0 >> 11) & 1;
    uint8_t f4_d = (w0 >> 12) & 0xff;
    uint8_t f4_rdy_b = (w0 >> 20) & 1;
    uint8_t f2_push = (w0 >> 21) & 1;
    uint8_t f2_d = (w0 >> 22) & 0xf;
    uint8_t f2_rdy_b = (w0 >> 26) & 1;
    uint8_t wa = (w1 >> 0) & 0x7;
    uint16_t wd = static_cast<uint16_t>((w1 >> 3) & 0xffff);
    uint8_t wm = (w1 >> 19) & 0x3;
    uint8_t ra = (w1 >> 21) & 0x7;

    drive(rst_a, rst_b, en_a, in_hi, in_lo, hs_push, hs_rdy_b,
          f4_push, f4_d, f4_rdy_b, f2_push, f2_d, f2_rdy_b, wa, wd, wm, ra);
    if (rst_a) {
      v.eval();
      f.apply_async_reset_clk_a();
      r.apply_async_reset_clk_a();
    } else {
      v.eval(); f.eval_comb(); r.eval_comb();
    }
    if (!outputs_match(v, f, r)) {
      std::fprintf(stderr, "pre-edge comb mismatch at %zu\n", i);
      return 1;
    }

    uint8_t edge_sel = (w0 >> 28) & 3;
    if (edge_sel != 0) {
      step_a();
    }
    if (edge_sel != 1) {
      step_b();
    }
    v.eval(); f.eval_comb(); r.eval_comb();
    if (!outputs_match(v, f, r)) {
      std::fprintf(stderr, "post-edge mismatch at %zu (edge_sel=%u)\n", i, edge_sel);
      std::fprintf(stderr, "  uc0=(%u,%u vs f=%u,%u r=%u,%u) uc2=(%u,%u vs f=%u,%u r=%u,%u)\n",
                   v.uc0_hi, v.uc0_lo, f.uc0_hi, f.uc0_lo, r.uc0_hi, r.uc0_lo,
                   v.uc2_hi, v.uc2_lo, f.uc2_hi, f.uc2_lo, r.uc2_hi, r.uc2_lo);
      std::fprintf(stderr, "  g8=(v=%u f=%u r=%u) g1=(v=%u f=%u r=%u)\n",
                   v.g8, f.g8, r.g8, v.g1, f.g1, r.g1);
      std::fprintf(stderr, "  hs=(v=%u,%u,%u,%u f=%u,%u,%u,%u r=%u,%u,%u,%u)\n",
                   v.hs_enq_rdy, v.hs_vld, v.hs_out_hi, v.hs_out_lo,
                   f.hs_enq_rdy, f.hs_vld, f.hs_out_hi, f.hs_out_lo,
                   r.hs_enq_rdy, r.hs_vld, r.hs_out_hi, r.hs_out_lo);
      std::fprintf(stderr, "  f4=(v=%u,%u,%u f=%u,%u,%u r=%u,%u,%u) f2=(v=%u,%u,%u f=%u,%u,%u r=%u,%u,%u)\n",
                   v.f4_enq_rdy, v.f4_vld, v.f4_out_d,
                   f.f4_enq_rdy, f.f4_vld, f.f4_out_d,
                   r.f4_enq_rdy, r.f4_vld, r.f4_out_d,
                   v.f2_enq_rdy, v.f2_vld, v.f2_out_d,
                   f.f2_enq_rdy, f.f2_vld, f.f2_out_d,
                   r.f2_enq_rdy, r.f2_vld, r.f2_out_d);
      std::fprintf(stderr, "  ram=(v=%u,%u f=%u,%u r=%u,%u)\n",
                   v.ram_s_q, v.ram_c_q, f.ram_s_q, f.ram_c_q, r.ram_s_q, r.ram_c_q);
      return 1;
    }
  }
  std::printf("OK MultibitCdcEquiv (4000 steps)\n");
  return 0;
}
"#;
    let out = run_verilator_compare(
        "multibit_cdc_equiv",
        "MultibitCdcEquiv",
        &sv,
        &fused_hpp,
        &ref_hpp,
        harness,
    );
    assert!(out.contains("OK MultibitCdcEquiv"), "{out}");
}
