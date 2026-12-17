//! GPU vs CPU (`neo-sim`) and Verilator benchmark suite for `--format sim-gpu`.
//!
//! Run standard benchmarks:
//!   cargo run --release -p neo-sim --example bench_gpu
//! Run with controlled ablation sweeps (`--ablate` or `NEO_GPU_ABLATE=1`):
//!   cargo run --release -p neo-sim --example bench_gpu -- --ablate

use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use neo_check::check_program;
use neo_diag::DiagnosticFormatter;
use neo_elab::elaborate;
use neo_ir::{IrDesign, verify_design};
use neo_sim::{
    GpuSimOptions, SimOptions, emit_gpu_sim_with_report, emit_sim_with_report,
};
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
        let path = std::env::temp_dir().join(format!("neo_bench_gpu_{prefix}_{pid}_{id}"));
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
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

fn boom_neo_root() -> Option<PathBuf> {
    let p = repo_root().parent()?.join("boom-neo");
    if p.join("src/cached.neo").is_file() && p.join("src/soc.neo").is_file() {
        Some(p)
    } else {
        None
    }
}

fn elaborate_source(src: &str) -> IrDesign {
    let provider = MemorySourceProvider::new().with_file("/proj/src/main.neo", src);
    let mut ws = Workspace::new();
    let prog = ws
        .load_program(
            Path::new("/proj/src/main.neo"),
            Path::new("/proj/src"),
            &provider,
        )
        .unwrap_or_else(|e| panic!("load failed: {e:?}"));
    let checked = check_program(&prog);
    if checked.has_errors() {
        let fmt = DiagnosticFormatter::new(false);
        panic!(
            "check errors:\n{}",
            fmt.format_all(&checked.diagnostics, ws.source_db())
        );
    }
    let res = elaborate(&prog, &checked);
    let design = res.design.unwrap_or_else(|| {
        let fmt = DiagnosticFormatter::new(false);
        panic!(
            "elab errors:\n{}",
            fmt.format_all(&res.diagnostics, ws.source_db())
        );
    });
    verify_design(&design).unwrap_or_else(|e| panic!("IR verify error: {e:?}"));
    design
}

fn elaborate_file(path: &Path, root: Option<&Path>) -> IrDesign {
    let abs = path.canonicalize().expect("canonicalize entry path");
    let root_dir = root
        .map(|r| r.canonicalize().expect("canonicalize root"))
        .unwrap_or_else(|| abs.parent().unwrap().to_path_buf());
    let provider = PhysicalSourceProvider::new();
    let mut ws = Workspace::new();
    let prog = ws
        .load_program(&abs, &root_dir, &provider)
        .unwrap_or_else(|e| panic!("load failed: {e:?}"));
    let checked = check_program(&prog);
    if checked.has_errors() {
        let fmt = DiagnosticFormatter::new(false);
        panic!(
            "check errors:\n{}",
            fmt.format_all(&checked.diagnostics, ws.source_db())
        );
    }
    let res = elaborate(&prog, &checked);
    let design = res.design.unwrap_or_else(|| {
        let fmt = DiagnosticFormatter::new(false);
        panic!(
            "elab errors:\n{}",
            fmt.format_all(&res.diagnostics, ws.source_db())
        );
    });
    verify_design(&design).unwrap_or_else(|e| panic!("IR verify error: {e:?}"));
    design
}

fn clang_ptx_compile(dir: &Path, src_path: &Path, ptx_path: &Path) -> f64 {
    let t0 = Instant::now();
    let out = Command::new("clang-22")
        .current_dir(dir)
        .args([
            "-x",
            "c++",
            "-std=c++20",
            "-ffreestanding",
            "-fno-exceptions",
            "-fno-rtti",
            "--target=nvptx64-nvidia-cuda",
            "-march=sm_120",
            "-Xclang",
            "-target-feature",
            "-Xclang",
            "+ptx87",
            "-O3",
            "-S",
            src_path.to_str().unwrap(),
            "-o",
            ptx_path.to_str().unwrap(),
        ])
        .output()
        .expect("spawn clang-22");
    if !out.status.success() {
        panic!(
            "clang-22 NVPTX failed for {}:\n{}",
            src_path.display(),
            String::from_utf8_lossy(&out.stderr)
        );
    }
    t0.elapsed().as_secs_f64()
}

