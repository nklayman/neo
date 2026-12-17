//! Rigorous head-to-head throughput, vectorization, and compile-time benchmark:
//! `neo-sim` vs Verilator 5.032.
//!
//! Methodology (ported from `experiments/sim/check.cpp`):
//! - Both Verilator 5.032 and `neo-sim` are compiled with the exact same compiler
//!   (`clang++ -O3 -std=c++20 -march=native -DNDEBUG`).
//! - 1 warmup round + 9 measured trials with rotating kernel execution order per size.
//! - Output buffers are poisoned with `~reference[i]` before every run; ONLY the
//!   simulation kernel executes inside the timer (no checksum accumulation inside the
//!   timed window); every output element is verified against Verilator after timing stops.
//! - Reports medians (Mcyc/s and ns/cycle) across batch sizes `1, 257, 16384, 1048576`.
//! - Prints Clang's `-Rpass=loop-vectorize` remarks for each `step_batch_*` kernel so
//!   vectorization claims are backed directly by compiler diagnostics.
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
    let (_cfg, prog) = ws
        .load_project(path, &provider, None)
        .expect("load_project");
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
    (sv, fused_hpp, ref_hpp, report)
}

fn run_bench(
    name: &str,
    sv: &str,
    fused_hpp: &str,
    ref_hpp: &str,
    report: &SimReport,
    vec_probe_cpp: &str,
    bench_cpp: &str,
) {
    let top_module = &report.top_name;
    let dir = std::env::temp_dir().join(format!("neo_bench_{name}_{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("mkdir");

    let sv_path = dir.join("dut.sv");
    let fused_path = dir.join("fused.sim.hpp");
    let ref_path = dir.join("ref.sim.hpp");
    let main_path = dir.join("bench.cpp");
    let vec_probe_path = dir.join("vec_probe.cpp");
    let v_obj = dir.join("vobj");

    fs::write(&sv_path, sv).unwrap();
    fs::write(&fused_path, fused_hpp).unwrap();
    fs::write(&ref_path, ref_hpp).unwrap();
    fs::write(&main_path, bench_cpp).unwrap();
    fs::write(&vec_probe_path, vec_probe_cpp).unwrap();

    // 1. Measure standalone neo-sim clang++ compile time AND collect `-Rpass=loop-vectorize` report.
    let t_neo = Instant::now();
    let neo_build = Command::new("clang++")
        .arg("-O3")
        .arg("-std=c++20")
        .arg("-march=native")
        .arg("-DNDEBUG")
        .arg("-Rpass=loop-vectorize")
        .arg("-c")
        .arg(&vec_probe_path)
        .arg("-o")
        .arg(dir.join("vec_probe.o"))
        .output()
        .expect("clang++");
    assert!(
        neo_build.status.success(),
        "neo-sim clang++ failed for {name}: {}",
        String::from_utf8_lossy(&neo_build.stderr)
    );
    let neo_compile_ms = t_neo.elapsed().as_secs_f64() * 1000.0;
    let vec_remarks: Vec<String> = String::from_utf8_lossy(&neo_build.stderr)
        .lines()
        .filter(|l| l.contains("vectorized loop"))
        .map(|l| l.trim().to_string())
        .collect();

    // 2. Build combined Verilator + neo-sim benchmark binary using clang++ -O3 -march=native.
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

    println!("================================================================================");
    println!(
        "BENCH: {name} | clocks={} fused={} inv_guard={} max_L={} elim_regs={} stateful={}",
        report.num_clocks,
        report.fused_islands,
        report.invalid_guarded_islands,
        report.max_fused_depth,
        report.eliminated_regs,
        report.stateful_regs
    );
    println!("  strategy: {:?}", report.batch_strategies);
    println!(
        "  compile:  Verilator={ver_compile_ms:.0} ms | neo-sim={neo_compile_ms:.0} ms ({:.1}x faster)",
        ver_compile_ms / neo_compile_ms.max(1.0)
    );
    if vec_remarks.is_empty() {
        println!("  clang vec: (none — scalar loop)");
    } else {
        for r in &vec_remarks {
            println!("  clang vec: {r}");
        }
    }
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

/// Shared C++20 timing harness macro header embedded in each benchmark TU:
/// 1 warmup + 9 measured trials, rotating kernel order, poisoned outputs, full verification
/// outside the timer, reporting median Mcyc/s (ns/cyc) and speedup vs Verilator.
const HARNESS_COMMON: &str = r#"
#include <algorithm>
#include <array>
#include <chrono>
#include <cstdint>
#include <cstdio>
#include <functional>
#include <vector>

using Clock = std::chrono::steady_clock;

template <size_t K>
struct BenchSuite {
  static constexpr size_t TRIALS = 9;
  std::array<const char*, K> names;
  // Each runner(n) executes kernel k on size n, writing into its output buffer(s).
  // `poison()` corrupts output buffers before each timed run; `verify(k, n)` checks every
  // element against the Verilator reference outside the timer.
  std::array<std::function<void(size_t)>, K> runners;
  std::function<void(size_t)> poison;
  std::function<bool(size_t, size_t)> verify;

  int run_sizes(std::initializer_list<size_t> sizes) {
    for (size_t n : sizes) {
      // Run kernel 0 (Verilator reference) once to populate reference arrays, then run
      // round 0 (warmup) + TRIALS measured rounds in rotating order.
      std::array<std::array<double, TRIALS>, K> ns_per_cyc{};
      for (size_t round = 0; round <= TRIALS; ++round) {
        for (size_t j = 0; j < K; ++j) {
          const size_t k = (round + j) % K;
          poison(n);
          const auto t0 = Clock::now();
          runners[k](n);
          const auto t1 = Clock::now();
          if (round > 0) {
            ns_per_cyc[k][round - 1] =
                std::chrono::duration<double, std::nano>(t1 - t0).count() / double(n);
          }
          if (!verify(k, n)) {
            std::fprintf(stderr, "MISMATCH in kernel %s at n=%zu (round %zu)\n",
                         names[k], n, round);
            return 1;
          }
        }
      }
      std::array<double, K> med_ns{};
      for (size_t k = 0; k < K; ++k) {
        auto s = ns_per_cyc[k];
        std::sort(s.begin(), s.end());
        med_ns[k] = s[TRIALS / 2];
      }
      const double v_ns = med_ns[0];
      std::printf("  n=%-7zu |", n);
      for (size_t k = 0; k < K; ++k) {
        const double mcyc = 1000.0 / med_ns[k];
        if (k == 0) {
          std::printf(" %s: %6.2f M/s (%5.2fns)", names[k], mcyc, med_ns[k]);
        } else {
          std::printf(" | %s: %6.2f M/s (%5.2fx)", names[k], mcyc, v_ns / med_ns[k]);
        }
      }
      std::printf("\n");
    }
    return 0;
  }
};
"#;

fn main() {
    // 1. deep.neo (8-stage split-and-rejoin multiply-add pipeline)
    {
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
        let (sv, fused, ref_h, rep) = compile_source(src);
        let probe = r#"#include "fused.sim.hpp"
void probe(FusedSim& s, const uint32_t* x, uint32_t* y, size_t n) { s.step_batch_soa(x, y, n); }
"#;
        let cpp = format!(
            r#"{HARNESS_COMMON}
#include "VPipe.h"
#include "fused.sim.hpp"
#include "ref.sim.hpp"

[[gnu::noinline]] static void run_v(const uint32_t* x, uint32_t* y, size_t n) {{
  VPipe v;
  for (size_t i = 0; i < n; ++i) {{
    v.x = x[i];
    v.t_clk = 0; v.eval();
    v.t_clk = 1; v.eval();
    y[i] = v.y;
  }}
}}
[[gnu::noinline]] static void run_ref(const uint32_t* x, uint32_t* y, size_t n) {{
  RefSim s;
  for (size_t i = 0; i < n; ++i) {{ s.x = x[i]; s.step(); y[i] = s.y; }}
}}
[[gnu::noinline]] static void run_fused(const uint32_t* x, uint32_t* y, size_t n) {{
  FusedSim s;
  for (size_t i = 0; i < n; ++i) {{ s.x = x[i]; s.step(); y[i] = s.y; }}
}}
[[gnu::noinline]] static void run_batch(const uint32_t* x, uint32_t* y, size_t n) {{
  FusedSim s;
  s.step_batch_soa(x, y, n);
}}

int main() {{
  constexpr size_t MAX_N = 1 << 20;
  std::vector<uint32_t> x(MAX_N), ref_y(MAX_N), out_y(MAX_N);
  uint64_t rng = 0x20261214deadbeefULL;
  for (size_t i = 0; i < MAX_N; ++i) {{
    rng ^= rng << 13; rng ^= rng >> 7; rng ^= rng << 17;
    x[i] = uint32_t(rng);
  }}
  run_v(x.data(), ref_y.data(), MAX_N);

  BenchSuite<4> suite{{
    {{"verilator", "ref", "fused", "batch"}},
    {{
      [&](size_t n) {{ run_v(x.data(), out_y.data(), n); }},
      [&](size_t n) {{ run_ref(x.data(), out_y.data(), n); }},
      [&](size_t n) {{ run_fused(x.data(), out_y.data(), n); }},
      [&](size_t n) {{ run_batch(x.data(), out_y.data(), n); }},
    }},
    [&](size_t n) {{ for (size_t i = 0; i < n; ++i) out_y[i] = ~ref_y[i]; }},
    [&](size_t, size_t n) {{
      for (size_t i = 0; i < n; ++i) if (out_y[i] != ref_y[i]) return false;
      return true;
    }},
  }};
  return suite.run_sizes({{1, 257, 16384, MAX_N}});
}}
"#
        );
        run_bench(
            "deep_rejoin_8stage",
            &sv,
            &fused,
            &ref_h,
            &rep,
            probe,
            &cpp,
        );
    }

    // 2. alu_pipeline (2-stage real Neo example)
    {
        let path = repo_root().join("examples/advanced/alu_pipeline/alu_pipeline.neo");
        let (sv, fused, ref_h, rep) = compile_file(&path);
        let probe = r#"#include "fused.sim.hpp"
void probe(FusedSim& s, const uint64_t* r, uint32_t* o, size_t n) { s.step_batch_soa(r, o, n); }
"#;
        let cpp = format!(
            r#"{HARNESS_COMMON}
#include "VTop.h"
#include "fused.sim.hpp"
#include "ref.sim.hpp"

[[gnu::noinline]] static void run_v(const uint64_t* r, uint32_t* o, size_t n) {{
  VTop v;
  for (size_t i = 0; i < n; ++i) {{
    v.req = r[i]; v.t_clk = 0; v.eval(); v.t_clk = 1; v.eval(); o[i] = v.resp;
  }}
}}
[[gnu::noinline]] static void run_ref(const uint64_t* r, uint32_t* o, size_t n) {{
  RefSim s;
  for (size_t i = 0; i < n; ++i) {{ s.req = r[i]; s.step(); o[i] = s.resp; }}
}}
[[gnu::noinline]] static void run_fused(const uint64_t* r, uint32_t* o, size_t n) {{
  FusedSim s;
  for (size_t i = 0; i < n; ++i) {{ s.req = r[i]; s.step(); o[i] = s.resp; }}
}}
[[gnu::noinline]] static void run_batch(const uint64_t* r, uint32_t* o, size_t n) {{
  FusedSim s;
  s.step_batch_soa(r, o, n);
}}

int main() {{
  constexpr size_t MAX_N = 1 << 20;
  std::vector<uint64_t> req(MAX_N);
  std::vector<uint32_t> ref_o(MAX_N), out_o(MAX_N);
  uint64_t rng = 0x123456789abcdef0ULL;
  for (size_t i = 0; i < MAX_N; ++i) {{
    rng ^= rng << 13; rng ^= rng >> 7; rng ^= rng << 17;
    req[i] = rng & ((1ULL << 39) - 1);
  }}
  run_v(req.data(), ref_o.data(), MAX_N);

  BenchSuite<4> suite{{
    {{"verilator", "ref", "fused", "batch"}},
    {{
      [&](size_t n) {{ run_v(req.data(), out_o.data(), n); }},
      [&](size_t n) {{ run_ref(req.data(), out_o.data(), n); }},
      [&](size_t n) {{ run_fused(req.data(), out_o.data(), n); }},
      [&](size_t n) {{ run_batch(req.data(), out_o.data(), n); }},
    }},
    [&](size_t n) {{ for (size_t i = 0; i < n; ++i) out_o[i] = ~ref_o[i]; }},
    [&](size_t, size_t n) {{
      for (size_t i = 0; i < n; ++i) if (out_o[i] != ref_o[i]) return false;
      return true;
    }},
  }};
  return suite.run_sizes({{1, 257, 16384, MAX_N}});
}}
"#
        );
        run_bench(
            "alu_pipeline_2stage",
            &sv,
            &fused,
            &ref_h,
            &rep,
            probe,
            &cpp,
        );
    }

    // 3. Deep 16-stage 64-bit mixing pipeline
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
  mod s0 = MixStage(0, t); mod s1 = MixStage(1, t + 1);
  mod s2 = MixStage(2, t + 2); mod s3 = MixStage(3, t + 3);
  mod s4 = MixStage(4, t + 4); mod s5 = MixStage(5, t + 5);
  mod s6 = MixStage(6, t + 6); mod s7 = MixStage(7, t + 7);
  mod s8 = MixStage(8, t + 8); mod s9 = MixStage(9, t + 9);
  mod s10 = MixStage(10, t + 10); mod s11 = MixStage(11, t + 11);
  mod s12 = MixStage(12, t + 12); mod s13 = MixStage(13, t + 13);
  mod s14 = MixStage(14, t + 14); mod s15 = MixStage(15, t + 15);
  assign {
    s0.x = a; s0.y = b;
    s1.x = s0.ox; s1.y = s0.oy; s2.x = s1.ox; s2.y = s1.oy;
    s3.x = s2.ox; s3.y = s2.oy; s4.x = s3.ox; s4.y = s3.oy;
    s5.x = s4.ox; s5.y = s4.oy; s6.x = s5.ox; s6.y = s5.oy;
    s7.x = s6.ox; s7.y = s6.oy; s8.x = s7.ox; s8.y = s7.oy;
    s9.x = s8.ox; s9.y = s8.oy; s10.x = s9.ox; s10.y = s9.oy;
    s11.x = s10.ox; s11.y = s10.oy; s12.x = s11.ox; s12.y = s11.oy;
    s13.x = s12.ox; s13.y = s12.oy; s14.x = s13.ox; s14.y = s13.oy;
    s15.x = s14.ox; s15.y = s14.oy;
    out_x = s15.ox; out_y = s15.oy;
  }
}
"#;
        let (sv, fused, ref_h, rep) = compile_source(src);
        let probe = r#"#include "fused.sim.hpp"
void probe(FusedSim& s, const uint32_t* a, const uint32_t* b, uint32_t* x, uint32_t* y, size_t n) {
  s.step_batch_soa(a, b, x, y, n);
}
"#;
        let cpp = format!(
            r#"{HARNESS_COMMON}
#include "VDeepPipe16.h"
#include "fused.sim.hpp"
#include "ref.sim.hpp"

[[gnu::noinline]] static void run_v(const uint32_t* a, const uint32_t* b, uint32_t* ox, uint32_t* oy, size_t n) {{
  VDeepPipe16 v;
  for (size_t i = 0; i < n; ++i) {{
    v.a = a[i]; v.b = b[i]; v.t_clk = 0; v.eval(); v.t_clk = 1; v.eval();
    ox[i] = v.out_x; oy[i] = v.out_y;
  }}
}}
[[gnu::noinline]] static void run_ref(const uint32_t* a, const uint32_t* b, uint32_t* ox, uint32_t* oy, size_t n) {{
  RefSim s;
  for (size_t i = 0; i < n; ++i) {{ s.a = a[i]; s.b = b[i]; s.step(); ox[i] = s.out_x; oy[i] = s.out_y; }}
}}
[[gnu::noinline]] static void run_fused(const uint32_t* a, const uint32_t* b, uint32_t* ox, uint32_t* oy, size_t n) {{
  FusedSim s;
  for (size_t i = 0; i < n; ++i) {{ s.a = a[i]; s.b = b[i]; s.step(); ox[i] = s.out_x; oy[i] = s.out_y; }}
}}
[[gnu::noinline]] static void run_batch(const uint32_t* a, const uint32_t* b, uint32_t* ox, uint32_t* oy, size_t n) {{
  FusedSim s;
  s.step_batch_soa(a, b, ox, oy, n);
}}

int main() {{
  constexpr size_t MAX_N = 1 << 20;
  std::vector<uint32_t> a(MAX_N), b(MAX_N), rx(MAX_N), ry(MAX_N), ox(MAX_N), oy(MAX_N);
  uint64_t rng = 0xdeadbeefcafebabeULL;
  for (size_t i = 0; i < MAX_N; ++i) {{
    rng ^= rng << 13; rng ^= rng >> 7; rng ^= rng << 17; a[i] = uint32_t(rng);
    rng ^= rng << 13; rng ^= rng >> 7; rng ^= rng << 17; b[i] = uint32_t(rng);
  }}
  run_v(a.data(), b.data(), rx.data(), ry.data(), MAX_N);

  BenchSuite<4> suite{{
    {{"verilator", "ref", "fused", "batch"}},
    {{
      [&](size_t n) {{ run_v(a.data(), b.data(), ox.data(), oy.data(), n); }},
      [&](size_t n) {{ run_ref(a.data(), b.data(), ox.data(), oy.data(), n); }},
      [&](size_t n) {{ run_fused(a.data(), b.data(), ox.data(), oy.data(), n); }},
      [&](size_t n) {{ run_batch(a.data(), b.data(), ox.data(), oy.data(), n); }},
    }},
    [&](size_t n) {{ for (size_t i = 0; i < n; ++i) {{ ox[i] = ~rx[i]; oy[i] = ~ry[i]; }} }},
    [&](size_t, size_t n) {{
      for (size_t i = 0; i < n; ++i) if (ox[i] != rx[i] || oy[i] != ry[i]) return false;
      return true;
    }},
  }};
  return suite.run_sizes({{1, 257, 16384, MAX_N}});
}}
"#
        );
        run_bench(
            "deep_pipe_16stage",
            &sv,
            &fused,
            &ref_h,
            &rep,
            probe,
            &cpp,
        );
    }

    // 4. Closed-loop hybrid: Dynamic FSM + 8-stage SingleCycle pipeline (8-lane super-step)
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
  mod s0 = Stage(0, t); mod s1 = Stage(1, t + 1); mod s2 = Stage(2, t + 2); mod s3 = Stage(3, t + 3);
  mod s4 = Stage(4, t + 4); mod s5 = Stage(5, t + 5); mod s6 = Stage(6, t + 6); mod s7 = Stage(7, t + 7);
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
  seq clk { acc = acc + pipe.y + din; }
}
"#;
        let (sv, fused, ref_h, rep) = compile_source(src);
        let probe = r#"#include "fused.sim.hpp"
void probe(FusedSim& s, const uint32_t* d, uint32_t* a, uint32_t* p, size_t n) {
  s.step_batch_soa(d, a, p, n);
}
"#;
        let cpp = format!(
            r#"{HARNESS_COMMON}
#include "VHybridClosedLoop.h"
#include "fused.sim.hpp"
#include "ref.sim.hpp"

[[gnu::noinline]] static void run_v(const uint32_t* d, uint32_t* a, uint32_t* p, size_t n) {{
  VHybridClosedLoop v; v.clk_rst = 0;
  for (size_t i = 0; i < n; ++i) {{
    v.din = d[i]; v.clk = 0; v.eval(); v.clk = 1; v.eval();
    a[i] = v.acc_out; p[i] = v.pipe_out;
  }}
}}
[[gnu::noinline]] static void run_ref(const uint32_t* d, uint32_t* a, uint32_t* p, size_t n) {{
  RefSim s;
  for (size_t i = 0; i < n; ++i) {{ s.din = d[i]; s.step(); a[i] = s.acc_out; p[i] = s.pipe_out; }}
}}
[[gnu::noinline]] static void run_fused(const uint32_t* d, uint32_t* a, uint32_t* p, size_t n) {{
  FusedSim s;
  for (size_t i = 0; i < n; ++i) {{ s.din = d[i]; s.step(); a[i] = s.acc_out; p[i] = s.pipe_out; }}
}}
[[gnu::noinline]] static void run_batch(const uint32_t* d, uint32_t* a, uint32_t* p, size_t n) {{
  FusedSim s;
  s.step_batch_soa(d, a, p, n);
}}

int main() {{
  constexpr size_t MAX_N = 1 << 20;
  std::vector<uint32_t> d(MAX_N), ra(MAX_N), rp(MAX_N), oa(MAX_N), op(MAX_N);
  uint64_t rng = 0xfeedface12345678ULL;
  for (size_t i = 0; i < MAX_N; ++i) {{
    rng ^= rng << 13; rng ^= rng >> 7; rng ^= rng << 17; d[i] = uint32_t(rng);
  }}
  run_v(d.data(), ra.data(), rp.data(), MAX_N);

  BenchSuite<4> suite{{
    {{"verilator", "ref", "fused", "batch"}},
    {{
      [&](size_t n) {{ run_v(d.data(), oa.data(), op.data(), n); }},
      [&](size_t n) {{ run_ref(d.data(), oa.data(), op.data(), n); }},
      [&](size_t n) {{ run_fused(d.data(), oa.data(), op.data(), n); }},
      [&](size_t n) {{ run_batch(d.data(), oa.data(), op.data(), n); }},
    }},
    [&](size_t n) {{ for (size_t i = 0; i < n; ++i) {{ oa[i] = ~ra[i]; op[i] = ~rp[i]; }} }},
    [&](size_t, size_t n) {{
      for (size_t i = 0; i < n; ++i) if (oa[i] != ra[i] || op[i] != rp[i]) return false;
      return true;
    }},
  }};
  return suite.run_sizes({{1, 257, 16384, MAX_N}});
}}
"#
        );
        run_bench(
            "hybrid_closed_loop_8stage",
            &sv,
            &fused,
            &ref_h,
            &rep,
            probe,
            &cpp,
        );
    }

    // 5. Pure Dynamic(clk) baseline: sync_fifo
    {
        let path = repo_root().join("examples/advanced/sync_fifo/sync_fifo.neo");
        let (sv, fused, ref_h, rep) = compile_file(&path);
        let probe = r#"#include "fused.sim.hpp"
void probe(FusedSim& s, const uint32_t* er, const uint8_t* dr, uint8_t* eq, uint32_t* dq, uint8_t* c, size_t n) {
  s.step_batch_soa(er, dr, eq, dq, c, n);
}
"#;
        let cpp = format!(
            r#"{HARNESS_COMMON}
#include "VTop.h"
#include "fused.sim.hpp"

[[gnu::noinline]] static void run_v(const uint32_t* er, const uint8_t* dr, uint32_t* out, size_t n) {{
  VTop v; v.clk_rst = 0;
  for (size_t i = 0; i < n; ++i) {{
    v.enq_req = er[i]; v.deq_ready = dr[i]; v.clk = 0; v.eval(); v.clk = 1; v.eval();
    out[i] = uint32_t(v.deq_req) | (uint32_t(v.enq_ready) << 20) | (uint32_t(v.count) << 24);
  }}
}}
[[gnu::noinline]] static void run_neo(const uint32_t* er, const uint8_t* dr, uint32_t* out, size_t n) {{
  FusedSim s;
  for (size_t i = 0; i < n; ++i) {{
    s.enq_req = er[i]; s.deq_ready = dr[i]; s.step();
    out[i] = uint32_t(s.deq_req) | (uint32_t(s.enq_ready) << 20) | (uint32_t(s.count) << 24);
  }}
}}

int main() {{
  constexpr size_t MAX_N = 1 << 20;
  std::vector<uint32_t> er(MAX_N), ref_o(MAX_N), out_o(MAX_N);
  std::vector<uint8_t> dr(MAX_N);
  uint64_t rng = 0xabcdef0123456789ULL;
  for (size_t i = 0; i < MAX_N; ++i) {{
    rng ^= rng << 13; rng ^= rng >> 7; rng ^= rng << 17;
    er[i] = uint32_t(rng & 0x1FFFFULL);
    dr[i] = uint8_t((rng >> 17) & 1ULL);
  }}
  run_v(er.data(), dr.data(), ref_o.data(), MAX_N);

  BenchSuite<2> suite{{
    {{"verilator", "neo-sim"}},
    {{
      [&](size_t n) {{ run_v(er.data(), dr.data(), out_o.data(), n); }},
      [&](size_t n) {{ run_neo(er.data(), dr.data(), out_o.data(), n); }},
    }},
    [&](size_t n) {{ for (size_t i = 0; i < n; ++i) out_o[i] = ~ref_o[i]; }},
    [&](size_t, size_t n) {{
      for (size_t i = 0; i < n; ++i) if (out_o[i] != ref_o[i]) return false;
      return true;
    }},
  }};
  return suite.run_sizes({{1, 257, 16384, MAX_N}});
}}
"#
        );
        run_bench(
            "sync_fifo_dynamic",
            &sv,
            &fused,
            &ref_h,
            &rep,
            probe,
            &cpp,
        );
    }

    // 6. Dual-clock independent 8-stage pipelines (1-thread AND 2-thread zero-barrier)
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
  mod s0 = Stage(0, t); mod s1 = Stage(1, t + 1); mod s2 = Stage(2, t + 2); mod s3 = Stage(3, t + 3);
  mod s4 = Stage(4, t + 4); mod s5 = Stage(5, t + 5); mod s6 = Stage(6, t + 6); mod s7 = Stage(7, t + 7);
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
        let probe = r#"#include "fused.sim.hpp"
