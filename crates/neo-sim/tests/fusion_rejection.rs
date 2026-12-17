//! Unit and IR-level tests verifying that `neo-sim` refuses (or splits) pipeline fusion
//! whenever any structural soundness precondition is violated — even if `IrTiming` metadata
//! is manually forged or misleading.

use std::collections::BTreeMap;
use std::path::Path;

use neo_check::check_program;
use neo_diag::DiagnosticFormatter;
use neo_elab::elaborate;
use neo_ir::{
    BinaryOp, BitConst, ClockEdge, Expr, HwType, IrAssign, IrDesign, IrModule, IrModuleTiming,
    IrPort, IrReset, IrResetKind, IrSeqBlock, IrSignal, IrTiming, LValue, ModuleId, PortDir,
    SignalId, SignalKind, Stmt,
};
use neo_sim::{
    BatchStrategy, SimOptions, analysis::analyze_design, emit_sim_with_report,
    flatten::flatten_design,
};
use neo_workspace::{MemorySourceProvider, Workspace};

fn compile_neo(source: &str) -> IrDesign {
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
    res.design.expect("elaborate")
}

/// Builds a synthetic 3-stage `SingleCycle` pipeline (`x(t) -> r1(t+1) -> r2(t+2) -> r3(t+3) -> y`)
/// directly in IR so individual tests can surgically inject invalid edges while keeping
/// misleading `SingleCycle` timing metadata.
fn make_synthetic_3stage_ir() -> IrDesign {
    let clk = SignalId(0);
    let x = SignalId(1);
    let r1 = SignalId(2);
    let r2 = SignalId(3);
    let r3 = SignalId(4);
    let y = SignalId(5);

    let m = IrModule {
        implementation: Default::default(),
        properties: vec![],
        id: ModuleId(0),
        name: "Pipe3".to_string(),
        source_name: "Pipe3".to_string(),
        is_top: true,
        ports: vec![
            IrPort {
                signal: clk,
                name: "t_clk".to_string(),
                dir: PortDir::Input,
            },
            IrPort {
                signal: x,
                name: "x".to_string(),
                dir: PortDir::Input,
            },
            IrPort {
                signal: y,
                name: "y".to_string(),
                dir: PortDir::Output,
            },
        ],
        interfaces: vec![],
        signals: vec![
            IrSignal {
                id: clk,
                name: "t_clk".to_string(),
                kind: SignalKind::PortInput,
                width: 1,
                hw_type: HwType::Clock,
            },
            IrSignal {
                id: x,
                name: "x".to_string(),
                kind: SignalKind::PortInput,
                width: 32,
                hw_type: HwType::Int { width: 32 },
            },
            IrSignal {
                id: r1,
                name: "r1".to_string(),
                kind: SignalKind::Reg,
                width: 32,
                hw_type: HwType::Int { width: 32 },
            },
            IrSignal {
                id: r2,
                name: "r2".to_string(),
                kind: SignalKind::Reg,
                width: 32,
                hw_type: HwType::Int { width: 32 },
            },
            IrSignal {
                id: r3,
                name: "r3".to_string(),
                kind: SignalKind::Reg,
                width: 32,
                hw_type: HwType::Int { width: 32 },
            },
            IrSignal {
                id: y,
                name: "y".to_string(),
                kind: SignalKind::PortOutput,
                width: 32,
                hw_type: HwType::Int { width: 32 },
            },
        ],
        instances: vec![],
        assigns: vec![IrAssign {
            lhs: LValue::Whole { signal: y },
            rhs: Expr::Signal { id: r3, width: 32 },
        }],
        comb_blocks: vec![],
        seq_blocks: vec![IrSeqBlock {
            name: None,
            clock: clk,
            edge: ClockEdge::Posedge,
            reset: None,
            stmts: vec![
                Stmt::Assign {
                    lhs: LValue::Whole { signal: r1 },
                    rhs: Expr::Binary {
                        op: BinaryOp::Add,
                        lhs: Box::new(Expr::Signal { id: x, width: 32 }),
                        rhs: Box::new(Expr::Const(BitConst::from_u64(1, 32))),
                        width: 32,
                    },
                },
                Stmt::Assign {
                    lhs: LValue::Whole { signal: r2 },
                    rhs: Expr::Binary {
                        op: BinaryOp::Add,
                        lhs: Box::new(Expr::Signal { id: r1, width: 32 }),
                        rhs: Box::new(Expr::Const(BitConst::from_u64(2, 32))),
                        width: 32,
                    },
                },
                Stmt::Assign {
                    lhs: LValue::Whole { signal: r3 },
                    rhs: Expr::Binary {
                        op: BinaryOp::Add,
                        lhs: Box::new(Expr::Signal { id: r2, width: 32 }),
                        rhs: Box::new(Expr::Const(BitConst::from_u64(3, 32))),
                        width: 32,
                    },
                },
            ],
        }],
    };

    let mut timings = BTreeMap::new();
    let sc = |offset: i64| IrTiming::SingleCycle {
        trigger: 0,
        offset,
        clock: "t_clk".to_string(),
    };
    timings.insert(x, sc(0));
    timings.insert(r1, sc(1));
    timings.insert(r2, sc(2));
    timings.insert(r3, sc(3));
    timings.insert(y, sc(3));

    let mut design = IrDesign::new();
    design.top_modules.push(ModuleId(0));
    design.modules.push(m);
    design.module_timing.insert(
        ModuleId(0),
        IrModuleTiming {
            signal_timings: timings,
            instance_bindings: BTreeMap::new(),
            clocks: vec![],
        },
    );
    design
}

