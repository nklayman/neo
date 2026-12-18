//! Differential equivalence and TSAN race-freedom tests for CPU multicore `neo-sim`.
//!
//! Covers all 4 multicore axes plus RepCut intra-cycle partitioning:
//! 1. OpenLoopVectorized time-parallel batching (ungated, Option/InvalidGuard, gated/stallable).
//! 2. Multi-clock independent domain parallelism (`step_domains_parallel`, `step_batch_domains_soa`).
//! 3. Multi-instance `<Class>Swarm` worker wrapper (`reset_all`, `step_all`, `run_all`, `for_each_parallel`).
//! 4. RepCut replication-aided 1-barrier/cycle intra-cycle partitioning (`threads >= 2`),
//!    verified against `threads == 1` (and Verilator when installed) and runtime `set_threads`.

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
        let path = std::env::temp_dir().join(format!("neo_mt_sim_{prefix}_{pid}_{id}"));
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

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

fn find_cpp_compiler() -> &'static str {
    for cand in ["clang++-22", "clang++", "g++"] {
        if let Ok(out) = Command::new(cand).arg("--version").output()
            && out.status.success()
        {
            return cand;
        }
    }
    panic!("No C++20 compiler found (probed clang++-22, clang++, g++)");
}

fn has_verilator() -> bool {
    Command::new("verilator")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
}

fn compile_neo_source(source: &str) -> IrDesign {
    let provider = MemorySourceProvider::new().with_file("/proj/src/main.neo", source);
    let mut ws = Workspace::new();
    let prog = ws
        .load_program(
            Path::new("/proj/src/main.neo"),
            Path::new("/proj/src"),
            &provider,
        )
        .expect("load_program");
    elaborate_loaded(&ws, &prog)
}

fn compile_neo_project(entry: &Path) -> IrDesign {
    let provider = PhysicalSourceProvider;
    let mut ws = Workspace::new();
    let (_cfg, prog) = ws
        .load_project(entry, &provider, None)
        .expect("load_project");
    elaborate_loaded(&ws, &prog)
}

fn elaborate_loaded(ws: &Workspace, prog: &neo_workspace::LoadedProgram) -> IrDesign {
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
    design
}

fn emit_sim_cpp(
    design: &IrDesign,
    class_name: &str,
    threads: usize,
    force_partition: bool,
) -> (String, SimReport) {
    emit_sim_with_report(
        design,
        &SimOptions {
            fuse_pipelines: true,
            class_name: Some(class_name.to_string()),
            enable_trace: false,
            threads,
            force_partition,
            ..SimOptions::default()
        },
    )
    .expect("emit_sim_with_report")
}

fn compile_and_run_cpp(
    tag: &str,
    headers: &[(&str, &str)],
    main_cpp: &str,
    extra_flags: &[&str],
) -> String {
    let dir = TempDir::new(tag);
    for &(fname, content) in headers {
        fs::write(dir.path().join(fname), content).expect("write header");
    }
    let main_path = dir.path().join("main.cpp");
    fs::write(&main_path, main_cpp).expect("write main.cpp");
    let exe_path = dir.path().join("test_bin");

    let cxx = find_cpp_compiler();
    let mut cmd = Command::new(cxx);
    cmd.arg("-std=c++20")
        .arg("-O2")
        .arg("-pthread")
        .arg(format!("-I{}", dir.path().display()));
    for f in extra_flags {
        cmd.arg(f);
    }
    cmd.arg(&main_path).arg("-o").arg(&exe_path);

    let build = cmd.output().expect("run C++ compiler");
    if !build.status.success() {
        panic!(
            "C++ compile failed for {tag} ({cxx}):\n=== STDERR ===\n{}\n=== STDOUT ===\n{}",
            String::from_utf8_lossy(&build.stderr),
            String::from_utf8_lossy(&build.stdout),
        );
    }

    let run = Command::new(&exe_path).output().expect("run binary");
    let stdout = String::from_utf8_lossy(&run.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&run.stderr).into_owned();
    if !run.status.success() {
        panic!(
            "Test binary failed for {tag} (status {:?}):\n=== STDERR ===\n{stderr}\n=== STDOUT ===\n{stdout}",
            run.status.code()
        );
    }
    stdout
}

fn run_verilator_and_cpp(
    tag: &str,
    top_module: &str,
    sv: &str,
    headers: &[(&str, &str)],
    main_cpp: &str,
) {
    let dir = TempDir::new(tag);
    let sv_path = dir.path().join("dut.sv");
    let main_path = dir.path().join("main.cpp");
    let obj_dir = dir.path().join("obj");

    fs::write(&sv_path, sv).expect("write dut.sv");
    fs::write(&main_path, main_cpp).expect("write main.cpp");
    for &(fname, content) in headers {
        fs::write(dir.path().join(fname), content).expect("write header");
    }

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
        .arg(format!("-O2 -std=c++20 -pthread -I{}", dir.path().display()))
        .arg(&sv_path)
        .arg(&main_path)
        .output()
        .expect("run verilator");

    if !build.status.success() {
        panic!(
            "verilator build failed for {tag}:\n=== STDERR ===\n{}\n=== STDOUT ===\n{}",
            String::from_utf8_lossy(&build.stderr),
            String::from_utf8_lossy(&build.stdout),
        );
    }

    let exe = obj_dir.join(format!("V{top_module}"));
    let run = Command::new(&exe).output().expect("run compiled test");
    if !run.status.success() {
        panic!(
            "verilator equiv binary failed for {tag} (status {:?}):\n=== STDERR ===\n{}\n=== STDOUT ===\n{}",
            run.status.code(),
            String::from_utf8_lossy(&run.stderr),
            String::from_utf8_lossy(&run.stdout),
        );
    }
}