void probe_a(FusedSim& s, const uint32_t* a, uint32_t* o, size_t n) { s.step_batch_clk_a_domain_soa(a, o, n); }
void probe_b(FusedSim& s, const uint32_t* b, uint32_t* o, size_t n) { s.step_batch_clk_b_domain_soa(b, o, n); }
"#;
        let cpp = format!(
            r#"{HARNESS_COMMON}
#include <thread>
#include "VDualClockPipes.h"
#include "fused.sim.hpp"

[[gnu::noinline]] static void run_v(const uint32_t* a, const uint32_t* b, uint32_t* oa, uint32_t* ob, size_t n) {{
  VDualClockPipes v;
  for (size_t i = 0; i < n; ++i) {{
    v.in_a = a[i]; v.in_b = b[i];
    v.clk_a = 0; v.clk_b = 0; v.eval();
    v.clk_a = 1; v.clk_b = 1; v.eval();
    oa[i] = v.out_a; ob[i] = v.out_b;
  }}
}}
[[gnu::noinline]] static void run_b1(const uint32_t* a, const uint32_t* b, uint32_t* oa, uint32_t* ob, size_t n) {{
  FusedSim s;
  s.step_batch_clk_a_domain_soa(a, oa, n);
  s.step_batch_clk_b_domain_soa(b, ob, n);
}}
[[gnu::noinline]] static void run_b2(const uint32_t* a, const uint32_t* b, uint32_t* oa, uint32_t* ob, size_t n) {{
  FusedSim s;
  std::thread ta([&]() {{ s.step_batch_clk_a_domain_soa(a, oa, n); }});
  s.step_batch_clk_b_domain_soa(b, ob, n);
  ta.join();
}}

int main() {{
  constexpr size_t MAX_N = 1 << 20;
  std::vector<uint32_t> ina(MAX_N), inb(MAX_N), ra(MAX_N), rb(MAX_N), oa(MAX_N), ob(MAX_N);
  uint64_t rng = 0x5566778899aabbccULL;
  for (size_t i = 0; i < MAX_N; ++i) {{
    rng ^= rng << 13; rng ^= rng >> 7; rng ^= rng << 17; ina[i] = uint32_t(rng);
    rng ^= rng << 13; rng ^= rng >> 7; rng ^= rng << 17; inb[i] = uint32_t(rng);
  }}
  run_v(ina.data(), inb.data(), ra.data(), rb.data(), MAX_N);

  BenchSuite<3> suite{{
    {{"verilator", "batch-1t", "batch-2t"}},
    {{
      [&](size_t n) {{ run_v(ina.data(), inb.data(), oa.data(), ob.data(), n); }},
      [&](size_t n) {{ run_b1(ina.data(), inb.data(), oa.data(), ob.data(), n); }},
      [&](size_t n) {{ run_b2(ina.data(), inb.data(), oa.data(), ob.data(), n); }},
    }},
    [&](size_t n) {{ for (size_t i = 0; i < n; ++i) {{ oa[i] = ~ra[i]; ob[i] = ~rb[i]; }} }},
    [&](size_t, size_t n) {{
      for (size_t i = 0; i < n; ++i) if (oa[i] != ra[i] || ob[i] != rb[i]) return false;
      return true;
    }},
  }};
  return suite.run_sizes({{257, 16384, MAX_N}});
}}
"#
        );
        run_bench(
            "dual_clock_pipes_2x8",
            &sv,
            &fused,
            &ref_h,
            &rep,
            probe,
            &cpp,
        );
    }

    // 7. Sparse & Dense Option(Int(32)) 16-stage valid-guarded pipeline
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
        let probe = r#"#include "fused.sim.hpp"