#[test]
fn baseline_synthetic_3stage_ir_fuses() {
    let design = make_synthetic_3stage_ir();
    let (_code, report) = emit_sim_with_report(&design, &SimOptions::default()).expect("emit");
    assert_eq!(report.fused_islands, 1);
    assert_eq!(report.max_fused_depth, 3);
    assert_eq!(report.eliminated_regs, 2);
}

#[test]
fn rejects_self_feedback_even_with_forged_single_cycle_timing() {
    let mut design = make_synthetic_3stage_ir();
    // Forge r1 = r1 + 1 (self-feedback!) while keeping r1's timing as SingleCycle(offset=1).
    design.modules[0].seq_blocks[0].stmts[0] = Stmt::Assign {
        lhs: LValue::Whole {
            signal: SignalId(2),
        },
        rhs: Expr::Binary {
            op: BinaryOp::Add,
            lhs: Box::new(Expr::Signal {
                id: SignalId(2),
                width: 32,
            }),
            rhs: Box::new(Expr::Const(BitConst::from_u64(1, 32))),
            width: 32,
        },
    };
    let flat = flatten_design(&design).expect("flatten");
    let analyzed = analyze_design(&flat, true).expect("analyze");
    let r1_id = flat.signals.iter().find(|s| s.name == "r1").expect("r1").id;
    // r1 reads itself -> [r1..r3] must NOT fuse as depth 3, and r1 must remain stateful!
    assert!(!analyzed.eliminated_regs.contains(&r1_id));
    assert!(analyzed.domains[0].stateful_regs.contains(&r1_id));
    for isl in &analyzed.domains[0].fused_islands {
        assert!(isl.depth <= 2, "r1 self-loop leaked into island: {isl:?}");
    }
}

#[test]
fn rejects_mid_stage_self_feedback_even_with_forged_timing() {
    let mut design = make_synthetic_3stage_ir();
    // Forge r2 = r1 + r2 (middle stage self-loop!).
    design.modules[0].seq_blocks[0].stmts[1] = Stmt::Assign {
        lhs: LValue::Whole {
            signal: SignalId(3),
        },
        rhs: Expr::Binary {
            op: BinaryOp::Add,
            lhs: Box::new(Expr::Signal {
                id: SignalId(2),
                width: 32,
            }),
            rhs: Box::new(Expr::Signal {
                id: SignalId(3),
                width: 32,
            }),
            width: 32,
        },
    };
    let (_code, report) = emit_sim_with_report(&design, &SimOptions::default()).expect("emit");
    assert_eq!(report.fused_islands, 0);
    assert_eq!(report.eliminated_regs, 0);
}

#[test]
fn rejects_backward_feedback_from_later_stage_even_with_forged_timing() {
    let mut design = make_synthetic_3stage_ir();
    // Forge r1 = x + r3 (reads later stage r3!) while keeping forged SingleCycle timing.
    design.modules[0].seq_blocks[0].stmts[0] = Stmt::Assign {
        lhs: LValue::Whole {
            signal: SignalId(2),
        },
        rhs: Expr::Binary {
            op: BinaryOp::Add,
            lhs: Box::new(Expr::Signal {
                id: SignalId(1),
                width: 32,
            }),
            rhs: Box::new(Expr::Signal {
                id: SignalId(4),
                width: 32,
            }),
            width: 32,
        },
    };
    let (_code, report) = emit_sim_with_report(&design, &SimOptions::default()).expect("emit");
    // stage0_clean rejects `[r1..r3]` because stage 0 reads `r3` inside `[r1..r3]`.
    assert_eq!(report.fused_islands, 0);
    assert_eq!(report.eliminated_regs, 0);
}

