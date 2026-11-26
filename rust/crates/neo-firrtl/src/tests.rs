use neo_ir::*;

use crate::{FirrtlError, FirrtlOptions, emit_firrtl};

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

fn port(id: u32, name: &str, dir: PortDir, is_default_clock: bool) -> IrPort {
    IrPort {
        signal: SignalId(id),
        name: name.to_string(),
        dir,
        is_default_clock,
    }
}

#[test]
fn firrtl_primops_signed_shl_guard_comb_seq() {
    let m = IrModule {
        id: ModuleId(0),
        name: "AluTop".into(),
        source_name: "AluTop".into(),
        is_top: true,
        ports: vec![
            port(0, "__defaultClock", PortDir::Input, true),
            port(1, "a", PortDir::Input, false),
            port(2, "b", PortDir::Input, false),
            port(3, "en", PortDir::Input, false),
            port(4, "add_o", PortDir::Output, false),
            port(5, "sub_o", PortDir::Output, false),
            port(6, "mul_o", PortDir::Output, false),
            port(7, "shl_o", PortDir::Output, false),
            port(8, "ashr_o", PortDir::Output, false),
            port(9, "slt_o", PortDir::Output, false),
            port(10, "sext_o", PortDir::Output, false),
            port(11, "comb_o", PortDir::Output, false),
            port(12, "reg_o", PortDir::Output, false),
            port(13, "zero_o", PortDir::Output, false),
        ],
        interfaces: vec![],
        signals: vec![
            sig(0, "__defaultClock", SignalKind::PortInput, HwType::Clock),
            sig(1, "a", SignalKind::PortInput, HwType::Int { width: 8 }),
            sig(2, "b", SignalKind::PortInput, HwType::Int { width: 8 }),
            sig(3, "en", SignalKind::PortInput, HwType::Bits { width: 1 }),
            sig(4, "add_o", SignalKind::PortOutput, HwType::Int { width: 8 }),
            sig(5, "sub_o", SignalKind::PortOutput, HwType::Int { width: 8 }),
            sig(6, "mul_o", SignalKind::PortOutput, HwType::Int { width: 8 }),
            sig(7, "shl_o", SignalKind::PortOutput, HwType::Bits { width: 8 }),
            sig(8, "ashr_o", SignalKind::PortOutput, HwType::Int { width: 8 }),
            sig(9, "slt_o", SignalKind::PortOutput, HwType::Bits { width: 1 }),
            sig(10, "sext_o", SignalKind::PortOutput, HwType::Int { width: 16 }),
            sig(11, "comb_o", SignalKind::PortOutput, HwType::Int { width: 8 }),
            sig(12, "reg_o", SignalKind::PortOutput, HwType::Int { width: 8 }),
            sig(13, "zero_o", SignalKind::PortOutput, HwType::Bits { width: 0 }),
            sig(14, "r", SignalKind::Reg, HwType::Int { width: 8 }),
        ],
        instances: vec![],
        assigns: vec![
            IrAssign {
                lhs: LValue::Whole { signal: SignalId(4) },
                rhs: Expr::Binary {
                    op: BinaryOp::Add,
                    lhs: Box::new(Expr::Signal { id: SignalId(1), width: 8 }),
                    rhs: Box::new(Expr::Signal { id: SignalId(2), width: 8 }),
                    width: 8,
                },
            },
            IrAssign {
                lhs: LValue::Whole { signal: SignalId(5) },
                rhs: Expr::Binary {
                    op: BinaryOp::Sub,
                    lhs: Box::new(Expr::Signal { id: SignalId(1), width: 8 }),
                    rhs: Box::new(Expr::Signal { id: SignalId(2), width: 8 }),
                    width: 8,
                },
            },
            IrAssign {
                lhs: LValue::Whole { signal: SignalId(6) },
                rhs: Expr::Binary {
                    op: BinaryOp::Mul,
                    lhs: Box::new(Expr::Signal { id: SignalId(1), width: 8 }),
                    rhs: Box::new(Expr::Signal { id: SignalId(2), width: 8 }),
                    width: 8,
                },
            },
            // Dynamic 8-bit shift left: must be guarded to clog2(8) = 3 bits!
            IrAssign {
                lhs: LValue::Whole { signal: SignalId(7) },
                rhs: Expr::Binary {
                    op: BinaryOp::Shl,
                    lhs: Box::new(Expr::Signal { id: SignalId(1), width: 8 }),
                    rhs: Box::new(Expr::Signal { id: SignalId(2), width: 8 }),
                    width: 8,
                },
            },
            IrAssign {
                lhs: LValue::Whole { signal: SignalId(8) },
                rhs: Expr::Binary {
                    op: BinaryOp::AShr,
                    lhs: Box::new(Expr::Signal { id: SignalId(1), width: 8 }),
                    rhs: Box::new(Expr::Signal { id: SignalId(2), width: 8 }),
                    width: 8,
                },
            },
            IrAssign {
                lhs: LValue::Whole { signal: SignalId(9) },
                rhs: Expr::Binary {
                    op: BinaryOp::SLt,
                    lhs: Box::new(Expr::Signal { id: SignalId(1), width: 8 }),
                    rhs: Box::new(Expr::Signal { id: SignalId(2), width: 8 }),
                    width: 1,
                },
            },
            IrAssign {
                lhs: LValue::Whole { signal: SignalId(10) },
                rhs: Expr::SignExtend {
                    operand: Box::new(Expr::Signal { id: SignalId(1), width: 8 }),
                    width: 16,
                },
            },
            IrAssign {
                lhs: LValue::Whole { signal: SignalId(12) },
                rhs: Expr::Signal {
                    id: SignalId(14),
                    width: 8,
                },
            },
            IrAssign {
                lhs: LValue::Whole { signal: SignalId(13) },
                rhs: Expr::Const(BitConst::zero(0)),
            },
        ],
        comb_blocks: vec![IrCombBlock {
            name: None,
            stmts: vec![Stmt::If {
                cond: Expr::Signal {
                    id: SignalId(3),
                    width: 1,
                },
                then_stmts: vec![Stmt::Assign {
                    lhs: LValue::Whole { signal: SignalId(11) },
                    rhs: Expr::Signal {
                        id: SignalId(1),
                        width: 8,
                    },
                }],
                else_stmts: vec![Stmt::Assign {
                    lhs: LValue::Whole { signal: SignalId(11) },
                    rhs: Expr::Signal {
                        id: SignalId(2),
                        width: 8,
                    },
                }],
            }],
        }],
        seq_blocks: vec![IrSeqBlock {
            name: None,
            clock: SignalId(0),
            edge: ClockEdge::Posedge,
            stmts: vec![Stmt::If {
                cond: Expr::Signal {
                    id: SignalId(3),
                    width: 1,
                },
                then_stmts: vec![Stmt::Assign {
                    lhs: LValue::Whole { signal: SignalId(14) },
                    rhs: Expr::Signal {
                        id: SignalId(1),
                        width: 8,
                    },
                }],
                else_stmts: vec![],
            }],
        }],
    };

    let design = IrDesign {
        schema_version: IR_SCHEMA_VERSION,
        top_modules: vec![ModuleId(0)],
        modules: vec![m],
    };
    assert_eq!(verify_design(&design), Ok(()));

    let fir = emit_firrtl(&design, &FirrtlOptions::default()).expect("emit firrtl");
    assert!(fir.starts_with("FIRRTL version 3.3.0\ncircuit AluTop :"), "{fir}");
    assert!(fir.contains("input __defaultClock : Clock"), "{fir}");
    assert!(!fir.contains("zero_o"), "{fir}");
    assert!(fir.contains("connect add_o, tail(add(a, b), 1)"), "{fir}");
    assert!(fir.contains("connect sub_o, tail(sub(a, b), 1)"), "{fir}");
    assert!(fir.contains("connect mul_o, bits(mul(a, b), 7, 0)"), "{fir}");
    assert!(
        fir.contains("mux(geq(b, UInt(8)), UInt<8>(0), bits(dshl(a, bits(b, 2, 0)), 7, 0))"),
        "{fir}"
    );
    assert!(
        fir.contains("connect ashr_o, asUInt(dshr(asSInt(a), b))"),
        "{fir}"
    );
    assert!(
        fir.contains("connect slt_o, lt(asSInt(a), asSInt(b))"),
        "{fir}"
    );
    assert!(
        fir.contains("connect sext_o, asUInt(pad(asSInt(a), 16))"),
        "{fir}"
    );
    assert!(fir.contains("invalidate comb_o"), "{fir}");
    assert!(fir.contains("reg r : UInt<8>, __defaultClock"), "{fir}");
}