fn clang_host_compile(dir: &Path, sources: &[&Path], exe_name: &str) -> PathBuf {
    let exe_path = dir.join(exe_name);
    let mut cmd = Command::new("clang++-22");
    cmd.current_dir(dir).args([
        "-std=c++20",
        "-O3",
        "-march=native",
        "-DNDEBUG",
        "-I",
        dir.to_str().unwrap(),
    ]);
    for s in sources {
        cmd.arg(s.to_str().unwrap());
    }
    cmd.args(["-lpthread", "-ldl", "-o", exe_path.to_str().unwrap()]);
    let out = cmd.output().expect("spawn clang++-22");
    if !out.status.success() {
        panic!(
            "clang++-22 failed:\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    exe_path
}

fn run_bin_capture(dir: &Path, exe: &Path, args: &[&str]) -> String {
    let out = Command::new(exe)
        .current_dir(dir)
        .args(args)
        .output()
        .expect("run binary");
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    if !out.status.success() {
        panic!(
            "{} failed ({:?}):\nstdout:\n{stdout}\nstderr:\n{stderr}",
            exe.display(),
            out.status.code()
        );
    }
    stdout
}

fn run_bin_live(dir: &Path, exe: &Path, args: &[&str]) {
    let status = Command::new(exe)
        .current_dir(dir)
        .args(args)
        .status()
        .expect("run binary");
    if !status.success() {
        panic!("{} failed ({:?})", exe.display(), status.code());
    }
}

fn assemble_riscv_asm(
    out_dir: &Path,
    boom_root: &Path,
    asm_rel: &str,
    name: &str,
    outer: u32,
    checksum: &str,
) -> PathBuf {
    let obj = out_dir.join(format!("{name}.o"));
    let elf = out_dir.join(format!("{name}.elf"));
    let bin = out_dir.join(format!("{name}.bin"));
    let asm_path = boom_root.join(asm_rel);
    let ld_path = boom_root.join("bench/link.ld");

    let c1 = Command::new("clang-22")
        .args([
            "--target=riscv64-unknown-elf",
            "-march=rv64imac",
            "-mabi=lp64",
            "-x",
            "assembler-with-cpp",
            &format!("-DOUTER={outer}"),
            &format!("-DFINAL_CHECKSUM={checksum}"),
            "-c",
            asm_path.to_str().unwrap(),
            "-o",
            obj.to_str().unwrap(),
        ])
        .output()
        .expect("clang-22 riscv64");
    assert!(c1.status.success(), "{}", String::from_utf8_lossy(&c1.stderr));
    let c2 = Command::new("ld.lld-22")
        .args(["-T", ld_path.to_str().unwrap(), obj.to_str().unwrap(), "-o", elf.to_str().unwrap()])
        .output()
        .expect("ld.lld-22");
    assert!(c2.status.success(), "{}", String::from_utf8_lossy(&c2.stderr));
    let c3 = Command::new("llvm-objcopy-22")
        .args(["-O", "binary", elf.to_str().unwrap(), bin.to_str().unwrap()])
        .output()
        .expect("llvm-objcopy-22");
    assert!(c3.status.success(), "{}", String::from_utf8_lossy(&c3.stderr));
    bin
}

fn bench_open_loop() {
    println!("================================================================");
    println!("1. OpenLoopVectorized Time-Parallel Batch Benchmarks");
    println!("================================================================");

    let deep16_src = r#"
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

@top module DeepPipe16(t: Timing) {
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

    let wide256_src = r#"
module WideStage(k: UInt, t: Timing)
where k < 64 {
  input x(t): Int(256);
  output reg y(t + 1): Int(256);
} {
  seq t.clock {
    y = x + (0x9e3779b9.toInt(256) ^ (k + 1).toInt(256));
  }
}

@top module WidePipe16(t: Timing) {
  input a(t): Int(256);
  input b(t): Int(256);
  output y(t + 16): Int(256);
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
    s0.x = a ^ b;
    s1.x = s0.y; s2.x = s1.y; s3.x = s2.y; s4.x = s3.y;
    s5.x = s4.y; s6.x = s5.y; s7.x = s6.y; s8.x = s7.y;
    s9.x = s8.y; s10.x = s9.y; s11.x = s10.y; s12.x = s11.y;
    s13.x = s12.y; s14.x = s13.y; s15.x = s14.y;
    y = s15.y;
  }
}
"#;

    // 1A: DeepPipe16
    {
        let design = elaborate_source(deep16_src);
        let dir = TempDir::new("ol_deep16");
        let (cpu_cpp, _) = emit_sim_with_report(&design, &SimOptions::default()).unwrap();
        let (gpu_hpp, _) = emit_gpu_sim_with_report(&design, &GpuSimOptions::default()).unwrap();
        fs::write(dir.path().join("DeepPipe16.sim.hpp"), &cpu_cpp).unwrap();
        fs::write(dir.path().join("DeepPipe16.gpu.hpp"), &gpu_hpp).unwrap();
        let ptx_unit = dir.path().join("ptx.cpp");
        fs::write(&ptx_unit, "#include \"DeepPipe16.gpu.hpp\"\n").unwrap();
        let ptx = dir.path().join("DeepPipe16.ptx");
        clang_ptx_compile(dir.path(), &ptx_unit, &ptx);

        let gpu_bench = format!(
            r#"
#define NEO_GPU_HOST_DRIVER
#include "DeepPipe16.gpu.hpp"
#include <algorithm>
#include <chrono>
#include <cstdio>
#include <fstream>
#include <vector>

extern "C" void run_ol_cpu_deep16(const uint32_t*, const uint32_t*, uint32_t*, uint32_t*, size_t, double*);

int main() {{
  neo_gpu::CudaDriver drv; drv.init();
  std::ifstream pf("{}");
  std::string ptx((std::istreambuf_iterator<char>(pf)), {{}});
  neo_gpu::CudaModule mod; mod.load_ptx(&drv, ptx);
  void* fn_drain = mod.get_function("neo_gpu_batch_open_loop_t_clk_soa_drain");
  void* fn_map   = mod.get_function("neo_gpu_batch_open_loop_t_clk_soa_map");
  void* fn_ref   = mod.get_function("neo_gpu_batch_open_loop_t_clk_soa_refill");

  for (size_t n : {{size_t(1) << 20, size_t(1) << 24}}) {{
    neo_gpu::DeepPipe16GpuSimRunner runner(drv, mod, 1);
    runner.init();
    std::vector<uint32_t> h_a(n), h_b(n), h_ox(n), h_oy(n), ref_ox(n), ref_oy(n);
    uint64_t rng = 0xdeadbeefcafebabeULL;
    for (size_t i = 0; i < n; ++i) {{
      rng = rng * 6364136223846793005ULL + 1442695040888963407ULL;
      h_a[i] = uint32_t(rng);
      h_b[i] = uint32_t(rng >> 32);
    }}
    double cpu_ms = 0.0;
    run_ol_cpu_deep16(h_a.data(), h_b.data(), ref_ox.data(), ref_oy.data(), n, &cpu_ms);

    neo_gpu::DeviceBuffer d_a, d_b, d_ox, d_oy;
    d_a.alloc(&drv, n * 4); d_b.alloc(&drv, n * 4);
    d_ox.alloc(&drv, n * 4); d_oy.alloc(&drv, n * 4);
    d_a.upload(h_a.data(), n * 4); d_b.upload(h_b.data(), n * 4);
    uint64_t pa = d_a.ptr(), pb = d_b.ptr(), pox = d_ox.ptr(), poy = d_oy.ptr(), pt = runner.tiles.ptr();
    uint64_t main_n = n - 15, n64 = n;
    void* a_dr[] = {{&pt, &pox, &poy}};
    void* a_mp[] = {{&pa, &pb, &pox, &poy, &main_n}};
    void* a_rf[] = {{&pt, &pa, &pb, &n64}};

    auto launch3 = [&]() {{
      drv.launch(fn_drain, 1, 1, 1, 64, 1, 1, 0, nullptr, a_dr);
      drv.launch(fn_map, uint32_t((main_n + 255) / 256), 1, 1, 256, 1, 1, 0, nullptr, a_mp);
      drv.launch(fn_ref, 1, 1, 1, 64, 1, 1, 0, nullptr, a_rf);
      drv.sync();
    }};
    // Verify correctness first from fresh init!
    launch3();
    d_ox.download(h_ox.data(), n * 4);
    d_oy.download(h_oy.data(), n * 4);
    for (size_t i = 0; i < n; ++i) {{
      if (h_ox[i] != ref_ox[i] || h_oy[i] != ref_oy[i]) {{
        std::fprintf(stderr, "DeepPipe16 mismatch at %zu!\n", i); return 1;
      }}
    }}

    // Device-resident timing (median of 7)
    std::vector<double> dev_s, e2e_s;
    for (int r = 0; r < 8; ++r) {{
      auto t0 = std::chrono::steady_clock::now();
      launch3();
      double dt = std::chrono::duration<double>(std::chrono::steady_clock::now() - t0).count();
      if (r > 0) dev_s.push_back(dt);

      auto t1 = std::chrono::steady_clock::now();
      d_a.upload(h_a.data(), n * 4); d_b.upload(h_b.data(), n * 4);
      launch3();
      d_ox.download(h_ox.data(), n * 4); d_oy.download(h_oy.data(), n * 4);
      double et = std::chrono::duration<double>(std::chrono::steady_clock::now() - t1).count();
      if (r > 0) e2e_s.push_back(et);
    }}
    std::sort(dev_s.begin(), dev_s.end());
    std::sort(e2e_s.begin(), e2e_s.end());
    double dev_mcyc = n / dev_s[3] / 1e6;
    double e2e_mcyc = n / e2e_s[3] / 1e6;
    double cpu_mcyc = n / (cpu_ms * 1e-3) / 1e6;
    double bytes_per_cyc = 16.0; // 2x4B in + 2x4B out
    std::printf("  DeepPipe16 (N=%zu): CPU=%.2f Mcyc/s | GPU-dev=%.2f Mcyc/s (%.1f GB/s, %.1fx) | GPU-e2e=%.2f Mcyc/s (%.1fx)\n",
                n, cpu_mcyc, dev_mcyc, dev_mcyc * bytes_per_cyc / 1e3, dev_mcyc / cpu_mcyc, e2e_mcyc, e2e_mcyc / cpu_mcyc);
  }}
  return 0;
}}
"#,
            ptx.display()
        );
        let cpu_bench = r#"
#include "DeepPipe16.sim.hpp"
#include <algorithm>
#include <chrono>
#include <vector>
extern "C" void run_ol_cpu_deep16(const uint32_t* a, const uint32_t* b, uint32_t* ox, uint32_t* oy, size_t n, double* ms_out) {
  std::vector<double> ts;
  for (int r = 0; r < 5; ++r) {
    DeepPipe16Sim s;
    auto t0 = std::chrono::steady_clock::now();
    s.step_batch_soa(a, b, ox, oy, n);
    double dt = std::chrono::duration<double, std::milli>(std::chrono::steady_clock::now() - t0).count();
    if (r > 0) ts.push_back(dt);
  }
  std::sort(ts.begin(), ts.end());
  *ms_out = ts[1];
  DeepPipe16Sim s;
  s.step_batch_soa(a, b, ox, oy, n);
}
"#;
        let g_p = dir.path().join("g.cpp");
        let c_p = dir.path().join("c.cpp");
        fs::write(&g_p, gpu_bench).unwrap();
        fs::write(&c_p, cpu_bench).unwrap();
        let exe = clang_host_compile(dir.path(), &[&g_p, &c_p], "bench_deep16");
        run_bin_live(dir.path(), &exe, &[]);
    }

    // 1B: WidePipe16 (256-bit)
    {
        let design = elaborate_source(wide256_src);
        let dir = TempDir::new("ol_wide16");
        let (cpu_cpp, _) = emit_sim_with_report(&design, &SimOptions::default()).unwrap();
        let (gpu_hpp, _) = emit_gpu_sim_with_report(&design, &GpuSimOptions::default()).unwrap();
        fs::write(dir.path().join("WidePipe16.sim.hpp"), &cpu_cpp).unwrap();
        fs::write(dir.path().join("WidePipe16.gpu.hpp"), &gpu_hpp).unwrap();
        let ptx_unit = dir.path().join("ptx.cpp");
        fs::write(&ptx_unit, "#include \"WidePipe16.gpu.hpp\"\n").unwrap();
        let ptx = dir.path().join("WidePipe16.ptx");
        clang_ptx_compile(dir.path(), &ptx_unit, &ptx);

        let gpu_bench = format!(
            r#"
#define NEO_GPU_HOST_DRIVER
#include "WidePipe16.gpu.hpp"
#include <algorithm>
#include <chrono>
#include <cstdio>
#include <fstream>
#include <vector>

extern "C" void run_ol_cpu_wide16(const uint64_t*, const uint64_t*, uint64_t*, size_t, double*);

int main() {{
  neo_gpu::CudaDriver drv; drv.init();
  std::ifstream pf("{}");
  std::string ptx((std::istreambuf_iterator<char>(pf)), {{}});
  neo_gpu::CudaModule mod; mod.load_ptx(&drv, ptx);
  void* fn_drain = mod.get_function("neo_gpu_batch_open_loop_t_clk_soa_drain");
  void* fn_map   = mod.get_function("neo_gpu_batch_open_loop_t_clk_soa_map");
  void* fn_ref   = mod.get_function("neo_gpu_batch_open_loop_t_clk_soa_refill");

  for (size_t n : {{size_t(1) << 20, size_t(1) << 22}}) {{
    neo_gpu::WidePipe16GpuSimRunner runner(drv, mod, 1);
    runner.init();
    std::vector<uint64_t> flat_a(n * 4), flat_b(n * 4), ref_y(n * 4);
    uint64_t rng = 0x987654321abcdef0ULL;
    for (size_t i = 0; i < n * 4; ++i) {{
      rng = rng * 6364136223846793005ULL + 1442695040888963407ULL;
      flat_a[i] = rng; flat_b[i] = rng ^ 0xA5A5A5A5A5A5A5A5ULL;
    }}
    double cpu_ms = 0.0;
    run_ol_cpu_wide16(flat_a.data(), flat_b.data(), ref_y.data(), n, &cpu_ms);

    using BV = neo_sim::BitVec<256>;
    std::vector<BV> h_a(n), h_b(n), h_y(n);
    for (size_t i = 0; i < n; ++i) {{
      h_a[i] = BV::from_words({{flat_a[4*i], flat_a[4*i+1], flat_a[4*i+2], flat_a[4*i+3]}});
      h_b[i] = BV::from_words({{flat_b[4*i], flat_b[4*i+1], flat_b[4*i+2], flat_b[4*i+3]}});
    }}
    neo_gpu::DeviceBuffer d_a, d_b, d_y;
    d_a.alloc(&drv, n * sizeof(BV)); d_b.alloc(&drv, n * sizeof(BV)); d_y.alloc(&drv, n * sizeof(BV));
    d_a.upload(h_a.data(), n * sizeof(BV)); d_b.upload(h_b.data(), n * sizeof(BV));
    uint64_t pa = d_a.ptr(), pb = d_b.ptr(), py = d_y.ptr(), pt = runner.tiles.ptr();
    uint64_t main_n = n - 15, n64 = n;
    void* a_dr[] = {{&pt, &py}};
    void* a_mp[] = {{&pa, &pb, &py, &main_n}};
    void* a_rf[] = {{&pt, &pa, &pb, &n64}};
    auto launch3 = [&]() {{
      drv.launch(fn_drain, 1, 1, 1, 64, 1, 1, 0, nullptr, a_dr);
      drv.launch(fn_map, uint32_t((main_n + 255) / 256), 1, 1, 256, 1, 1, 0, nullptr, a_mp);
      drv.launch(fn_ref, 1, 1, 1, 64, 1, 1, 0, nullptr, a_rf);
      drv.sync();
    }};
    launch3();
    d_y.download(h_y.data(), n * sizeof(BV));
    for (size_t i = 0; i < n; ++i) {{
      for (size_t w = 0; w < 4; ++w) {{
        if (h_y[i].word64(w) != ref_y[4*i + w]) {{
          std::fprintf(stderr, "WidePipe16 mismatch at %zu word %zu\n", i, w); return 1;
        }}
      }}
    }}
    std::vector<double> dev_s, e2e_s;
    for (int r = 0; r < 8; ++r) {{
      auto t0 = std::chrono::steady_clock::now(); launch3();
      double dt = std::chrono::duration<double>(std::chrono::steady_clock::now() - t0).count();
      if (r > 0) dev_s.push_back(dt);
      auto t1 = std::chrono::steady_clock::now();
      d_a.upload(h_a.data(), n * sizeof(BV)); d_b.upload(h_b.data(), n * sizeof(BV));
      launch3(); d_y.download(h_y.data(), n * sizeof(BV));
      double et = std::chrono::duration<double>(std::chrono::steady_clock::now() - t1).count();
      if (r > 0) e2e_s.push_back(et);
    }}
    std::sort(dev_s.begin(), dev_s.end()); std::sort(e2e_s.begin(), e2e_s.end());
    double dev_mcyc = n / dev_s[3] / 1e6;
    double e2e_mcyc = n / e2e_s[3] / 1e6;
    double cpu_mcyc = n / (cpu_ms * 1e-3) / 1e6;
    double bytes_per_cyc = 96.0; // 2x32B in + 32B out
    std::printf("  WidePipe16 (256b, N=%zu): CPU=%.2f Mcyc/s | GPU-dev=%.2f Mcyc/s (%.1f GB/s, %.1fx) | GPU-e2e=%.2f Mcyc/s (%.1fx)\n",
                n, cpu_mcyc, dev_mcyc, dev_mcyc * bytes_per_cyc / 1e3, dev_mcyc / cpu_mcyc, e2e_mcyc, e2e_mcyc / cpu_mcyc);
  }}
  return 0;
}}
"#,
            ptx.display()
        );
        let cpu_bench = r#"
#include "WidePipe16.sim.hpp"
#include <algorithm>
#include <chrono>
#include <vector>
extern "C" void run_ol_cpu_wide16(const uint64_t* fa, const uint64_t* fb, uint64_t* fy, size_t n, double* ms_out) {
  using BV = neo_sim::BitVec<256>;
  std::vector<BV> a(n), b(n), y(n);
  for (size_t i = 0; i < n; ++i) {
    a[i] = BV::from_words({fa[4*i], fa[4*i+1], fa[4*i+2], fa[4*i+3]});
    b[i] = BV::from_words({fb[4*i], fb[4*i+1], fb[4*i+2], fb[4*i+3]});
  }
  std::vector<double> ts;
  for (int r = 0; r < 5; ++r) {
    WidePipe16Sim s;
    auto t0 = std::chrono::steady_clock::now();
    s.step_batch_soa(a.data(), b.data(), y.data(), n);
    double dt = std::chrono::duration<double, std::milli>(std::chrono::steady_clock::now() - t0).count();
    if (r > 0) ts.push_back(dt);
  }
  std::sort(ts.begin(), ts.end());
  *ms_out = ts[1];
  WidePipe16Sim s;
  s.step_batch_soa(a.data(), b.data(), y.data(), n);
  for (size_t i = 0; i < n; ++i) for (size_t w = 0; w < 4; ++w) fy[4*i+w] = y[i].w[w];
}
"#;
        let g_p = dir.path().join("g.cpp");
        let c_p = dir.path().join("c.cpp");
        fs::write(&g_p, gpu_bench).unwrap();
        fs::write(&c_p, cpu_bench).unwrap();
        let exe = clang_host_compile(dir.path(), &[&g_p, &c_p], "bench_wide16");
        run_bin_live(dir.path(), &exe, &[]);
    }
}

fn bench_processor() {
    println!("\n================================================================");
    println!("2. `examples/advanced/processor` Multi-Instance SIMT vs CPU");
    println!("================================================================");

    let path = repo_root().join("examples/advanced/processor/src/main.neo");
    let root = repo_root().join("examples/advanced/processor/src");
    let design = elaborate_file(&path, Some(&root));
    let dir = TempDir::new("bench_proc");
    let (cpu_cpp, _) = emit_sim_with_report(&design, &SimOptions::default()).unwrap();
    let (gpu_hpp, rep) = emit_gpu_sim_with_report(&design, &GpuSimOptions::default()).unwrap();
    fs::write(dir.path().join("Top.sim.hpp"), &cpu_cpp).unwrap();
    fs::write(dir.path().join("Top.gpu.hpp"), &gpu_hpp).unwrap();

    // Custom GPU LFSR kernel keeps instances running on device across 2000 cycles with divergent ALU streams.
    let kern_cpp = r#"
#define NEO_GPU_NO_DEFAULT_KERNELS
#include "Top.gpu.hpp"

extern "C" NEO_GPU_KERNEL void bench_proc_gpu(
    TopGpuSimWarpTile* tiles, uint64_t* hashes_out, uint32_t n_inst, uint32_t cycles) {
  uint32_t tid = neo_gpu_global_id();
  if (tid >= n_inst) return;
  TopGpuSim sim(&tiles[tid / NEO_GPU_WARP_SIZE], tid & (NEO_GPU_WARP_SIZE - 1u));
  TopGpuSim::Inputs in{};
  TopGpuSim::Outputs out{};
  sim.clk_rst = 1;
  for (int r = 0; r < 3; ++r) sim.step_clk_reset(in, out);
  sim.clk_rst = 0;

  uint32_t state = 0x9e3779b9u ^ (tid * 0x85ebca6bu + 1u);
  uint64_t hash = 0xcbf29ce484222325ULL;
  sim.run_clk(in, out, [&](const TopGpuSim::Outputs& o, TopGpuSim::Inputs& next_in) noexcept -> bool {
    state = state * 1664525u + 1013904223u;
    uint32_t op = state & 7u;
    uint32_t rd = ((state >> 3) & 31u);
    uint32_t imm = (state >> 8) & 0x3FFFu;
    next_in.fetch_valid = 1;
    next_in.insn = (op << 29) | (rd << 24) | imm;
    if (o.commit) {
      hash = (hash ^ (uint64_t(o.commit_pc) ^ (uint64_t(o.commit_data) << 32) ^ o.commit_rd)) * 0x100000001b3ULL;
    }
    return true;
  }, cycles);
  hashes_out[tid] = hash;
}
"#;
    let kern_path = dir.path().join("proc_kern.cpp");
    let ptx_path = dir.path().join("proc.ptx");
    fs::write(&kern_path, kern_cpp).unwrap();
    let ptx_s = clang_ptx_compile(dir.path(), &kern_path, &ptx_path);

    let gpu_host = format!(
        r#"
#define NEO_GPU_HOST_DRIVER
#include "Top.gpu.hpp"
#include <algorithm>
#include <chrono>
#include <cstdio>
#include <fstream>
#include <vector>

extern "C" void bench_proc_cpu(uint32_t n_inst, uint32_t cycles, uint32_t threads, uint64_t* hashes, double* sec_out);

int main() {{
  neo_gpu::CudaDriver drv; drv.init();
  std::ifstream pf("{}");
  std::string ptx((std::istreambuf_iterator<char>(pf)), {{}});
  auto tj0 = std::chrono::steady_clock::now();
  neo_gpu::CudaModule mod; mod.load_ptx(&drv, ptx);
  double jit_s = std::chrono::duration<double>(std::chrono::steady_clock::now() - tj0).count();
  void* fn = mod.get_function("bench_proc_gpu");
  auto st = mod.func_stats(fn);
  std::printf("  processor: compile=%.2fs jit=%.2fs tile=%zuB (%.2f KiB/inst) regs=%d local=%d max_blks_128=%d\n",
              {ptx_s}, jit_s, sizeof(TopGpuSimWarpTile), sizeof(TopGpuSimWarpTile)/32768.0,
              st.num_regs, st.local_bytes, mod.max_active_blocks(fn, 128));

  const uint32_t cycles = 2000;
  std::vector<uint64_t> c_h(1024), g_h(65536);
  for (uint32_t thr : {{1u, 16u, 24u}}) {{
    uint32_t cn = (thr == 1u) ? 64u : 512u;
    double csec = 0;
    bench_proc_cpu(cn, cycles, thr, c_h.data(), &csec);
    std::printf("  CPU (%2u threads, N=%3u): %.2f Mcyc/s\n", thr, cn, (double(cn)*cycles)/csec/1e6);
  }}

  // Check correctness at N=1024 vs CPU!
  std::vector<uint64_t> ref_h(1024);
  double dummy = 0;
  bench_proc_cpu(1024, cycles, 16, ref_h.data(), &dummy);

  for (uint32_t n_inst : {{32u, 256u, 1024u, 4096u, 16384u, 65536u}}) {{
    neo_gpu::TopGpuSimRunner runner(drv, mod, n_inst);
    runner.init();
    neo_gpu::DeviceBuffer d_h; d_h.alloc(&drv, n_inst * 8);
    uint64_t pt = runner.tiles.ptr(), ph = d_h.ptr();
    uint32_t n = n_inst, c = cycles;
    void* args[] = {{&pt, &ph, &n, &c}};
    std::vector<double> ts;
    for (int r = 0; r < 5; ++r) {{
      runner.init();
      drv.sync();
      auto t0 = std::chrono::steady_clock::now();
      drv.launch(fn, (n_inst + 127) / 128, 1, 1, 128, 1, 1, 0, nullptr, args);
      drv.sync();
      double dt = std::chrono::duration<double>(std::chrono::steady_clock::now() - t0).count();
      if (r == 0 && n_inst == 1024u) {{
        d_h.download(g_h.data(), n_inst * 8);
        for (uint32_t t = 0; t < n_inst; ++t) {{
          if (g_h[t] != ref_h[t]) {{ std::fprintf(stderr, "proc mismatch at %u\n", t); return 1; }}
        }}
      }}
      if (r > 0) ts.push_back(dt);
    }}
    std::sort(ts.begin(), ts.end());
    double mcyc = (double(n_inst) * cycles) / ts[1] / 1e6;
    std::printf("  GPU (N=%5u, 2000 cyc): %.2f Mcyc/s (%.3f ms)\n", n_inst, mcyc, ts[1]*1e3);
  }}
  return 0;
}}
"#,
        ptx_path.display()
    );
    let cpu_host = r#"
#include "Top.sim.hpp"
#include <algorithm>
#include <chrono>
#include <thread>
#include <vector>

extern "C" void bench_proc_cpu(uint32_t n_inst, uint32_t cycles, uint32_t threads, uint64_t* hashes, double* sec_out) {
  auto run_all = [&]() {
    auto worker = [&](uint32_t beg, uint32_t end) {
      for (uint32_t tid = beg; tid < end; ++tid) {
        TopSim sim;
        for (int r = 0; r < 3; ++r) sim.step_reset();
        uint32_t state = 0x9e3779b9u ^ (tid * 0x85ebca6bu + 1u);
        uint64_t hash = 0xcbf29ce484222325ULL;
        sim.run([&](const TopSim::Outputs& o, TopSim::Inputs& next_in) noexcept -> bool {
          state = state * 1664525u + 1013904223u;
          uint32_t op = state & 7u;
          uint32_t rd = ((state >> 3) & 31u);
          uint32_t imm = (state >> 8) & 0x3FFFu;
          next_in.fetch_valid = 1;
          next_in.insn = (op << 29) | (rd << 24) | imm;
          if (o.commit) {
            hash = (hash ^ (uint64_t(o.commit_pc) ^ (uint64_t(o.commit_data) << 32) ^ o.commit_rd)) * 0x100000001b3ULL;
          }
          return true;
        }, cycles);
        hashes[tid] = hash;
      }
    };
    if (threads <= 1) { worker(0, n_inst); return; }
    std::vector<std::thread> ws;
    for (uint32_t w = 0; w < threads; ++w) {
      uint32_t b = (n_inst * w) / threads;
      uint32_t e = (n_inst * (w + 1)) / threads;
      if (b < e) ws.emplace_back(worker, b, e);
    }
    for (auto& t : ws) t.join();
  };
  run_all();
  std::vector<double> ts;
  for (int r = 0; r < 3; ++r) {
    auto t0 = std::chrono::steady_clock::now();
    run_all();
    ts.push_back(std::chrono::duration<double>(std::chrono::steady_clock::now() - t0).count());
  }
  std::sort(ts.begin(), ts.end());
  *sec_out = ts[1];
}
"#;
    let _ = rep;
    let g_p = dir.path().join("g.cpp");
    let c_p = dir.path().join("c.cpp");
    fs::write(&g_p, gpu_host).unwrap();
    fs::write(&c_p, cpu_host).unwrap();
    let exe = clang_host_compile(dir.path(), &[&g_p, &c_p], "bench_proc");
    run_bin_live(dir.path(), &exe, &[]);
}

fn bench_boom_cached(boom_root: &Path, ablate: bool) {
    println!("\n================================================================");
    println!("3. BoomCached (cache_branch_short: 98,734 cycles, 52,216 retired)");
    println!("================================================================");

    let dir = TempDir::new("bench_boom_cached");
    let bin_path = assemble_riscv_asm(
        dir.path(),
        boom_root,
        "bench/cache_branch.S",
        "cache_branch_short",
        200,
        "0xf6d",
    );
    let design = elaborate_file(&boom_root.join("src/cached.neo"), Some(&boom_root.join("src")));
    let (cpu_cpp, _) = emit_sim_with_report(&design, &SimOptions::default()).unwrap();
    fs::write(dir.path().join("BoomCached.sim.hpp"), &cpu_cpp).unwrap();

    // 1. CPU (1, 16, 24, 32 threads) + Verilator 1c
    let sv_path = dir.path().join("BoomCached.sv");
    let sv = emit_sv(&design, &SvOptions::default());
    fs::write(&sv_path, &sv).unwrap();

    let cpu_driver = format!(
        r#"
#include "BoomCached.sim.hpp"
#include <algorithm>
#include <array>
#include <chrono>
#include <cstdio>
#include <cstring>
#include <fstream>
#include <thread>
#include <vector>

struct Flight {{ bool valid=false, write=false; uint64_t addr=0, due=0; std::array<uint64_t,8> data{{}}; }};
struct Res {{ uint64_t res, cyc, ret; }};

static Res run_cpu_one(const std::vector<uint8_t>& prog, uint32_t latency) {{
  std::vector<uint8_t> ram(0x20000, 0);
  std::memcpy(ram.data(), prog.data(), prog.size());
  BoomCachedSim core;
  core.trap_halt = 1; core.instruction_ready = 3; core.data_ready = 3;
  core.step_reset();
  std::array<std::array<Flight, 2>, 2> inflight{{}};
  uint64_t cyc = 0, ret = 0, a1 = 0, fin = 0;
  core.run([&](const BoomCachedSim::Outputs& out, BoomCachedSim::Inputs& in) noexcept -> bool {{
    ++cyc;
    for (unsigned bus = 0; bus < 2; ++bus) {{
      auto& ready = bus ? in.data_ready : in.instruction_ready;
      auto& rvalid = bus ? in.data_refill_valid : in.instruction_refill_valid;
      auto& rdata = bus ? in.data_refill_data : in.instruction_refill_data;
      ready = 0; rvalid = 0;
      for (unsigned id = 0; id < 2; ++id) {{
        Flight& f = inflight[bus][id];
        if (!f.valid) {{ ready |= 1u << id; continue; }}
        if (cyc >= f.due) {{
          rvalid |= 1u << id;
          if (!f.write) for (unsigned w = 0; w < 8; ++w) std::memcpy(&rdata.w[id * 8 + w], &ram[f.addr + w * 8], 8);
        }}
      }}
    }}
    if (out.trap) return false;
    for (unsigned bus = 0; bus < 2; ++bus) {{
      unsigned ready = bus ? in.data_ready : in.instruction_ready;
      unsigned rvalid = bus ? in.data_refill_valid : in.instruction_refill_valid;
      unsigned rready = bus ? out.data_refill_ready : out.instruction_refill_ready;
      unsigned valid = bus ? out.data_valid : out.instruction_valid;
      unsigned writing = bus ? out.data_write : out.instruction_write;
      neo_sim::u128_t addrs = bus ? out.data_addr : out.instruction_addr;
      const auto& data = bus ? out.data_data : out.instruction_data;
      for (unsigned id = 0; id < 2; ++id) {{
        unsigned mask = 1u << id; Flight& f = inflight[bus][id];
        if (rvalid & rready & mask) {{
          if (f.write) for (unsigned w = 0; w < 8; ++w) std::memcpy(&ram[f.addr + w * 8], &f.data[w], 8);
          f.valid = false;
        }}
        if (valid & ready & mask) {{
          uint64_t addr = uint64_t(addrs >> (64 * id));
          if (addr >= 0x80000000ULL) addr -= 0x80000000ULL;
          f.addr = addr; f.write = bool(writing & mask); f.valid = true; f.due = cyc + latency;
          if (f.write) for (unsigned w = 0; w < 8; ++w) f.data[w] = data.w[id * 8 + w];
        }}
      }}
    }}
    if (out.commit) {{
      ++ret;
      if (out.commit_rd == 11) a1 = out.commit_data;
      if (out.commit_insn == 0x00b53023u) {{ fin = cyc; return false; }}
    }}
    return true;
  }}, 2000000);
  return {{a1, fin, ret}};
}}

int main() {{
  std::ifstream bf("{}", std::ios::binary);
  std::vector<uint8_t> prog((std::istreambuf_iterator<char>(bf)), {{}});
  // 1-core CPU
  std::vector<double> t1;
  for (int r = 0; r < 4; ++r) {{
    auto s0 = std::chrono::steady_clock::now();
    Res res = run_cpu_one(prog, 16);
    double dt = std::chrono::duration<double>(std::chrono::steady_clock::now() - s0).count();
    if (res.res != 1 || res.cyc != 98734 || res.ret != 52216) return 2;
    if (r > 0) t1.push_back(dt);
  }}
  std::sort(t1.begin(), t1.end());
  std::printf("  CPU  1c neo-sim: %.2f Mcyc/s (%.1f ms)\n", 98734.0 / t1[1] / 1e6, t1[1]*1e3);

  for (unsigned nthr : {{16u, 24u, 32u}}) {{
    auto run_mt = [&]() {{
      std::vector<std::thread> ts;
      for (unsigned w = 0; w < nthr; ++w) ts.emplace_back([&]() {{
        Res r = run_cpu_one(prog, 16);
        if (r.res != 1 || r.cyc != 98734) std::abort();
      }});
      for (auto& t : ts) t.join();
    }};
    run_mt();
    std::vector<double> tm;
    for (int r = 0; r < 3; ++r) {{
      auto s0 = std::chrono::steady_clock::now();
      run_mt();
      tm.push_back(std::chrono::duration<double>(std::chrono::steady_clock::now() - s0).count());
    }}
    std::sort(tm.begin(), tm.end());
    std::printf("  CPU %2uc neo-sim (%2ux instances): %.2f Mcyc/s\n", nthr, nthr, (98734.0 * nthr) / tm[1] / 1e6);
  }}
  return 0;
}}
"#,
        bin_path.display()
    );
    let cpu_p = dir.path().join("cpu_bc.cpp");
    fs::write(&cpu_p, cpu_driver).unwrap();
    let cpu_exe = clang_host_compile(dir.path(), &[&cpu_p], "cpu_bc");
    run_bin_live(dir.path(), &cpu_exe, &[]);

    // Optional Verilator 1c comparison
    let v_obj = dir.path().join("ver_obj");
    let v_exe = dir.path().join("ver_bc");
    let mut v_hpp_dir = dir.path().to_path_buf();
    let _ = &mut v_hpp_dir;
    let ver_res = Command::new("verilator")
        .current_dir(dir.path())
        .args([
            "--cc",
            "--exe",
            "--build",
            "-j",
            "8",
            "-O3",
            "--x-initial",
            "0",
            "--x-assign",
            "0",
            "-Wno-DECLFILENAME",
            "--top-module",
            "BoomCached",
            "--Mdir",
            v_obj.to_str().unwrap(),
            "-CFLAGS",
            "-O3 -std=c++20 -march=native -DNDEBUG -DBOOM_VERILATOR",
            "-MAKEFLAGS",
            "CXX=g++ LINK=g++ OPT_FAST=-O3 OPT_SLOW=-O3 OPT_GLOBAL=-O3",
            sv_path.to_str().unwrap(),
            boom_root.join("bench/bench_cached.cpp").to_str().unwrap(),
            "-o",
            v_exe.to_str().unwrap(),
        ])
        .output();
    if let Ok(vo) = ver_res
        && vo.status.success()
    {
        let mut best = f64::MAX;
        for _ in 0..3 {
            let s = run_bin_capture(dir.path(), &v_exe, &[bin_path.to_str().unwrap()]);
            if let Some(sec_str) = s.split("seconds=").nth(1)
                && let Ok(sec) = sec_str.trim().parse::<f64>()
            {
                best = best.min(sec);
            }
        }
        if best < f64::MAX {
            println!(
                "  Verilator 5.020 (1c): {:.2} Mcyc/s ({:.1} ms)",
                98734.0 / best / 1e6,
                best * 1e3
            );
        }
    }

    // Helper to compile & run a BoomCached GPU config variant (`limbs_32bit`, `use_run_clk`, `warp_dram`).
    let run_gpu_cfg = |label: &str,
                       limbs_32bit: bool,
                       use_run_clk: bool,
                       warp_dram: bool,
                       ns: &[u32],
                       max_regs_list: &[i32],
                       block_list: &[u32],
                       div_ns: &[u32],
                       trials: usize| {
        let sdir = TempDir::new("bc_cfg");
        let (gpu_hpp, _) = emit_gpu_sim_with_report(
            &design,
            &GpuSimOptions {
                limbs_32bit,
                ..GpuSimOptions::default()
            },
        )
        .unwrap();
        fs::write(sdir.path().join("BoomCached.gpu.hpp"), &gpu_hpp).unwrap();

        let step_body = if use_run_clk {
            r#"
  sim.run_clk(in, _discard, [&](const BoomCachedGpuSim::Outputs& out, BoomCachedGpuSim::Inputs& next_in) noexcept -> bool {
    bool keep = step_fn(out, next_in);
    return keep;
  }, max_cycles);
"#
        } else {
            r#"
  BoomCachedGpuSim::Outputs out{};
  sim.eval_state_comb(out);
  for (uint32_t c = 0; c < max_cycles; ++c) {
    if (!step_fn(out, in)) break;
    sim.step_clk(in, out);
  }
"#
        };

        let kern = format!(
            r#"
#define NEO_GPU_NO_DEFAULT_KERNELS
#include "BoomCached.gpu.hpp"

struct Flight {{
  uint8_t valid = 0, write = 0;
  uint32_t addr = 0, due = 0;
  uint64_t data[8]{{}};
}};
struct BoomStats {{
  uint64_t guest_result = 0, cycles = 0, retired = 0, redirects = 0, replays = 0, ifills = 0, dfills = 0, dwb = 0;
  uint32_t status = 0;
}};

NEO_GPU_HD NEO_GPU_INLINE uint64_t extract_u64(neo_sim::u128_t v, unsigned id) noexcept {{
  return uint64_t(v >> (64u * id));
}}

// Ablation mode: warp_dram={wd} (1 = shared RO .text + coalesced uint64_t[WORDS][32], 0 = 128KiB/lane byte AoS)
extern "C" NEO_GPU_KERNEL void run_boom_cached_bench(
    BoomCachedGpuSimWarpTile* tiles,
    const uint64_t* ro_rom,
    uint8_t* dram_buf,
    uint32_t wr_start_word,
    uint32_t wr_words_or_stride,
    const uint32_t* latencies,
    BoomStats* stats_out,
    uint32_t n_inst,
    uint32_t max_cycles) {{
  uint32_t tid = neo_gpu_global_id();
  if (tid >= n_inst) return;
  uint32_t tile_id = tid / NEO_GPU_WARP_SIZE;
  uint32_t lane = tid & (NEO_GPU_WARP_SIZE - 1u);

  BoomCachedGpuSim sim(&tiles[tile_id], lane);
  BoomCachedGpuSim::Inputs in{{}};
  in.trap_halt = 1; in.instruction_ready = 3; in.data_ready = 3;
  BoomCachedGpuSim::Outputs _discard{{}};
  sim.clk_rst = 1;
  sim.step_clk_reset(in, _discard);
  sim.clk_rst = 0;

  uint64_t* wr_tiles = reinterpret_cast<uint64_t*>(dram_buf);
  uint8_t* aos_ram = dram_buf + size_t(tid) * wr_words_or_stride;
  const uint32_t latency = latencies[tid];
  Flight inflight[2][2]{{}};
  BoomStats st{{}};
  uint32_t cycle = 0;
  bool done = false;

  auto step_fn = [&](const BoomCachedGpuSim::Outputs& out, BoomCachedGpuSim::Inputs& next_in) noexcept -> bool {{
    uint32_t cur_cyc = ++cycle;
    for (unsigned bus = 0; bus < 2; ++bus) {{
      uint8_t ready = 0, rvalid = 0;
      auto& rdata = bus ? next_in.data_refill_data : next_in.instruction_refill_data;
      for (unsigned id = 0; id < 2; ++id) {{
        Flight& f = inflight[bus][id];
        if (!f.valid) {{ ready |= uint8_t(1u << id); continue; }}
        if (cur_cyc >= f.due) {{
          rvalid |= uint8_t(1u << id);
          if (!f.write) {{
            if ({wd}) {{
              uint32_t wbase = f.addr >> 3;
              for (unsigned w = 0; w < 8; ++w) {{
                uint32_t wi = wbase + w;
                uint64_t val = 0;
                if (wi < wr_start_word) val = ro_rom[wi];
                else if (wi - wr_start_word < wr_words_or_stride) {{
                  val = wr_tiles[(size_t(tile_id) * wr_words_or_stride + (wi - wr_start_word)) * NEO_GPU_WARP_SIZE + lane];
                }}
                rdata.set_word64(id * 8 + w, val);
              }}
            }} else {{
              const uint8_t* line = aos_ram + f.addr;
              for (unsigned w = 0; w < 8; ++w) {{
                uint64_t val = 0;
                for (unsigned b = 0; b < 8; ++b) val |= uint64_t(line[w * 8 + b]) << (8u * b);
                rdata.set_word64(id * 8 + w, val);
              }}
            }}
          }}
        }}
      }}
      if (bus) {{ next_in.data_ready = ready; next_in.data_refill_valid = rvalid; }}
      else     {{ next_in.instruction_ready = ready; next_in.instruction_refill_valid = rvalid; }}
    }}
    if (out.trap) {{ st.status = 4; return false; }}
    for (unsigned bus = 0; bus < 2; ++bus) {{
      uint8_t ready = bus ? next_in.data_ready : next_in.instruction_ready;
      uint8_t rvalid = bus ? next_in.data_refill_valid : next_in.instruction_refill_valid;
      uint8_t rready = bus ? out.data_refill_ready : out.instruction_refill_ready;
      uint8_t valid = bus ? out.data_valid : out.instruction_valid;
      uint8_t writing = bus ? out.data_write : out.instruction_write;
      neo_sim::u128_t addrs = bus ? out.data_addr : out.instruction_addr;
      const auto& data = bus ? out.data_data : out.instruction_data;
      for (unsigned id = 0; id < 2; ++id) {{
        uint8_t mask = uint8_t(1u << id);
        Flight& f = inflight[bus][id];
        if (rvalid & rready & mask) {{
          if (f.write) {{
            if ({wd}) {{
              uint32_t wbase = f.addr >> 3;
              if (wbase < wr_start_word || (wbase + 8u - wr_start_word) > wr_words_or_stride) {{ st.status = 5; return false; }}
              for (unsigned w = 0; w < 8; ++w) {{
                wr_tiles[(size_t(tile_id) * wr_words_or_stride + (wbase + w - wr_start_word)) * NEO_GPU_WARP_SIZE + lane] = f.data[w];
              }}
            }} else {{
              uint8_t* line = aos_ram + f.addr;
              for (unsigned w = 0; w < 8; ++w) {{
                uint64_t val = f.data[w];
                for (unsigned b = 0; b < 8; ++b) line[w * 8 + b] = uint8_t(val >> (8u * b));
              }}
            }}
          }}
          f.valid = 0;
        }}
        if (valid & ready & mask) {{
          uint64_t addr = extract_u64(addrs, id);
          if (addr >= 0x80000000ULL) addr -= 0x80000000ULL;
          if ((addr & 63u) || addr >= 0x20000ULL) {{ st.status = 5; return false; }}
          f.addr = uint32_t(addr); f.write = (writing & mask) != 0; f.valid = 1; f.due = cur_cyc + latency;
          if (f.write) {{ ++st.dwb; for (unsigned w = 0; w < 8; ++w) f.data[w] = data.word64(id * 8 + w); }}
          else {{ if (bus) ++st.dfills; else ++st.ifills; }}
        }}
      }}
    }}
    if (out.commit) {{
      ++st.retired;
      if (out.commit_rd == 11) st.guest_result = out.commit_data;
      if (out.commit_insn == 0x00b53023u) {{ st.cycles = cur_cyc; done = true; return false; }}
    }}
    return true;
  }};

{step_body}

  if (!done && st.status == 0) st.status = 7;
  stats_out[tid] = st;
}}
"#,
            wd = if warp_dram { 1 } else { 0 }
        );
        let kpath = sdir.path().join("kern.cpp");
        let ptx_path = sdir.path().join("kern.ptx");
        fs::write(&kpath, kern).unwrap();
        let compile_s = clang_ptx_compile(sdir.path(), &kpath, &ptx_path);

        let mut ns_str = String::new();
        for n in ns {
            let _ = write!(ns_str, "{n}u, ");
        }
        let mut mr_str = String::new();
        for m in max_regs_list {
            let _ = write!(mr_str, "{m}, ");
        }
        let mut blk_str = String::new();
        for b in block_list {
            let _ = write!(blk_str, "{b}u, ");
        }

        let mut div_str = String::new();
        for d in div_ns {
            let _ = write!(div_str, "{d}u, ");
        }
        if div_str.is_empty() {
            div_str.push_str("0u");
        }

        let host_cpp = format!(
            r#"
#define NEO_GPU_HOST_DRIVER
#include "BoomCached.gpu.hpp"
#include <algorithm>
#include <chrono>
#include <cstdio>
#include <cstring>
#include <fstream>
#include <vector>

struct BoomStats {{
  uint64_t guest_result, cycles, retired, redirects, replays, ifills, dfills, dwb;
  uint32_t status;
}};

int main() {{
  std::setvbuf(stdout, nullptr, _IONBF, 0);
  neo_gpu::CudaDriver drv; drv.init();
  std::ifstream pf("{}");
  std::string ptx((std::istreambuf_iterator<char>(pf)), {{}});
  std::ifstream bf("{}");
  std::vector<uint8_t> prog((std::istreambuf_iterator<char>(bf)), {{}});

  constexpr uint32_t WR_START_BYTE = 0x1000u;
  constexpr uint32_t WR_START_WORD = WR_START_BYTE / 8u;
  constexpr uint32_t WR_WORDS = 5120u; // 40 KiB/inst writable [0x1000 .. 0xb000)
  constexpr uint32_t AOS_STRIDE = 0x20000u; // 128 KiB/inst AoS
  const bool warp_dram = {};
  const int has_div = {};
  const int trials = {};

  std::vector<uint64_t> h_rom(WR_START_WORD, 0);
  size_t rom_copy = std::min<size_t>(prog.size(), WR_START_BYTE);
  std::memcpy(h_rom.data(), prog.data(), rom_copy);
  neo_gpu::DeviceBuffer d_rom;
  d_rom.alloc(&drv, h_rom.size() * 8);
  d_rom.upload(h_rom.data(), h_rom.size() * 8);

  const int max_regs_arr[] = {{ {mr_str} }};
  const uint32_t blocks_arr[] = {{ {blk_str} }};
  const uint32_t ns_arr[] = {{ {ns_str} }};
  const uint32_t div_arr[] = {{ {div_str} }};

  for (int mr : max_regs_arr) {{
    neo_gpu::CudaModule mod;
    auto tj0 = std::chrono::steady_clock::now();
    mod.load_ptx(&drv, ptx, mr);
    double jit_s = std::chrono::duration<double>(std::chrono::steady_clock::now() - tj0).count();
    void* fn_bench = mod.get_function("run_boom_cached_bench");
    auto st = mod.func_stats(fn_bench);
    std::printf("  [{label} mr=%d] compile=%.2fs jit=%.2fs ptx=%.2fMiB tile=%zuB (%.2fKiB/i) regs=%d local=%d blks128=%d blks64=%d\n",
                mr, {compile_s}, jit_s, ptx.size() / 1048576.0,
                sizeof(BoomCachedGpuSimWarpTile), sizeof(BoomCachedGpuSimWarpTile)/32768.0,
                st.num_regs, st.local_bytes, mod.max_active_blocks(fn_bench, 128), mod.max_active_blocks(fn_bench, 64));

    for (uint32_t block : blocks_arr) {{
      for (uint32_t n_inst : ns_arr) {{
        bool want_div = false;
        if (has_div) {{
          for (uint32_t d : div_arr) if (d == n_inst) want_div = true;
        }}
        for (int div_mode = 0; div_mode <= (want_div ? 1 : 0); ++div_mode) {{
          neo_gpu::BoomCachedGpuSimRunner runner(drv, mod, n_inst);
          size_t n_tiles = (size_t(n_inst) + NEO_GPU_WARP_SIZE - 1) / NEO_GPU_WARP_SIZE;
          size_t dram_bytes = warp_dram ? (n_tiles * WR_WORDS * NEO_GPU_WARP_SIZE * 8ULL)
                                        : (size_t(n_inst) * AOS_STRIDE);
          neo_gpu::DeviceBuffer d_dram, d_lat, d_stats;
          d_dram.alloc(&drv, dram_bytes);
          d_lat.alloc(&drv, n_inst * 4);
          d_stats.alloc(&drv, n_inst * sizeof(BoomStats));

          std::vector<uint32_t> h_lat(n_inst);
          for (uint32_t t = 0; t < n_inst; ++t) h_lat[t] = div_mode ? (8u + (t % 25u)) : 16u;
          d_lat.upload(h_lat.data(), n_inst * 4);

          std::vector<uint8_t> h_dram(dram_bytes, 0);
          if (warp_dram) {{
            uint64_t* dst = reinterpret_cast<uint64_t*>(h_dram.data());
            if (prog.size() > WR_START_BYTE) {{
              size_t wr_bytes = std::min<size_t>(prog.size() - WR_START_BYTE, WR_WORDS * 8);
              for (uint32_t tl = 0; tl < n_tiles; ++tl) {{
                for (size_t w = 0; w < (wr_bytes + 7) / 8; ++w) {{
                  uint64_t val = 0; size_t off = WR_START_BYTE + w * 8;
                  std::memcpy(&val, prog.data() + off, std::min<size_t>(8, prog.size() - off));
                  for (uint32_t l = 0; l < NEO_GPU_WARP_SIZE; ++l) {{
                    dst[(size_t(tl) * WR_WORDS + w) * NEO_GPU_WARP_SIZE + l] = val;
                  }}
                }}
              }}
            }}
          }} else {{
            for (uint32_t t = 0; t < n_inst; ++t) std::memcpy(h_dram.data() + size_t(t) * AOS_STRIDE, prog.data(), prog.size());
          }}

          uint64_t pt = runner.tiles.ptr(), prom = d_rom.ptr(), pd = d_dram.ptr(), pl = d_lat.ptr(), ps = d_stats.ptr();
          uint32_t wsw = WR_START_WORD, ww = warp_dram ? WR_WORDS : AOS_STRIDE, n = n_inst, mc = 2000000u;
          void* args[] = {{&pt, &prom, &pd, &wsw, &ww, &pl, &ps, &n, &mc}};

          double best_s = 1e30;
          uint64_t tot_cyc = 0;
          std::vector<BoomStats> h_st(n_inst);
          for (int r = 0; r < trials; ++r) {{
            runner.init();
            d_dram.upload(h_dram.data(), dram_bytes);
            d_stats.zero();
            drv.sync();
            auto t0 = std::chrono::steady_clock::now();
            drv.launch(fn_bench, (n_inst + block - 1) / block, 1, 1, block, 1, 1, 0, nullptr, args);
            drv.sync();
            double dt = std::chrono::duration<double>(std::chrono::steady_clock::now() - t0).count();
            if (r == 0) {{
              d_stats.download(h_st.data(), n_inst * sizeof(BoomStats));
              tot_cyc = 0;
              for (uint32_t t = 0; t < n_inst; ++t) {{
                if (h_st[t].status != 0 || h_st[t].guest_result != 1 || (!div_mode && (h_st[t].cycles != 98734 || h_st[t].retired != 52216))) {{
                  std::fprintf(stderr, "BoomCached bench check failed lane=%u status=%u res=%llu cyc=%llu\n",
                               t, h_st[t].status, (unsigned long long)h_st[t].guest_result, (unsigned long long)h_st[t].cycles);
                  return 1;
                }}
                tot_cyc += h_st[t].cycles;
              }}
            }}
            if (trials == 1 || r > 0) best_s = std::min(best_s, dt);
          }}
          std::printf("    block=%3u N=%5u %-9s: %6.2f Mcyc/s (%.3fs)\n",
                      block, n_inst, div_mode ? "divergent" : "lockstep",
                      double(tot_cyc) / best_s / 1e6, best_s);
        }}
      }}
    }}
  }}
  return 0;
}}
"#,
            ptx_path.display(),
            bin_path.display(),
            if warp_dram { "true" } else { "false" },
            if div_ns.is_empty() { 0 } else { 1 },
            trials.max(1)
        );
        let hp = sdir.path().join("host.cpp");
        fs::write(&hp, host_cpp).unwrap();
        let exe = clang_host_compile(sdir.path(), &[&hp], "bc_gpu");
        run_bin_live(sdir.path(), &exe, &[]);
    };

    if ablate {
        println!("--- BoomCached Controlled Ablations ---");
        run_gpu_cfg("aos_dram", true, true, false, &[10752], &[0], &[128], &[], 2);
        run_gpu_cfg("warp_dram", true, true, true, &[10752], &[0], &[128], &[], 2);
        run_gpu_cfg("limbs64", false, true, true, &[10752], &[0], &[128], &[], 2);
        run_gpu_cfg("step_loop", true, false, true, &[10752], &[0], &[128], &[], 2);
        run_gpu_cfg("sweep_mr", true, true, true, &[10752], &[128, 96, 80, 64], &[128], &[], 2);
        run_gpu_cfg("sweep_blk", true, true, true, &[10752], &[0], &[32, 64, 256], &[], 2);
    }

    // Standard full sweep across N (lockstep + 32-way divergent)
    run_gpu_cfg(
        "opt_warp_dram",
        true,
        true,
        true,
        &[32, 256, 1024, 2688, 5376, 10752, 21504, 43008],
        &[0],
        &[128],
        &[2688, 10752, 21504],
        2,
    );
}

fn bench_boom_soc(boom_root: &Path) {
    println!("\n================================================================");
    println!("4. BoomSoc (`cache_branch_short` + `soc_io_short`) GPU vs CPU");
    println!("================================================================");

    let dir = TempDir::new("bench_boom_soc");
    let cb_bin = assemble_riscv_asm(
        dir.path(),
        boom_root,
        "bench/cache_branch.S",
        "cache_branch_short",
        200,
        "0xf6d",
    );
    let sio_bin = assemble_riscv_asm(
        dir.path(),
        boom_root,
        "bench/soc_io.S",
        "soc_io_short",
        40,
        "0x127225ec",
    );

    let design = elaborate_file(&boom_root.join("src/soc.neo"), Some(&boom_root.join("src")));
    let (cpu_cpp, _) = emit_sim_with_report(&design, &SimOptions::default()).unwrap();
    let (gpu_hpp, _) = emit_gpu_sim_with_report(&design, &GpuSimOptions::default()).unwrap();
    fs::write(dir.path().join("BoomSoc.sim.hpp"), &cpu_cpp).unwrap();
    fs::write(dir.path().join("BoomSoc.gpu.hpp"), &gpu_hpp).unwrap();

    // CPU benchmark
    let cpu_cpp_src = format!(
        r#"
#include "BoomSoc.sim.hpp"
#include <algorithm>
#include <chrono>
#include <cstdio>
#include <cstring>
#include <fstream>
#include <thread>
#include <vector>

struct AxiReadTx {{ bool active=false; uint64_t addr=0; uint8_t id=0, len=0, beat=0; uint64_t ready_at=0; }};
struct AxiWriteTx {{ bool aw_seen=false; uint64_t addr=0; uint8_t id=0, len=0, beat=0; bool b_pending=false; uint64_t b_ready_at=0; }};
struct Res {{ uint64_t res, cyc, ret, wfi, uart; }};

static Res run_cpu_soc(const std::vector<uint8_t>& prog) {{
  constexpr uint64_t DRAM_BASE = 0x80000000ULL;
  std::vector<uint8_t> dram(0x20000, 0);
  std::memcpy(dram.data(), prog.data(), prog.size());
  BoomSocSim soc;
  soc.uart_rxd = 1; soc.serial_out_ready = 1; soc.dmi_resp_ready = 1;
  soc.step_reset();
  AxiReadTx ar_tx{{}}; AxiWriteTx aw_tx{{}};
  uint64_t cyc=0, ret=0, a1=0, fin=0, wfi=0, uart=0;
  soc.run([&](const BoomSocSim::Outputs& out, BoomSocSim::Inputs& in) noexcept -> bool {{
    ++cyc;
    in.trap_halt = 0; in.ext_irq = 0; in.uart_rxd = 1;
    in.serial_in_valid = 0; in.serial_in_phit = 0; in.serial_out_ready = 1;
    in.dmi_req_valid = 0; in.dmi_req_op = 0; in.dmi_req_addr = 0; in.dmi_req_data = 0; in.dmi_resp_ready = 1;
    in.mem_ar_ready = !ar_tx.active;
    in.mem_aw_ready = (!aw_tx.aw_seen) && (!aw_tx.b_pending);
    in.mem_w_ready = aw_tx.aw_seen && (!aw_tx.b_pending);
    in.mem_r_valid = 0; in.mem_r_data = 0; in.mem_r_id = 0; in.mem_r_resp = 0; in.mem_r_last = 0;
    if (ar_tx.active && cyc >= ar_tx.ready_at) {{
      uint64_t off = (ar_tx.addr - DRAM_BASE) + uint64_t(ar_tx.beat) * 8ULL;
      uint64_t word = 0; std::memcpy(&word, &dram[off], 8);
      in.mem_r_valid = 1; in.mem_r_data = word; in.mem_r_id = ar_tx.id; in.mem_r_last = (ar_tx.beat == ar_tx.len);
    }}
    in.mem_b_valid = 0; in.mem_b_id = 0; in.mem_b_resp = 0;
    if (aw_tx.b_pending && cyc >= aw_tx.b_ready_at) {{ in.mem_b_valid = 1; in.mem_b_id = aw_tx.id; }}
    if (out.trap && !out.trap_interrupt) return false;
    if (out.mem_ar_valid && in.mem_ar_ready) ar_tx = {{true, out.mem_ar_addr, uint8_t(out.mem_ar_id), uint8_t(out.mem_ar_len), 0, cyc + 16}};
    if (in.mem_r_valid && out.mem_r_ready) {{ if (in.mem_r_last) ar_tx.active = false; else ++ar_tx.beat; }}
    if (out.mem_aw_valid && in.mem_aw_ready) {{ aw_tx.aw_seen = true; aw_tx.addr = out.mem_aw_addr; aw_tx.id = uint8_t(out.mem_aw_id); aw_tx.len = uint8_t(out.mem_aw_len); aw_tx.beat = 0; }}
    if (out.mem_w_valid && in.mem_w_ready) {{
      uint64_t off = (aw_tx.addr - DRAM_BASE) + uint64_t(aw_tx.beat) * 8ULL;
      for (unsigned b = 0; b < 8; ++b) if ((out.mem_w_strb >> b) & 1u) dram[off + b] = uint8_t(out.mem_w_data >> (8 * b));
      if (out.mem_w_last) {{ aw_tx.aw_seen = false; aw_tx.b_pending = true; aw_tx.b_ready_at = cyc + 16; }}
      else ++aw_tx.beat;
    }}
    if (in.mem_b_valid && out.mem_b_ready) aw_tx.b_pending = false;
    wfi += bool(out.wfi_waiting);
    uart += bool(out.uart_tx_valid);
    if (out.commit) {{
      ++ret; if (out.commit_rd == 11) a1 = out.commit_data;
      if (out.commit_insn == 0x00b53023u) {{ fin = cyc; return false; }}
    }}
    return true;
  }}, 2000000);
  return {{a1, fin, ret, wfi, uart}};
}}

int main() {{
  for (auto [wname, bpath, exp_cyc] : {{
      std::tuple<const char*, const char*, uint64_t>{{"cache_branch_short", "{}", 167736ULL}},
      std::tuple<const char*, const char*, uint64_t>{{"soc_io_short", "{}", 120089ULL}}
  }}) {{
    std::ifstream bf(bpath, std::ios::binary);
    std::vector<uint8_t> prog((std::istreambuf_iterator<char>(bf)), {{}});
    std::vector<double> t1;
    for (int r = 0; r < 3; ++r) {{
      auto t0 = std::chrono::steady_clock::now();
      Res res = run_cpu_soc(prog);
      double dt = std::chrono::duration<double>(std::chrono::steady_clock::now() - t0).count();
      if (res.res != 1 || res.cyc != exp_cyc) return 2;
      if (r > 0) t1.push_back(dt);
    }}
    double best1 = std::min(t1[0], t1[1]);
    std::printf("  [%s] CPU  1c neo-sim: %.2f Mcyc/s (%.1f ms)\n", wname, double(exp_cyc)/best1/1e6, best1*1e3);
    for (unsigned nthr : {{16u, 24u}}) {{
      auto run_mt = [&]() {{
        std::vector<std::thread> ts;
        for (unsigned w = 0; w < nthr; ++w) ts.emplace_back([&]() {{
          Res r = run_cpu_soc(prog); if (r.res != 1 || r.cyc != exp_cyc) std::abort();
        }});
        for (auto& t : ts) t.join();
      }};
      run_mt();
      auto t0 = std::chrono::steady_clock::now(); run_mt();
      double dt = std::chrono::duration<double>(std::chrono::steady_clock::now() - t0).count();
      std::printf("  [%s] CPU %2uc neo-sim: %.2f Mcyc/s\n", wname, nthr, (double(exp_cyc)*nthr)/dt/1e6);
    }}
  }}
  return 0;
}}
"#,
        cb_bin.display(),
        sio_bin.display()
    );
    let cpu_p = dir.path().join("cpu_soc.cpp");
    fs::write(&cpu_p, cpu_cpp_src).unwrap();
    let cpu_exe = clang_host_compile(dir.path(), &[&cpu_p], "cpu_soc");
    run_bin_live(dir.path(), &cpu_exe, &[]);

    // GPU BoomSoc with shared RO .text + warp-tiled writable DRAM (5120 u64 words = 40 KiB/inst -> fits N=8192 inside ~8.0 GiB VRAM!)
    let gpu_kern = r#"
#define NEO_GPU_NO_DEFAULT_KERNELS
#include "BoomSoc.gpu.hpp"

struct AxiReadTx { bool active=false; uint64_t addr=0; uint8_t id=0, len=0, beat=0; uint32_t ready_at=0; };
struct AxiWriteTx { bool aw_seen=false; uint64_t addr=0; uint8_t id=0, len=0, beat=0; bool b_pending=false; uint32_t b_ready_at=0; };
struct SocStats { uint64_t guest_result=0, cycles=0, retired=0, wfi_cycles=0, uart_bytes=0; uint32_t status=0; };

extern "C" NEO_GPU_KERNEL void run_boom_soc_bench(
    BoomSocGpuSimWarpTile* tiles,
    const uint64_t* ro_rom,
    uint64_t* wr_tiles,
    uint32_t wr_start_word,
    uint32_t wr_words,
    const uint32_t* latencies,
    SocStats* stats_out,
    uint32_t n_inst,
    uint32_t max_cycles) {
  uint32_t tid = neo_gpu_global_id();
  if (tid >= n_inst) return;
  uint32_t tile_id = tid / NEO_GPU_WARP_SIZE;
  uint32_t lane = tid & (NEO_GPU_WARP_SIZE - 1u);

  BoomSocGpuSim sim(&tiles[tile_id], lane);
  BoomSocGpuSim::Inputs in{};
  in.uart_rxd = 1; in.serial_out_ready = 1; in.dmi_resp_ready = 1;
  BoomSocGpuSim::Outputs _discard{};
  sim.clk_rst = 1; sim.step_clk_reset(in, _discard); sim.clk_rst = 0;

  constexpr uint64_t DRAM_BASE = 0x80000000ULL;
  const uint32_t latency = latencies[tid];
  AxiReadTx ar_tx{}; AxiWriteTx aw_tx{}; SocStats st{};
  uint32_t cycle = 0; bool done = false;

  sim.run_clk(in, _discard, [&](const BoomSocGpuSim::Outputs& out, BoomSocGpuSim::Inputs& next_in) noexcept -> bool {
    uint32_t cur_cyc = ++cycle;
    next_in.trap_halt = 0; next_in.ext_irq = 0; next_in.uart_rxd = 1;
    next_in.serial_in_valid = 0; next_in.serial_in_phit = 0; next_in.serial_out_ready = 1;
    next_in.dmi_req_valid = 0; next_in.dmi_req_op = 0; next_in.dmi_req_addr = 0; next_in.dmi_req_data = 0; next_in.dmi_resp_ready = 1;
    next_in.mem_ar_ready = !ar_tx.active;
    next_in.mem_aw_ready = (!aw_tx.aw_seen) && (!aw_tx.b_pending);
    next_in.mem_w_ready = aw_tx.aw_seen && (!aw_tx.b_pending);
    next_in.mem_r_valid = 0; next_in.mem_r_data = 0; next_in.mem_r_id = 0; next_in.mem_r_resp = 0; next_in.mem_r_last = 0;
    if (ar_tx.active && cur_cyc >= ar_tx.ready_at) {
      uint64_t off = (ar_tx.addr - DRAM_BASE) + uint64_t(ar_tx.beat) * 8ULL;
      uint32_t wi = uint32_t(off >> 3);
      uint64_t word = 0;
      if (wi < wr_start_word) word = ro_rom[wi];
      else if (wi - wr_start_word < wr_words) {
        word = wr_tiles[(size_t(tile_id) * wr_words + (wi - wr_start_word)) * NEO_GPU_WARP_SIZE + lane];
      } else { st.status = 5; return false; }
      next_in.mem_r_valid = 1; next_in.mem_r_data = word; next_in.mem_r_id = ar_tx.id;
      next_in.mem_r_last = (ar_tx.beat == ar_tx.len);
    }
    next_in.mem_b_valid = 0; next_in.mem_b_id = 0; next_in.mem_b_resp = 0;
    if (aw_tx.b_pending && cur_cyc >= aw_tx.b_ready_at) { next_in.mem_b_valid = 1; next_in.mem_b_id = aw_tx.id; }
    if (out.trap && !out.trap_interrupt) { st.status = 4; return false; }
    if (out.mem_ar_valid && next_in.mem_ar_ready) ar_tx = {true, out.mem_ar_addr, uint8_t(out.mem_ar_id), uint8_t(out.mem_ar_len), 0, cur_cyc + latency};
    if (next_in.mem_r_valid && out.mem_r_ready) { if (next_in.mem_r_last) ar_tx.active = false; else ++ar_tx.beat; }
    if (out.mem_aw_valid && next_in.mem_aw_ready) { aw_tx.aw_seen = true; aw_tx.addr = out.mem_aw_addr; aw_tx.id = uint8_t(out.mem_aw_id); aw_tx.len = uint8_t(out.mem_aw_len); aw_tx.beat = 0; }
    if (out.mem_w_valid && next_in.mem_w_ready) {
      uint64_t off = (aw_tx.addr - DRAM_BASE) + uint64_t(aw_tx.beat) * 8ULL;
      uint32_t wi = uint32_t(off >> 3);
      if (wi < wr_start_word || wi - wr_start_word >= wr_words) { st.status = 5; return false; }
      size_t idx = (size_t(tile_id) * wr_words + (wi - wr_start_word)) * NEO_GPU_WARP_SIZE + lane;
      uint64_t cur = (out.mem_w_strb == 0xFFu) ? 0ULL : wr_tiles[idx];
      uint64_t mask = 0;
      for (unsigned b = 0; b < 8; ++b) if ((out.mem_w_strb >> b) & 1u) mask |= (0xFFULL << (8u * b));
      wr_tiles[idx] = (cur & ~mask) | (out.mem_w_data & mask);
      if (out.mem_w_last) { aw_tx.aw_seen = false; aw_tx.b_pending = true; aw_tx.b_ready_at = cur_cyc + latency; }
      else ++aw_tx.beat;
    }
    if (next_in.mem_b_valid && out.mem_b_ready) aw_tx.b_pending = false;
    st.wfi_cycles += bool(out.wfi_waiting);
    st.uart_bytes += bool(out.uart_tx_valid);
    if (out.commit) {
      ++st.retired; if (out.commit_rd == 11) st.guest_result = out.commit_data;
      if (out.commit_insn == 0x00b53023u) { st.cycles = cur_cyc; done = true; return false; }
    }
    return true;
  }, max_cycles);
  if (!done && st.status == 0) st.status = 7;
  stats_out[tid] = st;
}
"#;
    let kpath = dir.path().join("soc_kern.cpp");
    let ptx_path = dir.path().join("soc.ptx");
    fs::write(&kpath, gpu_kern).unwrap();
    let compile_s = clang_ptx_compile(dir.path(), &kpath, &ptx_path);

    let gpu_host = format!(
        r#"
#define NEO_GPU_HOST_DRIVER
#include "BoomSoc.gpu.hpp"
#include <algorithm>
#include <chrono>
#include <cstdio>
#include <cstring>
#include <fstream>
#include <vector>

struct SocStats {{ uint64_t guest_result, cycles, retired, wfi_cycles, uart_bytes; uint32_t status; }};

int main() {{
  neo_gpu::CudaDriver drv; drv.init();
  std::ifstream pf("{}");
  std::string ptx((std::istreambuf_iterator<char>(pf)), {{}});
  auto tj0 = std::chrono::steady_clock::now();
  neo_gpu::CudaModule mod; mod.load_ptx(&drv, ptx);
  double jit_s = std::chrono::duration<double>(std::chrono::steady_clock::now() - tj0).count();
  void* fn_bench = mod.get_function("run_boom_soc_bench");
  auto st = mod.func_stats(fn_bench);
  std::printf("  BoomSoc GPU stats: compile={compile_s:.2}s jit=%.2fs ptx=%.2fMiB tile=%zuB (%.2fKiB/i) regs=%d local=%d blks128=%d\n",
              jit_s, ptx.size() / 1048576.0,
              sizeof(BoomSocGpuSimWarpTile), sizeof(BoomSocGpuSimWarpTile)/32768.0,
              st.num_regs, st.local_bytes, mod.max_active_blocks(fn_bench, 128));

  constexpr uint32_t WR_START_BYTE = 0x1000u, WR_START_WORD = WR_START_BYTE / 8u, WR_WORDS = 5120u;
  for (auto [wname, bpath, exp_cyc, exp_ret] : {{
      std::tuple<const char*, const char*, uint64_t, uint64_t>{{"cache_branch_short", "{}", 167736ULL, 52221ULL}},
      std::tuple<const char*, const char*, uint64_t, uint64_t>{{"soc_io_short", "{}", 120089ULL, 14482ULL}}
  }}) {{
    std::ifstream bf(bpath, std::ios::binary);
    std::vector<uint8_t> prog((std::istreambuf_iterator<char>(bf)), {{}});
    std::vector<uint64_t> h_rom(WR_START_WORD, 0);
    std::memcpy(h_rom.data(), prog.data(), std::min<size_t>(prog.size(), WR_START_BYTE));
    neo_gpu::DeviceBuffer d_rom; d_rom.alloc(&drv, h_rom.size() * 8); d_rom.upload(h_rom.data(), h_rom.size() * 8);

    for (uint32_t n_inst : {{32u, 256u, 1024u, 2688u, 5376u, 8192u}}) {{
      for (int div_mode = 0; div_mode <= 1; ++div_mode) {{
        if (div_mode && n_inst != 5376u) continue;
        neo_gpu::BoomSocGpuSimRunner runner(drv, mod, n_inst);
        size_t n_tiles = (size_t(n_inst) + NEO_GPU_WARP_SIZE - 1) / NEO_GPU_WARP_SIZE;
        size_t wr_bytes = n_tiles * WR_WORDS * NEO_GPU_WARP_SIZE * 8ULL;
        neo_gpu::DeviceBuffer d_wr, d_lat, d_stats;
        d_wr.alloc(&drv, wr_bytes);
        d_lat.alloc(&drv, n_inst * 4);
        d_stats.alloc(&drv, n_inst * sizeof(SocStats));
        std::vector<uint32_t> h_lat(n_inst);
        for (uint32_t t = 0; t < n_inst; ++t) h_lat[t] = div_mode ? (8u + (t % 17u)) : 16u;
        d_lat.upload(h_lat.data(), n_inst * 4);

        std::vector<uint64_t> h_wr(n_tiles * WR_WORDS * NEO_GPU_WARP_SIZE, 0);
        if (prog.size() > WR_START_BYTE) {{
          size_t rem_bytes = std::min<size_t>(prog.size() - WR_START_BYTE, WR_WORDS * 8);
          for (uint32_t tl = 0; tl < n_tiles; ++tl) {{
            for (size_t w = 0; w < (rem_bytes + 7) / 8; ++w) {{
              uint64_t val = 0; size_t off = WR_START_BYTE + w * 8;
              std::memcpy(&val, prog.data() + off, std::min<size_t>(8, prog.size() - off));
              for (uint32_t l = 0; l < NEO_GPU_WARP_SIZE; ++l) h_wr[(size_t(tl) * WR_WORDS + w) * NEO_GPU_WARP_SIZE + l] = val;
            }}
          }}
        }}

        uint64_t pt = runner.tiles.ptr(), prom = d_rom.ptr(), pwr = d_wr.ptr(), pl = d_lat.ptr(), ps = d_stats.ptr();
        uint32_t wsw = WR_START_WORD, ww = WR_WORDS, n = n_inst, mc = 2000000u;
        void* args[] = {{&pt, &prom, &pwr, &wsw, &ww, &pl, &ps, &n, &mc}};
        std::vector<double> ts;
        uint64_t tot_cyc = 0;
        std::vector<SocStats> h_st(n_inst);
        for (int r = 0; r < 2; ++r) {{
          runner.init(); d_wr.upload(h_wr.data(), wr_bytes); d_stats.zero(); drv.sync();
          auto t0 = std::chrono::steady_clock::now();
          drv.launch(fn_bench, (n_inst + 127) / 128, 1, 1, 128, 1, 1, 0, nullptr, args);
          drv.sync();
          double dt = std::chrono::duration<double>(std::chrono::steady_clock::now() - t0).count();
          if (r == 0) {{
            d_stats.download(h_st.data(), n_inst * sizeof(SocStats));
            tot_cyc = 0;
            for (uint32_t t = 0; t < n_inst; ++t) {{
              if (h_st[t].status != 0 || h_st[t].guest_result != 1 || (!div_mode && (h_st[t].cycles != exp_cyc || h_st[t].retired != exp_ret))) {{
                std::fprintf(stderr, "BoomSoc %s failed lane=%u status=%u res=%llu cyc=%llu\n",
                             wname, t, h_st[t].status, (unsigned long long)h_st[t].guest_result, (unsigned long long)h_st[t].cycles);
                return 1;
              }}
              tot_cyc += h_st[t].cycles;
            }}
          }}
          ts.push_back(dt);
        }}
        double best_s = std::min(ts[0], ts[1]);
        std::printf("  [%s] GPU N=%4u %-9s: %5.2f Mcyc/s (%.3fs)\n",
                    wname, n_inst, div_mode ? "divergent" : "lockstep",
                    double(tot_cyc) / best_s / 1e6, best_s);
      }}
    }}
  }}
  return 0;
}}
"#,
        ptx_path.display(),
        cb_bin.display(),
        sio_bin.display()
    );
    let hp = dir.path().join("host.cpp");
    fs::write(&hp, gpu_host).unwrap();
    let exe = clang_host_compile(dir.path(), &[&hp], "bs_gpu");
    run_bin_live(dir.path(), &exe, &[]);
}

fn main() {
    let ablate = std::env::args().any(|a| a == "--ablate")
        || std::env::var("NEO_GPU_ABLATE").ok().as_deref() == Some("1");

    bench_open_loop();
    bench_processor();

    let Some(boom_root) = boom_neo_root() else {
        eprintln!("\nSkipping BoomCached/BoomSoc benchmarks (../boom-neo not found).");
        return;
    };
    bench_boom_cached(&boom_root, ablate);
    bench_boom_soc(&boom_root);
}