void probe(FusedSim& s, const uint64_t* r, uint64_t* o, size_t n) { s.step_batch_soa(r, o, n); }
"#;
        let cpp = format!(
            r#"{HARNESS_COMMON}
#include "VOptPipe16.h"
#include "fused.sim.hpp"

[[gnu::noinline]] static void run_v(const uint64_t* r, uint64_t* o, size_t n) {{
  VOptPipe16 v;
  for (size_t i = 0; i < n; ++i) {{
    v.req = r[i]; v.t_clk = 0; v.eval(); v.t_clk = 1; v.eval(); o[i] = v.resp;
  }}
}}
[[gnu::noinline]] static void run_batch(const uint64_t* r, uint64_t* o, size_t n) {{
  FusedSim s;
  s.step_batch_soa(r, o, n);
}}

static int run_regime(const char* label, int mode) {{
  constexpr size_t MAX_N = 1 << 20;
  std::vector<uint64_t> req(MAX_N), ref_o(MAX_N), out_o(MAX_N);
  uint64_t rng = 0x7766554433221100ULL + uint64_t(mode);
  for (size_t i = 0; i < MAX_N; ++i) {{
    rng ^= rng << 13; rng ^= rng >> 7; rng ^= rng << 17;
    uint64_t payload = rng & 0xFFFFFFFFULL;
    uint64_t valid = 1;
    if (mode == 0) valid = ((i % 160) < 16) ? 1 : 0;
    else if (mode == 1) valid = ((rng % 10) == 0) ? 1 : 0;
    req[i] = (payload << 1) | valid;
  }}
  run_v(req.data(), ref_o.data(), MAX_N);
  std::printf("  -- regime: %s --\n", label);
  BenchSuite<2> suite{{
    {{"verilator", "batch"}},
    {{
      [&](size_t n) {{ run_v(req.data(), out_o.data(), n); }},
      [&](size_t n) {{ run_batch(req.data(), out_o.data(), n); }},
    }},
    [&](size_t n) {{ for (size_t i = 0; i < n; ++i) out_o[i] = ~ref_o[i]; }},
    [&](size_t, size_t n) {{
      for (size_t i = 0; i < n; ++i) if (out_o[i] != ref_o[i]) return false;
      return true;
    }},
  }};
  return suite.run_sizes({{16384, MAX_N}});
}}

int main() {{
  if (run_regime("10% bursty", 0)) return 1;
  if (run_regime("10% random", 1)) return 1;
  if (run_regime("100% dense", 2)) return 1;
  return 0;
}}
"#
        );
        run_bench(
            "option_pipe_16stage",
            &sv,
            &fused,
            &ref_h,
            &rep,
            probe,
            &cpp,
        );
    }

    // 8. Multi-tap split 12-stage pipeline + Dynamic FSM (2 islands, 4-lane super-step)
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
  seq clk { acc = (acc + pipe.early) ^ (pipe.late + din); }
}
"#;
        let (sv, fused, ref_h, rep) = compile_source(src);
        let probe = r#"#include "fused.sim.hpp"