#[test]
fn firrtl_partial_lvalue_splitting_wire_port_and_reg() {
    let m = IrModule {
        id: ModuleId(0),
        name: "PartialSplit".into(),
        source_name: "PartialSplit".into(),
        is_top: true,
        ports: vec![
            port(0, "__defaultClock", PortDir::Input, true),
            port(1, "lo_in", PortDir::Input, false),
            port(2, "hi_in", PortDir::Input, false),
            port(3, "sel", PortDir::Input, false),
            port(4, "out_pkt", PortDir::Output, false),
            port(5, "reg_pkt", PortDir::Output, false),
        ],
        interfaces: vec![],
        signals: vec![
            sig(0, "__defaultClock", SignalKind::PortInput, HwType::Clock),
            sig(1, "lo_in", SignalKind::PortInput, HwType::Bits { width: 4 }),
            sig(2, "hi_in", SignalKind::PortInput, HwType::Bits { width: 4 }),
            sig(3, "sel", SignalKind::PortInput, HwType::Bits { width: 1 }),
            sig(4, "out_pkt", SignalKind::PortOutput, HwType::Bits { width: 8 }),
            sig(5, "reg_pkt", SignalKind::PortOutput, HwType::Bits { width: 8 }),
            sig(6, "r_pkt", SignalKind::Reg, HwType::Bits { width: 8 }),
        ],
        instances: vec![],
        assigns: vec![
            IrAssign {
                lhs: LValue::Slice {
                    signal: SignalId(4),
                    lo: 0,
                    width: 4,
                },
                rhs: Expr::Signal {
                    id: SignalId(1),
                    width: 4,
                },
            },
            IrAssign {
                lhs: LValue::Slice {
                    signal: SignalId(4),
                    lo: 4,
                    width: 4,
                },
                rhs: Expr::Signal {
                    id: SignalId(2),
                    width: 4,
                },
            },
            IrAssign {
                lhs: LValue::Whole { signal: SignalId(5) },
                rhs: Expr::Signal {
                    id: SignalId(6),
                    width: 8,
                },
            },
        ],
        comb_blocks: vec![],
        seq_blocks: vec![IrSeqBlock {
            name: None,
            clock: SignalId(0),
            edge: ClockEdge::Posedge,
            stmts: vec![Stmt::If {
                cond: Expr::Signal {
                    id: SignalId(3),
                    width: 1,
                },
                // Whole write in then-branch, partial slice write in else-branch!
                then_stmts: vec![Stmt::Assign {
                    lhs: LValue::Whole { signal: SignalId(6) },
                    rhs: Expr::Concat {
                        parts: vec![
                            Expr::Signal { id: SignalId(2), width: 4 },
                            Expr::Signal { id: SignalId(1), width: 4 },
                        ],
                        width: 8,
                    },
                }],
                else_stmts: vec![Stmt::Assign {
                    lhs: LValue::Slice {
                        signal: SignalId(6),
                        lo: 0,
                        width: 4,
                    },
                    rhs: Expr::Signal {
                        id: SignalId(1),
                        width: 4,
                    },
                }],
            }],
        }],
    };
    let design = IrDesign {
        schema_version: IR_SCHEMA_VERSION,
        top_modules: vec![ModuleId(0)],
        modules: vec![m],
    };
    assert_eq!(verify_design(&design), Ok(()));

    let fir = emit_firrtl(&design, &FirrtlOptions::default()).expect("emit firrtl");
    // Port output split into two 4-bit leaf wires and reassembled via cat(hi, lo).
    assert!(fir.contains("wire out_pkt__s0_3 : UInt<4>"), "{fir}");
    assert!(fir.contains("wire out_pkt__s4_7 : UInt<4>"), "{fir}");
    assert!(fir.contains("connect out_pkt__s0_3, lo_in"), "{fir}");
    assert!(fir.contains("connect out_pkt__s4_7, hi_in"), "{fir}");
    assert!(
        fir.contains("connect out_pkt, cat(out_pkt__s4_7, out_pkt__s0_3)"),
        "{fir}"
    );
    // Register split into two 4-bit leaf regs and reassembled onto wire r_pkt.
    assert!(fir.contains("wire r_pkt : UInt<8>"), "{fir}");
    assert!(fir.contains("reg r_pkt__s0_3 : UInt<4>, __defaultClock"), "{fir}");
    assert!(fir.contains("reg r_pkt__s4_7 : UInt<4>, __defaultClock"), "{fir}");
    assert!(
        fir.contains("connect r_pkt, cat(r_pkt__s4_7, r_pkt__s0_3)"),
        "{fir}"
    );
}

