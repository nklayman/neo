use neo_ir::*;

use crate::ffi::verify_parse_dyno;
use crate::{DynoError, DynoOptions, emit_dyno};

fn sig(id: u32, name: &str, kind: SignalKind, hw_type: HwType) -> IrSignal {
    let width = hw_type.width();
    IrSignal {
        id: SignalId(id),
        name: name.to_string(),
        kind,
        width,
        hw_type,
    }
}

fn port(id: u32, name: &str, dir: PortDir) -> IrPort {
    IrPort {
        signal: SignalId(id),
        name: name.to_string(),
        dir,
    }
}

/// Parses the emitted Dyno-IR text using Dyno's actual C++ `HWParser`, rebuilds module caches,
/// and verifies it with `dyno::CheckPass`.
fn assert_valid_dyno_ir(dyno: &str) {
    if let Err(err) = verify_parse_dyno(dyno) {
        panic!("Dyno HWParser/CheckPass verification failed: {err}\n--- emitted Dyno-IR ---\n{dyno}");
    }
}

#[test]
fn dyno_empty_design_returns_error() {
    let empty = IrDesign::new();
    assert_eq!(
        emit_dyno(&empty, &DynoOptions::default()),
        Err(DynoError::NoModules)
    );
}

#[test]
fn dyno_all_ops_shifts_width_matching_comb_and_seq() {
    let m = IrModule {
        id: ModuleId(0),
        name: "AluTop".into(),
        source_name: "AluTop".into(),
        is_top: true,
        ports: vec![
            port(0, "clk", PortDir::Input),
            port(1, "a", PortDir::Input),
            port(2, "b", PortDir::Input),
            port(3, "sh_narrow", PortDir::Input),
            port(4, "sh_wide", PortDir::Input),
            port(5, "en", PortDir::Input),
            port(6, "add_o", PortDir::Output),
            port(7, "sub_o", PortDir::Output),
            port(8, "mul_o", PortDir::Output),
            port(9, "div_o", PortDir::Output),
            port(10, "rem_o", PortDir::Output),
            port(11, "shl_narrow_o", PortDir::Output),
            port(12, "ashr_wide_o", PortDir::Output),
            port(13, "slt_o", PortDir::Output),
            port(14, "sext_o", PortDir::Output),
            port(15, "redxor_o", PortDir::Output),
            port(16, "not_o", PortDir::Output),
            port(17, "lognot_o", PortDir::Output),
            port(18, "redand_o", PortDir::Output),
            port(19, "redor_o", PortDir::Output),
            port(20, "comb_o", PortDir::Output),
            port(21, "reg_o", PortDir::Output),
            port(22, "zero_o", PortDir::Output),
        ],
        interfaces: vec![],
        signals: vec![
            sig(0, "clk", SignalKind::PortInput, HwType::Clock),
            sig(1, "a", SignalKind::PortInput, HwType::Int { width: 8 }),
            sig(2, "b", SignalKind::PortInput, HwType::Int { width: 8 }),
            sig(3, "sh_narrow", SignalKind::PortInput, HwType::Bits { width: 3 }),
            sig(4, "sh_wide", SignalKind::PortInput, HwType::Bits { width: 12 }),
            sig(5, "en", SignalKind::PortInput, HwType::Bits { width: 1 }),
            sig(6, "add_o", SignalKind::PortOutput, HwType::Int { width: 8 }),
            sig(7, "sub_o", SignalKind::PortOutput, HwType::Int { width: 8 }),
            sig(8, "mul_o", SignalKind::PortOutput, HwType::Int { width: 8 }),
            sig(9, "div_o", SignalKind::PortOutput, HwType::Int { width: 8 }),
            sig(10, "rem_o", SignalKind::PortOutput, HwType::Int { width: 8 }),
            sig(11, "shl_narrow_o", SignalKind::PortOutput, HwType::Bits { width: 8 }),
            sig(12, "ashr_wide_o", SignalKind::PortOutput, HwType::Int { width: 8 }),
            sig(13, "slt_o", SignalKind::PortOutput, HwType::Bits { width: 1 }),
            sig(14, "sext_o", SignalKind::PortOutput, HwType::Int { width: 16 }),
            sig(15, "redxor_o", SignalKind::PortOutput, HwType::Bits { width: 1 }),
            sig(16, "not_o", SignalKind::PortOutput, HwType::Bits { width: 8 }),
            sig(17, "lognot_o", SignalKind::PortOutput, HwType::Bits { width: 1 }),
            sig(18, "redand_o", SignalKind::PortOutput, HwType::Bits { width: 1 }),
            sig(19, "redor_o", SignalKind::PortOutput, HwType::Bits { width: 1 }),
            sig(20, "comb_o", SignalKind::PortOutput, HwType::Int { width: 8 }),
            sig(21, "reg_o", SignalKind::PortOutput, HwType::Int { width: 8 }),
            sig(22, "zero_o", SignalKind::PortOutput, HwType::Bits { width: 0 }),
            sig(23, "r", SignalKind::Reg, HwType::Int { width: 8 }),
        ],
        instances: vec![],
        assigns: vec![
            IrAssign {
                lhs: LValue::Whole { signal: SignalId(6) },
                rhs: Expr::Binary {
                    op: BinaryOp::Add,
                    lhs: Box::new(Expr::Signal { id: SignalId(1), width: 8 }),
                    rhs: Box::new(Expr::Signal { id: SignalId(2), width: 8 }),
                    width: 8,
                },
            },
            IrAssign {
                lhs: LValue::Whole { signal: SignalId(7) },
                rhs: Expr::Binary {
                    op: BinaryOp::Sub,
                    lhs: Box::new(Expr::Signal { id: SignalId(1), width: 8 }),
                    rhs: Box::new(Expr::Signal { id: SignalId(2), width: 8 }),
                    width: 8,
                },
            },
            IrAssign {
                lhs: LValue::Whole { signal: SignalId(8) },
                rhs: Expr::Binary {
                    op: BinaryOp::Mul,
                    lhs: Box::new(Expr::Signal { id: SignalId(1), width: 8 }),
                    rhs: Box::new(Expr::Signal { id: SignalId(2), width: 8 }),
                    width: 8,
                },
            },
            IrAssign {
                lhs: LValue::Whole { signal: SignalId(9) },
                rhs: Expr::Binary {
                    op: BinaryOp::Div,
                    lhs: Box::new(Expr::Signal { id: SignalId(1), width: 8 }),
                    rhs: Box::new(Expr::Signal { id: SignalId(2), width: 8 }),
                    width: 8,
                },
            },
            IrAssign {
                lhs: LValue::Whole { signal: SignalId(10) },
                rhs: Expr::Binary {
                    op: BinaryOp::Rem,
                    lhs: Box::new(Expr::Signal { id: SignalId(1), width: 8 }),
                    rhs: Box::new(Expr::Signal { id: SignalId(2), width: 8 }),
                    width: 8,
                },
            },
            // Narrow shift amount (3 bits -> ZEXT to 8 bits for SLL).
            IrAssign {
                lhs: LValue::Whole { signal: SignalId(11) },
                rhs: Expr::Binary {
                    op: BinaryOp::Shl,
                    lhs: Box::new(Expr::Signal { id: SignalId(1), width: 8 }),
                    rhs: Box::new(Expr::Signal { id: SignalId(3), width: 3 }),
                    width: 8,
                },
            },
            // Wide shift amount (12 bits -> OOB guard + TRUNC to 8 bits + SRA + sign-repeat MUX).
            IrAssign {
                lhs: LValue::Whole { signal: SignalId(12) },
                rhs: Expr::Binary {
                    op: BinaryOp::AShr,
                    lhs: Box::new(Expr::Signal { id: SignalId(1), width: 8 }),
                    rhs: Box::new(Expr::Signal { id: SignalId(4), width: 12 }),
                    width: 8,
                },
            },
            IrAssign {
                lhs: LValue::Whole { signal: SignalId(13) },
                rhs: Expr::Binary {
                    op: BinaryOp::SLt,
                    lhs: Box::new(Expr::Signal { id: SignalId(1), width: 8 }),
                    rhs: Box::new(Expr::Signal { id: SignalId(2), width: 8 }),
                    width: 1,
                },
            },
            IrAssign {
                lhs: LValue::Whole { signal: SignalId(14) },
                rhs: Expr::SignExtend {
                    operand: Box::new(Expr::Signal { id: SignalId(1), width: 8 }),
                    width: 16,
                },
            },
            IrAssign {
                lhs: LValue::Whole { signal: SignalId(15) },
                rhs: Expr::Unary {
                    op: UnaryOp::RedXor,
                    operand: Box::new(Expr::Signal { id: SignalId(1), width: 8 }),
                    width: 1,
                },
            },
            IrAssign {
                lhs: LValue::Whole { signal: SignalId(16) },
                rhs: Expr::Unary {
                    op: UnaryOp::BitNot,
                    operand: Box::new(Expr::Signal { id: SignalId(1), width: 8 }),
                    width: 8,
                },
            },
            IrAssign {
                lhs: LValue::Whole { signal: SignalId(17) },
                rhs: Expr::Unary {
                    op: UnaryOp::LogNot,
                    operand: Box::new(Expr::Signal { id: SignalId(1), width: 8 }),
                    width: 1,
                },
            },
            IrAssign {
                lhs: LValue::Whole { signal: SignalId(18) },
                rhs: Expr::Unary {
                    op: UnaryOp::RedAnd,
                    operand: Box::new(Expr::Signal { id: SignalId(1), width: 8 }),
                    width: 1,
                },
            },
            IrAssign {
                lhs: LValue::Whole { signal: SignalId(19) },
                rhs: Expr::Unary {
                    op: UnaryOp::RedOr,
                    operand: Box::new(Expr::Signal { id: SignalId(1), width: 8 }),
                    width: 1,
                },
            },
            IrAssign {
                lhs: LValue::Whole { signal: SignalId(21) },
                rhs: Expr::Signal {
                    id: SignalId(23),
                    width: 8,
                },
            },
            IrAssign {
                lhs: LValue::Whole { signal: SignalId(22) },
                rhs: Expr::Const(BitConst::zero(0)),
            },
        ],
        comb_blocks: vec![IrCombBlock {
            name: None,
            stmts: vec![Stmt::If {
                cond: Expr::Signal {
                    id: SignalId(5),
                    width: 1,
                },
                then_stmts: vec![Stmt::Assign {
                    lhs: LValue::Whole { signal: SignalId(20) },
                    rhs: Expr::Signal {
                        id: SignalId(1),
                        width: 8,
                    },
                }],
                else_stmts: vec![],
            }],
        }],
        implementation: Default::default(),
        properties: Vec::new(),
        seq_blocks: vec![IrSeqBlock {
            name: None,
            clock: SignalId(0),
            edge: ClockEdge::Posedge,
            reset: None,
            stmts: vec![Stmt::If {
                cond: Expr::Signal {
                    id: SignalId(5),
                    width: 1,
                },
                then_stmts: vec![Stmt::Assign {
                    lhs: LValue::Whole { signal: SignalId(23) },
                    rhs: Expr::Signal {
                        id: SignalId(1),
                        width: 8,
                    },
                }],
                else_stmts: vec![],
            }],
        }],
    };

    let mut design = IrDesign::new();
    design.top_modules = vec![ModuleId(0)];
    design.modules = vec![m];
    assert!(verify_design(&design).is_ok());

    let dyno = emit_dyno(&design, &DynoOptions::default()).expect("emit dyno");
    assert_valid_dyno_ir(&dyno);

    assert!(dyno.contains("MODULE_DEF %AluTop:module(\"AluTop\")"));
    assert!(dyno.contains("INPUT_REGISTER_DEF %r0:register(1, \"clk\")"));
    assert!(!dyno.contains("zero_o"), "zero-width port should be elided:\n{dyno}");
    assert!(
        dyno.contains("TRIGGER_DEF ") && dyno.contains(":trigger(pos), %r0"),
        "expected posedge trigger on %r0:\n{dyno}"
    );
    assert!(dyno.contains("ADD "));
    assert!(dyno.contains("SUB "));
    assert!(dyno.contains("MUL "));
    assert!(dyno.contains("UDIV "));
    assert!(dyno.contains("UMOD "));
    assert!(dyno.contains("ZEXT "));
    assert!(dyno.contains("SLL "));
    assert!(dyno.contains("ICMP_UGE "));
    assert!(dyno.contains("SRA "));
    assert!(dyno.contains("REPEAT "));
    assert!(dyno.contains("ICMP_SLT "));
    assert!(dyno.contains("SEXT "));
    assert!(dyno.contains("NOT "));
    assert!(dyno.contains("ICMP_EQ "));
    assert!(dyno.contains("ICMP_NE "));
    assert!(dyno.contains("XOR "));
    assert!(!dyno.contains("RED_XOR"), "RedXor should be lowered to XOR tree:\n{dyno}");
    assert!(dyno.contains("SEQ_PROCESS_DEF "));
    assert!(dyno.contains("STORE_DEFER "));
    // Conditionally written comb_o must get a latch-preventing zero store.
    assert!(dyno.contains("STORE #8'd0, "));
}