void probe(FusedSim& s, const uint32_t* d, uint32_t* a, uint32_t* e, uint32_t* l, size_t n) {
  s.step_batch_soa(d, a, e, l, n);
}
"#;
        let cpp = format!(
            r#"{HARNESS_COMMON}
#include "VMultiTapClosedLoop.h"
#include "fused.sim.hpp"
#include "ref.sim.hpp"

[[gnu::noinline]] static void run_v(const uint32_t* d, uint32_t* a, uint32_t* e, uint32_t* l, size_t n) {{
  VMultiTapClosedLoop v; v.clk_rst = 0;
  for (size_t i = 0; i < n; ++i) {{
    v.din = d[i]; v.clk = 0; v.eval(); v.clk = 1; v.eval();
    a[i] = v.acc_out; e[i] = v.early_out; l[i] = v.late_out;
  }}
}}
[[gnu::noinline]] static void run_ref(const uint32_t* d, uint32_t* a, uint32_t* e, uint32_t* l, size_t n) {{
  RefSim s;
  for (size_t i = 0; i < n; ++i) {{
    s.din = d[i]; s.step(); a[i] = s.acc_out; e[i] = s.early_out; l[i] = s.late_out;
  }}
}}
[[gnu::noinline]] static void run_batch(const uint32_t* d, uint32_t* a, uint32_t* e, uint32_t* l, size_t n) {{
  FusedSim s;
  s.step_batch_soa(d, a, e, l, n);
}}

int main() {{
  constexpr size_t MAX_N = 1 << 20;
  std::vector<uint32_t> d(MAX_N), ra(MAX_N), re(MAX_N), rl(MAX_N), oa(MAX_N), oe(MAX_N), ol(MAX_N);
  uint64_t rng = 0x3141592653589793ULL;
  for (size_t i = 0; i < MAX_N; ++i) {{
    rng ^= rng << 13; rng ^= rng >> 7; rng ^= rng << 17; d[i] = uint32_t(rng);
  }}
  run_v(d.data(), ra.data(), re.data(), rl.data(), MAX_N);

  BenchSuite<3> suite{{
    {{"verilator", "ref", "superstep4"}},
    {{
      [&](size_t n) {{ run_v(d.data(), oa.data(), oe.data(), ol.data(), n); }},
      [&](size_t n) {{ run_ref(d.data(), oa.data(), oe.data(), ol.data(), n); }},
      [&](size_t n) {{ run_batch(d.data(), oa.data(), oe.data(), ol.data(), n); }},
    }},
    [&](size_t n) {{ for (size_t i = 0; i < n; ++i) {{ oa[i] = ~ra[i]; oe[i] = ~re[i]; ol[i] = ~rl[i]; }} }},
    [&](size_t, size_t n) {{
      for (size_t i = 0; i < n; ++i)
        if (oa[i] != ra[i] || oe[i] != re[i] || ol[i] != rl[i]) return false;
      return true;
    }},
  }};
  return suite.run_sizes({{257, 16384, MAX_N}});
}}
"#
        );
        run_bench(
            "multitap_split_12stage",
            &sv,
            &fused,
            &ref_h,
            &rep,
            probe,
            &cpp,
        );
    }

    // 9. Wide 256-bit (4x64-bit) 16-stage datapath pipeline
    {
        let src = r#"
module WideStage(k: UInt, t: Timing)
where k < 64 {
  input w0(t): Int(64); input w1(t): Int(64); input w2(t): Int(64); input w3(t): Int(64);
  output reg o0(t + 1): Int(64); output reg o1(t + 1): Int(64);
  output reg o2(t + 1): Int(64); output reg o3(t + 1): Int(64);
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
  input w0(t): Int(64); input w1(t): Int(64); input w2(t): Int(64); input w3(t): Int(64);
  output o0(t + 16): Int(64); output o1(t + 16): Int(64);
  output o2(t + 16): Int(64); output o3(t + 16): Int(64);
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
        let probe = r#"#include "fused.sim.hpp"
void probe(FusedSim& s, const uint64_t* a, const uint64_t* b, const uint64_t* c, const uint64_t* d,
           uint64_t* e, uint64_t* f, uint64_t* g, uint64_t* h, size_t n) {
  s.step_batch_soa(a, b, c, d, e, f, g, h, n);
}
"#;
        let cpp = format!(
            r#"{HARNESS_COMMON}
#include "VWidePipe256.h"
#include "fused.sim.hpp"
#include "ref.sim.hpp"

[[gnu::noinline]] static void run_v(const uint64_t* i0, const uint64_t* i1, const uint64_t* i2, const uint64_t* i3,
                                    uint64_t* o0, uint64_t* o1, uint64_t* o2, uint64_t* o3, size_t n) {{
  VWidePipe256 v;
  for (size_t i = 0; i < n; ++i) {{
    v.w0 = i0[i]; v.w1 = i1[i]; v.w2 = i2[i]; v.w3 = i3[i];
    v.t_clk = 0; v.eval(); v.t_clk = 1; v.eval();
    o0[i] = v.o0; o1[i] = v.o1; o2[i] = v.o2; o3[i] = v.o3;
  }}
}}
[[gnu::noinline]] static void run_ref(const uint64_t* i0, const uint64_t* i1, const uint64_t* i2, const uint64_t* i3,
                                      uint64_t* o0, uint64_t* o1, uint64_t* o2, uint64_t* o3, size_t n) {{
  RefSim s;
  for (size_t i = 0; i < n; ++i) {{
    s.w0 = i0[i]; s.w1 = i1[i]; s.w2 = i2[i]; s.w3 = i3[i]; s.step();
    o0[i] = s.o0; o1[i] = s.o1; o2[i] = s.o2; o3[i] = s.o3;
  }}
}}
[[gnu::noinline]] static void run_batch(const uint64_t* i0, const uint64_t* i1, const uint64_t* i2, const uint64_t* i3,
                                        uint64_t* o0, uint64_t* o1, uint64_t* o2, uint64_t* o3, size_t n) {{
  FusedSim s;
  s.step_batch_soa(i0, i1, i2, i3, o0, o1, o2, o3, n);
}}

int main() {{
  constexpr size_t MAX_N = 1 << 20;
  std::vector<uint64_t> i0(MAX_N), i1(MAX_N), i2(MAX_N), i3(MAX_N);
  std::vector<uint64_t> r0(MAX_N), r1(MAX_N), r2(MAX_N), r3(MAX_N);
  std::vector<uint64_t> o0(MAX_N), o1(MAX_N), o2(MAX_N), o3(MAX_N);
  uint64_t rng = 0x1020304050607080ULL;
  for (size_t i = 0; i < MAX_N; ++i) {{
    rng ^= rng << 13; rng ^= rng >> 7; rng ^= rng << 17; i0[i] = rng;
    rng ^= rng << 13; rng ^= rng >> 7; rng ^= rng << 17; i1[i] = rng;
    rng ^= rng << 13; rng ^= rng >> 7; rng ^= rng << 17; i2[i] = rng;
    rng ^= rng << 13; rng ^= rng >> 7; rng ^= rng << 17; i3[i] = rng;
  }}
  run_v(i0.data(), i1.data(), i2.data(), i3.data(), r0.data(), r1.data(), r2.data(), r3.data(), MAX_N);

  BenchSuite<3> suite{{
    {{"verilator", "ref", "batch"}},
    {{
      [&](size_t n) {{ run_v(i0.data(), i1.data(), i2.data(), i3.data(), o0.data(), o1.data(), o2.data(), o3.data(), n); }},
      [&](size_t n) {{ run_ref(i0.data(), i1.data(), i2.data(), i3.data(), o0.data(), o1.data(), o2.data(), o3.data(), n); }},
      [&](size_t n) {{ run_batch(i0.data(), i1.data(), i2.data(), i3.data(), o0.data(), o1.data(), o2.data(), o3.data(), n); }},
    }},
    [&](size_t n) {{ for (size_t i = 0; i < n; ++i) {{ o0[i] = ~r0[i]; o1[i] = ~r1[i]; o2[i] = ~r2[i]; o3[i] = ~r3[i]; }} }},
    [&](size_t, size_t n) {{
      for (size_t i = 0; i < n; ++i)
        if (o0[i] != r0[i] || o1[i] != r1[i] || o2[i] != r2[i] || o3[i] != r3[i]) return false;
      return true;
    }},
  }};
  return suite.run_sizes({{257, 16384, MAX_N}});
}}
"#
        );
        run_bench(
            "wide_256bit_16stage",
            &sv,
            &fused,
            &ref_h,
            &rep,
            probe,
            &cpp,
        );
    }

    // 10. Stallable 8-stage pipeline: every stage holds under one shared enable.
    for (tag, density) in [
        ("dense", 0),
        ("random50", 1),
        ("random10", 2),
        ("bursty10", 3),
    ] {
        let src = r#"
@top
module StallPipe(clk: Clock) {
  input en(Dynamic(clk));
  input x(Dynamic(clk)): Int(32);
  output y(Dynamic(clk)): Int(32);
} {
  reg a(Dynamic(clk)): Int(32);
  reg b(Dynamic(clk)): Int(32);
  reg c(Dynamic(clk)): Int(32);
  reg d(Dynamic(clk)): Int(32);
  reg e(Dynamic(clk)): Int(32);
  reg f(Dynamic(clk)): Int(32);
  reg g(Dynamic(clk)): Int(32);
  reg h(Dynamic(clk)): Int(32);
  seq clk {
    if en {
      a = x * x + x;
      b = a * a - a;
      c = b * b + b;
      d = c * c - c;
      e = d * d + d;
      f = e * e - e;
      g = f * f + f;
      h = g * g - g;
    }
  }
  assign y = h;
}
"#;
        let (sv, fused, ref_h, rep) = compile_source(src);
        let probe = r#"#include "fused.sim.hpp"
void probe(FusedSim& s, const uint8_t* e, const uint32_t* x, uint32_t* y, size_t n) { s.step_batch_soa(e, x, y, n); }
"#;
        let cpp = format!(
            r#"{HARNESS_COMMON}
#include "VStallPipe.h"
#include "fused.sim.hpp"
#include "ref.sim.hpp"

[[gnu::noinline]] static void run_v(const uint8_t* e, const uint32_t* x, uint32_t* y, size_t n) {{
  VStallPipe v;
  for (size_t i = 0; i < n; ++i) {{
    v.en = e[i]; v.x = x[i];
    v.clk = 0; v.eval();
    v.clk = 1; v.eval();
    y[i] = v.y;
  }}
}}
[[gnu::noinline]] static void run_ref(const uint8_t* e, const uint32_t* x, uint32_t* y, size_t n) {{
  RefSim s;
  for (size_t i = 0; i < n; ++i) {{ s.en = e[i]; s.x = x[i]; s.step(); y[i] = s.y; }}
}}
[[gnu::noinline]] static void run_fused(const uint8_t* e, const uint32_t* x, uint32_t* y, size_t n) {{
  FusedSim s;
  for (size_t i = 0; i < n; ++i) {{ s.en = e[i]; s.x = x[i]; s.step(); y[i] = s.y; }}
}}
[[gnu::noinline]] static void run_batch(const uint8_t* e, const uint32_t* x, uint32_t* y, size_t n) {{
  FusedSim s;
  s.step_batch_soa(e, x, y, n);
}}

int main() {{
  constexpr size_t MAX_N = 1 << 20;
  std::vector<uint8_t> en(MAX_N);
  std::vector<uint32_t> x(MAX_N), ref_y(MAX_N), out_y(MAX_N);
  uint64_t rng = 0x20261215deadbeefULL;
  for (size_t i = 0; i < MAX_N; ++i) {{
    rng ^= rng << 13; rng ^= rng >> 7; rng ^= rng << 17;
    x[i] = uint32_t(rng);
    const uint32_t r = uint32_t(rng >> 40) % 100;
    en[i] = {density} == 0 ? 1 : {density} == 1 ? (r < 50) : {density} == 2 ? (r < 10) : ((i / 64) % 10 == 0);
  }}
  run_v(en.data(), x.data(), ref_y.data(), MAX_N);

  BenchSuite<4> suite{{
    {{"verilator", "ref", "fused", "batch"}},
    {{
      [&](size_t n) {{ run_v(en.data(), x.data(), out_y.data(), n); }},
      [&](size_t n) {{ run_ref(en.data(), x.data(), out_y.data(), n); }},
      [&](size_t n) {{ run_fused(en.data(), x.data(), out_y.data(), n); }},
      [&](size_t n) {{ run_batch(en.data(), x.data(), out_y.data(), n); }},
    }},
    [&](size_t n) {{ for (size_t i = 0; i < n; ++i) out_y[i] = ~ref_y[i]; }},
    [&](size_t, size_t n) {{
      for (size_t i = 0; i < n; ++i) if (out_y[i] != ref_y[i]) return false;
      return true;
    }},
  }};
  return suite.run_sizes({{1, 257, 16384, MAX_N}});
}}
"#
        );
        run_bench(
            &format!("gated_pipe_8stage_{tag}"),
            &sv,
            &fused,
            &ref_h,
            &rep,
            probe,
            &cpp,
        );
    }
}