#[test]
fn splits_on_skip_edge_reading_two_stages_back() {
    let mut design = make_synthetic_3stage_ir();
    // Forge r3 = r2 + r1 (reads r1 from 2 stages back!).
    design.modules[0].seq_blocks[0].stmts[2] = Stmt::Assign {
        lhs: LValue::Whole {
            signal: SignalId(4),
        },
        rhs: Expr::Binary {
            op: BinaryOp::Add,
            lhs: Box::new(Expr::Signal {
                id: SignalId(3),
                width: 32,
            }),
            rhs: Box::new(Expr::Signal {
                id: SignalId(2),
                width: 32,
            }),
            width: 32,
        },
    };
    let (_code, report) = emit_sim_with_report(&design, &SimOptions::default()).expect("emit");
    // r1 is read by BOTH r2 and r3 (external to stage 2) AND stage 3 reads r1 (not only r2):
    // must cut before r3 AND after r1, so NO 3-stage fusion happens!
    assert_eq!(report.fused_islands, 0);
    assert_eq!(report.eliminated_regs, 0);
}

#[test]
fn splits_when_mid_stage_reads_top_level_input_directly() {
    let src = r#"
@top
module MidInput(t: Timing) {
  input a(t): Int(32);
  input b(t + 2): Int(32);
  output y(t + 4): Int(32);
} {
  reg s1(t + 1): Int(32);
  reg s2(t + 2): Int(32);
  reg s3(t + 3): Int(32);
  reg s4(t + 4): Int(32);
  seq t.clock {
    s1 = a + 1#32;
    s2 = s1 + 2#32;
    s3 = s2 + b;   // reads top-level input `b` partway through the pipeline!
    s4 = s3 + 4#32;
  }
  assign y = s4;
}
"#;
    let design = compile_neo(src);
    let (_code, report) = emit_sim_with_report(&design, &SimOptions::default()).expect("emit");
    // Must split cleanly between s2 and s3 into two depth-2 islands: [s1..s2] and [s3..s4]!
    assert_eq!(report.fused_islands, 2);
    assert_eq!(report.max_fused_depth, 2);
    assert_eq!(report.eliminated_regs, 2);
}

#[test]
fn splits_or_refuses_mixed_reset_and_unreset_stages() {
    // 4-stage pipeline on a sync-reset clock where stages 1-2 have reset `= 0`
    // and stages 3-4 have NO reset: must split at the reset boundary (2 depth-2 islands),
    // NOT fuse across a mixed reset boundary!
    let src = r#"
module MixedResetPipe(t: Timing) {
  input x(t): Int(32);
  output y(t + 4): Int(32);
} {
  reg s1(t + 1): Int(32) = 0#32;
  reg s2(t + 2): Int(32) = 0#32;
  reg s3(t + 3): Int(32);
  reg s4(t + 4): Int(32);
  seq t.clock {
    s1 = x + 1#32;
    s2 = s1 + 2#32;
    s3 = s2 + 3#32;
    s4 = s3 + 4#32;
  }
  assign y = s4;
}

@top
module Top(clk: Clock(reset: sync)) {
  input x(Dynamic(clk)): Int(32);
  output y(Dynamic(clk)): Int(32);
} {
  mod p = MixedResetPipe(Dynamic(clk));
  assign p.x = x;
  assign y = p.y;
}
"#;
    let design = compile_neo(src);
    let (_code, report) = emit_sim_with_report(&design, &SimOptions::default()).expect("emit");
    // Must NOT fuse all 4 stages together (max_fused_depth must be 2, split at s2|s3).
    assert_eq!(report.fused_islands, 2);
    assert_eq!(report.max_fused_depth, 2);

    // Also test alternating reset / noreset / reset on a 3-stage IR -> 0 islands!
    let mut alt = make_synthetic_3stage_ir();
    let rst = SignalId(6);
    alt.modules[0].ports.push(IrPort {
        signal: rst,
        name: "t_clk_rst".to_string(),
        dir: PortDir::Input,
    });
    alt.modules[0].signals.push(IrSignal {
        id: rst,
        name: "t_clk_rst".to_string(),
        kind: SignalKind::PortInput,
        width: 1,
        hw_type: HwType::Bits { width: 1 },
    });
    // Reset only r2 (middle register), leaving r1 and r3 unreset.
    alt.modules[0].seq_blocks[0].reset = Some(IrReset {
        signal: rst,
        kind: IrResetKind::Sync,
        stmts: vec![Stmt::Assign {
            lhs: LValue::Whole {
                signal: SignalId(3),
            },
            rhs: Expr::Const(BitConst::zero(32)),
        }],
    });
    let (_c, rep_alt) = emit_sim_with_report(&alt, &SimOptions::default()).expect("emit");
    assert_eq!(rep_alt.fused_islands, 0);
    assert_eq!(rep_alt.eliminated_regs, 0);
}

