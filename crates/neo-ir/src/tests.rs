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
            },
            IrPort {
                signal: a,
                name: "a".to_string(),
                dir: PortDir::Input,
            },
            IrPort {
                signal: b,
                name: "b".to_string(),
                dir: PortDir::Input,
            },
            IrPort {
                signal: out,
                name: "out".to_string(),
                dir: PortDir::Output,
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
        implementation: Default::default(),
        properties: Vec::new(),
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
            },
            IrPort {
                signal: b,
                name: "b".into(),
                dir: PortDir::Input,
            },
            IrPort {
                signal: out,
                name: "out".into(),
                dir: PortDir::Output,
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
        reset: None,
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
        reset: None,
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
            module_locs: Default::default(),
        module_timing: Default::default(),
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

    // Full IEEE 1800-2017 SystemVerilog + FIRRTL keyword coverage
    for kw in [
        "class",
        "event",
        "fork",
        "join",
        "join_any",
        "join_none",
        "logic",
        "struct",
        "unique",
        "unique0",
        "chandle",
        "covergroup",
        "property",
        "sequence",
        "implements",
        "matches",
        "std",
        "randomize",
        "option",
        "type_option",
        "sync_accept_on",
        "s_eventually",
        "until_with",
        "interconnect",
        "nettype",
        "regreset",
        "dshl",
        "asSInt",
        "validif",
        "mux",
        "add",
        "mport",
    ] {
        assert_eq!(
            sanitize_ident(kw),
            format!("{kw}_"),
            "keyword `{kw}` must be suffixed"
        );
    }
}

#[test]
fn module_port_names_uniquifies_sanitized_collisions() {
    let m = IrModule {
        id: ModuleId(0),
        name: "PortCollide".into(),
        source_name: "PortCollide".into(),
        is_top: true,
        ports: vec![
            IrPort {
                signal: SignalId(0),
                name: "reg".into(),
                dir: PortDir::Input,
            },
            IrPort {
                signal: SignalId(1),
                name: "reg_".into(),
                dir: PortDir::Input,
            },
            IrPort {
                signal: SignalId(2),
                name: "class".into(),
                dir: PortDir::Output,
            },
        ],
        interfaces: vec![],
        signals: vec![],
        instances: vec![],
        assigns: vec![],
        comb_blocks: vec![],
        implementation: Default::default(),
        properties: Vec::new(),
        seq_blocks: vec![],
    };
    assert_eq!(
        module_port_names(&m),
        vec![
            (SignalId(0), "reg_".to_string()),
            (SignalId(1), "reg__1".to_string()),
            (SignalId(2), "class_".to_string()),
        ]
    );
}

#[test]
fn verifier_rejects_module_instantiation_cycles() {
    // Direct self-instantiation: SelfRec -> SelfRec
    let self_rec = IrModule {
        id: ModuleId(0),
        name: "SelfRec".into(),
        source_name: "SelfRec".into(),
        is_top: true,
        ports: vec![],
        interfaces: vec![],
        signals: vec![],
        instances: vec![IrInstance {
            name: "u_self".into(),
            module: ModuleId(0),
            connections: vec![],
        }],
        assigns: vec![],
        comb_blocks: vec![],
        implementation: Default::default(),
        properties: Vec::new(),
        seq_blocks: vec![],
    };
    let design_self = IrDesign {
        schema_version: IR_SCHEMA_VERSION,
        top_modules: vec![ModuleId(0)],
        modules: vec![self_rec],
            module_locs: Default::default(),
        module_timing: Default::default(),
    };
    let errs = verify_design(&design_self).unwrap_err();
    assert!(
        errs.iter()
            .any(|e| e.message.contains("module instantiation cycle")),
        "{errs:?}"
    );

    // Mutual recursion: A -> B -> A
    let mod_a = IrModule {
        id: ModuleId(0),
        name: "ModA".into(),
        source_name: "ModA".into(),
        is_top: true,
        ports: vec![],
        interfaces: vec![],
        signals: vec![],
        instances: vec![IrInstance {
            name: "u_b".into(),
            module: ModuleId(1),
            connections: vec![],
        }],
        assigns: vec![],
        comb_blocks: vec![],
        implementation: Default::default(),
        properties: Vec::new(),
        seq_blocks: vec![],
    };
    let mod_b = IrModule {
        id: ModuleId(1),
        name: "ModB".into(),
        source_name: "ModB".into(),
        is_top: false,
        ports: vec![],
        interfaces: vec![],
        signals: vec![],
        instances: vec![IrInstance {
            name: "u_a".into(),
            module: ModuleId(0),
            connections: vec![],
        }],
        assigns: vec![],
        comb_blocks: vec![],
        implementation: Default::default(),
        properties: Vec::new(),
        seq_blocks: vec![],
    };
    let design_mutual = IrDesign {
        schema_version: IR_SCHEMA_VERSION,
        top_modules: vec![ModuleId(0)],
        modules: vec![mod_a, mod_b],
            module_locs: Default::default(),
        module_timing: Default::default(),
    };
    let errs = verify_design(&design_mutual).unwrap_err();
    assert!(
        errs.iter()
            .any(|e| e.message.contains("module instantiation cycle")),
        "{errs:?}"
    );
}