#[test]
fn firrtl_four_state_rejection_and_allow_flag() {
    let m = IrModule {
        id: ModuleId(0),
        name: "FourState".into(),
        source_name: "FourState".into(),
        is_top: true,
        ports: vec![port(0, "y", PortDir::Output, false)],
        interfaces: vec![],
        signals: vec![sig(0, "y", SignalKind::PortOutput, HwType::Bits { width: 4 })],
        instances: vec![],
        assigns: vec![IrAssign {
            lhs: LValue::Whole { signal: SignalId(0) },
            rhs: Expr::Const(BitConst::from_bit_str("10xz").unwrap()),
        }],
        comb_blocks: vec![],
        seq_blocks: vec![],
    };
    let design = IrDesign {
        schema_version: IR_SCHEMA_VERSION,
        top_modules: vec![ModuleId(0)],
        modules: vec![m],
    };
    assert_eq!(verify_design(&design), Ok(()));

    let err = emit_firrtl(&design, &FirrtlOptions::default()).unwrap_err();
    assert_eq!(
        err,
        FirrtlError::FourStateLiteral {
            module: "FourState".into(),
            bits: "10xz".into()
        }
    );

    let fir = emit_firrtl(
        &design,
        &FirrtlOptions {
            allow_x_as_zero: true,
            prune_unused_clocks: false,
        },
    )
    .expect("allow_x_as_zero should succeed");
    assert!(fir.contains("connect y, UInt<4>(8)"), "{fir}");
}

