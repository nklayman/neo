use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use neo_check::check_program;
use neo_elab::elaborate;
use neo_ir::verify_design;
use neo_sim::{
    CppBindgenOptions, emit_cpp_bindings, format_neowave_table, parse_neowave,
};
use neo_workspace::{PhysicalSourceProvider, Workspace};

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "neo_cpp_test_{tag}_{}_{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn elaborate_file(path: &Path) -> neo_ir::IrDesign {
    let provider = PhysicalSourceProvider::new();
    let mut ws = Workspace::new();
    let (_cfg, prog) = ws.load_project(path, &provider, None).expect("load project");
    let checked = check_program(&prog);
    assert!(
        checked.diagnostics.iter().all(|d| !d.severity.is_error()),
        "check errors: {:?}",
        checked.diagnostics
    );
    let res = elaborate(&prog, &checked);
    let design = res.design.expect("elaborate");
    verify_design(&design).expect("verify_design");
    design
}

fn elaborate_inline(src: &str) -> neo_ir::IrDesign {
    let dir = TempDir::new("inline_elab");
    let file = dir.0.join("design.neo");
    fs::write(&file, src).expect("write .neo");
    elaborate_file(&file)
}

fn find_cpp_compilers() -> Vec<&'static str> {
    let mut found = Vec::new();
    for cand in ["c++", "clang++-22", "clang++"] {
        if let Ok(out) = Command::new(cand).arg("--version").output()
            && out.status.success()
        {
            found.push(cand);
        }
    }
    found
}

fn compile_and_run_cpp_with_flags(
    dir: &Path,
    main_cpp: &str,
    args: &[&str],
    envs: &[(&str, &str)],
    extra_flags: &[&str],
) {
    let compilers = find_cpp_compilers();
    if compilers.is_empty() {
        return;
    }
    let cpp_path = dir.join("test_main.cpp");
    fs::write(&cpp_path, main_cpp).expect("write test_main.cpp");

    for (idx, cxx) in compilers.iter().enumerate() {
        let bin_path = dir.join(format!("test_bin_{idx}"));
        let out = Command::new(cxx)
            .args(["-O2", "-std=c++20", "-Wall", "-Wextra", "-Werror"])
            .args(extra_flags)
            .arg("-I")
            .arg(dir)
            .arg(&cpp_path)
            .arg("-o")
            .arg(&bin_path)
            .output()
            .unwrap_or_else(|e| panic!("failed invoking `{cxx}`: {e}"));
        assert!(
            out.status.success(),
            "`{cxx}` failed compiling {}:\n{}",
            cpp_path.display(),
            String::from_utf8_lossy(&out.stderr)
        );

        let mut cmd = Command::new(&bin_path);
        cmd.args(args).current_dir(dir);
        for (k, v) in envs {
            cmd.env(k, v);
        }
        let run = cmd
            .output()
            .unwrap_or_else(|e| panic!("failed running `{}`: {e}", bin_path.display()));
        assert!(
            run.status.success(),
            "`{cxx}` test binary failed (exit {:?}):\nstdout:\n{}\nstderr:\n{}",
            run.status.code(),
            String::from_utf8_lossy(&run.stdout),
            String::from_utf8_lossy(&run.stderr)
        );
    }
}

fn compile_and_run_cpp(dir: &Path, main_cpp: &str, args: &[&str], envs: &[(&str, &str)]) {
    compile_and_run_cpp_with_flags(dir, main_cpp, args, envs, &[]);
}

fn repo_path(rel: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..").join(rel)
}

