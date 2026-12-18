//! Differential equivalence and compiler diagnostics tests for split multi-TU C++20 codegen.
//!
//! Verifies bit-exact parity against monolithic `emit_sim` across:
//! 1. Open-loop pipelines (`step`, `step_batch`, `step_batch_soa`, plus Clang `-Rpass=loop-vectorize`).
//! 2. Closed-loop RAM, wide `BitVec` (>128-bit), and unpacked array registers.
//! 3. `examples/advanced/processor` CPU design.
//! 4. Clocked assertion capture (`neo_capture_assertions`) in `step()` and `run()`.
//! 5. Waveform tracing (`enable_trace = true`) and `emit_interactive_split`.
//! 6. Multicore modes: independent multi-clock MT, RepCut partitioned MT, and `<Class>Swarm`.
//! 7. Byte-for-byte determinism (`codegen_threads = 1` vs `4`).
//! 8. Large synthetic design (>3,000 lines) exercising Frame outlining, chunking, zero-init elision,
//!    and clean `g++ -Werror=attributes` compilation.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use neo_check::check_program;
use neo_diag::DiagnosticFormatter;
use neo_elab::elaborate;
use neo_ir::{IrDesign, verify_design};
use neo_sim::{
    SimOptions, SplitSimOptions, SplitSimOutput, emit_interactive_split, emit_sim, emit_sim_split,
    emit_sim_split_with_report, should_split_interactive,
};
use neo_workspace::{MemorySourceProvider, PhysicalSourceProvider, Workspace};

static TMP_ID: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let id = TMP_ID.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "neo_sim_split_test_{tag}_{}_{id}",
            std::process::id()
        ));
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

fn find_cpp_compiler() -> &'static str {
    for cand in ["clang++-22", "clang++", "g++", "c++"] {
        if let Ok(out) = Command::new(cand).arg("--version").output()
            && out.status.success()
        {
            return cand;
        }
    }
    panic!("No C++20 compiler found");
}

fn find_clang() -> Option<&'static str> {
    for cand in ["clang++-22", "clang++"] {
        if let Ok(out) = Command::new(cand).arg("--version").output()
            && out.status.success()
        {
            return Some(cand);
        }
    }
    None
}

fn has_gxx() -> bool {
    Command::new("g++")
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
    design
}

fn compile_neo_project(entry: &Path) -> IrDesign {
    let provider = PhysicalSourceProvider;
    let mut ws = Workspace::new();
    let (_cfg, prog) = ws
        .load_project(entry, &provider, None)
        .expect("load_project");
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
    design
}

fn parallel_compile_split_and_run(
    tag: &str,
    cxx: &str,
    ref_hpp: Option<&str>,
    split_out: &SplitSimOutput,
    header_name: &str,
    harness_cpp: &str,
    extra_cxx_flags: &[&str],
) -> String {
    let dir = TempDir::new(tag);
    if let Some(rh) = ref_hpp {
        fs::write(dir.path().join("ref.sim.hpp"), rh).expect("write ref.sim.hpp");
    }
    fs::write(dir.path().join(header_name), &split_out.header).expect("write split header");
    let mut cpp_paths = Vec::with_capacity(split_out.units.len() + 1);
    for unit in &split_out.units {
        let p = dir.path().join(&unit.filename);
        fs::write(&p, &unit.source).expect("write split unit");
        cpp_paths.push(p);
    }
    let main_cpp = dir.path().join("main.cpp");
    fs::write(&main_cpp, harness_cpp).expect("write main.cpp");
    cpp_paths.push(main_cpp);

    let obj_paths: Vec<PathBuf> = (0..cpp_paths.len())
        .map(|i| dir.path().join(format!("obj_{i}.o")))
        .collect();
    let next_idx = AtomicUsize::new(0);
    let failed = AtomicBool::new(false);
    let err_msg = std::sync::Mutex::new(String::new());
    let n_workers = 4.min(cpp_paths.len().max(1));

    std::thread::scope(|s| {
        for _ in 0..n_workers {
            s.spawn(|| {
                while !failed.load(Ordering::Relaxed) {
                    let i = next_idx.fetch_add(1, Ordering::Relaxed);
                    if i >= cpp_paths.len() {
                        break;
                    }
                    let mut cmd = Command::new(cxx);
                    cmd.args(["-O2", "-std=c++20"])
                        .args(extra_cxx_flags)
                        .arg("-I")
                        .arg(dir.path())
                        .arg("-c")
                        .arg(&cpp_paths[i])
                        .arg("-o")
                        .arg(&obj_paths[i]);
                    let out = cmd.output().expect("invoke c++ compiler");
                    if !out.status.success() {
                        failed.store(true, Ordering::Relaxed);
                        let mut g = err_msg.lock().unwrap();
                        if g.is_empty() {
                            *g = format!(
                                "compile {} failed:\n{}",
                                cpp_paths[i].display(),
                                String::from_utf8_lossy(&out.stderr)
                            );
                        }
                    }
                }
            });
        }
    });
    assert!(
        !failed.load(Ordering::Relaxed),
        "{}",
        err_msg.into_inner().unwrap()
    );

    let bin = dir.path().join("test_bin");
    let mut link = Command::new(cxx);
    for obj in &obj_paths {
        link.arg(obj);
    }
    link.args(extra_cxx_flags).arg("-o").arg(&bin);
    let lout = link.output().expect("link split binary");
    assert!(
        lout.status.success(),
        "link failed:\n{}",
        String::from_utf8_lossy(&lout.stderr)
    );

    let rout = Command::new(&bin).output().expect("run binary");
    assert!(
        rout.status.success(),
        "test binary `{tag}` failed ({}):\nstdout:\n{}\nstderr:\n{}",
        rout.status,
        String::from_utf8_lossy(&rout.stdout),
        String::from_utf8_lossy(&rout.stderr)
    );
    String::from_utf8_lossy(&rout.stdout).into_owned()
}

#[test]
fn split_open_loop_pipeline_and_vectorization() {
    let cordic_path = repo_root().join("examples/advanced/cordic/cordic.neo");
    let design = compile_neo_project(&cordic_path);
    let ref_hpp = emit_sim(
        &design,
        &SimOptions {
            class_name: Some("RefSim".to_string()),
            ..SimOptions::default()
        },
    )
    .expect("ref emit_sim");
    let split = emit_sim_split(
        &design,
        &SplitSimOptions {
            sim: SimOptions {
                class_name: Some("SplitSim".to_string()),
                codegen_threads: 4,
                ..SimOptions::default()
            },
            max_units: 4,
            header_name: "split.sim.hpp".to_string(),
            unit_stem: "cordic".to_string(),
        },
    )
    .expect("split emit_sim_split");

    let cxx = find_cpp_compiler();
    let harness = r#"
#include "ref.sim.hpp"
#include "split.sim.hpp"
#include <cassert>
#include <cstdint>
#include <vector>

int main() {
    const size_t N = 320;
    std::vector<RefSim::Inputs> ref_in(N);
    std::vector<SplitSim::Inputs> spl_in(N);
    std::vector<int32_t> angles(N);
    for (size_t i = 0; i < N; ++i) {
        int32_t a = static_cast<int32_t>(i * 0x01010101u - 0x40000000u);
        angles[i] = a;
        ref_in[i].angle = static_cast<uint32_t>(a);
        spl_in[i].angle = static_cast<uint32_t>(a);
    }

    RefSim ref;
    SplitSim spl;
    for (size_t i = 0; i < N; ++i) {
        ref.angle = ref_in[i].angle;
        spl.angle = spl_in[i].angle;
        ref.step();
        spl.step();
        assert(ref.cos_out == spl.cos_out);
        assert(ref.sin_out == spl.sin_out);
    }

    RefSim ref_b;
    SplitSim spl_b;
    std::vector<RefSim::Outputs> ref_out(N);
    std::vector<SplitSim::Outputs> spl_out(N);
    ref_b.step_batch(ref_in.data(), ref_out.data(), N);
    spl_b.step_batch(spl_in.data(), spl_out.data(), N);
    for (size_t i = 0; i < N; ++i) {
        assert(ref_out[i].cos_out == spl_out[i].cos_out);
        assert(ref_out[i].sin_out == spl_out[i].sin_out);
    }

    SplitSim spl_s;
    std::vector<uint32_t> in_soa(N), cos_soa(N), sin_soa(N);
    for (size_t i = 0; i < N; ++i) in_soa[i] = spl_in[i].angle;
    spl_s.step_batch_soa(in_soa.data(), cos_soa.data(), sin_soa.data(), N);
    for (size_t i = 0; i < N; ++i) {
        assert(cos_soa[i] == spl_out[i].cos_out);
        assert(sin_soa[i] == spl_out[i].sin_out);
    }
    return 0;
}
"#;
    parallel_compile_split_and_run(
        "cordic",
        cxx,
        Some(&ref_hpp),
        &split,
        "split.sim.hpp",
        harness,
        &[],
    );

    if let Some(clang) = find_clang() {
        let dir = TempDir::new("cordic_vec_diag");
        fs::write(dir.path().join("split.sim.hpp"), &split.header).unwrap();
        let batch_unit = split
            .units
            .iter()
            .find(|u| u.source.contains("step_batch_") && u.source.contains("_soa("))
            .expect("batch soa unit");
        let unit_path = dir.path().join(&batch_unit.filename);
        fs::write(&unit_path, &batch_unit.source).unwrap();
        let obj_path = dir.path().join("batch.o");
        let out = Command::new(clang)
            .args([
                "-O3",
                "-std=c++20",
                "-march=native",
                "-DNDEBUG",
                "-Rpass=loop-vectorize",
                "-I",
            ])
            .arg(dir.path())
            .arg("-c")
            .arg(&unit_path)
            .arg("-o")
            .arg(&obj_path)
            .output()
            .expect("clang vectorize check");
        assert!(out.status.success());
        let diag = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            diag.contains("vectorized loop"),
            "expected Clang loop-vectorize remark on split SoA TU, got:\n{diag}"
        );
    }
}

