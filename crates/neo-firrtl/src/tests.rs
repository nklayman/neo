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

fn port(id: u32, name: &str, dir: PortDir) -> IrPort {
    IrPort {
        signal: SignalId(id),
        name: name.to_string(),
        dir,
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
            port(0, "__defaultClock", PortDir::Input),
            port(1, "a", PortDir::Input),
            port(2, "b", PortDir::Input),
            port(3, "en", PortDir::Input),
            port(4, "add_o", PortDir::Output),
            port(5, "sub_o", PortDir::Output),
            port(6, "mul_o", PortDir::Output),
            port(7, "shl_o", PortDir::Output),
            port(8, "ashr_o", PortDir::Output),
            port(9, "slt_o", PortDir::Output),
            port(10, "sext_o", PortDir::Output),
            port(11, "comb_o", PortDir::Output),
            port(12, "reg_o", PortDir::Output),
            port(13, "zero_o", PortDir::Output),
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
        implementation: Default::default(),
        properties: Vec::new(),
        seq_blocks: vec![IrSeqBlock {
            name: None,
            clock: SignalId(0),
            edge: ClockEdge::Posedge,
            reset: None,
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
            module_locs: Default::default(),
            module_timing: Default::default(),
            module_debug: Default::default(),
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
            port(0, "__defaultClock", PortDir::Input),
            port(1, "lo_in", PortDir::Input),
            port(2, "hi_in", PortDir::Input),
            port(3, "sel", PortDir::Input),
            port(4, "out_pkt", PortDir::Output),
            port(5, "reg_pkt", PortDir::Output),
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
        implementation: Default::default(),
        properties: Vec::new(),
        seq_blocks: vec![IrSeqBlock {
            name: None,
            clock: SignalId(0),
            edge: ClockEdge::Posedge,
            reset: None,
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
            module_locs: Default::default(),
            module_timing: Default::default(),
            module_debug: Default::default(),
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
fn firrtl_empty_design_returns_no_top_module_error() {
    let empty = IrDesign::new();
    assert_eq!(
        emit_firrtl(&empty, &FirrtlOptions::default()),
        Err(FirrtlError::NoTopModule)
    );
}

#[test]
fn firrtl_comb_only_instances_and_select_without_clock() {
    let child = IrModule {
        id: ModuleId(1),
        name: "Mux2".into(),
        source_name: "Mux2".into(),
        is_top: false,
        ports: vec![
            port(1, "s", PortDir::Input),
            port(2, "d0", PortDir::Input),
            port(3, "d1", PortDir::Input),
            port(4, "y", PortDir::Output),
        ],
        interfaces: vec![],
        signals: vec![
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
        implementation: Default::default(),
        properties: Vec::new(),
        seq_blocks: vec![],
    };
    let top = IrModule {
        id: ModuleId(0),
        name: "Top".into(),
        source_name: "Top".into(),
        is_top: true,
        ports: vec![
            port(1, "s", PortDir::Input),
            port(2, "a", PortDir::Input),
            port(3, "b", PortDir::Input),
            port(4, "out", PortDir::Output),
        ],
        interfaces: vec![],
        signals: vec![
            sig(1, "s", SignalKind::PortInput, HwType::Bits { width: 1 }),
            sig(2, "a", SignalKind::PortInput, HwType::Bits { width: 8 }),
            sig(3, "b", SignalKind::PortInput, HwType::Bits { width: 8 }),
            sig(4, "out", SignalKind::PortOutput, HwType::Bits { width: 8 }),
        ],
        instances: vec![IrInstance {
            name: "u_mux".into(),
            module: ModuleId(1),
            connections: vec![
                ("s".into(), SignalId(1)),
                ("d0".into(), SignalId(2)),
                ("d1".into(), SignalId(3)),
                ("y".into(), SignalId(4)),
            ],
        }],
        assigns: vec![],
        comb_blocks: vec![],
        implementation: Default::default(),
        properties: Vec::new(),
        seq_blocks: vec![],
    };
    let design = IrDesign {
        schema_version: IR_SCHEMA_VERSION,
        top_modules: vec![ModuleId(0)],
        modules: vec![child, top],
            module_locs: Default::default(),
            module_timing: Default::default(),
            module_debug: Default::default(),
    };
    assert_eq!(verify_design(&design), Ok(()));

    let fir = emit_firrtl(&design, &FirrtlOptions::default()).expect("emit firrtl");
    assert!(!fir.contains("__defaultClock"), "{fir}");
    assert!(!fir.contains(": Clock"), "{fir}");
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
            port(0, "clk", PortDir::Input),
            port(1, "sel", PortDir::Input),
            port(2, "wide_o", PortDir::Output),
            port(3, "case_o", PortDir::Output),
            port(4, "neg_o", PortDir::Output),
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
        implementation: Default::default(),
        properties: Vec::new(),
        seq_blocks: vec![IrSeqBlock {
            name: None,
            clock: SignalId(0),
            edge: ClockEdge::Negedge,
            reset: None,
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
            module_locs: Default::default(),
            module_timing: Default::default(),
            module_debug: Default::default(),
    };
    assert_eq!(verify_design(&design), Ok(()));

    let fir = emit_firrtl(&design, &FirrtlOptions::default()).expect("emit firrtl");
    assert!(fir.contains("UInt<96>(0hdeadbeef0000000012345678)"), "{fir}");
    assert!(fir.contains("node _negclk_0 = asClock(not(asUInt(clk)))"), "{fir}");
    assert!(fir.contains("reg r_neg : UInt<8>, _negclk_0"), "{fir}");
    assert!(fir.contains("when or(eq(sel, UInt<2>(0)), eq(sel, UInt<2>(1))) :"), "{fir}");
    assert!(fir.contains("connect r_neg, pad(sel, 8)"), "{fir}");
}

#[test]
fn firrtl_unmatched_case_defaults_to_zero_and_instance_names_do_not_collide() {
    let child = IrModule {
        id: ModuleId(1),
        name: "Buf".into(),
        source_name: "Buf".into(),
        is_top: false,
        ports: vec![
            port(0, "reg", PortDir::Input),
            port(1, "reg_", PortDir::Output),
        ],
        interfaces: vec![],
        signals: vec![
            sig(0, "reg", SignalKind::PortInput, HwType::Bits { width: 8 }),
            sig(1, "reg_", SignalKind::PortOutput, HwType::Bits { width: 8 }),
        ],
        instances: vec![],
        assigns: vec![IrAssign {
            lhs: LValue::Whole { signal: SignalId(1) },
            rhs: Expr::Signal { id: SignalId(0), width: 8 },
        }],
        comb_blocks: vec![],
        implementation: Default::default(),
        properties: Vec::new(),
        seq_blocks: vec![],
    };
    let top = IrModule {
        id: ModuleId(0),
        name: "CaseZeroTop".into(),
        source_name: "CaseZeroTop".into(),
        is_top: true,
        ports: vec![
            port(0, "tag", PortDir::Input),
            port(1, "x", PortDir::Input),
            port(2, "case_out", PortDir::Output),
            port(3, "inst_out", PortDir::Output),
        ],
        interfaces: vec![],
        signals: vec![
            sig(0, "tag", SignalKind::PortInput, HwType::Bits { width: 2 }),
            sig(1, "x", SignalKind::PortInput, HwType::Bits { width: 8 }),
            sig(2, "case_out", SignalKind::PortOutput, HwType::Bits { width: 8 }),
            sig(3, "inst_out", SignalKind::PortOutput, HwType::Bits { width: 8 }),
        ],
        // Instance named `_case_0` MUST NOT collide with generated case scrutinee node!
        instances: vec![IrInstance {
            name: "_case_0".into(),
            module: ModuleId(1),
            connections: vec![
                ("reg".into(), SignalId(1)),
                ("reg_".into(), SignalId(3)),
            ],
        }],
        assigns: vec![],
        comb_blocks: vec![IrCombBlock {
            name: None,
            stmts: vec![Stmt::Case {
                // Complex scrutinee forces a `_case_N` node allocation.
                scrutinee: Expr::Binary {
                    op: BinaryOp::BitXor,
                    lhs: Box::new(Expr::Signal { id: SignalId(0), width: 2 }),
                    rhs: Box::new(Expr::Const(BitConst::from_u64(0, 2))),
                    width: 2,
                },
                unique: true,
                items: vec![
                    CaseItem {
                        patterns: vec![BitConst::from_u64(0, 2)],
                        stmts: vec![Stmt::Assign {
                            lhs: LValue::Whole { signal: SignalId(2) },
                            rhs: Expr::Const(BitConst::from_u64(11, 8)),
                        }],
                    },
                    CaseItem {
                        patterns: vec![BitConst::from_u64(1, 2)],
                        stmts: vec![Stmt::Assign {
                            lhs: LValue::Whole { signal: SignalId(2) },
                            rhs: Expr::Const(BitConst::from_u64(22, 8)),
                        }],
                    },
                    CaseItem {
                        patterns: vec![BitConst::from_u64(2, 2)],
                        stmts: vec![Stmt::Assign {
                            lhs: LValue::Whole { signal: SignalId(2) },
                            rhs: Expr::Const(BitConst::from_u64(33, 8)),
                        }],
                    },
                ],
                // Unmatched tag == 3 MUST deterministically default to 0, not `invalidate`.
                default: vec![],
            }],
        }],
        implementation: Default::default(),
        properties: Vec::new(),
        seq_blocks: vec![],
    };
    let design = IrDesign {
        schema_version: IR_SCHEMA_VERSION,
        top_modules: vec![ModuleId(0)],
        modules: vec![child, top],
            module_locs: Default::default(),
            module_timing: Default::default(),
            module_debug: Default::default(),
    };
    assert_eq!(verify_design(&design), Ok(()));

    let fir = emit_firrtl(&design, &FirrtlOptions::default()).expect("emit firrtl");
    // Deterministic 0 pre-init instead of `invalidate case_out`.
    assert!(fir.contains("connect case_out, UInt<8>(0)"), "{fir}");
    assert!(!fir.contains("invalidate case_out"), "{fir}");
    // Instance `_case_0` and generated node `_case_1` do not collide.
    assert!(fir.contains("inst _case_0 of Buf"), "{fir}");
    assert!(fir.contains("node _case_1 = xor(tag, UInt<2>(0))"), "{fir}");
    // Child port names `reg_` and `reg__1` match in module & instance connects.
    assert!(fir.contains("input reg_ : UInt<8>"), "{fir}");
    assert!(fir.contains("output reg__1 : UInt<8>"), "{fir}");
    assert!(fir.contains("connect _case_0.reg_, x"), "{fir}");
    assert!(fir.contains("connect inst_out, _case_0.reg__1"), "{fir}");
}

#[test]
fn emits_internal_clock_wires_before_negedge_nodes_and_regs() {
    let m = IrModule {
        id: ModuleId(0),
        name: "NegClkOrder".to_string(),
        source_name: "NegClkOrder".to_string(),
        is_top: true,
        ports: vec![
            IrPort {
                signal: SignalId(0),
                name: "clk_in".to_string(),
                dir: PortDir::Input,
            },
            IrPort {
                signal: SignalId(1),
                name: "d".to_string(),
                dir: PortDir::Input,
            },
            IrPort {
                signal: SignalId(2),
                name: "q".to_string(),
                dir: PortDir::Output,
            },
        ],
        interfaces: vec![],
        signals: vec![
            IrSignal {
                id: SignalId(0),
                name: "clk_in".to_string(),
                kind: SignalKind::PortInput,
                width: 1,
                hw_type: HwType::Clock,
            },
            IrSignal {
                id: SignalId(1),
                name: "d".to_string(),
                kind: SignalKind::PortInput,
                width: 8,
                hw_type: HwType::Bits { width: 8 },
            },
            IrSignal {
                id: SignalId(2),
                name: "q".to_string(),
                kind: SignalKind::PortOutput,
                width: 8,
                hw_type: HwType::Bits { width: 8 },
            },
            // Register declared BEFORE internal clock wire `c_int`.
            IrSignal {
                id: SignalId(3),
                name: "r".to_string(),
                kind: SignalKind::Reg,
                width: 8,
                hw_type: HwType::Bits { width: 8 },
            },
            IrSignal {
                id: SignalId(4),
                name: "c_int".to_string(),
                kind: SignalKind::Wire,
                width: 1,
                hw_type: HwType::Clock,
            },
        ],
        instances: vec![],
        assigns: vec![
            IrAssign {
                lhs: LValue::Whole { signal: SignalId(4) },
                rhs: Expr::Signal {
                    id: SignalId(0),
                    width: 1,
                },
            },
            IrAssign {
                lhs: LValue::Whole { signal: SignalId(2) },
                rhs: Expr::Signal {
                    id: SignalId(3),
                    width: 8,
                },
            },
        ],
        comb_blocks: vec![],
        implementation: Default::default(),
        properties: Vec::new(),
        seq_blocks: vec![IrSeqBlock {
            name: None,
            clock: SignalId(4),
            edge: ClockEdge::Negedge,
            reset: None,
            stmts: vec![Stmt::Assign {
                lhs: LValue::Whole { signal: SignalId(3) },
                rhs: Expr::Signal {
                    id: SignalId(1),
                    width: 8,
                },
            }],
        }],
    };
    let design = IrDesign {
        schema_version: IR_SCHEMA_VERSION,
        top_modules: vec![ModuleId(0)],
        modules: vec![m],
            module_locs: Default::default(),
            module_timing: Default::default(),
            module_debug: Default::default(),
    };
    assert_eq!(verify_design(&design), Ok(()));
    let fir = emit_firrtl(&design, &FirrtlOptions::default()).expect("emit firrtl");
    let wire_pos = fir.find("wire c_int : Clock").expect("wire c_int");
    let node_pos = fir.find("node _negclk_0 = asClock(not(asUInt(c_int)))").expect("negclk node");
    let reg_pos = fir.find("reg r : UInt<8>, _negclk_0").expect("reg r");
    assert!(
        wire_pos < node_pos && node_pos < reg_pos,
        "expected wire < negclk node < reg, got:\n{fir}"
    );
}

#[test]
fn firrtl_balanced_select_cat_hoisting_and_source_locators() {
    let mut deep_expr = Expr::Signal {
        id: SignalId(1),
        width: 8,
    };
    for _ in 0..30 {
        deep_expr = Expr::Binary {
            op: BinaryOp::BitXor,
            lhs: Box::new(deep_expr),
            rhs: Box::new(Expr::Const(BitConst::from_u128(1, 8))),
            width: 8,
        };
    }

    let select_elems: Vec<Expr> = (0..16)
        .map(|i| Expr::Const(BitConst::from_u128(i as u128, 8)))
        .collect();
    let select_expr = Expr::Select {
        index: Box::new(Expr::Signal {
            id: SignalId(0),
            width: 4,
        }),
        elements: select_elems,
        default_zero: false,
        width: 8,
    };

    let m = IrModule {
        id: ModuleId(0),
        name: "BalancedTop".into(),
        source_name: "BalancedTop".into(),
        is_top: true,
        ports: vec![
            port(0, "sel", PortDir::Input),
            port(1, "x", PortDir::Input),
            port(2, "y_deep", PortDir::Output),
            port(3, "y_sel", PortDir::Output),
        ],
        interfaces: vec![],
        signals: vec![
            sig(0, "sel", SignalKind::PortInput, HwType::Bits { width: 4 }),
            sig(1, "x", SignalKind::PortInput, HwType::Bits { width: 8 }),
            sig(2, "y_deep", SignalKind::PortOutput, HwType::Bits { width: 8 }),
            sig(3, "y_sel", SignalKind::PortOutput, HwType::Bits { width: 8 }),
        ],
        instances: vec![],
        assigns: vec![
            IrAssign {
                lhs: LValue::Whole { signal: SignalId(2) },
                rhs: deep_expr,
            },
            IrAssign {
                lhs: LValue::Whole { signal: SignalId(3) },
                rhs: select_expr,
            },
        ],
        comb_blocks: vec![],
        implementation: Default::default(),
        properties: Vec::new(),
        seq_blocks: vec![],
    };
    let mut locs = std::collections::BTreeMap::new();
    locs.insert(
        ModuleId(0),
        neo_ir::IrLoc {
            file: "src/balanced.neo".into(),
            line: 12,
            col: 1,
        },
    );
    let design = IrDesign {
        schema_version: IR_SCHEMA_VERSION,
        top_modules: vec![ModuleId(0)],
        modules: vec![m],
        module_locs: locs,
        module_timing: Default::default(),
        module_debug: Default::default(),
    };
    assert_eq!(verify_design(&design), Ok(()));
    let fir = emit_firrtl(&design, &FirrtlOptions::default()).expect("emit firrtl");
    assert!(
        fir.contains("public module BalancedTop : @[src/balanced.neo 12:1]"),
        "{fir}"
    );
    assert!(fir.contains("node _e_"), "expected deep expr node hoisting:\n{fir}");
    assert!(fir.contains("node _sel_"), "expected balanced select node hoisting:\n{fir}");
}

#[test]
fn firrtl_async_reset_invalid_bitconst_returns_error() {
    let make_design = |lhs: LValue, rhs_const: BitConst| {
        let m = IrModule {
            id: ModuleId(0),
            name: "BadAsyncReset".into(),
            source_name: "BadAsyncReset".into(),
            is_top: true,
            ports: vec![
                port(0, "clk", PortDir::Input),
                port(1, "rst", PortDir::Input),
                port(2, "d", PortDir::Input),
                port(3, "q", PortDir::Output),
            ],
            interfaces: vec![],
            signals: vec![
                sig(0, "clk", SignalKind::PortInput, HwType::Clock),
                sig(1, "rst", SignalKind::PortInput, HwType::Bits { width: 1 }),
                sig(2, "d", SignalKind::PortInput, HwType::Bits { width: 8 }),
                sig(3, "q", SignalKind::PortOutput, HwType::Bits { width: 8 }),
                sig(4, "r", SignalKind::Reg, HwType::Bits { width: 8 }),
            ],
            instances: vec![],
            assigns: vec![IrAssign {
                lhs: LValue::Whole { signal: SignalId(3) },
                rhs: Expr::Signal {
                    id: SignalId(4),
                    width: 8,
                },
            }],
            comb_blocks: vec![],
            implementation: Default::default(),
            properties: Vec::new(),
            seq_blocks: vec![IrSeqBlock {
                name: None,
                clock: SignalId(0),
                edge: ClockEdge::Posedge,
                reset: Some(IrReset {
                    signal: SignalId(1),
                    kind: IrResetKind::Async,
                    stmts: vec![Stmt::Assign {
                        lhs,
                        rhs: Expr::Const(rhs_const),
                    }],
                }),
                stmts: vec![Stmt::Assign {
                    lhs: LValue::Whole { signal: SignalId(4) },
                    rhs: Expr::Signal {
                        id: SignalId(2),
                        width: 8,
                    },
                }],
            }],
        };
        IrDesign {
            schema_version: IR_SCHEMA_VERSION,
            top_modules: vec![ModuleId(0)],
            modules: vec![m],
            module_locs: Default::default(),
            module_timing: Default::default(),
            module_debug: Default::default(),
        }
    };

    // (a) non-binary BitConst
    let d_non_bin = make_design(
        LValue::Whole { signal: SignalId(4) },
        BitConst {
            width: 8,
            bits: "01xz0101".into(),
        },
    );
    assert!(matches!(
        emit_firrtl(&d_non_bin, &FirrtlOptions::default()),
        Err(FirrtlError::InvalidIr(_))
    ));

    // (b) length-mismatched BitConst
    let d_len_mismatch = make_design(
        LValue::Whole { signal: SignalId(4) },
        BitConst {
            width: 8,
            bits: "01".into(),
        },
    );
    assert!(matches!(
        emit_firrtl(&d_len_mismatch, &FirrtlOptions::default()),
        Err(FirrtlError::InvalidIr(_))
    ));

    // (c) slice-width-mismatched LValue::Slice with 4-bit BitConst
    let d_slice_mismatch = make_design(
        LValue::Slice {
            signal: SignalId(4),
            lo: 0,
            width: 8,
        },
        BitConst::from_u64(0x5, 4),
    );
    assert!(matches!(
        emit_firrtl(&d_slice_mismatch, &FirrtlOptions::default()),
        Err(FirrtlError::InvalidIr(_))
    ));

    // (d) malformed LValue::Whole with smaller bogus BitConst must still be validated
    let d_whole_small_bad = make_design(
        LValue::Whole { signal: SignalId(4) },
        BitConst {
            width: 4,
            bits: "01xz".into(),
        },
    );
    assert!(matches!(
        emit_firrtl(&d_whole_small_bad, &FirrtlOptions::default()),
        Err(FirrtlError::InvalidIr(_))
    ));

    // (e) valid 0-width BitConst does not fail validation
    let d_zero_const = make_design(
        LValue::Slice {
            signal: SignalId(4),
            lo: 0,
            width: 0,
        },
        BitConst::zero(0),
    );
    assert!(emit_firrtl(&d_zero_const, &FirrtlOptions::default()).is_ok());
}

#[test]
fn firrtl_large_case_and_empty_arms_and_default() {
    let mut items = Vec::with_capacity(256);
    for i in 0..256u64 {
        let stmts = if i == 1 {
            // Empty arm should emit `skip`
            vec![]
        } else {
            vec![Stmt::Assign {
                lhs: LValue::Whole { signal: SignalId(2) },
                rhs: Expr::Const(BitConst::from_u64(i & 0xff, 8)),
            }]
        };
        let patterns = if i == 0 {
            // Multi-pattern arm
            vec![BitConst::from_u64(0, 9), BitConst::from_u64(256, 9)]
        } else {
            vec![BitConst::from_u64(i, 9)]
        };
        items.push(CaseItem { patterns, stmts });
    }

    let zero_assign = Stmt::Assign {
        lhs: LValue::Whole { signal: SignalId(4) },
        rhs: Expr::Const(BitConst::zero(0)),
    };

    let m = IrModule {
        id: ModuleId(0),
        name: "LargeCase".into(),
        source_name: "LargeCase".into(),
        is_top: true,
        ports: vec![
            port(0, "sel", PortDir::Input),
            port(1, "x", PortDir::Input),
            port(2, "out_a", PortDir::Output),
            port(3, "out_b", PortDir::Output),
            port(4, "zero_out", PortDir::Output),
            port(5, "out_c", PortDir::Output),
        ],
        interfaces: vec![],
        signals: vec![
            sig(0, "sel", SignalKind::PortInput, HwType::Bits { width: 9 }),
            sig(1, "x", SignalKind::PortInput, HwType::Bits { width: 8 }),
            sig(2, "out_a", SignalKind::PortOutput, HwType::Bits { width: 8 }),
            sig(3, "out_b", SignalKind::PortOutput, HwType::Bits { width: 8 }),
            sig(4, "zero_out", SignalKind::PortOutput, HwType::Bits { width: 0 }),
            sig(5, "out_c", SignalKind::PortOutput, HwType::Bits { width: 8 }),
        ],
        instances: vec![],
        assigns: vec![],
        comb_blocks: vec![IrCombBlock {
            name: None,
            stmts: vec![
                // (a) 256-arm Case with multi-pattern, empty arm, and zero-width-only default
                Stmt::Case {
                    scrutinee: Expr::Signal {
                        id: SignalId(0),
                        width: 9,
                    },
                    unique: true,
                    items,
                    default: vec![zero_assign.clone()],
                },
                // Normal default on non-empty items
                Stmt::Case {
                    scrutinee: Expr::Signal {
                        id: SignalId(0),
                        width: 9,
                    },
                    unique: true,
                    items: vec![CaseItem {
                        patterns: vec![BitConst::from_u64(0, 9)],
                        stmts: vec![Stmt::Assign {
                            lhs: LValue::Whole { signal: SignalId(3) },
                            rhs: Expr::Const(BitConst::from_u64(1, 8)),
                        }],
                    }],
                    default: vec![Stmt::Assign {
                        lhs: LValue::Whole { signal: SignalId(3) },
                        rhs: Expr::Signal {
                            id: SignalId(1),
                            width: 8,
                        },
                    }],
                },
                // (b) 0-item Case with empty/zero-width default (emits nothing)
                Stmt::Case {
                    scrutinee: Expr::Signal {
                        id: SignalId(0),
                        width: 9,
                    },
                    unique: true,
                    items: vec![],
                    default: vec![zero_assign],
                },
                // (b) 0-item Case with non-empty default (emits directly at base indent)
                Stmt::Case {
                    scrutinee: Expr::Signal {
                        id: SignalId(0),
                        width: 9,
                    },
                    unique: true,
                    items: vec![],
                    default: vec![Stmt::Assign {
                        lhs: LValue::Whole { signal: SignalId(5) },
                        rhs: Expr::Const(BitConst::from_u64(7, 8)),
                    }],
                },
            ],
        }],
        implementation: Default::default(),
        properties: Vec::new(),
        seq_blocks: vec![],
    };

    let design = IrDesign {
        schema_version: IR_SCHEMA_VERSION,
        top_modules: vec![ModuleId(0)],
        modules: vec![m],
        module_locs: Default::default(),
        module_timing: Default::default(),
        module_debug: Default::default(),
    };
    assert_eq!(verify_design(&design), Ok(()));

    let fir = emit_firrtl(&design, &FirrtlOptions::default()).expect("emit firrtl");
    assert!(
        fir.contains("    when or(eq(sel, UInt<9>(0)), eq(sel, UInt<9>(256))) :\n"),
        "{fir}"
    );
    assert!(
        fir.contains("    else when eq(sel, UInt<9>(1)) :\n      skip\n"),
        "{fir}"
    );
    assert!(
        fir.contains(
            "    else when eq(sel, UInt<9>(255)) :\n      connect out_a, UInt<8>(255)\n    else :\n      skip\n"
        ),
        "expected flat else-when chain and zero-width default skip:\n{fir}"
    );
    assert!(
        fir.contains("    when eq(sel, UInt<9>(0)) :\n      connect out_b, UInt<8>(1)\n    else :\n      connect out_b, x\n"),
        "{fir}"
    );
    assert!(
        fir.contains("    connect out_c, UInt<8>(7)\n"),
        "expected 0-item Case non-empty default at indent 2:\n{fir}"
    );
}

#[test]
fn firrtl_64_slice_split_reg_async_reset_and_multi_clock_domains() {
    // 64-bit register split into 64 1-bit slices, with whole + partial writes,
    // slice reads, and both whole-reg & per-slice async resets; plus a multi-clock-domain split reg.
    let mut seq_stmts_64 = Vec::with_capacity(66);
    for bit in 0..64u32 {
        seq_stmts_64.push(Stmt::Assign {
            lhs: LValue::Slice {
                signal: SignalId(5),
                lo: bit,
                width: 1,
            },
            rhs: Expr::Slice {
                operand: Box::new(Expr::Signal {
                    id: SignalId(3),
                    width: 64,
                }),
                hi: bit,
                lo: bit,
            },
        });
    }
    // Nested whole write + partial range [8..16) inside if/else.
    seq_stmts_64.push(Stmt::If {
        cond: Expr::Signal {
            id: SignalId(2),
            width: 1,
        },
        then_stmts: vec![Stmt::Assign {
            lhs: LValue::Whole { signal: SignalId(5) },
            rhs: Expr::Signal {
                id: SignalId(3),
                width: 64,
            },
        }],
        else_stmts: vec![Stmt::Assign {
            lhs: LValue::Slice {
                signal: SignalId(5),
                lo: 8,
                width: 8,
            },
            rhs: Expr::Const(BitConst::from_u64(0xAA, 8)),
        }],
    });

    // Multi-clock-domain 16-bit split reg:
    // - bits [0..8) driven by clk1 (posedge)
    // - bits [8..16) driven by clk2 (negedge)
    // - plus `r_ov` with nested whole + partial writes in clk1 and `r_slice_rst` with per-slice async resets.
    let m = IrModule {
        id: ModuleId(0),
        name: "Split64MultiClk".into(),
        source_name: "Split64MultiClk".into(),
        is_top: true,
        ports: vec![
            port(0, "clk1", PortDir::Input),
            port(1, "clk2", PortDir::Input),
            port(2, "rst", PortDir::Input),
            port(3, "d64", PortDir::Input),
            port(4, "d16", PortDir::Input),
            port(6, "q64_slice", PortDir::Output),
            port(7, "q16", PortDir::Output),
            port(9, "q_ov", PortDir::Output),
            port(12, "q_slice_rst", PortDir::Output),
        ],
        interfaces: vec![],
        signals: vec![
            sig(0, "clk1", SignalKind::PortInput, HwType::Clock),
            sig(1, "clk2", SignalKind::PortInput, HwType::Clock),
            sig(2, "rst", SignalKind::PortInput, HwType::Bits { width: 1 }),
            sig(3, "d64", SignalKind::PortInput, HwType::Bits { width: 64 }),
            sig(4, "d16", SignalKind::PortInput, HwType::Bits { width: 16 }),
            sig(5, "r64", SignalKind::Reg, HwType::Bits { width: 64 }),
            sig(6, "q64_slice", SignalKind::PortOutput, HwType::Bits { width: 16 }),
            sig(7, "q16", SignalKind::PortOutput, HwType::Bits { width: 16 }),
            sig(8, "r16", SignalKind::Reg, HwType::Bits { width: 16 }),
            sig(9, "q_ov", SignalKind::PortOutput, HwType::Bits { width: 16 }),
            sig(10, "r_ov", SignalKind::Reg, HwType::Bits { width: 16 }),
            sig(11, "r64_slice_rst", SignalKind::Reg, HwType::Bits { width: 8 }),
            sig(12, "q_slice_rst", SignalKind::PortOutput, HwType::Bits { width: 8 }),
        ],
        instances: vec![],
        assigns: vec![
            IrAssign {
                lhs: LValue::Whole { signal: SignalId(6) },
                rhs: Expr::Slice {
                    operand: Box::new(Expr::Signal {
                        id: SignalId(5),
                        width: 64,
                    }),
                    hi: 23,
                    lo: 8,
                },
            },
            IrAssign {
                lhs: LValue::Whole { signal: SignalId(7) },
                rhs: Expr::Signal {
                    id: SignalId(8),
                    width: 16,
                },
            },
            IrAssign {
                lhs: LValue::Whole { signal: SignalId(9) },
                rhs: Expr::Signal {
                    id: SignalId(10),
                    width: 16,
                },
            },
            IrAssign {
                lhs: LValue::Whole { signal: SignalId(12) },
                rhs: Expr::Signal {
                    id: SignalId(11),
                    width: 8,
                },
            },
        ],
        comb_blocks: vec![],
        implementation: Default::default(),
        properties: Vec::new(),
        seq_blocks: vec![
            // 64-bit split reg with whole-reg async reset, plus per-slice disjoint async resets on r64_slice_rst
            IrSeqBlock {
                name: None,
                clock: SignalId(0),
                edge: ClockEdge::Posedge,
                reset: Some(IrReset {
                    signal: SignalId(2),
                    kind: IrResetKind::Async,
                    stmts: vec![
                        Stmt::Assign {
                            lhs: LValue::Whole { signal: SignalId(5) },
                            rhs: Expr::Const(BitConst::from_u64(0xDEAD_BEEF_CAFE_BABE, 64)),
                        },
                        Stmt::Assign {
                            lhs: LValue::Slice {
                                signal: SignalId(11),
                                lo: 4,
                                width: 4,
                            },
                            rhs: Expr::Const(BitConst::from_u64(0xA, 4)),
                        },
                        Stmt::Assign {
                            lhs: LValue::Slice {
                                signal: SignalId(11),
                                lo: 0,
                                width: 4,
                            },
                            rhs: Expr::Const(BitConst::from_u64(0x5, 4)),
                        },
                    ],
                }),
                stmts: {
                    let mut stmts = seq_stmts_64;
                    stmts.push(Stmt::Assign {
                        lhs: LValue::Slice {
                            signal: SignalId(11),
                            lo: 0,
                            width: 4,
                        },
                        rhs: Expr::Const(BitConst::from_u64(0x3, 4)),
                    });
                    stmts.push(Stmt::Assign {
                        lhs: LValue::Slice {
                            signal: SignalId(11),
                            lo: 4,
                            width: 4,
                        },
                        rhs: Expr::Const(BitConst::from_u64(0xC, 4)),
                    });
                    stmts
                },
            },
            // clk1 posedge drives r16[7:0] and nested intervals on r_ov ([0,16) + [4,8))
            IrSeqBlock {
                name: None,
                clock: SignalId(0),
                edge: ClockEdge::Posedge,
                reset: None,
                stmts: vec![
                    Stmt::Assign {
                        lhs: LValue::Slice {
                            signal: SignalId(8),
                            lo: 0,
                            width: 8,
                        },
                        rhs: Expr::Slice {
                            operand: Box::new(Expr::Signal {
                                id: SignalId(4),
                                width: 16,
                            }),
                            hi: 7,
                            lo: 0,
                        },
                    },
                    Stmt::Assign {
                        lhs: LValue::Whole {
                            signal: SignalId(10),
                        },
                        rhs: Expr::Signal {
                            id: SignalId(4),
                            width: 16,
                        },
                    },
                    Stmt::Assign {
                        lhs: LValue::Slice {
                            signal: SignalId(10),
                            lo: 4,
                            width: 4,
                        },
                        rhs: Expr::Const(BitConst::from_u64(0xF, 4)),
                    },
                ],
            },
            // clk2 negedge drives r16[15:8]
            IrSeqBlock {
                name: None,
                clock: SignalId(1),
                edge: ClockEdge::Negedge,
                reset: None,
                stmts: vec![Stmt::Assign {
                    lhs: LValue::Slice {
                        signal: SignalId(8),
                        lo: 8,
                        width: 8,
                    },
                    rhs: Expr::Slice {
                        operand: Box::new(Expr::Signal {
                            id: SignalId(4),
                            width: 16,
                        }),
                        hi: 15,
                        lo: 8,
                    },
                }],
            },
        ],
    };

    let design = IrDesign {
        schema_version: IR_SCHEMA_VERSION,
        top_modules: vec![ModuleId(0)],
        modules: vec![m],
        module_locs: Default::default(),
        module_timing: Default::default(),
        module_debug: Default::default(),
    };
    assert_eq!(verify_design(&design), Ok(()));

    let fir = emit_firrtl(&design, &FirrtlOptions::default()).expect("emit firrtl");
    // 0xDEAD_BEEF_CAFE_BABE: bit 0 is 0, bit 1 is 1, bit 63 is 1
    assert!(
        fir.contains("regreset r64__s0_0 : UInt<1>, clk1, asAsyncReset(rst), UInt<1>(0)"),
        "{fir}"
    );
    assert!(
        fir.contains("regreset r64__s1_1 : UInt<1>, clk1, asAsyncReset(rst), UInt<1>(1)"),
        "{fir}"
    );
    assert!(
        fir.contains("regreset r64__s63_63 : UInt<1>, clk1, asAsyncReset(rst), UInt<1>(1)"),
        "{fir}"
    );
    // Disjoint per-slice async resets on r64_slice_rst
    assert!(
        fir.contains("regreset r64_slice_rst__s0_3 : UInt<4>, clk1, asAsyncReset(rst), UInt<4>(5)"),
        "{fir}"
    );
    assert!(
        fir.contains("regreset r64_slice_rst__s4_7 : UInt<4>, clk1, asAsyncReset(rst), UInt<4>(10)"),
        "{fir}"
    );
    // Partial slice write of r64[15:8]
    assert!(
        fir.contains("connect r64__s8_8, bits(UInt<8>(170), 0, 0)"),
        "{fir}"
    );
    assert!(
        fir.contains("connect r64__s15_15, bits(UInt<8>(170), 7, 7)"),
        "{fir}"
    );
    // Slice read of r64[23:8] via cat over leaves s8_8..s23_23
    assert!(fir.contains("connect q64_slice, cat("), "{fir}");
    assert!(fir.contains("r64__s23_23"), "{fir}");
    // Multi-clock-domain split register `r16`
    assert!(fir.contains("reg r16__s0_7 : UInt<8>, clk1"), "{fir}");
    assert!(fir.contains("reg r16__s8_15 : UInt<8>, _negclk_0"), "{fir}");
    // Nested intervals on `r_ov`
    assert!(fir.contains("reg r_ov__s0_3 : UInt<4>, clk1"), "{fir}");
    assert!(fir.contains("reg r_ov__s4_7 : UInt<4>, clk1"), "{fir}");
    assert!(fir.contains("reg r_ov__s8_15 : UInt<8>, clk1"), "{fir}");
    assert!(
        fir.contains("connect r_ov, cat(r_ov__s8_15, cat(r_ov__s4_7, r_ov__s0_3))"),
        "{fir}"
    );

    // Also verify overlapping multi-clock-domain sweep-line tie-breaking + overlapping async resets
    let overlap_mod = IrModule {
        id: ModuleId(0),
        name: "OverlapSweep".into(),
        source_name: "OverlapSweep".into(),
        is_top: true,
        ports: vec![
            port(0, "clk1", PortDir::Input),
            port(1, "clk2", PortDir::Input),
            port(2, "rst", PortDir::Input),
            port(3, "d", PortDir::Input),
            port(4, "q", PortDir::Output),
        ],
        interfaces: vec![],
        signals: vec![
            sig(0, "clk1", SignalKind::PortInput, HwType::Clock),
            sig(1, "clk2", SignalKind::PortInput, HwType::Clock),
            sig(2, "rst", SignalKind::PortInput, HwType::Bits { width: 1 }),
            sig(3, "d", SignalKind::PortInput, HwType::Bits { width: 16 }),
            sig(4, "q", SignalKind::PortOutput, HwType::Bits { width: 16 }),
            sig(5, "r", SignalKind::Reg, HwType::Bits { width: 16 }),
        ],
        instances: vec![],
        assigns: vec![IrAssign {
            lhs: LValue::Whole { signal: SignalId(4) },
            rhs: Expr::Signal {
                id: SignalId(5),
                width: 16,
            },
        }],
        comb_blocks: vec![],
        implementation: Default::default(),
        properties: Vec::new(),
        seq_blocks: vec![
            IrSeqBlock {
                name: None,
                clock: SignalId(0),
                edge: ClockEdge::Posedge,
                reset: Some(IrReset {
                    signal: SignalId(2),
                    kind: IrResetKind::Async,
                    stmts: vec![
                        Stmt::Assign {
                            lhs: LValue::Whole { signal: SignalId(5) },
                            rhs: Expr::Const(BitConst::from_u64(0x1234, 16)),
                        },
                        // Overlapping reset slice after whole reset: earlier whole reset must win
                        Stmt::Assign {
                            lhs: LValue::Slice {
                                signal: SignalId(5),
                                lo: 4,
                                width: 4,
                            },
                            rhs: Expr::Const(BitConst::from_u64(0xF, 4)),
                        },
                    ],
                }),
                stmts: vec![Stmt::Assign {
                    lhs: LValue::Whole { signal: SignalId(5) },
                    rhs: Expr::Signal {
                        id: SignalId(3),
                        width: 16,
                    },
                }],
            },
            IrSeqBlock {
                name: None,
                clock: SignalId(1),
                edge: ClockEdge::Negedge,
                reset: None,
                stmts: vec![Stmt::Assign {
                    lhs: LValue::Slice {
                        signal: SignalId(5),
                        lo: 4,
                        width: 4,
                    },
                    rhs: Expr::Const(BitConst::from_u64(0xA, 4)),
                }],
            },
        ],
    };
    let overlap_design = IrDesign {
        schema_version: IR_SCHEMA_VERSION,
        top_modules: vec![ModuleId(0)],
        modules: vec![overlap_mod],
        module_locs: Default::default(),
        module_timing: Default::default(),
        module_debug: Default::default(),
    };
    let overlap_fir =
        emit_firrtl(&overlap_design, &FirrtlOptions::default()).expect("emit overlap firrtl");
    // 0x1234 bits [7:4] == 3, [3:0] == 4, [15:8] == 0x12 (18), and clk1 wins over clk2 on [4,8).
    assert!(
        overlap_fir.contains("regreset r__s0_3 : UInt<4>, clk1, asAsyncReset(rst), UInt<4>(4)"),
        "{overlap_fir}"
    );
    assert!(
        overlap_fir.contains("regreset r__s4_7 : UInt<4>, clk1, asAsyncReset(rst), UInt<4>(3)"),
        "{overlap_fir}"
    );
    assert!(
        overlap_fir.contains("regreset r__s8_15 : UInt<8>, clk1, asAsyncReset(rst), UInt<8>(18)"),
        "{overlap_fir}"
    );
}

#[test]
fn firrtl_sync_reset_comb_if_else_and_repeat_cat() {
    let m = IrModule {
        id: ModuleId(0),
        name: "SyncCombRepeat".into(),
        source_name: "SyncCombRepeat".into(),
        is_top: true,
        ports: vec![
            port(0, "clk", PortDir::Input),
            port(1, "rst", PortDir::Input),
            port(2, "cond_a", PortDir::Input),
            port(3, "cond_b", PortDir::Input),
            port(4, "x", PortDir::Input),
            port(5, "comb_mix", PortDir::Output),
            port(6, "comb_full", PortDir::Output),
            port(7, "rep1", PortDir::Output),
            port(8, "rep2", PortDir::Output),
            port(9, "rep3", PortDir::Output),
            port(10, "rep5", PortDir::Output),
            port(11, "reg_q", PortDir::Output),
        ],
        interfaces: vec![],
        signals: vec![
            sig(0, "clk", SignalKind::PortInput, HwType::Clock),
            sig(1, "rst", SignalKind::PortInput, HwType::Bits { width: 1 }),
            sig(2, "cond_a", SignalKind::PortInput, HwType::Bits { width: 1 }),
            sig(3, "cond_b", SignalKind::PortInput, HwType::Bits { width: 1 }),
            sig(4, "x", SignalKind::PortInput, HwType::Bits { width: 4 }),
            sig(5, "comb_mix", SignalKind::PortOutput, HwType::Bits { width: 4 }),
            sig(6, "comb_full", SignalKind::PortOutput, HwType::Bits { width: 4 }),
            sig(7, "rep1", SignalKind::PortOutput, HwType::Bits { width: 4 }),
            sig(8, "rep2", SignalKind::PortOutput, HwType::Bits { width: 8 }),
            sig(9, "rep3", SignalKind::PortOutput, HwType::Bits { width: 12 }),
            sig(10, "rep5", SignalKind::PortOutput, HwType::Bits { width: 20 }),
            sig(11, "reg_q", SignalKind::PortOutput, HwType::Bits { width: 4 }),
            sig(12, "r_sync", SignalKind::Reg, HwType::Bits { width: 4 }),
        ],
        instances: vec![],
        assigns: vec![
            IrAssign {
                lhs: LValue::Whole { signal: SignalId(7) },
                rhs: Expr::Repeat {
                    operand: Box::new(Expr::Signal {
                        id: SignalId(4),
                        width: 4,
                    }),
                    count: 1,
                    width: 4,
                },
            },
            IrAssign {
                lhs: LValue::Whole { signal: SignalId(8) },
                rhs: Expr::Repeat {
                    operand: Box::new(Expr::Signal {
                        id: SignalId(4),
                        width: 4,
                    }),
                    count: 2,
                    width: 8,
                },
            },
            IrAssign {
                lhs: LValue::Whole { signal: SignalId(9) },
                rhs: Expr::Repeat {
                    operand: Box::new(Expr::Signal {
                        id: SignalId(4),
                        width: 4,
                    }),
                    count: 3,
                    width: 12,
                },
            },
            IrAssign {
                lhs: LValue::Whole { signal: SignalId(10) },
                rhs: Expr::Repeat {
                    operand: Box::new(Expr::Signal {
                        id: SignalId(4),
                        width: 4,
                    }),
                    count: 5,
                    width: 20,
                },
            },
            IrAssign {
                lhs: LValue::Whole { signal: SignalId(11) },
                rhs: Expr::Signal {
                    id: SignalId(12),
                    width: 4,
                },
            },
        ],
        comb_blocks: vec![IrCombBlock {
            name: None,
            stmts: vec![Stmt::If {
                cond: Expr::Signal {
                    id: SignalId(2),
                    width: 1,
                },
                then_stmts: vec![
                    Stmt::Assign {
                        lhs: LValue::Whole { signal: SignalId(5) },
                        rhs: Expr::Signal {
                            id: SignalId(4),
                            width: 4,
                        },
                    },
                    Stmt::Assign {
                        lhs: LValue::Whole { signal: SignalId(6) },
                        rhs: Expr::Signal {
                            id: SignalId(4),
                            width: 4,
                        },
                    },
                ],
                else_stmts: vec![
                    Stmt::Assign {
                        lhs: LValue::Whole { signal: SignalId(6) },
                        rhs: Expr::Const(BitConst::from_u64(3, 4)),
                    },
                    // comb_mix assigned only conditionally in else -> must get zero-init!
                    Stmt::If {
                        cond: Expr::Signal {
                            id: SignalId(3),
                            width: 1,
                        },
                        then_stmts: vec![Stmt::Assign {
                            lhs: LValue::Whole { signal: SignalId(5) },
                            rhs: Expr::Const(BitConst::from_u64(9, 4)),
                        }],
                        else_stmts: vec![],
                    },
                ],
            }],
        }],
        implementation: Default::default(),
        properties: Vec::new(),
        seq_blocks: vec![IrSeqBlock {
            name: None,
            clock: SignalId(0),
            edge: ClockEdge::Posedge,
            reset: Some(IrReset {
                signal: SignalId(1),
                kind: IrResetKind::Sync,
                stmts: vec![Stmt::Assign {
                    lhs: LValue::Whole { signal: SignalId(12) },
                    rhs: Expr::Const(BitConst::from_u64(0, 4)),
                }],
            }),
            stmts: vec![Stmt::Assign {
                lhs: LValue::Whole { signal: SignalId(12) },
                rhs: Expr::Signal {
                    id: SignalId(4),
                    width: 4,
                },
            }],
        }],
    };

    let design = IrDesign {
        schema_version: IR_SCHEMA_VERSION,
        top_modules: vec![ModuleId(0)],
        modules: vec![m],
        module_locs: Default::default(),
        module_timing: Default::default(),
        module_debug: Default::default(),
    };
    assert_eq!(verify_design(&design), Ok(()));

    let fir = emit_firrtl(&design, &FirrtlOptions::default()).expect("emit firrtl");
    // comb_full assigned unconditionally in both branches -> invalidate; comb_mix conditional in else -> zero-init
    assert!(fir.contains("    invalidate comb_full\n"), "{fir}");
    assert!(fir.contains("    connect comb_mix, UInt<4>(0)\n"), "{fir}");
    // Sync reset emits when/else inside seq emission
    assert!(
        fir.contains("    when rst :\n      connect r_sync, UInt<4>(0)\n    else :\n      connect r_sync, x\n"),
        "{fir}"
    );
    // Exact balanced cat(...) structures for Repeat counts 1, 2, 3, 5
    assert!(fir.contains("    connect rep1, x\n"), "{fir}");
    assert!(fir.contains("    connect rep2, cat(x, x)\n"), "{fir}");
    assert!(fir.contains("    connect rep3, cat(x, cat(x, x))\n"), "{fir}");
    assert!(
        fir.contains("    connect rep5, cat(cat(x, x), cat(x, cat(x, x)))\n"),
        "{fir}"
    );
}

#[test]
fn firrtl_simplifications_else_when_1bit_case_dead_shl_and_full_case_comb() {
    let m = IrModule {
        id: ModuleId(0),
        name: "FirSimp".into(),
        source_name: "FirSimp".into(),
        is_top: true,
        ports: vec![
            port(0, "a", PortDir::Input),
            port(1, "sh", PortDir::Input),
            port(2, "sel", PortDir::Input),
            port(3, "bit", PortDir::Input),
            port(4, "sh_out", PortDir::Output),
            port(5, "if_out", PortDir::Output),
            port(6, "case_out", PortDir::Output),
        ],
        interfaces: vec![],
        signals: vec![
            sig(0, "a", SignalKind::PortInput, HwType::Bits { width: 8 }),
            sig(1, "sh", SignalKind::PortInput, HwType::Bits { width: 2 }),
            sig(2, "sel", SignalKind::PortInput, HwType::Bits { width: 2 }),
            sig(3, "bit", SignalKind::PortInput, HwType::Bits { width: 1 }),
            sig(4, "sh_out", SignalKind::PortOutput, HwType::Bits { width: 8 }),
            sig(5, "if_out", SignalKind::PortOutput, HwType::Bits { width: 8 }),
            sig(6, "case_out", SignalKind::PortOutput, HwType::Bits { width: 8 }),
        ],
        instances: vec![],
        assigns: vec![
            // 2-bit shift of 8-bit signal: (1 << 2) <= 8 so dead geq guard omitted.
            IrAssign {
                lhs: LValue::Whole { signal: SignalId(4) },
                rhs: Expr::Binary {
                    op: BinaryOp::Shl,
                    lhs: Box::new(Expr::Signal {
                        id: SignalId(0),
                        width: 8,
                    }),
                    rhs: Box::new(Expr::Signal {
                        id: SignalId(1),
                        width: 2,
                    }),
                    width: 8,
                },
            },
        ],
        comb_blocks: vec![IrCombBlock {
            name: None,
            stmts: vec![
                // Nested if/else-if chain + 1-bit case.
                Stmt::If {
                    cond: Expr::Binary {
                        op: BinaryOp::Eq,
                        lhs: Box::new(Expr::Signal {
                            id: SignalId(2),
                            width: 2,
                        }),
                        rhs: Box::new(Expr::Const(BitConst::from_u64(0, 2))),
                        width: 1,
                    },
                    then_stmts: vec![Stmt::Assign {
                        lhs: LValue::Whole { signal: SignalId(5) },
                        rhs: Expr::Const(BitConst::from_u64(1, 8)),
                    }],
                    else_stmts: vec![Stmt::If {
                        cond: Expr::Binary {
                            op: BinaryOp::Eq,
                            lhs: Box::new(Expr::Signal {
                                id: SignalId(2),
                                width: 2,
                            }),
                            rhs: Box::new(Expr::Const(BitConst::from_u64(1, 2))),
                            width: 1,
                        },
                        then_stmts: vec![Stmt::Case {
                            scrutinee: Expr::Signal {
                                id: SignalId(3),
                                width: 1,
                            },
                            unique: true,
                            items: vec![CaseItem {
                                patterns: vec![BitConst::from_u64(1, 1)],
                                stmts: vec![Stmt::Assign {
                                    lhs: LValue::Whole { signal: SignalId(5) },
                                    rhs: Expr::Const(BitConst::from_u64(2, 8)),
                                }],
                            }],
                            default: vec![Stmt::Assign {
                                lhs: LValue::Whole { signal: SignalId(5) },
                                rhs: Expr::Const(BitConst::from_u64(3, 8)),
                            }],
                        }],
                        else_stmts: vec![Stmt::Assign {
                            lhs: LValue::Whole { signal: SignalId(5) },
                            rhs: Expr::Const(BitConst::from_u64(4, 8)),
                        }],
                    }],
                },
                // Full Case with default definitely assigning `case_out` skips redundant 0 init.
                Stmt::Case {
                    scrutinee: Expr::Signal {
                        id: SignalId(2),
                        width: 2,
                    },
                    unique: true,
                    items: vec![CaseItem {
                        patterns: vec![BitConst::from_u64(0, 2)],
                        stmts: vec![Stmt::Assign {
                            lhs: LValue::Whole { signal: SignalId(6) },
                            rhs: Expr::Signal {
                                id: SignalId(0),
                                width: 8,
                            },
                        }],
                    }],
                    default: vec![Stmt::Assign {
                        lhs: LValue::Whole { signal: SignalId(6) },
                        rhs: Expr::Const(BitConst::from_u64(9, 8)),
                    }],
                },
            ],
        }],
        implementation: Default::default(),
        properties: vec![],
        seq_blocks: vec![],
    };

    let mut design = IrDesign::new();
    design.top_modules = vec![ModuleId(0)];
    design.modules = vec![m];
    assert_eq!(verify_design(&design), Ok(()));

    let fir = emit_firrtl(&design, &FirrtlOptions::default()).expect("emit firrtl");
    assert!(fir.contains("connect sh_out, bits(dshl(a, sh), 7, 0)\n"), "{fir}");
    assert!(!fir.contains("geq(sh"), "{fir}");
    assert!(fir.contains("else when eq(sel, UInt<2>(1)) :\n"), "{fir}");
    assert!(fir.contains("when bit_ :\n"), "{fir}");
    assert!(fir.contains("invalidate if_out\n"), "{fir}");
    assert!(fir.contains("invalidate case_out\n"), "{fir}");
    assert!(!fir.contains("connect case_out, UInt<8>(0)"), "{fir}");
}

#[test]
fn firrtl_comments_info_locators_and_opt_out() {
    let mode_enum = HwType::Enum {
        name: "Mode".into(),
        width: 2,
        variants: vec![
            EnumVariant {
                name: "Idle".into(),
                value: 0,
            },
            EnumVariant {
                name: "Busy".into(),
                value: 1,
            },
        ],
    };
    let split_pair = HwType::Struct {
        name: "SplitPair".into(),
        fields: vec![
            StructField {
                name: "lo".into(),
                ty: HwType::Bits { width: 4 },
            },
            StructField {
                name: "hi".into(),
                ty: HwType::Bits { width: 4 },
            },
        ],
    };
    let opt_u4 = HwType::Union {
        name: "Option".into(),
        tag_width: 1,
        data_width: 4,
        variants: vec![
            UnionVariant {
                name: "Invalid".into(),
                tag: 0,
                payload: None,
            },
            UnionVariant {
                name: "Valid".into(),
                tag: 1,
                payload: Some(HwType::Bits { width: 4 }),
            },
        ],
    };

    let child = IrModule {
        id: ModuleId(1),
        name: "Child".into(),
        source_name: "Child".into(),
        is_top: false,
        ports: vec![port(0, "a", PortDir::Input), port(1, "y", PortDir::Output)],
        interfaces: vec![],
        signals: vec![
            sig(0, "a", SignalKind::PortInput, HwType::Bits { width: 4 }),
            sig(1, "y", SignalKind::PortOutput, HwType::Bits { width: 4 }),
        ],
        instances: vec![],
        assigns: vec![IrAssign {
            lhs: LValue::Whole {
                signal: SignalId(1),
            },
            rhs: Expr::Signal {
                id: SignalId(0),
                width: 4,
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
            port(1, "opt_in", PortDir::Input),
            port(2, "st", PortDir::Input),
            port(3, "out_bus", PortDir::Output),
            port(4, "out_opt", PortDir::Output),
            port(5, "out_mode", PortDir::Output),
        ],
        interfaces: vec![],
        signals: vec![
            sig(0, "clk", SignalKind::PortInput, HwType::Clock),
            sig(1, "opt_in", SignalKind::PortInput, opt_u4),
            sig(2, "st", SignalKind::PortInput, mode_enum.clone()),
            sig(3, "out_bus", SignalKind::PortOutput, HwType::Bits { width: 8 }),
            sig(4, "out_opt", SignalKind::PortOutput, HwType::Bits { width: 4 }),
            sig(5, "out_mode", SignalKind::PortOutput, mode_enum),
            sig(6, "split_w", SignalKind::Wire, split_pair),
            sig(7, "child_y", SignalKind::Wire, HwType::Bits { width: 4 }),
            sig(8, "child_a", SignalKind::Wire, HwType::Bits { width: 4 }),
        ],
        instances: vec![IrInstance {
            name: "u_child".into(),
            module: ModuleId(1),
            connections: vec![("a".into(), SignalId(8)), ("y".into(), SignalId(7))],
        }],
        assigns: vec![
            IrAssign {
                lhs: LValue::Whole {
                    signal: SignalId(8),
                },
                rhs: Expr::Slice {
                    operand: Box::new(Expr::Signal {
                        id: SignalId(1),
                        width: 5,
                    }),
                    hi: 4,
                    lo: 1,
                },
            },
            IrAssign {
                lhs: LValue::Slice {
                    signal: SignalId(6),
                    lo: 0,
                    width: 4,
                },
                rhs: Expr::Slice {
                    operand: Box::new(Expr::Signal {
                        id: SignalId(1),
                        width: 5,
                    }),
                    hi: 4,
                    lo: 1,
                },
            },
            IrAssign {
                lhs: LValue::Slice {
                    signal: SignalId(6),
                    lo: 4,
                    width: 4,
                },
                rhs: Expr::Signal {
                    id: SignalId(7),
                    width: 4,
                },
            },
            IrAssign {
                lhs: LValue::Whole {
                    signal: SignalId(3),
                },
                rhs: Expr::Signal {
                    id: SignalId(6),
                    width: 8,
                },
            },
        ],
        comb_blocks: vec![IrCombBlock {
            name: None,
            stmts: vec![
                Stmt::Case {
                    scrutinee: Expr::Slice {
                        operand: Box::new(Expr::Signal {
                            id: SignalId(1),
                            width: 5,
                        }),
                        hi: 0,
                        lo: 0,
                    },
                    unique: true,
                    items: vec![CaseItem {
                        patterns: vec![BitConst::from_u64(1, 1)],
                        stmts: vec![Stmt::Assign {
                            lhs: LValue::Whole {
                                signal: SignalId(4),
                            },
                            rhs: Expr::Slice {
                                operand: Box::new(Expr::Signal {
                                    id: SignalId(1),
                                    width: 5,
                                }),
                                hi: 4,
                                lo: 1,
                            },
                        }],
                    }],
                    default: vec![Stmt::Assign {
                        lhs: LValue::Whole {
                            signal: SignalId(4),
                        },
                        rhs: Expr::Const(BitConst::from_u64(0, 4)),
                    }],
                },
                Stmt::Case {
                    scrutinee: Expr::Signal {
                        id: SignalId(2),
                        width: 2,
                    },
                    unique: false,
                    items: vec![
                        CaseItem {
                            patterns: vec![BitConst::from_u64(0, 2)],
                            stmts: vec![Stmt::Assign {
                                lhs: LValue::Whole {
                                    signal: SignalId(5),
                                },
                                rhs: Expr::Const(BitConst::from_u64(0, 2)),
                            }],
                        },
                        CaseItem {
                            patterns: vec![BitConst::from_u64(1, 2)],
                            stmts: vec![Stmt::Assign {
                                lhs: LValue::Whole {
                                    signal: SignalId(5),
                                },
                                rhs: Expr::Const(BitConst::from_u64(1, 2)),
                            }],
                        },
                    ],
                    default: vec![Stmt::Assign {
                        lhs: LValue::Whole {
                            signal: SignalId(5),
                        },
                        rhs: Expr::Const(BitConst::from_u64(0, 2)),
                    }],
                },
            ],
        }],
        seq_blocks: vec![],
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
            line: 20,
            col: 1,
        },
    );
    let mut dbg = IrModuleDebug::default();
    dbg.signal_locs.insert(
        SignalId(1),
        IrLoc {
            file: "top.neo".into(),
            line: 21,
            col: 3,
        },
    );
    dbg.signal_notes.insert(SignalId(6), "packed pair".into());
    dbg.instance_locs.insert(
        "u_child".into(),
        IrLoc {
            file: "top.neo".into(),
            line: 25,
            col: 5,
        },
    );
    dbg.comb_locs.insert(
        0,
        IrLoc {
            file: "top.neo".into(),
            line: 28,
            col: 5,
        },
    );
    design.module_debug.insert(ModuleId(0), dbg);
    assert_eq!(verify_design(&design), Ok(()));

    let fir = emit_firrtl(&design, &FirrtlOptions::default()).expect("emit firrtl with comments");
    // Info locators MUST appear before inline comments on FIRRTL lines.
    assert!(fir.contains("input opt_in : UInt<5> @[top.neo 21:3] ; Option(Bits(4))"), "{fir}");
    assert!(fir.contains("inst u_child of Child @[top.neo 25:5]"), "{fir}");
    assert!(fir.contains("; SplitPair { lo[3:0], hi[7:4] }; packed pair"), "{fir}");
    assert!(
        fir.contains("; reassemble split_w from 2 split slices"),
        "{fir}"
    );
    assert!(fir.contains("@[top.neo 28:5] ; Option::Valid"), "{fir}");
    assert!(fir.contains("else : ; Option::Invalid"), "{fir}");
    assert!(fir.contains("; Mode::Idle"), "{fir}");
    assert!(fir.contains("; Mode::Busy"), "{fir}");

    let fir_plain = emit_firrtl(&design, &FirrtlOptions { emit_comments: false })
        .expect("emit firrtl without comments");
    assert!(!fir_plain.contains(" ; "), "{fir_plain}");
    assert!(!fir_plain.contains("@["), "{fir_plain}");
}