#[test]
fn rejects_conditional_hold_without_else_as_fusion_candidate() {
    let src = r#"
@top
module CondHoldPipe(t: Timing) {
  input en(t): Bits(1);
  input x(t): Int(32);
  output y(t + 3): Int(32);
} {
  reg s1(t + 1): Int(32);
  reg s2(t + 2): Int(32);
  reg s3(t + 3): Int(32);
  seq t.clock {
    if en {
      s1 = x + 1#32; // conditional update without `else` -> holds previous value!
    }
    s2 = s1 + 2#32;
    s3 = s2 + 3#32;
  }
  assign y = s3;
}
"#;
    let design = compile_neo(src);
    let flat = flatten_design(&design).expect("flatten");
    let analyzed = analyze_design(&flat, true).expect("analyze");
    // s1 must NOT be eliminated (it is stateful hold state), while [s2..s3] is a valid depth-2 tail.
    let s1_id = flat.signals.iter().find(|s| s.name == "s1").expect("s1").id;
    assert!(!analyzed.eliminated_regs.contains(&s1_id));
    assert!(analyzed.domains[0].stateful_regs.contains(&s1_id));
    for isl in &analyzed.domains[0].fused_islands {
        assert_eq!(isl.depth, 2);
    }
}

#[test]
fn splits_island_at_external_output_tap() {
    let src = r#"
@top
module TappedOpenLoop(t: Timing) {
  input x(t): Int(32);
  output mid(t + 2): Int(32);
  output y(t + 4): Int(32);
} {
  reg s1(t + 1): Int(32);
  reg s2(t + 2): Int(32);
  reg s3(t + 3): Int(32);
  reg s4(t + 4): Int(32);
  seq t.clock {
    s1 = x + 1#32;
    s2 = s1 + 2#32;
    s3 = s2 + 3#32;
    s4 = s3 + 4#32;
  }
  assign mid = s2;
  assign y = s4;
}
"#;
    let design = compile_neo(src);
    let (_code, report) = emit_sim_with_report(&design, &SimOptions::default()).expect("emit");
    // External tap at s2 must split [s1..s4] into [s1..s2] (depth 2) + [s3..s4] (depth 2).
    assert_eq!(report.fused_islands, 2);
    assert_eq!(report.max_fused_depth, 2);
    assert_eq!(report.eliminated_regs, 2);
    assert_eq!(report.stateful_regs, 0);
    // Multi-island open-loop with tap super-steps cleanly at k_min = 2.
    assert_eq!(
        report.batch_strategies[0].1,
        BatchStrategy::ClosedLoopSuperStep { k_min: 2 }
    );
}

#[test]
fn option_guard_refused_when_invalid_payload_bits_leak() {
    // Pipeline casts `Option(Int(32))` raw bits directly (bypassing `match`) so payload bits
    // leak into the output even when tag == Invalid -> `invalid_guard` MUST be `None`!
    let src = r#"
@top
module LeakyOptPipe(t: Timing) {
  input req(t): Option(Int(32));
  output resp(t + 3): Bits(33);
} {
  reg s1(t + 1): Bits(33);
  reg s2(t + 2): Bits(33);
  reg s3(t + 3): Bits(33);
  seq t.clock {
    s1 = req.castTo(Bits(33)) ^ 0x1234#33;
    s2 = s1 ^ 0x5678#33;
    s3 = s2 ^ 0x9abc#33;
  }
  assign resp = s3;
}
"#;
    let design = compile_neo(src);
    let (_code, report) = emit_sim_with_report(&design, &SimOptions::default()).expect("emit");
    assert_eq!(report.fused_islands, 1);
    assert_eq!(
        report.invalid_guarded_islands, 0,
        "must not emit invalid_guard when payload bits reach output"
    );
}

