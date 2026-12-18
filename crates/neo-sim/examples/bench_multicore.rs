//! Comprehensive CPU multicore benchmark suite for `neo-sim`.
//!
//! Benchmarks all 4 multicore axes with median-of-5 rotating trials (1 warmup),
//! verifying bit-for-bit equivalence against single-threaded (`threads = 1`) execution:
//! 1. OpenLoopVectorized time-parallel batching (`DeepPipe16`, `WidePipe16`, `GatedPipe16`)
//! 2. Multi-clock independent domains (`step_batch_domains_soa`, 2-clock & 4-clock)
//! 3. Multi-instance `<Class>Swarm` (`processor` N=512, `BoomCached` N=16)
//! 4. RepCut intra-cycle partitioning (4-Core Coupled SoC vs Verilator, `BoomCached`, `BoomSoc`, `QuadBoomChip`)

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use neo_check::check_program;
use neo_diag::DiagnosticFormatter;
use neo_elab::elaborate;
use neo_ir::{IrDesign, verify_design};
use neo_sim::{PartitionReport, SimOptions, SimReport, emit_sim_with_report};
use neo_sv::{SvOptions, emit_sv};
use neo_workspace::{
    MemorySourceProvider, OverlaySourceProvider, PhysicalSourceProvider, Workspace,
};

static TMP_ID: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        let id = TMP_ID.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("neo_mt_bench_{tag}_{}_{id}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create bench dir");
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

fn find_cpp() -> &'static str {
    for c in ["clang++-22", "clang++", "g++"] {
        if let Ok(o) = Command::new(c).arg("--version").output()
            && o.status.success()
        {
            return c;
        }
    }
    panic!("No C++20 compiler found (probed clang++-22, clang++, g++)");
}

fn tool_exists(cmd: &str) -> bool {
    Command::new(cmd)
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
}

fn compile_source(source: &str) -> IrDesign {
    let provider = MemorySourceProvider::new().with_file("/proj/src/main.neo", source);
    let mut ws = Workspace::new();
    let prog = ws
        .load_program(
            Path::new("/proj/src/main.neo"),
            Path::new("/proj/src"),
            &provider,
        )
        .expect("load_program");
    elab_loaded(&ws, &prog)
}

fn compile_project(entry: &Path) -> IrDesign {
    let provider = PhysicalSourceProvider;
    let mut ws = Workspace::new();
    let (_cfg, prog) = ws
        .load_project(entry, &provider, None)
        .expect("load_project");
    elab_loaded(&ws, &prog)
}

fn compile_boom_overlay(boom_root: &Path, virtual_name: &str, source: &str) -> IrDesign {
    let mut provider = OverlaySourceProvider::new(PhysicalSourceProvider);
    let src_root = boom_root.join("src");
    let entry_path = src_root.join(virtual_name);
    provider.set_overlay(&entry_path, source);
    let mut ws = Workspace::new();
    let prog = ws
        .load_program(&entry_path, &src_root, &provider)
        .expect("load_program overlay");
    elab_loaded(&ws, &prog)
}

fn elab_loaded(ws: &Workspace, prog: &neo_workspace::LoadedProgram) -> IrDesign {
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
    let d = res.design.unwrap();
    verify_design(&d).expect("verify_design");
    d
}

