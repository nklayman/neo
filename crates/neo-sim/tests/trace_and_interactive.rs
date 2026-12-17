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
    let out = Command::new("c++")
        .args(["-O2", "-std=c++20"])
        .arg(cpp_path)
        .arg("-o")
        .arg(bin_path)
        .output()
        .expect("invoke c++");
    assert!(
        out.status.success(),
        "c++ failed:\n{}",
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
            ..SimOptions::default()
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
    assert_eq!(hdr.hierarchy.name, "OptionAluPipe");
    assert_eq!(hdr.hierarchy.module, "OptionAluPipe");
    assert_eq!(frms.len(), 3);
    assert!(vcd_text.contains("$scope module OptionAluPipe $end"));
    assert!(vcd_text.contains("$dumpvars"));
}

const HIERARCHICAL_DESIGN_NEO: &str = r#"
module LeafStage(w: UInt, t: Timing)
  where w >= 2 {
  input x(t): Int(w);
  output y(t + 1): Int(w);
} {
  reg _pipe_reg(t + 1): Int(w);
  logic inner__sum(t): Int(w) = x + 1#w;
  seq t.clock {
    _pipe_reg = inner__sum;
  }
  assign y = _pipe_reg;
}

module Core(t: Timing) {
  input a(t): Int(8);
  input b(t): Int(8);
  output out(t + 1): Int(8);
} {
  mod u0 = LeafStage(8, t);
  mod u1 = LeafStage(8, t);
  assign {
    u0.x = a;
    u1.x = b;
    out = u0.y + u1.y;
  }
}

@top
module Top(t: Timing) {
  input a(t): Int(8);
  input b(t): Int(8);
  output out(t + 1): Int(8);
} {
  mod core = Core(t);
  assign {
    core.a = a;
    core.b = b;
    out = core.out;
  }
}
"#;