#[test]
fn mt_open_loop_ungated_and_option_guarded() {
    let ungated_src = r#"
module MixStage(k: UInt, t: Timing)
where k < 32 {
  input a(t): Int(32);
  output reg y(t + 1): Int(32);
} {
  seq t.clock {
    logic c(t): Int(32) = ((k * 0x9e3779b9 + 0x7f4a7c15) % 0x100000000).toInt(32);
    y = ((a + c) ^ ((a << 3#5) | (a >> 29#5))) + k.toInt(32);
  }
}

@top
module Pipe8(t: Timing) {
  input a(t): Int(32);
  output y(t + 8): Int(32);
} {
  mod s0 = MixStage(0, t);
  mod s1 = MixStage(1, t + 1);
  mod s2 = MixStage(2, t + 2);
  mod s3 = MixStage(3, t + 3);
  mod s4 = MixStage(4, t + 4);
  mod s5 = MixStage(5, t + 5);
  mod s6 = MixStage(6, t + 6);
  mod s7 = MixStage(7, t + 7);
  assign {
    s0.a = a; s1.a = s0.y; s2.a = s1.y; s3.a = s2.y;
    s4.a = s3.y; s5.a = s4.y; s6.a = s5.y; s7.a = s6.y;
    y = s7.y;
  }
}
"#;
    let opt_src = r#"
module OptStage(k: UInt, t: Timing)
where k < 32 {
  input req(t): Option(Int(32));
  output reg resp(t + 1): Option(Int(32));
} {
  seq t.clock {
    logic c(t): Int(32) = ((k * 0x9e3779b9 + 0x1234567) % 0x100000000).toInt(32);
    resp = match req {
      Valid(x) => .Valid(((x + c) ^ ((x << 5#5) | (x >> 27#5))) + k.toInt(32)),
      Invalid => .Invalid,
    };
  }
}

@top
module OptPipe8(t: Timing) {
  input req(t): Option(Int(32));
  output resp(t + 8): Option(Int(32));
} {
  mod s0 = OptStage(0, t);
  mod s1 = OptStage(1, t + 1);
  mod s2 = OptStage(2, t + 2);
  mod s3 = OptStage(3, t + 3);
  mod s4 = OptStage(4, t + 4);
  mod s5 = OptStage(5, t + 5);
  mod s6 = OptStage(6, t + 6);
  mod s7 = OptStage(7, t + 7);
  assign {
    s0.req = req; s1.req = s0.resp; s2.req = s1.resp; s3.req = s2.resp;
    s4.req = s3.resp; s5.req = s4.resp; s6.req = s5.resp; s7.req = s6.resp;
    resp = s7.resp;
  }
}
"#;

    let d_u = compile_neo_source(ungated_src);
    let d_o = compile_neo_source(opt_src);
    let (u_ref, rep_u1) = emit_sim_cpp(&d_u, "UngatedRef", 1, false);
    let (u_mt, rep_u4) = emit_sim_cpp(&d_u, "UngatedMt", 4, false);
    let (o_ref, rep_o1) = emit_sim_cpp(&d_o, "OptRef", 1, false);
    let (o_mt, rep_o4) = emit_sim_cpp(&d_o, "OptMt", 4, false);

    assert!(matches!(
        rep_u1.batch_strategies[0].1,
        BatchStrategy::OpenLoopVectorized { .. }
    ));
    assert!(matches!(
        rep_u4.batch_strategies[0].1,
        BatchStrategy::OpenLoopVectorized { .. }
    ));
    assert_eq!(rep_o1.invalid_guarded_islands, 1);
    assert_eq!(rep_o4.invalid_guarded_islands, 1);
    assert_eq!(rep_u4.threads, 4);
    assert!(!u_ref.contains("WorkerPool"));
    assert!(u_mt.contains("WorkerPool"));

    let harness = r#"
#include <cstdint>
#include <cstdio>
#include <vector>
#include "u_ref.hpp"
#include "u_mt.hpp"
#include "o_ref.hpp"
#include "o_mt.hpp"

int main() {
  const std::vector<size_t> lens = {0, 1, 15, 20000};
  for (size_t n : lens) {
    std::vector<uint32_t> in_a(n);
    std::vector<uint32_t> out_ref(n, 0), out_mt(n, 0), out_aos(n, 0);
    std::vector<UngatedRef::Inputs> aos_in(n);
    std::vector<UngatedRef::Outputs> ref_aos(n);
    std::vector<UngatedMt::Inputs> mt_aos_in(n);
    std::vector<UngatedMt::Outputs> mt_aos(n);
    for (size_t i = 0; i < n; ++i) {
      in_a[i] = static_cast<uint32_t>(i * 2654435761u + 0x13572468u);
      aos_in[i].a = in_a[i];
      mt_aos_in[i].a = in_a[i];
    }

    UngatedRef uref;
    UngatedMt umt;
    uref.step_batch_t_clk_soa(in_a.data(), out_ref.data(), n);
    umt.step_batch_t_clk_soa(in_a.data(), out_mt.data(), n);
    for (size_t i = 0; i < n; ++i) {
      if (out_ref[i] != out_mt[i]) {
        std::fprintf(stderr, "Ungated SoA mismatch n=%zu idx=%zu\n", n, i);
        return 1;
      }
    }

    UngatedRef uref2;
    UngatedMt umt2;
    umt2.set_threads(1u);
    uref2.step_batch_t_clk(aos_in.data(), ref_aos.data(), n);
    umt2.step_batch_t_clk(mt_aos_in.data(), mt_aos.data(), n);
    for (size_t i = 0; i < n; ++i) {
      if (ref_aos[i].y != mt_aos[i].y) {
        std::fprintf(stderr, "Ungated AoS set_threads(1) mismatch n=%zu idx=%zu\n", n, i);
        return 1;
      }
    }
    umt2.set_threads(4u);
    uref2.step_batch_t_clk(aos_in.data(), ref_aos.data(), n);
    umt2.step_batch_t_clk(mt_aos_in.data(), mt_aos.data(), n);
    for (size_t i = 0; i < n; ++i) {
      if (ref_aos[i].y != mt_aos[i].y) {
        std::fprintf(stderr, "Ungated AoS set_threads(4) mismatch n=%zu idx=%zu\n", n, i);
        return 1;
      }
    }

    std::vector<uint64_t> o_in(n), o_out_ref(n, 0), o_out_mt(n, 0);
    for (size_t i = 0; i < n; ++i) {
      uint64_t valid = ((i % 7) == 0 || (i > 100 && i < 200)) ? 1ULL : 0ULL;
      uint64_t payload = static_cast<uint32_t>(i * 0x9e3779b9u ^ 0xdeadbeefu);
      o_in[i] = (valid << 32) | payload;
    }
    OptRef oref;
    OptMt omt;
    oref.step_batch_t_clk_soa(o_in.data(), o_out_ref.data(), n);
    omt.step_batch_t_clk_soa(o_in.data(), o_out_mt.data(), n);
    for (size_t i = 0; i < n; ++i) {
      if (o_out_ref[i] != o_out_mt[i]) {
        std::fprintf(stderr, "Opt SoA mismatch n=%zu idx=%zu: %llu vs %llu\n",
                     n, i, (unsigned long long)o_out_ref[i], (unsigned long long)o_out_mt[i]);
        return 1;
      }
    }
  }
  return 0;
}
"#;

    compile_and_run_cpp(
        "open_loop_ungated_opt",
        &[
            ("u_ref.hpp", &u_ref),
            ("u_mt.hpp", &u_mt),
            ("o_ref.hpp", &o_ref),
            ("o_mt.hpp", &o_mt),
        ],
        harness,
        &[],
    );
}

#[test]
fn mt_open_loop_gated_stallable() {
    let src = r#"
module GatedStage(k: UInt, t: Timing)
where k < 32 {
  input d(t): Int(32);
  output reg q(t + 1): Int(32);
} {
  seq t.clock {
    logic c(t): Int(32) = ((k * 0x9e3779b9 + 0x11111111) % 0x100000000).toInt(32);
    q = ((d + c) ^ ((d << 4#5) | (d >> 28#5))) + k.toInt(32);
  }
}

module GatedPipe8Core(t: Timing) {
  input d(t): Int(32);
  output q(t + 8): Int(32);
} {
  mod s0 = GatedStage(0, t);
  mod s1 = GatedStage(1, t + 1);
  mod s2 = GatedStage(2, t + 2);
  mod s3 = GatedStage(3, t + 3);
  mod s4 = GatedStage(4, t + 4);
  mod s5 = GatedStage(5, t + 5);
  mod s6 = GatedStage(6, t + 6);
  mod s7 = GatedStage(7, t + 7);
  assign {
    s0.d = d; s1.d = s0.q; s2.d = s1.q; s3.d = s2.q;
    s4.d = s3.q; s5.d = s4.q; s6.d = s5.q; s7.d = s6.q;
    q = s7.q;
  }
}

@top
module GatedPipe8(clk: Clock) {
  input en(Dynamic(clk));
  input d(Dynamic(clk)): Int(32);
  output q(Dynamic(clk)): Int(32);
} {
  mod core = GatedPipe8Core(Dynamic(clk.gate(en)));
  assign {
    core.d = d;
    q = core.q;
  }
}
"#;
    let d = compile_neo_source(src);
    let (h_ref, rep1) = emit_sim_cpp(&d, "GatedRef", 1, false);
    let (h_mt, rep4) = emit_sim_cpp(&d, "GatedMt", 4, false);
    assert!(matches!(
        rep1.batch_strategies[0].1,
        BatchStrategy::OpenLoopVectorized { .. }
    ));
    assert!(matches!(
        rep4.batch_strategies[0].1,
        BatchStrategy::OpenLoopVectorized { .. }
    ));

    let harness = r#"
#include <cstdint>
#include <cstdio>
#include <vector>
#include "g_ref.hpp"
#include "g_mt.hpp"

int main() {
  const size_t n = 20000;
  std::vector<uint8_t> en(n);
  std::vector<uint32_t> d(n), q_ref(n), q_mt(n);

  // Sparse, bursty, all-0, all-1 patterns concatenated across batches.
  for (int pat = 0; pat < 4; ++pat) {
    for (size_t i = 0; i < n; ++i) {
      d[i] = static_cast<uint32_t>(i * 0x9e3779b9u + pat * 17u);
      if (pat == 0) en[i] = (i % 13 == 0) ? 1 : 0;        // sparse
      else if (pat == 1) en[i] = ((i / 17) % 3 != 0);     // bursty
      else if (pat == 2) en[i] = 0;                       // all 0
      else en[i] = 1;                                     // all 1
    }
    GatedRef ref;
    GatedMt mt;
    ref.step_batch_clk_soa(en.data(), d.data(), q_ref.data(), n);
    mt.step_batch_clk_soa(en.data(), d.data(), q_mt.data(), n);
    for (size_t i = 0; i < n; ++i) {
      if (q_ref[i] != q_mt[i]) {
        std::fprintf(stderr, "Gated SoA mismatch pat=%d idx=%zu\n", pat, i);
        return 1;
      }
    }
  }
  return 0;
}
"#;
    compile_and_run_cpp(
        "open_loop_gated",
        &[("g_ref.hpp", &h_ref), ("g_mt.hpp", &h_mt)],
        harness,
        &[],
    );
}

#[test]
fn mt_multi_clock_independent_open_loop_and_std() {
    let mc_pipe_src = r#"
module PipeStage4(k: UInt, t: Timing)
where k < 32 {
  input d(t): Int(32);
  output reg y(t + 1): Int(32);
} {
  seq t.clock {
    y = ((d + k.toInt(32)) ^ ((d << 2#5) | (d >> 30#5))) + 0x12345#32;
  }
}

module Pipe4(k: UInt, t: Timing)
where k < 16 {
  input d(t): Int(32);
  output y(t + 4): Int(32);
} {
  mod s0 = PipeStage4(k, t);
  mod s1 = PipeStage4(k + 1, t + 1);
  mod s2 = PipeStage4(k + 2, t + 2);
  mod s3 = PipeStage4(k + 3, t + 3);
  assign {
    s0.d = d; s1.d = s0.y; s2.d = s1.y; s3.d = s2.y;
    y = s3.y;
  }
}

@top
module DualOpenLoop(clk_a: Clock, clk_b: Clock) {
  input d_a(Dynamic(clk_a)): Int(32);
  output y_a(Dynamic(clk_a)): Int(32);
  input d_b(Dynamic(clk_b)): Int(32);
  output y_b(Dynamic(clk_b)): Int(32);
} {
  mod pa = Pipe4(1, Dynamic(clk_a));
  mod pb = Pipe4(9, Dynamic(clk_b));
  assign {
    pa.d = d_a;
    y_a = pa.y;
    pb.d = d_b;
    y_b = pb.y;
  }
}
"#;
    let d_open = compile_neo_source(mc_pipe_src);
    let (open_ref, rep_o1) = emit_sim_cpp(&d_open, "DualOpenRef", 1, false);
    let (open_mt, rep_o2) = emit_sim_cpp(&d_open, "DualOpenMt", 2, false);
    assert!(rep_o1.independent_clock_domains);
    assert!(rep_o2.independent_clock_domains);

    let mc_std_path = repo_root().join("examples/advanced/multi_clock/multi_clock.neo");
    let d_std = compile_neo_project(&mc_std_path);
    let (std_ref, rep_s1) = emit_sim_cpp(&d_std, "DualStdRef", 1, false);
    let (std_mt, rep_s2) = emit_sim_cpp(&d_std, "DualStdMt", 2, false);
    assert!(rep_s1.independent_clock_domains);
    assert!(rep_s2.independent_clock_domains);

    let harness = r#"
#include <cstdint>
#include <cstdio>
#include <vector>
#include "open_ref.hpp"
#include "open_mt.hpp"
#include "std_ref.hpp"
#include "std_mt.hpp"

int main() {
  // 1. Open-loop independent 2-clock domains.
  {
    const size_t n = 4096;
    std::vector<uint32_t> da(n), db(n), ya_ref(n), yb_ref(n), ya_mt(n), yb_mt(n);
    for (size_t i = 0; i < n; ++i) {
      da[i] = static_cast<uint32_t>(i * 1103515245u + 12345u);
      db[i] = static_cast<uint32_t>(i * 214013u + 2531011u);
    }
    DualOpenRef ref;
    DualOpenMt mt;
    for (size_t i = 0; i < n; ++i) {
      ref.d_a = da[i];
      ref.step_clk_a();
      ya_ref[i] = ref.y_a;
      ref.d_b = db[i];
      ref.step_clk_b();
      yb_ref[i] = ref.y_b;
    }
    mt.step_batch_domains_soa(da.data(), ya_mt.data(), n, db.data(), yb_mt.data(), n);
    for (size_t i = 0; i < n; ++i) {
      if (ya_ref[i] != ya_mt[i] || yb_ref[i] != yb_mt[i]) {
        std::fprintf(stderr, "DualOpen domain SoA mismatch at %zu\n", i);
        return 1;
      }
    }

    // Also test step_domains_parallel.
    DualOpenRef ref2;
    DualOpenMt mt2;
    for (int r = 0; r < 64; ++r) {
      ref2.d_a = static_cast<uint32_t>(r * 7 + 3);
      ref2.d_b = static_cast<uint32_t>(r * 13 + 5);
      mt2.d_a = ref2.d_a;
      mt2.d_b = ref2.d_b;
      for (int k = 0; k < 3; ++k) ref2.step_clk_a();
      for (int k = 0; k < 5; ++k) ref2.step_clk_b();
      mt2.step_domains_parallel(3, 5);
      if (ref2.y_a != mt2.y_a || ref2.y_b != mt2.y_b) {
        std::fprintf(stderr, "DualOpen step_domains_parallel mismatch at round %d\n", r);
        return 1;
      }
    }
  }

  // 2. StandardLoop DualClockTop from examples/advanced/multi_clock/multi_clock.neo.
  {
    const size_t n = 4096;
    std::vector<uint8_t> en_a(n), en_b(n), in_b(n), out_b_ref(n), out_b_mt(n);
    std::vector<uint16_t> in_a(n), out_a_ref(n), out_a_mt(n);
    for (size_t i = 0; i < n; ++i) {
      en_a[i] = (i % 3) != 0;
      in_a[i] = static_cast<uint16_t>(i * 37 + 5);
      en_b[i] = (i % 2) == 0;
      in_b[i] = static_cast<uint8_t>(i * 19 + 11);
    }
    DualStdRef ref;
    DualStdMt mt;
    for (size_t i = 0; i < n; ++i) {
      ref.en_a = en_a[i];
      ref.in_a = in_a[i];
      ref.step_clk_a();
      out_a_ref[i] = ref.out_a;
      ref.en_b = en_b[i];
      ref.in_b = in_b[i];
      ref.step_clk_b();
      out_b_ref[i] = ref.out_b;
    }
    mt.step_batch_domains_soa(
        en_a.data(), in_a.data(), out_a_mt.data(), n,
        en_b.data(), in_b.data(), out_b_mt.data(), n);
    for (size_t i = 0; i < n; ++i) {
      if (out_a_ref[i] != out_a_mt[i] || out_b_ref[i] != out_b_mt[i]) {
        std::fprintf(stderr, "DualStd domain SoA mismatch at %zu\n", i);
        return 1;
      }
    }

    DualStdRef ref2;
    DualStdMt mt2;
    for (int r = 0; r < 64; ++r) {
      ref2.en_a = (r & 1);
      ref2.in_a = static_cast<uint16_t>(r * 101);
      ref2.en_b = ((r >> 1) & 1);
      ref2.in_b = static_cast<uint8_t>(r * 23);
      mt2.en_a = ref2.en_a;
      mt2.in_a = ref2.in_a;
      mt2.en_b = ref2.en_b;
      mt2.in_b = ref2.in_b;
      ref2.step_clk_a();
      ref2.step_clk_a();
      ref2.step_clk_b();
      ref2.step_clk_b();
      ref2.step_clk_b();
      mt2.step_domains_parallel(2, 3);
      if (ref2.out_a != mt2.out_a || ref2.out_b != mt2.out_b) {
        std::fprintf(stderr, "DualStd step_domains_parallel mismatch at round %d\n", r);
        return 1;
      }
    }
  }
  return 0;
}
"#;
    compile_and_run_cpp(
        "multi_clock_indep",
        &[
            ("open_ref.hpp", &open_ref),
            ("open_mt.hpp", &open_mt),
            ("std_ref.hpp", &std_ref),
            ("std_mt.hpp", &std_mt),
        ],
        harness,
        &[],
    );
}

#[test]
fn mt_multi_clock_coupled_rejected() {
    let cdc_src = r#"
@top
module CdcCoupled(clk_a: Clock, clk_b: Clock) {
  input flag_in(Dynamic(clk_a));
  output sync_out(Dynamic(clk_b));
} {
  reg src_r(Dynamic(clk_a)): Bits(1) = 0;
  reg dst_r(Dynamic(clk_b)): Bits(1) = 0;
  seq clk_a { src_r = flag_in; }
  seq clk_b { dst_r = Synchronize(src_r, clk_b); }
  assign sync_out = dst_r;
}
"#;
    let dc_ram_src = r#"
module DualRam(wr_clk: Clock, rd_clk: Clock) {
  input raddr(Dynamic(rd_clk)): Array(Bits(4), 1);
  output rdata(Dynamic(rd_clk)): Array(Bits(16), 1);
  input waddr(Dynamic(wr_clk)): Array(Bits(4), 1);
  input wdata(Dynamic(wr_clk)): Array(Bits(16), 1);
  input wmask(Dynamic(wr_clk)): Array(Bits(2), 1);
} {
  memory(wr_clk, rd_clk, 16, true, 0);
}

@top
module DualRamTop(wr_clk: Clock, rd_clk: Clock) {
  input ra(Dynamic(rd_clk)): Bits(4);
  input wa(Dynamic(wr_clk)): Bits(4);
  input wd(Dynamic(wr_clk)): Bits(16);
  input wm(Dynamic(wr_clk)): Bits(2);
  output q(Dynamic(rd_clk)): Bits(16);
} {
  mod ram = DualRam(wr_clk, rd_clk);
  assign {
    ram.raddr[0] = ra;
    ram.waddr[0] = wa;
    ram.wdata[0] = wd;
    ram.wmask[0] = wm;
    q = ram.rdata[0];
  }
}
"#;
    let d_cdc = compile_neo_source(cdc_src);
    let d_ram = compile_neo_source(dc_ram_src);
    let (cdc_ref, rep_c1) = emit_sim_cpp(&d_cdc, "CdcRef", 1, false);
    let (cdc_mt, rep_c2) = emit_sim_cpp(&d_cdc, "CdcMt", 2, false);
    let (ram_ref, rep_r1) = emit_sim_cpp(&d_ram, "RamRef", 1, false);
    let (ram_mt, rep_r2) = emit_sim_cpp(&d_ram, "RamMt", 2, false);

    assert!(!rep_c1.independent_clock_domains);
    assert!(!rep_c2.independent_clock_domains);
    assert!(!rep_r1.independent_clock_domains);
    assert!(!rep_r2.independent_clock_domains);
    assert!(!cdc_mt.contains("step_domains_parallel"));
    assert!(!ram_mt.contains("step_domains_parallel"));

    let harness = r#"
#include <cstdint>
#include <cstdio>
#include "cdc_ref.hpp"
#include "cdc_mt.hpp"
#include "ram_ref.hpp"
#include "ram_mt.hpp"

int main() {
  CdcRef cr; CdcMt cm;
  for (int i = 0; i < 200; ++i) {
    uint8_t f = (i * 7 + 1) & 1;
    cr.flag_in = f; cm.flag_in = f;
    cr.step_clk_a(); cm.step_clk_a();
    cr.step_clk_b(); cm.step_clk_b();
    if (cr.sync_out != cm.sync_out) return 1;
  }
  RamRef rr; RamMt rm;
  for (int i = 0; i < 200; ++i) {
    rr.wa = static_cast<uint8_t>(i & 15); rm.wa = rr.wa;
    rr.wd = static_cast<uint16_t>(i * 97 + 3); rm.wd = rr.wd;
    rr.wm = 3; rm.wm = 3;
    rr.ra = static_cast<uint8_t>((i + 11) & 15); rm.ra = rr.ra;
    rr.step_wr_clk(); rm.step_wr_clk();
    rr.step_rd_clk(); rm.step_rd_clk();
    if (rr.q != rm.q) return 1;
  }
  return 0;
}
"#;
    compile_and_run_cpp(
        "multi_clock_coupled",
        &[
            ("cdc_ref.hpp", &cdc_ref),
            ("cdc_mt.hpp", &cdc_mt),
            ("ram_ref.hpp", &ram_ref),
            ("ram_mt.hpp", &ram_mt),
        ],
        harness,
        &[],
    );
}

#[test]
fn mt_cpu_swarm_processor_and_sync_ram_run_all() {
    let proc_path = repo_root().join("examples/advanced/processor/src/main.neo");
    let d_proc = compile_neo_project(&proc_path);
    let (proc_ref, _) = emit_sim_cpp(&d_proc, "ProcRef", 1, false);
    let (proc_mt, _) = emit_sim_cpp(&d_proc, "ProcMt", 4, false);
    assert!(proc_mt.contains("class ProcMtSwarm"));

    let sync_fsm_src = r#"
module SyncRam(clk: Clock) {
  input raddr(Dynamic(clk)): Array(Bits(4), 1);
  output rdata(Dynamic(clk)): Array(Bits(32), 1);
  input waddr(Dynamic(clk)): Array(Bits(4), 1);
  input wdata(Dynamic(clk)): Array(Bits(32), 1);
  input wmask(Dynamic(clk)): Array(Bits(4), 1);
} {
  memory(clk, 16, true, 0);
}

@top
module SyncFsm(clk: Clock(reset: sync)) {
  input step_en(Dynamic(clk));
  input seed(Dynamic(clk)): Int(32);
  output reg acc(Dynamic(clk)): Int(32) = 0#32;
  output mem_q(Dynamic(clk)): Bits(32);
} {
  mod ram = SyncRam(clk);
  reg ptr(Dynamic(clk)): Int(4) = 0#4;
  assign {
    ram.raddr[0] = ptr{3:0};
    ram.waddr[0] = ptr{3:0};
    ram.wdata[0] = (acc ^ seed){31:0};
    ram.wmask[0] = if step_en { "1111" } else { "0000" };
    mem_q = ram.rdata[0];
  }
  seq clk {
    if step_en {
      acc = acc + ram.rdata[0].asInt() + seed;
      ptr = ptr + 1#4;
    }
  }
}
"#;
    let d_fsm = compile_neo_source(sync_fsm_src);
    let (fsm_ref, _) = emit_sim_cpp(&d_fsm, "FsmRef", 1, false);
    let (fsm_mt, _) = emit_sim_cpp(&d_fsm, "FsmMt", 4, false);
    assert!(fsm_mt.contains("void run_all("));

    let harness = r#"
#include <cstdint>
#include <cstdio>
#include <vector>
#include "proc_ref.hpp"
#include "proc_mt.hpp"
#include "fsm_ref.hpp"
#include "fsm_mt.hpp"

int main() {
  // 1. Processor 16-instance Swarm: reset_all + for_each_parallel + step_all.
  {
    const size_t N = 16;
    const uint64_t cyc = 2000;
    std::vector<ProcRef> refs(N);
    ProcMtSwarm swarm(N, 4u);

    auto encode_insn = [](uint64_t step, size_t inst) -> uint32_t {
      uint32_t op = static_cast<uint32_t>((step + inst) % 7);
      if (op == 3) op = 0;
      uint32_t rd = static_cast<uint32_t>(1 + ((step + inst) % 15));
      uint32_t rs1 = static_cast<uint32_t>((step * 3 + inst) % 16);
      uint32_t rs2 = static_cast<uint32_t>((step * 5 + inst) % 16);
      uint32_t imm = static_cast<uint32_t>((step * 17 + inst * 13) & 0x3FFFu);
      return (op << 29) | (rd << 24) | (rs1 << 19) | (rs2 << 14) | imm;
    };

    for (auto& r : refs) {
      r.neo_capture_assertions = true;
      for (int c = 0; c < 4; ++c) r.step_clk_reset();
    }
    swarm.for_each_parallel([](size_t, ProcMt& s) noexcept {
      s.neo_capture_assertions = true;
    });
    swarm.reset_all(4);

    // Interleave input updates + chunks of step_all to mirror step-by-step equivalence.
    std::vector<uint64_t> ref_hash(N, 0), mt_hash(N, 0);
    for (uint64_t blk = 0; blk < 20; ++blk) {
      swarm.for_each_parallel([&](size_t i, ProcMt& s) noexcept {
        s.fetch_valid = 1;
        s.insn = encode_insn(blk, i);
      });
      for (size_t i = 0; i < N; ++i) {
        refs[i].fetch_valid = 1;
        refs[i].insn = encode_insn(blk, i);
        for (uint64_t c = 0; c < cyc / 20; ++c) {
          refs[i].step_clk();
          if (refs[i].commit) {
            ref_hash[i] ^= (uint64_t)refs[i].commit_pc * 0x9e3779b97f4a7c15ULL ^ refs[i].commit_data;
          }
        }
      }
      // Step via for_each_parallel vs step_all: check reset_all + step_all separately too.
      for (uint64_t c = 0; c < cyc / 20; ++c) {
        swarm.step_all(1);
        for (size_t i = 0; i < N; ++i) {
          const auto& s = swarm.instance(i);
          if (s.commit) {
            mt_hash[i] ^= (uint64_t)s.commit_pc * 0x9e3779b97f4a7c15ULL ^ s.commit_data;
          }
        }
      }
    }
    for (size_t i = 0; i < N; ++i) {
      const auto& s = swarm.instance(i);
      if (refs[i].pc != s.pc || refs[i].commit_data != s.commit_data || ref_hash[i] != mt_hash[i]) {
        std::fprintf(stderr, "ProcSwarm mismatch instance %zu\n", i);
        return 1;
      }
    }
  }

  // 2. SyncFsm 16-instance Swarm::run_all vs serial run_clk.
  {
    const size_t N = 16;
    const uint64_t cyc = 1500;
    std::vector<FsmRef> refs(N);
    FsmMtSwarm swarm(N, 4u);
    std::vector<uint64_t> ref_done(N, 0), mt_done(N, 0);
    std::vector<uint64_t> ref_acc(N, 0), mt_acc(N, 0);

    for (size_t i = 0; i < N; ++i) {
      for (int c = 0; c < 2; ++c) refs[i].step_clk_reset();
      struct RefIo {
        size_t id;
        uint64_t step = 0;
        uint64_t& sum;
        bool operator()(const FsmRef::Outputs& o, FsmRef::Inputs& in) noexcept {
          sum ^= (uint64_t)o.acc * 0x517cc1b727220a95ULL ^ o.mem_q;
          in.step_en = 1;
          in.seed = static_cast<uint32_t>(id * 101 + step * 17 + 3);
          ++step;
          return true;
        }
      } io{i, 0, ref_acc[i]};
      ref_done[i] = refs[i].run_clk(io, cyc);
    }

    swarm.reset_all(2);
    swarm.run_all([&](size_t id, FsmMt&) noexcept {
      struct MtIo {
        size_t id;
        uint64_t step = 0;
        uint64_t& sum;
        bool operator()(const FsmMt::Outputs& o, FsmMt::Inputs& in) noexcept {
          sum ^= (uint64_t)o.acc * 0x517cc1b727220a95ULL ^ o.mem_q;
          in.step_en = 1;
          in.seed = static_cast<uint32_t>(id * 101 + step * 17 + 3);
          ++step;
          return true;
        }
      };
      return MtIo{id, 0, mt_acc[id]};
    }, cyc, mt_done.data());

    for (size_t i = 0; i < N; ++i) {
      if (ref_done[i] != mt_done[i] || ref_acc[i] != mt_acc[i] || refs[i].acc != swarm.instance(i).acc) {
        std::fprintf(stderr, "FsmSwarm run_all mismatch instance %zu\n", i);
        return 1;
      }
    }
  }
  return 0;
}
"#;
    compile_and_run_cpp(
        "cpu_swarm",
        &[
            ("proc_ref.hpp", &proc_ref),
            ("proc_mt.hpp", &proc_mt),
            ("fsm_ref.hpp", &fsm_ref),
            ("fsm_mt.hpp", &fsm_mt),
        ],
        harness,
        &[],
    );
}

#[test]
fn mt_repcut_comprehensive_equiv() {
    // Coupled single-clock SoC-like design exercising:
    // - conditional & unconditional boundary regs across 4 coupled units
    // - unpacked array reg (Array(Int(16), 8))
    // - synchronous RAM with enable + asynchronous RAM
    // - ungated & gated fused pipeline islands (depth 3) crossing partition boundaries
    // - single-partition owned outputs, multi-partition combined output, input-dependent output
    // - sync reset + passing/failing assertion capture
    let sync_src = r#"
module SharedRam(depth: UInt, sync_rd: Bool, clk: Clock)
where depth >= 2 {
  input raddr(Dynamic(clk)): Array(Bits(clog2(depth)), 1);
  output rdata(Dynamic(clk)): Array(Bits(32), 1);
  input waddr(Dynamic(clk)): Array(Bits(clog2(depth)), 1);
  input wdata(Dynamic(clk)): Array(Bits(32), 1);
  input wmask(Dynamic(clk)): Array(Bits(4), 1);
} {
  memory(clk, depth, sync_rd, 0);
}

module SubStage3(k: UInt, t: Timing)
where k < 8 {
  input d(t): Int(32);
  output reg y(t + 1): Int(32) = 0#32;
} {
  seq t.clock {
    y = ((d + 0x13579bdf#32) ^ (d << 3#5)) + k.toInt(32);
  }
}

module SubPipe3(t: Timing) {
  input d(t): Int(32);
  output y(t + 3): Int(32);
} {
  mod s0 = SubStage3(0, t);
  mod s1 = SubStage3(1, t + 1);
  mod s2 = SubStage3(2, t + 2);
  assign { s0.d = d; s1.d = s0.y; s2.d = s1.y; y = s2.y; }
}

@top
module RepCutTestTop(clk: Clock(reset: sync)) {
  input en_a(Dynamic(clk));
  input en_b(Dynamic(clk));
  input pipe_en(Dynamic(clk));
  input mem_en(Dynamic(clk));
  input din(Dynamic(clk)): Int(32);
  input sel(Dynamic(clk));
  input fail_trig(Dynamic(clk));

  output reg out_a_priv(Dynamic(clk)): Int(32) = 0#32;
  output out_a_comb(Dynamic(clk)): Int(32);
  output out_multi(Dynamic(clk)): Int(32);
  output out_in_dep(Dynamic(clk)): Int(32);
  output out_arr(Dynamic(clk)): Int(16);
  output out_sram(Dynamic(clk)): Bits(32);
  output out_pipe_u(Dynamic(clk)): Int(32);
  output out_pipe_g(Dynamic(clk)): Int(32);
} {
  let t = Dynamic(clk);

  // Unit A state: unconditional boundary reg, conditional boundary reg, unpacked array, sram, ungated island
  reg b_uncond_a(t): Int(32) = 1#32;
  reg b_cond_a(t): Int(32) = 3#32;
  reg arr_a(t): Array(Int(16), 8) = 0;
  mod sram = SharedRam(16, true, clk.gate(mem_en));
  mod upipe = SubPipe3(t);

  // Unit B state: boundary reg, gated island
  reg b_cond_b(t): Int(32) = 7#32;
  mod gpipe = SubPipe3(Dynamic(clk.gate(pipe_en)));

  // Unit C state: async RAM + local FSM (merged by RepCut Union-Find)
  reg c_acc(t): Int(32) = 11#32;
  mod aram = SharedRam(16, false, clk);

  // Unit D state: accumulator + coupled feedback to A/B/C
  reg d_acc(t): Int(32) = 13#32;

  // Combinational interconnect
  logic idx3(t): Int(3) = b_uncond_a{2:0}.asInt();
  logic ridx4(t): Bits(4) = b_cond_a{3:0};

  assign sram.raddr[0] = ridx4;
  assign sram.waddr[0] = d_acc{3:0};
  assign sram.wdata[0] = (din ^ d_acc){31:0};
  assign sram.wmask[0] = if en_a { "1111" } else { "0000" };

  assign aram.raddr[0] = c_acc{3:0};
  assign aram.waddr[0] = d_acc{3:0};
  assign aram.wdata[0] = (c_acc + din){31:0};
  assign aram.wmask[0] = if en_b { "1111" } else { "0000" };

  assign upipe.d = b_uncond_a + din;
  assign gpipe.d = b_cond_b ^ din;

  assign out_a_comb = arr_a.select(idx3).sextend(32) ^ sram.rdata[0].asInt();
  assign out_multi = b_uncond_a + b_cond_b + c_acc + d_acc + upipe.y + gpipe.y;
  assign out_in_dep = if sel { b_uncond_a + din } else { d_acc ^ din };
  assign out_arr = arr_a.select(idx3);
  assign out_sram = sram.rdata[0];
  assign out_pipe_u = upipe.y;
  assign out_pipe_g = gpipe.y;

  // Partition A seq
  seq clk {
    assert(fail_trig == 0#1, "synthetic assertion triggered");
    b_uncond_a = b_uncond_a + d_acc + 1#32;
    if en_a {
      b_cond_a = (b_cond_a ^ upipe.y) + sram.rdata[0].asInt();
      arr_a.write(idx3, (b_uncond_a{15:0} ^ din{15:0}).asInt());
    }
    out_a_priv = b_uncond_a + b_cond_a;
  }

  // Partition B seq
  seq clk {
    if en_b {
      b_cond_b = b_cond_b + b_uncond_a + gpipe.y + 5#32;
    }
  }

  // Partition C seq (reads async RAM aram)
  seq clk {
    c_acc = (c_acc ^ aram.rdata[0].asInt()) + b_cond_a + upipe.y;
  }

  // Partition D seq
  seq clk {
    d_acc = d_acc + b_cond_b + gpipe.y + (b_uncond_a >> 1#5);
  }
}
"#;

    let async_src = r#"
@top
module RepCutAsyncTop(clk: Clock(reset: async, active: low)) {
  input en(Dynamic(clk));
  input x(Dynamic(clk)): Int(32);
  output q_sum(Dynamic(clk)): Int(32);
} {
  let t = Dynamic(clk);
  reg r0(t): Int(32) = 1#32;
  reg r1(t): Int(32) = 2#32;
  reg r2(t): Int(32) = 3#32;
  reg r3(t): Int(32) = 4#32;

  seq clk {
    if en { r0 = r0 + r3 + x; }
  }
  seq clk {
    if en { r1 = r1 + r0 + (x << 1#5); }
  }
  seq clk {
    if en { r2 = r2 + r1 + (x << 2#5); }
  }
  seq clk {
    if en { r3 = r3 + r2 + (x << 3#5); }
  }
  assign q_sum = r0 + r1 + r2 + r3;
}
"#;

    let d_sync = compile_neo_source(sync_src);
    let d_async = compile_neo_source(async_src);

    let (h_ref, _) = emit_sim_cpp(&d_sync, "RcRef", 1, false);
    let (h_k2, rep2) = emit_sim_cpp(&d_sync, "RcK2", 2, true);
    let (h_k4, rep4) = emit_sim_cpp(&d_sync, "RcK4", 4, true);

    let (_, pr2) = &rep2.intra_cycle_partitions[0];
    let (_, pr4) = &rep4.intra_cycle_partitions[0];
    assert!(pr2.applied, "expected K=2 RepCut applied: {pr2:?}");
    assert!(pr4.applied, "expected K=4 RepCut applied: {pr4:?}");
    assert!(pr2.boundary_regs >= 1, "expected boundary_regs >= 1");
    assert!(pr4.boundary_regs >= 1, "expected boundary_regs >= 1");
    assert!(
        pr4.boundary_islands >= 1 || pr2.boundary_islands >= 1,
        "expected boundary_islands >= 1"
    );

    let (ha_ref, _) = emit_sim_cpp(&d_async, "RcAsyncRef", 1, false);
    let (ha_mt, rep_a4) = emit_sim_cpp(&d_async, "RcAsyncMt", 4, true);
    assert!(rep_a4.intra_cycle_partitions[0].1.applied);

    let harness_core = r#"
#include <cstdint>
#include <cstdio>
#include <vector>
#include "rc_ref.hpp"
#include "rc_k2.hpp"
#include "rc_k4.hpp"
#include "rca_ref.hpp"
#include "rca_mt.hpp"
#ifdef USE_VERILATOR
#include "VRepCutTestTop.h"
#endif

int main() {
  RcRef ref;
  RcK2 k2;
  RcK4 k4;
  RcK4 k4_rt2;
  k4_rt2.set_threads(2u);
  RcK4 k4_rt1;
  k4_rt1.set_threads(1u);
#ifdef USE_VERILATOR
  VRepCutTestTop vtop;
#endif

  auto check_all = [&](int cyc, bool check_v) -> bool {
    if (ref.out_a_priv != k2.out_a_priv || ref.out_a_priv != k4.out_a_priv ||
        ref.out_a_priv != k4_rt2.out_a_priv || ref.out_a_priv != k4_rt1.out_a_priv ||
        ref.out_a_comb != k2.out_a_comb || ref.out_a_comb != k4.out_a_comb ||
        ref.out_multi != k2.out_multi || ref.out_multi != k4.out_multi ||
        ref.out_in_dep != k2.out_in_dep || ref.out_in_dep != k4.out_in_dep ||
        ref.out_arr != k2.out_arr || ref.out_arr != k4.out_arr ||
        ref.out_sram != k2.out_sram || ref.out_sram != k4.out_sram ||
        ref.out_pipe_u != k2.out_pipe_u || ref.out_pipe_u != k4.out_pipe_u ||
        ref.out_pipe_g != k2.out_pipe_g || ref.out_pipe_g != k4.out_pipe_g ||
        k4.out_multi != k4_rt2.out_multi || k4.out_multi != k4_rt1.out_multi ||
        k4.out_in_dep != k4_rt2.out_in_dep || k4.out_in_dep != k4_rt1.out_in_dep ||
        k4.out_pipe_g != k4_rt2.out_pipe_g || k4.out_pipe_g != k4_rt1.out_pipe_g) {
      std::fprintf(stderr, "RepCut mismatch at cycle %d\n", cyc);
      return false;
    }
#ifdef USE_VERILATOR
    if (check_v) {
      if ((int32_t)vtop.out_multi != (int32_t)k4.out_multi ||
          (int32_t)vtop.out_in_dep != (int32_t)k4.out_in_dep ||
          (int16_t)vtop.out_arr != (int16_t)k4.out_arr ||
          vtop.out_sram != k4.out_sram ||
          (int32_t)vtop.out_pipe_u != (int32_t)k4.out_pipe_u ||
          (int32_t)vtop.out_pipe_g != (int32_t)k4.out_pipe_g) {
        std::fprintf(stderr, "RepCut vs Verilator mismatch at cycle %d: v=%u vs k4=%u\n",
                     cyc, (unsigned)vtop.out_multi, (unsigned)k4.out_multi);
        return false;
      }
    }
#else
    (void)check_v;
#endif
    return true;
  };

  auto set_in = [&](uint8_t en_a, uint8_t en_b, uint8_t pipe_en, uint8_t mem_en, uint32_t din, uint8_t sel) {
    auto apply = [&](auto& s) {
      s.en_a = en_a; s.en_b = en_b; s.pipe_en = pipe_en; s.mem_en = mem_en;
      s.din = din; s.sel = sel; s.fail_trig = 0;
    };
    apply(ref); apply(k2); apply(k4); apply(k4_rt2); apply(k4_rt1);
#ifdef USE_VERILATOR
    vtop.clk_rst = 0;
    vtop.en_a = en_a; vtop.en_b = en_b; vtop.pipe_en = pipe_en; vtop.mem_en = mem_en;
    vtop.din = din; vtop.sel = sel; vtop.fail_trig = 0;
#endif
  };

  // Sync reset phase.
  for (int i = 0; i < 4; ++i) {
    set_in(1, 1, 1, 1, (uint32_t)(i + 1), (uint8_t)(i & 1));
    ref.step_clk_reset(); k2.step_clk_reset(); k4.step_clk_reset();
    k4_rt2.step_clk_reset(); k4_rt1.step_clk_reset();
#ifdef USE_VERILATOR
    vtop.clk_rst = 1;
    vtop.clk = 0; vtop.eval();
    vtop.clk = 1; vtop.eval();
    vtop.clk = 0; vtop.eval();
    vtop.clk_rst = 0;
#endif
    if (!check_all(-1 - i, true)) return 1;
  }

  // 2000 active cycles + mid-run checked reset + re-step.
  uint64_t rng = 0x123456789abcdef1ULL;
  for (int c = 0; c < 2000; ++c) {
    rng ^= rng << 13; rng ^= rng >> 7; rng ^= rng << 17;
    uint8_t ena = (rng >> 0) & 1;
    uint8_t enb = (rng >> 1) & 1;
    uint8_t pen = (rng >> 2) & 1;
    uint8_t men = (rng >> 3) & 1;
    uint8_t sel = (rng >> 4) & 1;
    uint32_t din = static_cast<uint32_t>(rng >> 8);
    set_in(ena, enb, pen, men, din, sel);

    if (c == 900) {
      ref.step_clk_reset(); k2.step_clk_reset(); k4.step_clk_reset();
      k4_rt2.step_clk_reset(); k4_rt1.step_clk_reset();
#ifdef USE_VERILATOR
      vtop.clk_rst = 1;
      vtop.clk = 0; vtop.eval(); vtop.clk = 1; vtop.eval(); vtop.clk = 0; vtop.eval();
      vtop.clk_rst = 0;
#endif
    } else {
      ref.step_clk(); k2.step_clk(); k4.step_clk();
      k4_rt2.step_clk(); k4_rt1.step_clk();
#ifdef USE_VERILATOR
      vtop.clk = 0; vtop.eval(); vtop.clk = 1; vtop.eval(); vtop.clk = 0; vtop.eval();
#endif
    }
    if (!check_all(c, true)) return 1;
  }

  // step_batch check
  const size_t bn = 64;
  std::vector<RcRef::Inputs> b_ref(bn);
  std::vector<RcRef::Outputs> o_ref(bn);
  std::vector<RcK4::Inputs> b_k4(bn);
  std::vector<RcK4::Outputs> o_k4(bn);
  for (size_t i = 0; i < bn; ++i) {
    rng ^= rng << 13; rng ^= rng >> 7; rng ^= rng << 17;
    b_ref[i].en_a = (rng >> 0) & 1; b_ref[i].en_b = (rng >> 1) & 1;
    b_ref[i].pipe_en = (rng >> 2) & 1; b_ref[i].mem_en = (rng >> 3) & 1;
    b_ref[i].sel = (rng >> 4) & 1; b_ref[i].din = static_cast<uint32_t>(rng >> 8);
    b_ref[i].fail_trig = 0;
    b_k4[i].en_a = b_ref[i].en_a; b_k4[i].en_b = b_ref[i].en_b;
    b_k4[i].pipe_en = b_ref[i].pipe_en; b_k4[i].mem_en = b_ref[i].mem_en;
    b_k4[i].sel = b_ref[i].sel; b_k4[i].din = b_ref[i].din;
    b_k4[i].fail_trig = 0;
  }
  ref.step_batch_clk(b_ref.data(), o_ref.data(), bn);
  k4.step_batch_clk(b_k4.data(), o_k4.data(), bn);
  for (size_t i = 0; i < bn; ++i) {
    if (o_ref[i].out_multi != o_k4[i].out_multi || o_ref[i].out_in_dep != o_k4[i].out_in_dep) {
      std::fprintf(stderr, "RepCut step_batch mismatch at %zu\n", i);
      return 1;
    }
  }

  // Assertion capture test on parallel vs serial.
  ref.neo_capture_assertions = true;
  k4.neo_capture_assertions = true;
  ref.fail_trig = 1;
  k4.fail_trig = 1;
  ref.step_clk();
  k4.step_clk();
  if (ref.neo_assertion_failure == nullptr || k4.neo_assertion_failure == nullptr ||
      ref.out_multi != k4.out_multi) {
    std::fprintf(stderr, "RepCut assertion capture mismatch\n");
    return 1;
  }

  // Async reset test.
  RcAsyncRef aref;
  RcAsyncMt amt;
  for (int c = 0; c < 300; ++c) {
    uint8_t en = (c % 3) != 0;
    uint32_t x = static_cast<uint32_t>(c * 31 + 7);
    aref.en = en; aref.x = x; amt.en = en; amt.x = x;
    if (c == 0 || c == 120) {
      aref.clk_rst_n = 0; amt.clk_rst_n = 0;
      aref.apply_async_reset_clk();
      amt.apply_async_reset_clk();
      aref.clk_rst_n = 1; amt.clk_rst_n = 1;
    } else if (c == 240) {
      aref.clk_rst_n = 0; amt.clk_rst_n = 0;
      aref.step_clk_checked();
      amt.step_clk_checked();
      aref.clk_rst_n = 1; amt.clk_rst_n = 1;
    } else {
      aref.step_clk();
      amt.step_clk();
    }
    if (aref.q_sum != amt.q_sum) {
      std::fprintf(stderr, "RepCut async reset mismatch at %d\n", c);
      return 1;
    }
  }

  return 0;
}
"#;

    let headers = [
        ("rc_ref.hpp", h_ref.as_str()),
        ("rc_k2.hpp", h_k2.as_str()),
        ("rc_k4.hpp", h_k4.as_str()),
        ("rca_ref.hpp", ha_ref.as_str()),
        ("rca_mt.hpp", ha_mt.as_str()),
    ];
    if has_verilator() {
        let sv = emit_sv(&d_sync, &SvOptions::default());
        let mut cpp = String::from("#define USE_VERILATOR\n");
        cpp.push_str(harness_core);
        run_verilator_and_cpp("repcut_comp_v", "RepCutTestTop", &sv, &headers, &cpp);
    } else {
        compile_and_run_cpp("repcut_comp", &headers, harness_core, &[]);
    }
}

#[test]
fn mt_repcut_processor_equiv() {
    let proc_path = repo_root().join("examples/advanced/processor/src/main.neo");
    let design = compile_neo_project(&proc_path);
    let (h_ref, _) = emit_sim_cpp(&design, "ProcRef", 1, false);
    let (h_k2, rep2) = emit_sim_cpp(&design, "ProcK2", 2, true);
    let (h_k4, rep4) = emit_sim_cpp(&design, "ProcK4", 4, true);

    assert!(rep2.intra_cycle_partitions[0].1.applied);
    assert!(rep4.intra_cycle_partitions[0].1.applied);

    let harness = r#"
#include <cstdint>
#include <cstdio>
#include "proc_ref.hpp"
#include "proc_k2.hpp"
#include "proc_k4.hpp"

int main() {
  ProcRef ref;
  ProcK2 k2;
  ProcK4 k4;

  for (int c = 0; c < 4; ++c) {
    ref.step_clk_reset(); k2.step_clk_reset(); k4.step_clk_reset();
  }
  for (int c = 0; c < 5000; ++c) {
    uint32_t op = static_cast<uint32_t>(c % 7);
    if (op == 3) op = 0;
    uint32_t rd = static_cast<uint32_t>(1 + (c % 15));
    uint32_t rs1 = static_cast<uint32_t>((c * 3) % 16);
    uint32_t rs2 = static_cast<uint32_t>((c * 5) % 16);
    uint32_t imm = static_cast<uint32_t>((c * 17 + 9) & 0x3FFFu);
    uint32_t insn = (op << 29) | (rd << 24) | (rs1 << 19) | (rs2 << 14) | imm;
    uint8_t valid = (c % 5) != 4;

    ref.fetch_valid = valid; ref.insn = insn;
    k2.fetch_valid = valid;  k2.insn = insn;
    k4.fetch_valid = valid;  k4.insn = insn;
    ref.step_clk(); k2.step_clk(); k4.step_clk();
    if (ref.pc != k2.pc || ref.pc != k4.pc ||
        ref.fetch_ready != k2.fetch_ready || ref.fetch_ready != k4.fetch_ready ||
        ref.commit != k2.commit || ref.commit != k4.commit ||
        ref.commit_pc != k2.commit_pc || ref.commit_pc != k4.commit_pc ||
        ref.commit_rd != k2.commit_rd || ref.commit_rd != k4.commit_rd ||
        ref.commit_data != k2.commit_data || ref.commit_data != k4.commit_data ||
        ref.redirect != k2.redirect || ref.redirect != k4.redirect) {
      std::fprintf(stderr, "Processor RepCut mismatch at cycle %d\n", c);
      return 1;
    }
  }
  return 0;
}
"#;
    compile_and_run_cpp(
        "repcut_proc",
        &[
            ("proc_ref.hpp", &h_ref),
            ("proc_k2.hpp", &h_k2),
            ("proc_k4.hpp", &h_k4),
        ],
        harness,
        &[],
    );
}

#[test]
fn mt_tsan_race_free() {
    // Probe whether TSAN works cleanly in this kernel/container environment.
    let probe_dir = TempDir::new("tsan_probe");
    let probe_cpp = probe_dir.path().join("probe.cpp");
    let probe_bin = probe_dir.path().join("probe_bin");
    fs::write(
        &probe_cpp,
        r#"
#include <atomic>
#include <thread>
int main() {
  std::atomic<int> x{0};
  std::thread t([&]{ x.store(1, std::memory_order_release); });
  t.join();
  return x.load(std::memory_order_acquire) == 1 ? 0 : 1;
}
"#,
    )
    .unwrap();
    let cxx = find_cpp_compiler();
    let probe_build = Command::new(cxx)
        .args(["-std=c++20", "-O1", "-fsanitize=thread", "-pthread"])
        .arg(&probe_cpp)
        .arg("-o")
        .arg(&probe_bin)
        .output();
    let Ok(pb) = probe_build else {
        eprintln!("[mt_tsan_race_free] skipped: compiler failed to launch");
        return;
    };
    if !pb.status.success() {
        eprintln!(
            "[mt_tsan_race_free] skipped: TSAN build failed:\n{}",
            String::from_utf8_lossy(&pb.stderr)
        );
        return;
    }
    let probe_run = Command::new(&probe_bin).output();
    match probe_run {
        Ok(pr) if pr.status.success() => {}
        Ok(pr) => {
            eprintln!(
                "[mt_tsan_race_free] skipped: TSAN runtime blocked by host kernel (status {:?}):\n{}",
                pr.status.code(),
                String::from_utf8_lossy(&pr.stderr)
            );
            return;
        }
        Err(e) => {
            eprintln!("[mt_tsan_race_free] skipped: could not run TSAN binary: {e}");
            return;
        }
    }

    // TSAN works on this host: exercise RepCut + Swarm + OpenLoop under -fsanitize=thread!
    let proc_path = repo_root().join("examples/advanced/processor/src/main.neo");
    let d_proc = compile_neo_project(&proc_path);
    let (proc_mt, _) = emit_sim_cpp(&d_proc, "ProcRc", 4, true);

    let pipe_src = r#"
module TsanStage(k: UInt, t: Timing) where k < 16 {
  input d(t): Int(32);
  output reg y(t + 1): Int(32);
} {
  seq t.clock { y = (d ^ (d << 2#5)) + k.toInt(32); }
}
@top module TsanPipe(t: Timing) {
  input d(t): Int(32);
  output y(t + 4): Int(32);
} {
  mod s0 = TsanStage(0, t); mod s1 = TsanStage(1, t + 1);
  mod s2 = TsanStage(2, t + 2); mod s3 = TsanStage(3, t + 3);
  assign { s0.d = d; s1.d = s0.y; s2.d = s1.y; s3.d = s2.y; y = s3.y; }
}
"#;
    let d_pipe = compile_neo_source(pipe_src);
    let (pipe_mt, _) = emit_sim_cpp(&d_pipe, "PipeMt", 4, false);

    let tsan_main = r#"
#include <array>
#include <cassert>
#include <chrono>
#include <cstdint>
#include <thread>
#include <vector>
#include "proc_rc.hpp"
#include "pipe_mt.hpp"

int main() {
  // 1. RepCut K=4 over 500 step cycles + packed-dispatch WorkerPool `run_clk` sessions
  {
    ProcRc s;
    for (int c = 0; c < 4; ++c) s.step_clk_reset();
    for (int c = 0; c < 500; ++c) {
      s.fetch_valid = 1;
      s.insn = static_cast<uint32_t>((0u << 29) | ((1 + (c % 7)) << 24) | ((c & 7) << 19) | (c & 15));
      s.step_clk();
    }
    uint64_t cyc = 0;
    auto run_n = [&](uint64_t n) {
      return s.run_clk([&](const ProcRc::Outputs&, ProcRc::Inputs& in) noexcept -> bool {
        const uint64_t c = cyc++;
        in.fetch_valid = 1;
        in.insn = static_cast<uint32_t>((0u << 29) | ((1 + (c % 7)) << 24) | ((c & 7) << 19) | (c & 15));
        return true;
      }, n);
    };
    assert(run_n(200) == 200);
    s.set_threads(2u);
    assert(run_n(100) == 100);
    s.set_threads(4u);
    assert(run_n(150) == 150);
  }
  // 2. WorkerPool partial `active_t` across varying active counts and sleep/wake cycles
  {
    neo_sim::WorkerPool pool(4u);
    const uint32_t seq[] = {4u, 2u, 1u, 3u, 2u, 4u, 2u, 4u, 1u, 3u, 4u};
    for (int round = 0; round < 30; ++round) {
      for (uint32_t active : seq) {
        std::array<uint64_t, 4> slots{0, 0, 0, 0};
        pool.run_slots(active, [&](uint32_t tid) noexcept {
          slots[tid] = static_cast<uint64_t>(round * 100 + static_cast<int>(tid) + 1);
        });
        for (uint32_t t = 0; t < active; ++t) {
          assert(slots[t] == static_cast<uint64_t>(round * 100 + static_cast<int>(t) + 1));
        }
        for (uint32_t t = active; t < 4u; ++t) {
          assert(slots[t] == 0);
        }
      }
      if ((round & 7) == 7) {
        std::this_thread::sleep_for(std::chrono::milliseconds(2));
      }
    }
  }
  // 3. Swarm 8 instances x 200 cycles
  {
    ProcRcSwarm swarm(8, 4u);
    swarm.reset_all(2);
    swarm.step_all(200);
  }
  // 4. OpenLoop 20000 items across 4 threads
  {
    const size_t n = 20000;
    std::vector<uint32_t> in(n, 17), out(n, 0);
    PipeMt p;
    p.step_batch_t_clk_soa(in.data(), out.data(), n);
  }
  return 0;
}
"#;

    let dir = TempDir::new("tsan_full");
    fs::write(dir.path().join("proc_rc.hpp"), proc_mt).unwrap();
    fs::write(dir.path().join("pipe_mt.hpp"), pipe_mt).unwrap();
    let main_p = dir.path().join("main.cpp");
    let bin_p = dir.path().join("tsan_bin");
    fs::write(&main_p, tsan_main).unwrap();

    let build = Command::new(cxx)
        .args([
            "-std=c++20",
            "-O1",
            "-g",
            "-fsanitize=thread",
            "-pthread",
            &format!("-I{}", dir.path().display()),
        ])
        .arg(&main_p)
        .arg("-o")
        .arg(&bin_p)
        .output()
        .expect("build tsan binary");
    assert!(
        build.status.success(),
        "TSAN compile failed:\n{}",
        String::from_utf8_lossy(&build.stderr)
    );
    let run = Command::new(&bin_p).output().expect("run tsan binary");
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(
        run.status.success() && !stderr.contains("ThreadSanitizer"),
        "TSAN detected issue or failed (status {:?}):\n{stderr}",
        run.status.code()
    );
    eprintln!("[mt_tsan_race_free] TSAN executed cleanly");
}

#[test]
fn mt_repcut_hierarchy_coarsening_and_tile_isolation() {
    // 4 identical RTL module tiles coupled by a 4-bit ring register so Phase A0
    // hierarchy-aware coarsening keeps each tile isolated with minimal replication.
    let mut tile_body = String::from(
        r#"module HierRam(clk: Clock) {
  input raddr(Dynamic(clk)): Array(Bits(6), 1);
  output rdata(Dynamic(clk)): Array(Bits(64), 1);
  input waddr(Dynamic(clk)): Array(Bits(6), 1);
  input wdata(Dynamic(clk)): Array(Bits(64), 1);
  input wmask(Dynamic(clk)): Array(Bits(8), 1);
} {
  memory(clk, 64, true, 0);
}

module HierTile(id: UInt, clk: Clock)
where id < 8 {
  input seed(Dynamic(clk)): Int(64);
  input ring_in(Dynamic(clk));
  output tile_out(Dynamic(clk)): Int(64);
  output reg tile_tap(Dynamic(clk)) = 0;
} {
  let t = Dynamic(clk);
  mod ram = HierRam(clk);
"#,
    );
    for r in 0..44 {
        tile_body.push_str(&format!(
            "  reg r{r}(t): Int(64) = ((id * 17 + {r} * 31 + 3) % 65536).toInt(64);\n"
        ));
    }
    tile_body.push_str(
        r#"  assign ram.raddr[0] = r0{5:0};
  assign ram.waddr[0] = r1{5:0};
  assign ram.wdata[0] = (r2 ^ r3){63:0};
  assign ram.wmask[0] = 0xff#8;
"#,
    );
    for r in 0..44 {
        let rn1 = (r + 1) % 44;
        let rn2 = (r + 2) % 44;
        let rn3 = (r + 3) % 44;
        let s1 = 3 + (r % 17);
        let s2 = 5 + (r % 19);
        let s3 = 7 + (r % 13);
        let s4 = 9 + (r % 11);
        tile_body.push_str(&format!(
            r#"  logic c{r}_a(t): Int(64) = ((r{r} + r{rn1} + seed) * 0x9e3779b97f4a7c15.toBits(64).asInt()) ^ (r{rn2} << {s1}#6);
  logic c{r}_b(t): Int(64) = ((c{r}_a ^ r{rn3} ^ ram.rdata[0].asInt()) + (if ring_in {{ 17#64 }} else {{ 5#64 }})) ^ (c{r}_a >> {s2}#6);
  logic c{r}_c(t): Int(64) = (c{r}_b ^ (c{r}_b << {s3}#6) ^ (c{r}_a >> {s4}#6)) + r{rn2};
  logic c{r}_d(t): Int(64) = ((c{r}_c + c{r}_b) * 0xbf58476d1ce4e5b9.toBits(64).asInt()) ^ (c{r}_c >> 23#6);
  seq clk {{
    r{r} = c{r}_d + (r{rn1} ^ (r{r} << 1#6));
  }}
"#
        ));
    }
    tile_body.push_str(
        r#"  seq clk {
    tile_tap = r0{0};
  }
  assign tile_out = r0 ^ r11 ^ r23 ^ r43;
}

@top
module QuadTileTop(clk: Clock(reset: sync)) {
  input seed(Dynamic(clk)): Int(64);
  output checksum(Dynamic(clk)): Int(64);
} {
  let t = Dynamic(clk);
  reg ring_q(t): Bits(4) = 0#4;
  mod tile0 = HierTile(0, clk);
  mod tile1 = HierTile(1, clk);
  mod tile2 = HierTile(2, clk);
  mod tile3 = HierTile(3, clk);
  seq clk {
    ring_q = tile3.tile_tap ## tile2.tile_tap ## tile1.tile_tap ## tile0.tile_tap;
  }
  assign {
    tile0.seed = seed; tile1.seed = seed; tile2.seed = seed; tile3.seed = seed;
    tile0.ring_in = ring_q{3}; tile1.ring_in = ring_q{0}; tile2.ring_in = ring_q{1}; tile3.ring_in = ring_q{2};
    checksum = tile0.tile_out ^ tile1.tile_out ^ tile2.tile_out ^ tile3.tile_out;
  }
}
"#,
    );

    let design = compile_neo_source(&tile_body);
    let (h_ref, _) = emit_sim_cpp(&design, "QuadRef", 1, false);
    // Balanced 4-way, but far too little work per cycle to pay for a barrier: the automatic gate
    // must keep it single-threaded.
    let (h_auto, rep_auto) = emit_sim_cpp(&design, "QuadAuto", 4, false);
    let (_, pr_auto) = &rep_auto.intra_cycle_partitions[0];
    assert!(!pr_auto.applied, "expected auto decline: {pr_auto:?}");
    assert!(pr_auto.predicted_speedup < 1.0, "{pr_auto:?}");
    assert!(
        pr_auto
            .skip_reason
            .as_deref()
            .is_some_and(|r| r.contains("sync cost")),
        "{pr_auto:?}"
    );
    assert!(!h_auto.contains("step_part_"));

    let (h_mt, rep_mt) = emit_sim_cpp(&design, "QuadMt", 4, true);
    assert_eq!(rep_mt.intra_cycle_partitions.len(), 1);
    let (_, pr) = &rep_mt.intra_cycle_partitions[0];
    assert!(
        pr.applied,
        "expected Phase A0 partitioning, got {:?}",
        pr.skip_reason
    );
    assert_eq!(pr.num_partitions, 4, "expected 4 tile partitions");
    assert!(
        pr.comb_replication_ratio <= 1.15,
        "comb_replication_ratio too high: {}",
        pr.comb_replication_ratio
    );
    let balance = pr.total_unique_work / pr.max_partition_work;
    assert!(balance >= 3.5, "tiles are poorly balanced: {balance}");

    let cpp_main = r#"
#include <cstdint>
#include <cstdio>
#include "quad_ref.hpp"
#include "quad_mt.hpp"

int main() {
  QuadRef s_ref;
  QuadMt s_mt1;
  s_mt1.set_threads(1u);
  QuadMt s_mt4;
  s_ref.step_clk_reset();
  s_mt1.step_clk_reset();
  s_mt4.step_clk_reset();
  for (uint64_t c = 0; c < 1000; ++c) {
    const int64_t sd = static_cast<int64_t>(c * 0x9e3779b97f4a7c15ULL + 7ULL);
    s_ref.seed = sd; s_mt1.seed = sd; s_mt4.seed = sd;
    s_ref.step_clk(); s_mt1.step_clk(); s_mt4.step_clk();
    if (s_mt1.checksum != s_ref.checksum || s_mt4.checksum != s_ref.checksum) {
      std::fprintf(stderr, "hierarchy tile mismatch at cycle %llu\n", (unsigned long long)c);
      return 1;
    }
  }
  return 0;
}
"#;
    compile_and_run_cpp(
        "repcut_hier_tiles",
        &[("quad_ref.hpp", &h_ref), ("quad_mt.hpp", &h_mt)],
        cpp_main,
        &[],
    );
}

#[test]
fn mt_repcut_coexisting_pools_and_pool_cap() {
    // Regression test for coexisting WorkerPool instances on the same thread (refcounted
    // self-pinning + base process affinity capture) and WorkerPool capping (`min(mt_threads_, K)`).
    let src = r#"
@top
module CoexistTop(clk: Clock(reset: sync)) {
  input din(Dynamic(clk)): Int(32);
  output checksum(Dynamic(clk)): Int(32);
} {
  let t = Dynamic(clk);
  reg b0(t): Int(32) = 1#32;
  reg b1(t): Int(32) = 3#32;
  reg b2(t): Int(32) = 5#32;
  reg b3(t): Int(32) = 7#32;
  seq clk {
    b0 = ((b0 + din) ^ (b3 >> 2#5)) * 0x01000193#32;
    b1 = ((b1 ^ din) + (b0 << 3#5)) * 0x01000193#32;
    b2 = ((b2 + din) ^ (b1 >> 1#5)) * 0x01000193#32;
    b3 = ((b3 ^ din) + (b2 << 2#5)) * 0x01000193#32;
  }
  assign checksum = b0 ^ b1 ^ b2 ^ b3;
}
"#;
    let design = compile_neo_source(src);
    let (h1, _) = emit_sim_cpp(&design, "Bank1", 1, false);
    let (h2, rep2) = emit_sim_cpp(&design, "Bank2", 2, true);
    let (h4, rep4) = emit_sim_cpp(&design, "Bank4", 4, true);
    assert!(rep2.intra_cycle_partitions[0].1.applied);
    assert!(rep4.intra_cycle_partitions[0].1.applied);
    // Verify pool initialization caps requested threads to K=4.
    assert!(
        h4.contains("std::min(mt_threads_, 4u)"),
        "expected K=4 pool cap in Bank4"
    );

    let cpp_main = r#"
#include <cstdint>
#include <cstdio>
#include "bank1.hpp"
#include "bank2.hpp"
#include "bank4.hpp"

int main() {
  // Keep s2 and s4 alive in the same scope so WorkerPool affinity handling cannot
  // trap s4's workers onto CPU 0 when s2 already pinned the main thread.
  Bank1 ref;
  Bank2 s2;
  Bank4 s4;
  Bank4 s4_over;
  s4_over.set_threads(8u);

  ref.step_clk_reset();
  s2.step_clk_reset();
  s4.step_clk_reset();
  s4_over.step_clk_reset();

  // Initialize s2 pool first, then s4 pool while s2 stays live.
  ref.din = 11; s2.din = 11; s4.din = 11; s4_over.din = 11;
  ref.step_clk();
  s2.step_clk();
  s4.step_clk();
  s4_over.step_clk();
  if (s2.checksum != ref.checksum || s4.checksum != ref.checksum || s4_over.checksum != ref.checksum) {
    std::fprintf(stderr, "coexisting pool initial mismatch\n");
    return 1;
  }

  for (uint64_t c = 1; c < 1000; ++c) {
    const int32_t d = static_cast<int32_t>(c * 2654435761u + 9u);
    ref.din = d; s2.din = d; s4.din = d; s4_over.din = d;
    ref.step_clk();
    s2.step_clk();
    s4.step_clk();
    s4_over.step_clk();
    if (s2.checksum != ref.checksum || s4.checksum != ref.checksum || s4_over.checksum != ref.checksum) {
      std::fprintf(stderr, "coexisting pool mismatch at cycle %llu\n", (unsigned long long)c);
      return 1;
    }
  }
  return 0;
}
"#;
    compile_and_run_cpp(
        "repcut_coexist_pools",
        &[("bank1.hpp", &h1), ("bank2.hpp", &h2), ("bank4.hpp", &h4)],
        cpp_main,
        &[],
    );
}

#[test]
fn mt_repcut_outlined_gated_group_dead_wire_chain() {
    // Regression test for per-partition outlined `step_part_{k}_gated_{g}` helpers
    // where 2-hop guard wires (`enq_inner -> insert_i`) are folded into `guard_plan.dead_sigs`.
    let src = r#"
module DeadQueue(clk: Clock) where clk.hasReset {
  input enq(Dynamic(clk));
  input mode(Dynamic(clk));
  input tag_in(Dynamic(clk)): Int(16);
  input retire_idx(Dynamic(clk)): Int(4);
  input flush(Dynamic(clk));
  output head_tag(Dynamic(clk)): Int(16);
} {
  let t = Dynamic(clk);
  reg live(t): Bits(16) = 0#16;
  reg tail(t): Int(4) = 0#4;
  reg tags(t): Array(Int(16), 16) = 0;
  reg aux(t): Array(Int(16), 16) = 0;
  logic free(t): Bits(16) = ~live;
  logic allocate(t): Bits(16) = free.firstOne();
  logic enq_a(t) = enq && mode;
  logic enq_b(t) = enq && (!mode);
  logic next_live(t): Bits(16);

  for i in 0..16 {
    logic idx(t): Int(4) = i.toInt(4);
    logic insert_a(t) = enq_a && allocate{i};
    logic insert_b(t) = enq_b && (tail == idx);
    logic rem(t) = (!insert_a) && (retire_idx == idx);
    assign next_live{i} = (!flush) && ((enq && (live{i} || allocate{i})) || (live{i} && (!rem)));
    seq clk {
      if insert_a {
        tags[i] = tag_in;
      }
      if insert_b {
        aux[i] = tag_in ^ 0x5555#16;
      }
    }
  }
  seq clk {
    live = next_live;
    if enq {
      tail = tail + 1#4;
    }
  }
  assign head_tag = tags.select(tail) ^ aux.select(tail);
}

@top
module OutlinedDeadChainTop(clk: Clock(reset: sync)) {
  input dispatch_a(Dynamic(clk));
  input dispatch_b(Dynamic(clk));
  input mode_a(Dynamic(clk));
  input mode_b(Dynamic(clk));
  input flush(Dynamic(clk));
  input retire_idx(Dynamic(clk)): Int(4);
  input din(Dynamic(clk)): Int(16);
  output out_a(Dynamic(clk)): Int(16);
  output out_b(Dynamic(clk)): Int(16);
} {
  let t = Dynamic(clk);
  mod qa = DeadQueue(clk);
  mod qb = DeadQueue(clk);
  reg cross_a(t): Int(16) = 1#16;
  reg cross_b(t): Int(16) = 2#16;

  assign {
    qa.enq = dispatch_a;
    qa.mode = mode_a;
    qa.tag_in = din ^ cross_b;
    qa.retire_idx = retire_idx;
    qa.flush = flush;

    qb.enq = dispatch_b;
    qb.mode = mode_b;
    qb.tag_in = din ^ cross_a;
    qb.retire_idx = retire_idx;
    qb.flush = flush;

    out_a = qa.head_tag ^ cross_a;
    out_b = qb.head_tag ^ cross_b;
  }

  seq clk {
    if dispatch_a {
      cross_a = qa.head_tag + din;
    }
    if dispatch_b {
      cross_b = qb.head_tag ^ din;
    }
  }
}
"#;
    let design = compile_neo_source(src);
    let (h1, _) = emit_sim_cpp(&design, "GdRef", 1, false);
    let (h2, rep2) = emit_sim_cpp(&design, "GdMt", 2, true);
    assert!(rep2.intra_cycle_partitions[0].1.applied);
    assert!(
        h2.contains("step_part_") && h2.contains("_gated_"),
        "expected per-partition outlined gated helper in generated header"
    );

    let cpp_main = r#"
#include <cstdint>
#include <cstdio>
#include "gd_ref.hpp"
#include "gd_mt.hpp"

int main() {
  GdRef s1;
  GdMt s2_1t;
  s2_1t.set_threads(1u);
  GdMt s2;
  s1.step_clk_reset();
  s2_1t.step_clk_reset();
  s2.step_clk_reset();

  for (uint64_t c = 0; c < 2000; ++c) {
    const uint8_t da = ((c * 3u + 1u) % 5u != 0u) ? 1u : 0u;
    const uint8_t db = ((c * 7u + 2u) % 4u != 0u) ? 1u : 0u;
    const uint8_t ma = ((c >> 1) & 1u);
    const uint8_t mb = ((c >> 2) & 1u);
    const uint8_t fl = (c % 37u == 0u) ? 1u : 0u;
    const uint8_t ri = static_cast<uint8_t>((c * 5u) & 15u);
    const int16_t din = static_cast<int16_t>((c * 1337u + 19u) & 0xFFFFu);

    auto apply = [&](auto& s) {
      s.dispatch_a = da; s.dispatch_b = db;
      s.mode_a = ma; s.mode_b = mb;
      s.flush = fl; s.retire_idx = ri; s.din = din;
      s.step_clk();
    };
    apply(s1);
    apply(s2_1t);
    apply(s2);

    if (s2_1t.out_a != s1.out_a || s2_1t.out_b != s1.out_b ||
        s2.out_a != s1.out_a || s2.out_b != s1.out_b) {
      std::fprintf(stderr, "outlined gated mismatch at cycle %llu\n", (unsigned long long)c);
      return 1;
    }
  }
  return 0;
}
"#;
    compile_and_run_cpp(
        "repcut_outlined_dead_chain",
        &[("gd_ref.hpp", &h1), ("gd_mt.hpp", &h2)],
        cpp_main,
        &[],
    );
}

#[test]
fn mt_repcut_assertion_capture_partition1_preserves_partition0_state() {
    let src = r#"
@top
module RepCutAssertP1Top(clk: Clock(reset: sync)) {
  input en_a(Dynamic(clk));
  input en_b(Dynamic(clk));
  input din(Dynamic(clk)): Int(32);
  input fail_b(Dynamic(clk));
  output out_a(Dynamic(clk)): Int(32);
  output out_b(Dynamic(clk)): Int(32);
  output out_cross(Dynamic(clk)): Int(32);
} {
  let t = Dynamic(clk);
  // Bank A (single heavy cluster so LPT places it in partition 0): no failing assertion.
  reg a0(t): Int(32) = 10#32;
  reg a1(t): Int(32) = 20#32;
  logic am0(t): Int(32) = a0 ^ din;
  logic am1(t): Int(32) = am0 + a1;
  logic am2(t): Int(32) = am1 ^ 0x1111#32;
  logic am3(t): Int(32) = am2 + a0;
  logic am4(t): Int(32) = am3 ^ 0x2222#32;
  logic am5(t): Int(32) = am4 + a1;
  logic am6(t): Int(32) = am5 ^ 0x3333#32;
  logic am7(t): Int(32) = am6 + a0;
  logic am8(t): Int(32) = am7 ^ 0x4444#32;
  logic am9(t): Int(32) = am8 + a1;
  logic am10(t): Int(32) = am9 ^ 0x5555#32;
  logic am11(t): Int(32) = am10 + a0;
  logic am12(t): Int(32) = am11 ^ 0x6666#32;
  logic am13(t): Int(32) = am12 + a1;
  logic am14(t): Int(32) = am13 ^ 0x7777#32;
  logic am15(t): Int(32) = am14 + a0;

  // Bank B (lighter -> partition 1): contains an assertion driven by state + input combinational logic.
  reg b0(t): Int(32) = 7#32;
  reg b1(t): Int(32) = 11#32;

  logic b_mix0(t): Int(32) = b0 ^ din;
  logic b_mix1(t): Int(32) = b_mix0 + b1;
  logic b_mix2(t): Int(32) = b_mix1 ^ 0x5555#32;
  logic fail_cond(t) = fail_b && ((b_mix2 | 1#32) != 0#32);
  logic pred_b(t) = !fail_cond;

  seq clk {
    if en_a {
      a0 = a0 + b0 + am15 + 1#32;
    } else {
      a0 = a0 + am15 + 3#32;
    }
  }
  seq clk {
    a1 = a1 ^ am15;
  }
  seq clk {
    assert(pred_b, "p1_boom");
    if en_b {
      b0 = b0 + a0 + b_mix2;
      b1 = b1 ^ b0;
    } else {
      b1 = b1 + 3#32;
    }
  }

  assign out_a = a0 ^ a1;
  assign out_b = b0 + b1;
  assign out_cross = a0 + b0;
}
"#;
    let design = compile_neo_source(src);
    let (h1, _) = emit_sim_cpp(&design, "RefSim", 1, false);
    let (h2, rep2) = emit_sim_cpp(&design, "MtSim", 2, true);
    let (_, pr2) = &rep2.intra_cycle_partitions[0];
    assert!(pr2.applied, "expected K=2 RepCut applied: {pr2:?}");
    assert_eq!(pr2.num_partitions, 2);
    assert!(
        !h2.contains("step_clk_serial"),
        "expected step_clk_serial() to be eliminated"
    );
    assert!(
        h2.contains("check_clk_assertions"),
        "expected cold check_clk_assertions() in partitioned header"
    );
    let p0_fn = h2
        .split("void step_part_0(")
        .nth(1)
        .and_then(|s| s.split("void step_part_1(").next())
        .expect("step_part_0 body");
    let p1_fn = h2
        .split("void step_part_1(")
        .nth(1)
        .and_then(|s| s.split("void eval_post_barrier_outputs(").next())
        .expect("step_part_1 body");
    assert!(
        p0_fn.contains("p1_boom") ^ p1_fn.contains("p1_boom"),
        "expected exactly one partition to own p1_boom assertion"
    );

    let cpp_main = r#"
#include <cassert>
#include <cstdint>
#include <cstring>
#include "ref_sim.hpp"
#include "mt_sim.hpp"

int main() {
  // 1. step_clk() under neo_capture_assertions = true: normal, failing P1, and recovery.
  {
    RefSim ref;
    MtSim mt;
    MtSim mt1;
    mt1.set_threads(1u);
    ref.step_clk_reset();
    mt.step_clk_reset();
    mt1.step_clk_reset();
    ref.neo_capture_assertions = true;
    mt.neo_capture_assertions = true;
    mt1.neo_capture_assertions = true;

    for (uint64_t c = 0; c < 30; ++c) {
      const uint8_t ea = (c % 2 == 0) ? 1 : 0;
      const uint8_t eb = (c % 3 != 0) ? 1 : 0;
      const int32_t din = static_cast<int32_t>(c * 0x10203u + 17u);
      ref.en_a = mt.en_a = mt1.en_a = ea;
      ref.en_b = mt.en_b = mt1.en_b = eb;
      ref.din = mt.din = mt1.din = din;
      ref.fail_b = mt.fail_b = mt1.fail_b = 0;
      ref.step_clk();
      mt.step_clk();
      mt1.step_clk();
      assert(ref.neo_assertion_failure == nullptr);
      assert(mt.neo_assertion_failure == nullptr);
      assert(mt1.neo_assertion_failure == nullptr);
      assert(mt.out_a == ref.out_a && mt1.out_a == ref.out_a);
      assert(mt.out_b == ref.out_b && mt1.out_b == ref.out_b);
      assert(mt.out_cross == ref.out_cross && mt1.out_cross == ref.out_cross);
    }

    const int32_t pre_a = ref.out_a;
    const int32_t pre_b = ref.out_b;
    const int32_t pre_cross = ref.out_cross;

    // Trigger assertion in partition 1; partition 0 must stay completely unmodified.
    ref.en_a = mt.en_a = mt1.en_a = 1;
    ref.en_b = mt.en_b = mt1.en_b = 1;
    ref.din = mt.din = mt1.din = 0x12345678;
    ref.fail_b = mt.fail_b = mt1.fail_b = 1;
    ref.step_clk();
    mt.step_clk();
    mt1.step_clk();
    assert(ref.neo_assertion_failure != nullptr);
    assert(mt.neo_assertion_failure != nullptr);
    assert(mt1.neo_assertion_failure != nullptr);
    assert(std::strcmp(ref.neo_assertion_failure, mt.neo_assertion_failure) == 0);
    assert(std::strcmp(ref.neo_assertion_failure, mt1.neo_assertion_failure) == 0);
    assert(std::strstr(mt.neo_assertion_failure, "p1_boom") != nullptr);
    assert(mt.out_a == pre_a && mt1.out_a == pre_a && ref.out_a == pre_a);
    assert(mt.out_b == pre_b && mt1.out_b == pre_b && ref.out_b == pre_b);
    assert(mt.out_cross == pre_cross && mt1.out_cross == pre_cross && ref.out_cross == pre_cross);

    // Clear failure and continue stepping: internal P0/P1 registers must match T=1 cycle-for-cycle.
    ref.neo_assertion_failure = nullptr;
    mt.neo_assertion_failure = nullptr;
    mt1.neo_assertion_failure = nullptr;
    for (uint64_t c = 0; c < 15; ++c) {
      ref.en_a = mt.en_a = mt1.en_a = 1;
      ref.en_b = mt.en_b = mt1.en_b = 1;
      ref.din = mt.din = mt1.din = static_cast<int32_t>(c * 97u + 5u);
      ref.fail_b = mt.fail_b = mt1.fail_b = 0;
      ref.step_clk();
      mt.step_clk();
      mt1.step_clk();
      assert(mt.neo_assertion_failure == nullptr);
      assert(mt.out_a == ref.out_a && mt1.out_a == ref.out_a);
      assert(mt.out_b == ref.out_b && mt1.out_b == ref.out_b);
      assert(mt.out_cross == ref.out_cross && mt1.out_cross == ref.out_cross);
    }
  }

  // 2. run_clk() under neo_capture_assertions = true: non-failing and failing cycles.
  {
    RefSim ref;
    MtSim mt;
    ref.step_clk_reset();
    mt.step_clk_reset();
    ref.neo_capture_assertions = true;
    mt.neo_capture_assertions = true;

    uint64_t r_k = 0, m_k = 0;
    uint64_t r_done = ref.run_clk([&](const RefSim::Outputs& o, RefSim::Inputs& in) -> bool {
      in.en_a = 1;
      in.en_b = (r_k % 2 == 0) ? 1 : 0;
      in.din = static_cast<int32_t>(o.out_a ^ static_cast<int32_t>(r_k * 13u));
      in.fail_b = 0;
      ++r_k;
      return true;
    }, 12);
    uint64_t m_done = mt.run_clk([&](const MtSim::Outputs& o, MtSim::Inputs& in) -> bool {
      in.en_a = 1;
      in.en_b = (m_k % 2 == 0) ? 1 : 0;
      in.din = static_cast<int32_t>(o.out_a ^ static_cast<int32_t>(m_k * 13u));
      in.fail_b = 0;
      ++m_k;
      return true;
    }, 12);
    assert(r_done == 12 && m_done == 12);
    assert(ref.neo_assertion_failure == nullptr && mt.neo_assertion_failure == nullptr);
    assert(mt.out_a == ref.out_a && mt.out_b == ref.out_b && mt.out_cross == ref.out_cross);

    const int32_t pre_a = ref.out_a;
    const int32_t pre_b = ref.out_b;
    const int32_t pre_cross = ref.out_cross;
    int32_t ref_before_fail_a = pre_a;
    int32_t mt_before_fail_a = pre_a;

    uint64_t r_c = 0, m_c = 0;
    r_done = ref.run_clk([&](const RefSim::Outputs& o, RefSim::Inputs& in) -> bool {
      if (r_c == 5) ref_before_fail_a = o.out_a;
      in.en_a = 1;
      in.en_b = 1;
      in.din = static_cast<int32_t>(o.out_cross + static_cast<int32_t>(r_c * 31u + 1u));
      in.fail_b = (r_c == 5) ? 1 : 0;
      ++r_c;
      return true;
    }, 20);
    m_done = mt.run_clk([&](const MtSim::Outputs& o, MtSim::Inputs& in) -> bool {
      if (m_c == 5) mt_before_fail_a = o.out_a;
      in.en_a = 1;
      in.en_b = 1;
      in.din = static_cast<int32_t>(o.out_cross + static_cast<int32_t>(m_c * 31u + 1u));
      in.fail_b = (m_c == 5) ? 1 : 0;
      ++m_c;
      return true;
    }, 20);
    assert(r_done == 5 && m_done == 5);
    assert(ref.neo_assertion_failure && mt.neo_assertion_failure);
    assert(std::strcmp(ref.neo_assertion_failure, mt.neo_assertion_failure) == 0);
    assert(mt_before_fail_a == ref_before_fail_a);
    assert(mt.out_a == ref_before_fail_a && ref.out_a == ref_before_fail_a);
    assert(mt.out_a == ref.out_a && mt.out_b == ref.out_b && mt.out_cross == ref.out_cross);

    ref.neo_assertion_failure = nullptr;
    mt.neo_assertion_failure = nullptr;
    ref.fail_b = mt.fail_b = 0;
    ref.step_clk();
    mt.step_clk();
    assert(mt.neo_assertion_failure == nullptr);
    assert(mt.out_a == ref.out_a && mt.out_b == ref.out_b && mt.out_cross == ref.out_cross);
  }
  return 0;
}
"#;
    compile_and_run_cpp(
        "repcut_assert_p1_preserves_p0",
        &[("ref_sim.hpp", &h1), ("mt_sim.hpp", &h2)],
        cpp_main,
        &[],
    );
}

#[test]
fn mt_repcut_persistent_run_and_workerpool_partial_active() {
    let src = r#"
@top
module RunRingTop(clk: Clock(reset: sync)) {
  input din(Dynamic(clk)): Int(32);
  input arm(Dynamic(clk)): Bits(1);
  output out0(Dynamic(clk)): Int(32);
  output checksum(Dynamic(clk)): Int(32);
} {
  let t = Dynamic(clk);
  reg b0(t): Int(32) = 1#32;
  reg b1(t): Int(32) = 3#32;
  reg b2(t): Int(32) = 5#32;
  reg b3(t): Int(32) = 7#32;
  seq clk {
    assert(arm == 0#1 || (din != 0x0BAD0001#32 && din != 0x0BAD0003#32), "boom_p0");
    b0 = ((b0 + din) ^ (b3 >> 2#5)) * 0x01000193#32;
  }
  seq clk {
    b1 = ((b1 ^ din) + (b0 << 3#5)) * 0x01000193#32;
  }
  seq clk {
    assert(arm == 0#1 || (din != 0x0BAD0002#32 && din != 0x0BAD0003#32), "boom_p2");
    b2 = ((b2 + din) ^ (b1 >> 1#5)) * 0x01000193#32;
  }
  seq clk {
    b3 = ((b3 ^ din) + (b2 << 2#5)) * 0x01000193#32;
  }
  assign {
    out0 = b0;
    checksum = b0 ^ b1 ^ b2 ^ b3;
  }
}
"#;
    let design = compile_neo_source(src);
    let (h1, _) = emit_sim_cpp(&design, "RingRef", 1, false);
    let (h4, rep4) = emit_sim_cpp(&design, "RingMt4", 4, true);
    let (_, pr4) = &rep4.intra_cycle_partitions[0];
    assert!(pr4.applied, "expected RepCut applied: {pr4:?}");
    assert_eq!(pr4.num_partitions, 4, "expected K=4 partitions: {pr4:?}");
    assert!(
        h4.contains("step_clk_parallel_dispatch_pool(_pool, _active)"),
        "expected step_clk_parallel_dispatch_pool in run_clk"
    );
    assert!(
        h4.contains("inline void eval_post_barrier_outputs()"),
        "expected inline eval_post_barrier_outputs"
    );

    let cpp_main = r#"
#include <array>
#include <atomic>
#include <cassert>
#include <chrono>
#include <cstdint>
#include <cstdio>
#include <cstring>
#include <thread>
#include "ring_ref.hpp"
#include "ring_mt4.hpp"

static void check_eq(const RingRef& r, const RingMt4& m, const char* tag) {
  if (r.out0 != m.out0 || r.checksum != m.checksum) {
    std::fprintf(stderr, "mismatch (%s): ref=(%d,%d) mt=(%d,%d)\n",
                 tag, r.out0, r.checksum, m.out0, m.checksum);
    std::abort();
  }
}

template <class SimT>
static uint64_t drive_run(SimT& sim, uint64_t n, uint64_t& seq, uint64_t stop_at = ~0ULL) {
  uint64_t local_i = 0;
  return sim.run([&](const typename SimT::Outputs& o, typename SimT::Inputs& in) noexcept -> bool {
    (void)o;
    in.arm = 0;
    in.din = static_cast<int32_t>((seq * 2654435761u + 17u) ^ (local_i * 131u));
    if (local_i == stop_at) {
      return false;
    }
    ++seq;
    ++local_i;
    return true;
  }, n);
}

int main() {
  // 1. Edge cases: n == 0, n == 1, n == 2, early io exit at cycle 0 and mid-run.
  {
    RingRef r;
    RingMt4 m;
    r.step_reset();
    m.step_reset();
    check_eq(r, m, "after_reset");

    uint64_t sr = 1, sm = 1;
    // n == 0 must not invoke io or step.
    r.din = 777; m.din = 777;
    assert(drive_run(r, 0, sr) == 0);
    assert(drive_run(m, 0, sm) == 0);
    assert(r.din == 777 && m.din == 777);
    check_eq(r, m, "n0");

    // n == 1 uses single-cycle path cleanly.
    assert(drive_run(r, 1, sr) == 1);
    assert(drive_run(m, 1, sm) == 1);
    check_eq(r, m, "n1");

    // n == 2 exercises multi-cycle run() loop cleanly.
    assert(drive_run(r, 2, sr) == 2);
    assert(drive_run(m, 2, sm) == 2);
    check_eq(r, m, "n2");

    // Early io exit at iteration 0: copies modified _in back and returns 0.
    assert(drive_run(r, 8, sr, 0) == 0);
    assert(drive_run(m, 8, sm, 0) == 0);
    assert(r.din == m.din);
    check_eq(r, m, "early_0");

    // Early io exit mid-run (stop at iteration 5 of 16).
    assert(drive_run(r, 16, sr, 5) == 5);
    assert(drive_run(m, 16, sm, 5) == 5);
    assert(r.din == m.din);
    check_eq(r, m, "early_5");
  }

  // 2. Repeated run() calls interleaved with step() across set_threads(1, 2, 3, 4) on K=4.
  {
    RingRef r;
    RingMt4 m;
    r.step_reset();
    m.step_reset();
    uint64_t sr = 100, sm = 100;
    const uint32_t thread_seq[] = {4u, 2u, 3u, 1u, 4u, 2u, 1u, 3u, 4u};
    const uint64_t cyc_seq[] = {5u, 7u, 4u, 6u, 3u, 2u, 9u, 11u, 1u};
    for (size_t i = 0; i < sizeof(thread_seq) / sizeof(thread_seq[0]); ++i) {
      m.set_threads(thread_seq[i]);
      const uint64_t n = cyc_seq[i];
      assert(drive_run(r, n, sr) == n);
      assert(drive_run(m, n, sm) == n);
      check_eq(r, m, "thread_seq_run");

      // Interleave single step() to exercise parity_ handoff back and forth.
      r.din = m.din = static_cast<int32_t>(i * 977 + 13);
      r.arm = m.arm = 0;
      r.step();
      m.step();
      check_eq(r, m, "thread_seq_step");
    }
  }

  // 3. Assertion capture in step() and run() (both pre-set and mid-run toggle).
  {
    RingRef r;
    RingMt4 m;
    r.step_reset();
    m.step_reset();
    r.neo_capture_assertions = true;
    m.neo_capture_assertions = true;

    // 3a. Multi-partition assertion priority in step() (p0 and p2 fire -> p0 wins).
    r.arm = m.arm = 1;
    r.din = m.din = 0x0BAD0003;
    r.step();
    m.step();
    assert(r.neo_assertion_failure && m.neo_assertion_failure);
    assert(std::strcmp(r.neo_assertion_failure, m.neo_assertion_failure) == 0);
    assert(std::strstr(m.neo_assertion_failure, "boom_p0") != nullptr);
    check_eq(r, m, "step_assert_p0");

    // 3b. Partition 2 assertion in step().
    r.neo_assertion_failure = m.neo_assertion_failure = nullptr;
    r.din = m.din = 0x0BAD0002;
    r.step();
    m.step();
    assert(r.neo_assertion_failure && m.neo_assertion_failure);
    assert(std::strcmp(r.neo_assertion_failure, m.neo_assertion_failure) == 0);
    assert(std::strstr(m.neo_assertion_failure, "boom_p2") != nullptr);
    check_eq(r, m, "step_assert_p2");

    // 3c. Assertion capture inside run() when neo_capture_assertions is already true.
    r.neo_assertion_failure = m.neo_assertion_failure = nullptr;
    uint64_t cr = 0, cm = 0;
    const uint64_t dr = r.run([&](const RingRef::Outputs&, RingRef::Inputs& in) noexcept -> bool {
      in.arm = (cr >= 3) ? 1 : 0;
      in.din = (cr == 4) ? 0x0BAD0002 : static_cast<int32_t>(cr + 11);
      ++cr;
      return true;
    }, 10);
    const uint64_t dm = m.run([&](const RingMt4::Outputs&, RingMt4::Inputs& in) noexcept -> bool {
      in.arm = (cm >= 3) ? 1 : 0;
      in.din = (cm == 4) ? 0x0BAD0002 : static_cast<int32_t>(cm + 11);
      ++cm;
      return true;
    }, 10);
    assert(dr == 4 && dm == 4);
    assert(r.neo_assertion_failure && m.neo_assertion_failure);
    assert(std::strcmp(r.neo_assertion_failure, m.neo_assertion_failure) == 0);
    assert(std::strstr(m.neo_assertion_failure, "boom_p2") != nullptr);
    check_eq(r, m, "run_assert_preset");

    // 3d. Re-enter persistent run() after clearing capture flag, then toggle mid-run inside io.
    r.neo_assertion_failure = m.neo_assertion_failure = nullptr;
    r.neo_capture_assertions = false;
    m.neo_capture_assertions = false;
    cr = 0; cm = 0;
    const uint64_t dr2 = r.run([&](const RingRef::Outputs&, RingRef::Inputs& in) noexcept -> bool {
      if (cr == 3) r.neo_capture_assertions = true;
      in.arm = (cr >= 5) ? 1 : 0;
      in.din = (cr == 6) ? 0x0BAD0001 : static_cast<int32_t>(cr * 31 + 5);
      ++cr;
      return true;
    }, 12);
    const uint64_t dm2 = m.run([&](const RingMt4::Outputs&, RingMt4::Inputs& in) noexcept -> bool {
      if (cm == 3) m.neo_capture_assertions = true;
      in.arm = (cm >= 5) ? 1 : 0;
      in.din = (cm == 6) ? 0x0BAD0001 : static_cast<int32_t>(cm * 31 + 5);
      ++cm;
      return true;
    }, 12);
    assert(dr2 == 6 && dm2 == 6);
    assert(r.neo_assertion_failure && m.neo_assertion_failure);
    assert(std::strcmp(r.neo_assertion_failure, m.neo_assertion_failure) == 0);
    assert(std::strstr(m.neo_assertion_failure, "boom_p0") != nullptr);
    check_eq(r, m, "run_assert_toggle_midrun");
  }

  // 4. Direct WorkerPool partial active_t sequences, clamping, and sleep/wake handoff.
  {
    neo_sim::WorkerPool pool(4u);
    const uint32_t seq[] = {4u, 2u, 4u, 1u, 3u, 2u, 0u, 8u, 2u, 4u, 3u, 4u};
    for (int iter = 0; iter < 100; ++iter) {
      for (uint32_t req : seq) {
        const uint32_t expected_active = (req <= 1u) ? 1u : (req > 4u ? 4u : req);
        std::array<std::atomic<uint32_t>, 4> hits{};
        pool.run_slots(req, [&](uint32_t tid) noexcept {
          assert(tid < expected_active);
          hits[tid].fetch_add(1u, std::memory_order_relaxed);
        });
        for (uint32_t t = 0; t < expected_active; ++t) {
          assert(hits[t].load(std::memory_order_relaxed) == 1u);
        }
        for (uint32_t t = expected_active; t < 4u; ++t) {
          assert(hits[t].load(std::memory_order_relaxed) == 0u);
        }
      }
      if (iter == 40 || iter == 80) {
        std::this_thread::sleep_for(std::chrono::milliseconds(5));
      }
    }
  }
  return 0;
}
"#;
    compile_and_run_cpp(
        "repcut_persistent_run",
        &[("ring_ref.hpp", &h1), ("ring_mt4.hpp", &h4)],
        cpp_main,
        &["-Wall", "-Wextra"],
    );
}

#[test]
fn mt_repcut_lightest_on_zero_equiv() {
    let asym_src = r#"
@top
module AsymLightestTop(clk: Clock(reset: sync)) {
  input din(Dynamic(clk)): Int(32);
  output q(Dynamic(clk)): Int(32);
} {
  let t = Dynamic(clk);
  reg light0(t): Int(32) = 1#32;
  reg med_a(t): Int(32) = 2#32;
  reg med_b(t): Int(32) = 3#32;
  reg heavy0(t): Int(32) = 4#32;

  logic ma1(t): Int(32) = (med_a + din) ^ (med_a << 1#5);
  logic ma2(t): Int(32) = (ma1 * 0x01000193#32) ^ (ma1 >> 3#5);

  logic mb1(t): Int(32) = (med_b + din) ^ (med_b << 2#5);
  logic mb2(t): Int(32) = (mb1 * 0x01000193#32) ^ (mb1 >> 5#5);
  logic mb3(t): Int(32) = (mb2 + mb1) ^ (mb2 << 4#5);

  logic h1(t): Int(32) = (heavy0 + din) ^ (heavy0 << 1#5);
  logic h2(t): Int(32) = (h1 * 0x9e3779b1#32) ^ (h1 >> 7#5);
  logic h3(t): Int(32) = (h2 + h1) ^ (h2 << 3#5);
  logic h4(t): Int(32) = (h3 * 0x85ebca6b#32) ^ (h3 >> 9#5);
  logic h5(t): Int(32) = (h4 + h3) ^ (h4 << 5#5);

  seq clk { light0 = light0 + din; }
  seq clk { med_a = ma2 + 1#32; }
  seq clk { med_b = mb3 + 2#32; }
  seq clk { heavy0 = h5 + 3#32; }

  assign q = light0 ^ med_a ^ med_b ^ heavy0;
}
"#;

    let d_asym = compile_neo_source(asym_src);
    let (h_asym_ref, _) = emit_sim_cpp(&d_asym, "AsymRef", 1, false);
    let (h_asym_mt, rep_asym) = emit_sim_cpp(&d_asym, "AsymMt", 4, true);
    let (_, pr_asym) = &rep_asym.intra_cycle_partitions[0];
    assert!(pr_asym.applied, "expected asymmetric partition");
    assert_eq!(pr_asym.num_partitions, 4);

    let p0_start = h_asym_mt
        .find("struct alignas(64) PartState_0")
        .expect("PartState_0 in header");
    let p0_end = p0_start + h_asym_mt[p0_start..].find("} part_0_;").expect("part_0_");
    let p0_block = &h_asym_mt[p0_start..p0_end];
    assert!(
        p0_block.contains("r_light0"),
        "expected lightest state r_light0 in PartState_0:\n{p0_block}"
    );

    let cpp_main = r#"
#include <cstdint>
#include <cstdio>
#include "asym_ref.hpp"
#include "asym_mt.hpp"

int main() {
  AsymRef asym_ref;
  AsymMt asym_mt4;
  AsymMt asym_mt2;
  asym_mt2.set_threads(2u);
  AsymMt asym_mt1;
  asym_mt1.set_threads(1u);

  asym_ref.step_clk_reset();
  asym_mt4.step_clk_reset();
  asym_mt2.step_clk_reset();
  asym_mt1.step_clk_reset();

  for (uint64_t c = 0; c < 1000; ++c) {
    const int32_t d = static_cast<int32_t>(c * 2654435761u + 17u);
    asym_ref.din = d; asym_mt4.din = d; asym_mt2.din = d; asym_mt1.din = d;
    asym_ref.step_clk(); asym_mt4.step_clk(); asym_mt2.step_clk(); asym_mt1.step_clk();
    if (asym_mt4.q != asym_ref.q || asym_mt2.q != asym_ref.q || asym_mt1.q != asym_ref.q) {
      std::fprintf(stderr, "asym lightest-0 mismatch at cycle %llu\n", (unsigned long long)c);
      return 1;
    }
  }
  return 0;
}
"#;
    compile_and_run_cpp(
        "repcut_lightest_0",
        &[("asym_ref.hpp", &h_asym_ref), ("asym_mt.hpp", &h_asym_mt)],
        cpp_main,
        &[],
    );
}

#[test]
fn mt_repcut_unwritten_reg_sync_and_async_reset_equiv() {
    let sync_src = r#"
@top
module UnwrittenSyncTop(clk: Clock(reset: sync)) {
  input din(Dynamic(clk)): Int(64);
  output out_state(Dynamic(clk)): Int(64);
  output out_in(Dynamic(clk)): Int(64);
} {
  let t = Dynamic(clk);
  logic never_en(t) = 0#1;
  reg cfg_ro(t): Bits(64) = 0x123456789abcdef0#64;
  reg cfg_wide(t): Bits(128) = 0xfedcba98765432100123456789abcdef#128;
  reg p0(t): Int(64) = 11#64;
  reg p1(t): Int(64) = 22#64;
  reg p2(t): Int(64) = 33#64;
  reg p3(t): Int(64) = 44#64;

  seq clk {
    if never_en {
      cfg_ro = 0#64;
      cfg_wide = 0#128;
    }
  }
  seq clk { p0 = (p0 + (p3 ^ cfg_ro.asInt())) ^ cfg_wide{63:0}.asInt() ^ din; }
  seq clk { p1 = (p1 + (p0 ^ cfg_ro.asInt())) ^ cfg_wide{127:64}.asInt() ^ (din << 1#6); }
  seq clk { p2 = (p2 + (p1 ^ cfg_ro.asInt())) ^ cfg_wide{63:0}.asInt() ^ (din << 2#6); }
  seq clk { p3 = (p3 + (p2 ^ cfg_ro.asInt())) ^ cfg_wide{127:64}.asInt() ^ (din << 3#6); }

  assign out_state = p0 ^ p1 ^ p2 ^ p3 ^ cfg_ro.asInt() ^ cfg_wide{63:0}.asInt();
  assign out_in = out_state + din;
}
"#;

    let async_src = r#"
@top
module UnwrittenAsyncTop(clk: Clock(reset: async, active: low)) {
  input din(Dynamic(clk)): Int(64);
  output out_sum(Dynamic(clk)): Int(64);
} {
  let t = Dynamic(clk);
  logic never_en(t) = 0#1;
  reg cfg_async_ro(t): Bits(64) = 0x0badc0de11223344#64;
  reg a0(t): Int(64) = 5#64;
  reg a1(t): Int(64) = 6#64;
  reg a2(t): Int(64) = 7#64;
  reg a3(t): Int(64) = 8#64;

  seq clk {
    if never_en { cfg_async_ro = 0#64; }
  }
  seq clk { a0 = a0 + (a3 ^ cfg_async_ro.asInt()) + din; }
  seq clk { a1 = a1 + (a0 ^ cfg_async_ro.asInt()) + (din << 1#6); }
  seq clk { a2 = a2 + (a1 ^ cfg_async_ro.asInt()) + (din << 2#6); }
  seq clk { a3 = a3 + (a2 ^ cfg_async_ro.asInt()) + (din << 3#6); }

  assign out_sum = a0 + a1 + a2 + a3 + cfg_async_ro.asInt();
}
"#;

    let d_sync = compile_neo_source(sync_src);
    let (hs_ref, _) = emit_sim_cpp(&d_sync, "UwSyncRef", 1, false);
    let (hs_mt, rep_s) = emit_sim_cpp(&d_sync, "UwSyncMt", 4, true);
    let (_, pr_s) = &rep_s.intra_cycle_partitions[0];
    assert!(pr_s.applied && pr_s.num_partitions == 4);

    let b_start = hs_mt.find("struct BoundaryBank").expect("BoundaryBank");
    let b_end = b_start + hs_mt[b_start..].find("BoundaryBank boundary_[2];").unwrap();
    let bank_code = &hs_mt[b_start..b_end];
    assert!(
        !bank_code.contains("r_cfg_ro") && !bank_code.contains("r_cfg_wide"),
        "UnwrittenRegs must not appear in BoundaryBank:\n{bank_code}"
    );
    assert!(
        bank_code.contains("r_p0"),
        "written cross-partition reg p0 should still appear in BoundaryBank:\n{bank_code}"
    );

    let d_async = compile_neo_source(async_src);
    let (ha_ref, _) = emit_sim_cpp(&d_async, "UwAsyncRef", 1, false);
    let (ha_mt, rep_a) = emit_sim_cpp(&d_async, "UwAsyncMt", 4, true);
    let (_, pr_a) = &rep_a.intra_cycle_partitions[0];
    assert!(pr_a.applied && pr_a.num_partitions == 4);
    let ba_start = ha_mt
        .find("struct BoundaryBank")
        .expect("BoundaryBank async");
    let ba_end = ba_start
        + ha_mt[ba_start..]
            .find("BoundaryBank boundary_[2];")
            .unwrap();
    assert!(
        !ha_mt[ba_start..ba_end].contains("r_cfg_async_ro"),
        "async UnwrittenReg must not appear in BoundaryBank"
    );

    let cpp_main = r#"
#include <cstdint>
#include <cstdio>
#include "uws_ref.hpp"
#include "uws_mt.hpp"
#include "uwa_ref.hpp"
#include "uwa_mt.hpp"

int main() {
  UwSyncRef sref;
  UwSyncMt smt4;
  UwSyncMt smt2;
  smt2.set_threads(2u);
  UwSyncMt smt1;
  smt1.set_threads(1u);

  if (smt4.out_state != sref.out_state || smt4.out_in != sref.out_in) {
    std::fprintf(stderr, "pre-reset sync mismatch\n");
    return 1;
  }

  for (int i = 0; i < 3; ++i) {
    sref.step_clk_reset(); smt4.step_clk_reset(); smt2.step_clk_reset(); smt1.step_clk_reset();
    if (smt4.out_state != sref.out_state || smt4.out_in != sref.out_in ||
        smt2.out_state != sref.out_state || smt1.out_state != sref.out_state) {
      std::fprintf(stderr, "init reset sync mismatch\n");
      return 1;
    }
  }

  for (uint64_t c = 0; c < 1200; ++c) {
    const int64_t din = static_cast<int64_t>(c * 0x9e3779b97f4a7c15ULL + 13ULL);
    sref.din = din; smt4.din = din; smt2.din = din; smt1.din = din;
    if (c == 600) {
      sref.clk_rst = 1; smt4.clk_rst = 1; smt2.clk_rst = 1; smt1.clk_rst = 1;
      sref.step_clk_checked(); smt4.step_clk_checked(); smt2.step_clk_checked(); smt1.step_clk_checked();
      sref.clk_rst = 0; smt4.clk_rst = 0; smt2.clk_rst = 0; smt1.clk_rst = 0;
    } else {
      sref.step_clk(); smt4.step_clk(); smt2.step_clk(); smt1.step_clk();
    }
    if (smt4.out_state != sref.out_state || smt4.out_in != sref.out_in ||
        smt2.out_state != sref.out_state || smt2.out_in != sref.out_in ||
        smt1.out_state != sref.out_state || smt1.out_in != sref.out_in) {
      std::fprintf(stderr, "sync unwritten reg mismatch at cycle %llu\n", (unsigned long long)c);
      return 1;
    }
  }

  UwAsyncRef aref;
  UwAsyncMt amt4;
  for (uint64_t c = 0; c < 800; ++c) {
    const int64_t din = static_cast<int64_t>(c * 0xbf58476d1ce4e5b9ULL + 7ULL);
    aref.din = din; amt4.din = din;
    if (c == 0 || c == 350) {
      aref.clk_rst_n = 0; amt4.clk_rst_n = 0;
      aref.apply_async_reset_clk(); amt4.apply_async_reset_clk();
      aref.clk_rst_n = 1; amt4.clk_rst_n = 1;
    } else if (c == 600) {
      aref.clk_rst_n = 0; amt4.clk_rst_n = 0;
      aref.step_clk_checked(); amt4.step_clk_checked();
      aref.clk_rst_n = 1; amt4.clk_rst_n = 1;
    } else {
      aref.step_clk(); amt4.step_clk();
    }
    if (amt4.out_sum != aref.out_sum) {
      std::fprintf(stderr, "async unwritten reg mismatch at cycle %llu\n", (unsigned long long)c);
      return 1;
    }
  }
  return 0;
}
"#;
    compile_and_run_cpp(
        "repcut_unwritten_reg_sync_async",
        &[
            ("uws_ref.hpp", &hs_ref),
            ("uws_mt.hpp", &hs_mt),
            ("uwa_ref.hpp", &ha_ref),
            ("uwa_mt.hpp", &ha_mt),
        ],
        cpp_main,
        &[],
    );
}
