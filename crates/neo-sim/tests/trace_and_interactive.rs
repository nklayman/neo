use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};

use neo_check::check_program;
use neo_elab::elaborate;
use neo_ir::verify_design;
use neo_sim::{
    SimOptions, emit_interactive_cpp, emit_sim, format_neowave_table, format_typed_value,
    neowave_to_vcd, parse_neowave,
};
use neo_workspace::{PhysicalSourceProvider, Workspace};

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "neo_trace_test_{tag}_{}_{:?}",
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

fn elaborate_inline(src: &str) -> neo_ir::IrDesign {
    let dir = TempDir::new("inline_elab");
    let file = dir.0.join("design.neo");
    fs::write(&file, src).expect("write .neo");
    let provider = PhysicalSourceProvider::new();
    let mut ws = Workspace::new();
    let (_cfg, prog) = ws.load_project(&file, &provider, None).expect("load");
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

fn compile_cpp(cpp_path: &PathBuf, bin_path: &PathBuf) {
    let out = Command::new("clang++")
        .args(["-O2", "-std=c++20"])
        .arg(cpp_path)
        .arg("-o")
        .arg(bin_path)
        .output()
        .expect("invoke clang++");
    assert!(
        out.status.success(),
        "clang++ failed:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

const OPTION_ALU_PIPE_NEO: &str = r#"
enum Op {
  Add = 0,
  Sub = 1,
}

struct Req {
  op: Op,
  a: Int(8),
  b: Int(8),
}

union OptionReq {
  @reset Invalid,
  Valid(Req),
}

union OptionRes {
  @reset Invalid,
  Valid(Int(8)),
}

@top
module OptionAluPipe(t: Timing) {
  input req(t): OptionReq;
  output res(t + 2): OptionRes;
} {
  reg s1(t + 1): OptionReq;
  reg s2(t + 2): OptionRes;
  seq t.clock {
    s1 = req;
    s2 = match s1 {
      Invalid => .Invalid,
      Valid(r) => if r.op == Op.Add {
        .Valid(r.a + r.b)
      } else {
        .Valid(r.a - r.b)
      },
    };
  }
  assign {
    res = s2;
  }
}
"#;

#[test]
fn neowave_and_vcd_trace_tagged_unions_and_convert_equivalently() {
    let design = elaborate_inline(OPTION_ALU_PIPE_NEO);
    let traced_hpp = emit_sim(
        &design,
        &SimOptions {
            fuse_pipelines: false,
            class_name: Some("OptionAluPipeSim".to_string()),
            enable_trace: true,
        },
    )
    .expect("emit_sim traced");

    let dir = TempDir::new("neowave_vcd");
    let hpp_path = dir.0.join("dut.sim.hpp");
    let main_path = dir.0.join("main.cpp");
    let bin_path = dir.0.join("runner");
    let nw_path = dir.0.join("out.neowave");
    let vcd_path = dir.0.join("out.vcd");

    fs::write(&hpp_path, &traced_hpp).unwrap();

    // Pack OptionReq: tag (bit 0: 0=Invalid, 1=Valid), Req (bits 1..17: op bit1, a bits2..9, b bits10..17)
    let driver = format!(
        r#"#include "dut.sim.hpp"
#include <cassert>

static uint32_t pack_valid(uint32_t op, int8_t a, int8_t b) {{
  uint32_t ua = static_cast<uint8_t>(a);
  uint32_t ub = static_cast<uint8_t>(b);
  return 1U | ((op & 1U) << 1) | (ua << 2) | (ub << 10);
}}

int main() {{
  OptionAluPipeSim sim;
  assert(sim.open_neowave("{nw}"));
  assert(sim.open_vcd("{vcd}"));

  // Cycle 1: Valid(Add, -12, 42) -> expected +30 after 2 cycles
  sim.req = pack_valid(0, -12, 42);
  sim.step();

  // Cycle 2: Invalid with dirty non-zero upper payload bits (must decode as .Invalid!)
  sim.req = (0x1234U << 1);
  sim.step();

  // Cycle 3: Valid(Sub, 10, 25) -> expected -15 after 2 cycles
  sim.req = pack_valid(1, 10, 25);
  sim.step();

  // Cycle 4 & 5: Invalid bubbles to flush pipeline
  sim.req = 0;
  sim.step();
  sim.step();

  sim.close_neowave();
  sim.close_vcd();
  return 0;
}}
"#,
        nw = nw_path.display(),
        vcd = vcd_path.display()
    );
    fs::write(&main_path, driver).unwrap();
    compile_cpp(&main_path, &bin_path);

    let run = Command::new(&bin_path).output().expect("run");
    assert!(run.status.success(), "runner failed");

    let nw_text = fs::read_to_string(&nw_path).expect("read .neowave");
    let direct_vcd = fs::read_to_string(&vcd_path).expect("read .vcd");

    let (header, frames) = parse_neowave(&nw_text).expect("parse_neowave");
    assert_eq!(header.top, "OptionAluPipe");
    assert_eq!(frames.len(), 6); // cycle 0 + 5 steps

    // Reconstruct timeline and verify rich typed decoding!
    let mut cur = vec!["0".to_string(); header.signals.len()];
    let mut timeline = Vec::new();
    for f in &frames {
        for (sid, hex) in &f.d {
            cur[*sid as usize] = hex.clone();
        }
        timeline.push(cur.clone());
    }

    let req_sig = header
        .signals
        .iter()
        .find(|s| s.name == "req")
        .expect("req");
    let res_sig = header
        .signals
        .iter()
        .find(|s| s.name == "res")
        .expect("res");

    // Verify SingleCycle timing offsets are preserved in the .neowave header for Pipeline-Aligned View!
    assert_eq!(
        req_sig.timing.as_ref().and_then(|t| t.offset),
        Some(0),
        "req should carry SingleCycle offset 0"
    );
    assert_eq!(
        res_sig.timing.as_ref().and_then(|t| t.offset),
        Some(2),
        "res should carry SingleCycle offset 2"
    );

    // Cycle 1 req: .Valid({ op: .Add, a: -12, b: 42 })
    let req_c1 = format_typed_value(&timeline[1][req_sig.id as usize], &req_sig.hw_type);
    assert_eq!(req_c1, ".Valid({ op: .Add, a: -12, b: 42 })");

    // Cycle 2 req has dirty non-zero upper bits, but tag=0 -> must decode purely as .Invalid!
    let req_c2 = format_typed_value(&timeline[2][req_sig.id as usize], &req_sig.hw_type);
    assert_eq!(req_c2, ".Invalid");

    // Cycle 2 res: result of Cycle 1 (-12 + 42 = 30)!
    let res_c2 = format_typed_value(&timeline[2][res_sig.id as usize], &res_sig.hw_type);
    assert_eq!(res_c2, ".Valid(30)");

    // Cycle 3 res: bubble from Cycle 2 -> .Invalid!
    let res_c3 = format_typed_value(&timeline[3][res_sig.id as usize], &res_sig.hw_type);
    assert_eq!(res_c3, ".Invalid");

    // Cycle 4 res: result of Cycle 3 (10 - 25 = -15)!
    let res_c4 = format_typed_value(&timeline[4][res_sig.id as usize], &res_sig.hw_type);
    assert_eq!(res_c4, ".Valid(-15)");

    // Verify .neowave -> .vcd conversion matches direct C++ .vcd bit-for-bit (ignoring $version)!
    let converted_vcd = neowave_to_vcd(&nw_text).expect("neowave_to_vcd");
    let strip_version = |s: &str| -> Vec<String> {
        s.lines()
            .filter(|l| !l.starts_with("$version"))
            .map(ToString::to_string)
            .collect()
    };
    assert_eq!(strip_version(&converted_vcd), strip_version(&direct_vcd));

    // Verify terminal table pretty-printer works cleanly.
    let table = format_neowave_table(&nw_text, 0, 10).expect("table");
    assert!(table.contains(".Valid(30)"));
    assert!(table.contains(".Valid(-15)"));
}

#[test]
fn interactive_driver_supports_live_set_step_time_travel_goto_and_export() {
    let design = elaborate_inline(OPTION_ALU_PIPE_NEO);
    let cpp = emit_interactive_cpp(&design).expect("emit_interactive_cpp");

    let dir = TempDir::new("interactive_rpc");
    let cpp_path = dir.0.join("driver.cpp");
    let bin_path = dir.0.join("driver");
    let exp_nw = dir.0.join("exported.neowave");
    let exp_vcd = dir.0.join("exported.vcd");

    fs::write(&cpp_path, &cpp).unwrap();
    compile_cpp(&cpp_path, &bin_path);

    let mut child = Command::new(&bin_path)
        .arg("--interactive")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn interactive");

    let mut stdin = child.stdin.take().unwrap();
    let mut reader = BufReader::new(child.stdout.take().unwrap());

    let mut send = |cmd: &str| -> serde_json::Value {
        writeln!(stdin, "{cmd}").unwrap();
        stdin.flush().unwrap();
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap_or_else(|e| panic!("bad json `{line}`: {e}"))
    };

    // 1. info
    let info = send(r#"{"cmd":"info"}"#);
    assert_eq!(info["ok"], true);
    assert_eq!(info["header"]["top"], "OptionAluPipe");
    assert_eq!(info["cycle"], 0);
    let signals = info["header"]["signals"].as_array().unwrap();
    let res_id = signals.iter().find(|s| s["name"] == "res").unwrap()["id"]
        .as_u64()
        .unwrap() as usize;

    // 2. set req = Valid(Add, 10, 5) -> packed: tag=1, op=0, a=10 (0x0a), b=5 (0x05)
    let packed_add = 1u32 | (10u32 << 2) | (5u32 << 10);
    let set_resp = send(&format!(
        r#"{{"cmd":"set","port":"req","hex":"{:x}"}}"#,
        packed_add
    ));
    assert_eq!(set_resp["ok"], true);
    assert_eq!(set_resp["cycle"], 0);

    // 3. step 2 cycles -> res should now be Valid(15): tag=1 | (15 << 1) = 0x1f
    let step1 = send(r#"{"cmd":"step","cycles":1}"#);
    assert_eq!(step1["ok"], true);
    assert_eq!(step1["cycle"], 1);
    let _ = send(r#"{"cmd":"set","port":"req","hex":"0"}"#);
    let step2 = send(r#"{"cmd":"step","cycles":1}"#);
    assert_eq!(step2["ok"], true);
    assert_eq!(step2["cycle"], 2);
    assert_eq!(step2["values"][res_id], "1f"); // Valid(15)

    // 4. Time-travel BACK to cycle 0, change req to Valid(Sub, 10, 5) -> expected Valid(5) = 0xb!
    let goto0 = send(r#"{"cmd":"goto","cycle":0}"#);
    assert_eq!(goto0["ok"], true);
    assert_eq!(goto0["cycle"], 0);
    assert_eq!(goto0["values"][res_id], "0");

    let packed_sub = 1u32 | (1u32 << 1) | (10u32 << 2) | (5u32 << 10);
    let _ = send(&format!(
        r#"{{"cmd":"set","port":"req","hex":"{:x}"}}"#,
        packed_sub
    ));
    let _ = send(r#"{"cmd":"step","cycles":1}"#);
    let _ = send(r#"{"cmd":"set","port":"req","hex":"0"}"#);
    let step2_branch = send(r#"{"cmd":"step","cycles":1}"#);
    assert_eq!(step2_branch["cycle"], 2);
    assert_eq!(step2_branch["values"][res_id], "b"); // tag=1 | (5 << 1) = 0xb = Valid(5)!

    // 5. Export both .neowave and .vcd from the branched interactive history!
    let exp1 = send(&format!(
        r#"{{"cmd":"export","format":"neowave","path":"{}"}}"#,
        exp_nw.display()
    ));
    assert_eq!(exp1["ok"], true);
    let exp2 = send(&format!(
        r#"{{"cmd":"export","format":"vcd","path":"{}"}}"#,
        exp_vcd.display()
    ));
    assert_eq!(exp2["ok"], true);

    let quit = send(r#"{"cmd":"quit"}"#);
    assert_eq!(quit["ok"], true);
    let status = child.wait().unwrap();
    assert!(status.success());

    // Verify exported files are valid and match!
    let nw_text = fs::read_to_string(&exp_nw).unwrap();
    let vcd_text = fs::read_to_string(&exp_vcd).unwrap();
    let (hdr, frms) = parse_neowave(&nw_text).unwrap();
    assert_eq!(hdr.top, "OptionAluPipe");
    assert_eq!(frms.len(), 3);
    assert!(vcd_text.contains("$scope module OptionAluPipe $end"));
    assert!(vcd_text.contains("$dumpvars"));
}