#[test]
fn neowave_and_vcd_preserve_multi_level_module_hierarchy_and_port_aliasing() {
    let design = elaborate_inline(HIERARCHICAL_DESIGN_NEO);
    let traced_hpp = emit_sim(
        &design,
        &SimOptions {
            fuse_pipelines: false,
            class_name: Some("TopSim".to_string()),
            enable_trace: true,
            ..SimOptions::default()
        },
    )
    .expect("emit_sim hierarchical");

    let dir = TempDir::new("neowave_hier");
    let hpp_path = dir.0.join("dut.sim.hpp");
    let main_path = dir.0.join("main.cpp");
    let bin_path = dir.0.join("runner");
    let nw_path = dir.0.join("out.neowave");
    let vcd_path = dir.0.join("out.vcd");

    fs::write(&hpp_path, &traced_hpp).unwrap();

    let driver = format!(
        r#"#include "dut.sim.hpp"
#include <cassert>

int main() {{
  TopSim sim;
  assert(sim.open_neowave("{nw}"));
  assert(sim.open_vcd("{vcd}"));

  sim.a = 10;
  sim.b = 20;
  sim.step();

  sim.a = static_cast<uint8_t>(static_cast<int8_t>(-5));
  sim.b = 3;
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
    assert_eq!(header.version, 1);
    assert_eq!(header.top, "Top");
    assert_eq!(frames.len(), 3);

    // 1. Verify root -> core -> (u0, u1) module tree structure and metadata.
    let root = &header.hierarchy;
    assert_eq!(root.name, "Top");
    assert_eq!(root.module, "Top");
    assert_eq!(root.source_module_name(), "Top");
    assert!(root.loc.is_some(), "root scope should carry source loc");
    assert_eq!(root.children.len(), 1);

    let core = &root.children[0];
    assert_eq!(core.name, "core");
    assert_eq!(core.module, "Core");
    assert_eq!(core.source_module_name(), "Core");
    assert_eq!(core.children.len(), 2);

    let u0 = &core.children[0];
    let u1 = &core.children[1];
    assert_eq!(u0.name, "u0");
    assert_eq!(u1.name, "u1");
    assert_eq!(u0.module, "LeafStage_8");
    assert_eq!(u0.source_module.as_deref(), Some("LeafStage"));
    assert_eq!(u0.source_module_name(), "LeafStage");
    assert_eq!(u1.module, "LeafStage_8");
    assert_eq!(u1.source_module_name(), "LeafStage");

    // 2. Verify exact unmangled local signal names (including leading `_` and embedded `__`).
    let u0_names: Vec<&str> = u0.signals.iter().map(|s| s.name.as_str()).collect();
    assert!(u0_names.contains(&"x"), "u0 should expose input port x");
    assert!(u0_names.contains(&"y"), "u0 should expose output port y");
    assert!(
        u0_names.contains(&"_pipe_reg"),
        "u0 should preserve leading underscore in _pipe_reg"
    );
    assert!(
        u0_names.contains(&"inner__sum"),
        "u0 should preserve embedded __ in inner__sum"
    );

    // Canonical signal paths use `.` rather than ambiguous `__`.
    assert!(
        header.signals.iter().any(|s| s.name == "core.u0._pipe_reg"),
        "canonical signal path should be core.u0._pipe_reg"
    );
    assert!(
        header
            .signals
            .iter()
            .any(|s| s.name == "core.u0.inner__sum"),
        "canonical signal path should be core.u0.inner__sum"
    );

    // 3. Verify submodule port aliasing: `core.a` and `core.u0.x` (PortInput) alias `Top.a`
    //    directly after passthrough folding with the exact same value stream ID (zero duplication).
    let top_a = root
        .signals
        .iter()
        .find(|s| s.name == "a")
        .expect("Top.a");
    let core_port_a = core
        .signals
        .iter()
        .find(|s| s.name == "a")
        .expect("core.a");
    assert_eq!(core_port_a.kind, "PortInput");
    assert_eq!(top_a.signal, core_port_a.signal);

    let u0_port_x = u0.signals.iter().find(|s| s.name == "x").expect("u0.x");
    let u0_port_y = u0.signals.iter().find(|s| s.name == "y").expect("u0.y");
    assert_eq!(u0_port_x.kind, "PortInput");
    assert_eq!(u0_port_y.kind, "PortOutput");
    assert_eq!(core_port_a.signal, u0_port_x.signal);

    // 4. Verify decoded signal values through aliased ports and internal registers.
    let mut cur = vec!["0".to_string(); header.signals.len()];
    let mut timeline = Vec::new();
    for f in &frames {
        for (sid, hex) in &f.d {
            cur[*sid as usize] = hex.clone();
        }
        timeline.push(cur.clone());
    }
    let u0_reg = u0
        .signals
        .iter()
        .find(|s| s.name == "_pipe_reg")
        .expect("u0._pipe_reg");
    let u1_reg = u1
        .signals
        .iter()
        .find(|s| s.name == "_pipe_reg")
        .expect("u1._pipe_reg");
    // After cycle 1: u0._pipe_reg = 10 + 1 = 11, u1._pipe_reg = 20 + 1 = 21, out = 32
    assert_eq!(
        format_typed_value(
            &timeline[1][u0_reg.signal as usize],
            &header.signals[u0_reg.signal as usize].hw_type
        ),
        "11"
    );
    assert_eq!(
        format_typed_value(
            &timeline[1][u1_reg.signal as usize],
            &header.signals[u1_reg.signal as usize].hw_type
        ),
        "21"
    );
    // After cycle 2: u0._pipe_reg = -5 + 1 = -4, u1._pipe_reg = 3 + 1 = 4
    assert_eq!(
        format_typed_value(
            &timeline[2][u0_reg.signal as usize],
            &header.signals[u0_reg.signal as usize].hw_type
        ),
        "-4"
    );
    assert_eq!(
        format_typed_value(
            &timeline[2][u1_reg.signal as usize],
            &header.signals[u1_reg.signal as usize].hw_type
        ),
        "4"
    );

    // 5. Verify direct C++ VCD and neowave->VCD emit identical nested $scope blocks.
    let converted_vcd = neowave_to_vcd(&nw_text).expect("neowave_to_vcd");
    assert!(converted_vcd.contains("$scope module Top $end"));
    assert!(converted_vcd.contains("$scope module core $end"));
    assert!(converted_vcd.contains("$scope module u0 $end"));
    assert!(converted_vcd.contains("$scope module u1 $end"));
    assert!(converted_vcd.contains("_pipe_reg $end"));
    assert!(converted_vcd.contains("inner__sum $end"));
    let strip_version = |s: &str| -> Vec<String> {
        s.lines()
            .filter(|l| !l.starts_with("$version"))
            .map(ToString::to_string)
            .collect()
    };
    assert_eq!(strip_version(&converted_vcd), strip_version(&direct_vcd));

    // 6. Verify terminal table renders module scopes cleanly.
    let table = format_neowave_table(&nw_text, 0, 5).expect("table");
    assert!(table.contains("core [Core]:"));
    assert!(table.contains("u0 [LeafStage_8]:"));
    assert!(table.contains("_pipe_reg"));
}

#[test]
fn neowave_hierarchy_survives_pipeline_fusion_without_dangling_ids() {
    // 2-stage pipeline inside a submodule so fusion eliminates stage-1 register.
    let src = r#"
module Pipe2(t: Timing) {
  input x(t): Int(8);
  output y(t + 2): Int(8);
} {
  reg s1(t + 1): Int(8);
  reg s2(t + 2): Int(8);
  seq t.clock {
    s1 = x + 1#8;
    s2 = s1 + 1#8;
  }
  assign y = s2;
}

@top
module Top(t: Timing) {
  input x(t): Int(8);
  output y(t + 2): Int(8);
} {
  mod p = Pipe2(t);
  assign {
    p.x = x;
    y = p.y;
  }
}
"#;
    let design = elaborate_inline(src);
    let flat = neo_sim::flatten::flatten_design(&design).expect("flatten");
    let analyzed = neo_sim::analysis::analyze_design(&flat, true).expect("analyze");
    assert!(
        !analyzed.eliminated_regs.is_empty(),
        "expected pipeline fusion to eliminate stage-1 reg"
    );

    let hpp = emit_sim(
        &design,
        &SimOptions {
            fuse_pipelines: true,
            class_name: Some("FusedTopSim".to_string()),
            enable_trace: true,
            ..SimOptions::default()
        },
    )
    .expect("emit_sim fused traced");

    // Extract embedded header JSON and parse it through parse_neowave to verify all IDs are valid.
    let start = hpp
        .find("R\"NEOWAVE(")
        .expect("embedded header start")
        + "R\"NEOWAVE(".len();
    let end = hpp[start..].find(")NEOWAVE\"").expect("embedded header end") + start;
    let header_json = &hpp[start..end];
    let (header, _) = parse_neowave(header_json).expect("parse fused header");
    assert!(header.fused);
    assert_eq!(header.hierarchy.children.len(), 1);
    assert_eq!(header.hierarchy.children[0].name, "p");
    assert_eq!(header.hierarchy.children[0].module, "Pipe2");
}

#[test]
fn parse_neowave_rejects_dangling_hierarchy_signal_id_and_bad_version() {
    let dangling = r#"{"format":"neowave","version":1,"top":"Top","fused":false,"clocks":[],"signals":[],"hierarchy":{"name":"Top","module":"Top","signals":[{"name":"x","kind":"Wire","signal":0}]}}"#;
    let err = parse_neowave(dangling).unwrap_err();
    assert!(err.message.contains("out-of-range signal id"));

    let bad_ver = r#"{"format":"neowave","version":99,"top":"Top","fused":false,"clocks":[],"signals":[],"hierarchy":{"name":"Top","module":"Top"}}"#;
    let err = parse_neowave(bad_ver).unwrap_err();
    assert!(err.message.contains("unsupported .neowave version"));
}

#[test]
fn interactive_ram_and_assertions_follow_their_clock_and_history() {
    let design = elaborate_inline(
        r#"
module Ram(sync: Bool, c: Clock) {
  input raddr(Dynamic(c)): Array(Bits(2), 2);
  output rdata(Dynamic(c)): Array(Bits(8), 2);
  input waddr(Dynamic(c)): Array(Bits(2), 1);
  input wdata(Dynamic(c)): Array(Bits(8), 1);
  input wmask(Dynamic(c)): Array(Bits(1), 1);
} {
  memory(c, 3, sync, 90#8);
}
@top module Top(a: Clock(reset: sync), b: Clock) {
  input en(Dynamic(a));
  input bad(Dynamic(b));
  output now(Dynamic(a)): Bits(16);
  output prev(Dynamic(a)): Bits(16);
} {
  for i in 0..2 {
    mod m = Ram(i == 1, a);
    assign m.raddr[0] = 0#2;
    assign m.raddr[1] = 1#2;
    assign m.waddr[0] = 1#2;
    assign m.wdata[0] = 165#8;
    assign m.wmask[0] = en;
    if i == 0 { assign now = m.rdata.castTo(Bits(16)); }
    else { assign prev = m.rdata.castTo(Bits(16)); }
  }
  seq b { assert(!bad, "clock b failed"); }
}
"#,
    );
    let dir = TempDir::new("debug_ram");
    let src = dir.0.join("debug.cpp");
    let exe = dir.0.join("debug");
    fs::write(&src, emit_interactive_cpp(&design).unwrap()).unwrap();
    compile_cpp(&src, &exe);
    let mut child = Command::new(&exe)
        .arg("--interactive")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(
            br#"{"cmd":"info"}
{"cmd":"set","port":"bad","hex":"1"}
{"cmd":"set","port":"en","hex":"1"}
{"cmd":"step","clock":"b"}
{"cmd":"reset","clock":"a"}
{"cmd":"set","port":"en","hex":"0"}
{"cmd":"step","clock":"a"}
{"cmd":"goto","cycle":0}
{"cmd":"set","port":"en","hex":"0"}
{"cmd":"step","clock":"a"}
{"cmd":"quit"}
"#,
        )
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    let replies: Vec<serde_json::Value> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let id = |name: &str| {
        replies[0]["header"]["signals"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["name"] == name)
            .unwrap()["id"]
            .as_u64()
            .unwrap() as usize
    };
    let (now, prev) = (id("now"), id("prev"));
    assert_eq!(replies[3]["ok"], false);
    assert!(
        replies[3]["error"]
            .as_str()
            .unwrap()
            .contains("clock b failed")
    );
    assert_eq!(replies[3]["cycle"], 0);
    // A reset edge still clocks RAM. The two read ports are packed low to high.
    assert_eq!(replies[4]["values"][now], "a55a");
    assert_eq!(replies[4]["values"][prev], "5a5a");
    assert_eq!(replies[6]["values"][prev], "a55a");
    // Rewind both the stored words and the registered read output.
    assert_eq!(replies[7]["values"][prev], "0");
    assert_eq!(replies[9]["values"][now], "5a5a");
    assert_eq!(replies[9]["values"][prev], "5a5a");
}

#[test]
fn fused_batches_sample_ram_and_assertions_on_each_edge() {
    let source = r#"
module Ram(sync: Bool, c: Clock) {
  input raddr(Dynamic(c)): Array(Bits(2), 1);
  output rdata(Dynamic(c)): Array(Bits(8), 1);
  input waddr(Dynamic(c)): Array(Bits(2), 1);
  input wdata(Dynamic(c)): Array(Bits(8), 1);
  input wmask(Dynamic(c)): Array(Bits(1), 1);
} {
  memory(c, 4, sync, 90#8);
}
@top module Top(clk: Clock(reset: sync)) {
  input x(Dynamic(clk)): Bits(8);
  input bad(Dynamic(clk));
  output y(Dynamic(clk)): Bits(8);
  output word(Dynamic(clk)): Bits(8);
} {
  mod ram = Ram(SYNC, clk);
  reg a(Dynamic(clk)): Bits(8) = 1#8;
  reg b(Dynamic(clk)): Bits(8) = 2#8;
  reg c(Dynamic(clk)): Bits(8) = 3#8;
  reg d(Dynamic(clk)): Bits(8) = 4#8;
  logic tap(Dynamic(clk)): Bits(8) = b ^ 7#8;
  assign ram.raddr[0] = 0#2;
  assign ram.waddr[0] = 0#2;
  assign ram.wdata[0] = tap;
  assign ram.wmask[0] = 1#1;
  assign word = ram.rdata[0];
  assign y = d;
  seq clk {
    a = ram.rdata[0] ^ x;
    b = a;
    c = tap;
    d = c;
    assert(!bad, "bad lane");
  }
}
"#;
    let dir = TempDir::new("batch_ram");
    for sync in ["false", "true"] {
        let design = elaborate_inline(&source.replace("SYNC", sync));
        for (name, fuse) in [("Fast", true), ("Reference", false)] {
            let (code, report) = neo_sim::emit_sim_with_report(
                &design,
                &SimOptions {
                    class_name: Some(name.into()),
                    fuse_pipelines: fuse,
                    enable_trace: false,
                    ..SimOptions::default()
                },
            )
            .unwrap();
            assert_eq!(report.fused_islands, if fuse { 2 } else { 0 });
            fs::write(dir.0.join(format!("{name}.hpp")), code).unwrap();
        }
        let main = dir.0.join("check.cpp");
        let exe = dir.0.join("check");
        fs::write(
            &main,
            r#"
#include "Fast.hpp"
#include "Reference.hpp"
#include <cassert>
#include <cstring>
int main() {
    Reference reference;
    Fast aos, soa;
    for (int round = 0; round < 2; ++round) {
        reference.step_reset();
        aos.step_reset();
        soa.step_reset();
        constexpr int n = 17;
        uint8_t x[n], bad[n]{}, y[n], word[n];
        Fast::Inputs in[n];
        Fast::Outputs out[n];
        for (int i = 0; i < n; ++i) in[i].x = x[i] = 31*i + round;
        aos.step_batch(in, out, n);
        soa.step_batch_soa(x, bad, y, word, n);
        for (int i = 0; i < n; ++i) {
            reference.x = x[i];
            reference.step();
            assert(reference.y == out[i].y && reference.y == y[i]);
            assert(reference.word == out[i].word && reference.word == word[i]);
        }
        // A captured failure on the second lane commits only the first edge.
        aos.neo_capture_assertions = true;
        in[1].bad = 1;
        aos.step_batch(in, out, n);
        assert(aos.neo_assertion_failure && std::strstr(aos.neo_assertion_failure, "bad lane"));
        reference.x = soa.x = x[0];
        reference.step();
        soa.step();
        aos.neo_assertion_failure = nullptr;
        aos.neo_capture_assertions = false;
        aos.bad = 0;
        for (int i = 0; i < 6; ++i) {
            reference.x = aos.x = soa.x = x[i];
            soa.step();
            aos.step();
            reference.step();
            assert(reference.y == aos.y && reference.word == aos.word);
        }
    }
}
"#,
        )
        .unwrap();
        compile_cpp(&main, &exe);
        assert!(Command::new(&exe).status().unwrap().success());
    }
}

#[test]
fn interactive_batch_mode_rejects_unknown_clock_and_accepts_valid_clock() {
    let design = elaborate_inline(OPTION_ALU_PIPE_NEO);
    let cpp = emit_interactive_cpp(&design).expect("emit_interactive_cpp");

    let dir = TempDir::new("interactive_unknown_clk");
    let cpp_path = dir.0.join("driver.cpp");
    let bin_path = dir.0.join("driver");
    let wave_path = dir.0.join("should_not_exist.neowave");

    fs::write(&cpp_path, &cpp).unwrap();
    compile_cpp(&cpp_path, &bin_path);

    let bad_out = Command::new(&bin_path)
        .args(["--clock", "nonexistent", "--cycles", "4"])
        .output()
        .expect("run unknown clock");
    assert!(
        !bad_out.status.success(),
        "expected non-zero exit status for unknown clock"
    );
    let stderr = String::from_utf8_lossy(&bad_out.stderr);
    assert!(
        stderr.contains("unknown clock: nonexistent"),
        "expected unknown clock error on stderr, got: {stderr}"
    );

    let bad_zero_out = Command::new(&bin_path)
        .args([
            "--clock",
            "nonexistent",
            "--cycles",
            "0",
            "--reset-cycles",
            "0",
            "--wave",
            wave_path.to_str().unwrap(),
        ])
        .output()
        .expect("run unknown clock with 0 cycles");
    assert!(!bad_zero_out.status.success());
    assert!(String::from_utf8_lossy(&bad_zero_out.stderr).contains("unknown clock: nonexistent"));
    assert!(
        !wave_path.exists(),
        "unknown clock must fail before creating waveform file"
    );

    let ok_out = Command::new(&bin_path)
        .args(["--clock", "t_clk", "--cycles", "4"])
        .output()
        .expect("run valid clock");
    assert!(
        ok_out.status.success(),
        "expected valid clock t_clk to succeed, stderr: {}",
        String::from_utf8_lossy(&ok_out.stderr)
    );
}

#[test]
fn neowave_and_vcd_trace_all_widths_and_reopen_after_close() {
    let src = r#"
@top module WideTrace(clk: Clock(reset: sync)) {
  input in1(Dynamic(clk)): Bits(1);
  input in8(Dynamic(clk)): Bits(8);
  input in32(Dynamic(clk)): Bits(32);
  input in64(Dynamic(clk)): Bits(64);
  input in100(Dynamic(clk)): Bits(100);
  input in160(Dynamic(clk)): Bits(160);
  output out1(Dynamic(clk)): Bits(1);
  output out8(Dynamic(clk)): Bits(8);
  output out32(Dynamic(clk)): Bits(32);
  output out64(Dynamic(clk)): Bits(64);
  output out100(Dynamic(clk)): Bits(100);
  output out160(Dynamic(clk)): Bits(160);
} {
  let t = Dynamic(clk);
  reg r1(t): Bits(1) = 0;
  reg r8(t): Bits(8) = 0;
  reg r32(t): Bits(32) = 0;
  reg r64(t): Bits(64) = 0;
  reg r100(t): Bits(100) = 0;
  reg r160(t): Bits(160) = 0;

  assign out1 = r1;
  assign out8 = r8;
  assign out32 = r32;
  assign out64 = r64;
  assign out100 = r100;
  assign out160 = r160;

  seq clk {
    r1 = in1;
    r8 = in8;
    r32 = in32;
    r64 = in64;
    r100 = in100;
    r160 = in160;
  }
}
"#;
    let design = elaborate_inline(src);
    let traced_hpp = emit_sim(
        &design,
        &SimOptions {
            fuse_pipelines: false,
            class_name: Some("WideTraceSim".to_string()),
            enable_trace: true,
            ..SimOptions::default()
        },
    )
    .expect("emit_sim traced");

    let dir = TempDir::new("wide_trace_reopen");
    let hpp_path = dir.0.join("dut.sim.hpp");
    let main_path = dir.0.join("main.cpp");
    let bin_path = dir.0.join("runner");
    let nw1_path = dir.0.join("s1.neowave");
    let vcd1_path = dir.0.join("s1.vcd");
    let nw2_path = dir.0.join("s2.neowave");
    let vcd2_path = dir.0.join("s2.vcd");

    fs::write(&hpp_path, &traced_hpp).unwrap();

    let driver = format!(
        r#"#include "dut.sim.hpp"
#include <cassert>
#include <string>

template <uint32_t W>
static void check_fmt_reuse(neo_sim::param_t<W> nonzero_val, neo_sim::param_t<W> zero_val) {{
  std::string hbuf, bbuf;
  neo_sim::to_hex_into<W>(nonzero_val, hbuf);
  assert(hbuf == neo_sim::to_hex<W>(nonzero_val));
  neo_sim::to_bin_into<W>(nonzero_val, bbuf);
  assert(bbuf == neo_sim::to_bin<W>(nonzero_val));

  // Transition nonzero -> zero -> nonzero reusing the same std::string capacity.
  neo_sim::to_hex_into<W>(zero_val, hbuf);
  assert(hbuf == "0");
  assert(hbuf == neo_sim::to_hex<W>(zero_val));
  neo_sim::to_bin_into<W>(zero_val, bbuf);
  assert(bbuf == std::string(W, '0'));
  assert(bbuf == neo_sim::to_bin<W>(zero_val));

  neo_sim::to_hex_into<W>(nonzero_val, hbuf);
  assert(hbuf == neo_sim::to_hex<W>(nonzero_val));
  neo_sim::to_bin_into<W>(nonzero_val, bbuf);
  assert(bbuf == neo_sim::to_bin<W>(nonzero_val));
}}

int main() {{
  check_fmt_reuse<1>(1, 0);
  check_fmt_reuse<8>(0xA5, 0);
  check_fmt_reuse<32>(0xDEADBEEFU, 0);
  check_fmt_reuse<64>(0x0123456789ABCDEFULL, 0);
  check_fmt_reuse<100>((neo_sim::u128_t(0xABCDEULL) << 64) | neo_sim::u128_t(0x1234567890ABCDEFULL), 0);
  check_fmt_reuse<160>(neo_sim::BitVec<160>::from_words({{0x1111222233334444ULL, 0x5555666677778888ULL, 0x9999AABBULL}}),
                       neo_sim::BitVec<160>{{}});

  WideTraceSim sim;
  sim.step_reset();

  auto set_all = [&](uint8_t v1, uint8_t v8, uint32_t v32, uint64_t v64,
                     neo_sim::u128_t v100, neo_sim::BitVec<160> v160) {{
    sim.in1 = v1;
    sim.in8 = v8;
    sim.in32 = v32;
    sim.in64 = v64;
    sim.in100 = v100;
    sim.in160 = v160;
  }};

  assert(sim.open_neowave("{nw1}"));
  assert(sim.open_vcd("{vcd1}"));

  // Cycle 1: all nonzero across 1, 8, 32, 64, 100, 160 bits
  set_all(1, 0xA5, 0xCAFEBABEU, 0xFEDCBA9876543210ULL,
          (neo_sim::u128_t(0x987654321ULL) << 64) | 0x0123456789ABCDEFULL,
          neo_sim::BitVec<160>::from_words({{0xAAAAAAAABBBBBBBBULL, 0xCCCCCCCCDDDDDDDDULL, 0xEEFFEEFFULL}}));
  sim.step();

  // Cycle 2: transition back to 0
  set_all(0, 0, 0, 0, 0, neo_sim::BitVec<160>{{}});
  sim.step();

  // Cycle 3: top-bit patterns (100-bit bit 99, 160-bit bit 159)
  set_all(1, 0x80, 0x80000001U, 0x8000000000000001ULL,
          (neo_sim::u128_t(1) << 99),
          neo_sim::BitVec<160>::from_words({{1ULL, 0ULL, (1ULL << 31)}}));
  sim.step();

  sim.close_neowave();
  sim.close_vcd();

  // Reopen second trace session on same simulator instance (cur_* buffers must be clean!)
  assert(sim.open_neowave("{nw2}"));
  assert(sim.open_vcd("{vcd2}"));

  // Cycle 4: transition some to 0, keep others nonzero
  set_all(0, 0x3C, 0, 0x1122334455667788ULL,
          neo_sim::u128_t(0),
          neo_sim::BitVec<160>::from_words({{0ULL, 0x123456789ABCDEF0ULL, 0ULL}}));
  sim.step();

  // Cycle 5: all zero
  set_all(0, 0, 0, 0, 0, neo_sim::BitVec<160>{{}});
  sim.step();

  sim.close_neowave();
  sim.close_vcd();
  return 0;
}}
"#,
        nw1 = nw1_path.display(),
        vcd1 = vcd1_path.display(),
        nw2 = nw2_path.display(),
        vcd2 = vcd2_path.display()
    );
    fs::write(&main_path, driver).unwrap();
    let compile = Command::new("c++")
        .args(["-O2", "-std=c++20", "-Wall", "-Wextra", "-Werror"])
        .arg(&main_path)
        .arg("-o")
        .arg(&bin_path)
        .output()
        .expect("invoke c++");
    assert!(
        compile.status.success(),
        "c++ failed:\n{}",
        String::from_utf8_lossy(&compile.stderr)
    );
    let run = Command::new(&bin_path).output().expect("run");
    assert!(run.status.success(), "runner failed");

    let strip_version = |s: &str| -> Vec<String> {
        s.lines()
            .filter(|l| !l.starts_with("$version"))
            .map(ToString::to_string)
            .collect()
    };

    for (nw_p, vcd_p, exp_frames) in [(&nw1_path, &vcd1_path, 4), (&nw2_path, &vcd2_path, 3)] {
        let nw_text = fs::read_to_string(nw_p).expect("read .neowave");
        let direct_vcd = fs::read_to_string(vcd_p).expect("read .vcd");
        let (_hdr, frames) = parse_neowave(&nw_text).expect("parse_neowave");
        assert_eq!(frames.len(), exp_frames);
        let converted_vcd = neowave_to_vcd(&nw_text).expect("neowave_to_vcd");
        assert_eq!(strip_version(&converted_vcd), strip_version(&direct_vcd));
    }

    let nw1_text = fs::read_to_string(&nw1_path).unwrap();
    let (hdr1, frames1) = parse_neowave(&nw1_text).unwrap();
    let out160_id = hdr1.signals.iter().find(|s| s.name == "out160").unwrap().id;
    let out100_id = hdr1.signals.iter().find(|s| s.name == "out100").unwrap().id;
    assert!(frames1[1].d.iter().any(|(id, v)| *id == out160_id && v == "eeffeeffccccccccddddddddaaaaaaaabbbbbbbb"));
    assert!(frames1[2].d.iter().any(|(id, v)| *id == out160_id && v == "0"));
    assert!(frames1[3].d.iter().any(|(id, v)| *id == out160_id && v == "8000000000000000000000000000000000000001"));
    assert!(frames1[3].d.iter().any(|(id, v)| *id == out100_id && v == "8000000000000000000000000"));

    // Verify reopened session starts with full cycle snapshot (all NUM_TRACED signals present)
    // and properly captures non-zero -> zero transition on out100.
    let nw2_text = fs::read_to_string(&nw2_path).unwrap();
    let (hdr2, frames2) = parse_neowave(&nw2_text).unwrap();
    assert_eq!(frames2[0].d.len(), hdr2.signals.len());
    assert!(frames2[1].d.iter().any(|(id, v)| *id == out100_id && v == "0"));
}