#[test]
fn verifier_detects_combinational_loops_and_allows_disjoint_slices() {
    // 1. Direct self-loop: assign o = o + x;
    let mut m_self = make_simple_module(0, "SelfLoop");
    m_self.assigns = vec![IrAssign {
        lhs: LValue::Whole { signal: SignalId(3) },
        rhs: Expr::Binary {
            op: BinaryOp::Add,
            lhs: Box::new(Expr::Signal {
                id: SignalId(3),
                width: 8,
            }),
            rhs: Box::new(Expr::Signal {
                id: SignalId(1),
                width: 8,
            }),
            width: 8,
        },
    }];
    let errs = verify_design(&IrDesign {
        schema_version: IR_SCHEMA_VERSION,
        top_modules: vec![ModuleId(0)],
        modules: vec![m_self],
            module_locs: Default::default(),
        module_timing: Default::default(),
    })
    .unwrap_err();
    assert!(
        errs.iter().any(|e| e.message.contains("combinational loop")),
        "{errs:?}"
    );

    // 2. Mutual loop: w_a = w_b + x; w_b = w_a;
    let mut m_mut = make_simple_module(0, "MutualLoop");
    m_mut.signals.push(IrSignal {
        id: SignalId(10),
        name: "w_a".into(),
        kind: SignalKind::Wire,
        width: 8,
        hw_type: HwType::Bits { width: 8 },
    });
    m_mut.signals.push(IrSignal {
        id: SignalId(11),
        name: "w_b".into(),
        kind: SignalKind::Wire,
        width: 8,
        hw_type: HwType::Bits { width: 8 },
    });
    m_mut.assigns.push(IrAssign {
        lhs: LValue::Whole {
            signal: SignalId(10),
        },
        rhs: Expr::Binary {
            op: BinaryOp::Add,
            lhs: Box::new(Expr::Signal {
                id: SignalId(11),
                width: 8,
            }),
            rhs: Box::new(Expr::Signal {
                id: SignalId(1),
                width: 8,
            }),
            width: 8,
        },
    });
    m_mut.assigns.push(IrAssign {
        lhs: LValue::Whole {
            signal: SignalId(11),
        },
        rhs: Expr::Signal {
            id: SignalId(10),
            width: 8,
        },
    });
    let errs = verify_design(&IrDesign {
        schema_version: IR_SCHEMA_VERSION,
        top_modules: vec![ModuleId(0)],
        modules: vec![m_mut],
            module_locs: Default::default(),
        module_timing: Default::default(),
    })
    .unwrap_err();
    assert!(
        errs.iter().any(|e| e.message.contains("combinational loop")),
        "{errs:?}"
    );

    // 3. Cross-instance combinational feedthrough loop: Top feeds CombBuf output back to input.
    let buf_mod = IrModule {
        id: ModuleId(1),
        name: "CombBuf".into(),
        source_name: "CombBuf".into(),
        is_top: false,
        ports: vec![
            IrPort {
                signal: SignalId(0),
                name: "i".into(),
                dir: PortDir::Input,
            },
            IrPort {
                signal: SignalId(1),
                name: "o".into(),
                dir: PortDir::Output,
            },
        ],
        interfaces: vec![],
        signals: vec![
            IrSignal {
                id: SignalId(0),
                name: "i".into(),
                kind: SignalKind::PortInput,
                width: 8,
                hw_type: HwType::Bits { width: 8 },
            },
            IrSignal {
                id: SignalId(1),
                name: "o".into(),
                kind: SignalKind::PortOutput,
                width: 8,
                hw_type: HwType::Bits { width: 8 },
            },
        ],
        instances: vec![],
        assigns: vec![IrAssign {
            lhs: LValue::Whole { signal: SignalId(1) },
            rhs: Expr::Signal {
                id: SignalId(0),
                width: 8,
            },
        }],
        comb_blocks: vec![],
        implementation: Default::default(),
        properties: Vec::new(),
        seq_blocks: vec![],
    };
    let mut top_inst_loop = make_simple_module(0, "InstLoop");
    top_inst_loop.signals.push(IrSignal {
        id: SignalId(10),
        name: "loop_w".into(),
        kind: SignalKind::Wire,
        width: 8,
        hw_type: HwType::Bits { width: 8 },
    });
    top_inst_loop.instances.push(IrInstance {
        name: "u_buf".into(),
        module: ModuleId(1),
        connections: vec![("i".into(), SignalId(10)), ("o".into(), SignalId(10))],
    });
    let errs = verify_design(&IrDesign {
        schema_version: IR_SCHEMA_VERSION,
        top_modules: vec![ModuleId(0)],
        modules: vec![buf_mod, top_inst_loop],
            module_locs: Default::default(),
        module_timing: Default::default(),
    })
    .unwrap_err();
    assert!(
        errs.iter().any(|e| e.message.contains("combinational loop")),
        "{errs:?}"
    );

    // 4. Non-cyclic slice shift: arr[1] = arr[0]; arr[0] = a; MUST BE ACCEPTED!
    let mut m_slice_ok = make_simple_module(0, "NonCyclicSlice");
    m_slice_ok.signals.push(IrSignal {
        id: SignalId(10),
        name: "arr".into(),
        kind: SignalKind::Wire,
        width: 16,
        hw_type: HwType::Array {
            element: Box::new(HwType::Bits { width: 8 }),
            length: 2,
        },
    });
    m_slice_ok.assigns.push(IrAssign {
        lhs: LValue::Slice {
            signal: SignalId(10),
            lo: 0,
            width: 8,
        },
        rhs: Expr::Signal {
            id: SignalId(1),
            width: 8,
        },
    });
    m_slice_ok.assigns.push(IrAssign {
        lhs: LValue::Slice {
            signal: SignalId(10),
            lo: 8,
            width: 8,
        },
        rhs: Expr::Slice {
            operand: Box::new(Expr::Signal {
                id: SignalId(10),
                width: 16,
            }),
            hi: 7,
            lo: 0,
        },
    });
    assert_eq!(
        verify_design(&IrDesign {
            schema_version: IR_SCHEMA_VERSION,
            top_modules: vec![ModuleId(0)],
            modules: vec![m_slice_ok],
                    module_locs: Default::default(),
        module_timing: Default::default(),
        }),
        Ok(())
    );
}

