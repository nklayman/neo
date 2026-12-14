//! Head-to-head throughput & compile-time benchmark: `neo-sim` vs Verilator 5.032.
//!
//! Run with:
//!   cargo run --release -p neo-sim --example bench_vs_verilator

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

use neo_check::check_program;
use neo_diag::DiagnosticFormatter;
use neo_elab::elaborate;
use neo_ir::verify_design;
use neo_sim::{SimOptions, SimReport, emit_sim_with_report};
use neo_sv::{SvOptions, emit_sv};
use neo_workspace::{MemorySourceProvider, PhysicalSourceProvider, Workspace};

fn compile_source(source: &str) -> (String, String, String, SimReport) {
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

fn compile_file(path: &Path) -> (String, String, String, SimReport) {
    let provider = PhysicalSourceProvider;
    let mut ws = Workspace::new();
    let (_cfg, prog) = ws.load_project(path, &provider, None).expect("load_project");
    compile_loaded(&ws, &prog)
}

fn compile_loaded(
    ws: &Workspace,
    prog: &neo_workspace::LoadedProgram,
) -> (String, String, String, SimReport) {
    let checked = check_program(prog);
    if checked.has_errors() {
        let fmt = DiagnosticFormatter::new(false);
        panic!(
            "check errors:\n{}",
            fmt.format_all(&checked.diagnostics, ws.source_db())
        );
    }
    let res = elaborate(prog, &checked);
    let design = res.design.expect("elaborate");
    verify_design(&design).expect("verify_design");
    let sv = emit_sv(&design, &SvOptions::default());
    let (fused_hpp, report) = emit_sim_with_report(
        &design,
        &SimOptions {
            fuse_pipelines: true,
            class_name: Some("FusedSim".to_string()),
        },
    )
    .expect("emit_sim fused");
    let (ref_hpp, _) = emit_sim_with_report(
        &design,
        &SimOptions {
            fuse_pipelines: false,
            class_name: Some("RefSim".to_string()),
        },
    )
    .expect("emit_sim ref");
    (sv, fused_hpp, ref_hpp, report)
}

fn run_bench(
    name: &str,
    top_module: &str,
    sv: &str,
    fused_hpp: &str,
    ref_hpp: &str,
    report: &SimReport,
    bench_cpp: &str,
) {
    let dir = std::env::temp_dir().join(format!("neo_bench_{name}_{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("mkdir");

    let sv_path = dir.join("dut.sv");
    let fused_path = dir.join("fused.sim.hpp");
    let ref_path = dir.join("ref.sim.hpp");
    let main_path = dir.join("bench.cpp");
    let v_obj = dir.join("vobj");

    fs::write(&sv_path, sv).unwrap();
    fs::write(&fused_path, fused_hpp).unwrap();
    fs::write(&ref_path, ref_hpp).unwrap();
    fs::write(&main_path, bench_cpp).unwrap();

    // Measure standalone neo-sim clang++ compile time.
    let neo_only_cpp = dir.join("neo_only.cpp");
    fs::write(
        &neo_only_cpp,
        "#include \"fused.sim.hpp\"\nint main(){ FusedSim s; s.eval_comb(); return 0; }\n",
    )
    .unwrap();
    let t_neo = Instant::now();
    let neo_build = Command::new("clang++")
        .arg("-O3")
        .arg("-std=c++20")
        .arg("-march=native")
        .arg("-DNDEBUG")
        .arg(&neo_only_cpp)
        .arg("-o")
        .arg(dir.join("neo_only"))
        .output()
        .expect("clang++");
    assert!(
        neo_build.status.success(),
        "neo-sim clang++ failed: {}",
        String::from_utf8_lossy(&neo_build.stderr)
    );
    let neo_compile_ms = t_neo.elapsed().as_secs_f64() * 1000.0;

    // Build combined Verilator + neo-sim benchmark binary using clang++ -O3 -march=native!
    let t_ver = Instant::now();
    let v_build = Command::new("verilator")
        .current_dir(&dir)
        .env("CXX", "clang++")
        .env("LINK", "clang++")
        .arg("--cc")
        .arg("--exe")
        .arg("--build")
        .arg("-j")
        .arg("4")
        .arg("--compiler")
        .arg("clang")
        .arg("-O3")
        .arg("--noassert")
        .arg("--x-initial")
        .arg("0")
        .arg("--x-assign")
        .arg("0")
        .arg("-Wno-DECLFILENAME")
        .arg("-Wno-UNUSEDSIGNAL")
        .arg("-Wno-WIDTHEXPAND")
        .arg("-Wno-WIDTHTRUNC")
        .arg("--Mdir")
        .arg(&v_obj)
        .arg("--top-module")
        .arg(top_module)
        .arg("-CFLAGS")
        .arg(format!(
            "-O3 -std=c++20 -march=native -DNDEBUG -pthread -I{}",
            dir.display()
        ))
        .arg("-LDFLAGS")
        .arg("-pthread")
        .arg("-MAKEFLAGS")
        .arg("CXX=clang++ LINK=clang++")
        .arg(&sv_path)
        .arg(&main_path)
        .output()
        .expect("verilator");
    assert!(
        v_build.status.success(),
        "verilator build failed for {name}:\n{}",
        String::from_utf8_lossy(&v_build.stderr)
    );
    let ver_compile_ms = t_ver.elapsed().as_secs_f64() * 1000.0;

    let exe = v_obj.join(format!("V{top_module}"));
    let run = Command::new(&exe).output().expect("run bench");
    assert!(
        run.status.success(),
        "bench {name} failed:\n{}\n{}",
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr)
    );

    println!("========================================================================");
    println!(
        "BENCH: {name} | clocks={} fused_islands={} inv_guarded={} max_depth={} elim_regs={} stateful={}",
        report.num_clocks,
        report.fused_islands,
        report.invalid_guarded_islands,
        report.max_fused_depth,
        report.eliminated_regs,
        report.stateful_regs
    );
    println!("  strategy: {:?}", report.batch_strategies);
    println!(
        "  compile:  Verilator={ver_compile_ms:.0} ms | neo-sim={neo_compile_ms:.0} ms ({:.1}x faster compile)",
        ver_compile_ms / neo_compile_ms.max(1.0)
    );
    print!("{}", String::from_utf8_lossy(&run.stdout));

    let _ = fs::remove_dir_all(&dir);
}

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

fn main() {
    // 1. alu_pipeline (2-stage)
    {
        let path = repo_root().join("examples/advanced/alu_pipeline/alu_pipeline.neo");
        let (sv, fused, ref_h, rep) = compile_file(&path);
        let cpp = r#"
#include <chrono>
#include <cstdint>
#include <cstdio>
#include <vector>
#include "VTop.h"
#include "fused.sim.hpp"
#include "ref.sim.hpp"

using clk_t = std::chrono::steady_clock;
static double secs(clk_t::time_point a, clk_t::time_point b) {
  return std::chrono::duration<double>(b - a).count();
}

int main() {
  constexpr size_t N = 20'000'000;
  constexpr size_t B = 4096;
  std::vector<uint64_t> in_req(B);
  std::vector<uint32_t> out_resp(B);
  uint64_t s = 0x123456789abcdef0ULL;
  for (size_t i = 0; i < B; ++i) {
    s ^= s << 13; s ^= s >> 7; s ^= s << 17;
    in_req[i] = s & ((1ULL << 39) - 1);
  }

  // Verilator
  VTop vtop;
  uint64_t cv = 0;
  auto t0 = clk_t::now();
  for (size_t done = 0; done < N; done += B) {
    size_t chunk = (N - done < B) ? (N - done) : B;
    for (size_t i = 0; i < chunk; ++i) {
      vtop.req = in_req[i];
      vtop.t_clk = 0; vtop.eval();
      vtop.t_clk = 1; vtop.eval();
      cv += vtop.resp;
    }
  }
  double tv = secs(t0, clk_t::now());

  // neo-sim ref (unfused)
  RefSim rsim;
  uint64_t cr = 0;
  t0 = clk_t::now();
  for (size_t done = 0; done < N; done += B) {
    size_t chunk = (N - done < B) ? (N - done) : B;
    for (size_t i = 0; i < chunk; ++i) {
      rsim.req = in_req[i];
      rsim.step();
      cr += rsim.resp;
    }
  }
  double tr = secs(t0, clk_t::now());

  // neo-sim fused scalar
  FusedSim fsim;
  uint64_t cf = 0;
  t0 = clk_t::now();
  for (size_t done = 0; done < N; done += B) {
    size_t chunk = (N - done < B) ? (N - done) : B;
    for (size_t i = 0; i < chunk; ++i) {
      fsim.req = in_req[i];
      fsim.step();
      cf += fsim.resp;
    }
  }
  double tf = secs(t0, clk_t::now());

  // neo-sim fused batch SoA
  FusedSim bsim;
  uint64_t cb = 0;
  t0 = clk_t::now();
  for (size_t done = 0; done < N; done += B) {
    size_t chunk = (N - done < B) ? (N - done) : B;
    bsim.step_batch_soa(in_req.data(), out_resp.data(), chunk);
    for (size_t i = 0; i < chunk; ++i) cb += out_resp[i];
  }
  double tb = secs(t0, clk_t::now());

  if (cv != cr || cv != cf || cv != cb) {
    std::fprintf(stderr, "CHECKSUM MISMATCH: v=%llu r=%llu f=%llu b=%llu\n",
                 (unsigned long long)cv, (unsigned long long)cr,
                 (unsigned long long)cf, (unsigned long long)cb);
    return 1;
  }
  double mv = (N / 1e6) / tv;
  double mr = (N / 1e6) / tr;
  double mf = (N / 1e6) / tf;
  double mb = (N / 1e6) / tb;
  std::printf("  Verilator:     %8.2f Mcyc/s (1.00x)\n", mv);
  std::printf("  neo-sim ref:   %8.2f Mcyc/s (%.2fx)\n", mr, mr / mv);
  std::printf("  neo-sim fused: %8.2f Mcyc/s (%.2fx)\n", mf, mf / mv);
  std::printf("  neo-sim batch: %8.2f Mcyc/s (%.2fx)\n", mb, mb / mv);
  return 0;
}
"#;
        run_bench("alu_pipeline_2stage", "Top", &sv, &fused, &ref_h, &rep, cpp);
    }

    // 2. Deep 16-stage 64-bit mixing pipeline (crypto / DSP style)
    {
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
        let (sv, fused, ref_h, rep) = compile_source(src);
        let cpp = r#"
#include <chrono>
#include <cstdint>
#include <cstdio>
#include <vector>
#include "VDeepPipe16.h"
#include "fused.sim.hpp"
#include "ref.sim.hpp"

using clk_t = std::chrono::steady_clock;
static double secs(clk_t::time_point a, clk_t::time_point b) {
  return std::chrono::duration<double>(b - a).count();
}

int main() {
  constexpr size_t N = 40'000'000;
  constexpr size_t B = 4096;
  std::vector<uint32_t> va(B), vb(B), ox(B), oy(B);
  uint64_t s = 0xdeadbeefcafebabeULL;
  for (size_t i = 0; i < B; ++i) {
    s ^= s << 13; s ^= s >> 7; s ^= s << 17; va[i] = uint32_t(s);
    s ^= s << 13; s ^= s >> 7; s ^= s << 17; vb[i] = uint32_t(s);
  }

  VDeepPipe16 vtop;
  uint64_t cv = 0;
  auto t0 = clk_t::now();
  for (size_t done = 0; done < N; done += B) {
    size_t chunk = (N - done < B) ? (N - done) : B;
    for (size_t i = 0; i < chunk; ++i) {
      vtop.a = va[i]; vtop.b = vb[i];
      vtop.t_clk = 0; vtop.eval();
      vtop.t_clk = 1; vtop.eval();
      cv += uint64_t(vtop.out_x) ^ uint64_t(vtop.out_y);
    }
  }
  double tv = secs(t0, clk_t::now());

  RefSim rsim;
  uint64_t cr = 0;
  t0 = clk_t::now();
  for (size_t done = 0; done < N; done += B) {
    size_t chunk = (N - done < B) ? (N - done) : B;
    for (size_t i = 0; i < chunk; ++i) {
      rsim.a = va[i]; rsim.b = vb[i]; rsim.step();
      cr += uint64_t(rsim.out_x) ^ uint64_t(rsim.out_y);
    }
  }
  double tr = secs(t0, clk_t::now());

  FusedSim fsim;
  uint64_t cf = 0;
  t0 = clk_t::now();
  for (size_t done = 0; done < N; done += B) {
    size_t chunk = (N - done < B) ? (N - done) : B;
    for (size_t i = 0; i < chunk; ++i) {
      fsim.a = va[i]; fsim.b = vb[i]; fsim.step();
      cf += uint64_t(fsim.out_x) ^ uint64_t(fsim.out_y);
    }
  }
  double tf = secs(t0, clk_t::now());

  FusedSim bsim;
  uint64_t cb = 0;
  t0 = clk_t::now();
  for (size_t done = 0; done < N; done += B) {
    size_t chunk = (N - done < B) ? (N - done) : B;
    bsim.step_batch_soa(va.data(), vb.data(), ox.data(), oy.data(), chunk);
    for (size_t i = 0; i < chunk; ++i) {
      cb += uint64_t(ox[i]) ^ uint64_t(oy[i]);
    }
  }
  double tb = secs(t0, clk_t::now());

  if (cv != cr || cv != cf || cv != cb) {
    std::fprintf(stderr, "CHECKSUM MISMATCH\n");
    return 1;
  }
  double mv = (N / 1e6) / tv;
  double mr = (N / 1e6) / tr;
  double mf = (N / 1e6) / tf;
  double mb = (N / 1e6) / tb;
  std::printf("  Verilator:     %8.2f Mcyc/s (1.00x)\n", mv);
  std::printf("  neo-sim ref:   %8.2f Mcyc/s (%.2fx)\n", mr, mr / mv);
  std::printf("  neo-sim fused: %8.2f Mcyc/s (%.2fx)\n", mf, mf / mv);
  std::printf("  neo-sim batch: %8.2f Mcyc/s (%.2fx)\n", mb, mb / mv);
  return 0;
}
"#;
        run_bench("deep_pipe_16stage", "DeepPipe16", &sv, &fused, &ref_h, &rep, cpp);
    }

    // 3. Closed-loop hybrid: Dynamic FSM + 8-stage SingleCycle pipeline (8-lane super-step!)
    {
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
    s0.x = x; s1.x = s0.y; s2.x = s1.y; s3.x = s2.y;
    s4.x = s3.y; s5.x = s4.y; s6.x = s5.y; s7.x = s6.y;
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
        let (sv, fused, ref_h, rep) = compile_source(src);
        let cpp = r#"
#include <chrono>
#include <cstdint>
#include <cstdio>
#include <vector>
#include "VHybridClosedLoop.h"
#include "fused.sim.hpp"
#include "ref.sim.hpp"

using clk_t = std::chrono::steady_clock;
static double secs(clk_t::time_point a, clk_t::time_point b) {
  return std::chrono::duration<double>(b - a).count();
}

int main() {
  constexpr size_t N = 20'000'000;
  constexpr size_t B = 4096;
  std::vector<uint32_t> din(B), oacc(B), opipe(B);
  uint64_t s = 0xfeedface12345678ULL;
  for (size_t i = 0; i < B; ++i) {
    s ^= s << 13; s ^= s >> 7; s ^= s << 17; din[i] = uint32_t(s);
  }

  VHybridClosedLoop vtop;
  vtop.clk_rst = 0;
  uint64_t cv = 0;
  auto t0 = clk_t::now();
  for (size_t done = 0; done < N; done += B) {
    size_t chunk = (N - done < B) ? (N - done) : B;
    for (size_t i = 0; i < chunk; ++i) {
      vtop.din = din[i];
      vtop.clk = 0; vtop.eval();
      vtop.clk = 1; vtop.eval();
      cv += uint64_t(vtop.acc_out) ^ uint64_t(vtop.pipe_out);
    }
  }
  double tv = secs(t0, clk_t::now());

  RefSim rsim;
  uint64_t cr = 0;
  t0 = clk_t::now();
  for (size_t done = 0; done < N; done += B) {
    size_t chunk = (N - done < B) ? (N - done) : B;
    for (size_t i = 0; i < chunk; ++i) {
      rsim.din = din[i]; rsim.step();
      cr += uint64_t(rsim.acc_out) ^ uint64_t(rsim.pipe_out);
    }
  }
  double tr = secs(t0, clk_t::now());

  FusedSim fsim;
  uint64_t cf = 0;
  t0 = clk_t::now();
  for (size_t done = 0; done < N; done += B) {
    size_t chunk = (N - done < B) ? (N - done) : B;
    for (size_t i = 0; i < chunk; ++i) {
      fsim.din = din[i]; fsim.step();
      cf += uint64_t(fsim.acc_out) ^ uint64_t(fsim.pipe_out);
    }
  }
  double tf = secs(t0, clk_t::now());

  FusedSim bsim;
  uint64_t cb = 0;
  t0 = clk_t::now();
  for (size_t done = 0; done < N; done += B) {
    size_t chunk = (N - done < B) ? (N - done) : B;
    bsim.step_batch_soa(din.data(), oacc.data(), opipe.data(), chunk);
    for (size_t i = 0; i < chunk; ++i) {
      cb += uint64_t(oacc[i]) ^ uint64_t(opipe[i]);
    }
  }
  double tb = secs(t0, clk_t::now());

  if (cv != cr || cv != cf || cv != cb) {
    std::fprintf(stderr, "CHECKSUM MISMATCH\n");
    return 1;
  }
  double mv = (N / 1e6) / tv;
  double mr = (N / 1e6) / tr;
  double mf = (N / 1e6) / tf;
  double mb = (N / 1e6) / tb;
  std::printf("  Verilator:     %8.2f Mcyc/s (1.00x)\n", mv);
  std::printf("  neo-sim ref:   %8.2f Mcyc/s (%.2fx)\n", mr, mr / mv);
  std::printf("  neo-sim fused: %8.2f Mcyc/s (%.2fx)\n", mf, mf / mv);
  std::printf("  neo-sim batch: %8.2f Mcyc/s (%.2fx)\n", mb, mb / mv);
  return 0;
}
"#;
        run_bench(
            "hybrid_closed_loop_8stage",
            "HybridClosedLoop",
            &sv,
            &fused,
            &ref_h,
            &rep,
            cpp,
        );
    }

    // 4. Pure Dynamic(clk) stateful baseline: sync_fifo
    {
        let path = repo_root().join("examples/advanced/sync_fifo/sync_fifo.neo");
        let (sv, fused, ref_h, rep) = compile_file(&path);
        let cpp = r#"
#include <chrono>
#include <cstdint>
#include <cstdio>
#include <vector>
#include "VTop.h"
#include "fused.sim.hpp"

using clk_t = std::chrono::steady_clock;
static double secs(clk_t::time_point a, clk_t::time_point b) {
  return std::chrono::duration<double>(b - a).count();
}

int main() {
  constexpr size_t N = 20'000'000;
  constexpr size_t B = 65536;
  std::vector<uint32_t> enq_req(B), deq_req(B);
  std::vector<uint8_t> deq_ready(B), enq_ready(B), cnt(B);
  uint64_t s = 0xabcdef0123456789ULL;
  for (size_t i = 0; i < B; ++i) {
    s ^= s << 13; s ^= s >> 7; s ^= s << 17;
    enq_req[i] = uint32_t(s & 0x1FFFFULL);
    deq_ready[i] = uint8_t((s >> 17) & 1ULL);
  }

  VTop vtop;
  vtop.clk_rst = 0;
  uint64_t cv = 0;
  auto t0 = clk_t::now();
  for (size_t done = 0; done < N; done += B) {
    size_t chunk = (N - done < B) ? (N - done) : B;
    for (size_t i = 0; i < chunk; ++i) {
      vtop.enq_req = enq_req[i]; vtop.deq_ready = deq_ready[i];
      vtop.clk = 0; vtop.eval();
      vtop.clk = 1; vtop.eval();
      cv = (cv * 1315423911ULL) ^ (uint64_t(vtop.deq_req) ^ (uint64_t(vtop.enq_ready) << 20) ^ (uint64_t(vtop.count) << 24));
    }
  }
  double tv = secs(t0, clk_t::now());

  FusedSim fsim;
  uint64_t cf = 0;
  t0 = clk_t::now();
  for (size_t done = 0; done < N; done += B) {
    size_t chunk = (N - done < B) ? (N - done) : B;
    for (size_t i = 0; i < chunk; ++i) {
      fsim.enq_req = enq_req[i]; fsim.deq_ready = deq_ready[i];
      fsim.step();
      cf = (cf * 1315423911ULL) ^ (uint64_t(fsim.deq_req) ^ (uint64_t(fsim.enq_ready) << 20) ^ (uint64_t(fsim.count) << 24));
    }
  }
  double tf = secs(t0, clk_t::now());

  if (cv != cf) {
    std::fprintf(stderr, "CHECKSUM MISMATCH\n");
    return 1;
  }
  double mv = (N / 1e6) / tv;
  double mf = (N / 1e6) / tf;
  std::printf("  Verilator:     %8.2f Mcyc/s (1.00x)\n", mv);
  std::printf("  neo-sim:       %8.2f Mcyc/s (%.2fx)\n", mf, mf / mv);
  return 0;
}
"#;
        run_bench("sync_fifo_dynamic", "Top", &sv, &fused, &ref_h, &rep, cpp);
    }

    // 5. Dual-clock independent 8-stage pipelines (single-thread AND 2-thread zero-barrier!)
    {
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
    s0.x = x; s1.x = s0.y; s2.x = s1.y; s3.x = s2.y;
    s4.x = s3.y; s5.x = s4.y; s6.x = s5.y; s7.x = s6.y;
    y = s7.y;
  }
}

@top
module DualClockPipes(clk_a: Clock, clk_b: Clock) {
  input in_a(Dynamic(clk_a)): Int(32);
  output out_a(Dynamic(clk_a)): Int(32);
  input in_b(Dynamic(clk_b)): Int(32);
  output out_b(Dynamic(clk_b)): Int(32);
} {
  mod pa = Pipe8(Dynamic(clk_a));
  mod pb = Pipe8(Dynamic(clk_b));
  assign pa.x = in_a;
  assign out_a = pa.y;
  assign pb.x = in_b;
  assign out_b = pb.y;
}
"#;
        let (sv, fused, ref_h, rep) = compile_source(src);
        let cpp = r#"
#include <chrono>
#include <cstdint>
#include <cstdio>
#include <thread>
#include <vector>
#include "VDualClockPipes.h"
#include "fused.sim.hpp"
#include "ref.sim.hpp"

using clk_t = std::chrono::steady_clock;
static double secs(clk_t::time_point a, clk_t::time_point b) {
  return std::chrono::duration<double>(b - a).count();
}

int main() {
  constexpr size_t N = 20'000'000; // N cycles on clk_a AND N cycles on clk_b!
  constexpr size_t B = 4096;
  std::vector<uint32_t> ina(B), inb(B), oa(B), ob(B);
  uint64_t s = 0x5566778899aabbccULL;
  for (size_t i = 0; i < B; ++i) {
    s ^= s << 13; s ^= s >> 7; s ^= s << 17; ina[i] = uint32_t(s);
    s ^= s << 13; s ^= s >> 7; s ^= s << 17; inb[i] = uint32_t(s);
  }

  VDualClockPipes vtop;
  uint64_t cva = 0, cvb = 0;
  auto t0 = clk_t::now();
  for (size_t done = 0; done < N; done += B) {
    size_t chunk = (N - done < B) ? (N - done) : B;
    for (size_t i = 0; i < chunk; ++i) {
      vtop.in_a = ina[i]; vtop.in_b = inb[i];
      vtop.clk_a = 0; vtop.clk_b = 0; vtop.eval();
      vtop.clk_a = 1; vtop.clk_b = 1; vtop.eval();
      cva += vtop.out_a;
      cvb += vtop.out_b;
    }
  }
  double tv = secs(t0, clk_t::now());

  // 1-thread vectorized domain batch
  FusedSim bsim1;
  uint64_t c1a = 0, c1b = 0;
  t0 = clk_t::now();
  for (size_t done = 0; done < N; done += B) {
    size_t chunk = (N - done < B) ? (N - done) : B;
    bsim1.step_batch_clk_a_domain_soa(ina.data(), oa.data(), chunk);
    bsim1.step_batch_clk_b_domain_soa(inb.data(), ob.data(), chunk);
    for (size_t i = 0; i < chunk; ++i) { c1a += oa[i]; c1b += ob[i]; }
  }
  double t1 = secs(t0, clk_t::now());

  // 2-thread zero-barrier parallel execution (clk_a || clk_b on separate cores!)
  FusedSim bsim2;
  uint64_t c2a = 0, c2b = 0;
  t0 = clk_t::now();
  std::thread ta([&]() {
    std::vector<uint32_t> lo_a(B);
    uint64_t acc = 0;
    for (size_t done = 0; done < N; done += B) {
      size_t chunk = (N - done < B) ? (N - done) : B;
      bsim2.step_batch_clk_a_domain_soa(ina.data(), lo_a.data(), chunk);
      for (size_t i = 0; i < chunk; ++i) acc += lo_a[i];
    }
    c2a = acc;
  });
  std::thread tb_thr([&]() {
    std::vector<uint32_t> lo_b(B);
    uint64_t acc = 0;
    for (size_t done = 0; done < N; done += B) {
      size_t chunk = (N - done < B) ? (N - done) : B;
      bsim2.step_batch_clk_b_domain_soa(inb.data(), lo_b.data(), chunk);
      for (size_t i = 0; i < chunk; ++i) acc += lo_b[i];
    }
    c2b = acc;
  });
  ta.join(); tb_thr.join();
  double t2 = secs(t0, clk_t::now());

  if (cva != c1a || cvb != c1b || cva != c2a || cvb != c2b) {
    std::fprintf(stderr, "CHECKSUM MISMATCH\n");
    return 1;
  }
  double mv = (N / 1e6) / tv;
  double m1 = (N / 1e6) / t1;
  double m2 = (N / 1e6) / t2;
  std::printf("  Verilator:              %8.2f Mcyc/s (1.00x)\n", mv);
  std::printf("  neo-sim batch (1-thr):  %8.2f Mcyc/s (%.2fx)\n", m1, m1 / mv);
  std::printf("  neo-sim batch (2-thr):  %8.2f Mcyc/s (%.2fx)\n", m2, m2 / mv);
  return 0;
}
"#;
        run_bench(
            "dual_clock_pipes_2x8",
            "DualClockPipes",
            &sv,
            &fused,
            &ref_h,
            &rep,
            cpp,
        );
    }

    // 6. Sparse & Dense Option(Int(32)) 16-stage valid-guarded pipeline
    {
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
  mod s0 = OptMixStage(0, t); mod s1 = OptMixStage(1, t + 1);
  mod s2 = OptMixStage(2, t + 2); mod s3 = OptMixStage(3, t + 3);
  mod s4 = OptMixStage(4, t + 4); mod s5 = OptMixStage(5, t + 5);
  mod s6 = OptMixStage(6, t + 6); mod s7 = OptMixStage(7, t + 7);
  mod s8 = OptMixStage(8, t + 8); mod s9 = OptMixStage(9, t + 9);
  mod s10 = OptMixStage(10, t + 10); mod s11 = OptMixStage(11, t + 11);
  mod s12 = OptMixStage(12, t + 12); mod s13 = OptMixStage(13, t + 13);
  mod s14 = OptMixStage(14, t + 14); mod s15 = OptMixStage(15, t + 15);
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
        let (sv, fused, ref_h, rep) = compile_source(src);
        let cpp = r#"
#include <chrono>
#include <cstdint>
#include <cstdio>
#include <vector>
#include "VOptPipe16.h"
#include "fused.sim.hpp"

using clk_t = std::chrono::steady_clock;
static double secs(clk_t::time_point a, clk_t::time_point b) {
  return std::chrono::duration<double>(b - a).count();
}

static int run_regime(const char* label, int mode) {
  constexpr size_t N = 20'000'000;
  constexpr size_t B = 4096;
  std::vector<uint64_t> reqs(B), out(B);
  uint64_t s = 0x7766554433221100ULL + uint64_t(mode);
  for (size_t i = 0; i < B; ++i) {
    s ^= s << 13; s ^= s >> 7; s ^= s << 17;
    uint64_t payload = s & 0xFFFFFFFFULL;
    uint64_t valid = 1;
    if (mode == 0) valid = ((i % 160) < 16) ? 1 : 0;      // 10% bursty
    else if (mode == 1) valid = ((s % 10) == 0) ? 1 : 0;  // 10% uniform random
    else valid = 1;                                        // 100% dense
    reqs[i] = (payload << 1) | valid;
  }

  VOptPipe16 vtop;
  uint64_t cv = 0;
  auto t0 = clk_t::now();
  for (size_t done = 0; done < N; done += B) {
    size_t chunk = (N - done < B) ? (N - done) : B;
    for (size_t i = 0; i < chunk; ++i) {
      vtop.req = reqs[i];
      vtop.t_clk = 0; vtop.eval();
      vtop.t_clk = 1; vtop.eval();
      cv += vtop.resp;
    }
  }
  double tv = secs(t0, clk_t::now());

  FusedSim bsim;
  uint64_t cb = 0;
  t0 = clk_t::now();
  for (size_t done = 0; done < N; done += B) {
    size_t chunk = (N - done < B) ? (N - done) : B;
    bsim.step_batch_soa(reqs.data(), out.data(), chunk);
    for (size_t i = 0; i < chunk; ++i) cb += out[i];
  }
  double tb = secs(t0, clk_t::now());

  if (cv != cb) {
    std::fprintf(stderr, "CHECKSUM MISMATCH (%s): v=%llu b=%llu\n",
                 label, (unsigned long long)cv, (unsigned long long)cb);
    return 1;
  }
  double mv = (N / 1e6) / tv;
  double mb = (N / 1e6) / tb;
  std::printf("  [%-11s] Verilator: %7.2f Mcyc/s | neo-sim batch: %8.2f Mcyc/s (%.2fx)\n",
              label, mv, mb, mb / mv);
  return 0;
}

int main() {
  if (run_regime("10% bursty", 0)) return 1;
  if (run_regime("10% random", 1)) return 1;
  if (run_regime("100% dense", 2)) return 1;
  return 0;
}
"#;
        run_bench("option_pipe_16stage", "OptPipe16", &sv, &fused, &ref_h, &rep, cpp);
    }

    // 7. Multi-tap split pipeline (Dynamic FSM + 12-stage pipe tapped at stage 4 & 12 -> k_min = 4)
    {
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
  mod s0 = Stage(0, t); mod s1 = Stage(1, t + 1); mod s2 = Stage(2, t + 2); mod s3 = Stage(3, t + 3);
  mod s4 = Stage(4, t + 4); mod s5 = Stage(5, t + 5); mod s6 = Stage(6, t + 6); mod s7 = Stage(7, t + 7);
  mod s8 = Stage(8, t + 8); mod s9 = Stage(9, t + 9); mod s10 = Stage(10, t + 10); mod s11 = Stage(11, t + 11);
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
        let (sv, fused, ref_h, rep) = compile_source(src);
        let cpp = r#"
#include <chrono>
#include <cstdint>
#include <cstdio>
#include <vector>
#include "VMultiTapClosedLoop.h"
#include "fused.sim.hpp"
#include "ref.sim.hpp"

using clk_t = std::chrono::steady_clock;
static double secs(clk_t::time_point a, clk_t::time_point b) {
  return std::chrono::duration<double>(b - a).count();
}

int main() {
  constexpr size_t N = 20'000'000;
  constexpr size_t B = 4096;
  std::vector<uint32_t> din(B), oacc(B), oearly(B), olate(B);
  uint64_t s = 0x3141592653589793ULL;
  for (size_t i = 0; i < B; ++i) {
    s ^= s << 13; s ^= s >> 7; s ^= s << 17; din[i] = uint32_t(s);
  }

  VMultiTapClosedLoop vtop;
  vtop.clk_rst = 0;
  uint64_t cv = 0;
  auto t0 = clk_t::now();
  for (size_t done = 0; done < N; done += B) {
    size_t chunk = (N - done < B) ? (N - done) : B;
    for (size_t i = 0; i < chunk; ++i) {
      vtop.din = din[i];
      vtop.clk = 0; vtop.eval();
      vtop.clk = 1; vtop.eval();
      cv += uint64_t(vtop.acc_out) ^ uint64_t(vtop.early_out) ^ uint64_t(vtop.late_out);
    }
  }
  double tv = secs(t0, clk_t::now());

  RefSim rsim;
  uint64_t cr = 0;
  t0 = clk_t::now();
  for (size_t done = 0; done < N; done += B) {
    size_t chunk = (N - done < B) ? (N - done) : B;
    for (size_t i = 0; i < chunk; ++i) {
      rsim.din = din[i]; rsim.step();
      cr += uint64_t(rsim.acc_out) ^ uint64_t(rsim.early_out) ^ uint64_t(rsim.late_out);
    }
  }
  double tr = secs(t0, clk_t::now());

  FusedSim bsim;
  uint64_t cb = 0;
  t0 = clk_t::now();
  for (size_t done = 0; done < N; done += B) {
    size_t chunk = (N - done < B) ? (N - done) : B;
    bsim.step_batch_soa(din.data(), oacc.data(), oearly.data(), olate.data(), chunk);
    for (size_t i = 0; i < chunk; ++i) {
      cb += uint64_t(oacc[i]) ^ uint64_t(oearly[i]) ^ uint64_t(olate[i]);
    }
  }
  double tb = secs(t0, clk_t::now());

  if (cv != cr || cv != cb) {
    std::fprintf(stderr, "CHECKSUM MISMATCH\n");
    return 1;
  }
  double mv = (N / 1e6) / tv;
  double mr = (N / 1e6) / tr;
  double mb = (N / 1e6) / tb;
  std::printf("  Verilator:           %8.2f Mcyc/s (1.00x)\n", mv);
  std::printf("  neo-sim ref:         %8.2f Mcyc/s (%.2fx)\n", mr, mr / mv);
  std::printf("  neo-sim superstep4:  %8.2f Mcyc/s (%.2fx)\n", mb, mb / mv);
  return 0;
}
"#;
        run_bench(
            "multitap_split_12stage",
            "MultiTapClosedLoop",
            &sv,
            &fused,
            &ref_h,
            &rep,
            cpp,
        );
    }

    // 8. Wide 256-bit (4x64-bit) 16-stage datapath pipeline (4096 bits of pipeline state!)
    {
        let src = r#"
module WideStage(k: UInt, t: Timing)
where k < 64 {
  input w0(t): Int(64);
  input w1(t): Int(64);
  input w2(t): Int(64);
  input w3(t): Int(64);
  output reg o0(t + 1): Int(64);
  output reg o1(t + 1): Int(64);
  output reg o2(t + 1): Int(64);
  output reg o3(t + 1): Int(64);
} {
  seq t.clock {
    logic c(t): Int(64) = (k * 0x9e3779b9 + 0x10001).toInt(64);
    logic t0(t): Int(64) = (w0 + w1 + c) ^ ((w0 << 7#6) | (w0 >> 57#6));
    logic t1(t): Int(64) = (w1 + w2) ^ ((t0 << 13#6) | (t0 >> 51#6));
    logic t2(t): Int(64) = (w2 + w3 + c) ^ ((t1 << 19#6) | (t1 >> 45#6));
    logic t3(t): Int(64) = (w3 + t0) ^ ((t2 << 29#6) | (t2 >> 35#6));
    o0 = t0; o1 = t1; o2 = t2; o3 = t3;
  }
}

@top
module WidePipe256(t: Timing) {
  input w0(t): Int(64);
  input w1(t): Int(64);
  input w2(t): Int(64);
  input w3(t): Int(64);
  output o0(t + 16): Int(64);
  output o1(t + 16): Int(64);
  output o2(t + 16): Int(64);
  output o3(t + 16): Int(64);
} {
  mod s0 = WideStage(0, t); mod s1 = WideStage(1, t + 1);
  mod s2 = WideStage(2, t + 2); mod s3 = WideStage(3, t + 3);
  mod s4 = WideStage(4, t + 4); mod s5 = WideStage(5, t + 5);
  mod s6 = WideStage(6, t + 6); mod s7 = WideStage(7, t + 7);
  mod s8 = WideStage(8, t + 8); mod s9 = WideStage(9, t + 9);
  mod s10 = WideStage(10, t + 10); mod s11 = WideStage(11, t + 11);
  mod s12 = WideStage(12, t + 12); mod s13 = WideStage(13, t + 13);
  mod s14 = WideStage(14, t + 14); mod s15 = WideStage(15, t + 15);
  assign {
    s0.w0 = w0; s0.w1 = w1; s0.w2 = w2; s0.w3 = w3;
    s1.w0 = s0.o0; s1.w1 = s0.o1; s1.w2 = s0.o2; s1.w3 = s0.o3;
    s2.w0 = s1.o0; s2.w1 = s1.o1; s2.w2 = s1.o2; s2.w3 = s1.o3;
    s3.w0 = s2.o0; s3.w1 = s2.o1; s3.w2 = s2.o2; s3.w3 = s2.o3;
    s4.w0 = s3.o0; s4.w1 = s3.o1; s4.w2 = s3.o2; s4.w3 = s3.o3;
    s5.w0 = s4.o0; s5.w1 = s4.o1; s5.w2 = s4.o2; s5.w3 = s4.o3;
    s6.w0 = s5.o0; s6.w1 = s5.o1; s6.w2 = s5.o2; s6.w3 = s5.o3;
    s7.w0 = s6.o0; s7.w1 = s6.o1; s7.w2 = s6.o2; s7.w3 = s6.o3;
    s8.w0 = s7.o0; s8.w1 = s7.o1; s8.w2 = s7.o2; s8.w3 = s7.o3;
    s9.w0 = s8.o0; s9.w1 = s8.o1; s9.w2 = s8.o2; s9.w3 = s8.o3;
    s10.w0 = s9.o0; s10.w1 = s9.o1; s10.w2 = s9.o2; s10.w3 = s9.o3;
    s11.w0 = s10.o0; s11.w1 = s10.o1; s11.w2 = s10.o2; s11.w3 = s10.o3;
    s12.w0 = s11.o0; s12.w1 = s11.o1; s12.w2 = s11.o2; s12.w3 = s11.o3;
    s13.w0 = s12.o0; s13.w1 = s12.o1; s13.w2 = s12.o2; s13.w3 = s12.o3;
    s14.w0 = s13.o0; s14.w1 = s13.o1; s14.w2 = s13.o2; s14.w3 = s13.o3;
    s15.w0 = s14.o0; s15.w1 = s14.o1; s15.w2 = s14.o2; s15.w3 = s14.o3;
    o0 = s15.o0; o1 = s15.o1; o2 = s15.o2; o3 = s15.o3;
  }
}
"#;
        let (sv, fused, ref_h, rep) = compile_source(src);
        let cpp = r#"
#include <chrono>
#include <cstdint>
#include <cstdio>
#include <vector>
#include "VWidePipe256.h"
#include "fused.sim.hpp"
#include "ref.sim.hpp"

using clk_t = std::chrono::steady_clock;
static double secs(clk_t::time_point a, clk_t::time_point b) {
  return std::chrono::duration<double>(b - a).count();
}

int main() {
  constexpr size_t N = 10'000'000;
  constexpr size_t B = 2048;
  std::vector<uint64_t> i0(B), i1(B), i2(B), i3(B), o0(B), o1(B), o2(B), o3(B);
  uint64_t s = 0x1020304050607080ULL;
  for (size_t i = 0; i < B; ++i) {
    s ^= s << 13; s ^= s >> 7; s ^= s << 17; i0[i] = s;
    s ^= s << 13; s ^= s >> 7; s ^= s << 17; i1[i] = s;
    s ^= s << 13; s ^= s >> 7; s ^= s << 17; i2[i] = s;
    s ^= s << 13; s ^= s >> 7; s ^= s << 17; i3[i] = s;
  }

  VWidePipe256 vtop;
  uint64_t cv = 0;
  auto t0 = clk_t::now();
  for (size_t done = 0; done < N; done += B) {
    size_t chunk = (N - done < B) ? (N - done) : B;
    for (size_t i = 0; i < chunk; ++i) {
      vtop.w0 = i0[i]; vtop.w1 = i1[i]; vtop.w2 = i2[i]; vtop.w3 = i3[i];
      vtop.t_clk = 0; vtop.eval();
      vtop.t_clk = 1; vtop.eval();
      cv += vtop.o0 ^ vtop.o1 ^ vtop.o2 ^ vtop.o3;
    }
  }
  double tv = secs(t0, clk_t::now());

  RefSim rsim;
  uint64_t cr = 0;
  t0 = clk_t::now();
  for (size_t done = 0; done < N; done += B) {
    size_t chunk = (N - done < B) ? (N - done) : B;
    for (size_t i = 0; i < chunk; ++i) {
      rsim.w0 = i0[i]; rsim.w1 = i1[i]; rsim.w2 = i2[i]; rsim.w3 = i3[i];
      rsim.step();
      cr += rsim.o0 ^ rsim.o1 ^ rsim.o2 ^ rsim.o3;
    }
  }
  double tr = secs(t0, clk_t::now());

  FusedSim bsim;
  uint64_t cb = 0;
  t0 = clk_t::now();
  for (size_t done = 0; done < N; done += B) {
    size_t chunk = (N - done < B) ? (N - done) : B;
    bsim.step_batch_soa(i0.data(), i1.data(), i2.data(), i3.data(),
                        o0.data(), o1.data(), o2.data(), o3.data(), chunk);
    for (size_t i = 0; i < chunk; ++i) cb += o0[i] ^ o1[i] ^ o2[i] ^ o3[i];
  }
  double tb = secs(t0, clk_t::now());

  if (cv != cr || cv != cb) {
    std::fprintf(stderr, "CHECKSUM MISMATCH\n");
    return 1;
  }
  double mv = (N / 1e6) / tv;
  double mr = (N / 1e6) / tr;
  double mb = (N / 1e6) / tb;
  std::printf("  Verilator:     %8.2f Mcyc/s (1.00x)\n", mv);
  std::printf("  neo-sim ref:   %8.2f Mcyc/s (%.2fx)\n", mr, mr / mv);
  std::printf("  neo-sim batch: %8.2f Mcyc/s (%.2fx)\n", mb, mb / mv);
  return 0;
}
"#;
        run_bench("wide_256bit_16stage", "WidePipe256", &sv, &fused, &ref_h, &rep, cpp);
    }
}