#[test]
fn cpp_alu_pipeline_with_designated_initializers_and_ostream() {
    let dir = TempDir::new("alu_pipe");
    let design = elaborate_file(&repo_path("examples/advanced/alu_pipeline/alu_pipeline.neo"));
    let bindings = emit_cpp_bindings(&design, &CppBindgenOptions::default()).expect("cpp bindgen");
    assert_eq!(bindings.dut_class_name, "TopDut");
    fs::write(dir.0.join("AluPipeline.test.hpp"), &bindings.header).unwrap();

    let cpp = r#"
#include "AluPipeline.test.hpp"
#include <cassert>
#include <sstream>
#include <string>

int main() {
  auto dut = TopDut::builder().never_wave().build();

  dut.set_req(AluReq{.op = AluOp::Add, .a = -120, .b = 350, .shamt = 0}).step();
  dut.set_req({.op = AluOp::Sub, .a = 42, .b = 42, .shamt = 0}).step();

  AluResp expected1{.result = 230, .zero = false, .lt_signed = true};
  assert(dut.resp() == expected1);

  std::ostringstream oss;
  oss << dut.resp();
  assert(oss.str().find("result: 230") != std::string::npos);
  assert(oss.str().find("zero: false") != std::string::npos);

  dut.set_req({.op = AluOp::Sar, .a = -64, .b = 0, .shamt = 2}).step();
  assert((dut.resp() == AluResp{.result = 0, .zero = true, .lt_signed = false}));

  dut.step();
  assert((dut.resp() == AluResp{.result = -16, .zero = false, .lt_signed = true}));
  return 0;
}
"#;
    compile_and_run_cpp(&dir.0, cpp, &[], &[]);
}

#[test]
fn cpp_tagged_unions_duplicate_payloads_tuples_option_and_odd_signed() {
    let dir = TempDir::new("union_option");
    let design = elaborate_inline(
        r#"
enum Op {
  Add = 0,
  Sub = 1,
}

struct AluCmd {
  op: Op,
  a: Int(12),
  b: Int(12),
}

union Packet {
  @reset Idle,
  Cmd(AluCmd),
  Err(Bits(3)),
}

union DupPayload {
  @reset None,
  Left(Bits(8)),
  Right(Bits(8)),
  Pair(Tuple(Bits(4), Int(6))),
  Tag(Bits(2)),
}

@top
module UnionPipe(t: Timing) {
  input pkt(t): Packet;
  input dup(t): DupPayload;
  input bit1(t): Int(1);
  output out(t + 2): Option(Int(12));
  output dup_out(t + 1): DupPayload;
  output bit1_out(t + 1): Int(1);
} {
  reg s1(t + 1): Packet;
  reg s2(t + 2): Option(Int(12));
  reg d1(t + 1): DupPayload;
  reg b1(t + 1): Int(1);
  seq t.clock {
    s1 = pkt;
    d1 = dup;
    b1 = bit1;
    s2 = match s1 {
      Idle => .Invalid,
      Err(_) => .Invalid,
      Cmd(c) => if c.op == Op.Add {
        .Valid(c.a + c.b)
      } else {
        .Valid(c.a - c.b)
      },
    };
  }
  assign {
    out = s2;
    dup_out = d1;
    bit1_out = b1;
  }
}
"#,
    );
    let bindings = emit_cpp_bindings(&design, &CppBindgenOptions::default()).expect("cpp bindgen");
    fs::write(dir.0.join("UnionPipe.test.hpp"), &bindings.header).unwrap();

    let cpp = r#"
#include "UnionPipe.test.hpp"
#include <cassert>
#include <sstream>
#include <stdexcept>

int main() {
  auto dut = UnionPipeDut::builder().never_wave().build();

  // Cycle 1: Cmd(Add, -500, 123) -> -377 at cycle 2
  dut.set_pkt(Packet::Cmd(AluCmd{.op = Op::Add, .a = -500, .b = 123}))
     .set_dup(DupPayload::Left(0xab))
     .set_bit1(-1)
     .step();
  assert(!dut.out().has_value());
  assert(dut.dup_out().is_Left());
  assert(dut.dup_out().as_Left() == 0xab);
  assert(dut.dup_out() == DupPayload::Left(0xab));
  assert(dut.dup_out() != DupPayload::Right(0xab));
  assert(dut.bit1_out() == -1);

  // Check mismatched as_* throws runtime_error and try_* returns nullptr.
  assert(dut.dup_out().try_Right() == nullptr);
  bool caught = false;
  try {
    (void)dut.dup_out().as_Right();
  } catch (const std::runtime_error&) {
    caught = true;
  }
  assert(caught);

  // Cycle 2: Err(5) + Right(0x12) -> cycle 1 result (-377) arrives!
  dut.set_pkt(Packet::Err(5))
     .set_dup(DupPayload::Right(0x12))
     .set_bit1(0)
     .step();
  assert(dut.out() == std::optional<int16_t>(-377));
  assert(dut.dup_out() == DupPayload::Right(0x12));
  assert(dut.bit1_out() == 0);

  // Cycle 3: Cmd(Sub, 100, 900) + Pair((0x9, -17))
  dut.set_pkt(Packet::Cmd(AluCmd{.op = Op::Sub, .a = 100, .b = 900}))
     .set_dup(DupPayload::Pair(std::tuple<uint8_t, int8_t>{0x9, -17}))
     .step();
  assert(dut.out() == std::nullopt);
  assert(dut.dup_out().is_Pair());
  assert(std::get<0>(dut.dup_out().as_Pair()) == 0x9);
  assert(std::get<1>(dut.dup_out().as_Pair()) == -17);

  // Verify Tag variant (when a variant is named Tag, tag enum becomes TagKind)
  dut.set_pkt(Packet::Idle())
     .set_dup(DupPayload::Tag(3))
     .step();
  assert(dut.out() == std::optional<int16_t>(-800));
  assert(dut.dup_out().tag() == DupPayload::TagKind::Tag);
  assert(dut.dup_out().as_Tag() == 3);

  std::ostringstream oss;
  oss << dut.dup_out();
  assert(oss.str().find("DupPayload::Tag(3)") != std::string::npos);

  dut.step();
  assert(dut.out() == std::nullopt);
  return 0;
}
"#;
    compile_and_run_cpp(&dir.0, cpp, &[], &[]);
}