#[test]
fn union_guard_supports_nonzero_payloadless_tag() {
    // Custom union where the payload-less variant (`Idle`) is NOT tag 0 (it is tag 1!).
    let src = r#"
union Packet {
  Data(Int(32)),
  @reset Idle,
}

module Stage(t: Timing) {
  input req(t): Packet;
  output reg resp(t + 1): Packet;
} {
  seq t.clock {
    resp = match req {
      Data(x) => .Data((x + 7#32) ^ (x << 3#5)),
      Idle => .Idle,
    };
  }
}

@top
module NonZeroTagPipe(t: Timing) {
  input req(t): Packet;
  output resp(t + 3): Packet;
} {
  mod s0 = Stage(t);
  mod s1 = Stage(t + 1);
  mod s2 = Stage(t + 2);
  assign {
    s0.req = req;
    s1.req = s0.resp;
    s2.req = s1.resp;
    resp = s2.resp;
  }
}
"#;
    let design = compile_neo(src);
    let flat = flatten_design(&design).expect("flatten");
    let analyzed = analyze_design(&flat, true).expect("analyze");
    assert_eq!(analyzed.domains[0].fused_islands.len(), 1);
    let guard = analyzed.domains[0].fused_islands[0]
        .invalid_guard
        .as_ref()
        .expect("should prove guard for non-zero payload-less tag Idle");
    assert_eq!(guard.tag_width, 1);
    assert_eq!(guard.invalid_tag, 1, "Idle is variant index 1, not 0");
}

#[test]
fn open_loop_with_comb_feedthrough_does_not_claim_open_loop_vectorized() {
    // Single fused island, zero stateful regs, PLUS a direct combinational feedthrough
    // `bypass = x ^ 0xff`: `OpenLoopVectorized` is NOT allowed because `bypass` depends
    // directly on `x` (offset 0), not on `s3` (offset 3).
    let src = r#"
@top
module CombBypassPipe(t: Timing) {
  input x(t): Int(32);
  output bypass(t): Int(32);
  output y(t + 3): Int(32);
} {
  reg s1(t + 1): Int(32);
  reg s2(t + 2): Int(32);
  reg s3(t + 3): Int(32);
  seq t.clock {
    s1 = x + 1#32;
    s2 = s1 + 2#32;
    s3 = s2 + 3#32;
  }
  assign bypass = x ^ 0xff#32;
  assign y = s3;
}
"#;
    let design = compile_neo(src);
    let (_code, report) = emit_sim_with_report(&design, &SimOptions::default()).expect("emit");
    assert_eq!(report.fused_islands, 1);
    assert_eq!(report.stateful_regs, 0);
    // Must NOT pick OpenLoopVectorized (which assumes all outputs come only from the ring).
    assert!(
        !matches!(
            report.batch_strategies[0].1,
            BatchStrategy::OpenLoopVectorized { .. }
        ),
        "OpenLoopVectorized is invalid when an output has direct combinational input feedthrough"
    );
}

#[test]
fn dynamic_chains_require_independent_unconditional_stages() {
    let template = r#"
@top module Top(clk: Clock(reset: sync)) {
  input x(Dynamic(clk)): Bits(8);
  input flush(Dynamic(clk));
  output y(Dynamic(clk)): Bits(8);
} {
  reg a(Dynamic(clk)): Bits(8) = 0;
  reg b(Dynamic(clk)): Bits(8) = 0;
  logic next(Dynamic(clk)): Bits(8) = a ^ 5#8;
  assign y = b;
  seq clk { UPDATE }
}
"#;
    for (update, count) in [
        ("a = x; b = next;", 1),
        ("a = b; b = next;", 0),
        ("a = a ^ x; b = next;", 0),
        ("a = x; if !flush { b = next; };", 0),
        ("a = x; b = if flush { 0#8 } else { next };", 0),
        ("a = x; b = next; assert(next != 0#8, \"tap\");", 0),
        // Stages that hold under one shared enable stall together, so they fuse.
        ("if flush { a = x; b = next; };", 1),
        ("if flush { a = x; }; if flush { b = next; };", 1),
        // Different enables, or an enable that reads the pipeline itself, do not.
        ("if flush { a = x; }; if !flush { b = next; };", 0),
        ("if (b{0} == \"1\") { a = x; b = next; };", 0),
        ("if flush { a = x; b = next; } else { a = x; };", 0),
    ] {
        let design = compile_neo(&template.replace("UPDATE", update));
        let (_, report) = emit_sim_with_report(&design, &SimOptions::default()).unwrap();
        assert_eq!(report.fused_islands, count, "{update}");
    }
}

#[test]
fn packed_delays_preserve_taps_and_per_stage_controls() {
    let template = r#"
@top module Top(clk: Clock(reset: sync)) {
  input x(Dynamic(clk)): Bits(8);
  input flush(Dynamic(clk));
  output y(Dynamic(clk)): Bits(8);
} {
  reg data(Dynamic(clk)): Array(Bits(8), 3) = 0;
  assign y = data[2];
  seq clk {
    data[0] = x;
    data[1] = data[0];
    data[2] = data[1];
  }
}
"#;
    let design = compile_neo(template);
    let (_, report) = emit_sim_with_report(&design, &SimOptions::default()).unwrap();
    assert_eq!(report.max_fused_depth, 3);
    for options in [
        SimOptions {
            enable_trace: true,
            ..Default::default()
        },
        SimOptions {
            fuse_pipelines: false,
            ..Default::default()
        },
    ] {
        let (_, report) = emit_sim_with_report(&design, &options).unwrap();
        assert_eq!(report.stateful_regs, 1);
        assert_eq!(report.fused_islands, 0);
    }
    for src in [
        template.replace("y = data[2]", "y = data[2] ^ data[1]"),
        template.replace("= data[0];", "= if flush { 0#8 } else { data[0] };"),
        template.replace("data[2] = data[1]", "data[2] = data[0]"),
    ] {
        let (_, report) = emit_sim_with_report(&compile_neo(&src), &SimOptions::default()).unwrap();
        assert_eq!(report.fused_islands, 0);
    }
}

#[test]
fn assertion_tap_splits_a_dynamic_pipeline_and_forces_ordered_batches() {
    let design = compile_neo(
        r#"
@top module Top(clk: Clock) {
  input x(Dynamic(clk));
  output y(Dynamic(clk));
} {
  reg a(Dynamic(clk)): Bits(1);
  reg b(Dynamic(clk)): Bits(1);
  reg c(Dynamic(clk)): Bits(1);
  reg d(Dynamic(clk)): Bits(1);
  assign y = d;
  seq clk {
    a = x;
    b = a;
    c = b;
    d = c;
    assert(b, "tap");
  }
}
"#,
    );
    let (_, report) = emit_sim_with_report(&design, &SimOptions::default()).unwrap();
    assert_eq!(report.fused_islands, 2);
    assert_eq!(report.max_fused_depth, 2);
    assert_eq!(
        report.batch_strategies[0].1,
        BatchStrategy::ClosedLoopSuperStep { k_min: 2 }
    );
}

#[test]
fn independent_assertion_keeps_annotated_pipeline_fused_and_checks_each_lane() {
    let design = compile_neo(
        r#"
@top module Top(t: Timing) {
  input x(t);
  output y(t + 2);
} {
  reg a(t + 1): Bits(1);
  reg b(t + 2): Bits(1);
  assign y = b;
  seq t.clock {
    a = x;
    b = a;
    assert(x, "check every input");
  }
}
"#,
    );
    let (_, report) = emit_sim_with_report(&design, &SimOptions::default()).unwrap();
    assert_eq!(report.fused_islands, 1);
    assert_eq!(report.stateful_regs, 0);
    assert_eq!(
        report.batch_strategies[0].1,
        BatchStrategy::ClosedLoopSuperStep { k_min: 2 }
    );
}

#[test]
fn native_sim_rejects_clock_mode_clock_gate_designs() {
    let source = r#"
@top module Top(clk: Clock(reset: sync)) {
  input x(Dynamic(clk)): Bits(8);
  output out(Dynamic(clk)): Bits(8);
} {
  let c2 = clk.divide(2);
  reg q(Dynamic(c2)): Bits(8) = 0#8;
  seq c2 { q = x; }
  assign out = q;
}
"#;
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
    assert!(!checked.has_errors(), "{:?}", checked.diagnostics);
    let res = neo_elab::elaborate_with_options(
        &prog,
        &checked,
        None,
        neo_elab::ElabOptions {
            clock_mode: neo_elab::ClockMode::Clock,
        },
    );
    let design = res.design.expect("ClockMode::Clock design");
    let err = flatten_design(&design).unwrap_err();
    assert!(
        err.to_string().contains("--clock-mode enable"),
        "expected enable mode error guidance, got: {err}"
    );
}