#[test]
fn split_closed_loop_ram_wide_and_unpacked_array() {
    let src = r#"
module Ram192(clk: Clock) {
  input raddr(Dynamic(clk)): Array(Bits(4), 1);
  output rdata(Dynamic(clk)): Array(Bits(192), 1);
  input waddr(Dynamic(clk)): Array(Bits(4), 1);
  input wdata(Dynamic(clk)): Array(Bits(192), 1);
  input wmask(Dynamic(clk)): Array(Bits(24), 1);
} {
  memory(clk, 16, true, 0);
}

@top
module ClosedTop(clk: Clock(reset: sync)) {
  input we(Dynamic(clk)): Bits(1);
  input addr(Dynamic(clk)): Bits(4);
  input din(Dynamic(clk)): Int(192);
  output dout(Dynamic(clk)): Int(192);
  output arr_sum(Dynamic(clk)): Int(32);
} {
  let t = Dynamic(clk);
  mod sram = Ram192(clk);
  reg arr(t): Array(Int(32), 4) = 0;
  reg acc(t): Int(192) = 0#192;

  assign {
    sram.raddr[0] = addr;
    sram.waddr[0] = addr;
    sram.wdata[0] = din{191:0};
    sram.wmask[0] = if we { 0xFFFFFF#24 } else { 0#24 };
  }

  seq clk {
    arr.write(addr{1:0}, (din{31:0} ^ acc{31:0}).asInt());
    acc = (acc + 1#192) ^ din;
  }
  assign dout = sram.rdata[0].asInt() ^ acc;
  assign arr_sum = arr[0] + arr[1] + arr[2] + arr[3];
}
"#;
    let design = compile_neo_source(src);
    let ref_hpp = emit_sim(
        &design,
        &SimOptions {
            class_name: Some("RefSim".to_string()),
            ..SimOptions::default()
        },
    )
    .expect("ref");
    let split = emit_sim_split(
        &design,
        &SplitSimOptions {
            sim: SimOptions {
                class_name: Some("SplitSim".to_string()),
                codegen_threads: 4,
                ..SimOptions::default()
            },
            max_units: 4,
            header_name: "split.sim.hpp".to_string(),
            unit_stem: "closed".to_string(),
        },
    )
    .expect("split");

    let cxx = find_cpp_compiler();
    let harness = r#"
#include "ref.sim.hpp"
#include "split.sim.hpp"
#include <cassert>
#include <cstring>

int main() {
    RefSim ref;
    SplitSim spl;
    ref.step_reset();
    spl.step_reset();

    uint64_t rng = 0x9e3779b97f4a7c15ULL;
    auto next_u64 = [&]() {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        return rng;
    };

    for (int cyc = 0; cyc < 300; ++cyc) {
        uint8_t we = static_cast<uint8_t>(next_u64() & 1);
        uint8_t addr = static_cast<uint8_t>(next_u64() & 0xF);
        uint64_t w0 = next_u64(), w1 = next_u64(), w2 = next_u64();
        auto din = neo_sim::BitVec<192>::from_words({w0, w1, w2});
        ref.we = we; ref.addr = addr; ref.din = din;
        spl.we = we; spl.addr = addr; spl.din = din;
        if (cyc % 47 == 0) {
            ref.step_reset();
            spl.step_reset();
        } else {
            ref.step();
            spl.step();
        }
        assert(ref.dout == spl.dout);
        assert(ref.arr_sum == spl.arr_sum);
    }
    return 0;
}
"#;
    parallel_compile_split_and_run(
        "closed_ram_wide",
        cxx,
        Some(&ref_hpp),
        &split,
        "split.sim.hpp",
        harness,
        &[],
    );
}

#[test]
fn split_processor_example() {
    let entry = repo_root().join("examples/advanced/processor/neo.toml");
    let design = compile_neo_project(&entry);
    let ref_hpp = emit_sim(
        &design,
        &SimOptions {
            class_name: Some("RefSim".to_string()),
            ..SimOptions::default()
        },
    )
    .expect("ref processor");
    let split = emit_sim_split(
        &design,
        &SplitSimOptions {
            sim: SimOptions {
                class_name: Some("SplitSim".to_string()),
                codegen_threads: 4,
                ..SimOptions::default()
            },
            max_units: 4,
            header_name: "split.sim.hpp".to_string(),
            unit_stem: "proc".to_string(),
        },
    )
    .expect("split processor");

    let cxx = find_cpp_compiler();
    let harness = r#"
#include "ref.sim.hpp"
#include "split.sim.hpp"
#include <cassert>
#include <cstdint>

int main() {
    RefSim ref;
    SplitSim spl;
    for (int i = 0; i < 4; ++i) {
        ref.step_reset();
        spl.step_reset();
    }
    uint64_t rng = 0x123456789abcdef0ULL;
    for (int cyc = 0; cyc < 500; ++cyc) {
        rng = rng * 6364136223846793005ULL + 1ULL;
        uint8_t fv = (cyc % 5 != 0) ? 1 : 0;
        uint32_t insn = static_cast<uint32_t>(rng >> 32);
        ref.fetch_valid = fv;
        spl.fetch_valid = fv;
        ref.insn = insn;
        spl.insn = insn;
        ref.step();
        spl.step();
        assert(ref.pc == spl.pc);
        assert(ref.fetch_ready == spl.fetch_ready);
        assert(ref.commit == spl.commit);
        assert(ref.commit_pc == spl.commit_pc);
        assert(ref.commit_rd == spl.commit_rd);
        assert(ref.commit_data == spl.commit_data);
        assert(ref.redirect == spl.redirect);
        assert(ref.dual_issue == spl.dual_issue);
        assert(ref.out_of_order == spl.out_of_order);
    }
    return 0;
}
"#;
    parallel_compile_split_and_run(
        "processor",
        cxx,
        Some(&ref_hpp),
        &split,
        "split.sim.hpp",
        harness,
        &[],
    );
}

#[test]
fn split_assertions_capture_in_step_and_run() {
    let src = r#"
@top
module AssertTop(clk: Clock(reset: sync)) {
  input arm(Dynamic(clk)): Bits(1);
  input val(Dynamic(clk)): Int(16);
  output count(Dynamic(clk)): Int(16);
} {
  let t = Dynamic(clk);
  reg r_cnt(t): Int(16) = 0#16;
  seq clk {
    r_cnt = r_cnt + val;
    assert(arm == 0#1 || r_cnt != 10#16, "boom_on_10");
  }
  assign count = r_cnt;
}
"#;
    let design = compile_neo_source(src);
    let ref_hpp = emit_sim(
        &design,
        &SimOptions {
            class_name: Some("RefSim".to_string()),
            ..SimOptions::default()
        },
    )
    .expect("ref assert");
    let split = emit_sim_split(
        &design,
        &SplitSimOptions {
            sim: SimOptions {
                class_name: Some("SplitSim".to_string()),
                ..SimOptions::default()
            },
            max_units: 4,
            header_name: "split.sim.hpp".to_string(),
            unit_stem: "assert_dut".to_string(),
        },
    )
    .expect("split assert");

    let cxx = find_cpp_compiler();
    let harness = r#"
#include "ref.sim.hpp"
#include "split.sim.hpp"
#include <cassert>
#include <cstring>

int main() {
    // 1. Test `step()` assertion capture and state preservation.
    {
        RefSim ref;
        SplitSim spl;
        ref.neo_capture_assertions = true;
        spl.neo_capture_assertions = true;
        ref.step_reset();
        spl.step_reset();
        for (int i = 0; i < 6; ++i) {
            ref.arm = (i >= 4) ? 1 : 0;
            spl.arm = (i >= 4) ? 1 : 0;
            ref.val = 2;
            spl.val = 2;
            ref.step();
            spl.step();
            assert(ref.count == spl.count);
            assert((ref.neo_assertion_failure != nullptr) == (spl.neo_assertion_failure != nullptr));
            if (ref.neo_assertion_failure) {
                assert(std::strcmp(ref.neo_assertion_failure, spl.neo_assertion_failure) == 0);
                assert(std::strstr(spl.neo_assertion_failure, "boom_on_10") != nullptr);
                assert(i == 5);
                assert(spl.count == 10);
                break;
            }
        }
    }

    // 2. Test `run()` assertion capture and exact `_it` cycle count.
    {
        RefSim ref;
        SplitSim spl;
        ref.neo_capture_assertions = true;
        spl.neo_capture_assertions = true;
        ref.step_reset();
        spl.step_reset();

        uint64_t r_cyc = 0;
        uint64_t r_done = ref.run([&](const RefSim::Outputs&, RefSim::Inputs& in) -> bool {
            in.arm = (r_cyc >= 4) ? 1 : 0;
            in.val = 2;
            ++r_cyc;
            return true;
        }, 20);

        uint64_t s_cyc = 0;
        uint64_t s_done = spl.run([&](const SplitSim::Outputs&, SplitSim::Inputs& in) -> bool {
            in.arm = (s_cyc >= 4) ? 1 : 0;
            in.val = 2;
            ++s_cyc;
            return true;
        }, 20);

        assert(r_done == s_done);
        assert(r_done == 5);
        assert(ref.count == spl.count);
        assert(ref.neo_assertion_failure && spl.neo_assertion_failure);
        assert(std::strcmp(ref.neo_assertion_failure, spl.neo_assertion_failure) == 0);
    }
    return 0;
}
"#;
    parallel_compile_split_and_run(
        "assert_capture",
        cxx,
        Some(&ref_hpp),
        &split,
        "split.sim.hpp",
        harness,
        &[],
    );
}

#[test]
fn split_traced_and_interactive_split() {
    let src = r#"
@top
module TracedTop(clk: Clock(reset: sync)) {
  input x(Dynamic(clk)): Int(16);
  output y(Dynamic(clk)): Int(16);
} {
  let t = Dynamic(clk);
  reg q0(t): Int(16) = 1#16;
  reg q1(t): Int(16) = 2#16;
  logic sum(t): Int(16) = q0 + x;
  seq clk {
    q0 = q1 ^ sum;
    q1 = q0 + 3#16;
  }
  assign y = q0 + q1;
}
"#;
    let design = compile_neo_source(src);
    assert!(!should_split_interactive(&design));

    let ref_hpp = emit_sim(
        &design,
        &SimOptions {
            class_name: Some("RefSim".to_string()),
            fuse_pipelines: false,
            enable_trace: true,
            ..SimOptions::default()
        },
    )
    .expect("ref traced");
    let split = emit_sim_split(
        &design,
        &SplitSimOptions {
            sim: SimOptions {
                class_name: Some("SplitSim".to_string()),
                fuse_pipelines: false,
                enable_trace: true,
                codegen_threads: 4,
                ..SimOptions::default()
            },
            max_units: 4,
            header_name: "split.sim.hpp".to_string(),
            unit_stem: "traced".to_string(),
        },
    )
    .expect("split traced");

    let cxx = find_cpp_compiler();
    let harness = r#"
#include "ref.sim.hpp"
#include "split.sim.hpp"
#include <cassert>
#include <cstring>
#include <string>
#include <vector>

int main() {
    RefSim ref;
    SplitSim spl;
    assert(std::strcmp(RefSim::neowave_header_json(), SplitSim::neowave_header_json()) == 0);
    ref.step_reset();
    spl.step_reset();

    auto r_snap = ref.snapshot_state();
    auto s_snap = spl.snapshot_state();
    for (int i = 0; i < 20; ++i) {
        ref.x = i * 7 + 3;
        spl.x = i * 7 + 3;
        ref.step();
        spl.step();
        assert(ref.y == spl.y);
        std::vector<std::string> rh, sh;
        ref.read_traced_hex(rh);
        spl.read_traced_hex(sh);
        assert(rh == sh);
    }
    ref.restore_state(r_snap);
    spl.restore_state(s_snap);
    assert(ref.y == spl.y);
    return 0;
}
"#;
    parallel_compile_split_and_run(
        "traced",
        cxx,
        Some(&ref_hpp),
        &split,
        "split.sim.hpp",
        harness,
        &[],
    );

    // Also test emit_interactive_split end-to-end executable (`--cycles 5`).
    let inter_split = emit_interactive_split(&design, 4, 2).expect("emit_interactive_split");
    let dir = TempDir::new("inter_split_exe");
    fs::write(dir.path().join("TracedTop.sim.hpp"), &inter_split.header).unwrap();
    let mut obj_paths = Vec::new();
    for (idx, u) in inter_split.units.iter().enumerate() {
        let cp = dir.path().join(&u.filename);
        let op = dir.path().join(format!("u_{idx}.o"));
        fs::write(&cp, &u.source).unwrap();
        let st = Command::new(cxx)
            .args(["-O2", "-std=c++20", "-I"])
            .arg(dir.path())
            .arg("-c")
            .arg(&cp)
            .arg("-o")
            .arg(&op)
            .output()
            .unwrap();
        assert!(st.status.success(), "{}", String::from_utf8_lossy(&st.stderr));
        obj_paths.push(op);
    }
    let bin = dir.path().join("inter_sim");
    let mut lcmd = Command::new(cxx);
    for op in &obj_paths {
        lcmd.arg(op);
    }
    let lst = lcmd.arg("-o").arg(&bin).output().unwrap();
    assert!(lst.status.success());

    let nw_path = dir.path().join("out.neowave");
    let vcd_path = dir.path().join("out.vcd");
    let run_out = Command::new(&bin)
        .args(["--cycles", "5", "--reset-cycles", "2", "--wave"])
        .arg(&nw_path)
        .arg("--vcd")
        .arg(&vcd_path)
        .output()
        .unwrap();
    assert!(run_out.status.success());
    assert!(fs::read_to_string(&nw_path).unwrap().contains("TracedTop"));
    assert!(fs::read_to_string(&vcd_path).unwrap().contains("$end"));
}

#[test]
fn split_multicore_domains_repcut_and_swarm() {
    // 1. Multi-clock independent domains MT (`step_domains_parallel`)
    let mc_src = r#"
@top
module DualClk(clk_a: Clock(reset: sync), clk_b: Clock(reset: sync)) {
  input ia(Dynamic(clk_a)): Int(32);
  input ib(Dynamic(clk_b)): Int(32);
  output oa(Dynamic(clk_a)): Int(32);
  output ob(Dynamic(clk_b)): Int(32);
} {
  reg ra(Dynamic(clk_a)): Int(32) = 1#32;
  reg rb(Dynamic(clk_b)): Int(32) = 2#32;
  seq clk_a { ra = ra + ia; }
  seq clk_b { rb = rb ^ ib; }
  assign oa = ra;
  assign ob = rb;
}
"#;
    let mc_design = compile_neo_source(mc_src);
    let mc_ref = emit_sim(
        &mc_design,
        &SimOptions {
            class_name: Some("RefSim".to_string()),
            threads: 4,
            ..SimOptions::default()
        },
    )
    .expect("ref mc");
    let mc_split = emit_sim_split(
        &mc_design,
        &SplitSimOptions {
            sim: SimOptions {
                class_name: Some("SplitSim".to_string()),
                threads: 4,
                codegen_threads: 4,
                ..SimOptions::default()
            },
            max_units: 4,
            header_name: "split.sim.hpp".to_string(),
            unit_stem: "mc".to_string(),
        },
    )
    .expect("split mc");
    assert!(mc_split.report.independent_clock_domains);

    let cxx = find_cpp_compiler();
    let mc_harness = r#"
#include "ref.sim.hpp"
#include "split.sim.hpp"
#include <cassert>

int main() {
    RefSim ref;
    SplitSim spl;
    ref.ia = 5; spl.ia = 5;
    ref.ib = 9; spl.ib = 9;
    ref.step_domains_parallel(10, 7);
    spl.step_domains_parallel(10, 7);
    assert(ref.oa == spl.oa);
    assert(ref.ob == spl.ob);

    SplitSimSwarm swarm(4, 2);
    swarm.for_each_parallel([](size_t, SplitSim& s) noexcept { s.ia = 3; });
    swarm.step_all_domains_parallel(4, 2);
    return 0;
}
"#;
    // Wait: Swarm only has `for_each_parallel` / `instance(i)` for multi-clock. Test `for_each_parallel` + `instance`:
    let mc_harness = mc_harness.replace(
        "swarm.step_all_domains_parallel(4, 2);",
        "swarm.for_each_parallel([](size_t, SplitSim& s) noexcept { s.step_clk_a_reset(); s.step_clk_b_reset(); s.step_domains_parallel(4, 2); }); assert(swarm.instance(0).oa == 13);",
    );
    parallel_compile_split_and_run(
        "mc_indep",
        cxx,
        Some(&mc_ref),
        &mc_split,
        "split.sim.hpp",
        &mc_harness,
        &[],
    );

    // 2. RepCut partitioned single-clock MT (`threads = 2, force_partition: true`) + Swarm
    let rc_src = r#"
@top
module RepCutTop(clk: Clock(reset: sync)) {
  input x(Dynamic(clk)): Int(32);
  output y(Dynamic(clk)): Int(32);
} {
  let t = Dynamic(clk);
  reg a0(t): Int(32) = 1#32;
  reg a1(t): Int(32) = 2#32;
  reg b0(t): Int(32) = 3#32;
  reg b1(t): Int(32) = 4#32;
  reg c0(t): Int(32) = 5#32;
  reg c1(t): Int(32) = 6#32;
  reg d0(t): Int(32) = 7#32;
  reg d1(t): Int(32) = 8#32;
  seq clk {
    a0 = a0 + x + d1;
    a1 = a0 ^ a1;
    b0 = b0 + a1;
    b1 = b0 ^ b1;
    c0 = c0 + b1;
    c1 = c0 ^ c1;
    d0 = d0 + c1;
    d1 = d0 ^ d1;
  }
  assign y = a1 ^ b1 ^ c1 ^ d1;
}
"#;
    let rc_design = compile_neo_source(rc_src);
    let rc_ref = emit_sim(
        &rc_design,
        &SimOptions {
            class_name: Some("RefSim".to_string()),
            threads: 2,
            force_partition: true,
            ..SimOptions::default()
        },
    )
    .expect("ref repcut");
    let rc_split = emit_sim_split(
        &rc_design,
        &SplitSimOptions {
            sim: SimOptions {
                class_name: Some("SplitSim".to_string()),
                threads: 2,
                force_partition: true,
                codegen_threads: 2,
                ..SimOptions::default()
            },
            max_units: 4,
            header_name: "split.sim.hpp".to_string(),
            unit_stem: "repcut".to_string(),
        },
    )
    .expect("split repcut");

    let rc_harness = r#"
#include "ref.sim.hpp"
#include "split.sim.hpp"
#include <cassert>

int main() {
    RefSim ref;
    SplitSim spl;
    ref.step_reset();
    spl.step_reset();
    for (int i = 0; i < 64; ++i) {
        ref.x = i * 17 + 1;
        spl.x = i * 17 + 1;
        ref.step();
        spl.step();
        assert(ref.y == spl.y);
    }

    SplitSimSwarm swarm(3, 2);
    swarm.reset_all(1);
    swarm.for_each_parallel([](size_t idx, SplitSim& s) noexcept { s.x = static_cast<uint32_t>(idx + 1); });
    swarm.step_all(10);
    return 0;
}
"#;
    parallel_compile_split_and_run(
        "repcut_swarm",
        cxx,
        Some(&rc_ref),
        &rc_split,
        "split.sim.hpp",
        rc_harness,
        &[],
    );
}

fn build_large_synthetic_source() -> String {
    use std::fmt::Write as _;
    let mut s = String::new();
    s.push_str(
        "@top
module LargeSynth(clk: Clock(reset: sync)) {
  input en0(Dynamic(clk)): Bits(1);
  input en1(Dynamic(clk)): Bits(1);
  input din(Dynamic(clk)): Int(64);
  output out_main(Dynamic(clk)): Int(64);
  output out_alt(Dynamic(clk)): Int(64);
} {
  let t = Dynamic(clk);
",
    );
    for i in 0..80 {
        let _ = writeln!(s, "  reg r_{i}(t): Int(64) = {i}#64;");
        let _ = writeln!(s, "  reg ra_{i}(t): Int(64) = {}#64;", i + 100);
    }
    // Unguarded comb chain (> 1600 lines across writes + guards -> triggers Frame & _comb_ chunking + zero-init skip)
    for i in 0..1700 {
        let a = i % 80;
        let b = (i + 7) % 80;
        if i == 0 {
            let _ = writeln!(s, "  logic uc_{i}(t): Int(64) = r_{a} ^ din;");
        } else {
            let _ = writeln!(
                s,
                "  logic uc_{i}(t): Int(64) = (uc_{} + r_{b}) ^ {}#64;",
                i - 1,
                (i as u64) * 3 + 1
            );
        }
    }
    // Guarded comb chains (> 100 nodes under en0 and en1 -> triggers _gblk_ outlining)
    for g in 0..2 {
        for i in 0..140 {
            let reg_i = (i + g * 13) % 80;
            if i == 0 {
                let _ = writeln!(
                    s,
                    "  logic gc{g}_{i}(t): Int(64) = if en{g} {{ r_{reg_i} + din }} else {{ 0#64 }};"
                );
            } else {
                let _ = writeln!(
                    s,
                    "  logic gc{g}_{i}(t): Int(64) = if en{g} {{ gc{g}_{} ^ ra_{reg_i} }} else {{ 0#64 }};",
                    i - 1
                );
            }
        }
    }
    // Large state-only comb chain (> 1600 nodes -> triggers _EvalStateCombFrame + _esc_comb_* chunking)
    for i in 0..1650 {
        let a = i % 80;
        let b = (i * 5 + 3) % 80;
        if i == 0 {
            let _ = writeln!(s, "  logic sc_{i}(t): Int(64) = r_{a} + ra_{b};");
        } else {
            let _ = writeln!(
                s,
                "  logic sc_{i}(t): Int(64) = sc_{} ^ (r_{a} + {i}#64);",
                i - 1
            );
        }
    }

    s.push_str("  seq clk {\n");
    s.push_str("    if en0 {\n");
    for i in 0..80 {
        let j = (i + 1) % 80;
        let _ = writeln!(s, "      r_{i} = r_{j} ^ gc0_139 ^ uc_1699;");
    }
    s.push_str("    };\n");
    s.push_str("    if en1 {\n");
    for i in 0..80 {
        let j = (i + 3) % 80;
        let _ = writeln!(s, "      ra_{i} = ra_{j} + gc1_139 + uc_{};", 1600 + i);
    }
    s.push_str("    } else {\n");
    for i in 0..80 {
        let _ = writeln!(s, "      ra_{i} = ra_{i} ^ uc_{};", 1500 + i);
    }
    s.push_str("    };\n");
    s.push_str("  }\n");
    s.push_str("  assign out_main = sc_1649;\n");
    s.push_str("  assign out_alt = r_0 ^ ra_79;\n");
    s.push_str("}\n");
    s
}

#[test]
fn split_codegen_threads_determinism() {
    let entry = repo_root().join("examples/advanced/processor/neo.toml");
    let design = compile_neo_project(&entry);
    let make_opts = |threads| SplitSimOptions {
        sim: SimOptions {
            class_name: Some("ProcSim".to_string()),
            codegen_threads: threads,
            ..SimOptions::default()
        },
        max_units: 4,
        header_name: "Proc.sim.hpp".to_string(),
        unit_stem: "proc".to_string(),
    };
    let s1 = emit_sim_split(&design, &make_opts(1)).expect("split 1");
    let s4 = emit_sim_split(&design, &make_opts(4)).expect("split 4");
    assert_eq!(s1.header, s4.header);
    assert_eq!(s1.units.len(), s4.units.len());
    for (u1, u4) in s1.units.iter().zip(s4.units.iter()) {
        assert_eq!(u1.filename, u4.filename);
        assert_eq!(u1.source, u4.source);
    }

    let large = compile_neo_source(&build_large_synthetic_source());
    let l1 = emit_sim_split(&large, &make_opts(1)).expect("large 1");
    let l4 = emit_sim_split(&large, &make_opts(4)).expect("large 4");
    assert_eq!(l1.header, l4.header);
    assert_eq!(l1.units.len(), l4.units.len());
    for (u1, u4) in l1.units.iter().zip(l4.units.iter()) {
        assert_eq!(u1.filename, u4.filename);
        assert_eq!(u1.source, u4.source);
    }
}

#[test]
fn split_large_synthetic_outlining_chunking_and_gcc_check() {
    let src = build_large_synthetic_source();
    let design = compile_neo_source(&src);
    assert!(should_split_interactive(&design));

    let ref_hpp = emit_sim(
        &design,
        &SimOptions {
            class_name: Some("RefSim".to_string()),
            ..SimOptions::default()
        },
    )
    .expect("ref large");
    let split = emit_sim_split(
        &design,
        &SplitSimOptions {
            sim: SimOptions {
                class_name: Some("SplitSim".to_string()),
                codegen_threads: 4,
                ..SimOptions::default()
            },
            max_units: 8,
            header_name: "split.sim.hpp".to_string(),
            unit_stem: "large".to_string(),
        },
    )
    .expect("split large");

    assert!(split.units.len() >= 4, "expected multiple split units");
    assert!(
        split.header.contains("_comb_"),
        "expected Frame comb chunking in header:\n{}",
        &split.header[..split.header.len().min(4096)]
    );
    assert!(
        split.header.contains("_sblk_") || split.header.contains("_gblk_"),
        "expected outlined guarded block helpers in header"
    );

    let cxx = find_cpp_compiler();
    let harness = r#"
#include "ref.sim.hpp"
#include "split.sim.hpp"
#include <cassert>

int main() {
    RefSim ref;
    SplitSim spl;
    ref.step_reset();
    spl.step_reset();
    for (int cyc = 0; cyc < 100; ++cyc) {
        uint8_t e0 = (cyc % 3 == 0) ? 1 : 0;
        uint8_t e1 = (cyc % 5 == 0) ? 1 : 0;
        uint64_t d = static_cast<uint64_t>(cyc) * 0x9e3779b97f4a7c15ULL + 17ULL;
        ref.en0 = e0; ref.en1 = e1; ref.din = d;
        spl.en0 = e0; spl.en1 = e1; spl.din = d;
        ref.step();
        spl.step();
        assert(ref.out_main == spl.out_main);
        assert(ref.out_alt == spl.out_alt);
    }
    // Also exercise thin `run()`.
    uint64_t r_it = 0, s_it = 0;
    ref.run([&](const RefSim::Outputs& o, RefSim::Inputs& i) -> bool {
        if (r_it >= 50) return false;
        i.en0 = (r_it % 2);
        i.en1 = ((r_it + 1) % 2);
        i.din = r_it + o.out_main;
        ++r_it;
        return true;
    }, 60);
    spl.run([&](const SplitSim::Outputs& o, SplitSim::Inputs& i) -> bool {
        if (s_it >= 50) return false;
        i.en0 = (s_it % 2);
        i.en1 = ((s_it + 1) % 2);
        i.din = s_it + o.out_main;
        ++s_it;
        return true;
    }, 60);
    assert(ref.out_main == spl.out_main);
    assert(ref.out_alt == spl.out_alt);
    return 0;
}
"#;
    parallel_compile_split_and_run(
        "large_synth",
        cxx,
        Some(&ref_hpp),
        &split,
        "split.sim.hpp",
        harness,
        &[],
    );

    if has_gxx() {
        parallel_compile_split_and_run(
            "large_synth_gcc",
            "g++",
            None,
            &split,
            "split.sim.hpp",
            r#"#include "split.sim.hpp"
int main() { SplitSim s; s.step(); return 0; }"#,
            &["-Werror=attributes"],
        );
    }
}

#[test]
fn split_frame_locals_zero_struct_and_parent_frame_ref() {
    let src = build_large_synthetic_source();
    let design = compile_neo_source(&src);
    let ref_hpp = emit_sim(
        &design,
        &SimOptions {
            class_name: Some("RefSim".to_string()),
            enable_trace: false,
            ..SimOptions::default()
        },
    )
    .expect("ref large");
    let split = emit_sim_split(
        &design,
        &SplitSimOptions {
            sim: SimOptions {
                class_name: Some("SplitSim".to_string()),
                enable_trace: false,
                codegen_threads: 4,
                ..SimOptions::default()
            },
            max_units: 8,
            header_name: "split.sim.hpp".to_string(),
            unit_stem: "large_opt".to_string(),
        },
    )
    .expect("split large");

    assert!(
        split.header.contains("struct _Step_clkFrame {"),
        "expected _Step_clkFrame in header"
    );
    let step_frame = split
        .header
        .split("struct _Step_clkFrame {")
        .nth(1)
        .and_then(|s| s.split("\n  };").next())
        .expect("_Step_clkFrame body");
    assert!(
        step_frame.contains("struct _Z {"),
        "expected grouped zero-init struct _Z in _Step_clkFrame:\n{step_frame}"
    );
    assert!(
        !step_frame.contains("w_uc_50;"),
        "single-owner intermediate wire w_uc_50 should stay chunk-local out of _Step_clkFrame:\n{step_frame}"
    );
    assert!(
        split.header.contains("(const _Step_clkFrame& _pf) noexcept;"),
        "expected outlined gated group to take const _Step_clkFrame& _pf:\n{}",
        &split.header[..split.header.len().min(6144)]
    );
    assert!(
        split.units.iter().any(|u| u.source.contains("_f._z = {};")),
        "expected single _f._z = {{}}; initialization across split units"
    );

    let cxx = find_cpp_compiler();
    let harness = r#"
#include "ref.sim.hpp"
#include "split.sim.hpp"
#include <cassert>

int main() {
    RefSim ref;
    SplitSim spl;
    ref.step_reset();
    spl.step_reset();
    for (int cyc = 0; cyc < 80; ++cyc) {
        uint8_t e0 = (cyc % 2 == 0) ? 1 : 0;
        uint8_t e1 = (cyc % 3 == 0) ? 1 : 0;
        uint64_t d = static_cast<uint64_t>(cyc) * 0x517cc1b727220a95ULL + 31ULL;
        ref.en0 = e0; ref.en1 = e1; ref.din = d;
        spl.en0 = e0; spl.en1 = e1; spl.din = d;
        ref.step();
        spl.step();
        assert(ref.out_main == spl.out_main);
        assert(ref.out_alt == spl.out_alt);
    }
    return 0;
}
"#;
    parallel_compile_split_and_run(
        "large_frame_opts",
        cxx,
        Some(&ref_hpp),
        &split,
        "split.sim.hpp",
        harness,
        &[],
    );
    if has_gxx() {
        parallel_compile_split_and_run(
            "large_frame_opts_gcc",
            "g++",
            None,
            &split,
            "split.sim.hpp",
            r#"#include "split.sim.hpp"
int main() { SplitSim s; s.step(); return 0; }"#,
            &["-Werror=attributes"],
        );
    }
}

#[test]
fn outlined_large_seq_case_and_comb_block_matches_mono() {
    use std::fmt::Write;

    let mut src = String::from(
        "@top module Top(clk: Clock(reset: sync)) {\n\
           input sel(Dynamic(clk)): Int(8);\n\
           input din(Dynamic(clk)): Bits(16);\n\
           input en0(Dynamic(clk)): Bits(64);\n\
           input en1(Dynamic(clk)): Bits(64);\n\
           output out_a(Dynamic(clk)): Bits(16);\n\
           output out_b(Dynamic(clk)): Bits(16);\n\
           output out_comb(Dynamic(clk)): Bits(16);\n\
           output out_war_dst(Dynamic(clk)): Bits(8);\n\
         } {\n\
           let t = Dynamic(clk);\n",
    );
    for r in 0..12 {
        let _ = writeln!(src, "  reg r_{r}(t): Bits(16) = 0;");
    }
    for i in 0..128 {
        let _ = writeln!(src, "  logic w_{i}(t): Bits(16);");
    }
    src.push_str(
        "  logic war_tmp(t): Bits(16);\n\
           logic war_dst(t): Bits(8);\n\
           seq clk {\n\
             case sel {\n",
    );
    for i in 0..128 {
        let _ = write!(src, "      {i}#8 => {{");
        for r in 0..12 {
            let c = ((i * 17 + r * 31 + 3) & 0xFFFF) as u16;
            let _ = write!(src, " r_{r} = din ^ {c}#16;");
        }
        src.push_str(" },\n");
    }
    src.push_str("      _ => {");
    for r in 0..12 {
        let c = ((0xAA55usize ^ (r * 0x1111)) & 0xFFFF) as u16;
        let _ = write!(src, " r_{r} = din ^ {c}#16;");
    }
    src.push_str(
        " },\n\
             };\n\
           }\n\
           comb {\n",
    );
    for i in 0..128 {
        let en = if i < 64 { "en0" } else { "en1" };
        let bit = i % 64;
        let _ = writeln!(
            src,
            "    if ({en}{{{bit}}}) {{ w_{i} = r_0 ^ {}#16; }} else {{ w_{i} = r_6 ^ {}#16; }};",
            (i * 7 + 1) & 0xFFFF,
            (i * 11 + 5) & 0xFFFF
        );
    }
    src.push_str(
        "    war_tmp{7:0} = r_0{7:0} ^ 0x09#8;\n\
           war_dst = war_tmp{7:0} ^ 0x0F#8;\n\
           war_tmp{15:8} = r_6{15:8} ^ 0x12#8;\n",
    );
    src.push_str("    out_comb = ");
    for i in 0..128 {
        if i > 0 {
            src.push_str(" ^ ");
        }
        let _ = write!(src, "w_{i}");
    }
    src.push_str(
        " ^ war_tmp;\n\
           out_war_dst = war_dst;\n\
           }\n\
           assign out_a = r_0 ^ r_1 ^ r_2 ^ r_3 ^ r_4 ^ r_5;\n\
           assign out_b = r_6 ^ r_7 ^ r_8 ^ r_9 ^ r_10 ^ r_11;\n\
         }\n",
    );

    let design = compile_neo_source(&src);
    let ref_hpp = emit_sim(
        &design,
        &SimOptions {
            class_name: Some("RefSim".to_string()),
            enable_trace: false,
            ..SimOptions::default()
        },
    )
    .expect("ref large case");
    let split = emit_sim_split(
        &design,
        &SplitSimOptions {
            sim: SimOptions {
                class_name: Some("SplitSim".to_string()),
                enable_trace: false,
                codegen_threads: 4,
                ..SimOptions::default()
            },
            max_units: 8,
            header_name: "split.sim.hpp".to_string(),
            unit_stem: "case_outl".to_string(),
        },
    )
    .expect("split large case");

    let has_c0_g0 = split.header.contains("_c0_g0")
        || split.units.iter().any(|u| u.source.contains("_c0_g0"));
    assert!(
        has_c0_g0,
        "expected outlined seq case group helper _c0_g0 in split output"
    );

    let cxx = find_cpp_compiler();
    let harness = r#"
#include "ref.sim.hpp"
#include "split.sim.hpp"
#include <cassert>
#include <cstdint>

int main() {
    RefSim ref;
    SplitSim spl;
    ref.step_reset();
    spl.step_reset();
    for (uint32_t cyc = 0; cyc < 140; ++cyc) {
        uint8_t sel = static_cast<uint8_t>(cyc);
        uint16_t din = static_cast<uint16_t>(cyc * 0x1357u + 0x2468u);
        uint64_t e0 = 0x5555555555555555ULL ^ (uint64_t(cyc) * 0x9E3779B97F4A7C15ULL);
        uint64_t e1 = 0xAAAAAAAAAAAAAAAAULL ^ (uint64_t(cyc) * 0xBF58476D1CE4E5B9ULL);
        ref.sel = sel; ref.din = din; ref.en0 = e0; ref.en1 = e1;
        spl.sel = sel; spl.din = din; spl.en0 = e0; spl.en1 = e1;
        ref.step();
        spl.step();
        assert(ref.out_a == spl.out_a);
        assert(ref.out_b == spl.out_b);
        assert(ref.out_comb == spl.out_comb);
        assert(ref.out_war_dst == spl.out_war_dst);
    }
    return 0;
}
"#;
    parallel_compile_split_and_run(
        "outlined_case_comb_equiv",
        cxx,
        Some(&ref_hpp),
        &split,
        "split.sim.hpp",
        harness,
        &[],
    );
    if has_gxx() {
        parallel_compile_split_and_run(
            "outlined_case_comb_gcc",
            "g++",
            None,
            &split,
            "split.sim.hpp",
            r#"#include "split.sim.hpp"
int main() { SplitSim s; s.step(); return 0; }"#,
            &["-Werror=attributes"],
        );
    }
}

#[test]
fn split_outlined_submodule_equiv_and_gcc_attrs() {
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

    let design = compile_neo_source(src);
    let ref_hpp = emit_sim(
        &design,
        &SimOptions {
            class_name: Some("RefSim".to_string()),
            fuse_pipelines: false,
            enable_trace: true,
            ..SimOptions::default()
        },
    )
    .expect("ref mono submod");
    let split = emit_sim_split(
        &design,
        &SplitSimOptions {
            sim: SimOptions {
                class_name: Some("SplitSim".to_string()),
                enable_trace: false,
                codegen_threads: 4,
                ..SimOptions::default()
            },
            max_units: 8,
            header_name: "split.sim.hpp".to_string(),
            unit_stem: "submod16".to_string(),
        },
    )
    .expect("split submod");

    assert!(
        split.header.contains("struct _SubMod_0_"),
        "expected _SubMod_0_ declaration in split header"
    );
    assert!(
        split
            .units
            .iter()
            .any(|u| u.source.contains("_SubMod_0_::step_steady")),
        "expected out-of-line _SubMod_0_::step_steady in split units"
    );

    let cxx = find_cpp_compiler();
    let harness = r#"
#include "ref.sim.hpp"
#include "split.sim.hpp"
#include <cassert>
#include <cstdint>

int main() {
    RefSim ref;
    SplitSim spl;
    ref.step_reset();
    spl.step_reset();
    for (uint32_t cyc = 0; cyc < 40; ++cyc) {
        ref.en = spl.en = (cyc % 4 != 0) ? 1 : 0;
        ref.op = spl.op = uint8_t(cyc & 3u);
        ref.x = spl.x = int32_t(0x11223344u ^ (cyc * 0x01030507u));
        ref.y = spl.y = int32_t(0x00112233u + (cyc * 0x00010203u));
        ref.step();
        spl.step();
        assert(ref.sum_out == spl.sum_out);
        assert(ref.tap_out == spl.tap_out);
    }
    return 0;
}
"#;
    parallel_compile_split_and_run(
        "split_submod_16",
        cxx,
        Some(&ref_hpp),
        &split,
        "split.sim.hpp",
        harness,
        &[],
    );
    if has_gxx() {
        parallel_compile_split_and_run(
            "split_submod_16_gcc",
            "g++",
            None,
            &split,
            "split.sim.hpp",
            r#"#include "split.sim.hpp"
int main() { SplitSim s; s.step(); return 0; }"#,
            &["-Werror=attributes"],
        );
    }
}

#[test]
fn split_repcut_check_assertions_and_partition0_preservation() {
    let src = r#"
@top
module RepCutSplitAssertTop(clk: Clock(reset: sync)) {
  input en_a(Dynamic(clk));
  input en_b(Dynamic(clk));
  input din(Dynamic(clk)): Int(32);
  input fail_b(Dynamic(clk));
  output out_a(Dynamic(clk)): Int(32);
  output out_b(Dynamic(clk)): Int(32);
  output out_cross(Dynamic(clk)): Int(32);
} {
  let t = Dynamic(clk);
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
    let ref_hpp = emit_sim(
        &design,
        &SimOptions {
            class_name: Some("RefSim".to_string()),
            ..SimOptions::default()
        },
    )
    .expect("ref repcut assert");
    let split = emit_sim_split(
        &design,
        &SplitSimOptions {
            sim: SimOptions {
                class_name: Some("SplitSim".to_string()),
                threads: 2,
                force_partition: true,
                codegen_threads: 4,
                ..SimOptions::default()
            },
            max_units: 8,
            header_name: "split.sim.hpp".to_string(),
            unit_stem: "rc_assert".to_string(),
        },
    )
    .expect("split repcut assert");

    let pr = &split.report.intra_cycle_partitions[0].1;
    assert!(pr.applied, "expected RepCut applied: {pr:?}");
    assert_eq!(pr.num_partitions, 2);
    assert!(!split.header.contains("step_clk_serial"));
    assert!(!split.header.contains("_Serial_"));
    assert!(
        !split
            .units
            .iter()
            .any(|u| u.source.contains("step_clk_serial"))
    );
    assert!(split.header.contains("check_clk_assertions"));
    assert!(
        split
            .units
            .iter()
            .any(|u| u.source.contains("check_clk_assertions"))
    );
    let p0_src = split
        .units
        .iter()
        .find_map(|u| {
            u.source
                .split("void SplitSim::step_part_0(")
                .nth(1)
                .and_then(|s| s.split("\n}\n").next())
        })
        .expect("SplitSim::step_part_0 in split units");
    assert!(!p0_src.contains("p1_boom"));
    let p1_src = split
        .units
        .iter()
        .find_map(|u| {
            u.source
                .split("void SplitSim::step_part_1(")
                .nth(1)
                .and_then(|s| s.split("\n}\n").next())
        })
        .expect("SplitSim::step_part_1 in split units");
    assert!(p1_src.contains("p1_boom"));

    let cxx = find_cpp_compiler();
    let harness = r#"
#include "ref.sim.hpp"
#include "split.sim.hpp"
#include <cassert>
#include <cstdint>
#include <cstring>

int main() {
    // 1. step_clk() under neo_capture_assertions = true.
    {
        RefSim ref;
        SplitSim spl;
        ref.step_reset();
        spl.step_reset();
        ref.neo_capture_assertions = true;
        spl.neo_capture_assertions = true;

        for (uint64_t c = 0; c < 30; ++c) {
            const uint8_t ea = (c % 2 == 0) ? 1 : 0;
            const uint8_t eb = (c % 3 != 0) ? 1 : 0;
            const int32_t din = static_cast<int32_t>(c * 0x10203u + 17u);
            ref.en_a = spl.en_a = ea;
            ref.en_b = spl.en_b = eb;
            ref.din = spl.din = din;
            ref.fail_b = spl.fail_b = 0;
            ref.step();
            spl.step();
            assert(ref.neo_assertion_failure == nullptr && spl.neo_assertion_failure == nullptr);
            assert(spl.out_a == ref.out_a && spl.out_b == ref.out_b && spl.out_cross == ref.out_cross);
        }

        const int32_t pre_a = ref.out_a;
        const int32_t pre_b = ref.out_b;
        const int32_t pre_cross = ref.out_cross;

        ref.en_a = spl.en_a = 1;
        ref.en_b = spl.en_b = 1;
        ref.din = spl.din = 0x12345678;
        ref.fail_b = spl.fail_b = 1;
        ref.step();
        spl.step();
        assert(ref.neo_assertion_failure != nullptr && spl.neo_assertion_failure != nullptr);
        assert(std::strcmp(ref.neo_assertion_failure, spl.neo_assertion_failure) == 0);
        assert(std::strstr(spl.neo_assertion_failure, "p1_boom") != nullptr);
        assert(spl.out_a == pre_a && ref.out_a == pre_a);
        assert(spl.out_b == pre_b && ref.out_b == pre_b);
        assert(spl.out_cross == pre_cross && ref.out_cross == pre_cross);

        ref.neo_assertion_failure = nullptr;
        spl.neo_assertion_failure = nullptr;
        for (uint64_t c = 0; c < 15; ++c) {
            ref.en_a = spl.en_a = 1;
            ref.en_b = spl.en_b = 1;
            ref.din = spl.din = static_cast<int32_t>(c * 97u + 5u);
            ref.fail_b = spl.fail_b = 0;
            ref.step();
            spl.step();
            assert(spl.neo_assertion_failure == nullptr);
            assert(spl.out_a == ref.out_a && spl.out_b == ref.out_b && spl.out_cross == ref.out_cross);
        }
    }

    // 2. run() under neo_capture_assertions = true.
    {
        RefSim ref;
        SplitSim spl;
        ref.step_reset();
        spl.step_reset();
        ref.neo_capture_assertions = true;
        spl.neo_capture_assertions = true;

        uint64_t r_k = 0, s_k = 0;
        uint64_t r_done = ref.run([&](const RefSim::Outputs& o, RefSim::Inputs& in) -> bool {
            in.en_a = 1;
            in.en_b = (r_k % 2 == 0) ? 1 : 0;
            in.din = static_cast<int32_t>(o.out_a ^ static_cast<int32_t>(r_k * 13u));
            in.fail_b = 0;
            ++r_k;
            return true;
        }, 12);
        uint64_t s_done = spl.run([&](const SplitSim::Outputs& o, SplitSim::Inputs& in) -> bool {
            in.en_a = 1;
            in.en_b = (s_k % 2 == 0) ? 1 : 0;
            in.din = static_cast<int32_t>(o.out_a ^ static_cast<int32_t>(s_k * 13u));
            in.fail_b = 0;
            ++s_k;
            return true;
        }, 12);
        assert(r_done == 12 && s_done == 12);
        assert(ref.neo_assertion_failure == nullptr && spl.neo_assertion_failure == nullptr);
        assert(spl.out_a == ref.out_a && spl.out_b == ref.out_b && spl.out_cross == ref.out_cross);

        int32_t ref_before = 0, spl_before = 0;
        uint64_t r_c = 0, s_c = 0;
        r_done = ref.run([&](const RefSim::Outputs& o, RefSim::Inputs& in) -> bool {
            if (r_c == 5) ref_before = o.out_a;
            in.en_a = 1;
            in.en_b = 1;
            in.din = static_cast<int32_t>(o.out_cross + static_cast<int32_t>(r_c * 31u + 1u));
            in.fail_b = (r_c == 5) ? 1 : 0;
            ++r_c;
            return true;
        }, 20);
        s_done = spl.run([&](const SplitSim::Outputs& o, SplitSim::Inputs& in) -> bool {
            if (s_c == 5) spl_before = o.out_a;
            in.en_a = 1;
            in.en_b = 1;
            in.din = static_cast<int32_t>(o.out_cross + static_cast<int32_t>(s_c * 31u + 1u));
            in.fail_b = (s_c == 5) ? 1 : 0;
            ++s_c;
            return true;
        }, 20);
        assert(r_done == 5 && s_done == 5);
        assert(ref.neo_assertion_failure && spl.neo_assertion_failure);
        assert(std::strcmp(ref.neo_assertion_failure, spl.neo_assertion_failure) == 0);
        assert(spl_before == ref_before);
        assert(spl.out_a == ref_before && ref.out_a == ref_before);
        assert(spl.out_a == ref.out_a && spl.out_b == ref.out_b && spl.out_cross == ref.out_cross);
    }
    return 0;
}
"#;
    parallel_compile_split_and_run(
        "split_repcut_assert",
        cxx,
        Some(&ref_hpp),
        &split,
        "split.sim.hpp",
        harness,
        &[],
    );
    if has_gxx() {
        parallel_compile_split_and_run(
            "split_repcut_assert_gcc",
            "g++",
            None,
            &split,
            "split.sim.hpp",
            r#"#include "split.sim.hpp"
int main() { SplitSim s; s.neo_capture_assertions = true; s.step(); return 0; }"#,
            &["-Werror=attributes"],
        );
    }
}

#[test]
fn split_repcut_framed_assertions_early_late_and_tu_affinity() {
    use std::fmt::Write as _;

    let mut src = String::from(
        "@top\n\
         module BigRepCutSplitTop(clk: Clock(reset: sync)) {\n\
           input en_a(Dynamic(clk));\n\
           input en_b(Dynamic(clk));\n\
           input sel_a(Dynamic(clk));\n\
           input fail_b(Dynamic(clk));\n\
           input din(Dynamic(clk)): Int(32);\n\
           output out_a(Dynamic(clk)): Int(32);\n\
           output out_b(Dynamic(clk)): Int(32);\n\
           output out_cross(Dynamic(clk)): Int(32);\n\
         } {\n\
           let t = Dynamic(clk);\n",
    );
    for i in 0..16 {
        let _ = writeln!(src, "  reg a_{i}(t): Int(32) = {}#32;", i + 1);
    }
    for i in 0..85 {
        let _ = writeln!(src, "  reg sa_{i}(t): Int(32) = {}#32;", i + 201);
    }
    for i in 0..8 {
        let _ = writeln!(src, "  reg b_{i}(t): Int(32) = {}#32;", i + 101);
    }
    // Early chains read by outlined gated groups.
    for i in 0..40 {
        if i == 0 {
            let _ = writeln!(src, "  logic ea_{i}(t): Int(32) = a_0 + din;");
            let _ = writeln!(src, "  logic eb_{i}(t): Int(32) = b_0 ^ din;");
        } else {
            let _ = writeln!(
                src,
                "  logic ea_{i}(t): Int(32) = ea_{} ^ a_{} ^ {}#32;",
                i - 1,
                i % 16,
                i * 7 + 1
            );
            let _ = writeln!(
                src,
                "  logic eb_{i}(t): Int(32) = eb_{} + b_{} + {}#32;",
                i - 1,
                i % 8,
                i * 11 + 3
            );
        }
    }
    // Large late chains read ONLY by base_seq_stmts after gated groups (> 1500 lines each),
    // reading registers (`sa_*`, `b_0`) untouched by the gated groups `en_a`/`en_b`.
    for i in 0..1700 {
        if i == 0 {
            let _ = writeln!(src, "  logic late_a_{i}(t): Int(32) = sa_0 ^ din;");
        } else {
            let _ = writeln!(
                src,
                "  logic late_a_{i}(t): Int(32) = (late_a_{} + sa_{}) ^ {}#32;",
                i - 1,
                i % 85,
                i * 13 + 5
            );
        }
    }
    for i in 0..1550 {
        if i == 0 {
            let _ = writeln!(src, "  logic late_b_{i}(t): Int(32) = b_0 + din;");
        } else {
            let _ = writeln!(
                src,
                "  logic late_b_{i}(t): Int(32) = (late_b_{} ^ b_0) + {}#32;",
                i - 1,
                i * 17 + 7
            );
        }
    }
    // Large combinational assertion cone in partition 1 (> 1500 lines -> triggers _Chk_clkFrame).
    for i in 0..1550 {
        if i == 0 {
            let _ = writeln!(src, "  logic ac_{i}(t): Int(32) = b_0 + din;");
        } else {
            let _ = writeln!(
                src,
                "  logic ac_{i}(t): Int(32) = (ac_{} ^ b_0) + {}#32;",
                i - 1,
                i * 5 + 9
            );
        }
    }
    src.push_str(
        "  logic p1_pred(t) = !(fail_b && ((ac_1549 | 1#32) != 0#32));\n\
           seq clk {\n\
             if en_a {\n",
    );
    for i in 1..16 {
        let _ = writeln!(
            src,
            "      a_{i} = a_{i} + ea_39 + {}#32;",
            (i * 19 + 1) & 0xFFFF
        );
    }
    src.push_str("    }\n    if sel_a {\n");
    for row in 0..85 {
        let _ = writeln!(
            src,
            "      sa_{row} = sa_{row} ^ late_a_1699 ^ {}#32;",
            (row * 23 + 7) & 0xFFFF
        );
    }
    src.push_str("    } else {\n");
    for row in 0..85 {
        let _ = writeln!(
            src,
            "      sa_{row} = sa_{row} + {}#32;",
            (row * 3 + 1) & 0xFFFF
        );
    }
    src.push_str(
        "    }\n\
             a_0 = a_0 + b_0 + late_a_1699 + 1#32;\n\
           }\n\
           seq clk {\n\
             assert(p1_pred, \"p1_large_boom\");\n\
             if en_b {\n",
    );
    for i in 1..8 {
        let _ = writeln!(
            src,
            "      b_{i} = b_{i} ^ eb_39 ^ {}#32;",
            (i * 29 + 3) & 0xFFFF
        );
    }
    src.push_str(
        "    }\n\
             b_0 = b_0 + a_0 + late_b_1549 + 3#32;\n\
           }\n\
           assign out_a = a_0 ^ a_1 ^ a_7 ^ a_15 ^ sa_0 ^ sa_84;\n\
           assign out_b = b_0 + b_1 + b_7;\n\
           assign out_cross = a_0 + b_0;\n\
         }\n",
    );

    let design = compile_neo_source(&src);
    let ref_hpp = emit_sim(
        &design,
        &SimOptions {
            class_name: Some("RefSim".to_string()),
            ..SimOptions::default()
        },
    )
    .expect("ref big repcut");
    let split = emit_sim_split(
        &design,
        &SplitSimOptions {
            sim: SimOptions {
                class_name: Some("SplitSim".to_string()),
                threads: 2,
                force_partition: true,
                codegen_threads: 4,
                ..SimOptions::default()
            },
            max_units: 8,
            header_name: "split.sim.hpp".to_string(),
            unit_stem: "big_rc".to_string(),
        },
    )
    .expect("split big repcut");

    let pr = &split.report.intra_cycle_partitions[0].1;
    assert!(pr.applied, "expected K=2 RepCut applied: {pr:?}");
    assert_eq!(pr.num_partitions, 2);
    assert!(!split.header.contains("step_clk_serial"));
    assert!(!split.header.contains("_Serial_"));
    assert!(
        split.header.contains("struct _Chk_clkFrame {"),
        "expected framed _Chk_clkFrame for large assertion cone"
    );
    assert!(
        split.header.contains("_chk_clk_asserts("),
        "expected _chk_clk_asserts helper in header"
    );
    assert!(
        split.header.contains("struct _Part_0FrameLate {"),
        "expected _Part_0FrameLate for large late_nodes"
    );
    let p0_frame = split
        .header
        .split("struct _Part_0Frame {")
        .nth(1)
        .and_then(|s| s.split("\n  };").next())
        .expect("_Part_0Frame body");
    assert!(
        !p0_frame.contains("w_late_a_"),
        "late-only wire must not bloat _Part_0Frame:\n{p0_frame}"
    );
    assert!(
        split.units.len() >= 6,
        "expected K=2 with max_units=8 not to starve TUs, got {} units",
        split.units.len()
    );

    let cxx = find_cpp_compiler();
    let harness = r#"
#include "ref.sim.hpp"
#include "split.sim.hpp"
#include <cassert>
#include <cstdint>
#include <cstring>

int main() {
    RefSim ref;
    SplitSim spl;
    ref.step_reset();
    spl.step_reset();
    ref.neo_capture_assertions = true;
    spl.neo_capture_assertions = true;

    for (uint64_t c = 0; c < 25; ++c) {
        ref.en_a = spl.en_a = (c % 2 == 0) ? 1 : 0;
        ref.en_b = spl.en_b = (c % 3 == 0) ? 1 : 0;
        ref.sel_a = spl.sel_a = (c % 4 == 0) ? 1 : 0;
        ref.fail_b = spl.fail_b = 0;
        ref.din = spl.din = static_cast<int32_t>(c * 0x10101u + 7u);
        ref.step();
        spl.step();
        assert(ref.neo_assertion_failure == nullptr && spl.neo_assertion_failure == nullptr);
        assert(spl.out_a == ref.out_a && spl.out_b == ref.out_b && spl.out_cross == ref.out_cross);
    }

    const int32_t pre_a = ref.out_a;
    const int32_t pre_b = ref.out_b;
    const int32_t pre_cross = ref.out_cross;
    ref.en_a = spl.en_a = 1;
    ref.en_b = spl.en_b = 1;
    ref.sel_a = spl.sel_a = 1;
    ref.fail_b = spl.fail_b = 1;
    ref.din = spl.din = 0x55AA33CC;
    ref.step();
    spl.step();
    assert(ref.neo_assertion_failure && spl.neo_assertion_failure);
    assert(std::strcmp(ref.neo_assertion_failure, spl.neo_assertion_failure) == 0);
    assert(std::strstr(spl.neo_assertion_failure, "p1_large_boom") != nullptr);
    assert(spl.out_a == pre_a && spl.out_b == pre_b && spl.out_cross == pre_cross);

    ref.neo_assertion_failure = nullptr;
    spl.neo_assertion_failure = nullptr;
    ref.fail_b = spl.fail_b = 0;
    ref.step();
    spl.step();
    assert(spl.neo_assertion_failure == nullptr);
    assert(spl.out_a == ref.out_a && spl.out_b == ref.out_b && spl.out_cross == ref.out_cross);

    // Also test run() under neo_capture_assertions = true with framed check_clk_assertions().
    {
        RefSim ref_r;
        SplitSim spl_r;
        ref_r.step_reset();
        spl_r.step_reset();
        ref_r.neo_capture_assertions = true;
        spl_r.neo_capture_assertions = true;

        uint64_t r_k = 0, s_k = 0;
        uint64_t r_done = ref_r.run([&](const RefSim::Outputs& o, RefSim::Inputs& in) -> bool {
            in.en_a = 1;
            in.en_b = (r_k % 2 == 0) ? 1 : 0;
            in.sel_a = (r_k % 3 == 0) ? 1 : 0;
            in.fail_b = 0;
            in.din = static_cast<int32_t>(o.out_a ^ static_cast<int32_t>(r_k * 23u + 5u));
            ++r_k;
            return true;
        }, 10);
        uint64_t s_done = spl_r.run([&](const SplitSim::Outputs& o, SplitSim::Inputs& in) -> bool {
            in.en_a = 1;
            in.en_b = (s_k % 2 == 0) ? 1 : 0;
            in.sel_a = (s_k % 3 == 0) ? 1 : 0;
            in.fail_b = 0;
            in.din = static_cast<int32_t>(o.out_a ^ static_cast<int32_t>(s_k * 23u + 5u));
            ++s_k;
            return true;
        }, 10);
        assert(r_done == 10 && s_done == 10);
        assert(ref_r.neo_assertion_failure == nullptr && spl_r.neo_assertion_failure == nullptr);
        assert(spl_r.out_a == ref_r.out_a && spl_r.out_b == ref_r.out_b && spl_r.out_cross == ref_r.out_cross);

        int32_t ref_pre_a = 0, ref_pre_b = 0, ref_pre_cross = 0;
        int32_t spl_pre_a = 0;
        uint64_t r_c = 0, s_c = 0;
        r_done = ref_r.run([&](const RefSim::Outputs& o, RefSim::Inputs& in) -> bool {
            if (r_c == 4) {
                ref_pre_a = o.out_a;
                ref_pre_b = o.out_b;
                ref_pre_cross = o.out_cross;
            }
            in.en_a = 1;
            in.en_b = 1;
            in.sel_a = 1;
            in.fail_b = (r_c == 4) ? 1 : 0;
            in.din = static_cast<int32_t>(o.out_cross + static_cast<int32_t>(r_c * 41u + 9u));
            ++r_c;
            return true;
        }, 15);
        s_done = spl_r.run([&](const SplitSim::Outputs& o, SplitSim::Inputs& in) -> bool {
            if (s_c == 4) {
                spl_pre_a = o.out_a;
            }
            in.en_a = 1;
            in.en_b = 1;
            in.sel_a = 1;
            in.fail_b = (s_c == 4) ? 1 : 0;
            in.din = static_cast<int32_t>(o.out_cross + static_cast<int32_t>(s_c * 41u + 9u));
            ++s_c;
            return true;
        }, 15);
        assert(r_done == 4 && s_done == 4);
        assert(ref_r.neo_assertion_failure && spl_r.neo_assertion_failure);
        assert(std::strcmp(ref_r.neo_assertion_failure, spl_r.neo_assertion_failure) == 0);
        assert(std::strstr(spl_r.neo_assertion_failure, "p1_large_boom") != nullptr);
        assert(spl_pre_a == ref_pre_a);
        assert(spl_r.out_a == ref_pre_a && ref_r.out_a == ref_pre_a);
        assert(spl_r.out_b == ref_pre_b && spl_r.out_cross == ref_pre_cross);
        assert(spl_r.out_a == ref_r.out_a && spl_r.out_b == ref_r.out_b && spl_r.out_cross == ref_r.out_cross);
    }
    return 0;
}
"#;
    parallel_compile_split_and_run(
        "split_big_repcut_assert",
        cxx,
        Some(&ref_hpp),
        &split,
        "split.sim.hpp",
        harness,
        &[],
    );
    if has_gxx() {
        parallel_compile_split_and_run(
            "split_big_repcut_assert_gcc",
            "g++",
            None,
            &split,
            "split.sim.hpp",
            r#"#include "split.sim.hpp"
int main() { SplitSim s; s.neo_capture_assertions = true; s.step(); return 0; }"#,
            &["-Werror=attributes"],
        );
    }
}

#[test]
fn split_repcut_persistent_run_and_post_barrier_inline() {
    let src = r#"
@top
module SplitRunRingTop(clk: Clock(reset: sync)) {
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
    let ref_hpp = emit_sim(
        &design,
        &SimOptions {
            class_name: Some("RefSim".to_string()),
            threads: 1,
            ..SimOptions::default()
        },
    )
    .expect("ref emit");
    let split = emit_sim_split_with_report(
        &design,
        &SplitSimOptions {
            sim: SimOptions {
                class_name: Some("SplitSim".to_string()),
                threads: 4,
                force_partition: true,
                codegen_threads: 2,
                ..SimOptions::default()
            },
            max_units: 4,
            header_name: "split.sim.hpp".to_string(),
            unit_stem: "split_run_ring".to_string(),
        },
    )
    .expect("split emit");

    let (_, pr) = &split.report.intra_cycle_partitions[0];
    assert!(pr.applied, "expected RepCut applied: {pr:?}");
    assert_eq!(pr.num_partitions, 4, "expected K=4 partitions: {pr:?}");
    assert!(
        split.header.contains("step_clk_parallel_dispatch_pool(_pool, _active)"),
        "expected step_clk_parallel_dispatch_pool in split header"
    );
    assert!(
        split.header.contains("inline void eval_post_barrier_outputs() noexcept {"),
        "expected small eval_post_barrier_outputs() to be inline in split header"
    );
    assert!(
        !split
            .units
            .iter()
            .any(|u| u.source.contains("::eval_post_barrier_outputs()")),
        "did not expect out-of-line eval_post_barrier_outputs in split TUs"
    );

    let cxx = find_cpp_compiler();
    let harness = r#"
#include "ref.sim.hpp"
#include "split.sim.hpp"
#include <cassert>
#include <cstdint>
#include <cstring>

static void check_eq(const RefSim& r, const SplitSim& s) {
    assert(r.out0 == s.out0);
    assert(r.checksum == s.checksum);
}

template <class SimT>
static uint64_t drive_run(SimT& sim, uint64_t n, uint64_t& seq, uint64_t stop_at = ~0ULL) {
    uint64_t local_i = 0;
    return sim.run([&](const typename SimT::Outputs&, typename SimT::Inputs& in) noexcept -> bool {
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
    // 1. n == 0, n == 1, n == 2, early io exit at cycle 0 and mid-run.
    {
        RefSim r;
        SplitSim s;
        r.step_reset();
        s.step_reset();
        check_eq(r, s);

        uint64_t sr = 1, ss = 1;
        r.din = 555; s.din = 555;
        assert(drive_run(r, 0, sr) == 0);
        assert(drive_run(s, 0, ss) == 0);
        assert(r.din == 555 && s.din == 555);
        check_eq(r, s);

        assert(drive_run(r, 1, sr) == 1);
        assert(drive_run(s, 1, ss) == 1);
        check_eq(r, s);

        assert(drive_run(r, 2, sr) == 2);
        assert(drive_run(s, 2, ss) == 2);
        check_eq(r, s);

        assert(drive_run(r, 6, sr, 0) == 0);
        assert(drive_run(s, 6, ss, 0) == 0);
        assert(r.din == s.din);
        check_eq(r, s);

        assert(drive_run(r, 12, sr, 4) == 4);
        assert(drive_run(s, 12, ss, 4) == 4);
        assert(r.din == s.din);
        check_eq(r, s);
    }

    // 2. set_threads(1, 2, 4) + repeated run() and interleaved step() on K=4.
    {
        RefSim r;
        SplitSim s;
        r.step_reset();
        s.step_reset();
        uint64_t sr = 50, ss = 50;
        const uint32_t threads[] = {4u, 2u, 1u, 4u, 2u, 4u};
        const uint64_t counts[] = {7u, 5u, 4u, 3u, 8u, 2u};
        for (size_t i = 0; i < sizeof(threads) / sizeof(threads[0]); ++i) {
            s.set_threads(threads[i]);
            assert(drive_run(r, counts[i], sr) == counts[i]);
            assert(drive_run(s, counts[i], ss) == counts[i]);
            check_eq(r, s);

            r.arm = s.arm = 0;
            r.din = s.din = static_cast<int32_t>(i * 313 + 7);
            r.step();
            s.step();
            check_eq(r, s);
        }
    }

    // 3. neo_capture_assertions in step() and run() (preset and mid-run toggle).
    {
        RefSim r;
        SplitSim s;
        r.step_reset();
        s.step_reset();
        r.neo_capture_assertions = true;
        s.neo_capture_assertions = true;

        r.arm = s.arm = 1;
        r.din = s.din = 0x0BAD0003;
        r.step();
        s.step();
        assert(r.neo_assertion_failure && s.neo_assertion_failure);
        assert(std::strcmp(r.neo_assertion_failure, s.neo_assertion_failure) == 0);
        assert(std::strstr(s.neo_assertion_failure, "boom_p0") != nullptr);
        check_eq(r, s);

        r.neo_assertion_failure = s.neo_assertion_failure = nullptr;
        uint64_t cr = 0, cs = 0;
        const uint64_t dr = r.run([&](const RefSim::Outputs&, RefSim::Inputs& in) noexcept -> bool {
            in.arm = (cr >= 2) ? 1 : 0;
            in.din = (cr == 3) ? 0x0BAD0002 : static_cast<int32_t>(cr + 19);
            ++cr;
            return true;
        }, 8);
        const uint64_t ds = s.run([&](const SplitSim::Outputs&, SplitSim::Inputs& in) noexcept -> bool {
            in.arm = (cs >= 2) ? 1 : 0;
            in.din = (cs == 3) ? 0x0BAD0002 : static_cast<int32_t>(cs + 19);
            ++cs;
            return true;
        }, 8);
        assert(dr == 3 && ds == 3);
        assert(r.neo_assertion_failure && s.neo_assertion_failure);
        assert(std::strcmp(r.neo_assertion_failure, s.neo_assertion_failure) == 0);
        assert(std::strstr(s.neo_assertion_failure, "boom_p2") != nullptr);
        check_eq(r, s);

        r.neo_assertion_failure = s.neo_assertion_failure = nullptr;
        r.neo_capture_assertions = false;
        s.neo_capture_assertions = false;
        cr = 0; cs = 0;
        const uint64_t dr2 = r.run([&](const RefSim::Outputs&, RefSim::Inputs& in) noexcept -> bool {
            if (cr == 2) r.neo_capture_assertions = true;
            in.arm = (cr >= 4) ? 1 : 0;
            in.din = (cr == 5) ? 0x0BAD0001 : static_cast<int32_t>(cr * 17 + 3);
            ++cr;
            return true;
        }, 10);
        const uint64_t ds2 = s.run([&](const SplitSim::Outputs&, SplitSim::Inputs& in) noexcept -> bool {
            if (cs == 2) s.neo_capture_assertions = true;
            in.arm = (cs >= 4) ? 1 : 0;
            in.din = (cs == 5) ? 0x0BAD0001 : static_cast<int32_t>(cs * 17 + 3);
            ++cs;
            return true;
        }, 10);
        assert(dr2 == 5 && ds2 == 5);
        assert(r.neo_assertion_failure && s.neo_assertion_failure);
        assert(std::strcmp(r.neo_assertion_failure, s.neo_assertion_failure) == 0);
        assert(std::strstr(s.neo_assertion_failure, "boom_p0") != nullptr);
        check_eq(r, s);
    }

    return 0;
}
"#;
    parallel_compile_split_and_run(
        "split_repcut_run",
        cxx,
        Some(&ref_hpp),
        &split,
        "split.sim.hpp",
        harness,
        &["-Wall", "-Wextra"],
    );
}
