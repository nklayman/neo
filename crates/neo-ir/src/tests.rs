use crate::*;

fn make_simple_module(id: u32, name: &str) -> IrModule {
    let clk = SignalId(0);
    let a = SignalId(1);
    let b = SignalId(2);
    let out = SignalId(3);
    IrModule {
        id: ModuleId(id),
        name: name.to_string(),
        source_name: name.to_string(),
        is_top: true,
        ports: vec![
            IrPort {
                signal: clk,
                name: "__defaultClock".to_string(),
                dir: PortDir::Input,
                is_default_clock: true,
            },
            IrPort {
                signal: a,
                name: "a".to_string(),
                dir: PortDir::Input,
                is_default_clock: false,
            },
            IrPort {
                signal: b,
                name: "b".to_string(),
                dir: PortDir::Input,
                is_default_clock: false,
            },
            IrPort {
                signal: out,
                name: "out".to_string(),
                dir: PortDir::Output,
                is_default_clock: false,
            },
        ],
        interfaces: vec![],
        signals: vec![
            IrSignal {
                id: clk,
                name: "__defaultClock".to_string(),
                kind: SignalKind::PortInput,
                width: 1,
                hw_type: HwType::Clock,
            },
            IrSignal {
                id: a,
                name: "a".to_string(),
                kind: SignalKind::PortInput,
                width: 8,
                hw_type: HwType::Int { width: 8 },
            },
            IrSignal {
                id: b,
                name: "b".to_string(),
                kind: SignalKind::PortInput,
                width: 8,
                hw_type: HwType::Int { width: 8 },
            },
            IrSignal {
                id: out,
                name: "out".to_string(),
                kind: SignalKind::PortOutput,
                width: 8,
                hw_type: HwType::Int { width: 8 },
            },
        ],
        instances: vec![],
        assigns: vec![IrAssign {
            lhs: LValue::Whole { signal: out },
            rhs: Expr::Binary {
                op: BinaryOp::Add,
                lhs: Box::new(Expr::Signal { id: a, width: 8 }),
                rhs: Box::new(Expr::Signal { id: b, width: 8 }),
                width: 8,
            },
        }],
        comb_blocks: vec![],
        seq_blocks: vec![],
    }
}