#[test]
fn dyno_sync_and_async_resets_and_negedge_and_partial_slice_stores() {
    let m = IrModule {
        id: ModuleId(0),
        name: "ResetTop".into(),
        source_name: "ResetTop".into(),
        is_top: true,
        ports: vec![
            port(0, "clk", PortDir::Input),
            port(1, "rst_sync", PortDir::Input),
            port(2, "rst_async", PortDir::Input),
            port(3, "d", PortDir::Input),
            port(4, "q_sync", PortDir::Output),
            port(5, "q_async", PortDir::Output),
        ],
        interfaces: vec![],
        signals: vec![
            sig(0, "clk", SignalKind::PortInput, HwType::Clock),
            sig(1, "rst_sync", SignalKind::PortInput, HwType::Bits { width: 1 }),
            sig(2, "rst_async", SignalKind::PortInput, HwType::Bits { width: 1 }),
            sig(3, "d", SignalKind::PortInput, HwType::Bits { width: 8 }),
            sig(4, "q_sync", SignalKind::PortOutput, HwType::Bits { width: 8 }),
            sig(5, "q_async", SignalKind::PortOutput, HwType::Bits { width: 8 }),
            sig(6, "r_sync", SignalKind::Reg, HwType::Bits { width: 8 }),
            sig(7, "r_async", SignalKind::Reg, HwType::Bits { width: 8 }),
        ],
        instances: vec![],
        assigns: vec![
            IrAssign {
                lhs: LValue::Whole { signal: SignalId(4) },
                rhs: Expr::Signal { id: SignalId(6), width: 8 },
            },
            IrAssign {
                lhs: LValue::Whole { signal: SignalId(5) },
                rhs: Expr::Signal { id: SignalId(7), width: 8 },
            },
        ],
        comb_blocks: vec![],
        implementation: Default::default(),
        properties: Vec::new(),
        seq_blocks: vec![
            // Sync reset on negedge clk with partial slice reset at offset 4.
            IrSeqBlock {
                name: None,
                clock: SignalId(0),
                edge: ClockEdge::Negedge,
                reset: Some(IrReset {
                    signal: SignalId(1),
                    kind: IrResetKind::Sync,
                    stmts: vec![Stmt::Assign {
                        lhs: LValue::Slice {
                            signal: SignalId(6),
                            lo: 4,
                            width: 4,
                        },
                        rhs: Expr::Const(BitConst::from_u64(0xA, 4)),
                    }],
                }),
                stmts: vec![Stmt::Assign {
                    lhs: LValue::Whole { signal: SignalId(6) },
                    rhs: Expr::Signal { id: SignalId(3), width: 8 },
                }],
            },
            // Async reset on posedge clk.
            IrSeqBlock {
                name: None,
                clock: SignalId(0),
                edge: ClockEdge::Posedge,
                reset: Some(IrReset {
                    signal: SignalId(2),
                    kind: IrResetKind::Async,
                    stmts: vec![Stmt::Assign {
                        lhs: LValue::Whole { signal: SignalId(7) },
                        rhs: Expr::Const(BitConst::from_u64(0x55, 8)),
                    }],
                }),
                stmts: vec![Stmt::Assign {
                    lhs: LValue::Whole { signal: SignalId(7) },
                    rhs: Expr::Signal { id: SignalId(3), width: 8 },
                }],
            },
        ],
    };

    let mut design = IrDesign::new();
    design.top_modules = vec![ModuleId(0)];
    design.modules = vec![m];
    assert!(verify_design(&design).is_ok());

    let dyno = emit_dyno(&design, &DynoOptions::default()).expect("emit dyno");
    assert_valid_dyno_ir(&dyno);

    // Sync negedge trigger has only clk; async posedge trigger has clk and rst_async.
    assert!(
        dyno.contains(":trigger(neg), %r0"),
        "expected negedge trigger on %r0:\n{dyno}"
    );
    assert!(
        dyno.contains(":trigger(pos, pos), %r0, %r2"),
        "expected async posedge trigger on %r0, %r2:\n{dyno}"
    );
    assert!(dyno.contains("STORE_DEFER #4'd10, %r6, #32'd4"));
    assert!(dyno.contains("STORE_DEFER #8'd85, %r7"));
}

