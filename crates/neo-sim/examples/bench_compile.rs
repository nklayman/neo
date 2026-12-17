//! Head-to-head compile-speed and throughput benchmark:
//! single-header `neo-sim` vs parallel split-TU `neo-sim` (`-j 1` and `-j 8`)
//! vs Verilator (`-j 1` and `-j 8`) across `Cordic16`, `Processor8`, `BoomCached`, and `BoomSoc`.
//!
//! Run with:
//!   cargo run --release -p neo-sim --example bench_compile

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use neo_check::check_program;
use neo_diag::DiagnosticFormatter;
use neo_elab::elaborate;
use neo_ir::{IrDesign, verify_design};
use neo_sim::{SimOptions, SplitSimOptions, emit_sim, emit_sim_split};
use neo_sv::{SvOptions, emit_sv};
use neo_workspace::{PhysicalSourceProvider, Workspace};

const CXX_FLAGS: &[&str] = &["-O3", "-std=c++20", "-march=native", "-DNDEBUG"];

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!("neo_bench_compile_{tag}_{}", std::process::id()));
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

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

fn find_cxx() -> &'static str {
    for c in ["clang++-22", "clang++", "g++", "c++"] {
        if Command::new(c)
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success())
        {
            return c;
        }
    }
    panic!("No C++20 compiler found");
}

fn tool_exists(cmd: &str) -> bool {
    Command::new(cmd)
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
}

fn load_design_entry(entry: &Path, root: Option<&Path>) -> IrDesign {
    let provider = PhysicalSourceProvider;
    let mut ws = Workspace::new();
    let prog = match root {
        Some(r) => ws
            .load_program(entry, r, &provider)
            .expect("load_program"),
        None => ws
            .load_project(entry, &provider, None)
            .expect("load_project")
            .1,
    };
    let checked = check_program(&prog);
    if checked.has_errors() {
        let fmt = DiagnosticFormatter::new(false);
        panic!(
            "check errors:\n{}",
            fmt.format_all(&checked.diagnostics, ws.source_db())
        );
    }
    let res = elaborate(&prog, &checked);
    let design = res.design.expect("elaborate");
    verify_design(&design).expect("verify_design");
    design
}

#[derive(Clone)]
struct BuildStats {
    gen_s: f64,
    cxx_s: f64,
    total_s: f64,
    artifact_kb: f64,
    exe: PathBuf,
}