#[test]
fn verifier_checks_select_index_width_bounds() {
    let mut m = make_simple_module(0, "BadSelectIndex");
    m.signals.push(IrSignal {
        id: SignalId(10),
        name: "idx_wide".into(),
        kind: SignalKind::PortInput,
        width: 33,
        hw_type: HwType::Bits { width: 33 },
    });
    m.ports.push(IrPort {
        signal: SignalId(10),
        name: "idx_wide".into(),
        dir: PortDir::Input,
    });
    m.signals.push(IrSignal {
        id: SignalId(11),
        name: "idx_narrow".into(),
        kind: SignalKind::PortInput,
        width: 1,
        hw_type: HwType::Bits { width: 1 },
    });
    m.ports.push(IrPort {
        signal: SignalId(11),
        name: "idx_narrow".into(),
        dir: PortDir::Input,
    });
    m.signals.push(IrSignal {
        id: SignalId(12),
        name: "w1".into(),
        kind: SignalKind::Wire,
        width: 8,
        hw_type: HwType::Bits { width: 8 },
    });
    m.signals.push(IrSignal {
        id: SignalId(13),
        name: "w2".into(),
        kind: SignalKind::Wire,
        width: 8,
        hw_type: HwType::Bits { width: 8 },
    });
    // Index width 33 > 32
    m.assigns.push(IrAssign {
        lhs: LValue::Whole {
            signal: SignalId(12),
        },
        rhs: Expr::Select {
            index: Box::new(Expr::Signal {
                id: SignalId(10),
                width: 33,
            }),
            elements: vec![
                Expr::Signal {
                    id: SignalId(1),
                    width: 8,
                },
                Expr::Signal {
                    id: SignalId(2),
                    width: 8,
                },
            ],
            default_zero: true,
            width: 8,
        },
    });
    // 1-bit index cannot address 3 elements
    m.assigns.push(IrAssign {
        lhs: LValue::Whole {
            signal: SignalId(13),
        },
        rhs: Expr::Select {
            index: Box::new(Expr::Signal {
                id: SignalId(11),
                width: 1,
            }),
            elements: vec![
                Expr::Signal {
                    id: SignalId(1),
                    width: 8,
                },
                Expr::Signal {
                    id: SignalId(2),
                    width: 8,
                },
                Expr::Const(BitConst::zero(8)),
            ],
            default_zero: true,
            width: 8,
        },
    });

    let errs = verify_design(&IrDesign {
        schema_version: IR_SCHEMA_VERSION,
        top_modules: vec![ModuleId(0)],
        modules: vec![m],
            module_locs: Default::default(),
        module_timing: Default::default(),
    })
    .unwrap_err();
    assert!(
        errs.iter()
            .any(|e| e.message.contains("exceeds maximum supported width 32")),
        "{errs:?}"
    );
    assert!(
        errs.iter()
            .any(|e| e.message.contains("cannot address all 3 elements")),
        "{errs:?}"
    );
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
            module_locs: Default::default(),
        module_timing: Default::default(),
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
            module_locs: Default::default(),
        module_timing: Default::default(),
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
        reset: None,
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
        reset: None,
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
            module_locs: Default::default(),
        module_timing: Default::default(),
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

#[test]
fn verify_rejects_duplicate_module_names_port_signals_and_instance_names() {
    let child = IrModule {
        id: ModuleId(1),
        name: "DupName".to_string(),
        source_name: "DupName".to_string(),
        is_top: false,
        ports: vec![],
        interfaces: vec![],
        signals: vec![],
        instances: vec![],
        assigns: vec![],
        comb_blocks: vec![],
        implementation: Default::default(),
        properties: Vec::new(),
        seq_blocks: vec![],
    };
    let top = IrModule {
        id: ModuleId(0),
        name: "DupName".to_string(),
        source_name: "DupName".to_string(),
        is_top: true,
        ports: vec![
            IrPort {
                signal: SignalId(0),
                name: "p0".to_string(),
                dir: PortDir::Input,
            },
            IrPort {
                signal: SignalId(0),
                name: "p1".to_string(),
                dir: PortDir::Input,
            },
        ],
        interfaces: vec![],
        signals: vec![IrSignal {
            id: SignalId(0),
            name: "p0".to_string(),
            kind: SignalKind::PortInput,
            width: 1,
            hw_type: HwType::Bits { width: 1 },
        }],
        instances: vec![
            IrInstance {
                name: "u0".to_string(),
                module: ModuleId(1),
                connections: vec![],
            },
            IrInstance {
                name: "u0".to_string(),
                module: ModuleId(1),
                connections: vec![],
            },
        ],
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
    };
    let errs = verify_design(&design).unwrap_err();
    let msgs: Vec<&str> = errs.iter().map(|e| e.message.as_str()).collect();
    assert!(msgs.iter().any(|m| m.contains("duplicate module name")), "{msgs:?}");
    assert!(msgs.iter().any(|m| m.contains("already bound to another port")), "{msgs:?}");
    assert!(msgs.iter().any(|m| m.contains("duplicate instance name")), "{msgs:?}");
}

#[test]
fn verifier_narrows_slice_of_concat_for_comb_loop_detection() {
    // Non-cyclic: o[7:4] = Slice(Concat(x[3:0], o[7:4]), 7, 4) reads only x[3:0].
    let mut m_ok = make_simple_module(0, "SliceConcatOk");
    let concat_expr = Expr::Concat {
        parts: vec![
            Expr::Slice {
                operand: Box::new(Expr::Signal {
                    id: SignalId(1),
                    width: 8,
                }),
                hi: 3,
                lo: 0,
            },
            Expr::Slice {
                operand: Box::new(Expr::Signal {
                    id: SignalId(3),
                    width: 8,
                }),
                hi: 7,
                lo: 4,
            },
        ],
        width: 8,
    };
    m_ok.assigns = vec![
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
                operand: Box::new(concat_expr.clone()),
                hi: 7,
                lo: 4,
            },
        },
    ];
    verify_design(&IrDesign {
        schema_version: IR_SCHEMA_VERSION,
        top_modules: vec![ModuleId(0)],
        modules: vec![m_ok],
            module_locs: Default::default(),
        module_timing: Default::default(),
    })
    .expect("Slice(Concat(...)) selecting only non-cyclic part must pass");

    // Cyclic: o[7:4] = Slice(Concat(x[3:0], o[7:4]), 3, 0) reads o[7:4].
    let mut m_bad = make_simple_module(0, "SliceConcatLoop");
    m_bad.assigns = vec![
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
                operand: Box::new(concat_expr),
                hi: 3,
                lo: 0,
            },
        },
    ];
    let errs = verify_design(&IrDesign {
        schema_version: IR_SCHEMA_VERSION,
        top_modules: vec![ModuleId(0)],
        modules: vec![m_bad],
            module_locs: Default::default(),
        module_timing: Default::default(),
    })
    .unwrap_err();
    assert!(
        errs.iter().any(|e| e.message.contains("combinational loop")),
        "expected combinational loop when slicing cyclic concat part, got: {errs:?}"
    );
}