#[test]
fn cpp_wide_bits_wide_int_u128_array_and_tuple_roundtrip() {
    let dir = TempDir::new("wide_composite");
    let design = elaborate_inline(
        r#"
@top
module WideAndArr(t: Timing) {
  input wide_in(t): Bits(192);
  input wide_sint(t): Int(192);
  input u100_in(t): Bits(100);
  input i100_in(t): Int(100);
  input arr_in(t): Array(Int(8), 3);
  input tup_in(t): Tuple(Bits(4), Int(10), Bits(1));
  output wide_out(t + 1): Bits(192);
  output wide_sout(t + 1): Int(192);
  output u100_out(t + 1): Bits(100);
  output i100_out(t + 1): Int(100);
  output sum_out(t + 1): Int(8);
  output tup_out(t + 1): Tuple(Bits(4), Int(10), Bits(1));
} {
  reg w1(t + 1): Bits(192);
  reg ws1(t + 1): Int(192);
  reg u1(t + 1): Bits(100);
  reg i1(t + 1): Int(100);
  reg s1(t + 1): Int(8);
  reg tp1(t + 1): Tuple(Bits(4), Int(10), Bits(1));
  seq t.clock {
    w1 = wide_in ^ 0xff#192;
    ws1 = wide_sint - 1#192;
    u1 = u100_in;
    i1 = i100_in;
    s1 = arr_in[0] + arr_in[1] + arr_in[2];
    tp1 = tup_in;
  }
  assign {
    wide_out = w1;
    wide_sout = ws1;
    u100_out = u1;
    i100_out = i1;
    sum_out = s1;
    tup_out = tp1;
  }
}
"#,
    );
    let bindings = emit_cpp_bindings(&design, &CppBindgenOptions::default()).expect("cpp bindgen");
    fs::write(dir.0.join("WideAndArr.test.hpp"), &bindings.header).unwrap();

    let cpp = r#"
#include "WideAndArr.test.hpp"
#include <cassert>
#include <sstream>

int main() {
  auto dut = WideAndArrDut::builder().never_wave().build();
  auto val = neo_test::WideBits<192>::from_hex(
      "0xdeadbeef_cafebabe_12345678_9abcdef0_fedcba98_76543210");
  auto expected = neo_test::WideBits<192>::from_hex(
      "0xdeadbeef_cafebabe_12345678_9abcdef0_fedcba98_765432ef");
  auto sint_val = neo_test::WideInt<192>::from_i64(-10);
  auto sint_exp = neo_test::WideInt<192>::from_i64(-11);

  neo_sim::u128_t u100 = (neo_sim::u128_t(0x12345678ULL) << 64) | neo_sim::u128_t(0xabcdef0123456789ULL);
  neo_sim::i128_t i100 = -((neo_sim::i128_t(1) << 75) + 42);
  std::tuple<uint8_t, int16_t, bool> tup{0xd, -321, true};

  dut.set_wide_in(val)
     .set_wide_sint(sint_val)
     .set_u100_in(u100)
     .set_i100_in(i100)
     .set_arr_in({-10, 25, -3})
     .set_tup_in(tup)
     .step();

  assert(dut.wide_out() == expected);
  assert(dut.wide_out().to_hex() == "0xdeadbeefcafebabe123456789abcdef0fedcba98765432ef");
  assert(dut.wide_sout() == sint_exp);
  assert(dut.u100_out() == u100);
  assert(dut.i100_out() == i100);
  assert(dut.sum_out() == 12);
  assert(dut.tup_out() == tup);

  std::ostringstream oss;
  neo_test::detail::stream_value(oss, dut.i100_out());
  neo_test::detail::stream_value(oss, dut.tup_out());
  assert(!oss.str().empty());
  return 0;
}
"#;
    compile_and_run_cpp(&dir.0, cpp, &[], &[]);
}