#[test]
fn dyno_topological_instances_switch_select_wide_const_and_loc() {
    // Parent appears BEFORE Child in `design.modules` to test topological reordering!
    let parent = IrModule {
        id: ModuleId(0),
        name: "Parent".into(),
        source_name: "Parent".into(),
        is_top: true,
        ports: vec![
            port(0, "sel", PortDir::Input),
            port(1, "x", PortDir::Input),
            port(2, "out", PortDir::Output),
            port(3, "wide_out", PortDir::Output),
        ],
        interfaces: vec![],
        signals: vec![
            sig(0, "sel", SignalKind::PortInput, HwType::Bits { width: 2 }),
            sig(1, "x", SignalKind::PortInput, HwType::Bits { width: 8 }),
            sig(2, "out", SignalKind::PortOutput, HwType::Bits { width: 8 }),
            sig(3, "wide_out", SignalKind::PortOutput, HwType::Bits { width: 80 }),
            sig(4, "child_out", SignalKind::Wire, HwType::Bits { width: 8 }),
        ],
        instances: vec![IrInstance {
            name: "u0".into(),
            module: ModuleId(1),
            // Intentionally leave child's unused `aux_o` unconnected to test dummy reg binding.
            connections: vec![
                ("in_a".into(), SignalId(1)),
                ("out_y".into(), SignalId(4)),
            ],
        }],
        assigns: vec![
            IrAssign {
                lhs: LValue::Whole { signal: SignalId(3) },
                rhs: Expr::Const(BitConst::from_u128(0x1234_5678_9abc_def0_1122, 80)),
            },
        ],
        comb_blocks: vec![IrCombBlock {
            name: None,
            stmts: vec![Stmt::Case {
                scrutinee: Expr::Signal {
                    id: SignalId(0),
                    width: 2,
                },
                unique: true,
                items: vec![
                    CaseItem {
                        patterns: vec![BitConst::from_u64(0, 2), BitConst::from_u64(1, 2)],
                        stmts: vec![Stmt::Assign {
                            lhs: LValue::Whole { signal: SignalId(2) },
                            rhs: Expr::Signal {
                                id: SignalId(4),
                                width: 8,
                            },
                        }],
                    },
                    CaseItem {
                        patterns: vec![BitConst::from_u64(2, 2)],
                        stmts: vec![Stmt::Assign {
                            lhs: LValue::Whole { signal: SignalId(2) },
                            rhs: Expr::Select {
                                index: Box::new(Expr::Signal {
                                    id: SignalId(0),
                                    width: 2,
                                }),
                                elements: vec![
                                    Expr::Const(BitConst::from_u64(11, 8)),
                                    Expr::Const(BitConst::from_u64(22, 8)),
                                    Expr::Const(BitConst::from_u64(33, 8)),
                                ],
                                default_zero: true,
                                width: 8,
                            },
                        }],
                    },
                ],
                default: vec![],
            }],
        }],
        implementation: Default::default(),
        properties: Vec::new(),
        seq_blocks: vec![],
    };

    let child = IrModule {
        id: ModuleId(1),
        name: "Child".into(),
        source_name: "Child".into(),
        is_top: false,
        ports: vec![
            port(0, "in_a", PortDir::Input),
            port(1, "out_y", PortDir::Output),
            port(2, "aux_o", PortDir::Output),
        ],
        interfaces: vec![],
        signals: vec![
            sig(0, "in_a", SignalKind::PortInput, HwType::Bits { width: 8 }),
            sig(1, "out_y", SignalKind::PortOutput, HwType::Bits { width: 8 }),
            sig(2, "aux_o", SignalKind::PortOutput, HwType::Bits { width: 4 }),
        ],
        instances: vec![],
        assigns: vec![
            IrAssign {
                lhs: LValue::Whole { signal: SignalId(1) },
                rhs: Expr::Concat {
                    parts: vec![
                        Expr::Slice {
                            operand: Box::new(Expr::Signal { id: SignalId(0), width: 8 }),
                            hi: 3,
                            lo: 0,
                        },
                        Expr::Slice {
                            operand: Box::new(Expr::Signal { id: SignalId(0), width: 8 }),
                            hi: 7,
                            lo: 4,
                        },
                    ],
                    width: 8,
                },
            },
            IrAssign {
                lhs: LValue::Whole { signal: SignalId(2) },
                rhs: Expr::Slice {
                    operand: Box::new(Expr::Signal { id: SignalId(0), width: 8 }),
                    hi: 3,
                    lo: 0,
                },
            },
        ],
        comb_blocks: vec![],
        implementation: Default::default(),
        properties: Vec::new(),
        seq_blocks: vec![],
    };

    let mut design = IrDesign::new();
    design.top_modules = vec![ModuleId(0)];
    design.modules = vec![parent, child];
    design.module_locs.insert(
        ModuleId(0),
        IrLoc {
            file: "top.neo".into(),
            line: 10,
            col: 1,
        },
    );
    assert!(verify_design(&design).is_ok());

    let dyno = emit_dyno(&design, &DynoOptions::default()).expect("emit dyno");
    assert_valid_dyno_ir(&dyno);

    let child_pos = dyno.find("MODULE_DEF %Child:module(\"Child\")").unwrap();
    let parent_pos = dyno.find("MODULE_DEF %Parent:module(\"Parent\")").unwrap();
    assert!(
        child_pos < parent_pos,
        "Child must be emitted before Parent:\n{dyno}"
    );
    assert!(
        dyno.contains("INSTANCE ") && dyno.contains(":string(\"u0\"), %Child, "),
        "expected INSTANCE of Child named u0:\n{dyno}"
    );
    assert!(dyno.contains("SWITCH "));
    assert!(dyno.contains("CASE "));
    assert!(dyno.contains("#2'd0, #2'd1"));
    assert!(dyno.contains("CASE_DEFAULT "));
    assert!(dyno.contains("CONCAT "));
    // Sliced reads of signals lower directly to sliced LOADs.
    assert!(dyno.contains("LOAD %w0:wire(4), %r0"));
    assert!(dyno.contains("LOAD %w1:wire(4), %r0, #32'd4"));
    assert!(
        dyno.contains("#80'h1234_56789abc_def01122"),
        "expected wide 80-bit hex constant:\n{dyno}"
    );
    assert!(
        dyno.contains("[\"top.neo:10:1-1\"]"),
        "expected module source location:\n{dyno}"
    );
}