#[test]
fn verifier_bit_accurate_cross_instance_feedthrough_and_missing_input_port() {
    // Child module `SplitPass`:
    //   y[3:0] = x[3:0] (combinational feedthrough on low nibble only)
    //   y[7:4] = 4'b0   (constant on high nibble; no dependency on x[7:4])
    let child = IrModule {
        id: ModuleId(1),
        name: "SplitPass".into(),
        source_name: "SplitPass".into(),
        is_top: false,
        ports: vec![
            IrPort {
                signal: SignalId(0),
                name: "x".into(),
                dir: PortDir::Input,
            },
            IrPort {
                signal: SignalId(1),
                name: "y".into(),
                dir: PortDir::Output,
            },
        ],
        interfaces: vec![],
        signals: vec![
            IrSignal {
                id: SignalId(0),
                name: "x".into(),
                kind: SignalKind::PortInput,
                width: 8,
                hw_type: HwType::Bits { width: 8 },
            },
            IrSignal {
                id: SignalId(1),
                name: "y".into(),
                kind: SignalKind::PortOutput,
                width: 8,
                hw_type: HwType::Bits { width: 8 },
            },
        ],
        instances: vec![],
        assigns: vec![
            IrAssign {
                lhs: LValue::Slice {
                    signal: SignalId(1),
                    lo: 0,
                    width: 4,
                },
                rhs: Expr::Slice {
                    operand: Box::new(Expr::Signal {
                        id: SignalId(0),
                        width: 8,
                    }),
                    hi: 3,
                    lo: 0,
                },
            },
            IrAssign {
                lhs: LValue::Slice {
                    signal: SignalId(1),
                    lo: 4,
                    width: 4,
                },
                rhs: Expr::Const(BitConst::from_u64(0, 4)),
            },
        ],
        comb_blocks: vec![],
        implementation: Default::default(),
        properties: Vec::new(),
        seq_blocks: vec![],
    };

    // 1. Acyclic feedback: parent connects u_x[3:0] = a[3:0], u_x[7:4] = u_y[3:0].
    //    Whole-port feedthrough analysis used to falsely report a loop; bit-accurate passes!
    let mut top_ok = make_simple_module(0, "TopAcyclicFeedthrough");
    top_ok.signals.push(IrSignal {
        id: SignalId(10),
        name: "u_x".into(),
        kind: SignalKind::Wire,
        width: 8,
        hw_type: HwType::Bits { width: 8 },
    });
    top_ok.signals.push(IrSignal {
        id: SignalId(11),
        name: "u_y".into(),
        kind: SignalKind::Wire,
        width: 8,
        hw_type: HwType::Bits { width: 8 },
    });
    top_ok.instances.push(IrInstance {
        name: "u".into(),
        module: ModuleId(1),
        connections: vec![("x".into(), SignalId(10)), ("y".into(), SignalId(11))],
    });
    top_ok.assigns = vec![
        IrAssign {
            lhs: LValue::Slice {
                signal: SignalId(10),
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
                signal: SignalId(10),
                lo: 4,
                width: 4,
            },
            rhs: Expr::Slice {
                operand: Box::new(Expr::Signal {
                    id: SignalId(11),
                    width: 8,
                }),
                hi: 3,
                lo: 0,
            },
        },
        IrAssign {
            lhs: LValue::Whole {
                signal: SignalId(3),
            },
            rhs: Expr::Signal {
                id: SignalId(11),
                width: 8,
            },
        },
    ];
    verify_design(&IrDesign {
        schema_version: IR_SCHEMA_VERSION,
        top_modules: vec![ModuleId(0)],
        modules: vec![child.clone(), top_ok],
            module_locs: Default::default(),
        module_timing: Default::default(),
    })
    .expect("bit-accurate cross-instance feedthrough must allow disjoint nibble feedback");

    // 2. Genuine loop: parent feeds u_y[3:0] back into u_x[3:0].
    let mut top_loop = make_simple_module(0, "TopCyclicFeedthrough");
    top_loop.signals.push(IrSignal {
        id: SignalId(10),
        name: "u_x".into(),
        kind: SignalKind::Wire,
        width: 8,
        hw_type: HwType::Bits { width: 8 },
    });
    top_loop.signals.push(IrSignal {
        id: SignalId(11),
        name: "u_y".into(),
        kind: SignalKind::Wire,
        width: 8,
        hw_type: HwType::Bits { width: 8 },
    });
    top_loop.instances.push(IrInstance {
        name: "u".into(),
        module: ModuleId(1),
        connections: vec![("x".into(), SignalId(10)), ("y".into(), SignalId(11))],
    });
    top_loop.assigns = vec![
        IrAssign {
            lhs: LValue::Slice {
                signal: SignalId(10),
                lo: 0,
                width: 4,
            },
            rhs: Expr::Slice {
                operand: Box::new(Expr::Signal {
                    id: SignalId(11),
                    width: 8,
                }),
                hi: 3,
                lo: 0,
            },
        },
        IrAssign {
            lhs: LValue::Slice {
                signal: SignalId(10),
                lo: 4,
                width: 4,
            },
            rhs: Expr::Const(BitConst::from_u64(0, 4)),
        },
        IrAssign {
            lhs: LValue::Whole {
                signal: SignalId(3),
            },
            rhs: Expr::Signal {
                id: SignalId(11),
                width: 8,
            },
        },
    ];
    let loop_errs = verify_design(&IrDesign {
        schema_version: IR_SCHEMA_VERSION,
        top_modules: vec![ModuleId(0)],
        modules: vec![child.clone(), top_loop],
            module_locs: Default::default(),
        module_timing: Default::default(),
    })
    .unwrap_err();
    assert!(
        loop_errs
            .iter()
            .any(|e| e.message.contains("combinational loop")),
        "expected combinational loop for cyclic nibble feedback, got: {loop_errs:?}"
    );

    // 3. Missing input port connection on IrInstance must be rejected.
    let mut top_missing = make_simple_module(0, "TopMissingInput");
    top_missing.signals.push(IrSignal {
        id: SignalId(11),
        name: "u_y".into(),
        kind: SignalKind::Wire,
        width: 8,
        hw_type: HwType::Bits { width: 8 },
    });
    top_missing.instances.push(IrInstance {
        name: "u".into(),
        module: ModuleId(1),
        connections: vec![("y".into(), SignalId(11))],
    });
    let missing_errs = verify_design(&IrDesign {
        schema_version: IR_SCHEMA_VERSION,
        top_modules: vec![ModuleId(0)],
        modules: vec![child, top_missing],
            module_locs: Default::default(),
        module_timing: Default::default(),
    })
    .unwrap_err();
    assert!(
        missing_errs
            .iter()
            .any(|e| e.message.contains("missing connection for input port 'x'")),
        "expected missing input port error, got: {missing_errs:?}"
    );
}