#[test]
fn firrtl_instances_select_and_clock_pruning() {
    let child = IrModule {
        id: ModuleId(1),
        name: "Mux2".into(),
        source_name: "Mux2".into(),
        is_top: false,
        ports: vec![
            port(0, "__defaultClock", PortDir::Input, true),
            port(1, "s", PortDir::Input, false),
            port(2, "d0", PortDir::Input, false),
            port(3, "d1", PortDir::Input, false),
            port(4, "y", PortDir::Output, false),
        ],
        interfaces: vec![],
        signals: vec![
            sig(0, "__defaultClock", SignalKind::PortInput, HwType::Clock),
            sig(1, "s", SignalKind::PortInput, HwType::Bits { width: 1 }),
            sig(2, "d0", SignalKind::PortInput, HwType::Bits { width: 8 }),
            sig(3, "d1", SignalKind::PortInput, HwType::Bits { width: 8 }),
            sig(4, "y", SignalKind::PortOutput, HwType::Bits { width: 8 }),
        ],
        instances: vec![],
        assigns: vec![IrAssign {
            lhs: LValue::Whole { signal: SignalId(4) },
            rhs: Expr::Select {
                index: Box::new(Expr::Signal { id: SignalId(1), width: 1 }),
                elements: vec![
                    Expr::Signal { id: SignalId(2), width: 8 },
                    Expr::Signal { id: SignalId(3), width: 8 },
                ],
                default_zero: false,
                width: 8,
            },
        }],
        comb_blocks: vec![],
        seq_blocks: vec![],
    };
    let top = IrModule {
        id: ModuleId(0),
        name: "Top".into(),
        source_name: "Top".into(),
        is_top: true,
        ports: vec![
            port(0, "__defaultClock", PortDir::Input, true),
            port(1, "s", PortDir::Input, false),
            port(2, "a", PortDir::Input, false),
            port(3, "b", PortDir::Input, false),
            port(4, "out", PortDir::Output, false),
        ],
        interfaces: vec![],
        signals: vec![
            sig(0, "__defaultClock", SignalKind::PortInput, HwType::Clock),
            sig(1, "s", SignalKind::PortInput, HwType::Bits { width: 1 }),
            sig(2, "a", SignalKind::PortInput, HwType::Bits { width: 8 }),
            sig(3, "b", SignalKind::PortInput, HwType::Bits { width: 8 }),
            sig(4, "out", SignalKind::PortOutput, HwType::Bits { width: 8 }),
        ],
        instances: vec![IrInstance {
            name: "u_mux".into(),
            module: ModuleId(1),
            connections: vec![
                ("__defaultClock".into(), SignalId(0)),
                ("s".into(), SignalId(1)),
                ("d0".into(), SignalId(2)),
                ("d1".into(), SignalId(3)),
                ("y".into(), SignalId(4)),
            ],
        }],
        assigns: vec![],
        comb_blocks: vec![],
        seq_blocks: vec![],
    };
    let design = IrDesign {
        schema_version: IR_SCHEMA_VERSION,
        top_modules: vec![ModuleId(0)],
        modules: vec![child, top],
    };
    assert_eq!(verify_design(&design), Ok(()));

    let fir = emit_firrtl(
        &design,
        &FirrtlOptions {
            allow_x_as_zero: false,
            prune_unused_clocks: true,
        },
    )
    .expect("emit firrtl");
    assert!(!fir.contains("__defaultClock"), "{fir}");
    assert!(fir.contains("inst u_mux of Mux2"), "{fir}");
    assert!(fir.contains("connect u_mux.d0, a"), "{fir}");
    assert!(fir.contains("connect out, u_mux.y"), "{fir}");
    assert!(fir.contains("mux(eq(s, UInt<1>(0)), d0, d1)"), "{fir}");
}