#[test]
fn dyno_full_case_omits_default_and_non_signal_slice_uses_splice_trunc() {
    let m = IrModule {
        id: ModuleId(0),
        name: "FullCase".into(),
        source_name: "FullCase".into(),
        is_top: true,
        ports: vec![
            port(0, "sel", PortDir::Input),
            port(1, "a", PortDir::Input),
            port(2, "b", PortDir::Input),
            port(3, "out", PortDir::Output),
        ],
        interfaces: vec![],
        signals: vec![
            sig(0, "sel", SignalKind::PortInput, HwType::Bits { width: 1 }),
            sig(1, "a", SignalKind::PortInput, HwType::Bits { width: 8 }),
            sig(2, "b", SignalKind::PortInput, HwType::Bits { width: 8 }),
            sig(3, "out", SignalKind::PortOutput, HwType::Bits { width: 4 }),
        ],
        instances: vec![],
        assigns: vec![],
        comb_blocks: vec![IrCombBlock {
            name: None,
            stmts: vec![Stmt::Case {
                scrutinee: Expr::Signal {
                    id: SignalId(0),
                    width: 1,
                },
                unique: true,
                items: vec![
                    CaseItem {
                        patterns: vec![BitConst::from_u64(0, 1)],
                        stmts: vec![Stmt::Assign {
                            lhs: LValue::Whole { signal: SignalId(3) },
                            rhs: Expr::Slice {
                                operand: Box::new(Expr::Binary {
                                    op: BinaryOp::Add,
                                    lhs: Box::new(Expr::Signal { id: SignalId(1), width: 8 }),
                                    rhs: Box::new(Expr::Signal { id: SignalId(2), width: 8 }),
                                    width: 8,
                                }),
                                hi: 3,
                                lo: 0,
                            },
                        }],
                    },
                    CaseItem {
                        patterns: vec![BitConst::from_u64(1, 1)],
                        stmts: vec![Stmt::Assign {
                            lhs: LValue::Whole { signal: SignalId(3) },
                            rhs: Expr::Slice {
                                operand: Box::new(Expr::Binary {
                                    op: BinaryOp::Add,
                                    lhs: Box::new(Expr::Signal { id: SignalId(1), width: 8 }),
                                    rhs: Box::new(Expr::Signal { id: SignalId(2), width: 8 }),
                                    width: 8,
                                }),
                                hi: 7,
                                lo: 4,
                            },
                        }],
                    },
                ],
                default: vec![],
            }],
        }],
        implementation: Default::default(),
        properties: Vec::new(),
        seq_blocks: vec![],
    };

    let mut design = IrDesign::new();
    design.top_modules = vec![ModuleId(0)];
    design.modules = vec![m];
    assert!(verify_design(&design).is_ok());

    let dyno = emit_dyno(&design, &DynoOptions::default()).expect("emit dyno");
    assert_valid_dyno_ir(&dyno);
    assert!(
        !dyno.contains("CASE_DEFAULT"),
        "full 1-bit case with empty default should omit CASE_DEFAULT:\n{dyno}"
    );
    assert!(
        !dyno.contains("STORE #4'd0"),
        "full 1-bit case assigns out on all arms and needs no latch zero-init:\n{dyno}"
    );
    assert!(dyno.contains("TRUNC "));
    assert!(dyno.contains("SPLICE "));
}