#[test]
fn cpp_dynamic_waveform_on_failure_mark_failed_and_env_overrides() {
    let dir = TempDir::new("wave_replay");
    let design = elaborate_inline(
        r#"
enum Op {
  Add = 0,
  Sub = 1,
}

struct AluCmd {
  op: Op,
  a: Int(12),
  b: Int(12),
}

union Packet {
  @reset Idle,
  Cmd(AluCmd),
  Err(Bits(3)),
}

@top
module UnionPipe(t: Timing) {
  input pkt(t): Packet;
  output out(t + 2): Option(Int(12));
} {
  reg s1(t + 1): Packet;
  reg s2(t + 2): Option(Int(12));
  seq t.clock {
    s1 = pkt;
    s2 = match s1 {
      Idle => .Invalid,
      Err(_) => .Invalid,
      Cmd(c) => if c.op == Op.Add {
        .Valid(c.a + c.b)
      } else {
        .Valid(c.a - c.b)
      },
    };
  }
  assign {
    out = s2;
  }
}
"#,
    );
    let bindings = emit_cpp_bindings(&design, &CppBindgenOptions::default()).expect("cpp bindgen");
    fs::write(dir.0.join("UnionPipe.test.hpp"), &bindings.header).unwrap();

    let wave_dir = dir.0.join("waves");
    let env_dir = dir.0.join("env_waves");

    let cpp = r#"
#include "UnionPipe.test.hpp"
#include <cassert>
#include <filesystem>
#include <stdexcept>
#include <string>

static void cpp_auto_named_failing_test(const std::filesystem::path& wave_dir) {
  auto dut = UnionPipeDut::builder()
      .wave_on_failure()
      .also_vcd(true)
      .wave_dir(wave_dir)
      .build();
  dut.set_pkt(Packet::Cmd({.op = Op::Add, .a = -20, .b = 5})).step();
  dut.set_pkt(Packet::Idle()).step();
  if (dut.out() != std::optional<int16_t>(999)) {
    throw std::runtime_error("deliberate mismatch");
  }
}

static void mark_failed_scope(const std::filesystem::path& wave_dir) {
  auto dut = UnionPipeDut::builder()
      .wave_on_failure()
      .wave_dir(wave_dir)
      .test_name("mark_failed_case")
      .build();
  dut.set_pkt(Packet::Cmd({.op = Op::Sub, .a = 30, .b = 12})).step();
  dut.set_pkt(Packet::Idle()).step();
  dut.mark_failed();
}

int main(int argc, char** argv) {
  (void)argc;
  std::filesystem::path wave_dir = argv[1];
  std::string mode = argv[2];
  if (mode == "env_override") {
    UnionPipeDut dut;
    dut.set_pkt(Packet::Cmd({.op = Op::Add, .a = 2, .b = 3})).step();
    return 0;
  }

  // 1. Passing run under WaveMode::OnFailure writes ZERO waveform files.
  {
    auto dut = UnionPipeDut::builder()
        .wave_on_failure()
        .wave_dir(wave_dir)
        .test_name("passing_case")
        .build();
    dut.set_pkt(Packet::Cmd({.op = Op::Add, .a = 7, .b = 8})).step();
    dut.set_pkt(Packet::Idle()).step();
    assert(dut.out() == std::optional<int16_t>(15));
    assert(dut.save_neowave(wave_dir / "manual.neowave"));
    assert(dut.save_vcd(wave_dir / "manual.vcd"));
  }

  // 2. Exception unwinding triggers automatic replay + source_location function naming.
  bool caught = false;
  try {
    cpp_auto_named_failing_test(wave_dir);
  } catch (const std::runtime_error&) {
    caught = true;
  }
  assert(caught);

  // 3. Explicit mark_failed() triggers replay on normal scope exit.
  mark_failed_scope(wave_dir);
  return 0;
}
"#;

    let wave_dir_str = wave_dir.to_string_lossy().into_owned();
    compile_and_run_cpp(&dir.0, cpp, &[&wave_dir_str, "normal"], &[]);

    assert!(!wave_dir.join("passing_case.neowave").exists());
    assert!(wave_dir.join("manual.neowave").is_file());
    assert!(wave_dir.join("manual.vcd").is_file());

    let nw_path = wave_dir.join("cpp_auto_named_failing_test.neowave");
    let vcd_path = wave_dir.join("cpp_auto_named_failing_test.vcd");
    assert!(nw_path.is_file(), "missing {}", nw_path.display());
    assert!(vcd_path.is_file(), "missing {}", vcd_path.display());
    assert!(wave_dir.join("mark_failed_case.neowave").is_file());

    let nw_text = fs::read_to_string(&nw_path).unwrap();
    let (header, frames) = parse_neowave(&nw_text).expect("valid .neowave");
    assert_eq!(header.top, "UnionPipe");
    assert!(!header.fused, "replay must use unfused TraceSim");
    assert_eq!(frames.len(), 3);
    let names: Vec<&str> = header.signals.iter().map(|s| s.name.as_str()).collect();
    assert!(names.contains(&"pkt"));
    assert!(names.contains(&"s1"));
    assert!(names.contains(&"s2"));
    assert!(names.contains(&"out"));

    let table = format_neowave_table(&nw_text, 0, 10).unwrap();
    assert!(table.contains(".Valid(-15)"), "table:\n{table}");

    let vcd_text = fs::read_to_string(&vcd_path).unwrap();
    assert!(vcd_text.contains("$scope module UnionPipe $end"));
    assert!(vcd_text.contains("$dumpvars"));

    // Verify NEO_WAVE=always, NEO_VCD=1, NEO_WAVE_DIR env overrides.
    let env_dir_str = env_dir.to_string_lossy().into_owned();
    compile_and_run_cpp(
        &dir.0,
        cpp,
        &[&wave_dir_str, "env_override"],
        &[
            ("NEO_WAVE", "always"),
            ("NEO_VCD", "1"),
            ("NEO_WAVE_DIR", &env_dir_str),
        ],
    );
    assert!(env_dir.join("main.neowave").is_file());
    assert!(env_dir.join("main.vcd").is_file());
}

