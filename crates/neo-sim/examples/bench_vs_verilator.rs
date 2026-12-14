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
        "BENCH: {name} | clocks={} fused_islands={} max_depth={} elim_regs={} stateful={}",
        report.num_clocks,
        report.fused_islands,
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
}