#[test]
fn dyno_invalid_bitconst_returns_error() {
    let m = IrModule {
        id: ModuleId(0),
        name: "BadConst".into(),
        source_name: "BadConst".into(),
        is_top: true,
        ports: vec![port(0, "y", PortDir::Output)],
        interfaces: vec![],
        signals: vec![sig(0, "y", SignalKind::PortOutput, HwType::Bits { width: 4 })],
        instances: vec![],
        assigns: vec![IrAssign {
            lhs: LValue::Whole { signal: SignalId(0) },
            rhs: Expr::Const(BitConst {
                width: 4,
                bits: "01xz".into(),
            }),
        }],
        comb_blocks: vec![],
        implementation: Default::default(),
        properties: Vec::new(),
        seq_blocks: vec![],
    };

    let mut design = IrDesign::new();
    design.top_modules = vec![ModuleId(0)];
    design.modules = vec![m];
    let err = emit_dyno(&design, &DynoOptions::default()).unwrap_err();
    assert!(matches!(err, DynoError::InvalidIr(_)));
}

#[test]
fn dyno_invalid_slice_and_extend_return_error() {
    let wrap = |rhs: Expr, out_w: u32| {
        let m = IrModule {
            id: ModuleId(0),
            name: "InvalidExpr".into(),
            source_name: "InvalidExpr".into(),
            is_top: true,
            ports: vec![port(0, "a", PortDir::Input), port(1, "y", PortDir::Output)],
            interfaces: vec![],
            signals: vec![
                sig(0, "a", SignalKind::PortInput, HwType::Bits { width: 8 }),
                sig(1, "y", SignalKind::PortOutput, HwType::Bits { width: out_w }),
            ],
            instances: vec![],
            assigns: vec![IrAssign {
                lhs: LValue::Whole { signal: SignalId(1) },
                rhs,
            }],
            comb_blocks: vec![],
            implementation: Default::default(),
            properties: Vec::new(),
            seq_blocks: vec![],
        };
        let mut design = IrDesign::new();
        design.top_modules = vec![ModuleId(0)];
        design.modules = vec![m];
        emit_dyno(&design, &DynoOptions::default())
    };

    // (a) out-of-bounds Expr::Slice [5:0] on 4-bit BitConst
    assert!(matches!(
        wrap(
            Expr::Slice {
                operand: Box::new(Expr::Const(BitConst::from_u64(0xA, 4))),
                hi: 5,
                lo: 0,
            },
            6,
        ),
        Err(DynoError::InvalidIr(_))
    ));

    // (b) out-of-bounds Expr::Slice [5:0] on 4-bit Expr::Binary (previously aborted in C++ buildTrunc)
    assert!(matches!(
        wrap(
            Expr::Slice {
                operand: Box::new(Expr::Binary {
                    op: BinaryOp::Add,
                    lhs: Box::new(Expr::Const(BitConst::from_u64(1, 4))),
                    rhs: Box::new(Expr::Slice {
                        operand: Box::new(Expr::Signal {
                            id: SignalId(0),
                            width: 8,
                        }),
                        hi: 3,
                        lo: 0,
                    }),
                    width: 4,
                }),
                hi: 5,
                lo: 0,
            },
            6,
        ),
        Err(DynoError::InvalidIr(_))
    ));

    // (c1) invalid outer slice [5:0] on 4-bit inner slice [3:0] of an 8-bit signal (must fail before peeling!)
    assert!(matches!(
        wrap(
            Expr::Slice {
                operand: Box::new(Expr::Slice {
                    operand: Box::new(Expr::Signal {
                        id: SignalId(0),
                        width: 8,
                    }),
                    hi: 3,
                    lo: 0,
                }),
                hi: 5,
                lo: 0,
            },
            6,
        ),
        Err(DynoError::InvalidIr(_))
    ));

    // (c2) overflowing nested Expr::Slice offsets
    assert!(matches!(
        wrap(
            Expr::Slice {
                operand: Box::new(Expr::Slice {
                    operand: Box::new(Expr::Signal {
                        id: SignalId(0),
                        width: 8,
                    }),
                    hi: u32::MAX,
                    lo: u32::MAX - 1,
                }),
                hi: 2,
                lo: 2,
            },
            1,
        ),
        Err(DynoError::InvalidIr(_))
    ));

    // (d) shrinking ZeroExtend and SignExtend on both BitConst and Signal
    for rhs in [
        Expr::ZeroExtend {
            operand: Box::new(Expr::Const(BitConst::from_u64(0xFF, 8))),
            width: 4,
        },
        Expr::ZeroExtend {
            operand: Box::new(Expr::Signal {
                id: SignalId(0),
                width: 8,
            }),
            width: 4,
        },
        Expr::SignExtend {
            operand: Box::new(Expr::Const(BitConst::from_u64(0xFF, 8))),
            width: 4,
        },
        Expr::SignExtend {
            operand: Box::new(Expr::Signal {
                id: SignalId(0),
                width: 8,
            }),
            width: 4,
        },
    ] {
        assert!(matches!(wrap(rhs, 4), Err(DynoError::InvalidIr(_))));
    }
}

