use neo_ir::*;

use crate::{SvOptions, emit_rohd_stubs, emit_sv};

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
fn sv_comb_only_no_clock_and_zero_width_elision() {
    let m = IrModule {
        id: ModuleId(0),
        name: "ZeroElide".into(),
        source_name: "ZeroElide".into(),
        is_top: true,
        ports: vec![
            port(1, "empty_in", PortDir::Input, false),
            port(2, "a", PortDir::Input, false),
            port(3, "empty_out", PortDir::Output, false),
            port(4, "y", PortDir::Output, false),
            port(6, "wide_c", PortDir::Output, false),
        ],
        interfaces: vec![],
        signals: vec![
            sig(1, "empty_in", SignalKind::PortInput, HwType::Bits { width: 0 }),
            sig(2, "a", SignalKind::PortInput, HwType::Bits { width: 8 }),
            sig(3, "empty_out", SignalKind::PortOutput, HwType::Bits { width: 0 }),
            sig(4, "y", SignalKind::PortOutput, HwType::Bits { width: 8 }),
            sig(5, "zero_wire", SignalKind::Wire, HwType::Bits { width: 0 }),
            sig(6, "wide_c", SignalKind::PortOutput, HwType::Bits { width: 32 }),
        ],
        instances: vec![],
        assigns: vec![
            IrAssign {
                lhs: LValue::Whole { signal: SignalId(3) },
                rhs: Expr::Signal {
                    id: SignalId(1),
                    width: 0,
                },
            },
            IrAssign {
                lhs: LValue::Whole { signal: SignalId(4) },
                rhs: Expr::Concat {
                    parts: vec![
                        Expr::Signal {
                            id: SignalId(1),
                            width: 0,
                        },
                        Expr::Signal {
                            id: SignalId(2),
                            width: 8,
                        },
                    ],
                    width: 8,
                },
            },
            IrAssign {
                lhs: LValue::Whole { signal: SignalId(6) },
                rhs: Expr::Const(BitConst::from_u64(0xdead_beef, 32)),
            },
        ],
        comb_blocks: vec![],
        seq_blocks: vec![],
    };
    let design = IrDesign {
        schema_version: IR_SCHEMA_VERSION,
        top_modules: vec![ModuleId(0)],
        modules: vec![m],
    };
    assert_eq!(verify_design(&design), Ok(()));

    let sv = emit_sv(&design, &SvOptions::default());
    assert!(!sv.contains("__defaultClock"), "{sv}");
    assert!(!sv.contains("empty_in"), "{sv}");
    assert!(!sv.contains("empty_out"), "{sv}");
    assert!(!sv.contains("zero_wire"), "{sv}");
    assert!(sv.contains("assign y = a;"), "{sv}");
    assert!(sv.contains("assign wide_c = 32'hdeadbeef;"), "{sv}");

    let stub = emit_rohd_stubs(&design);
    assert!(!stub.contains("__defaultClock"), "{stub}");
    assert!(!stub.contains("defaultClock"), "{stub}");
    assert!(stub.contains("required Logic a,"), "{stub}");
    assert!(stub.contains("addInput('a', a, width: 8);"), "{stub}");
    assert!(stub.contains("addOutput('y', width: 8);"), "{stub}");
}