fn run_checked(cmd: &mut Command, label: &str) {
    let out = cmd.output().unwrap_or_else(|e| panic!("spawn {label}: {e}"));
    assert!(
        out.status.success(),
        "{label} failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn compile_neo_mono(
    design: &IrDesign,
    dir: &Path,
    cxx: &str,
    wrapper_name: &str,
    hdr_name: &str,
    driver_cpp: &Path,
) -> BuildStats {
    fs::create_dir_all(dir).unwrap();
    let t0 = Instant::now();
    let hpp = emit_sim(design, &SimOptions::default()).expect("emit_sim mono");
    let gen_s = t0.elapsed().as_secs_f64();

    let hdr_path = dir.join(hdr_name);
    fs::write(&hdr_path, &hpp).unwrap();
    if wrapper_name != hdr_name {
        fs::write(
            dir.join(wrapper_name),
            format!("#pragma once\n#include \"{hdr_name}\"\n"),
        )
        .unwrap();
    }
    let exe = dir.join("sim_mono");
    let t1 = Instant::now();
    let mut cmd = Command::new(cxx);
    cmd.args(CXX_FLAGS)
        .arg("-I")
        .arg(dir)
        .arg(driver_cpp)
        .arg("-o")
        .arg(&exe);
    run_checked(&mut cmd, "clang mono");
    let cxx_s = t1.elapsed().as_secs_f64();
    BuildStats {
        gen_s,
        cxx_s,
        total_s: gen_s + cxx_s,
        artifact_kb: hpp.len() as f64 / 1024.0,
        exe,
    }
}

fn compile_neo_split(
    design: &IrDesign,
    dir: &Path,
    cxx: &str,
    wrapper_name: &str,
    hdr_name: &str,
    unit_stem: &str,
    driver_cpp: &Path,
    jobs: usize,
    max_units: usize,
) -> BuildStats {
    fs::create_dir_all(dir).unwrap();
    let t0 = Instant::now();
    let split = emit_sim_split(
        design,
        &SplitSimOptions {
            sim: SimOptions {
                codegen_threads: jobs,
                ..SimOptions::default()
            },
            max_units,
            header_name: hdr_name.to_string(),
            unit_stem: unit_stem.to_string(),
        },
    )
    .expect("emit_sim_split");
    let gen_s = t0.elapsed().as_secs_f64();

    let mut total_bytes = split.header.len();
    fs::write(dir.join(hdr_name), &split.header).unwrap();
    if wrapper_name != hdr_name {
        fs::write(
            dir.join(wrapper_name),
            format!("#pragma once\n#include \"{hdr_name}\"\n"),
        )
        .unwrap();
    }

    let mut cpp_list = Vec::with_capacity(split.units.len() + 1);
    for u in &split.units {
        total_bytes += u.source.len();
        let p = dir.join(&u.filename);
        fs::write(&p, &u.source).unwrap();
        cpp_list.push(p);
    }
    cpp_list.push(driver_cpp.to_path_buf());
    let obj_list: Vec<PathBuf> = (0..cpp_list.len())
        .map(|i| dir.join(format!("u_{i}.o")))
        .collect();

    let exe = dir.join(format!("sim_split_j{jobs}"));
    let t1 = Instant::now();
    let next_idx = AtomicUsize::new(0);
    let failed = AtomicBool::new(false);
    let workers = jobs.max(1).min(cpp_list.len().max(1));
    std::thread::scope(|s| {
        for _ in 0..workers {
            s.spawn(|| {
                while !failed.load(Ordering::Relaxed) {
                    let i = next_idx.fetch_add(1, Ordering::Relaxed);
                    if i >= cpp_list.len() {
                        break;
                    }
                    let mut c = Command::new(cxx);
                    c.args(CXX_FLAGS)
                        .arg("-I")
                        .arg(dir)
                        .arg("-c")
                        .arg(&cpp_list[i])
                        .arg("-o")
                        .arg(&obj_list[i]);
                    let o = c.output().expect("spawn c++");
                    if !o.status.success() {
                        failed.store(true, Ordering::Relaxed);
                        eprintln!(
                            "compile {} failed:\n{}",
                            cpp_list[i].display(),
                            String::from_utf8_lossy(&o.stderr)
                        );
                    }
                }
            });
        }
    });
    assert!(!failed.load(Ordering::Relaxed), "split compilation failed");

    let mut link = Command::new(cxx);
    for o in &obj_list {
        link.arg(o);
    }
    link.args(CXX_FLAGS).arg("-o").arg(&exe);
    run_checked(&mut link, "link split");
    let cxx_s = t1.elapsed().as_secs_f64();

    BuildStats {
        gen_s,
        cxx_s,
        total_s: gen_s + cxx_s,
        artifact_kb: total_bytes as f64 / 1024.0,
        exe,
    }
}

fn compile_verilator(
    design: &IrDesign,
    dir: &Path,
    cxx: &str,
    top_module: &str,
    driver_cpp: &Path,
    jobs: usize,
) -> BuildStats {
    fs::create_dir_all(dir).unwrap();
    let t0 = Instant::now();
    let sv = emit_sv(design, &SvOptions::default());
    let gen_s = t0.elapsed().as_secs_f64();

    let sv_path = dir.join(format!("{top_module}.sv"));
    fs::write(&sv_path, &sv).unwrap();
    let mdir = dir.join("obj_dir");
    let exe = dir.join(format!("ver_j{jobs}"));
    let cflags = format!(
        "{} -DBOOM_VERILATOR",
        CXX_FLAGS.join(" ")
    );
    let makeflags = format!("CXX={cxx} LINK={cxx} OPT_FAST=-O3 OPT_SLOW=-O3 OPT_GLOBAL=-O3");
    let t1 = Instant::now();
    let mut cmd = Command::new("verilator");
    cmd.args([
        "--cc",
        "--exe",
        "--build",
        "-j",
        &jobs.to_string(),
        "-O3",
        "--x-initial",
        "0",
        "--x-assign",
        "0",
        "-Wno-DECLFILENAME",
        "--top-module",
        top_module,
        "--Mdir",
    ])
    .arg(&mdir)
    .arg("-CFLAGS")
    .arg(&cflags)
    .arg("-MAKEFLAGS")
    .arg(&makeflags)
    .arg(&sv_path)
    .arg(driver_cpp)
    .arg("-o")
    .arg(&exe);
    run_checked(&mut cmd, &format!("verilator -j {jobs}"));
    let cxx_s = t1.elapsed().as_secs_f64();

    BuildStats {
        gen_s,
        cxx_s,
        total_s: gen_s + cxx_s,
        artifact_kb: sv.len() as f64 / 1024.0,
        exe,
    }
}

fn build_cache_branch_short(boom_root: &Path, out_dir: &Path) -> Option<PathBuf> {
    if !(tool_exists("clang-22") && tool_exists("ld.lld-22") && tool_exists("llvm-objcopy-22")) {
        return None;
    }
    let asm = boom_root.join("bench/cache_branch.S");
    let ld = boom_root.join("bench/link.ld");
    let obj = out_dir.join("cache_branch_short.o");
    let elf = out_dir.join("cache_branch_short.elf");
    let bin = out_dir.join("cache_branch_short.bin");
    run_checked(
        Command::new("clang-22")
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
            .arg(&obj),
        "clang riscv asm",
    );
    run_checked(
        Command::new("ld.lld-22")
            .arg("-T")
            .arg(&ld)
            .arg(&obj)
            .arg("-o")
            .arg(&elf),
        "lld riscv",
    );
    run_checked(
        Command::new("llvm-objcopy-22")
            .args(["-O", "binary"])
            .arg(&elf)
            .arg(&bin),
        "llvm-objcopy",
    );
    Some(bin)
}

fn parse_kv(s: &str, key: &str) -> f64 {
    for tok in s.split_whitespace() {
        if let Some((k, v)) = tok.split_once('=')
            && k == key
        {
            return v.parse().expect("parse kv float");
        }
    }
    panic!("missing `{key}` in output:\n{s}");
}

fn measure_soc_runtime(exe: &Path, bin: &Path, has_taskset: bool) -> (u64, u64, u64, f64) {
    let mut kcyc_samples = Vec::new();
    let mut final_res = (0u64, 0u64, 0u64);
    for trial in 0..4 {
        let mut cmd = if has_taskset {
            let mut c = Command::new("taskset");
            c.args(["-c", "2"]).arg(exe);
            c
        } else {
            Command::new(exe)
        };
        cmd.arg(bin);
        let out = cmd.output().expect("run BoomSoc bench");
        assert!(
            out.status.success(),
            "BoomSoc bench failed:\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        let guest_result = parse_kv(&stdout, "guest_result") as u64;
        let cycles = parse_kv(&stdout, "cycles") as u64;
        let retired = parse_kv(&stdout, "retired") as u64;
        let seconds = parse_kv(&stdout, "seconds");
        assert_eq!(guest_result, 1, "BoomSoc failed: {stdout}");
        assert_eq!(cycles, 167_736, "unexpected cycles: {stdout}");
        assert_eq!(retired, 52_221, "unexpected retired: {stdout}");
        final_res = (guest_result, cycles, retired);
        if trial > 0 {
            kcyc_samples.push((cycles as f64 / 1000.0) / seconds.max(1e-9));
        }
    }
    kcyc_samples.sort_by(f64::total_cmp);
    let med = kcyc_samples[kcyc_samples.len() / 2];
    (final_res.0, final_res.1, final_res.2, med)
}

fn print_row(name: &str, mode: &str, st: &BuildStats) {
    println!(
        "{name:14} {mode:18} gen={:6.3}s  cxx={:6.3}s  total={:6.3}s  size={:7.1} KiB",
        st.gen_s, st.cxx_s, st.total_s, st.artifact_kb
    );
}

fn bench_design(
    tmp: &Path,
    cxx: &str,
    has_verilator: bool,
    name: &str,
    top: &str,
    design: &IrDesign,
    wrapper: &str,
    hdr: &str,
    neo_driver: &Path,
    ver_driver: &Path,
) -> (BuildStats, BuildStats, BuildStats, Option<BuildStats>, Option<BuildStats>) {
    let mono = compile_neo_mono(
        design,
        &tmp.join(format!("{name}_mono")),
        cxx,
        wrapper,
        hdr,
        neo_driver,
    );
    print_row(name, "neo-sim mono", &mono);

    let split_j1 = compile_neo_split(
        design,
        &tmp.join(format!("{name}_split_j1")),
        cxx,
        wrapper,
        hdr,
        name,
        neo_driver,
        1,
        8,
    );
    print_row(name, "neo-sim split -j1", &split_j1);

    let split_j8 = compile_neo_split(
        design,
        &tmp.join(format!("{name}_split_j8")),
        cxx,
        wrapper,
        hdr,
        name,
        neo_driver,
        8,
        8,
    );
    print_row(name, "neo-sim split -j8", &split_j8);

    let ver_j1 = if has_verilator {
        let s = compile_verilator(
            design,
            &tmp.join(format!("{name}_ver_j1")),
            cxx,
            top,
            ver_driver,
            1,
        );
        print_row(name, "verilator -j1", &s);
        Some(s)
    } else {
        None
    };

    let ver_j8 = if has_verilator {
        let s = compile_verilator(
            design,
            &tmp.join(format!("{name}_ver_j8")),
            cxx,
            top,
            ver_driver,
            8,
        );
        print_row(name, "verilator -j8", &s);
        Some(s)
    } else {
        None
    };

    println!();
    (mono, split_j1, split_j8, ver_j1, ver_j8)
}

fn main() {
    let cxx = find_cxx();
    let has_verilator = tool_exists("verilator");
    let has_taskset = Command::new("taskset")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success());
    let root = repo_root();
    let tmp = TempDir::new("all");
    let t = tmp.path();

    println!(
        "Compiler: {cxx} ({}), Verilator: {}",
        CXX_FLAGS.join(" "),
        if has_verilator { "enabled" } else { "missing" }
    );
    println!();

    // 1. Cordic16
    let cordic_design = load_design_entry(&root.join("examples/advanced/cordic/cordic.neo"), None);
    let cordic_neo_drv = t.join("cordic_neo_drv.cpp");
    fs::write(
        &cordic_neo_drv,
        "#include \"Cordic16.sim.hpp\"\nint main(){ Cordic16Sim s; s.angle=123; s.step(); return s.cos_out==0 && s.sin_out==1; }\n",
    )
    .unwrap();
    let cordic_ver_drv = t.join("cordic_ver_drv.cpp");
    fs::write(
        &cordic_ver_drv,
        "#include \"VCordic16.h\"\nint main(){ VCordic16 d; d.eval(); return 0; }\n",
    )
    .unwrap();
    bench_design(
        t,
        cxx,
        has_verilator,
        "Cordic16",
        "Cordic16",
        &cordic_design,
        "Cordic16.sim.hpp",
        "Cordic16.sim.hpp",
        &cordic_neo_drv,
        &cordic_ver_drv,
    );

    // 2. Processor8
    let proc_design = load_design_entry(&root.join("examples/advanced/processor/neo.toml"), None);
    let proc_neo_drv = t.join("proc_neo_drv.cpp");
    fs::write(
        &proc_neo_drv,
        "#include \"Top.sim.hpp\"\nint main(){ TopSim s; s.step_reset(); s.step(); return 0; }\n",
    )
    .unwrap();
    let proc_ver_drv = t.join("proc_ver_drv.cpp");
    fs::write(
        &proc_ver_drv,
        "#include \"VTop.h\"\nint main(){ VTop d; d.eval(); return 0; }\n",
    )
    .unwrap();
    bench_design(
        t,
        cxx,
        has_verilator,
        "Processor8",
        "Top",
        &proc_design,
        "Top.sim.hpp",
        "Top.sim.hpp",
        &proc_neo_drv,
        &proc_ver_drv,
    );

    // 3 & 4. BoomCached and BoomSoc (when companion ../boom-neo exists)
    let boom_root = root.parent().unwrap().join("boom-neo");
    if boom_root.join("src/soc.neo").is_file() {
        let boom_src = boom_root.join("src");
        let cached_design = load_design_entry(&boom_src.join("cached.neo"), Some(&boom_src));
        let cached_drv = boom_root.join("bench/bench_cached.cpp");
        bench_design(
            t,
            cxx,
            has_verilator,
            "BoomCached",
            "BoomCached",
            &cached_design,
            "boom_cached.hpp",
            "BoomCached.sim.hpp",
            &cached_drv,
            &cached_drv,
        );

        let soc_design = load_design_entry(&boom_src.join("soc.neo"), Some(&boom_src));
        let soc_drv = boom_root.join("bench/bench_soc.cpp");
        let (soc_mono, _soc_j1, soc_j8, _soc_vj1, soc_vj8) = bench_design(
            t,
            cxx,
            has_verilator,
            "BoomSoc",
            "BoomSoc",
            &soc_design,
            "boom_soc.hpp",
            "BoomSoc.sim.hpp",
            &soc_drv,
            &soc_drv,
        );

        if let Some(cb_bin) = build_cache_branch_short(&boom_root, t) {
            println!("BoomSoc cache_branch_short verification & throughput (pinned={has_taskset}):");
            let (g_m, c_m, r_m, k_m) = measure_soc_runtime(&soc_mono.exe, &cb_bin, has_taskset);
            println!(
                "  BoomSoc mono     : guest_result={g_m} cycles={c_m} retired={r_m} rate={k_m:.1} kcyc/s"
            );
            let (g_s, c_s, r_s, k_s) = measure_soc_runtime(&soc_j8.exe, &cb_bin, has_taskset);
            println!(
                "  BoomSoc split -j8: guest_result={g_s} cycles={c_s} retired={r_s} rate={k_s:.1} kcyc/s ({:.1}% of mono)",
                100.0 * k_s / k_m
            );
            if let Some(ref vj8) = soc_vj8 {
                let (g_v, c_v, r_v, k_v) = measure_soc_runtime(&vj8.exe, &cb_bin, has_taskset);
                println!(
                    "  BoomSoc Verilator: guest_result={g_v} cycles={c_v} retired={r_v} rate={k_v:.1} kcyc/s"
                );
                println!(
                    "  Speedup vs Verilator -j8: build={:.2}x, runtime={:.2}x",
                    vj8.total_s / soc_j8.total_s,
                    k_s / k_v
                );
            }
        }
    } else {
        println!(
            "Companion repo {} not found; skipping BoomCached / BoomSoc.",
            boom_root.display()
        );
    }

    let _ = Duration::from_secs(0);
}