#[test]
fn dyno_const_mux_and_select_short_circuit_dead_loads() {
    let m = IrModule {
        id: ModuleId(0),
        name: "ConstShortCircuit".into(),
        source_name: "ConstShortCircuit".into(),
        is_top: true,
        ports: vec![
            port(0, "a", PortDir::Input),
            port(1, "b", PortDir::Input),
            port(3, "mux_t", PortDir::Output),
            port(4, "mux_f", PortDir::Output),
            port(5, "sel_in", PortDir::Output),
            port(6, "sel_oob_zero", PortDir::Output),
            port(7, "sel_oob_last", PortDir::Output),
        ],
        interfaces: vec![],
        signals: vec![
            sig(0, "a", SignalKind::PortInput, HwType::Bits { width: 8 }),
            sig(1, "b", SignalKind::PortInput, HwType::Bits { width: 8 }),
            sig(3, "mux_t", SignalKind::PortOutput, HwType::Bits { width: 8 }),
            sig(4, "mux_f", SignalKind::PortOutput, HwType::Bits { width: 8 }),
            sig(5, "sel_in", SignalKind::PortOutput, HwType::Bits { width: 8 }),
            sig(6, "sel_oob_zero", SignalKind::PortOutput, HwType::Bits { width: 8 }),
            sig(7, "sel_oob_last", SignalKind::PortOutput, HwType::Bits { width: 8 }),
        ],
        instances: vec![],
        assigns: vec![
            // (a) Mux with const 1 -> loads only `a`, never `b`
            IrAssign {
                lhs: LValue::Whole { signal: SignalId(3) },
                rhs: Expr::Mux {
                    cond: Box::new(Expr::Const(BitConst::from_u64(1, 1))),
                    then_val: Box::new(Expr::Signal {
                        id: SignalId(0),
                        width: 8,
                    }),
                    else_val: Box::new(Expr::Signal {
                        id: SignalId(1),
                        width: 8,
                    }),
                    width: 8,
                },
            },
            // (a) Mux with const 0 -> loads only `a`, never `b`
            IrAssign {
                lhs: LValue::Whole { signal: SignalId(4) },
                rhs: Expr::Mux {
                    cond: Box::new(Expr::Const(BitConst::from_u64(0, 1))),
                    then_val: Box::new(Expr::Signal {
                        id: SignalId(1),
                        width: 8,
                    }),
                    else_val: Box::new(Expr::Signal {
                        id: SignalId(0),
                        width: 8,
                    }),
                    width: 8,
                },
            },
            // (b) Select with in-range const index 1 -> loads only `a`, never `b`
            IrAssign {
                lhs: LValue::Whole { signal: SignalId(5) },
                rhs: Expr::Select {
                    index: Box::new(Expr::Const(BitConst::from_u64(1, 2))),
                    elements: vec![
                        Expr::Signal {
                            id: SignalId(1),
                            width: 8,
                        },
                        Expr::Signal {
                            id: SignalId(0),
                            width: 8,
                        },
                    ],
                    default_zero: true,
                    width: 8,
                },
            },
            // (b) Select with out-of-range const index 3 and default_zero: true -> const 0, no loads
            IrAssign {
                lhs: LValue::Whole { signal: SignalId(6) },
                rhs: Expr::Select {
                    index: Box::new(Expr::Const(BitConst::from_u64(3, 2))),
                    elements: vec![
                        Expr::Signal {
                            id: SignalId(1),
                            width: 8,
                        },
                        Expr::Signal {
                            id: SignalId(1),
                            width: 8,
                        },
                    ],
                    default_zero: true,
                    width: 8,
                },
            },
            // (b) Select with out-of-range const index 3 and default_zero: false -> last element (`a`)
            IrAssign {
                lhs: LValue::Whole { signal: SignalId(7) },
                rhs: Expr::Select {
                    index: Box::new(Expr::Const(BitConst::from_u64(3, 2))),
                    elements: vec![
                        Expr::Signal {
                            id: SignalId(1),
                            width: 8,
                        },
                        Expr::Signal {
                            id: SignalId(0),
                            width: 8,
                        },
                    ],
                    default_zero: false,
                    width: 8,
                },
            },
        ],
        comb_blocks: vec![],
        implementation: Default::default(),
        properties: Vec::new(),
        seq_blocks: vec![],
    };

    let mut design = IrDesign::new();
    design.top_modules = vec![ModuleId(0)];
    design.modules = vec![m];
    assert_eq!(verify_design(&design), Ok(()));

    let dyno = emit_dyno(&design, &DynoOptions::default()).expect("emit dyno");
    assert_valid_dyno_ir(&dyno);
    assert!(!dyno.contains("MUX "), "expected no MUX instructions:\n{dyno}");
    // %r0 is `a`, %r1 is `b`. Only `a` should ever be LOADed.
    assert!(dyno.contains("LOAD %w0:wire(8), %r0"), "{dyno}");
    for line in dyno.lines() {
        if line.contains("LOAD ") {
            assert!(
                line.contains("%r0") && !line.contains("%r1"),
                "unexpected dead LOAD in Dyno-IR:\n{dyno}"
            );
        }
    }
    assert!(dyno.contains("STORE #8'd0, %r5"), "{dyno}");

    // Empty Select with dynamic index `sel` short-circuits before lowering `sel`.
    let empty_sel_mod = IrModule {
        id: ModuleId(0),
        name: "EmptySelect".into(),
        source_name: "EmptySelect".into(),
        is_top: true,
        ports: vec![
            port(0, "sel", PortDir::Input),
            port(1, "y", PortDir::Output),
        ],
        interfaces: vec![],
        signals: vec![
            sig(0, "sel", SignalKind::PortInput, HwType::Bits { width: 2 }),
            sig(1, "y", SignalKind::PortOutput, HwType::Bits { width: 8 }),
        ],
        instances: vec![],
        assigns: vec![IrAssign {
            lhs: LValue::Whole { signal: SignalId(1) },
            rhs: Expr::Select {
                index: Box::new(Expr::Signal {
                    id: SignalId(0),
                    width: 2,
                }),
                elements: vec![],
                default_zero: false,
                width: 8,
            },
        }],
        comb_blocks: vec![],
        implementation: Default::default(),
        properties: Vec::new(),
        seq_blocks: vec![],
    };
    let mut empty_design = IrDesign::new();
    empty_design.top_modules = vec![ModuleId(0)];
    empty_design.modules = vec![empty_sel_mod];
    let empty_dyno = emit_dyno(&empty_design, &DynoOptions::default()).expect("emit empty select");
    assert_valid_dyno_ir(&empty_dyno);
    assert!(!empty_dyno.contains("LOAD "), "{empty_dyno}");
    assert!(empty_dyno.contains("STORE #8'd0, %r1"), "{empty_dyno}");
}