#[test]
fn sv_hoisting_signed_ops_extends_select_and_blocks() {
    let m = IrModule {
        id: ModuleId(0),
        name: "AluSeq".into(),
        source_name: "AluSeq".into(),
        is_top: true,
        ports: vec![
            port(0, "__defaultClock", PortDir::Input, true),
            port(1, "a", PortDir::Input, false),
            port(2, "b", PortDir::Input, false),
            port(3, "sel", PortDir::Input, false),
            port(4, "slice_add", PortDir::Output, false),
            port(5, "ashr_out", PortDir::Output, false),
            port(6, "slt_out", PortDir::Output, false),
            port(7, "sext_out", PortDir::Output, false),
            port(8, "sext1_out", PortDir::Output, false),
            port(9, "sel_out", PortDir::Output, false),
            port(10, "comb_out", PortDir::Output, false),
            port(11, "reg_out", PortDir::Output, false),
        ],
        interfaces: vec![],
        signals: vec![
            sig(0, "__defaultClock", SignalKind::PortInput, HwType::Clock),
            sig(1, "a", SignalKind::PortInput, HwType::Int { width: 8 }),
            sig(2, "b", SignalKind::PortInput, HwType::Int { width: 8 }),
            sig(3, "sel", SignalKind::PortInput, HwType::Bits { width: 2 }),
            sig(4, "slice_add", SignalKind::PortOutput, HwType::Bits { width: 4 }),
            sig(5, "ashr_out", SignalKind::PortOutput, HwType::Int { width: 8 }),
            sig(6, "slt_out", SignalKind::PortOutput, HwType::Bits { width: 1 }),
            sig(7, "sext_out", SignalKind::PortOutput, HwType::Int { width: 12 }),
            sig(8, "sext1_out", SignalKind::PortOutput, HwType::Int { width: 4 }),
            sig(9, "sel_out", SignalKind::PortOutput, HwType::Int { width: 8 }),
            sig(10, "comb_out", SignalKind::PortOutput, HwType::Int { width: 8 }),
            sig(11, "reg_out", SignalKind::PortOutput, HwType::Int { width: 8 }),
            sig(12, "r", SignalKind::Reg, HwType::Int { width: 8 }),
        ],
        instances: vec![],
        assigns: vec![
            // Slice of (a + b) MUST hoist (a + b) to a temp wire!
            IrAssign {
                lhs: LValue::Whole { signal: SignalId(4) },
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
            },
            // AShr
            IrAssign {
                lhs: LValue::Whole { signal: SignalId(5) },
                rhs: Expr::Binary {
                    op: BinaryOp::AShr,
                    lhs: Box::new(Expr::Signal { id: SignalId(1), width: 8 }),
                    rhs: Box::new(Expr::Signal { id: SignalId(3), width: 2 }),
                    width: 8,
                },
            },
            // Signed comparison
            IrAssign {
                lhs: LValue::Whole { signal: SignalId(6) },
                rhs: Expr::Binary {
                    op: BinaryOp::SLt,
                    lhs: Box::new(Expr::Signal { id: SignalId(1), width: 8 }),
                    rhs: Box::new(Expr::Signal { id: SignalId(2), width: 8 }),
                    width: 1,
                },
            },
            // SignExtend 8 -> 12
            IrAssign {
                lhs: LValue::Whole { signal: SignalId(7) },
                rhs: Expr::SignExtend {
                    operand: Box::new(Expr::Signal { id: SignalId(1), width: 8 }),
                    width: 12,
                },
            },
            // SignExtend 1 -> 4
            IrAssign {
                lhs: LValue::Whole { signal: SignalId(8) },
                rhs: Expr::SignExtend {
                    operand: Box::new(Expr::Slice {
                        operand: Box::new(Expr::Signal { id: SignalId(3), width: 2 }),
                        hi: 0,
                        lo: 0,
                    }),
                    width: 4,
                },
            },
            // Select
            IrAssign {
                lhs: LValue::Whole { signal: SignalId(9) },
                rhs: Expr::Select {
                    index: Box::new(Expr::Signal { id: SignalId(3), width: 2 }),
                    elements: vec![
                        Expr::Signal { id: SignalId(1), width: 8 },
                        Expr::Signal { id: SignalId(2), width: 8 },
                        Expr::Const(BitConst::from_u64(42, 8)),
                    ],
                    default_zero: true,
                    width: 8,
                },
            },
            IrAssign {
                lhs: LValue::Whole { signal: SignalId(11) },
                rhs: Expr::Signal {
                    id: SignalId(12),
                    width: 8,
                },
            },
        ],
        comb_blocks: vec![IrCombBlock {
            name: Some("c0".into()),
            stmts: vec![Stmt::Case {
                scrutinee: Expr::Signal {
                    id: SignalId(3),
                    width: 2,
                },
                unique: true,
                items: vec![CaseItem {
                    patterns: vec![BitConst::from_u64(0, 2)],
                    stmts: vec![Stmt::Assign {
                        lhs: LValue::Whole { signal: SignalId(10) },
                        rhs: Expr::Signal {
                            id: SignalId(1),
                            width: 8,
                        },
                    }],
                }],
                default: vec![Stmt::Assign {
                    lhs: LValue::Whole { signal: SignalId(10) },
                    rhs: Expr::Signal {
                        id: SignalId(2),
                        width: 8,
                    },
                }],
            }],
        }],
        seq_blocks: vec![IrSeqBlock {
            name: Some("s0".into()),
            clock: SignalId(0),
            edge: ClockEdge::Posedge,
            stmts: vec![Stmt::If {
                cond: Expr::Slice {
                    operand: Box::new(Expr::Signal {
                        id: SignalId(3),
                        width: 2,
                    }),
                    hi: 0,
                    lo: 0,
                },
                then_stmts: vec![Stmt::Assign {
                    lhs: LValue::Whole { signal: SignalId(12) },
                    rhs: Expr::Binary {
                        op: BinaryOp::Add,
                        lhs: Box::new(Expr::Signal {
                            id: SignalId(12),
                            width: 8,
                        }),
                        rhs: Box::new(Expr::Const(BitConst::from_u64(1, 8))),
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

    let sv = emit_sv(&design, &SvOptions::default());
    assert!(sv.contains("input logic __defaultClock,"), "{sv}");
    assert!(sv.contains("logic [7:0] _t0;"), "{sv}");
    assert!(sv.contains("assign _t0 = (a + b);"), "{sv}");
    assert!(sv.contains("assign slice_add = _t0[3:0];"), "{sv}");
    assert!(sv.contains("($signed(a) >>> sel)"), "{sv}");
    assert!(sv.contains("($signed(a) < $signed(b))"), "{sv}");
    assert!(sv.contains("{{4{a[7]}}, a}"), "{sv}");
    assert!(sv.contains("{4{sel[0]}}"), "{sv}");
    assert!(sv.contains("unique case (sel)"), "{sv}");
    assert!(sv.contains("default: _sel1 = 8'd0;"), "{sv}");
    assert!(sv.contains("always_ff @(posedge __defaultClock) begin"), "{sv}");
    assert!(sv.contains("r <= (r + 8'b00000001);"), "{sv}");

    let stub = emit_rohd_stubs(&design);
    assert!(stub.contains("required Logic defaultClock,"), "{stub}");
    assert!(
        stub.contains("addInput('__defaultClock', defaultClock, width: 1);"),
        "{stub}"
    );
}

#[test]
fn sv_custom_clock_sequential_and_rohd_stub() {
    let m = IrModule {
        id: ModuleId(0),
        name: "CustomClkReg".into(),
        source_name: "CustomClkReg".into(),
        is_top: true,
        ports: vec![
            port(0, "clk", PortDir::Input, false),
            port(1, "d", PortDir::Input, false),
            port(2, "q", PortDir::Output, false),
        ],
        interfaces: vec![],
        signals: vec![
            sig(0, "clk", SignalKind::PortInput, HwType::Clock),
            sig(1, "d", SignalKind::PortInput, HwType::Bits { width: 8 }),
            sig(2, "q", SignalKind::PortOutput, HwType::Bits { width: 8 }),
            sig(3, "q_reg", SignalKind::Reg, HwType::Bits { width: 8 }),
        ],
        instances: vec![],
        assigns: vec![IrAssign {
            lhs: LValue::Whole { signal: SignalId(2) },
            rhs: Expr::Signal {
                id: SignalId(3),
                width: 8,
            },
        }],
        comb_blocks: vec![],
        seq_blocks: vec![IrSeqBlock {
            name: None,
            clock: SignalId(0),
            edge: ClockEdge::Posedge,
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
    };
    assert_eq!(verify_design(&design), Ok(()));

    let sv = emit_sv(&design, &SvOptions::default());
    assert!(sv.contains("input logic clk,"), "{sv}");
    assert!(!sv.contains("__defaultClock"), "{sv}");
    assert!(sv.contains("always_ff @(posedge clk) begin"), "{sv}");
    assert!(sv.contains("q_reg <= d;"), "{sv}");

    let stub = emit_rohd_stubs(&design);
    assert!(stub.contains("required Logic clk,"), "{stub}");
    assert!(stub.contains("addInput('clk', clk, width: 1);"), "{stub}");
    assert!(!stub.contains("__defaultClock"), "{stub}");
}

#[test]
fn sv_comb_instances_and_rohd_stubs_without_clock() {
    let pkt_ty = HwType::Struct {
        name: "Packet".into(),
        fields: vec![
            StructField {
                name: "valid".into(),
                ty: HwType::Bits { width: 1 },
            },
            StructField {
                name: "payload".into(),
                ty: HwType::Bits { width: 8 },
            },
        ],
    };
    let child = IrModule {
        id: ModuleId(1),
        name: "Leaf".into(),
        source_name: "Leaf".into(),
        is_top: false,
        ports: vec![
            port(1, "x", PortDir::Input, false),
            port(2, "y", PortDir::Output, false),
        ],
        interfaces: vec![],
        signals: vec![
            sig(1, "x", SignalKind::PortInput, pkt_ty.clone()),
            sig(2, "y", SignalKind::PortOutput, pkt_ty.clone()),
        ],
        instances: vec![],
        assigns: vec![IrAssign {
            lhs: LValue::Whole { signal: SignalId(2) },
            rhs: Expr::Signal {
                id: SignalId(1),
                width: 9,
            },
        }],
        comb_blocks: vec![],
        seq_blocks: vec![],
    };
    let top = IrModule {
        id: ModuleId(0),
        name: "Top_Wrap".into(),
        source_name: "Top".into(),
        is_top: true,
        ports: vec![
            port(1, "pkt_in", PortDir::Input, false),
            port(2, "pkt_out", PortDir::Output, false),
        ],
        interfaces: vec![],
        signals: vec![
            sig(1, "pkt_in", SignalKind::PortInput, pkt_ty.clone()),
            sig(2, "pkt_out", SignalKind::PortOutput, pkt_ty.clone()),
        ],
        instances: vec![IrInstance {
            name: "u_leaf".into(),
            module: ModuleId(1),
            connections: vec![
                ("x".into(), SignalId(1)),
                ("y".into(), SignalId(2)),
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

    let sv = emit_sv(&design, &SvOptions::default());
    assert!(!sv.contains("__defaultClock"), "{sv}");
    assert!(sv.contains("Leaf u_leaf ("), "{sv}");
    assert!(sv.contains(".x(pkt_in),"), "{sv}");
    assert!(sv.contains(".y(pkt_out)"), "{sv}");

    let stub = emit_rohd_stubs(&design);
    assert!(!stub.contains("__defaultClock"), "{stub}");
    assert!(!stub.contains("defaultClock"), "{stub}");
    assert!(stub.contains("class TopWrap extends ExternalSystemVerilogModule"), "{stub}");
    assert!(stub.contains("definitionName: 'Top_Wrap'"), "{stub}");
    assert!(stub.contains("addInput('pkt_in', pktIn, width: 9);"), "{stub}");
    assert!(stub.contains("addOutput('pkt_out', width: 9);"), "{stub}");
    assert!(stub.contains("Logic get pktOut => output('pkt_out');"), "{stub}");
    assert!(stub.contains("static Logic packPacket"), "{stub}");
    assert!(stub.contains("valid[0], payload[8:1]"), "{stub}");
    // Child is not top, so it should not appear as a stub class
    assert!(!stub.contains("class Leaf"), "{stub}");
}

#[test]
fn sv_unions_arrays_ternary_repeat_and_comb_hoist() {
    let opt_ty = HwType::Union {
        name: "Opt8".into(),
        tag_width: 1,
        data_width: 8,
        variants: vec![
            UnionVariant {
                name: "Invalid".into(),
                tag: 0,
                payload: None,
            },
            UnionVariant {
                name: "Valid".into(),
                tag: 1,
                payload: Some(HwType::Bits { width: 8 }),
            },
        ],
    };
    let arr_ty = HwType::Array {
        element: Box::new(HwType::Bits { width: 4 }),
        length: 3,
    };
    let m = IrModule {
        id: ModuleId(0),
        name: "AggTest".into(),
        source_name: "AggTest".into(),
        is_top: true,
        ports: vec![
            port(0, "opt_in", PortDir::Input, false),
            port(1, "arr_in", PortDir::Input, false),
            port(2, "out_mux", PortDir::Output, false),
            port(3, "out_comb", PortDir::Output, false),
            port(4, "out_rep", PortDir::Output, false),
        ],
        interfaces: vec![],
        signals: vec![
            sig(0, "opt_in", SignalKind::PortInput, opt_ty),
            sig(1, "arr_in", SignalKind::PortInput, arr_ty),
            sig(2, "out_mux", SignalKind::PortOutput, HwType::Bits { width: 8 }),
            sig(3, "out_comb", SignalKind::PortOutput, HwType::Bits { width: 4 }),
            sig(4, "out_rep", SignalKind::PortOutput, HwType::Bits { width: 12 }),
        ],
        instances: vec![],
        assigns: vec![
            // Ternary (Mux) unpacking Union tag [0] and payload [8:1]
            IrAssign {
                lhs: LValue::Whole { signal: SignalId(2) },
                rhs: Expr::Mux {
                    cond: Box::new(Expr::Slice {
                        operand: Box::new(Expr::Signal { id: SignalId(0), width: 9 }),
                        hi: 0,
                        lo: 0,
                    }),
                    then_val: Box::new(Expr::Slice {
                        operand: Box::new(Expr::Signal { id: SignalId(0), width: 9 }),
                        hi: 8,
                        lo: 1,
                    }),
                    else_val: Box::new(Expr::ZeroExtend {
                        operand: Box::new(Expr::Slice {
                            operand: Box::new(Expr::Signal { id: SignalId(1), width: 12 }),
                            hi: 3,
                            lo: 0,
                        }),
                        width: 8,
                    }),
                    width: 8,
                },
            },
            // Repeat 3x 4-bit element
            IrAssign {
                lhs: LValue::Whole { signal: SignalId(4) },
                rhs: Expr::Repeat {
                    operand: Box::new(Expr::Slice {
                        operand: Box::new(Expr::Signal { id: SignalId(1), width: 12 }),
                        hi: 7,
                        lo: 4,
                    }),
                    count: 3,
                    width: 12,
                },
            },
        ],
        comb_blocks: vec![IrCombBlock {
            name: None,
            stmts: vec![Stmt::Assign {
                lhs: LValue::Whole { signal: SignalId(3) },
                // Slice of arithmetic inside comb block must hoist cleanly with init
                rhs: Expr::Slice {
                    operand: Box::new(Expr::Binary {
                        op: BinaryOp::Add,
                        lhs: Box::new(Expr::Slice {
                            operand: Box::new(Expr::Signal { id: SignalId(0), width: 9 }),
                            hi: 8,
                            lo: 1,
                        }),
                        rhs: Box::new(Expr::Const(BitConst::from_u64(5, 8))),
                        width: 8,
                    }),
                    hi: 3,
                    lo: 0,
                },
            }],
        }],
        seq_blocks: vec![],
    };
    let design = IrDesign {
        schema_version: IR_SCHEMA_VERSION,
        top_modules: vec![ModuleId(0)],
        modules: vec![m],
    };
    assert_eq!(verify_design(&design), Ok(()));

    let sv = emit_sv(&design, &SvOptions::default());
    assert!(sv.contains("input logic [8:0] opt_in,"), "{sv}");
    assert!(sv.contains("input logic [11:0] arr_in,"), "{sv}");
    assert!(sv.contains("(opt_in[0] ? opt_in[8:1] : {4'd0, arr_in[3:0]})"), "{sv}");
    assert!(sv.contains("{3{arr_in[7:4]}}"), "{sv}");
    assert!(sv.contains("always_comb begin"), "{sv}");
    assert!(sv.contains("_t0 = 8'd0;"), "{sv}");
    assert!(sv.contains("out_comb = _t0[3:0];"), "{sv}");

    let stub = emit_rohd_stubs(&design);
    assert!(stub.contains("Union Opt8 [tag[0], data[8:1]]"), "{stub}");
    assert!(stub.contains("Array(Bits(4), 3)"), "{stub}");
}