fn emit_cpp(
    d: &IrDesign,
    class_name: &str,
    threads: usize,
    force_partition: bool,
) -> (String, SimReport) {
    emit_sim_with_report(
        d,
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

fn build_and_run_cpp(tag: &str, headers: &[(&str, &str)], main_cpp: &str, args: &[&str]) -> String {
    let dir = TempDir::new(tag);
    for &(name, body) in headers {
        fs::write(dir.path().join(name), body).expect("write hpp");
    }
    let main_p = dir.path().join("main.cpp");
    fs::write(&main_p, main_cpp).expect("write main.cpp");
    let exe = dir.path().join("bench_bin");
    let cxx = find_cpp();
    let build = Command::new(cxx)
        .args([
            "-std=c++20",
            "-O3",
            "-march=native",
            "-DNDEBUG",
            "-pthread",
            &format!("-I{}", dir.path().display()),
        ])
        .arg(&main_p)
        .arg("-o")
        .arg(&exe)
        .output()
        .expect("invoke compiler");
    if !build.status.success() {
        panic!(
            "Compile failed for {tag} ({cxx}):\n{}",
            String::from_utf8_lossy(&build.stderr)
        );
    }
    let run = Command::new(&exe).args(args).output().expect("run bench");
    let stdout = String::from_utf8_lossy(&run.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&run.stderr).into_owned();
    if !run.status.success() {
        panic!(
            "Benchmark {tag} failed (status {:?}):\n=== STDERR ===\n{stderr}\n=== STDOUT ===\n{stdout}",
            run.status.code()
        );
    }
    stdout
}

fn build_and_run_cpp_multi_tu(
    tag: &str,
    headers: &[(&str, &str)],
    units: &[(&str, &str)],
    args: &[&str],
) -> String {
    let dir = TempDir::new(tag);
    for &(name, body) in headers {
        fs::write(dir.path().join(name), body).expect("write hpp");
    }
    let cxx = find_cpp();
    let inc_flag = format!("-I{}", dir.path().display());
    let mut objs: Vec<PathBuf> = Vec::with_capacity(units.len());
    for (idx, &(name, body)) in units.iter().enumerate() {
        fs::write(dir.path().join(name), body).expect("write cpp unit");
        objs.push(dir.path().join(format!("unit_{idx}.o")));
    }

    std::thread::scope(|s| {
        let handles: Vec<_> = units
            .iter()
            .zip(objs.iter())
            .map(|(&(name, _), obj_path)| {
                let src_path = dir.path().join(name);
                let inc_ref = &inc_flag;
                s.spawn(move || {
                    let out = Command::new(cxx)
                        .args([
                            "-std=c++20",
                            "-O3",
                            "-march=native",
                            "-DNDEBUG",
                            "-pthread",
                            "-c",
                            inc_ref.as_str(),
                        ])
                        .arg(&src_path)
                        .arg("-o")
                        .arg(obj_path)
                        .output()
                        .expect("invoke compiler");
                    if !out.status.success() {
                        panic!(
                            "Compile failed for {tag}/{name} ({cxx}):\n{}",
                            String::from_utf8_lossy(&out.stderr)
                        );
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().expect("compiler thread panicked");
        }
    });

    let exe = dir.path().join("bench_bin");
    let mut link = Command::new(cxx);
    link.arg("-pthread");
    for obj in &objs {
        link.arg(obj);
    }
    link.arg("-o").arg(&exe);
    let linked = link.output().expect("invoke linker");
    if !linked.status.success() {
        panic!(
            "Link failed for {tag} ({cxx}):\n{}",
            String::from_utf8_lossy(&linked.stderr)
        );
    }
    let run = Command::new(&exe).args(args).output().expect("run bench");
    let stdout = String::from_utf8_lossy(&run.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&run.stderr).into_owned();
    if !run.status.success() {
        panic!(
            "Benchmark {tag} failed (status {:?}):\n=== STDERR ===\n{stderr}\n=== STDOUT ===\n{stdout}",
            run.status.code()
        );
    }
    stdout
}

fn print_host_info() {
    let cxx = find_cpp();
    let ver = Command::new(cxx)
        .arg("--version")
        .output()
        .map(|o| {
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .next()
                .unwrap_or("")
                .to_string()
        })
        .unwrap_or_default();
    let cpu = fs::read_to_string("/proc/cpuinfo")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("model name"))
                .map(|l| l.split(':').nth(1).unwrap_or("").trim().to_string())
        })
        .unwrap_or_else(|| "unknown CPU".to_string());
    let nproc = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    println!("=== Neo-Sim Multicore CPU Benchmark ===");
    println!("CPU      : {cpu} ({nproc} hardware threads)");
    println!("Compiler : {cxx} ({ver})");
    println!("Protocol : 1 warmup + 5 rotating trials (median), bit-exact checksum verified\n");
}

fn bench_open_loop_axis() {
    println!("--- Axis 1: OpenLoopVectorized Time-Parallel Batching (N = 1,048,576 cycles) ---");

    let deep16_src = r#"
module DeepStage(k: UInt, t: Timing) where k < 32 {
  input d(t): Int(32);
  output reg q(t + 1): Int(32);
} {
  seq t.clock {
    logic c1(t): Int(32) = ((k * 0x9e3779b9 + 0x7f4a7c15) % 0x100000000).toInt(32);
    logic c2(t): Int(32) = ((k * 0x85ebca6b + 0xc2b2ae35) % 0x100000000).toInt(32);
    logic x(t): Int(32) = (d + c1) ^ ((d << 5#5) | (d >> 27#5));
    logic y(t): Int(32) = (x * c2) + ((x << 11#5) ^ (x >> 13#5));
    q = y ^ (y >> 16#5);
  }
}
@top module DeepPipe16(t: Timing) {
  input d(t): Int(32);
  output q(t + 16): Int(32);
} {
  mod s0 = DeepStage(0, t); mod s1 = DeepStage(1, t+1);
  mod s2 = DeepStage(2, t+2); mod s3 = DeepStage(3, t+3);
  mod s4 = DeepStage(4, t+4); mod s5 = DeepStage(5, t+5);
  mod s6 = DeepStage(6, t+6); mod s7 = DeepStage(7, t+7);
  mod s8 = DeepStage(8, t+8); mod s9 = DeepStage(9, t+9);
  mod s10 = DeepStage(10, t+10); mod s11 = DeepStage(11, t+11);
  mod s12 = DeepStage(12, t+12); mod s13 = DeepStage(13, t+13);
  mod s14 = DeepStage(14, t+14); mod s15 = DeepStage(15, t+15);
  assign {
    s0.d = d; s1.d = s0.q; s2.d = s1.q; s3.d = s2.q;
    s4.d = s3.q; s5.d = s4.q; s6.d = s5.q; s7.d = s6.q;
    s8.d = s7.q; s9.d = s8.q; s10.d = s9.q; s11.d = s10.q;
    s12.d = s11.q; s13.d = s12.q; s14.d = s13.q; s15.d = s14.q;
    q = s15.q;
  }
}
"#;

    let wide16_src = r#"
module WideStage(k: UInt, t: Timing) where k < 32 {
  input d(t): Int(256);
  output reg q(t + 1): Int(256);
} {
  seq t.clock {
    logic c(t): Int(256) = (0x9e3779b9.toInt(256) ^ (k + 1).toInt(256));
    logic x(t): Int(256) = (d + c) ^ ((d << 7#8) | (d >> 249#8));
    q = x + ((x >> 13#8) ^ c);
  }
}
@top module WidePipe16(t: Timing) {
  input d(t): Int(256);
  output q(t + 16): Int(256);
} {
  mod s0 = WideStage(0, t); mod s1 = WideStage(1, t+1);
  mod s2 = WideStage(2, t+2); mod s3 = WideStage(3, t+3);
  mod s4 = WideStage(4, t+4); mod s5 = WideStage(5, t+5);
  mod s6 = WideStage(6, t+6); mod s7 = WideStage(7, t+7);
  mod s8 = WideStage(8, t+8); mod s9 = WideStage(9, t+9);
  mod s10 = WideStage(10, t+10); mod s11 = WideStage(11, t+11);
  mod s12 = WideStage(12, t+12); mod s13 = WideStage(13, t+13);
  mod s14 = WideStage(14, t+14); mod s15 = WideStage(15, t+15);
  assign {
    s0.d = d; s1.d = s0.q; s2.d = s1.q; s3.d = s2.q;
    s4.d = s3.q; s5.d = s4.q; s6.d = s5.q; s7.d = s6.q;
    s8.d = s7.q; s9.d = s8.q; s10.d = s9.q; s11.d = s10.q;
    s12.d = s11.q; s13.d = s12.q; s14.d = s13.q; s15.d = s14.q;
    q = s15.q;
  }
}
"#;

    let gated16_src = r#"
module GatedStage(k: UInt, t: Timing) where k < 32 {
  input d(t): Int(32);
  output reg q(t + 1): Int(32);
} {
  seq t.clock {
    logic c(t): Int(32) = ((k * 0x9e3779b9 + 0x11111111) % 0x100000000).toInt(32);
    logic x(t): Int(32) = (d + c) ^ ((d << 5#5) | (d >> 27#5));
    q = (x + (x << 3#5)) ^ c;
  }
}
module GatedCore(t: Timing) {
  input d(t): Int(32);
  output q(t + 16): Int(32);
} {
  mod s0 = GatedStage(0, t); mod s1 = GatedStage(1, t+1);
  mod s2 = GatedStage(2, t+2); mod s3 = GatedStage(3, t+3);
  mod s4 = GatedStage(4, t+4); mod s5 = GatedStage(5, t+5);
  mod s6 = GatedStage(6, t+6); mod s7 = GatedStage(7, t+7);
  mod s8 = GatedStage(8, t+8); mod s9 = GatedStage(9, t+9);
  mod s10 = GatedStage(10, t+10); mod s11 = GatedStage(11, t+11);
  mod s12 = GatedStage(12, t+12); mod s13 = GatedStage(13, t+13);
  mod s14 = GatedStage(14, t+14); mod s15 = GatedStage(15, t+15);
  assign {
    s0.d = d; s1.d = s0.q; s2.d = s1.q; s3.d = s2.q;
    s4.d = s3.q; s5.d = s4.q; s6.d = s5.q; s7.d = s6.q;
    s8.d = s7.q; s9.d = s8.q; s10.d = s9.q; s11.d = s10.q;
    s12.d = s11.q; s13.d = s12.q; s14.d = s13.q; s15.d = s14.q;
    q = s15.q;
  }
}
@top module GatedPipe16(clk: Clock) {
  input en(Dynamic(clk));
  input d(Dynamic(clk)): Int(32);
  output q(Dynamic(clk)): Int(32);
} {
  mod core = GatedCore(Dynamic(clk.gate(en)));
  assign { core.d = d; q = core.q; }
}
"#;

    let d_deep = compile_source(deep16_src);
    let d_wide = compile_source(wide16_src);
    let d_gate = compile_source(gated16_src);
    let (h_deep1, _) = emit_cpp(&d_deep, "DeepRef", 1, false);
    let (h_deep8, _) = emit_cpp(&d_deep, "DeepMt", 8, false);
    let (h_wide1, _) = emit_cpp(&d_wide, "WideRef", 1, false);
    let (h_wide8, _) = emit_cpp(&d_wide, "WideMt", 8, false);
    let (h_gate1, _) = emit_cpp(&d_gate, "GateRef", 1, false);
    let (h_gate8, _) = emit_cpp(&d_gate, "GateMt", 8, false);

    let cpp = r#"
#include <algorithm>
#include <chrono>
#include <cstdint>
#include <cstdio>
#include <vector>
#include "deep1.hpp"
#include "deep8.hpp"
#include "wide1.hpp"
#include "wide8.hpp"
#include "gate1.hpp"
#include "gate8.hpp"

static double median5(std::vector<double>& v) {
  std::sort(v.begin(), v.end());
  return v[v.size() / 2];
}

int main() {
  constexpr size_t N = 1u << 20;
  const unsigned thrs[] = {2u, 4u, 8u};

  // 1. DeepPipe16
  {
    std::vector<uint32_t> d(N), y_ref(N), y_mt(N);
    for (size_t i = 0; i < N; ++i) d[i] = static_cast<uint32_t>(i * 2654435761u + 7u);
    std::vector<double> t1;
    std::vector<std::vector<double>> tm(3);
    for (int r = 0; r < 6; ++r) {
      DeepRef sr;
      auto a0 = std::chrono::steady_clock::now();
      sr.step_batch_t_clk_soa(d.data(), y_ref.data(), N);
      double dt1 = std::chrono::duration<double>(std::chrono::steady_clock::now() - a0).count();
      if (r > 0) t1.push_back(dt1);

      for (size_t ti = 0; ti < 3; ++ti) {
        DeepMt sm;
        sm.set_threads(thrs[ti]);
        auto b0 = std::chrono::steady_clock::now();
        sm.step_batch_t_clk_soa(d.data(), y_mt.data(), N);
        double dtm = std::chrono::duration<double>(std::chrono::steady_clock::now() - b0).count();
        for (size_t i = 0; i < N; ++i) if (y_mt[i] != y_ref[i]) { std::fprintf(stderr, "DeepPipe16 mismatch\n"); return 1; }
        if (r > 0) tm[ti].push_back(dtm);
      }
    }
    double m1 = median5(t1);
    std::printf("  DeepPipe16  (32b, 16-stg): T=1 %7.1f MHz", (N / m1) / 1e6);
    for (size_t ti = 0; ti < 3; ++ti) {
      double m = median5(tm[ti]);
      std::printf(" | T=%u %7.1f MHz (%.2fx)", thrs[ti], (N / m) / 1e6, m1 / m);
    }
    std::printf("\n");
  }

  // 2. WidePipe16
  {
    using BV = neo_sim::BitVec<256>;
    std::vector<BV> d(N), y_ref(N), y_mt(N);
    for (size_t i = 0; i < N; ++i) {
      uint64_t x = i * 0x9e3779b97f4a7c15ULL + 13ULL;
      d[i] = BV::from_words({x, x ^ 0x55555555ULL, x + 9ULL, ~x});
    }
    std::vector<double> t1;
    std::vector<std::vector<double>> tm(3);
    for (int r = 0; r < 6; ++r) {
      WideRef sr;
      auto a0 = std::chrono::steady_clock::now();
      sr.step_batch_t_clk_soa(d.data(), y_ref.data(), N);
      double dt1 = std::chrono::duration<double>(std::chrono::steady_clock::now() - a0).count();
      if (r > 0) t1.push_back(dt1);

      for (size_t ti = 0; ti < 3; ++ti) {
        WideMt sm;
        sm.set_threads(thrs[ti]);
        auto b0 = std::chrono::steady_clock::now();
        sm.step_batch_t_clk_soa(d.data(), y_mt.data(), N);
        double dtm = std::chrono::duration<double>(std::chrono::steady_clock::now() - b0).count();
        for (size_t i = 0; i < N; ++i) if (y_mt[i] != y_ref[i]) { std::fprintf(stderr, "WidePipe16 mismatch\n"); return 1; }
        if (r > 0) tm[ti].push_back(dtm);
      }
    }
    double m1 = median5(t1);
    std::printf("  WidePipe16 (256b, 16-stg): T=1 %7.1f MHz", (N / m1) / 1e6);
    for (size_t ti = 0; ti < 3; ++ti) {
      double m = median5(tm[ti]);
      std::printf(" | T=%u %7.1f MHz (%.2fx)", thrs[ti], (N / m) / 1e6, m1 / m);
    }
    std::printf("\n");
  }

  // 3. GatedPipe16 (75% enabled)
  {
    std::vector<uint8_t> en(N);
    std::vector<uint32_t> d(N), y_ref(N), y_mt(N);
    for (size_t i = 0; i < N; ++i) {
      en[i] = ((i & 3) != 0);
      d[i] = static_cast<uint32_t>(i * 0x9e3779b9u + 3u);
    }
    std::vector<double> t1;
    std::vector<std::vector<double>> tm(3);
    for (int r = 0; r < 6; ++r) {
      GateRef sr;
      auto a0 = std::chrono::steady_clock::now();
      sr.step_batch_clk_soa(en.data(), d.data(), y_ref.data(), N);
      double dt1 = std::chrono::duration<double>(std::chrono::steady_clock::now() - a0).count();
      if (r > 0) t1.push_back(dt1);

      for (size_t ti = 0; ti < 3; ++ti) {
        GateMt sm;
        sm.set_threads(thrs[ti]);
        auto b0 = std::chrono::steady_clock::now();
        sm.step_batch_clk_soa(en.data(), d.data(), y_mt.data(), N);
        double dtm = std::chrono::duration<double>(std::chrono::steady_clock::now() - b0).count();
        for (size_t i = 0; i < N; ++i) if (y_mt[i] != y_ref[i]) { std::fprintf(stderr, "GatedPipe16 mismatch\n"); return 1; }
        if (r > 0) tm[ti].push_back(dtm);
      }
    }
    double m1 = median5(t1);
    std::printf("  GatedPipe16 (75%% active):  T=1 %7.1f MHz", (N / m1) / 1e6);
    for (size_t ti = 0; ti < 3; ++ti) {
      double m = median5(tm[ti]);
      std::printf(" | T=%u %7.1f MHz (%.2fx)", thrs[ti], (N / m) / 1e6, m1 / m);
    }
    std::printf("\n");
  }
  return 0;
}
"#;
    let out = build_and_run_cpp(
        "axis1_ol",
        &[
            ("deep1.hpp", &h_deep1),
            ("deep8.hpp", &h_deep8),
            ("wide1.hpp", &h_wide1),
            ("wide8.hpp", &h_wide8),
            ("gate1.hpp", &h_gate1),
            ("gate8.hpp", &h_gate8),
        ],
        cpp,
        &[],
    );
    println!("{out}");
}

fn bench_multi_clock_axis() {
    println!("--- Axis 2: Multi-Clock Independent Domains (step_batch_domains_soa) ---");
    let mc2_src = r#"
module McStage(k: UInt, t: Timing) where k < 16 {
  input d(t): Int(32);
  output reg q(t + 1): Int(32);
} {
  seq t.clock {
    logic c(t): Int(32) = ((k * 0x9e3779b9 + 17) % 0x100000000).toInt(32);
    q = ((d + c) ^ ((d << 5#5) | (d >> 27#5))) + (d * c);
  }
}
module McPipe8(base: UInt, t: Timing) where base < 8 {
  input d(t): Int(32);
  output q(t + 8): Int(32);
} {
  mod s0 = McStage(base + 0, t); mod s1 = McStage(base + 1, t+1);
  mod s2 = McStage(base + 2, t+2); mod s3 = McStage(base + 3, t+3);
  mod s4 = McStage(base + 4, t+4); mod s5 = McStage(base + 5, t+5);
  mod s6 = McStage(base + 6, t+6); mod s7 = McStage(base + 7, t+7);
  assign {
    s0.d = d; s1.d = s0.q; s2.d = s1.q; s3.d = s2.q;
    s4.d = s3.q; s5.d = s4.q; s6.d = s5.q; s7.d = s6.q;
    q = s7.q;
  }
}
@top module DualOpenBench(c0: Clock, c1: Clock) {
  input d0(Dynamic(c0)): Int(32); output y0(Dynamic(c0)): Int(32);
  input d1(Dynamic(c1)): Int(32); output y1(Dynamic(c1)): Int(32);
} {
  mod p0 = McPipe8(0, Dynamic(c0));
  mod p1 = McPipe8(4, Dynamic(c1));
  assign { p0.d = d0; y0 = p0.q; p1.d = d1; y1 = p1.q; }
}
"#;
    let mc4_src = r#"
module McStage(k: UInt, t: Timing) where k < 16 {
  input d(t): Int(32);
  output reg q(t + 1): Int(32);
} {
  seq t.clock {
    logic c(t): Int(32) = ((k * 0x9e3779b9 + 17) % 0x100000000).toInt(32);
    q = ((d + c) ^ ((d << 5#5) | (d >> 27#5))) + (d * c);
  }
}
module McPipe8(base: UInt, t: Timing) where base < 8 {
  input d(t): Int(32);
  output q(t + 8): Int(32);
} {
  mod s0 = McStage(base + 0, t); mod s1 = McStage(base + 1, t+1);
  mod s2 = McStage(base + 2, t+2); mod s3 = McStage(base + 3, t+3);
  mod s4 = McStage(base + 4, t+4); mod s5 = McStage(base + 5, t+5);
  mod s6 = McStage(base + 6, t+6); mod s7 = McStage(base + 7, t+7);
  assign {
    s0.d = d; s1.d = s0.q; s2.d = s1.q; s3.d = s2.q;
    s4.d = s3.q; s5.d = s4.q; s6.d = s5.q; s7.d = s6.q;
    q = s7.q;
  }
}
@top module QuadOpenBench(c0: Clock, c1: Clock, c2: Clock, c3: Clock) {
  input d0(Dynamic(c0)): Int(32); output y0(Dynamic(c0)): Int(32);
  input d1(Dynamic(c1)): Int(32); output y1(Dynamic(c1)): Int(32);
  input d2(Dynamic(c2)): Int(32); output y2(Dynamic(c2)): Int(32);
  input d3(Dynamic(c3)): Int(32); output y3(Dynamic(c3)): Int(32);
} {
  mod p0 = McPipe8(0, Dynamic(c0));
  mod p1 = McPipe8(2, Dynamic(c1));
  mod p2 = McPipe8(4, Dynamic(c2));
  mod p3 = McPipe8(6, Dynamic(c3));
  assign {
    p0.d = d0; y0 = p0.q; p1.d = d1; y1 = p1.q;
    p2.d = d2; y2 = p2.q; p3.d = d3; y3 = p3.q;
  }
}
"#;
    let std_mc_src = r#"
@top module DualStdBench(ca: Clock, cb: Clock) {
  input da(Dynamic(ca)): Int(64);
  output reg ya(Dynamic(ca)): Int(64) = 1#64;
  input db(Dynamic(cb)): Int(64);
  output reg yb(Dynamic(cb)): Int(64) = 2#64;
} {
  reg sa(Dynamic(ca)): Int(64) = 0x12345#64;
  reg sb(Dynamic(cb)): Int(64) = 0x6789a#64;
  seq ca {
    logic x(Dynamic(ca)): Int(64) = (ya ^ da) + sa;
    sa = (x * 0x1e3779b97f4a7c15.toBits(64).asInt()) ^ (x >> 17#6);
    ya = sa + (x << 13#6);
  }
  seq cb {
    logic y(Dynamic(cb)): Int(64) = (yb + db) ^ sb;
    sb = (y * 0x3f58476d1ce4e5b9.toBits(64).asInt()) ^ (y >> 19#6);
    yb = sb ^ (y << 11#6);
  }
}
"#;

    let d2 = compile_source(mc2_src);
    let d4 = compile_source(mc4_src);
    let ds = compile_source(std_mc_src);
    let (h2, rep2) = emit_cpp(&d2, "Mc2", 2, false);
    let (h4, rep4) = emit_cpp(&d4, "Mc4", 4, false);
    let (hs, reps) = emit_cpp(&ds, "McStd2", 2, false);
    assert!(rep2.independent_clock_domains);
    assert!(rep4.independent_clock_domains);
    assert!(reps.independent_clock_domains);

    let cpp = r#"
#include <algorithm>
#include <chrono>
#include <cstdint>
#include <cstdio>
#include <vector>
#include "mc2.hpp"
#include "mc4.hpp"
#include "mcs.hpp"

static double median5(std::vector<double>& v) {
  std::sort(v.begin(), v.end());
  return v[v.size() / 2];
}

int main() {
  const size_t ns[] = {4096u, 65536u, 1048576u};

  // 2-clock OpenLoop
  for (size_t n : ns) {
    std::vector<uint32_t> d0(n, 3u), d1(n, 5u), r0(n), r1(n), m0(n), m1(n);
    for (size_t i = 0; i < n; ++i) { d0[i] = i * 7 + 1; d1[i] = i * 11 + 3; }
    std::vector<double> t1, t2;
    for (int r = 0; r < 6; ++r) {
      Mc2 s1, s2;
      s1.set_threads(1u); s2.set_threads(2u);
      auto a0 = std::chrono::steady_clock::now();
      s1.step_batch_domains_soa(d0.data(), r0.data(), n, d1.data(), r1.data(), n);
      double dt1 = std::chrono::duration<double>(std::chrono::steady_clock::now() - a0).count();
      auto b0 = std::chrono::steady_clock::now();
      s2.step_batch_domains_soa(d0.data(), m0.data(), n, d1.data(), m1.data(), n);
      double dt2 = std::chrono::duration<double>(std::chrono::steady_clock::now() - b0).count();
      for (size_t i = 0; i < n; ++i) if (r0[i] != m0[i] || r1[i] != m1[i]) return 1;
      if (r > 0) { t1.push_back(dt1); t2.push_back(dt2); }
    }
    double m_1 = median5(t1), m_2 = median5(t2);
    std::printf("  2-clk OpenLoop n=%7zu: T=1 %7.1f Mdom-cyc/s | T=2 %7.1f Mdom-cyc/s (%.2fx)\n",
                n, (2.0 * n / m_1) / 1e6, (2.0 * n / m_2) / 1e6, m_1 / m_2);
  }

  // 4-clock OpenLoop
  for (size_t n : ns) {
    std::vector<uint32_t> d0(n, 3u), d1(n, 5u), d2(n, 7u), d3(n, 9u);
    std::vector<uint32_t> r0(n), r1(n), r2(n), r3(n), m0(n), m1(n), m2(n), m3(n);
    std::vector<double> t1, t4;
    for (int r = 0; r < 6; ++r) {
      Mc4 s1, s4;
      s1.set_threads(1u); s4.set_threads(4u);
      auto a0 = std::chrono::steady_clock::now();
      s1.step_batch_domains_soa(d0.data(), r0.data(), n, d1.data(), r1.data(), n, d2.data(), r2.data(), n, d3.data(), r3.data(), n);
      double dt1 = std::chrono::duration<double>(std::chrono::steady_clock::now() - a0).count();
      auto b0 = std::chrono::steady_clock::now();
      s4.step_batch_domains_soa(d0.data(), m0.data(), n, d1.data(), m1.data(), n, d2.data(), m2.data(), n, d3.data(), m3.data(), n);
      double dt4 = std::chrono::duration<double>(std::chrono::steady_clock::now() - b0).count();
      for (size_t i = 0; i < n; ++i) if (r0[i] != m0[i] || r3[i] != m3[i]) return 1;
      if (r > 0) { t1.push_back(dt1); t4.push_back(dt4); }
    }
    double m_1 = median5(t1), m_4 = median5(t4);
    std::printf("  4-clk OpenLoop n=%7zu: T=1 %7.1f Mdom-cyc/s | T=4 %7.1f Mdom-cyc/s (%.2fx)\n",
                n, (4.0 * n / m_1) / 1e6, (4.0 * n / m_4) / 1e6, m_1 / m_4);
  }

  // 2-clock StandardLoop
  for (size_t n : ns) {
    std::vector<uint64_t> da(n, 17ULL), db(n, 31ULL), ra(n), rb(n), ma(n), mb(n);
    std::vector<double> t1, t2;
    for (int r = 0; r < 6; ++r) {
      McStd2 s1, s2;
      s1.set_threads(1u); s2.set_threads(2u);
      auto a0 = std::chrono::steady_clock::now();
      s1.step_batch_domains_soa(da.data(), ra.data(), n, db.data(), rb.data(), n);
      double dt1 = std::chrono::duration<double>(std::chrono::steady_clock::now() - a0).count();
      auto b0 = std::chrono::steady_clock::now();
      s2.step_batch_domains_soa(da.data(), ma.data(), n, db.data(), mb.data(), n);
      double dt2 = std::chrono::duration<double>(std::chrono::steady_clock::now() - b0).count();
      for (size_t i = 0; i < n; ++i) if (ra[i] != ma[i] || rb[i] != mb[i]) return 1;
      if (r > 0) { t1.push_back(dt1); t2.push_back(dt2); }
    }
    double m_1 = median5(t1), m_2 = median5(t2);
    std::printf("  2-clk StdLoop  n=%7zu: T=1 %7.1f Mdom-cyc/s | T=2 %7.1f Mdom-cyc/s (%.2fx)\n",
                n, (2.0 * n / m_1) / 1e6, (2.0 * n / m_2) / 1e6, m_1 / m_2);
  }
  return 0;
}
"#;
    let out = build_and_run_cpp(
        "axis2_mc",
        &[("mc2.hpp", &h2), ("mc4.hpp", &h4), ("mcs.hpp", &hs)],
        cpp,
        &[],
    );
    println!("{out}");
}

fn build_cache_branch_short(out_dir: &Path) -> Option<PathBuf> {
    let boom_root = repo_root().parent().unwrap().join("boom-neo");
    let asm = boom_root.join("bench/cache_branch.S");
    let ld = boom_root.join("bench/link.ld");
    if !asm.is_file() || !ld.is_file() {
        return None;
    }
    if !(tool_exists("clang-22") && tool_exists("ld.lld-22") && tool_exists("llvm-objcopy-22")) {
        return None;
    }
    let obj = out_dir.join("cb.o");
    let elf = out_dir.join("cb.elf");
    let bin = out_dir.join("cb.bin");
    let st1 = Command::new("clang-22")
        .args([
            "--target=riscv64-unknown-elf",
            "-march=rv64imac",
            "-mabi=lp64",
            "-x",
            "assembler-with-cpp",
            "-DOUTER=200",
            "-DFINAL_CHECKSUM=0xf6d",
            "-c",
        ])
        .arg(&asm)
        .arg("-o")
        .arg(&obj)
        .status()
        .ok()?;
    if !st1.success() {
        return None;
    }
    let st2 = Command::new("ld.lld-22")
        .arg("-T")
        .arg(&ld)
        .arg(&obj)
        .arg("-o")
        .arg(&elf)
        .status()
        .ok()?;
    if !st2.success() {
        return None;
    }
    let st3 = Command::new("llvm-objcopy-22")
        .args(["-O", "binary"])
        .arg(&elf)
        .arg(&bin)
        .status()
        .ok()?;
    st3.success().then_some(bin)
}

fn bench_swarm_axis() {
    println!("--- Axis 3: Multi-Instance <Class>Swarm ---");
    let proc_path = repo_root().join("examples/advanced/processor/src/main.neo");
    let d_proc = compile_project(&proc_path);
    let (h_proc, _) = emit_cpp(&d_proc, "Proc", 8, false);

    let cpp_proc = r#"
#include <algorithm>
#include <chrono>
#include <cstdint>
#include <cstdio>
#include <vector>
#include "proc.hpp"

static double median5(std::vector<double>& v) {
  std::sort(v.begin(), v.end());
  return v[v.size() / 2];
}

int main() {
  constexpr size_t N = 512;
  constexpr uint64_t CYC = 2000;
  const unsigned thrs[] = {1u, 2u, 4u, 8u};
  uint64_t ref_sum = 0;
  std::vector<double> med_s(4);

  for (size_t ti = 0; ti < 4; ++ti) {
    std::vector<double> ts;
    for (int r = 0; r < 6; ++r) {
      ProcSwarm sw(N, thrs[ti]);
      sw.for_each_parallel([](size_t i, Proc& s) noexcept {
        s.neo_capture_assertions = true;
        s.fetch_valid = 1;
        s.insn = static_cast<uint32_t>((0u << 29) | ((1 + (i % 7)) << 24) | ((i & 7) << 19) | (i & 15));
      });
      sw.reset_all(4);
      auto t0 = std::chrono::steady_clock::now();
      sw.step_all(CYC);
      double dt = std::chrono::duration<double>(std::chrono::steady_clock::now() - t0).count();
      uint64_t chk = 0;
      for (size_t i = 0; i < N; ++i) {
        chk = (chk * 1315423911ULL) ^ (uint64_t(sw.instance(i).pc) << 16) ^ sw.instance(i).commit_data;
      }
      if (ti == 0 && r == 0) ref_sum = chk;
      else if (chk != ref_sum) { std::fprintf(stderr, "ProcSwarm checksum mismatch\n"); return 1; }
      if (r > 0) ts.push_back(dt);
    }
    med_s[ti] = median5(ts);
  }
  const double tot = double(N) * double(CYC);
  std::printf("  ProcSwarm (N=512, 2000 cyc):");
  for (size_t ti = 0; ti < 4; ++ti) {
    std::printf("%s T=%u %6.2f Minst-cyc/s (%.2fx)",
                ti == 0 ? "" : " |", thrs[ti], (tot / med_s[ti]) / 1e6, med_s[0] / med_s[ti]);
  }
  std::printf("\n");
  return 0;
}
"#;
    let out = build_and_run_cpp("axis3_proc", &[("proc.hpp", &h_proc)], cpp_proc, &[]);
    print!("{out}");

    let boom_root = repo_root().parent().unwrap().join("boom-neo");
    let cached_entry = boom_root.join("src/cached.neo");
    let bin_dir = TempDir::new("boom_swarm_bin");
    if let (true, Some(bin_path)) = (cached_entry.is_file(), build_cache_branch_short(bin_dir.path())) {
        let d_bc = compile_project(&cached_entry);
        let (h_bc, _) = emit_cpp(&d_bc, "BoomCached", 8, false);
        let cpp_bc = r#"
#include <algorithm>
#include <array>
#include <chrono>
#include <cstdint>
#include <cstdio>
#include <cstring>
#include <fstream>
#include <vector>
#include "boom_cached.hpp"

inline uint64_t word(neo_sim::u128_t packed, unsigned index) {
  return uint64_t(packed >> (64 * index));
}
template<unsigned Width>
inline uint64_t word(const neo_sim::BitVec<Width>& packed, unsigned index) {
  return packed.w[index];
}
template<unsigned Width>
inline void put(neo_sim::BitVec<Width>& packed, unsigned index, uint64_t value) {
  packed.w[index] = value;
}
struct Flight {
  bool valid = false;
  bool write = false;
  uint64_t addr = 0;
  uint64_t due = 0;
  std::array<uint64_t, 8> data{};
};
struct InstCtx {
  std::vector<uint8_t> ram;
  std::array<std::array<Flight, 2>, 2> inflight{};
  uint64_t retired = 0;
  uint64_t last_a1 = 0;
  uint64_t final_cycle = 0;
  bool finished = false;
  bool ok = true;
};

int main(int argc, char** argv) {
  const size_t N = 16;
  const unsigned latency = 16;
  std::vector<uint8_t> img(0x20000, 0);
  {
    std::ifstream pf(argv[1], std::ios::binary);
    pf.read(reinterpret_cast<char*>(img.data()), img.size());
  }
  const unsigned thrs[] = {1u, 2u, 4u, 8u};
  std::vector<double> med_s(4);
  uint64_t ref_cyc = 0, ref_ret = 0;

  for (size_t ti = 0; ti < 4; ++ti) {
    std::vector<double> ts;
    for (int r = 0; r < 6; ++r) {
      BoomCachedSwarm sw(N, thrs[ti]);
      std::vector<InstCtx> ctxs(N);
      for (auto& c : ctxs) c.ram = img;
      sw.for_each_parallel([](size_t, BoomCached& core) noexcept {
        core.trap_halt = 1; core.irq_software = 0; core.irq_timer = 0; core.irq_external = 0;
        core.instruction_ready = 3; core.instruction_refill_valid = 0; core.instruction_refill_fault = 0;
        core.data_ready = 3; core.data_refill_valid = 0; core.data_refill_fault = 0;
        for (unsigned i = 0; i < 16; ++i) {
          put(core.instruction_refill_data, i, 0);
          put(core.data_refill_data, i, 0);
        }
      });
      sw.reset_all(1);

      auto t0 = std::chrono::steady_clock::now();
      sw.run_all([&](size_t idx, BoomCached&) noexcept {
        InstCtx* c = &ctxs[idx];
        struct Io {
          InstCtx* ctx;
          unsigned lat;
          uint64_t cyc = 0;
          bool operator()(const BoomCached::Outputs& out, BoomCached::Inputs& in) noexcept {
            ++cyc;
            for (unsigned bus = 0; bus < 2; ++bus) {
              auto& ready = bus ? in.data_ready : in.instruction_ready;
              auto& rvalid = bus ? in.data_refill_valid : in.instruction_refill_valid;
              auto& rdata = bus ? in.data_refill_data : in.instruction_refill_data;
              ready = 0; rvalid = 0;
              for (unsigned id = 0; id < 2; ++id) {
                Flight& f = ctx->inflight[bus][id];
                if (!f.valid) { ready |= 1u << id; continue; }
                if (cyc >= f.due) {
                  rvalid |= 1u << id;
                  if (!f.write) {
                    const uint8_t* line = &ctx->ram[f.addr];
                    for (unsigned w = 0; w < 8; ++w) {
                      uint64_t v = 0; std::memcpy(&v, line + w * 8, 8); put(rdata, id * 8 + w, v);
                    }
                  }
                }
              }
            }
            if (out.trap) { ctx->ok = false; return false; }
            for (unsigned bus = 0; bus < 2; ++bus) {
              const unsigned ready = bus ? in.data_ready : in.instruction_ready;
              const unsigned rvalid = bus ? in.data_refill_valid : in.instruction_refill_valid;
              const unsigned rready = bus ? out.data_refill_ready : out.instruction_refill_ready;
              const unsigned valid = bus ? out.data_valid : out.instruction_valid;
              const unsigned writing = bus ? out.data_write : out.instruction_write;
              const auto& addrs = bus ? out.data_addr : out.instruction_addr;
              const auto& data = bus ? out.data_data : out.instruction_data;
              for (unsigned id = 0; id < 2; ++id) {
                const unsigned mask = 1u << id;
                Flight& f = ctx->inflight[bus][id];
                if (rvalid & rready & mask) {
                  if (f.write) {
                    uint8_t* line = &ctx->ram[f.addr];
                    for (unsigned w = 0; w < 8; ++w) std::memcpy(line + w * 8, &f.data[w], 8);
                  }
                  f.valid = false;
                }
                if (valid & ready & mask) {
                  uint64_t addr = word(addrs, id);
                  if (addr >= 0x80000000ull) addr -= 0x80000000ull;
                  f.addr = addr; f.write = bool(writing & mask); f.valid = true; f.due = cyc + lat;
                  if (f.write) {
                    for (unsigned w = 0; w < 8; ++w) f.data[w] = word(data, id * 8 + w);
                  }
                }
              }
            }
            if (out.commit) {
              ++ctx->retired;
              if (out.commit_rd == 11) ctx->last_a1 = out.commit_data;
              if (out.commit_insn == 0x00b53023u) {
                ctx->final_cycle = cyc;
                ctx->finished = true;
                return false;
              }
            }
            return true;
          }
        };
        return Io{c, latency};
      }, 20000000);
      double dt = std::chrono::duration<double>(std::chrono::steady_clock::now() - t0).count();
      for (size_t i = 0; i < N; ++i) {
        if (!ctxs[i].ok || !ctxs[i].finished || ctxs[i].last_a1 != 1) {
          std::fprintf(stderr, "BoomCachedSwarm failed instance %zu\n", i); return 1;
        }
        if (ti == 0 && r == 0 && i == 0) { ref_cyc = ctxs[0].final_cycle; ref_ret = ctxs[0].retired; }
        else if (ctxs[i].final_cycle != ref_cyc || ctxs[i].retired != ref_ret) {
          std::fprintf(stderr, "BoomCachedSwarm mismatch\n"); return 1;
        }
      }
      if (r > 0) ts.push_back(dt);
    }
    std::sort(ts.begin(), ts.end());
    med_s[ti] = ts[ts.size() / 2];
  }
  const double tot = double(N) * double(ref_cyc);
  std::printf("  BoomCachedSwarm (N=16, %llu cyc): ", (unsigned long long)ref_cyc);
  for (size_t ti = 0; ti < 4; ++ti) {
    std::printf("%sT=%u %6.2f Minst-cyc/s (%.2fx)",
                ti == 0 ? "" : " | ", thrs[ti], (tot / med_s[ti]) / 1e6, med_s[0] / med_s[ti]);
  }
  std::printf("\n");
  return 0;
}
"#;
        let out_bc = build_and_run_cpp(
            "axis3_bc",
            &[("boom_cached.hpp", &h_bc)],
            cpp_bc,
            &[bin_path.to_str().unwrap()],
        );
        print!("{out_bc}");
    } else {
        println!("  BoomCachedSwarm: skipped (../boom-neo or riscv64 bin tools unavailable)");
    }
    println!();
}

fn print_part_report(label: &str, rep: &SimReport) {
    if let Some((cname, pr)) = rep.intra_cycle_partitions.first() {
        let p: &PartitionReport = pr;
        println!(
            "  [{label} @ {cname}] T={} applied={} K={} reason={:?} work={:.0} max_p={:.0} pred={:.2}x comb_rep={:.2}x boundary_regs={} ({} B) b_sram={} b_isl={} par_out={} post_out={}",
            p.requested_threads,
            p.applied,
            p.num_partitions,
            p.skip_reason,
            p.total_unique_work,
            p.max_partition_work,
            p.predicted_speedup,
            p.comb_replication_ratio,
            p.boundary_regs,
            p.boundary_bytes,
            p.boundary_sync_rams,
            p.boundary_islands,
            p.parallel_outputs,
            p.post_barrier_outputs,
        );
    }
}

fn synthetic_4core_cluster_source() -> String {
    let mut s = String::from(
        r#"
module CoreRam(clk: Clock) {
  input raddr(Dynamic(clk)): Array(Bits(6), 2);
  output rdata(Dynamic(clk)): Array(Bits(64), 2);
  input waddr(Dynamic(clk)): Array(Bits(6), 1);
  input wdata(Dynamic(clk)): Array(Bits(64), 1);
  input wmask(Dynamic(clk)): Array(Bits(8), 1);
} {
  memory(clk, 64, true, 0);
}

@top
module FourCoreCluster(clk: Clock(reset: sync)) {
  input seed(Dynamic(clk)): Int(64);
  output checksum(Dynamic(clk)): Int(64);
} {
  let t = Dynamic(clk);
"#,
    );
    for c in 0..4 {
        s.push_str(&format!("  mod ram{c} = CoreRam(clk);\n"));
        for r in 0..40 {
            let init = (c * 17 + r * 31 + 1) as u64;
            s.push_str(&format!("  reg c{c}_r{r}(t): Int(64) = {init}#64;\n"));
        }
    }
    for c in 0..4 {
        let prev = (c + 3) % 4;
        s.push_str(&format!(
            r#"  assign ram{c}.raddr[0] = c{c}_r0{{5:0}};
  assign ram{c}.raddr[1] = c{c}_r1{{5:0}};
  assign ram{c}.waddr[0] = c{c}_r2{{5:0}};
  assign ram{c}.wdata[0] = (c{c}_r3 ^ c{c}_r4){{63:0}};
  assign ram{c}.wmask[0] = 0xff#8;
"#,
        ));
        // Build rich per-core combinational + sequential work where each core reads only
        // 1 boundary register from its ring neighbor.
        for r in 0..40 {
            let rn1 = (r + 1) % 40;
            let rn2 = (r + 2) % 40;
            let rn3 = (r + 3) % 40;
            let m0 = (0x9e3779b97f4a7c15u64.wrapping_mul((c * 40 + r + 1) as u64) | 1) & 0x3fff_ffff_ffff_ffff;
            let m1 = (0xbf58476d1ce4e5b9u64.wrapping_mul((c * 40 + r + 3) as u64) | 1) & 0x3fff_ffff_ffff_ffff;
            s.push_str(&format!(
                r#"  logic c{c}_t{r}_a(t): Int(64) = ((c{c}_r{r} + c{c}_r{rn1} + seed) * 0x{m0:016x}.toBits(64).asInt()) ^ (c{c}_r{rn2} << {sh1}#6);
  logic c{c}_t{r}_b(t): Int(64) = ((c{c}_t{r}_a ^ c{c}_r{rn3} ^ ram{c}.rdata[{rp}].asInt()) * 0x{m1:016x}.toBits(64).asInt()) + (c{c}_t{r}_a >> {sh2}#6);
  logic c{c}_t{r}_c(t): Int(64) = (c{c}_t{r}_b ^ (c{c}_t{r}_b << {sh3}#6) ^ (c{c}_t{r}_a >> {sh4}#6)) + c{prev}_r0;
  logic c{c}_t{r}_d(t): Int(64) = ((c{c}_t{r}_c + c{c}_t{r}_b) * 0x14d049bb133111eb.toBits(64).asInt()) ^ (c{c}_t{r}_c >> 27#6);
  seq clk {{
    c{c}_r{r} = c{c}_t{r}_d + ((c{c}_t{r}_c << {sh1}#6) ^ ram{c}.rdata[{rp}].asInt());
  }}
"#,
                rp = r & 1,
                sh1 = 5 + (r % 19),
                sh2 = 7 + (r % 23),
                sh3 = 11 + (r % 17),
                sh4 = 3 + (r % 13),
            ));
        }
    }
    s.push_str("  assign checksum = c0_r0 ^ c1_r0 ^ c2_r0 ^ c3_r0 ^ c0_r39 ^ c1_r39 ^ c2_r39 ^ c3_r39;\n}\n");
    s
}

fn bench_repcut_axis() {
    println!("--- Axis 4: RepCut Intra-Cycle Partitioning (1 Barrier / Cycle) ---");

    // 1. Synthetic 4-Core Coupled SoC Cluster (forced: too small for the automatic gate)
    let cluster_src = synthetic_4core_cluster_source();
    let d_cl = compile_source(&cluster_src);
    let (h_c1, _) = emit_cpp(&d_cl, "Cl1", 1, false);
    let (h_c2, rep_c2) = emit_cpp(&d_cl, "Cl2", 2, true);
    let (h_c4, rep_c4) = emit_cpp(&d_cl, "Cl4", 4, true);
    print_part_report("4CoreCluster", &rep_c2);
    print_part_report("4CoreCluster", &rep_c4);
    assert!(rep_c2.intra_cycle_partitions[0].1.applied);
    assert!(rep_c4.intra_cycle_partitions[0].1.applied);

    let cpp_cl = r#"
#include <algorithm>
#include <chrono>
#include <cstdint>
#include <cstdio>
#include <vector>
#include "cl1.hpp"
#include "cl2.hpp"
#include "cl4.hpp"
#ifdef USE_VERILATOR
#include "VFourCoreCluster.h"
#endif

static double median5(std::vector<double>& v) {
  std::sort(v.begin(), v.end());
  return v[v.size() / 2];
}

int main() {
  constexpr uint64_t CYC = 200000;
  std::vector<double> t1, t2_1t, t2, t4_1t, t4;
  uint64_t ref_sum = 0;

  for (int r = 0; r < 6; ++r) {
    Cl1 s1; Cl2 s2_1t; Cl2 s2; Cl4 s4_1t; Cl4 s4;
    s2_1t.set_threads(1);
    s4_1t.set_threads(1);
    s1.step_clk_reset(); s2_1t.step_clk_reset(); s2.step_clk_reset(); s4_1t.step_clk_reset(); s4.step_clk_reset();
    auto measure_sim = [&](auto& sim, uint64_t& out_chk) -> double {
      uint64_t chk = 0;
      auto a0 = std::chrono::steady_clock::now();
      for (uint64_t c = 0; c < CYC; ++c) {
        sim.seed = c * 0x9e3779b97f4a7c15ULL + 123ULL;
        sim.step_clk();
        chk ^= sim.checksum + c;
      }
      double dt = std::chrono::duration<double>(std::chrono::steady_clock::now() - a0).count();
      out_chk = chk;
      return dt;
    };
    uint64_t k1 = 0, k2_1 = 0, k2 = 0, k4_1 = 0, k4 = 0;
    double d1, d2_1, d2, d4_1, d4;
    if (r % 2 == 0) {
      d1 = measure_sim(s1, k1);
      d2_1 = measure_sim(s2_1t, k2_1);
      d2 = measure_sim(s2, k2);
      d4_1 = measure_sim(s4_1t, k4_1);
      d4 = measure_sim(s4, k4);
    } else {
      d4 = measure_sim(s4, k4);
      d4_1 = measure_sim(s4_1t, k4_1);
      d2 = measure_sim(s2, k2);
      d2_1 = measure_sim(s2_1t, k2_1);
      d1 = measure_sim(s1, k1);
    }
    if (k1 != k2_1 || k1 != k2 || k1 != k4_1 || k1 != k4) {
      std::fprintf(stderr, "4CoreCluster mismatch: %llu vs %llu vs %llu vs %llu vs %llu\n",
                   (unsigned long long)k1, (unsigned long long)k2_1, (unsigned long long)k2,
                   (unsigned long long)k4_1, (unsigned long long)k4);
      return 1;
    }
    ref_sum = k1;
    if (r > 0) { t1.push_back(d1); t2_1t.push_back(d2_1); t2.push_back(d2); t4_1t.push_back(d4_1); t4.push_back(d4); }
  }
  double m1 = median5(t1), m2_1 = median5(t2_1t), m2 = median5(t2), m4_1 = median5(t4_1t), m4 = median5(t4);
  std::printf("  4CoreCluster (200k cyc): T=1 %7.1f kcyc/s | K=2@1T %7.1f (%.2fx) | T=2 %7.1f (%.2fx) | K=4@1T %7.1f (%.2fx) | T=4 %7.1f (%.2fx)",
              (CYC / m1) / 1e3,
              (CYC / m2_1) / 1e3, m1 / m2_1,
              (CYC / m2) / 1e3, m1 / m2,
              (CYC / m4_1) / 1e3, m1 / m4_1,
              (CYC / m4) / 1e3, m1 / m4);

#ifdef USE_VERILATOR
  VFourCoreCluster v;
  v.clk_rst = 1; v.clk = 0; v.eval(); v.clk = 1; v.eval(); v.clk = 0; v.eval();
  v.clk_rst = 0;
  uint64_t v_chk = 0;
  auto v0 = std::chrono::steady_clock::now();
  for (uint64_t c = 0; c < CYC; ++c) {
    v.seed = c * 0x9e3779b97f4a7c15ULL + 123ULL;
    v.clk = 0; v.eval(); v.clk = 1; v.eval(); v.clk = 0; v.eval();
    v_chk ^= v.checksum + c;
  }
  double dv = std::chrono::duration<double>(std::chrono::steady_clock::now() - v0).count();
  if (v_chk != ref_sum) { std::fprintf(stderr, "4CoreCluster Verilator mismatch\n"); return 1; }
  std::printf(" | Verilator(1T) %7.1f kcyc/s (T=4 %.2fx vs V)", (CYC / dv) / 1e3, dv / m4);
#endif
  std::printf("\n");
  return 0;
}
"#;
    if tool_exists("verilator") {
        let sv = emit_sv(&d_cl, &SvOptions::default());
        let dir = TempDir::new("axis4_cl_v");
        fs::write(dir.path().join("dut.sv"), &sv).unwrap();
        fs::write(dir.path().join("cl1.hpp"), &h_c1).unwrap();
        fs::write(dir.path().join("cl2.hpp"), &h_c2).unwrap();
        fs::write(dir.path().join("cl4.hpp"), &h_c4).unwrap();
        let main_p = dir.path().join("main.cpp");
        fs::write(&main_p, format!("#define USE_VERILATOR\n{cpp_cl}")).unwrap();
        let obj_dir = dir.path().join("obj");
        let cxx = find_cpp();
        let b = Command::new("verilator")
            .current_dir(dir.path())
            .args([
                "--cc", "--exe", "--build", "-j", "4", "-O3",
                "--x-initial", "0", "--x-assign", "0",
                "-Wno-DECLFILENAME", "-Wno-UNUSEDSIGNAL", "-Wno-WIDTHEXPAND", "-Wno-WIDTHTRUNC",
                "--Mdir", obj_dir.to_str().unwrap(),
                "--top-module", "FourCoreCluster",
                "-CFLAGS", &format!("-O3 -march=native -DNDEBUG -std=c++20 -pthread -I{}", dir.path().display()),
                "-MAKEFLAGS", &format!("CXX={cxx} LINK={cxx}"),
            ])
            .arg(dir.path().join("dut.sv"))
            .arg(&main_p)
            .output()
            .expect("verilator 4core");
        if b.status.success() {
            let run = Command::new(obj_dir.join("VFourCoreCluster")).output().unwrap();
            assert!(run.status.success(), "{}", String::from_utf8_lossy(&run.stderr));
            print!("{}", String::from_utf8_lossy(&run.stdout));
        } else {
            let out = build_and_run_cpp("axis4_cl", &[("cl1.hpp", &h_c1), ("cl2.hpp", &h_c2), ("cl4.hpp", &h_c4)], cpp_cl, &[]);
            print!("{out}");
        }
    } else {
        let out = build_and_run_cpp("axis4_cl", &[("cl1.hpp", &h_c1), ("cl2.hpp", &h_c2), ("cl4.hpp", &h_c4)], cpp_cl, &[]);
        print!("{out}");
    }

    // 2. Real BOOM (`BoomCached` & `BoomSoc`)
    let boom_root = repo_root().parent().unwrap().join("boom-neo");
    let bin_dir = TempDir::new("boom_repcut_bin");
    let Some(bin_path) = build_cache_branch_short(bin_dir.path()) else {
        println!("  BoomCached / BoomSoc: skipped (../boom-neo or riscv64 bin tools unavailable)");
        return;
    };

    // BoomCached
    let cached_src = boom_root.join("src/cached.neo");
    if cached_src.is_file() {
        let d_bc = compile_project(&cached_src);
        let (hb1, _) = emit_cpp(&d_bc, "Bc1", 1, false);
        let (hb2_auto, rep2a) = emit_cpp(&d_bc, "Bc2Auto", 2, false);
        print_part_report("BoomCached auto T=2", &rep2a);
        let (hb2, rep2) = emit_cpp(&d_bc, "Bc2", 2, true);
        let (hb4, rep4) = emit_cpp(&d_bc, "Bc4", 4, true);
        print_part_report("BoomCached force K=2", &rep2);
        print_part_report("BoomCached force K=4", &rep4);
        let _ = hb2_auto;

        let cpp_bc = r#"
#include <algorithm>
#include <array>
#include <chrono>
#include <cstdint>
#include <cstdio>
#include <cstring>
#include <fstream>
#include <vector>
#include "bc1.hpp"
#include "bc2.hpp"
#include "bc4.hpp"

inline uint64_t word(neo_sim::u128_t packed, unsigned index) { return uint64_t(packed >> (64 * index)); }
template<unsigned Width> inline uint64_t word(const neo_sim::BitVec<Width>& p, unsigned i) { return p.w[i]; }
template<unsigned Width> inline void put(neo_sim::BitVec<Width>& p, unsigned i, uint64_t v) { p.w[i] = v; }
struct Flight { bool valid = false; bool write = false; uint64_t addr = 0; uint64_t due = 0; std::array<uint64_t, 8> data{}; };

template <class SimT>
static bool run_bc(const std::vector<uint8_t>& img, uint64_t& out_cyc, uint64_t& out_ret, double& out_s) {
  std::vector<uint8_t> ram = img;
  SimT core;
  core.trap_halt = 1; core.irq_software = 0; core.irq_timer = 0; core.irq_external = 0;
  core.instruction_ready = 3; core.instruction_refill_valid = 0; core.instruction_refill_fault = 0;
  core.data_ready = 3; core.data_refill_valid = 0; core.data_refill_fault = 0;
  for (unsigned i = 0; i < 16; ++i) { put(core.instruction_refill_data, i, 0); put(core.data_refill_data, i, 0); }
  core.step_reset();

  std::array<std::array<Flight, 2>, 2> inflight{};
  uint64_t retired = 0, last_a1 = 0, final_cycle = 0, cycle = 0;
  bool finished = false;
  auto t0 = std::chrono::steady_clock::now();
  core.run([&](const typename SimT::Outputs& out, typename SimT::Inputs& in) noexcept -> bool {
    ++cycle;
    for (unsigned bus = 0; bus < 2; ++bus) {
      auto& ready = bus ? in.data_ready : in.instruction_ready;
      auto& rvalid = bus ? in.data_refill_valid : in.instruction_refill_valid;
      auto& rdata = bus ? in.data_refill_data : in.instruction_refill_data;
      ready = 0; rvalid = 0;
      for (unsigned id = 0; id < 2; ++id) {
        Flight& f = inflight[bus][id];
        if (!f.valid) { ready |= 1u << id; continue; }
        if (cycle >= f.due) {
          rvalid |= 1u << id;
          if (!f.write) {
            const uint8_t* line = &ram[f.addr];
            for (unsigned w = 0; w < 8; ++w) { uint64_t v = 0; std::memcpy(&v, line + w * 8, 8); put(rdata, id * 8 + w, v); }
          }
        }
      }
    }
    if (out.trap) return false;
    for (unsigned bus = 0; bus < 2; ++bus) {
      const unsigned ready = bus ? in.data_ready : in.instruction_ready;
      const unsigned rvalid = bus ? in.data_refill_valid : in.instruction_refill_valid;
      const unsigned rready = bus ? out.data_refill_ready : out.instruction_refill_ready;
      const unsigned valid = bus ? out.data_valid : out.instruction_valid;
      const unsigned writing = bus ? out.data_write : out.instruction_write;
      const auto& addrs = bus ? out.data_addr : out.instruction_addr;
      const auto& data = bus ? out.data_data : out.instruction_data;
      for (unsigned id = 0; id < 2; ++id) {
        const unsigned mask = 1u << id;
        Flight& f = inflight[bus][id];
        if (rvalid & rready & mask) {
          if (f.write) {
            uint8_t* line = &ram[f.addr];
            for (unsigned w = 0; w < 8; ++w) std::memcpy(line + w * 8, &f.data[w], 8);
          }
          f.valid = false;
        }
        if (valid & ready & mask) {
          uint64_t addr = word(addrs, id);
          if (addr >= 0x80000000ull) addr -= 0x80000000ull;
          f.addr = addr; f.write = bool(writing & mask); f.valid = true; f.due = cycle + 16;
          if (f.write) for (unsigned w = 0; w < 8; ++w) f.data[w] = word(data, id * 8 + w);
        }
      }
    }
    if (out.commit) {
      ++retired;
      if (out.commit_rd == 11) last_a1 = out.commit_data;
      if (out.commit_insn == 0x00b53023u) { final_cycle = cycle; finished = true; return false; }
    }
    return true;
  }, 20000000);
  out_s = std::chrono::duration<double>(std::chrono::steady_clock::now() - t0).count();
  out_cyc = final_cycle; out_ret = retired;
  return finished && last_a1 == 1;
}

int main(int argc, char** argv) {
  std::vector<uint8_t> img(0x20000, 0);
  std::ifstream pf(argv[1], std::ios::binary);
  pf.read(reinterpret_cast<char*>(img.data()), img.size());
  std::vector<double> t1, t2, t4;
  uint64_t rc = 0, rr = 0;
  for (int r = 0; r < 6; ++r) {
    uint64_t c1=0, r1=0, c2=0, r2=0, c4=0, r4=0;
    double d1=0, d2=0, d4=0;
    bool ok = run_bc<Bc1>(img, c1, r1, d1) && run_bc<Bc2>(img, c2, r2, d2) && run_bc<Bc4>(img, c4, r4, d4);
    if (!ok || c1 != c2 || c1 != c4 || r1 != r2 || r1 != r4) {
      std::fprintf(stderr, "BoomCached mismatch ok=%d c=(%llu,%llu,%llu) r=(%llu,%llu,%llu)\n",
                   (int)ok, (unsigned long long)c1, (unsigned long long)c2, (unsigned long long)c4,
                   (unsigned long long)r1, (unsigned long long)r2, (unsigned long long)r4);
      return 1;
    }
    rc = c1; rr = r1;
    if (r > 0) { t1.push_back(d1); t2.push_back(d2); t4.push_back(d4); }
  }
  std::sort(t1.begin(), t1.end()); std::sort(t2.begin(), t2.end()); std::sort(t4.begin(), t4.end());
  double m1 = t1[2], m2 = t2[2], m4 = t4[2];
  std::printf("  BoomCached (cyc=%llu, ret=%llu): T=1 %6.1f kcyc/s | T=2 %6.1f kcyc/s (%.2fx) | T=4 %6.1f kcyc/s (%.2fx)\n",
              (unsigned long long)rc, (unsigned long long)rr,
              (rc / m1) / 1e3, (rc / m2) / 1e3, m1 / m2, (rc / m4) / 1e3, m1 / m4);
  return 0;
}
"#;
        let out_bc = build_and_run_cpp(
            "axis4_bc",
            &[("bc1.hpp", &hb1), ("bc2.hpp", &hb2), ("bc4.hpp", &hb4)],
            cpp_bc,
            &[bin_path.to_str().unwrap()],
        );
        print!("{out_bc}");
    }

    // BoomSoc
    let soc_src = boom_root.join("src/soc.neo");
    if soc_src.is_file() {
        let d_bs = compile_project(&soc_src);
        let (hs1, _) = emit_cpp(&d_bs, "Bs1", 1, false);
        let (hs2, rep_s2) = emit_cpp(&d_bs, "Bs2", 2, true);
        let (hs4, rep_s4) = emit_cpp(&d_bs, "Bs4", 4, true);
        let (_, rep_sa) = emit_cpp(&d_bs, "BsAuto", 4, false);
        print_part_report("BoomSoc auto T=4", &rep_sa);
        assert!(
            !rep_sa.intra_cycle_partitions[0].1.applied,
            "BoomSoc is slower partitioned, so the automatic gate must decline it"
        );
        print_part_report("BoomSoc force K=2", &rep_s2);
        print_part_report("BoomSoc force K=4", &rep_s4);

        let cpp_bs = r#"
#include <algorithm>
#include <chrono>
#include <cstdint>
#include <cstdio>
#include <cstring>
#include <fstream>
#include <vector>
#include "bs1.hpp"
#include "bs2.hpp"
#include "bs4.hpp"

struct AxiReadTx { bool active = false; uint64_t addr = 0; uint8_t id = 0; uint8_t len = 0; uint8_t beat = 0; uint64_t ready_at = 0; };
struct AxiWriteTx { bool aw_seen = false; uint64_t addr = 0; uint8_t id = 0; uint8_t len = 0; uint8_t beat = 0; bool b_pending = false; uint64_t b_ready_at = 0; };

template <class SimT>
static bool run_bs(const std::vector<uint8_t>& img, uint32_t threads_override, uint64_t& out_cyc, uint64_t& out_ret, double& out_s) {
  constexpr uint64_t DRAM_BASE = 0x80000000ULL;
  std::vector<uint8_t> dram = img;
  SimT soc;
  if constexpr (requires { soc.set_threads(1u); }) {
    if (threads_override > 0u) soc.set_threads(threads_override);
  }
  soc.trap_halt = 0; soc.ext_irq = 0; soc.uart_rxd = 1;
  soc.mem_ar_ready = 0; soc.mem_r_valid = 0; soc.mem_r_data = 0; soc.mem_r_id = 0; soc.mem_r_resp = 0; soc.mem_r_last = 0;
  soc.mem_aw_ready = 0; soc.mem_w_ready = 0; soc.mem_b_valid = 0; soc.mem_b_id = 0; soc.mem_b_resp = 0;
  soc.serial_in_valid = 0; soc.serial_in_phit = 0; soc.serial_out_ready = 1;
  soc.dmi_req_valid = 0; soc.dmi_req_op = 0; soc.dmi_req_addr = 0; soc.dmi_req_data = 0; soc.dmi_resp_ready = 1;
  soc.step_reset();

  AxiReadTx ar_tx{}; AxiWriteTx aw_tx{};
  uint64_t retired = 0, last_a1 = 0, final_cycle = 0, cycle = 0;
  bool finished = false;
  auto t0 = std::chrono::steady_clock::now();
  soc.run([&](const typename SimT::Outputs& out, typename SimT::Inputs& in) noexcept -> bool {
    ++cycle;
    in.trap_halt = 0; in.ext_irq = 0; in.uart_rxd = 1;
    in.serial_in_valid = 0; in.serial_in_phit = 0; in.serial_out_ready = 1;
    in.dmi_req_valid = 0; in.dmi_req_op = 0; in.dmi_req_addr = 0; in.dmi_req_data = 0; in.dmi_resp_ready = 1;
    in.mem_ar_ready = !ar_tx.active;
    in.mem_aw_ready = (!aw_tx.aw_seen) && (!aw_tx.b_pending);
    in.mem_w_ready = aw_tx.aw_seen && (!aw_tx.b_pending);
    in.mem_r_valid = 0; in.mem_r_data = 0; in.mem_r_id = 0; in.mem_r_resp = 0; in.mem_r_last = 0;
    if (ar_tx.active && cycle >= ar_tx.ready_at) {
      const uint64_t off = (ar_tx.addr - DRAM_BASE) + uint64_t(ar_tx.beat) * 8ULL;
      uint64_t w = 0; std::memcpy(&w, &dram[off], 8);
      in.mem_r_valid = 1; in.mem_r_data = w; in.mem_r_id = ar_tx.id; in.mem_r_resp = 0; in.mem_r_last = (ar_tx.beat == ar_tx.len);
    }
    in.mem_b_valid = 0; in.mem_b_id = 0; in.mem_b_resp = 0;
    if (aw_tx.b_pending && cycle >= aw_tx.b_ready_at) {
      in.mem_b_valid = 1; in.mem_b_id = aw_tx.id; in.mem_b_resp = 0;
    }
    if (out.trap && !out.trap_interrupt) return false;
    if (out.mem_ar_valid && in.mem_ar_ready) {
      ar_tx = {true, out.mem_ar_addr, uint8_t(out.mem_ar_id), uint8_t(out.mem_ar_len), 0, cycle + 16};
    }
    if (in.mem_r_valid && out.mem_r_ready) {
      if (in.mem_r_last) ar_tx.active = false; else ++ar_tx.beat;
    }
    if (out.mem_aw_valid && in.mem_aw_ready) {
      aw_tx.aw_seen = true; aw_tx.addr = out.mem_aw_addr; aw_tx.id = uint8_t(out.mem_aw_id); aw_tx.len = uint8_t(out.mem_aw_len); aw_tx.beat = 0;
    }
    if (out.mem_w_valid && in.mem_w_ready) {
      const uint64_t off = (aw_tx.addr - DRAM_BASE) + uint64_t(aw_tx.beat) * 8ULL;
      for (unsigned b = 0; b < 8; ++b) if ((out.mem_w_strb >> b) & 1u) dram[off + b] = uint8_t(out.mem_w_data >> (8 * b));
      if (out.mem_w_last) { aw_tx.aw_seen = false; aw_tx.b_pending = true; aw_tx.b_ready_at = cycle + 16; }
      else ++aw_tx.beat;
    }
    if (in.mem_b_valid && out.mem_b_ready) aw_tx.b_pending = false;
    if (out.commit) {
      ++retired;
      if (out.commit_rd == 11) last_a1 = out.commit_data;
      if (out.commit_insn == 0x00b53023u) { final_cycle = cycle; finished = true; return false; }
    }
    return true;
  }, 20000000);
  out_s = std::chrono::duration<double>(std::chrono::steady_clock::now() - t0).count();
  out_cyc = final_cycle; out_ret = retired;
  return finished && last_a1 == 1;
}

int main(int argc, char** argv) {
  std::vector<uint8_t> img(4 * 1024 * 1024, 0);
  std::ifstream pf(argv[1], std::ios::binary);
  pf.read(reinterpret_cast<char*>(img.data()), img.size());
  std::vector<double> t1, t2_1t, t2, t4_1t, t4;
  uint64_t rc = 0, rr = 0;
  for (int r = 0; r < 6; ++r) {
    uint64_t c1=0, r1=0, c2_1=0, r2_1=0, c2=0, r2=0, c4_1=0, r4_1=0, c4=0, r4=0;
    double d1=0, d2_1=0, d2=0, d4_1=0, d4=0;
    bool ok = run_bs<Bs1>(img, 0u, c1, r1, d1)
           && run_bs<Bs2>(img, 1u, c2_1, r2_1, d2_1)
           && run_bs<Bs2>(img, 2u, c2, r2, d2)
           && run_bs<Bs4>(img, 1u, c4_1, r4_1, d4_1)
           && run_bs<Bs4>(img, 4u, c4, r4, d4);
    if (!ok || c1 != c2_1 || c1 != c2 || c1 != c4_1 || c1 != c4 || r1 != r2_1 || r1 != r2 || r1 != r4_1 || r1 != r4) {
      std::fprintf(stderr, "BoomSoc mismatch ok=%d\n", (int)ok);
      return 1;
    }
    rc = c1; rr = r1;
    if (r > 0) { t1.push_back(d1); t2_1t.push_back(d2_1); t2.push_back(d2); t4_1t.push_back(d4_1); t4.push_back(d4); }
  }
  std::sort(t1.begin(), t1.end()); std::sort(t2_1t.begin(), t2_1t.end()); std::sort(t2.begin(), t2.end());
  std::sort(t4_1t.begin(), t4_1t.end()); std::sort(t4.begin(), t4.end());
  double m1 = t1[2], m2_1 = t2_1t[2], m2 = t2[2], m4_1 = t4_1t[2], m4 = t4[2];
  std::printf("  BoomSoc    (cyc=%llu, ret=%llu): T=1 %6.1f kcyc/s | K=2@1T %6.1f (%.2fx) | T=2 %6.1f (%.2fx) | K=4@1T %6.1f (%.2fx) | T=4 %6.1f (%.2fx)\n",
              (unsigned long long)rc, (unsigned long long)rr,
              (rc / m1) / 1e3,
              (rc / m2_1) / 1e3, m1 / m2_1,
              (rc / m2) / 1e3, m1 / m2,
              (rc / m4_1) / 1e3, m1 / m4_1,
              (rc / m4) / 1e3, m1 / m4);
  return 0;
}
"#;
        let out_bs = build_and_run_cpp(
            "axis4_bs",
            &[("bs1.hpp", &hs1), ("bs2.hpp", &hs2), ("bs4.hpp", &hs4)],
            cpp_bs,
            &[bin_path.to_str().unwrap()],
        );
        print!("{out_bs}");
        bench_quad_boom_soc(&boom_root, &bin_path);
    }
}

fn quad_boom_source() -> String {
    let mut s = String::from(
        r#"import config::{Word, Insn, RegId};
import soc::BoomSoc;

module Axi4Arb4(clk: Clock) where clk.hasReset {
"#,
    );
    for i in 0..4 {
        s.push_str(&format!(
            r#"  input t{i}_ar_valid(Dynamic(clk));
  input t{i}_ar_addr(Dynamic(clk)): Word;
  input t{i}_ar_id(Dynamic(clk)): Bits(4);
  input t{i}_ar_len(Dynamic(clk)): Bits(8);
  input t{i}_ar_size(Dynamic(clk)): Bits(3);
  input t{i}_ar_burst(Dynamic(clk)): Bits(2);
  output t{i}_ar_ready(Dynamic(clk));
  output t{i}_r_valid(Dynamic(clk));
  output t{i}_r_data(Dynamic(clk)): Word;
  output t{i}_r_id(Dynamic(clk)): Bits(4);
  output t{i}_r_resp(Dynamic(clk)): Bits(2);
  output t{i}_r_last(Dynamic(clk));
  input t{i}_r_ready(Dynamic(clk));
  input t{i}_aw_valid(Dynamic(clk));
  input t{i}_aw_addr(Dynamic(clk)): Word;
  input t{i}_aw_id(Dynamic(clk)): Bits(4);
  input t{i}_aw_len(Dynamic(clk)): Bits(8);
  input t{i}_aw_size(Dynamic(clk)): Bits(3);
  input t{i}_aw_burst(Dynamic(clk)): Bits(2);
  output t{i}_aw_ready(Dynamic(clk));
  input t{i}_w_valid(Dynamic(clk));
  input t{i}_w_data(Dynamic(clk)): Word;
  input t{i}_w_strb(Dynamic(clk)): Bits(8);
  input t{i}_w_last(Dynamic(clk));
  output t{i}_w_ready(Dynamic(clk));
  output t{i}_b_valid(Dynamic(clk));
  output t{i}_b_id(Dynamic(clk)): Bits(4);
  output t{i}_b_resp(Dynamic(clk)): Bits(2);
  input t{i}_b_ready(Dynamic(clk));
"#
        ));
    }
    s.push_str(
        r#"  output mem_ar_valid(Dynamic(clk));
  output mem_ar_addr(Dynamic(clk)): Word;
  output mem_ar_id(Dynamic(clk)): Bits(6);
  output mem_ar_len(Dynamic(clk)): Bits(8);
  output mem_ar_size(Dynamic(clk)): Bits(3);
  output mem_ar_burst(Dynamic(clk)): Bits(2);
  input mem_ar_ready(Dynamic(clk));
  input mem_r_valid(Dynamic(clk));
  input mem_r_data(Dynamic(clk)): Word;
  input mem_r_id(Dynamic(clk)): Bits(6);
  input mem_r_resp(Dynamic(clk)): Bits(2);
  input mem_r_last(Dynamic(clk));
  output mem_r_ready(Dynamic(clk));
  output mem_aw_valid(Dynamic(clk));
  output mem_aw_addr(Dynamic(clk)): Word;
  output mem_aw_id(Dynamic(clk)): Bits(6);
  output mem_aw_len(Dynamic(clk)): Bits(8);
  output mem_aw_size(Dynamic(clk)): Bits(3);
  output mem_aw_burst(Dynamic(clk)): Bits(2);
  input mem_aw_ready(Dynamic(clk));
  output mem_w_valid(Dynamic(clk));
  output mem_w_data(Dynamic(clk)): Word;
  output mem_w_strb(Dynamic(clk)): Bits(8);
  output mem_w_last(Dynamic(clk));
  input mem_w_ready(Dynamic(clk));
  input mem_b_valid(Dynamic(clk));
  input mem_b_id(Dynamic(clk)): Bits(6);
  input mem_b_resp(Dynamic(clk)): Bits(2);
  output mem_b_ready(Dynamic(clk));
} {
  let t = Dynamic(clk);

  // Read channel FSM.
  reg r_busy(t) = 0;
  reg r_owner(t): Int(2) = 0;
  reg rr_r(t): Int(2) = 0;

  logic any_ar(t) = t0_ar_valid || t1_ar_valid || t2_ar_valid || t3_ar_valid;
  logic r_grant(t): Int(2) = case rr_r {
    0#2 => if t0_ar_valid { 0#2 } else if t1_ar_valid { 1#2 } else if t2_ar_valid { 2#2 } else { 3#2 },
    1#2 => if t1_ar_valid { 1#2 } else if t2_ar_valid { 2#2 } else if t3_ar_valid { 3#2 } else { 0#2 },
    2#2 => if t2_ar_valid { 2#2 } else if t3_ar_valid { 3#2 } else if t0_ar_valid { 0#2 } else { 1#2 },
    _   => if t3_ar_valid { 3#2 } else if t0_ar_valid { 0#2 } else if t1_ar_valid { 1#2 } else { 2#2 },
  };
  assign {
    mem_ar_valid = (!r_busy) && any_ar;
    mem_ar_addr = case r_grant { 0#2 => t0_ar_addr, 1#2 => t1_ar_addr, 2#2 => t2_ar_addr, _ => t3_ar_addr };
    mem_ar_id = case r_grant {
      0#2 => 0#2 ## t0_ar_id,
      1#2 => 1#2 ## t1_ar_id,
      2#2 => 2#2 ## t2_ar_id,
      _   => 3#2 ## t3_ar_id,
    };
    mem_ar_len = case r_grant { 0#2 => t0_ar_len, 1#2 => t1_ar_len, 2#2 => t2_ar_len, _ => t3_ar_len };
    mem_ar_size = case r_grant { 0#2 => t0_ar_size, 1#2 => t1_ar_size, 2#2 => t2_ar_size, _ => t3_ar_size };
    mem_ar_burst = case r_grant { 0#2 => t0_ar_burst, 1#2 => t1_ar_burst, 2#2 => t2_ar_burst, _ => t3_ar_burst };
    t0_ar_ready = (!r_busy) && any_ar && (r_grant == 0#2) && mem_ar_ready;
    t1_ar_ready = (!r_busy) && any_ar && (r_grant == 1#2) && mem_ar_ready;
    t2_ar_ready = (!r_busy) && any_ar && (r_grant == 2#2) && mem_ar_ready;
    t3_ar_ready = (!r_busy) && any_ar && (r_grant == 3#2) && mem_ar_ready;

    t0_r_valid = r_busy && (r_owner == 0#2) && mem_r_valid;
    t1_r_valid = r_busy && (r_owner == 1#2) && mem_r_valid;
    t2_r_valid = r_busy && (r_owner == 2#2) && mem_r_valid;
    t3_r_valid = r_busy && (r_owner == 3#2) && mem_r_valid;
    t0_r_data = mem_r_data; t1_r_data = mem_r_data; t2_r_data = mem_r_data; t3_r_data = mem_r_data;
    t0_r_id = mem_r_id{3:0}; t1_r_id = mem_r_id{3:0}; t2_r_id = mem_r_id{3:0}; t3_r_id = mem_r_id{3:0};
    t0_r_resp = mem_r_resp; t1_r_resp = mem_r_resp; t2_r_resp = mem_r_resp; t3_r_resp = mem_r_resp;
    t0_r_last = mem_r_last; t1_r_last = mem_r_last; t2_r_last = mem_r_last; t3_r_last = mem_r_last;
    mem_r_ready = case r_owner { 0#2 => t0_r_ready, 1#2 => t1_r_ready, 2#2 => t2_r_ready, _ => t3_r_ready };
  }

  // Write channel FSM: 0=AW idle, 1=W beats, 2=B response wait.
  reg w_state(t): Int(2) = 0;
  reg w_owner(t): Int(2) = 0;
  reg rr_w(t): Int(2) = 0;

  logic any_aw(t) = t0_aw_valid || t1_aw_valid || t2_aw_valid || t3_aw_valid;
  logic w_grant(t): Int(2) = case rr_w {
    0#2 => if t0_aw_valid { 0#2 } else if t1_aw_valid { 1#2 } else if t2_aw_valid { 2#2 } else { 3#2 },
    1#2 => if t1_aw_valid { 1#2 } else if t2_aw_valid { 2#2 } else if t3_aw_valid { 3#2 } else { 0#2 },
    2#2 => if t2_aw_valid { 2#2 } else if t3_aw_valid { 3#2 } else if t0_aw_valid { 0#2 } else { 1#2 },
    _   => if t3_aw_valid { 3#2 } else if t0_aw_valid { 0#2 } else if t1_aw_valid { 1#2 } else { 2#2 },
  };
  assign {
    mem_aw_valid = (w_state == 0#2) && any_aw;
    mem_aw_addr = case w_grant { 0#2 => t0_aw_addr, 1#2 => t1_aw_addr, 2#2 => t2_aw_addr, _ => t3_aw_addr };
    mem_aw_id = case w_grant {
      0#2 => 0#2 ## t0_aw_id,
      1#2 => 1#2 ## t1_aw_id,
      2#2 => 2#2 ## t2_aw_id,
      _   => 3#2 ## t3_aw_id,
    };
    mem_aw_len = case w_grant { 0#2 => t0_aw_len, 1#2 => t1_aw_len, 2#2 => t2_aw_len, _ => t3_aw_len };
    mem_aw_size = case w_grant { 0#2 => t0_aw_size, 1#2 => t1_aw_size, 2#2 => t2_aw_size, _ => t3_aw_size };
    mem_aw_burst = case w_grant { 0#2 => t0_aw_burst, 1#2 => t1_aw_burst, 2#2 => t2_aw_burst, _ => t3_aw_burst };
    t0_aw_ready = (w_state == 0#2) && any_aw && (w_grant == 0#2) && mem_aw_ready;
    t1_aw_ready = (w_state == 0#2) && any_aw && (w_grant == 1#2) && mem_aw_ready;
    t2_aw_ready = (w_state == 0#2) && any_aw && (w_grant == 2#2) && mem_aw_ready;
    t3_aw_ready = (w_state == 0#2) && any_aw && (w_grant == 3#2) && mem_aw_ready;

    mem_w_valid = (w_state == 1#2) && (case w_owner { 0#2 => t0_w_valid, 1#2 => t1_w_valid, 2#2 => t2_w_valid, _ => t3_w_valid });
    mem_w_data = case w_owner { 0#2 => t0_w_data, 1#2 => t1_w_data, 2#2 => t2_w_data, _ => t3_w_data };
    mem_w_strb = case w_owner { 0#2 => t0_w_strb, 1#2 => t1_w_strb, 2#2 => t2_w_strb, _ => t3_w_strb };
    mem_w_last = case w_owner { 0#2 => t0_w_last, 1#2 => t1_w_last, 2#2 => t2_w_last, _ => t3_w_last };
    t0_w_ready = (w_state == 1#2) && (w_owner == 0#2) && mem_w_ready;
    t1_w_ready = (w_state == 1#2) && (w_owner == 1#2) && mem_w_ready;
    t2_w_ready = (w_state == 1#2) && (w_owner == 2#2) && mem_w_ready;
    t3_w_ready = (w_state == 1#2) && (w_owner == 3#2) && mem_w_ready;

    t0_b_valid = (w_state == 2#2) && (w_owner == 0#2) && mem_b_valid;
    t1_b_valid = (w_state == 2#2) && (w_owner == 1#2) && mem_b_valid;
    t2_b_valid = (w_state == 2#2) && (w_owner == 2#2) && mem_b_valid;
    t3_b_valid = (w_state == 2#2) && (w_owner == 3#2) && mem_b_valid;
    t0_b_id = mem_b_id{3:0}; t1_b_id = mem_b_id{3:0}; t2_b_id = mem_b_id{3:0}; t3_b_id = mem_b_id{3:0};
    t0_b_resp = mem_b_resp; t1_b_resp = mem_b_resp; t2_b_resp = mem_b_resp; t3_b_resp = mem_b_resp;
    mem_b_ready = case w_owner { 0#2 => t0_b_ready, 1#2 => t1_b_ready, 2#2 => t2_b_ready, _ => t3_b_ready };
  }

  seq clk {
    if (!r_busy) && any_ar && mem_ar_ready {
      r_busy = 1;
      r_owner = r_grant;
      rr_r = case r_grant { 0#2 => 1#2, 1#2 => 2#2, 2#2 => 3#2, _ => 0#2 };
    } else if r_busy && mem_r_valid && mem_r_ready && mem_r_last {
      r_busy = 0;
    };

    if (w_state == 0#2) && any_aw && mem_aw_ready {
      w_state = 1#2;
      w_owner = w_grant;
      rr_w = case w_grant { 0#2 => 1#2, 1#2 => 2#2, 2#2 => 3#2, _ => 0#2 };
    } else if (w_state == 1#2) && mem_w_valid && mem_w_ready && mem_w_last {
      w_state = 2#2;
    } else if (w_state == 2#2) && mem_b_valid && mem_b_ready {
      w_state = 0#2;
    };
  }
}

@top pub module QuadBoomChip(clk: Clock(reset: sync)) {
  output mem_ar_valid(Dynamic(clk));
  output mem_ar_addr(Dynamic(clk)): Word;
  output mem_ar_id(Dynamic(clk)): Bits(6);
  output mem_ar_len(Dynamic(clk)): Bits(8);
  output mem_ar_size(Dynamic(clk)): Bits(3);
  output mem_ar_burst(Dynamic(clk)): Bits(2);
  input mem_ar_ready(Dynamic(clk));
  input mem_r_valid(Dynamic(clk));
  input mem_r_data(Dynamic(clk)): Word;
  input mem_r_id(Dynamic(clk)): Bits(6);
  input mem_r_resp(Dynamic(clk)): Bits(2);
  input mem_r_last(Dynamic(clk));
  output mem_r_ready(Dynamic(clk));
  output mem_aw_valid(Dynamic(clk));
  output mem_aw_addr(Dynamic(clk)): Word;
  output mem_aw_id(Dynamic(clk)): Bits(6);
  output mem_aw_len(Dynamic(clk)): Bits(8);
  output mem_aw_size(Dynamic(clk)): Bits(3);
  output mem_aw_burst(Dynamic(clk)): Bits(2);
  input mem_aw_ready(Dynamic(clk));
  output mem_w_valid(Dynamic(clk));
  output mem_w_data(Dynamic(clk)): Word;
  output mem_w_strb(Dynamic(clk)): Bits(8);
  output mem_w_last(Dynamic(clk));
  input mem_w_ready(Dynamic(clk));
  input mem_b_valid(Dynamic(clk));
  input mem_b_id(Dynamic(clk)): Bits(6);
  input mem_b_resp(Dynamic(clk)): Bits(2);
  output mem_b_ready(Dynamic(clk));
"#,
    );
    for i in 0..4 {
        s.push_str(&format!(
            r#"  output commit_{i}(Dynamic(clk));
  output commit_insn_{i}(Dynamic(clk)): Insn;
  output commit_rd_{i}(Dynamic(clk)): RegId;
  output commit_data_{i}(Dynamic(clk)): Word;
  output trap_{i}(Dynamic(clk));
  output trap_interrupt_{i}(Dynamic(clk));
"#
        ));
    }
    s.push_str(
        r#"} {
  let t = Dynamic(clk);
  mod tile0 = BoomSoc(clk);
  mod tile1 = BoomSoc(clk);
  mod tile2 = BoomSoc(clk);
  mod tile3 = BoomSoc(clk);
  mod arb = Axi4Arb4(clk);

  reg ring_q(t): Bits(4) = 0;
  seq clk {
    ring_q = tile3.commit ## tile2.commit ## tile1.commit ## tile0.commit;
  }

  assign {
    mem_ar_valid = arb.mem_ar_valid;
    mem_ar_addr = arb.mem_ar_addr;
    mem_ar_id = arb.mem_ar_id;
    mem_ar_len = arb.mem_ar_len;
    mem_ar_size = arb.mem_ar_size;
    mem_ar_burst = arb.mem_ar_burst;
    arb.mem_ar_ready = mem_ar_ready;
    arb.mem_r_valid = mem_r_valid;
    arb.mem_r_data = mem_r_data;
    arb.mem_r_id = mem_r_id;
    arb.mem_r_resp = mem_r_resp;
    arb.mem_r_last = mem_r_last;
    mem_r_ready = arb.mem_r_ready;

    mem_aw_valid = arb.mem_aw_valid;
    mem_aw_addr = arb.mem_aw_addr;
    mem_aw_id = arb.mem_aw_id;
    mem_aw_len = arb.mem_aw_len;
    mem_aw_size = arb.mem_aw_size;
    mem_aw_burst = arb.mem_aw_burst;
    arb.mem_aw_ready = mem_aw_ready;
    mem_w_valid = arb.mem_w_valid;
    mem_w_data = arb.mem_w_data;
    mem_w_strb = arb.mem_w_strb;
    mem_w_last = arb.mem_w_last;
    arb.mem_w_ready = mem_w_ready;
    arb.mem_b_valid = mem_b_valid;
    arb.mem_b_id = mem_b_id;
    arb.mem_b_resp = mem_b_resp;
    mem_b_ready = arb.mem_b_ready;
"#,
    );
    for i in 0..4 {
        let prev = (i + 3) % 4;
        s.push_str(&format!(
            r#"    tile{i}.trap_halt = 0;
    tile{i}.ext_irq = 0#13 ## ring_q{{{prev}}};
    tile{i}.uart_rxd = 1;
    tile{i}.serial_in_valid = 0;
    tile{i}.serial_in_phit = 0#32;
    tile{i}.serial_out_ready = 1;
    tile{i}.dmi_req_valid = 0;
    tile{i}.dmi_req_op = 0#2;
    tile{i}.dmi_req_addr = 0#7;
    tile{i}.dmi_req_data = 0#32;
    tile{i}.dmi_resp_ready = 1;

    arb.t{i}_ar_valid = tile{i}.mem_ar_valid;
    arb.t{i}_ar_addr = tile{i}.mem_ar_addr;
    arb.t{i}_ar_id = tile{i}.mem_ar_id;
    arb.t{i}_ar_len = tile{i}.mem_ar_len;
    arb.t{i}_ar_size = tile{i}.mem_ar_size;
    arb.t{i}_ar_burst = tile{i}.mem_ar_burst;
    tile{i}.mem_ar_ready = arb.t{i}_ar_ready;
    tile{i}.mem_r_valid = arb.t{i}_r_valid;
    tile{i}.mem_r_data = arb.t{i}_r_data;
    tile{i}.mem_r_id = arb.t{i}_r_id;
    tile{i}.mem_r_resp = arb.t{i}_r_resp;
    tile{i}.mem_r_last = arb.t{i}_r_last;
    arb.t{i}_r_ready = tile{i}.mem_r_ready;

    arb.t{i}_aw_valid = tile{i}.mem_aw_valid;
    arb.t{i}_aw_addr = tile{i}.mem_aw_addr;
    arb.t{i}_aw_id = tile{i}.mem_aw_id;
    arb.t{i}_aw_len = tile{i}.mem_aw_len;
    arb.t{i}_aw_size = tile{i}.mem_aw_size;
    arb.t{i}_aw_burst = tile{i}.mem_aw_burst;
    tile{i}.mem_aw_ready = arb.t{i}_aw_ready;
    arb.t{i}_w_valid = tile{i}.mem_w_valid;
    arb.t{i}_w_data = tile{i}.mem_w_data;
    arb.t{i}_w_strb = tile{i}.mem_w_strb;
    arb.t{i}_w_last = tile{i}.mem_w_last;
    tile{i}.mem_w_ready = arb.t{i}_w_ready;
    tile{i}.mem_b_valid = arb.t{i}_b_valid;
    tile{i}.mem_b_id = arb.t{i}_b_id;
    tile{i}.mem_b_resp = arb.t{i}_b_resp;
    arb.t{i}_b_ready = tile{i}.mem_b_ready;

    commit_{i} = tile{i}.commit;
    commit_insn_{i} = tile{i}.commit_insn;
    commit_rd_{i} = tile{i}.commit_rd;
    commit_data_{i} = tile{i}.commit_data;
    trap_{i} = tile{i}.trap;
    trap_interrupt_{i} = tile{i}.trap_interrupt;
"#
        ));
    }
    s.push_str("  }\n}\n");
    s
}

fn bench_quad_boom_soc(boom_root: &Path, bin_path: &Path) {
    let soc_src = boom_root.join("src/soc.neo");
    if !soc_src.is_file() {
        return;
    }
    let q_src = quad_boom_source();
    let d_qb = compile_boom_overlay(boom_root, "quad_boom.neo", &q_src);
    let t_p2 = std::time::Instant::now();
    let (hq2, rep_q2) = emit_cpp(&d_qb, "Qb2", 2, false);
    let dt_p2 = t_p2.elapsed().as_secs_f64();
    let t_p4 = std::time::Instant::now();
    let (hq4, rep_q4) = emit_cpp(&d_qb, "Qb4", 4, false);
    let dt_p4 = t_p4.elapsed().as_secs_f64();
    let (hq1, _) = emit_cpp(&d_qb, "Qb1", 1, false);
    print_part_report(&format!("QuadBoom auto T=2 ({dt_p2:.2}s)"), &rep_q2);
    print_part_report(&format!("QuadBoom auto T=4 ({dt_p4:.2}s)"), &rep_q4);
    assert!(
        rep_q2.intra_cycle_partitions[0].1.applied,
        "QuadBoom T=2 must auto-partition: {:?}",
        rep_q2.intra_cycle_partitions[0].1.skip_reason
    );
    assert!(
        rep_q4.intra_cycle_partitions[0].1.applied,
        "QuadBoom T=4 must auto-partition: {:?}",
        rep_q4.intra_cycle_partitions[0].1.skip_reason
    );

    let quad_common = r#"#pragma once
#include <algorithm>
#include <array>
#include <chrono>
#include <cstdint>
#include <cstring>
#include <vector>

struct QuadResult {
  uint64_t cyc[4] = {};
  uint64_t ret[4] = {};
  bool ok = false;
};

struct QuadAxiRead { bool active = false; uint64_t addr = 0; uint8_t id = 0; uint8_t len = 0; uint8_t beat = 0; uint64_t ready_at = 0; };
struct QuadAxiWrite { bool aw_seen = false; uint64_t addr = 0; uint8_t id = 0; uint8_t len = 0; uint8_t beat = 0; bool b_pending = false; uint64_t b_ready_at = 0; };

template <class SimT>
inline QuadResult run_quad_boom_sim(const std::vector<uint8_t>& slice_img, uint32_t threads_override, uint64_t& wall_cyc, double& out_s) {
  constexpr uint64_t DRAM_BASE = 0x80000000ULL;
  constexpr uint64_t SLICE_SZ = 0x40000ULL;
  std::vector<uint8_t> dram(4 * SLICE_SZ, 0);
  const size_t copy_n = std::min(slice_img.size(), size_t(SLICE_SZ));
  for (size_t t = 0; t < 4; ++t) {
    std::memcpy(&dram[t * SLICE_SZ], slice_img.data(), copy_n);
  }
  auto sim = std::make_unique<SimT>();
  if constexpr (requires { sim->set_threads(1u); }) {
    if (threads_override > 0u) sim->set_threads(threads_override);
  }
  sim->mem_ar_ready = 0; sim->mem_r_valid = 0; sim->mem_r_data = 0; sim->mem_r_id = 0; sim->mem_r_resp = 0; sim->mem_r_last = 0;
  sim->mem_aw_ready = 0; sim->mem_w_ready = 0; sim->mem_b_valid = 0; sim->mem_b_id = 0; sim->mem_b_resp = 0;
  sim->step_reset();

  QuadAxiRead ar_tx{}; QuadAxiWrite aw_tx{};
  uint64_t retired[4] = {}, last_a1[4] = {}, final_cycle[4] = {};
  bool finished[4] = {};
  uint64_t cycle = 0;
  bool bad_trap = false;

  auto t0 = std::chrono::steady_clock::now();
  sim->run([&](const typename SimT::Outputs& out, typename SimT::Inputs& in) noexcept -> bool {
    ++cycle;
    in.mem_ar_ready = !ar_tx.active;
    in.mem_aw_ready = (!aw_tx.aw_seen) && (!aw_tx.b_pending);
    in.mem_w_ready = aw_tx.aw_seen && (!aw_tx.b_pending);
    in.mem_r_valid = 0; in.mem_r_data = 0; in.mem_r_id = 0; in.mem_r_resp = 0; in.mem_r_last = 0;
    if (ar_tx.active && cycle >= ar_tx.ready_at) {
      const uint64_t tile = uint64_t((ar_tx.id >> 4) & 3u);
      const uint64_t off = tile * SLICE_SZ + (ar_tx.addr - DRAM_BASE) + uint64_t(ar_tx.beat) * 8ULL;
      uint64_t w = 0;
      if (off + 8ULL <= dram.size()) std::memcpy(&w, &dram[off], 8);
      in.mem_r_valid = 1; in.mem_r_data = w; in.mem_r_id = ar_tx.id; in.mem_r_resp = 0; in.mem_r_last = (ar_tx.beat == ar_tx.len);
    }
    in.mem_b_valid = 0; in.mem_b_id = 0; in.mem_b_resp = 0;
    if (aw_tx.b_pending && cycle >= aw_tx.b_ready_at) {
      in.mem_b_valid = 1; in.mem_b_id = aw_tx.id; in.mem_b_resp = 0;
    }

    if ((!finished[0] && out.trap_0 && !out.trap_interrupt_0) ||
        (!finished[1] && out.trap_1 && !out.trap_interrupt_1) ||
        (!finished[2] && out.trap_2 && !out.trap_interrupt_2) ||
        (!finished[3] && out.trap_3 && !out.trap_interrupt_3)) {
      bad_trap = true;
      return false;
    }
    if (out.mem_ar_valid && in.mem_ar_ready) {
      ar_tx = {true, out.mem_ar_addr, uint8_t(out.mem_ar_id), uint8_t(out.mem_ar_len), 0, cycle + 16};
    }
    if (in.mem_r_valid && out.mem_r_ready) {
      if (in.mem_r_last) ar_tx.active = false; else ++ar_tx.beat;
    }
    if (out.mem_aw_valid && in.mem_aw_ready) {
      aw_tx.aw_seen = true; aw_tx.addr = out.mem_aw_addr; aw_tx.id = uint8_t(out.mem_aw_id); aw_tx.len = uint8_t(out.mem_aw_len); aw_tx.beat = 0;
    }
    if (out.mem_w_valid && in.mem_w_ready) {
      const uint64_t tile = uint64_t((aw_tx.id >> 4) & 3u);
      const uint64_t off = tile * SLICE_SZ + (aw_tx.addr - DRAM_BASE) + uint64_t(aw_tx.beat) * 8ULL;
      if (off + 8ULL <= dram.size()) {
        for (unsigned b = 0; b < 8; ++b) if ((out.mem_w_strb >> b) & 1u) dram[off + b] = uint8_t(out.mem_w_data >> (8 * b));
      }
      if (out.mem_w_last) { aw_tx.aw_seen = false; aw_tx.b_pending = true; aw_tx.b_ready_at = cycle + 16; }
      else ++aw_tx.beat;
    }
    if (in.mem_b_valid && out.mem_b_ready) aw_tx.b_pending = false;

    auto handle_tile = [&](int idx, bool cm, uint64_t insn, uint64_t rd, uint64_t data) {
      if (!finished[idx] && cm) {
        ++retired[idx];
        if (rd == 11) last_a1[idx] = data;
        if (insn == 0x00b53023u) { final_cycle[idx] = cycle; finished[idx] = true; }
      }
    };
    handle_tile(0, out.commit_0, out.commit_insn_0, out.commit_rd_0, out.commit_data_0);
    handle_tile(1, out.commit_1, out.commit_insn_1, out.commit_rd_1, out.commit_data_1);
    handle_tile(2, out.commit_2, out.commit_insn_2, out.commit_rd_2, out.commit_data_2);
    handle_tile(3, out.commit_3, out.commit_insn_3, out.commit_rd_3, out.commit_data_3);
    if (finished[0] && finished[1] && finished[2] && finished[3]) return false;
    return true;
  }, 20000000);
  out_s = std::chrono::duration<double>(std::chrono::steady_clock::now() - t0).count();
  wall_cyc = cycle;
  QuadResult res{};
  for (int i = 0; i < 4; ++i) { res.cyc[i] = final_cycle[i]; res.ret[i] = retired[i]; }
  res.ok = !bad_trap && finished[0] && finished[1] && finished[2] && finished[3]
        && last_a1[0] == 1 && last_a1[1] == 1 && last_a1[2] == 1 && last_a1[3] == 1;
  return res;
}
"#;

    let wrap_qb1 = r#"#include <memory>
#include "qb1.hpp"
#include "quad_common.hpp"
QuadResult run_qb1(const std::vector<uint8_t>& img, uint32_t thr, uint64_t& wall_cyc, double& out_s) {
  return run_quad_boom_sim<Qb1>(img, thr, wall_cyc, out_s);
}
"#;
    let wrap_qb2 = r#"#include <memory>
#include "qb2.hpp"
#include "quad_common.hpp"
QuadResult run_qb2(const std::vector<uint8_t>& img, uint32_t thr, uint64_t& wall_cyc, double& out_s) {
  return run_quad_boom_sim<Qb2>(img, thr, wall_cyc, out_s);
}
"#;
    let wrap_qb4 = r#"#include <memory>
#include "qb4.hpp"
#include "quad_common.hpp"
QuadResult run_qb4(const std::vector<uint8_t>& img, uint32_t thr, uint64_t& wall_cyc, double& out_s) {
  return run_quad_boom_sim<Qb4>(img, thr, wall_cyc, out_s);
}
"#;
    let main_qb = r#"#include <algorithm>
#include <cstdint>
#include <cstdio>
#include <fstream>
#include <vector>

struct QuadResult {
  uint64_t cyc[4] = {};
  uint64_t ret[4] = {};
  bool ok = false;
};
QuadResult run_qb1(const std::vector<uint8_t>& img, uint32_t thr, uint64_t& wall_cyc, double& out_s);
QuadResult run_qb2(const std::vector<uint8_t>& img, uint32_t thr, uint64_t& wall_cyc, double& out_s);
QuadResult run_qb4(const std::vector<uint8_t>& img, uint32_t thr, uint64_t& wall_cyc, double& out_s);

int main(int argc, char** argv) {
  std::vector<uint8_t> img(0x40000, 0);
  std::ifstream pf(argv[1], std::ios::binary);
  pf.read(reinterpret_cast<char*>(img.data()), img.size());
  std::vector<double> t1, t2_1t, t2, t4_1t, t4;
  QuadResult ref{};
  uint64_t ref_wall = 0;

  for (int r = 0; r < 6; ++r) {
    double d1=0, d2_1=0, d2=0, d4_1=0, d4=0;
    uint64_t w1=0, w2_1=0, w2=0, w4_1=0, w4=0;
    QuadResult q1{}, q2_1{}, q2{}, q4_1{}, q4{};
    if (r % 2 == 0) {
      q1   = run_qb1(img, 0u, w1, d1);
      q2_1 = run_qb2(img, 1u, w2_1, d2_1);
      q2   = run_qb2(img, 2u, w2, d2);
      q4_1 = run_qb4(img, 1u, w4_1, d4_1);
      q4   = run_qb4(img, 4u, w4, d4);
    } else {
      q4   = run_qb4(img, 4u, w4, d4);
      q4_1 = run_qb4(img, 1u, w4_1, d4_1);
      q2   = run_qb2(img, 2u, w2, d2);
      q2_1 = run_qb2(img, 1u, w2_1, d2_1);
      q1   = run_qb1(img, 0u, w1, d1);
    }
    auto same = [&](const QuadResult& a, const QuadResult& b) {
      for (int i = 0; i < 4; ++i) if (a.cyc[i] != b.cyc[i] || a.ret[i] != b.ret[i]) return false;
      return true;
    };
    if (!q1.ok || !q2_1.ok || !q2.ok || !q4_1.ok || !q4.ok
        || w1 != w2_1 || w1 != w2 || w1 != w4_1 || w1 != w4
        || !same(q1, q2_1) || !same(q1, q2) || !same(q1, q4_1) || !same(q1, q4)) {
      std::fprintf(stderr, "QuadBoomChip mismatch ok=(%d,%d,%d,%d,%d) wall=(%llu,%llu,%llu,%llu,%llu)\n",
                   (int)q1.ok, (int)q2_1.ok, (int)q2.ok, (int)q4_1.ok, (int)q4.ok,
                   (unsigned long long)w1, (unsigned long long)w2_1, (unsigned long long)w2,
                   (unsigned long long)w4_1, (unsigned long long)w4);
      return 1;
    }
    ref = q1; ref_wall = w1;
    if (r > 0) { t1.push_back(d1); t2_1t.push_back(d2_1); t2.push_back(d2); t4_1t.push_back(d4_1); t4.push_back(d4); }
  }
  std::sort(t1.begin(), t1.end()); std::sort(t2_1t.begin(), t2_1t.end()); std::sort(t2.begin(), t2.end());
  std::sort(t4_1t.begin(), t4_1t.end()); std::sort(t4.begin(), t4.end());
  double m1 = t1[2], m2_1 = t2_1t[2], m2 = t2[2], m4_1 = t4_1t[2], m4 = t4[2];
  uint64_t tot_ret = ref.ret[0] + ref.ret[1] + ref.ret[2] + ref.ret[3];
  std::printf("  QuadBoomChip (wall=%llu cyc, ret=%llu): T=1 %6.1f kcyc/s (%.2f M tile-cyc/s) | K=2@1T %6.1f (%.2fx) | T=2 %6.1f (%.2fx) | K=4@1T %6.1f (%.2fx) | T=4 %6.1f (%.2fx, %.2f M tile-cyc/s)\n",
              (unsigned long long)ref_wall, (unsigned long long)tot_ret,
              (ref_wall / m1) / 1e3, (4.0 * ref_wall / m1) / 1e6,
              (ref_wall / m2_1) / 1e3, m1 / m2_1,
              (ref_wall / m2) / 1e3, m1 / m2,
              (ref_wall / m4_1) / 1e3, m1 / m4_1,
              (ref_wall / m4) / 1e3, m1 / m4, (4.0 * ref_wall / m4) / 1e6);
  std::printf("    Per-tile cyc=(%llu,%llu,%llu,%llu) ret=(%llu,%llu,%llu,%llu)\n",
              (unsigned long long)ref.cyc[0], (unsigned long long)ref.cyc[1],
              (unsigned long long)ref.cyc[2], (unsigned long long)ref.cyc[3],
              (unsigned long long)ref.ret[0], (unsigned long long)ref.ret[1],
              (unsigned long long)ref.ret[2], (unsigned long long)ref.ret[3]);
  return 0;
}
"#;

    let out_qb = build_and_run_cpp_multi_tu(
        "axis4_quad_boom",
        &[
            ("qb1.hpp", &hq1),
            ("qb2.hpp", &hq2),
            ("qb4.hpp", &hq4),
            ("quad_common.hpp", quad_common),
        ],
        &[
            ("qb1_wrap.cpp", wrap_qb1),
            ("qb2_wrap.cpp", wrap_qb2),
            ("qb4_wrap.cpp", wrap_qb4),
            ("main.cpp", main_qb),
        ],
        &[bin_path.to_str().unwrap()],
    );
    print!("{out_qb}");
}

fn main() {
    print_host_info();
    bench_open_loop_axis();
    bench_multi_clock_axis();
    bench_swarm_axis();
    bench_repcut_axis();
}