#[test]
fn iterative_verify_handles_deep_2000_node_expr_without_stack_overflow() {
    let mut m = make_simple_module(0, "DeepExpr");
    m.assigns.clear();
    let mut expr = Expr::Signal {
        id: SignalId(1),
        width: 8,
    };
    for _ in 0..2000 {
        expr = Expr::Binary {
            op: BinaryOp::Add,
            lhs: Box::new(expr),
            rhs: Box::new(Expr::Const(BitConst::from_u128(1, 8))),
            width: 8,
        };
    }
    m.assigns.push(IrAssign {
        lhs: LValue::Whole { signal: SignalId(3) },
        rhs: expr,
    });
    let design = IrDesign {
        schema_version: IR_SCHEMA_VERSION,
        top_modules: vec![ModuleId(0)],
        modules: vec![m],
        module_locs: Default::default(),
        module_timing: Default::default(),
    };
    assert_eq!(verify_design(&design), Ok(()));
}

#[test]
fn optimize_design_folds_constants_propagates_aliases_and_prunes_dead_wires() {
    let mut m = make_simple_module(0, "OptTest");
    m.assigns.clear();
    // Wire 10: pure alias of input port `a` (SignalId(1))
    m.signals.push(IrSignal {
        id: SignalId(10),
        name: "alias_a".into(),
        kind: SignalKind::Wire,
        width: 8,
        hw_type: HwType::Bits { width: 8 },
    });
    // Wire 11: dead internal wire driven by constant
    m.signals.push(IrSignal {
        id: SignalId(11),
        name: "dead_wire".into(),
        kind: SignalKind::Wire,
        width: 8,
        hw_type: HwType::Bits { width: 8 },
    });
    m.assigns.push(IrAssign {
        lhs: LValue::Whole {
            signal: SignalId(10),
        },
        rhs: Expr::Signal {
            id: SignalId(1),
            width: 8,
        },
    });
    m.assigns.push(IrAssign {
        lhs: LValue::Whole {
            signal: SignalId(11),
        },
        rhs: Expr::Const(BitConst::from_u128(99, 8)),
    });
    // Output port `out` (SignalId(3)) = alias_a + (3 + 4) + (true ? 1 : 2)
    m.assigns.push(IrAssign {
        lhs: LValue::Whole { signal: SignalId(3) },
        rhs: Expr::Binary {
            op: BinaryOp::Add,
            lhs: Box::new(Expr::Signal {
                id: SignalId(10),
                width: 8,
            }),
            rhs: Box::new(Expr::Binary {
                op: BinaryOp::Add,
                lhs: Box::new(Expr::Binary {
                    op: BinaryOp::Add,
                    lhs: Box::new(Expr::Const(BitConst::from_u128(3, 8))),
                    rhs: Box::new(Expr::Const(BitConst::from_u128(4, 8))),
                    width: 8,
                }),
                rhs: Box::new(Expr::Mux {
                    cond: Box::new(Expr::Const(BitConst::from_u128(1, 1))),
                    then_val: Box::new(Expr::Const(BitConst::from_u128(1, 8))),
                    else_val: Box::new(Expr::Const(BitConst::from_u128(2, 8))),
                    width: 8,
                }),
                width: 8,
            }),
            width: 8,
        },
    });

    let mut design = IrDesign {
        schema_version: IR_SCHEMA_VERSION,
        top_modules: vec![ModuleId(0)],
        modules: vec![m],
        module_locs: Default::default(),
        module_timing: Default::default(),
    };
    assert_eq!(verify_design(&design), Ok(()));

    crate::optimize_design(&mut design);
    assert_eq!(verify_design(&design), Ok(()));

    let opt_m = &design.modules[0];
    // Both alias_a (10) and dead_wire (11) should be eliminated.
    assert!(
        opt_m.signal(SignalId(10)).is_none(),
        "alias wire should be pruned"
    );
    assert!(
        opt_m.signal(SignalId(11)).is_none(),
        "dead wire should be pruned"
    );
    assert_eq!(opt_m.assigns.len(), 1);
    assert_eq!(
        opt_m.assigns[0].rhs,
        Expr::Binary {
            op: BinaryOp::Add,
            lhs: Box::new(Expr::Signal {
                id: SignalId(1),
                width: 8,
            }),
            rhs: Box::new(Expr::Const(BitConst::from_u128(8, 8))),
            width: 8,
        }
    );
}