#[test]
fn hw_type_packing_layouts() {
    let st = HwType::Struct {
        name: "Packet".into(),
        fields: vec![
            StructField {
                name: "valid".into(),
                ty: HwType::Bits { width: 1 },
            },
            StructField {
                name: "empty".into(),
                ty: HwType::Bits { width: 0 },
            },
            StructField {
                name: "data".into(),
                ty: HwType::Int { width: 16 },
            },
        ],
    };
    assert_eq!(st.width(), 17);
    assert_eq!(
        st.struct_field_range("valid"),
        Some((0, 1, &HwType::Bits { width: 1 }))
    );
    assert_eq!(
        st.struct_field_range("empty"),
        Some((1, 0, &HwType::Bits { width: 0 }))
    );
    assert_eq!(
        st.struct_field_range("data"),
        Some((1, 16, &HwType::Int { width: 16 }))
    );
    assert_eq!(st.struct_field_range("missing"), None);

    let tup = HwType::Tuple {
        elements: vec![HwType::Bits { width: 4 }, HwType::Int { width: 12 }],
    };
    assert_eq!(tup.width(), 16);
    assert_eq!(tup.tuple_elem_range(0), Some((0, 4, &HwType::Bits { width: 4 })));
    assert_eq!(tup.tuple_elem_range(1), Some((4, 12, &HwType::Int { width: 12 })));
    assert_eq!(tup.tuple_elem_range(2), None);

    let arr = HwType::Array {
        element: Box::new(HwType::Bits { width: 8 }),
        length: 4,
    };
    assert_eq!(arr.width(), 32);
    assert_eq!(arr.array_elem_range(0), Some((0, 8, &HwType::Bits { width: 8 })));
    assert_eq!(arr.array_elem_range(3), Some((24, 8, &HwType::Bits { width: 8 })));
    assert_eq!(arr.array_elem_range(4), None);

    let opt = HwType::Union {
        name: "Option_Bits8".into(),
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
    assert_eq!(opt.width(), 9);
    assert_eq!(opt.union_tag_range(), Some((0, 1)));
    assert_eq!(opt.union_variant_range("Invalid"), Some((0, 1, 0, None)));
    assert_eq!(
        opt.union_variant_range("Valid"),
        Some((1, 1, 8, Some(&HwType::Bits { width: 8 })))
    );
}

#[test]
fn bit_const_helpers() {
    let c = BitConst::from_u64(0b10110, 8);
    assert_eq!(c.width, 8);
    assert_eq!(c.bits, "00010110");
    assert_eq!(c.as_u64(), Some(0b10110));

    let big = BitConst::from_u128(1u128 << 100, 128);
    assert_eq!(big.as_u128(), Some(1u128 << 100));
    assert_eq!(big.as_u64(), None);

    let z = BitConst::zero(0);
    assert_eq!(z.bits, "");
    assert_eq!(z.as_u64(), Some(0));

    let parsed = BitConst::from_bit_str("1010").unwrap();
    assert_eq!(parsed.width, 4);
    assert_eq!(parsed.bits, "1010");
    assert_eq!(parsed.as_u64(), Some(0b1010));

    // Strictly two-state: reject x/X/z/Z and any non-binary chars.
    assert!(BitConst::from_bit_str("10xz").is_err());
    assert!(BitConst::from_bit_str("10Xz").is_err());
    assert!(BitConst::from_bit_str("0x").is_err());
    assert!(BitConst::from_bit_str("1Z").is_err());
    assert!(BitConst::from_bit_str("012").is_err());
}

#[test]
fn verifier_allows_comb_only_module_without_clock_port() {
    let a = SignalId(0);
    let b = SignalId(1);
    let out = SignalId(2);
    let m = IrModule {
        id: ModuleId(0),
        name: "CombAdder".into(),
        source_name: "CombAdder".into(),
        is_top: true,
        ports: vec![
            IrPort {
                signal: a,
                name: "a".into(),
                dir: PortDir::Input,
                is_default_clock: false,
            },
            IrPort {
                signal: b,
                name: "b".into(),
                dir: PortDir::Input,
                is_default_clock: false,
            },
            IrPort {
                signal: out,
                name: "out".into(),
                dir: PortDir::Output,
                is_default_clock: false,
            },
        ],
        interfaces: vec![],
        signals: vec![
            IrSignal {
                id: a,
                name: "a".into(),
                kind: SignalKind::PortInput,
                width: 8,
                hw_type: HwType::Int { width: 8 },
            },
            IrSignal {
                id: b,
                name: "b".into(),
                kind: SignalKind::PortInput,
                width: 8,
                hw_type: HwType::Int { width: 8 },
            },
            IrSignal {
                id: out,
                name: "out".into(),
                kind: SignalKind::PortOutput,
                width: 8,
                hw_type: HwType::Int { width: 8 },
            },
        ],
        instances: vec![],
        assigns: vec![IrAssign {
            lhs: LValue::Whole { signal: out },
            rhs: Expr::Binary {
                op: BinaryOp::Add,
                lhs: Box::new(Expr::Signal { id: a, width: 8 }),
                rhs: Box::new(Expr::Signal { id: b, width: 8 }),
                width: 8,
            },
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
}

#[test]
fn verifier_rejects_four_state_bit_const_and_invalid_seq_clocks() {
    let mut m = make_simple_module(0, "InvalidConstAndClock");
    m.signals.push(IrSignal {
        id: SignalId(20),
        name: "bit_in".into(),
        kind: SignalKind::PortInput,
        width: 1,
        hw_type: HwType::Bits { width: 1 },
    });
    m.ports.push(IrPort {
        signal: SignalId(20),
        name: "bit_in".into(),
        dir: PortDir::Input,
        is_default_clock: false,
    });
    m.signals.push(IrSignal {
        id: SignalId(21),
        name: "w_const".into(),
        kind: SignalKind::Wire,
        width: 4,
        hw_type: HwType::Bits { width: 4 },
    });
    m.signals.push(IrSignal {
        id: SignalId(22),
        name: "r0".into(),
        kind: SignalKind::Reg,
        width: 8,
        hw_type: HwType::Bits { width: 8 },
    });
    m.signals.push(IrSignal {
        id: SignalId(23),
        name: "r1".into(),
        kind: SignalKind::Reg,
        width: 8,
        hw_type: HwType::Bits { width: 8 },
    });
    // Manually constructed 4-state BitConst in Expr::Const (with 'x')
    m.assigns.push(IrAssign {
        lhs: LValue::Whole {
            signal: SignalId(21),
        },
        rhs: Expr::Const(BitConst {
            width: 4,
            bits: "10x1".into(),
        }),
    });
    // Manually constructed 4-state BitConst in Stmt::Case pattern (with 'z')
    m.comb_blocks.push(IrCombBlock {
        name: None,
        stmts: vec![Stmt::Case {
            scrutinee: Expr::Signal {
                id: SignalId(21),
                width: 4,
            },
            unique: true,
            items: vec![CaseItem {
                patterns: vec![BitConst {
                    width: 4,
                    bits: "10z0".into(),
                }],
                stmts: vec![],
            }],
            default: vec![],
        }],
    });
    // Seq block with non-clock Bits(1) signal
    m.seq_blocks.push(IrSeqBlock {
        name: Some("bad_clk_type".into()),
        clock: SignalId(20),
        edge: ClockEdge::Posedge,
        stmts: vec![Stmt::Assign {
            lhs: LValue::Whole {
                signal: SignalId(22),
            },
            rhs: Expr::Signal {
                id: SignalId(1),
                width: 8,
            },
        }],
    });
    // Seq block with unknown clock SignalId
    m.seq_blocks.push(IrSeqBlock {
        name: Some("missing_clk".into()),
        clock: SignalId(999),
        edge: ClockEdge::Posedge,
        stmts: vec![Stmt::Assign {
            lhs: LValue::Whole {
                signal: SignalId(23),
            },
            rhs: Expr::Signal {
                id: SignalId(2),
                width: 8,
            },
        }],
    });

    let design = IrDesign {
        schema_version: IR_SCHEMA_VERSION,
        top_modules: vec![ModuleId(0)],
        modules: vec![m],
    };
    let errs = verify_design(&design).unwrap_err();
    let msgs: Vec<&str> = errs.iter().map(|e| e.message.as_str()).collect();
    assert!(
        msgs.iter().any(|s| s.contains("invalid non-binary character 'x'")),
        "{msgs:?}"
    );
    assert!(
        msgs.iter().any(|s| s.contains("invalid non-binary character 'z'")),
        "{msgs:?}"
    );
    assert!(
        msgs.iter().any(|s| s.contains("must have HwType::Clock")),
        "{msgs:?}"
    );
    assert!(
        msgs.iter().any(|s| s.contains("unknown clock SignalId(999)")),
        "{msgs:?}"
    );
}

#[test]
fn sanitize_ident_cases() {
    assert_eq!(sanitize_ident("foo_bar1"), "foo_bar1");
    assert_eq!(sanitize_ident("123abc"), "_123abc");
    assert_eq!(sanitize_ident("a.b-c$d"), "a_b_c_d");
    assert_eq!(sanitize_ident(""), "_ident");
    assert_eq!(sanitize_ident("module"), "module_");
    assert_eq!(sanitize_ident("wire"), "wire_");
    assert_eq!(sanitize_ident("circuit"), "circuit_");
    assert_eq!(sanitize_ident("UInt"), "UInt_");
}

#[test]
fn json_roundtrip_and_valid_design() {
    let mut design = IrDesign::new();
    design.top_modules.push(ModuleId(0));
    design.modules.push(make_simple_module(0, "Adder"));

    assert_eq!(verify_design(&design), Ok(()));

    let json = design.to_json_pretty().expect("serialize");
    let decoded = IrDesign::from_json(&json).expect("deserialize");
    assert_eq!(design, decoded);
    assert_eq!(verify_design(&decoded), Ok(()));
}

#[test]
fn verifier_allows_disjoint_slice_assigns() {
    let mut m = make_simple_module(0, "Slices");
    m.assigns = vec![
        IrAssign {
            lhs: LValue::Slice {
                signal: SignalId(3),
                lo: 0,
                width: 4,
            },
            rhs: Expr::Slice {
                operand: Box::new(Expr::Signal {
                    id: SignalId(1),
                    width: 8,
                }),
                hi: 3,
                lo: 0,
            },
        },
        IrAssign {
            lhs: LValue::Slice {
                signal: SignalId(3),
                lo: 4,
                width: 4,
            },
            rhs: Expr::Slice {
                operand: Box::new(Expr::Signal {
                    id: SignalId(2),
                    width: 8,
                }),
                hi: 7,
                lo: 4,
            },
        },
    ];
    let design = IrDesign {
        schema_version: IR_SCHEMA_VERSION,
        top_modules: vec![ModuleId(0)],
        modules: vec![m],
    };
    assert_eq!(verify_design(&design), Ok(()));
}

#[test]
fn verifier_catches_errors() {
    // 1. Bad schema version + unknown top_module
    let mut design = IrDesign {
        schema_version: 99,
        top_modules: vec![ModuleId(42)],
        modules: vec![],
    };
    let errs = verify_design(&design).unwrap_err();
    assert!(errs.iter().any(|e| e.message.contains("schema_version")));
    assert!(errs.iter().any(|e| e.message.contains("unknown ModuleId(42)")));

    // 2. Overlapping assign drivers + driving PortInput + bad slice + bad Select + bad Case
    let mut m = make_simple_module(0, "Broken");
    // Signal width mismatch with hw_type
    m.signals.push(IrSignal {
        id: SignalId(10),
        name: "bad_w".into(),
        kind: SignalKind::Wire,
        width: 4,
        hw_type: HwType::Bits { width: 8 },
    });
    // Register driven by assign (illegal) and driven in two clock domains
    m.signals.push(IrSignal {
        id: SignalId(11),
        name: "r".into(),
        kind: SignalKind::Reg,
        width: 8,
        hw_type: HwType::Bits { width: 8 },
    });
    m.signals.push(IrSignal {
        id: SignalId(12),
        name: "clk2".into(),
        kind: SignalKind::PortInput,
        width: 1,
        hw_type: HwType::Clock,
    });
    m.ports.push(IrPort {
        signal: SignalId(12),
        name: "clk2".into(),
        dir: PortDir::Input,
        is_default_clock: false,
    });

    // Overlapping assigns to out (SignalId(3))
    m.assigns.push(IrAssign {
        lhs: LValue::Slice {
            signal: SignalId(3),
            lo: 2,
            width: 4,
        },
        rhs: Expr::Const(BitConst::zero(4)),
    });
    // Driving PortInput a (SignalId(1))
    m.assigns.push(IrAssign {
        lhs: LValue::Whole {
            signal: SignalId(1),
        },
        rhs: Expr::Const(BitConst::zero(8)),
    });
    // Driving Reg in assign
    m.assigns.push(IrAssign {
        lhs: LValue::Whole {
            signal: SignalId(11),
        },
        rhs: Expr::Const(BitConst::zero(8)),
    });
    // Bad BitConst & bad Select (< 2 elements) & Slice out of bounds
    m.assigns.push(IrAssign {
        lhs: LValue::Slice {
            signal: SignalId(10),
            lo: 3,
            width: 4,
        },
        rhs: Expr::Select {
            index: Box::new(Expr::Const(BitConst {
                width: 2,
                bits: "0".into(), // wrong length
            })),
            elements: vec![Expr::Slice {
                operand: Box::new(Expr::Signal {
                    id: SignalId(1),
                    width: 8,
                }),
                hi: 9,
                lo: 6,
            }],
            default_zero: true,
            width: 4,
        },
    });

    // Case scrutinee width 0 in comb block
    m.comb_blocks.push(IrCombBlock {
        name: None,
        stmts: vec![Stmt::Case {
            scrutinee: Expr::Const(BitConst::zero(0)),
            unique: true,
            items: vec![],
            default: vec![],
        }],
    });

    // Reg driven in two different clock domains
    m.seq_blocks.push(IrSeqBlock {
        name: Some("s0".into()),
        clock: SignalId(0),
        edge: ClockEdge::Posedge,
        stmts: vec![Stmt::Assign {
            lhs: LValue::Whole {
                signal: SignalId(11),
            },
            rhs: Expr::Signal {
                id: SignalId(1),
                width: 8,
            },
        }],
    });
    m.seq_blocks.push(IrSeqBlock {
        name: Some("s1".into()),
        clock: SignalId(12),
        edge: ClockEdge::Posedge,
        stmts: vec![Stmt::Assign {
            lhs: LValue::Whole {
                signal: SignalId(11),
            },
            rhs: Expr::Signal {
                id: SignalId(2),
                width: 8,
            },
        }],
    });

    design = IrDesign {
        schema_version: IR_SCHEMA_VERSION,
        top_modules: vec![ModuleId(0)],
        modules: vec![m],
    };

    let errs = verify_design(&design).unwrap_err();
    let all: Vec<&str> = errs.iter().map(|e| e.message.as_str()).collect();
    assert!(all.iter().any(|s| s.contains("hw_type width")), "{all:?}");
    assert!(all.iter().any(|s| s.contains("multiple/conflicting drivers")), "{all:?}");
    assert!(all.iter().any(|s| s.contains("input port 'a' cannot be driven")), "{all:?}");
    assert!(all.iter().any(|s| s.contains("register 'r' may only be driven in seq_blocks")), "{all:?}");
    assert!(all.iter().any(|s| s.contains("lvalue slice")), "{all:?}");
    assert!(all.iter().any(|s| s.contains("BitConst width")), "{all:?}");
    assert!(all.iter().any(|s| s.contains("select must have at least 2")), "{all:?}");
    assert!(all.iter().any(|s| s.contains("slice [9:6] out of bounds")), "{all:?}");
    assert!(all.iter().any(|s| s.contains("case scrutinee cannot have width 0")), "{all:?}");
    assert!(all.iter().any(|s| s.contains("multiple clock domains")), "{all:?}");
}