#[test]
fn firrtl_wide_const_case_negedge_and_aggregates() {
    let wide_val = BitConst::from_u128(0xdead_beef_u128 << 64 | 0x1234_5678_u128, 96);
    let m = IrModule {
        id: ModuleId(0),
        name: "WideCaseNeg".into(),
        source_name: "WideCaseNeg".into(),
        is_top: true,
        ports: vec![
            port(0, "clk", PortDir::Input, false),
            port(1, "sel", PortDir::Input, false),
            port(2, "wide_o", PortDir::Output, false),
            port(3, "case_o", PortDir::Output, false),
            port(4, "neg_o", PortDir::Output, false),
        ],
        interfaces: vec![],
        signals: vec![
            sig(0, "clk", SignalKind::PortInput, HwType::Clock),
            sig(1, "sel", SignalKind::PortInput, HwType::Bits { width: 2 }),
            sig(2, "wide_o", SignalKind::PortOutput, HwType::Bits { width: 96 }),
            sig(3, "case_o", SignalKind::PortOutput, HwType::Bits { width: 8 }),
            sig(4, "neg_o", SignalKind::PortOutput, HwType::Bits { width: 8 }),
            sig(5, "r_neg", SignalKind::Reg, HwType::Bits { width: 8 }),
        ],
        instances: vec![],
        assigns: vec![
            IrAssign {
                lhs: LValue::Whole { signal: SignalId(2) },
                rhs: Expr::Const(wide_val),
            },
            IrAssign {
                lhs: LValue::Whole { signal: SignalId(4) },
                rhs: Expr::Signal { id: SignalId(5), width: 8 },
            },
        ],
        comb_blocks: vec![IrCombBlock {
            name: None,
            stmts: vec![Stmt::Case {
                scrutinee: Expr::Signal { id: SignalId(1), width: 2 },
                unique: true,
                items: vec![
                    CaseItem {
                        patterns: vec![BitConst::from_u64(0, 2), BitConst::from_u64(1, 2)],
                        stmts: vec![Stmt::Assign {
                            lhs: LValue::Whole { signal: SignalId(3) },
                            rhs: Expr::Const(BitConst::from_u64(10, 8)),
                        }],
                    },
                ],
                default: vec![Stmt::Assign {
                    lhs: LValue::Whole { signal: SignalId(3) },
                    rhs: Expr::Const(BitConst::from_u64(20, 8)),
                }],
            }],
        }],
        seq_blocks: vec![IrSeqBlock {
            name: None,
            clock: SignalId(0),
            edge: ClockEdge::Negedge,
            stmts: vec![Stmt::Assign {
                lhs: LValue::Whole { signal: SignalId(5) },
                rhs: Expr::ZeroExtend {
                    operand: Box::new(Expr::Signal { id: SignalId(1), width: 2 }),
                    width: 8,
                },
            }],
        }],
    };
    let design = IrDesign {
        schema_version: IR_SCHEMA_VERSION,
        top_modules: vec![ModuleId(0)],
        modules: vec![m],
    };
    assert_eq!(verify_design(&design), Ok(()));

    let fir = emit_firrtl(&design, &FirrtlOptions::default()).expect("emit firrtl");
    assert!(fir.contains("UInt<96>(0hdeadbeef0000000012345678)"), "{fir}");
    assert!(fir.contains("node _negclk_0 = asClock(not(asUInt(clk)))"), "{fir}");
    assert!(fir.contains("reg r_neg : UInt<8>, _negclk_0"), "{fir}");
    assert!(fir.contains("when or(eq(sel, UInt<2>(0)), eq(sel, UInt<2>(1))) :"), "{fir}");
    assert!(fir.contains("connect r_neg, pad(sel, 8)"), "{fir}");
}
