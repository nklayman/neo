use std::fs;
use std::path::PathBuf;

use neo_test::{HwOption, WideBits, parse_neowave};

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "neo_test_suite_{tag}_{}_{:?}",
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

// 1. Real external `.neo` file from `examples/advanced/alu_pipeline/alu_pipeline.neo`!
mod alu_pipe_example {
    neo_test::neo_dut!("../../examples/advanced/alu_pipeline/alu_pipeline.neo");
}

// 2. Inline tagged unions + built-in `Option(T)` + odd-width signed `Int(12)`!
mod option_union_pipe {
    neo_test::neo_dut!(
        inline = r#"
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
"#
    );
}

// 3. Wide >128-bit `Bits(192)` + `Array` + `Tuple`!
mod wide_and_composite {
    neo_test::neo_dut!(
        inline = r#"
@top
module WideAndArr(t: Timing) {
  input wide_in(t): Bits(192);
  input arr_in(t): Array(Int(8), 3);
  output wide_out(t + 1): Bits(192);
  output sum_out(t + 1): Int(8);
} {
  reg w1(t + 1): Bits(192);
  reg s1(t + 1): Int(8);
  seq t.clock {
    w1 = wide_in ^ 0xff#192;
    s1 = arr_in[0] + arr_in[1] + arr_in[2];
  }
  assign {
    wide_out = w1;
    sum_out = s1;
  }
}
"#
    );
}

#[test]
fn real_alu_pipeline_example_with_generated_rust_types() {
    use alu_pipe_example::{AluOp, AluReq, AluResp, TopDut};

    let mut dut = TopDut::builder().never_wave().build();

    dut.set_req(AluReq {
        op: AluOp::Add,
        a: -120,
        b: 350,
        shamt: 0,
    })
    .step();

    dut.set_req(AluReq {
        op: AluOp::Sub,
        a: 42,
        b: 42,
        shamt: 0,
    })
    .step();

    assert_eq!(
        dut.resp(),
        AluResp {
            result: 230,
            zero: false,
            lt_signed: true,
        }
    );

    dut.set_req(AluReq {
        op: AluOp::Sar,
        a: -64,
        b: 0,
        shamt: 2,
    })
    .step();

    assert_eq!(
        dut.resp(),
        AluResp {
            result: 0,
            zero: true,
            lt_signed: false,
        }
    );

    dut.step();
    assert_eq!(
        dut.resp(),
        AluResp {
            result: -16,
            zero: false,
            lt_signed: true,
        }
    );
}

#[test]
fn tagged_unions_hw_option_and_odd_width_signed_ints() {
    use option_union_pipe::{AluCmd, Op, Packet, UnionPipeDut};

    let mut dut = UnionPipeDut::builder().never_wave().build();

    // Cycle 1: Cmd(Add, -500, 123) -> -377 at cycle 2
    dut.set_pkt(Packet::Cmd(AluCmd {
        op: Op::Add,
        a: -500,
        b: 123,
    }))
    .step();
    assert_eq!(dut.out(), HwOption::Invalid);

    // Cycle 2: Err(5) -> Invalid at cycle 3; cycle 1 result arrives!
    dut.set_pkt(Packet::Err(5)).step();
    assert_eq!(dut.out(), HwOption::Valid(-377));

    // Cycle 3: Cmd(Sub, 100, 900) -> -800 at cycle 4; Err produces Invalid!
    dut.set_pkt(Packet::Cmd(AluCmd {
        op: Op::Sub,
        a: 100,
        b: 900,
    }))
    .step();
    assert_eq!(dut.out(), HwOption::Invalid);

    // Cycle 4: Idle -> flush
    dut.set_pkt(Packet::Idle).step();
    assert_eq!(dut.out(), HwOption::Valid(-800));

    dut.step();
    assert_eq!(dut.out(), HwOption::Invalid);
}

#[test]
fn wide_192bit_and_array_roundtrip() {
    use wide_and_composite::WideAndArrDut;

    let mut dut = WideAndArrDut::builder().never_wave().build();
    let val = WideBits::<192>::from_hex("0xdeadbeef_cafebabe_12345678_9abcdef0_fedcba98_76543210")
        .unwrap();
    let expected =
        WideBits::<192>::from_hex("0xdeadbeef_cafebabe_12345678_9abcdef0_fedcba98_765432ef")
            .unwrap();

    dut.set_wide_in(val).set_arr_in([-10, 25, -3]).step();
    assert_eq!(dut.wide_out(), expected);
    assert_eq!(dut.sum_out(), 12);
}