#[test]
fn cpp_clocked_assertion_throws_and_replays_failure_waveform() {
    let dir = TempDir::new("clocked_assert");
    let design = elaborate_inline(
        r#"
module Guard(clk: Clock) {
  input ok(Dynamic(clk));
} {
  seq clk { assert(ok, "expected 100% ready"); }
}
@top module Top(clk: Clock(reset: sync, active: low)) {
  input ready(Dynamic(clk));
} {
  mod check = Guard(clk);
  assign check.ok = ready;
}
"#,
    );
    let bindings = emit_cpp_bindings(&design, &CppBindgenOptions::default()).expect("cpp bindgen");
    fs::write(dir.0.join("GuardTop.test.hpp"), &bindings.header).unwrap();

    let wave_dir = dir.0.join("waves");
    let cpp = r#"
#include "GuardTop.test.hpp"
#include <cassert>
#include <filesystem>

int main(int argc, char** argv) {
  (void)argc;
  std::filesystem::path wave_dir = argv[1];
  bool caught = false;
  try {
    auto dut = TopDut::builder()
        .wave_on_failure()
        .wave_dir(wave_dir)
        .test_name("guard")
        .build();
    dut.reset(2).set_ready(true).step().set_ready(false).step();
  } catch (const neo_test::AssertionError& e) {
    caught = true;
    assert(e.cycle() == 4);
    assert(e.assertion_message().find("expected 100% ready") != std::string::npos);
  }
  assert(caught);
  return 0;
}
"#;
    let wave_dir_str = wave_dir.to_string_lossy().into_owned();
    // 0-output top module hits unused `out` in generated FastSim/TraceSim::step_batch_clk.
    compile_and_run_cpp_with_flags(&dir.0, cpp, &[&wave_dir_str], &[], &["-Wno-unused-parameter"]);

    let nw_text = fs::read_to_string(wave_dir.join("guard.neowave")).unwrap();
    let (_, frames) = parse_neowave(&nw_text).expect("valid neowave");
    assert_eq!(frames.len(), 5);
}