#[test]
fn dyno_1bit_case_lowers_to_if() {
    let m = IrModule {
        id: ModuleId(0),
        name: "Case1Bit".into(),
        source_name: "Case1Bit".into(),
        is_top: true,
        ports: vec![
            port(0, "sel", PortDir::Input),
            port(1, "a", PortDir::Input),
            port(2, "b", PortDir::Input),
            port(3, "y", PortDir::Output),
        ],
        interfaces: vec![],
        signals: vec![
            sig(0, "sel", SignalKind::PortInput, HwType::Bits { width: 1 }),
            sig(1, "a", SignalKind::PortInput, HwType::Bits { width: 8 }),
            sig(2, "b", SignalKind::PortInput, HwType::Bits { width: 8 }),
            sig(3, "y", SignalKind::PortOutput, HwType::Bits { width: 8 }),
        ],
        instances: vec![],
        assigns: vec![],
        comb_blocks: vec![IrCombBlock {
            name: None,
            stmts: vec![Stmt::Case {
                scrutinee: Expr::Signal {
                    id: SignalId(0),
                    width: 1,
                },
                unique: true,
                items: vec![CaseItem {
                    patterns: vec![BitConst::from_u64(1, 1)],
                    stmts: vec![Stmt::Assign {
                        lhs: LValue::Whole { signal: SignalId(3) },
                        rhs: Expr::Signal {
                            id: SignalId(1),
                            width: 8,
                        },
                    }],
                }],
                default: vec![Stmt::Assign {
                    lhs: LValue::Whole { signal: SignalId(3) },
                    rhs: Expr::Signal {
                        id: SignalId(2),
                        width: 8,
                    },
                }],
            }],
        }],
        seq_blocks: vec![],
        implementation: Default::default(),
        properties: vec![],
    };
    let mut design = IrDesign::new();
    design.top_modules = vec![ModuleId(0)];
    design.modules = vec![m];
    assert_eq!(verify_design(&design), Ok(()));
    let dyno = emit_dyno(&design, &DynoOptions::default()).expect("emit dyno");
    assert_valid_dyno_ir(&dyno);
    assert!(dyno.contains("IF "), "{dyno}");
    assert!(!dyno.contains("SWITCH "), "{dyno}");
}