#[test]
fn dynamic_waveform_generated_only_on_failure_with_full_internal_state() {
    use option_union_pipe::{AluCmd, Op, Packet, UnionPipeDut};

    let dir = TempDir::new("panic_wave");

    // 1. Passing run under default WaveMode::OnFailure writes ZERO waveform files!
    {
        let mut dut = UnionPipeDut::builder()
            .wave_on_failure()
            .wave_dir(&dir.0)
            .test_name("passing_case")
            .build();
        dut.set_pkt(Packet::Cmd(AluCmd {
            op: Op::Add,
            a: 7,
            b: 8,
        }))
        .step()
        .set_pkt(Packet::Idle)
        .step();
        assert_eq!(dut.out(), HwOption::Valid(15));
    }
    assert!(
        !dir.0.join("passing_case.neowave").exists(),
        "passing test should not dump a waveform under WaveMode::OnFailure"
    );

    // 2. Panicking run automatically replays through unfused TraceSim and writes .neowave + .vcd!
    let dir_for_panic = dir.0.clone();
    let res = std::panic::catch_unwind(move || {
        let mut dut = UnionPipeDut::builder()
            .wave_on_failure()
            .also_vcd(true)
            .wave_dir(&dir_for_panic)
            .test_name("failing_case")
            .build();

        dut.set_pkt(Packet::Cmd(AluCmd {
            op: Op::Add,
            a: -20,
            b: 5,
        }))
        .step();
        dut.set_pkt(Packet::Idle).step();
        // Deliberately wrong expectation to trigger panic -> automatic failure waveform replay!
        assert_eq!(dut.out(), HwOption::Valid(999));
    });
    assert!(res.is_err(), "expected deliberate assertion failure panic");

    let nw_path = dir.0.join("failing_case.neowave");
    let vcd_path = dir.0.join("failing_case.vcd");
    assert!(
        nw_path.exists(),
        "failure waveform {} was not generated on panic!",
        nw_path.display()
    );
    assert!(
        vcd_path.exists(),
        "failure VCD {} was not generated on panic!",
        vcd_path.display()
    );

    let nw_text = fs::read_to_string(&nw_path).unwrap();
    let (header, frames) = parse_neowave(&nw_text).expect("valid .neowave");
    assert_eq!(header.top, "UnionPipe");
    assert!(
        !header.fused,
        "failure replay must use unfused TraceSim so all pipeline stages are visible"
    );
    assert_eq!(frames.len(), 3); // cycle 0 + 2 steps

    // Verify internal pipeline registers `s1` and `s2` are present alongside ports, with SingleCycle offsets!
    let names: Vec<&str> = header.signals.iter().map(|s| s.name.as_str()).collect();
    assert!(names.contains(&"pkt"), "missing pkt in {names:?}");
    assert!(
        names.contains(&"s1"),
        "missing internal reg s1 in {names:?}"
    );
    assert!(
        names.contains(&"s2"),
        "missing internal reg s2 in {names:?}"
    );
    assert!(names.contains(&"out"), "missing out in {names:?}");

    let table = neo_test::format_neowave_table(&nw_text, 0, 10).unwrap();
    assert!(
        table.contains(".Valid(-15)"),
        "expected actual result -15 in failure trace:\n{table}"
    );

    let vcd_text = fs::read_to_string(&vcd_path).unwrap();
    assert!(vcd_text.contains("$scope module UnionPipe $end"));
    assert!(vcd_text.contains("$dumpvars"));
}

#[test]
fn explicit_builder_codegen_for_build_rs() {
    let dir = TempDir::new("builder_out");
    let out_rs = dir.0.join("alu_sim.rs");
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let neo_file = manifest_dir.join("../../examples/advanced/alu_pipeline/alu_pipeline.neo");

    let generated_path = neo_test::Builder::new(&neo_file)
        .out_file(&out_rs)
        .build()
        .expect("Builder::build");
    assert_eq!(generated_path, out_rs);
    let code = fs::read_to_string(&out_rs).unwrap();
    assert!(code.contains("pub enum AluOp"));
    assert!(code.contains("pub struct AluReq"));
    assert!(code.contains("pub struct AluResp"));
    assert!(code.contains("pub struct TopDut"));
}

mod native_ram {
    neo_test::neo_dut!("../../examples/advanced/processor/tests/ram_test.neo");
}

#[test]
fn native_byte_writes_and_registered_reads() {
    let mut dut = native_ram::TopDut::builder().never_wave().build();
    dut.set_ra(3)
        .set_wa([3, 3])
        .set_d([0xaabbccdd_u32 as i32, 0x11223344])
        .set_en([0b1110, 0b0011])
        .step();
    // Registered read sees the old word, depth-one asynchronous read sees the new word.
    assert_eq!((dut.q(), dut.single()), (0, 0xaabbcc00));
    dut.set_en([0, 0]).step();
    assert_eq!(dut.q(), 0xaabb3344);
    dut.set_ra(6).set_wa([6, 7]).set_en([15, 15]).step();
    assert_eq!((dut.q(), dut.single()), (0, 0xaabbccdd));
    dut.set_ra(3).set_en([0, 0]).step();
    assert_eq!(dut.q(), 0xaabb3344);
}

mod native_assertion {
    neo_test::neo_dut!(
        inline = r#"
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
"#
    );
}

#[test]
fn clocked_assertion_panics_in_rust_and_replays_the_failure() {
    let dir = TempDir::new("native_assertion");
    let result = std::panic::catch_unwind(|| {
        let mut dut = native_assertion::TopDut::builder()
            .wave_on_failure()
            .wave_dir(&dir.0)
            .test_name("guard")
            .build();
        dut.reset(2).set_ready(true).step().set_ready(false).step();
    });
    let error = result.expect_err("expected a clocked assertion failure");
    let message = error.downcast_ref::<String>().unwrap();
    assert!(
        message.contains("cycle 4:") && message.contains("expected 100% ready"),
        "{message}"
    );
    let trace = fs::read_to_string(dir.0.join("guard.neowave")).unwrap();
    let (_, frames) = parse_neowave(&trace).unwrap();
    assert_eq!(frames.len(), 5);
}