#[test]
fn cpp_multi_dut_namespaced_and_global_coexist_in_single_tu() {
    let dir = TempDir::new("multi_dut");
    let alu_design = elaborate_file(&repo_path("examples/advanced/alu_pipeline/alu_pipeline.neo"));
    let fsm_design = elaborate_file(&repo_path("examples/advanced/fsm_handshake/fsm_handshake.neo"));
    let counter_design = elaborate_inline(
        r#"
@top
module Counter(clk: Clock(reset: sync)) {
  input en(Dynamic(clk)): Bits(1);
  output count(Dynamic(clk)): Int(8);
} {
  reg r(Dynamic(clk)): Int(8) = 0#8;
  seq clk {
    if en { r = r + 1#8; }
  }
  assign count = r;
}
"#,
    );

    let alu_b = emit_cpp_bindings(
        &alu_design,
        &CppBindgenOptions {
            namespace: Some("alu_tb".to_string()),
            ..CppBindgenOptions::default()
        },
    )
    .expect("alu bindgen");
    let fsm_b = emit_cpp_bindings(
        &fsm_design,
        &CppBindgenOptions {
            namespace: Some("tb::fsm".to_string()),
            ..CppBindgenOptions::default()
        },
    )
    .expect("fsm bindgen");
    let ctr_b = emit_cpp_bindings(&counter_design, &CppBindgenOptions::default())
        .expect("counter bindgen");

    fs::write(dir.0.join("Alu.test.hpp"), &alu_b.header).unwrap();
    fs::write(dir.0.join("Fsm.test.hpp"), &fsm_b.header).unwrap();
    fs::write(dir.0.join("Counter.test.hpp"), &ctr_b.header).unwrap();

    let cpp = r#"
#include "Alu.test.hpp"
#include "Fsm.test.hpp"
#include "Counter.test.hpp"
#include <cassert>

int main() {
  auto alu = alu_tb::TopDut::builder().never_wave().build();
  alu.set_req({.op = alu_tb::AluOp::Add, .a = 10, .b = 32, .shamt = 0}).step_n(2);
  assert(alu.resp().result == 42);

  auto fsm = tb::fsm::TopDut::builder().never_wave().build();
  fsm.reset(2);
  assert(fsm.req_ready());
  fsm.set_req_req(10).step();
  fsm.set_req_req(20).step();
  fsm.set_req_req(30).step();
  fsm.set_req_req(40).step();
  fsm.set_req_req(std::nullopt).set_resp_ready(true).eval_comb();
  assert(fsm.resp_req() == std::optional<int16_t>(100));

  auto ctr = CounterDut::builder().never_wave().build();
  ctr.reset(1).set_en(true).step_n(3);
  assert(ctr.count() == 3);
  return 0;
}
"#;
    compile_and_run_cpp_with_flags(&dir.0, cpp, &[], &[], &["-Wno-unused-but-set-variable"]);
}

#[test]
fn cpp_multi_clock_and_native_ram() {
    let dir = TempDir::new("multiclock_ram");
    let mc_design = elaborate_file(&repo_path("examples/advanced/multi_clock/multi_clock.neo"));
    let ram_design = elaborate_file(&repo_path("examples/advanced/processor/tests/ram_test.neo"));

    let mc_b = emit_cpp_bindings(
        &mc_design,
        &CppBindgenOptions {
            namespace: Some("mc_tb".to_string()),
            ..CppBindgenOptions::default()
        },
    )
    .expect("mc bindgen");
    let ram_b = emit_cpp_bindings(
        &ram_design,
        &CppBindgenOptions {
            namespace: Some("ram_tb".to_string()),
            ..CppBindgenOptions::default()
        },
    )
    .expect("ram bindgen");

    fs::write(dir.0.join("MultiClock.test.hpp"), &mc_b.header).unwrap();
    fs::write(dir.0.join("Ram.test.hpp"), &ram_b.header).unwrap();

    let cpp = r#"
#include "MultiClock.test.hpp"
#include "Ram.test.hpp"
#include <cassert>

int main() {
  auto mc = mc_tb::DualClockTopDut::builder().never_wave().build();
  mc.set_en_a(true).set_in_a(10).step_clk_a();
  assert(mc.out_a() == ((10 + 1) ^ (10 >> 1)));
  assert(mc.out_b() == 0);
  mc.set_en_b(true).set_in_b(-5).step_clk_b();
  assert(mc.out_b() == static_cast<int8_t>(static_cast<uint8_t>(-4) ^ (static_cast<uint8_t>(-5) >> 1)));

  auto ram = ram_tb::TopDut::builder().never_wave().build();
  ram.set_ra(3)
     .set_wa({3, 3})
     .set_d({static_cast<int32_t>(0xaabbccddU), 0x11223344})
     .set_en({0b1110, 0b0011})
     .step();
  assert(ram.q() == 0U);
  assert(ram.single() == 0xaabbcc00U);
  ram.set_en({0, 0}).step();
  assert(ram.q() == 0xaabb3344U);
  return 0;
}
"#;
    compile_and_run_cpp(&dir.0, cpp, &[], &[]);
}

#[test]
fn cpp_fast_only_zero_clock_comb_and_zero_input_designs() {
    let dir = TempDir::new("edge_designs");
    let seq_design = elaborate_inline(
        r#"
@top
module FastOnly(t: Timing) {
  input x(t): Bits(8);
  output y(t + 1): Bits(8);
} {
  reg r(t + 1): Bits(8);
  seq t.clock { r = x ^ 0x55#8; }
  assign y = r;
}
"#,
    );
    let comb_design = elaborate_inline(
        r#"
@top
module CombOnly {
  input a: Int(8);
  input b: Int(8);
  output sum: Int(8);
} {
  assign sum = a + b;
}
"#,
    );
    let zero_in_design = elaborate_inline(
        r#"
@top
module ConstOut {
  output magic: Bits(16);
} {
  assign magic = 0x1234#16;
}
"#,
    );

    let seq_b = emit_cpp_bindings(
        &seq_design,
        &CppBindgenOptions {
            include_trace: false,
            ..CppBindgenOptions::default()
        },
    )
    .expect("fast-only");
    let comb_b = emit_cpp_bindings(&comb_design, &CppBindgenOptions::default()).expect("comb");
    let zero_b = emit_cpp_bindings(&zero_in_design, &CppBindgenOptions::default()).expect("zero");

    assert!(!seq_b.header.contains("class TraceSim"));

    fs::write(dir.0.join("FastOnly.test.hpp"), &seq_b.header).unwrap();
    fs::write(dir.0.join("CombOnly.test.hpp"), &comb_b.header).unwrap();
    fs::write(dir.0.join("ConstOut.test.hpp"), &zero_b.header).unwrap();

    let cpp = r#"
#include "FastOnly.test.hpp"
#include "CombOnly.test.hpp"
#include "ConstOut.test.hpp"
#include <cassert>

int main() {
  auto seq = FastOnlyDut::builder().wave_on_failure().build();
  seq.set_x(0xaa).step();
  assert(seq.y() == 0xff);
  assert(!seq.save_neowave("ignored.neowave"));
  assert(!seq.save_vcd("ignored.vcd"));

  auto comb = CombOnlyDut::builder().never_wave().build();
  comb.set_a(19).set_b(23);
  assert(comb.sum() == 42);

  ConstOutDut z;
  z.eval_comb();
  assert(z.magic() == 0x1234);
  return 0;
}
"#;
    compile_and_run_cpp(&dir.0, cpp, &[], &[]);

    // Verify generated header also compiles and runs cleanly under `-fno-exceptions`.
    let no_exc_cpp = r#"
#include "FastOnly.test.hpp"
#include <cassert>

int main() {
  auto seq = FastOnlyDut::builder().never_wave().build();
  seq.set_x(0x0f).step();
  assert(seq.y() == 0x5a);
  return 0;
}
"#;
    compile_and_run_cpp_with_flags(&dir.0, no_exc_cpp, &[], &[], &["-fno-exceptions"]);
}