#[test]
fn dyno_per_instruction_source_locs_verify_cleanly() {
    let child = IrModule {
        id: ModuleId(1),
        name: "Leaf".into(),
        source_name: "Leaf".into(),
        is_top: false,
        ports: vec![port(0, "a", PortDir::Input), port(1, "y", PortDir::Output)],
        interfaces: vec![],
        signals: vec![
            sig(0, "a", SignalKind::PortInput, HwType::Bits { width: 8 }),
            sig(1, "y", SignalKind::PortOutput, HwType::Bits { width: 8 }),
        ],
        instances: vec![],
        assigns: vec![IrAssign {
            lhs: LValue::Whole {
                signal: SignalId(1),
            },
            rhs: Expr::Signal {
                id: SignalId(0),
                width: 8,
            },
        }],
        comb_blocks: vec![],
        seq_blocks: vec![],
        implementation: Default::default(),
        properties: vec![],
    };

    let top = IrModule {
        id: ModuleId(0),
        name: "Top".into(),
        source_name: "Top".into(),
        is_top: true,
        ports: vec![
            port(0, "clk", PortDir::Input),
            port(1, "en", PortDir::Input),
            port(2, "x", PortDir::Input),
            port(3, "out_a", PortDir::Output),
            port(4, "out_c", PortDir::Output),
            port(5, "out_r", PortDir::Output),
        ],
        interfaces: vec![],
        signals: vec![
            sig(0, "clk", SignalKind::PortInput, HwType::Clock),
            sig(1, "en", SignalKind::PortInput, HwType::Bits { width: 1 }),
            sig(2, "x", SignalKind::PortInput, HwType::Bits { width: 8 }),
            sig(3, "out_a", SignalKind::PortOutput, HwType::Bits { width: 8 }),
            sig(4, "out_c", SignalKind::PortOutput, HwType::Bits { width: 8 }),
            sig(5, "out_r", SignalKind::PortOutput, HwType::Bits { width: 8 }),
            sig(6, "leaf_y", SignalKind::Wire, HwType::Bits { width: 8 }),
            sig(7, "q", SignalKind::Reg, HwType::Bits { width: 8 }),
        ],
        instances: vec![IrInstance {
            name: "u_leaf".into(),
            module: ModuleId(1),
            connections: vec![("a".into(), SignalId(2)), ("y".into(), SignalId(6))],
        }],
        assigns: vec![
            IrAssign {
                lhs: LValue::Whole {
                    signal: SignalId(3),
                },
                rhs: Expr::Signal {
                    id: SignalId(6),
                    width: 8,
                },
            },
            IrAssign {
                lhs: LValue::Whole {
                    signal: SignalId(5),
                },
                rhs: Expr::Signal {
                    id: SignalId(7),
                    width: 8,
                },
            },
        ],
        comb_blocks: vec![IrCombBlock {
            name: None,
            stmts: vec![Stmt::If {
                cond: Expr::Signal {
                    id: SignalId(1),
                    width: 1,
                },
                then_stmts: vec![Stmt::Assign {
                    lhs: LValue::Whole {
                        signal: SignalId(4),
                    },
                    rhs: Expr::Signal {
                        id: SignalId(2),
                        width: 8,
                    },
                }],
                else_stmts: vec![Stmt::Assign {
                    lhs: LValue::Whole {
                        signal: SignalId(4),
                    },
                    rhs: Expr::Const(BitConst::from_u64(0, 8)),
                }],
            }],
        }],
        seq_blocks: vec![IrSeqBlock {
            name: None,
            clock: SignalId(0),
            edge: ClockEdge::Posedge,
            reset: None,
            stmts: vec![Stmt::Assign {
                lhs: LValue::Whole {
                    signal: SignalId(7),
                },
                rhs: Expr::Signal {
                    id: SignalId(2),
                    width: 8,
                },
            }],
        }],
        implementation: Default::default(),
        properties: vec![],
    };

    let mut design = IrDesign::new();
    design.top_modules = vec![ModuleId(0)];
    design.modules = vec![top, child];
    design.module_locs.insert(
        ModuleId(0),
        IrLoc {
            file: "top.neo".into(),
            line: 10,
            col: 1,
        },
    );
    let mut dbg = IrModuleDebug::default();
    dbg.signal_locs.insert(
        SignalId(7),
        IrLoc {
            file: "top.neo".into(),
            line: 12,
            col: 5,
        },
    );
    dbg.instance_locs.insert(
        "u_leaf".into(),
        IrLoc {
            file: "top.neo".into(),
            line: 14,
            col: 5,
        },
    );
    dbg.assign_locs.insert(
        SignalId(3),
        IrLoc {
            file: "top.neo".into(),
            line: 16,
            col: 5,
        },
    );
    dbg.comb_locs.insert(
        0,
        IrLoc {
            file: "top.neo".into(),
            line: 18,
            col: 5,
        },
    );
    dbg.seq_locs.insert(
        0,
        IrLoc {
            file: "top.neo".into(),
            line: 22,
            col: 5,
        },
    );
    design.module_debug.insert(ModuleId(0), dbg);
    assert_eq!(verify_design(&design), Ok(()));

    let dyno = emit_dyno(&design, &DynoOptions::default()).expect("emit dyno with locs");
    assert_valid_dyno_ir(&dyno);
    assert!(dyno.contains("[\"top.neo:10:1-1\"]"), "{dyno}");
    assert!(dyno.contains("[\"top.neo:12:5-5\"]"), "{dyno}");
    assert!(dyno.contains("[\"top.neo:14:5-5\"]"), "{dyno}");
    assert!(dyno.contains("[\"top.neo:16:5-5\"]"), "{dyno}");
    assert!(dyno.contains("[\"top.neo:18:5-5\"]"), "{dyno}");
    assert!(dyno.contains("[\"top.neo:22:5-5\"]"), "{dyno}");
}
