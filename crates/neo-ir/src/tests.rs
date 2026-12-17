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
        module_debug: Default::default(),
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
        module_debug: Default::default(),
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
        module_debug: Default::default(),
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
        module_debug: Default::default(),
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
        module_debug: Default::default(),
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
        module_debug: Default::default(),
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
        module_debug: Default::default(),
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
        module_debug: Default::default(),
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
        module_debug: Default::default(),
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
        module_debug: Default::default(),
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
        module_debug: Default::default(),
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
        module_debug: Default::default(),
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
        module_debug: Default::default(),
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
        module_debug: Default::default(),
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
        module_debug: Default::default(),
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
        module_debug: Default::default(),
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
        module_debug: Default::default(),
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
        module_debug: Default::default(),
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
        module_debug: Default::default(),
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
        module_debug: Default::default(),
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

fn make_base_memory_module(
    id: u32,
    name: &str,
    clock: SignalId,
    enable: Option<SignalId>,
    initial: Option<BitConst>,
) -> IrModule {
    let clk = SignalId(0);
    let raddr = SignalId(1);
    let waddr = SignalId(2);
    let rdata = SignalId(3);
    let wdata = SignalId(4);
    let wmask = SignalId(5);
    let cond_a = SignalId(6);
    let cond_b = SignalId(7);
    IrModule {
        id: ModuleId(id),
        name: name.to_string(),
        source_name: name.to_string(),
        is_top: true,
        ports: vec![
            IrPort {
                signal: clk,
                name: "clk".to_string(),
                dir: PortDir::Input,
            },
            IrPort {
                signal: raddr,
                name: "raddr".to_string(),
                dir: PortDir::Input,
            },
            IrPort {
                signal: waddr,
                name: "waddr".to_string(),
                dir: PortDir::Input,
            },
            IrPort {
                signal: rdata,
                name: "rdata".to_string(),
                dir: PortDir::Output,
            },
            IrPort {
                signal: wdata,
                name: "wdata".to_string(),
                dir: PortDir::Input,
            },
            IrPort {
                signal: wmask,
                name: "wmask".to_string(),
                dir: PortDir::Input,
            },
            IrPort {
                signal: cond_a,
                name: "cond_a".to_string(),
                dir: PortDir::Input,
            },
            IrPort {
                signal: cond_b,
                name: "cond_b".to_string(),
                dir: PortDir::Input,
            },
        ],
        interfaces: vec![],
        signals: vec![
            IrSignal {
                id: clk,
                name: "clk".to_string(),
                kind: SignalKind::PortInput,
                width: 1,
                hw_type: HwType::Clock,
            },
            IrSignal {
                id: raddr,
                name: "raddr".to_string(),
                kind: SignalKind::PortInput,
                width: 2,
                hw_type: HwType::Bits { width: 2 },
            },
            IrSignal {
                id: waddr,
                name: "waddr".to_string(),
                kind: SignalKind::PortInput,
                width: 2,
                hw_type: HwType::Bits { width: 2 },
            },
            IrSignal {
                id: rdata,
                name: "rdata".to_string(),
                kind: SignalKind::PortOutput,
                width: 8,
                hw_type: HwType::Bits { width: 8 },
            },
            IrSignal {
                id: wdata,
                name: "wdata".to_string(),
                kind: SignalKind::PortInput,
                width: 8,
                hw_type: HwType::Bits { width: 8 },
            },
            IrSignal {
                id: wmask,
                name: "wmask".to_string(),
                kind: SignalKind::PortInput,
                width: 1,
                hw_type: HwType::Bits { width: 1 },
            },
            IrSignal {
                id: cond_a,
                name: "cond_a".to_string(),
                kind: SignalKind::PortInput,
                width: 1,
                hw_type: HwType::Bits { width: 1 },
            },
            IrSignal {
                id: cond_b,
                name: "cond_b".to_string(),
                kind: SignalKind::PortInput,
                width: 1,
                hw_type: HwType::Bits { width: 1 },
            },
        ],
        instances: vec![],
        assigns: vec![],
        comb_blocks: vec![],
        seq_blocks: vec![],
        implementation: Implementation::Memory {
            clock,
            depth: 4,
            width: 8,
            reads: 1,
            writes: 1,
            synchronous: true,
            initial,
            enable,
            read_clock: None,
            read_enable: None,
        },
        properties: vec![],
    }
}

fn drop_expr_iteratively(root: Expr) {
    let mut stack = vec![root];
    while let Some(expr) = stack.pop() {
        match expr {
            Expr::Const(_) | Expr::Signal { .. } => {}
            Expr::Unary { operand, .. }
            | Expr::Slice { operand, .. }
            | Expr::Repeat { operand, .. }
            | Expr::ZeroExtend { operand, .. }
            | Expr::SignExtend { operand, .. } => stack.push(*operand),
            Expr::Binary { lhs, rhs, .. } => {
                stack.push(*lhs);
                stack.push(*rhs);
            }
            Expr::Concat { parts, .. } => stack.extend(parts),
            Expr::Mux {
                cond,
                then_val,
                else_val,
                ..
            } => {
                stack.push(*cond);
                stack.push(*then_val);
                stack.push(*else_val);
            }
            Expr::Select {
                index, elements, ..
            } => {
                stack.push(*index);
                stack.extend(elements);
            }
        }
    }
}

#[test]
fn optimize_design_preserves_memory_wire_enable_and_clock() {
    // Variant 1: computed 1-bit Wire enable (cond_a & cond_b) + dead wire + timing metadata.
    let en_wire = SignalId(10);
    let dead_wire = SignalId(11);
    let mut m1 = make_base_memory_module(0, "MemComputedEn", SignalId(0), Some(en_wire), None);
    m1.signals.push(IrSignal {
        id: en_wire,
        name: "_gate_en".to_string(),
        kind: SignalKind::Wire,
        width: 1,
        hw_type: HwType::Bits { width: 1 },
    });
    m1.signals.push(IrSignal {
        id: dead_wire,
        name: "dead_wire".to_string(),
        kind: SignalKind::Wire,
        width: 1,
        hw_type: HwType::Bits { width: 1 },
    });
    m1.assigns.push(IrAssign {
        lhs: LValue::Whole { signal: en_wire },
        rhs: Expr::Binary {
            op: BinaryOp::BitAnd,
            lhs: Box::new(Expr::Signal {
                id: SignalId(6),
                width: 1,
            }),
            rhs: Box::new(Expr::Signal {
                id: SignalId(7),
                width: 1,
            }),
            width: 1,
        },
    });
    m1.assigns.push(IrAssign {
        lhs: LValue::Whole { signal: dead_wire },
        rhs: Expr::Binary {
            op: BinaryOp::BitXor,
            lhs: Box::new(Expr::Signal {
                id: SignalId(6),
                width: 1,
            }),
            rhs: Box::new(Expr::Signal {
                id: SignalId(7),
                width: 1,
            }),
            width: 1,
        },
    });
    let mut timing_map = std::collections::BTreeMap::new();
    let mut m1_timing = IrModuleTiming::default();
    m1_timing
        .signal_timings
        .insert(en_wire, IrTiming::Dynamic { clock: "clk".into() });
    m1_timing
        .signal_timings
        .insert(dead_wire, IrTiming::Dynamic { clock: "clk".into() });
    timing_map.insert(ModuleId(0), m1_timing);

    let mut d1 = IrDesign {
        schema_version: IR_SCHEMA_VERSION,
        top_modules: vec![ModuleId(0)],
        modules: vec![m1],
        module_locs: Default::default(),
        module_timing: timing_map,
        module_debug: Default::default(),
    };
    assert_eq!(verify_design(&d1), Ok(()));
    optimize_design(&mut d1);
    assert_eq!(verify_design(&d1), Ok(()));
    let opt1 = &d1.modules[0];
    assert!(opt1.signal(en_wire).is_some(), "en_wire must remain live");
    assert!(
        opt1.assigns
            .iter()
            .any(|a| a.lhs == LValue::Whole { signal: en_wire }),
        "en_wire driving assign must survive"
    );
    assert!(opt1.signal(dead_wire).is_none(), "dead wire must be pruned");
    assert!(
        !opt1
            .assigns
            .iter()
            .any(|a| a.lhs == LValue::Whole { signal: dead_wire }),
        "dead wire assign must be pruned"
    );
    let t1 = &d1.module_timing[&ModuleId(0)].signal_timings;
    assert!(t1.contains_key(&en_wire));
    assert!(!t1.contains_key(&dead_wire));

    // Variant 2: alias 1-bit Wire enable (assign en_alias = cond_a) + Wire clock.
    let en_alias = SignalId(10);
    let clk_wire = SignalId(12);
    let mut m2 = make_base_memory_module(0, "MemAliasEn", clk_wire, Some(en_alias), None);
    m2.signals.push(IrSignal {
        id: en_alias,
        name: "en_alias".to_string(),
        kind: SignalKind::Wire,
        width: 1,
        hw_type: HwType::Bits { width: 1 },
    });
    m2.signals.push(IrSignal {
        id: clk_wire,
        name: "clk_wire".to_string(),
        kind: SignalKind::Wire,
        width: 1,
        hw_type: HwType::Clock,
    });
    m2.signals.push(IrSignal {
        id: dead_wire,
        name: "dead_wire".to_string(),
        kind: SignalKind::Wire,
        width: 1,
        hw_type: HwType::Bits { width: 1 },
    });
    m2.assigns.push(IrAssign {
        lhs: LValue::Whole { signal: en_alias },
        rhs: Expr::Signal {
            id: SignalId(6),
            width: 1,
        },
    });
    m2.assigns.push(IrAssign {
        lhs: LValue::Whole { signal: clk_wire },
        rhs: Expr::Signal {
            id: SignalId(0),
            width: 1,
        },
    });
    m2.assigns.push(IrAssign {
        lhs: LValue::Whole { signal: dead_wire },
        rhs: Expr::Signal {
            id: SignalId(7),
            width: 1,
        },
    });

    let mut d2 = IrDesign {
        schema_version: IR_SCHEMA_VERSION,
        top_modules: vec![ModuleId(0)],
        modules: vec![m2],
        module_locs: Default::default(),
        module_timing: Default::default(),
        module_debug: Default::default(),
    };
    assert_eq!(verify_design(&d2), Ok(()));
    optimize_design(&mut d2);
    assert_eq!(verify_design(&d2), Ok(()));
    let opt2 = &d2.modules[0];
    assert!(
        opt2.signal(en_alias).is_some(),
        "en_alias must remain pinned and live"
    );
    assert!(
        opt2.assigns
            .iter()
            .any(|a| a.lhs == LValue::Whole { signal: en_alias }),
        "en_alias assign must survive"
    );
    assert!(
        opt2.signal(clk_wire).is_some(),
        "memory clock wire must remain live"
    );
    assert!(
        opt2.assigns
            .iter()
            .any(|a| a.lhs == LValue::Whole { signal: clk_wire }),
        "memory clock wire assign must survive"
    );
    assert!(opt2.signal(dead_wire).is_none(), "dead wire must be pruned");
}

#[test]
fn optimize_design_propagates_alias_and_preserves_wire_in_seq_block() {
    let mut m = make_simple_module(0, "SeqAliasAndLiveWire");
    m.assigns.clear();
    let reg_out = SignalId(10);
    let alias_a = SignalId(11);
    let expr_w = SignalId(12);
    let dead_w = SignalId(13);
    m.signals.extend([
        IrSignal {
            id: reg_out,
            name: "reg_out".to_string(),
            kind: SignalKind::Reg,
            width: 8,
            hw_type: HwType::Int { width: 8 },
        },
        IrSignal {
            id: alias_a,
            name: "alias_a".to_string(),
            kind: SignalKind::Wire,
            width: 8,
            hw_type: HwType::Int { width: 8 },
        },
        IrSignal {
            id: expr_w,
            name: "expr_w".to_string(),
            kind: SignalKind::Wire,
            width: 8,
            hw_type: HwType::Int { width: 8 },
        },
        IrSignal {
            id: dead_w,
            name: "dead_w".to_string(),
            kind: SignalKind::Wire,
            width: 8,
            hw_type: HwType::Int { width: 8 },
        },
    ]);
    m.assigns.push(IrAssign {
        lhs: LValue::Whole { signal: alias_a },
        rhs: Expr::Signal {
            id: SignalId(1),
            width: 8,
        },
    });
    m.assigns.push(IrAssign {
        lhs: LValue::Whole { signal: expr_w },
        rhs: Expr::Binary {
            op: BinaryOp::BitAnd,
            lhs: Box::new(Expr::Signal {
                id: SignalId(1),
                width: 8,
            }),
            rhs: Box::new(Expr::Signal {
                id: SignalId(2),
                width: 8,
            }),
            width: 8,
        },
    });
    m.assigns.push(IrAssign {
        lhs: LValue::Whole { signal: dead_w },
        rhs: Expr::Binary {
            op: BinaryOp::BitOr,
            lhs: Box::new(Expr::Signal {
                id: SignalId(1),
                width: 8,
            }),
            rhs: Box::new(Expr::Signal {
                id: SignalId(2),
                width: 8,
            }),
            width: 8,
        },
    });
    m.assigns.push(IrAssign {
        lhs: LValue::Whole { signal: SignalId(3) },
        rhs: Expr::Signal {
            id: reg_out,
            width: 8,
        },
    });
    m.seq_blocks.push(IrSeqBlock {
        name: None,
        clock: SignalId(0),
        edge: ClockEdge::Posedge,
        reset: None,
        stmts: vec![Stmt::Assign {
            lhs: LValue::Whole { signal: reg_out },
            rhs: Expr::Binary {
                op: BinaryOp::Add,
                lhs: Box::new(Expr::Signal {
                    id: alias_a,
                    width: 8,
                }),
                rhs: Box::new(Expr::Signal {
                    id: expr_w,
                    width: 8,
                }),
                width: 8,
            },
        }],
    });

    let mut design = IrDesign {
        schema_version: IR_SCHEMA_VERSION,
        top_modules: vec![ModuleId(0)],
        modules: vec![m],
        module_locs: Default::default(),
        module_timing: Default::default(),
        module_debug: Default::default(),
    };
    assert_eq!(verify_design(&design), Ok(()));
    optimize_design(&mut design);
    assert_eq!(verify_design(&design), Ok(()));

    let opt = &design.modules[0];
    assert!(
        opt.signal(alias_a).is_none(),
        "alias wire read in seq_block RHS must be copy-propagated and pruned"
    );
    assert!(
        opt.signal(expr_w).is_some(),
        "non-alias wire read in seq_block RHS must stay live"
    );
    assert!(opt.signal(dead_w).is_none(), "dead wire must be pruned");
    assert_eq!(
        opt.seq_blocks[0].stmts[0],
        Stmt::Assign {
            lhs: LValue::Whole { signal: reg_out },
            rhs: Expr::Binary {
                op: BinaryOp::Add,
                lhs: Box::new(Expr::Signal {
                    id: SignalId(1),
                    width: 8,
                }),
                rhs: Box::new(Expr::Signal {
                    id: expr_w,
                    width: 8,
                }),
                width: 8,
            },
        }
    );
}

#[test]
fn verifier_validates_memory_initial_bit_const_and_non_clock_enable() {
    let make_design = |m: IrModule| IrDesign {
        schema_version: IR_SCHEMA_VERSION,
        top_modules: vec![ModuleId(0)],
        modules: vec![m],
        module_locs: Default::default(),
        module_timing: Default::default(),
        module_debug: Default::default(),
    };

    // 1. 4-state 'x' character in Memory.initial
    let m_four_state = make_base_memory_module(
        0,
        "MemFourStateInit",
        SignalId(0),
        None,
        Some(BitConst {
            width: 8,
            bits: "10x10101".into(),
        }),
    );
    let errs = verify_design(&make_design(m_four_state)).unwrap_err();
    assert!(
        errs.iter()
            .any(|e| e.message.contains("invalid non-binary character 'x'")),
        "expected non-binary char error, got: {errs:?}"
    );

    // 2. BitConst width != bits.len() in Memory.initial
    let m_len_mismatch = make_base_memory_module(
        0,
        "MemLenMismatchInit",
        SignalId(0),
        None,
        Some(BitConst {
            width: 8,
            bits: "101".into(),
        }),
    );
    let errs = verify_design(&make_design(m_len_mismatch)).unwrap_err();
    assert!(
        errs.iter()
            .any(|e| e.message.contains("BitConst width 8 does not match bit string length 3")),
        "expected BitConst width/len error, got: {errs:?}"
    );

    // 3. HwType::Clock used as Memory.enable
    let m_clock_en = make_base_memory_module(0, "MemClockEn", SignalId(0), Some(SignalId(0)), None);
    let errs = verify_design(&make_design(m_clock_en)).unwrap_err();
    assert!(
        errs.iter()
            .any(|e| e.message.contains("invalid memory ports, dimensions or initialization")),
        "expected invalid memory error for clock enable, got: {errs:?}"
    );

    // 4. Valid 8-bit binary initial and 1-bit non-clock enable
    let m_ok = make_base_memory_module(
        0,
        "MemOk",
        SignalId(0),
        Some(SignalId(6)),
        Some(BitConst {
            width: 8,
            bits: "10101010".into(),
        }),
    );
    assert_eq!(verify_design(&make_design(m_ok)), Ok(()));
}

#[test]
fn optimize_design_handles_deep_expr_without_stack_overflow() {
    let mut m = make_simple_module(0, "DeepOptExpr");
    m.assigns.clear();
    let alias_a = SignalId(10);
    m.signals.push(IrSignal {
        id: alias_a,
        name: "alias_a".to_string(),
        kind: SignalKind::Wire,
        width: 8,
        hw_type: HwType::Int { width: 8 },
    });
    m.assigns.push(IrAssign {
        lhs: LValue::Whole { signal: alias_a },
        rhs: Expr::Signal {
            id: SignalId(1),
            width: 8,
        },
    });

    let mut expr = Expr::Signal {
        id: alias_a,
        width: 8,
    };
    for _ in 0..2500 {
        expr = Expr::Binary {
            op: BinaryOp::BitXor,
            lhs: Box::new(expr),
            rhs: Box::new(Expr::Const(BitConst::from_u128(1, 8))),
            width: 8,
        };
    }
    m.assigns.push(IrAssign {
        lhs: LValue::Whole { signal: SignalId(3) },
        rhs: expr,
    });

    let mut design = IrDesign {
        schema_version: IR_SCHEMA_VERSION,
        top_modules: vec![ModuleId(0)],
        modules: vec![m],
        module_locs: Default::default(),
        module_timing: Default::default(),
        module_debug: Default::default(),
    };
    assert_eq!(verify_design(&design), Ok(()));
    optimize_design(&mut design);
    assert_eq!(verify_design(&design), Ok(()));

    let opt_m = &mut design.modules[0];
    assert!(
        opt_m.signal(alias_a).is_none(),
        "alias_a in deep expr should be substituted and pruned"
    );
    assert_eq!(opt_m.assigns.len(), 1);
    let mut reads = Vec::new();
    crate::opt::collect_expr_signals(&opt_m.assigns[0].rhs, &mut reads);
    assert_eq!(reads, vec![SignalId(1)]);

    if let Some(a) = opt_m.assigns.pop() {
        drop_expr_iteratively(a.rhs);
    }
}

#[test]
fn fold_const_expr_select_wide_index_does_not_truncate() {
    let idx = Expr::Const(BitConst::from_u128(1u128 << 64, 65));
    let elements = vec![
        Expr::Const(BitConst::from_u64(0xAA, 8)),
        Expr::Const(BitConst::from_u64(0xBB, 8)),
    ];

    let sel_zero = Expr::Select {
        index: Box::new(idx.clone()),
        elements: elements.clone(),
        default_zero: true,
        width: 8,
    };
    assert_eq!(fold_const_expr(&sel_zero), Some(BitConst::zero(8)));

    let sel_last = Expr::Select {
        index: Box::new(idx),
        elements,
        default_zero: false,
        width: 8,
    };
    assert_eq!(
        fold_const_expr(&sel_last),
        Some(BitConst::from_u64(0xBB, 8))
    );

    // Empty elements with !default_zero must stay unchanged (None from fold_const_expr).
    let sel_empty = Expr::Select {
        index: Box::new(Expr::Const(BitConst::from_u64(0, 1))),
        elements: vec![],
        default_zero: false,
        width: 8,
    };
    assert_eq!(fold_const_expr(&sel_empty), None);
}

#[test]
fn fold_const_expr_slice_through_concat_mux_and_nested_slice() {
    // 1. Slice(Concat(Const, Const)) -> Const
    let slice_concat_const = Expr::Slice {
        operand: Box::new(Expr::Concat {
            parts: vec![
                Expr::Const(BitConst::from_u64(0xAB, 8)),
                Expr::Const(BitConst::from_u64(0xCD, 8)),
            ],
            width: 16,
        }),
        hi: 11,
        lo: 4,
    };
    assert_eq!(
        fold_const_expr(&slice_concat_const),
        Some(BitConst::from_u64(0xBC, 8))
    );

    // 2. Non-ascii malformed BitConst in Slice must not panic on byte indexing
    let malformed_slice = Expr::Slice {
        operand: Box::new(Expr::Const(BitConst {
            width: 3,
            bits: "é0".to_string(),
        })),
        hi: 1,
        lo: 0,
    };
    assert_eq!(fold_const_expr(&malformed_slice), None);

    // 3. Slice(Concat), Slice(Mux), and nested Slice(Slice) in optimize_design
    let mut m = make_simple_module(0, "SliceFoldOpt");
    m.assigns.clear();
    let cond = SignalId(10);
    let wide = SignalId(11);
    let out_concat = SignalId(12);
    let out_mux = SignalId(13);
    let out_nested = SignalId(14);
    m.signals.extend([
        IrSignal {
            id: cond,
            name: "cond".to_string(),
            kind: SignalKind::PortInput,
            width: 1,
            hw_type: HwType::Bits { width: 1 },
        },
        IrSignal {
            id: wide,
            name: "wide".to_string(),
            kind: SignalKind::PortInput,
            width: 16,
            hw_type: HwType::Bits { width: 16 },
        },
        IrSignal {
            id: out_concat,
            name: "out_concat".to_string(),
            kind: SignalKind::PortOutput,
            width: 16,
            hw_type: HwType::Bits { width: 16 },
        },
        IrSignal {
            id: out_mux,
            name: "out_mux".to_string(),
            kind: SignalKind::PortOutput,
            width: 8,
            hw_type: HwType::Bits { width: 8 },
        },
        IrSignal {
            id: out_nested,
            name: "out_nested".to_string(),
            kind: SignalKind::PortOutput,
            width: 8,
            hw_type: HwType::Bits { width: 8 },
        },
    ]);
    m.ports.extend([
        IrPort {
            signal: cond,
            name: "cond".to_string(),
            dir: PortDir::Input,
        },
        IrPort {
            signal: wide,
            name: "wide".to_string(),
            dir: PortDir::Input,
        },
        IrPort {
            signal: out_concat,
            name: "out_concat".to_string(),
            dir: PortDir::Output,
        },
        IrPort {
            signal: out_mux,
            name: "out_mux".to_string(),
            dir: PortDir::Output,
        },
        IrPort {
            signal: out_nested,
            name: "out_nested".to_string(),
            dir: PortDir::Output,
        },
    ]);

    // out_concat = Slice(Concat([0xAB (8b), Signal(1, 8b), 0xCD (8b)]), 19, 4)
    //           -> Concat([0xB (4b), Signal(1, 8b), 0xC (4b)], 16)
    m.assigns.push(IrAssign {
        lhs: LValue::Whole { signal: out_concat },
        rhs: Expr::Slice {
            operand: Box::new(Expr::Concat {
                parts: vec![
                    Expr::Const(BitConst::from_u64(0xAB, 8)),
                    Expr::Signal {
                        id: SignalId(1),
                        width: 8,
                    },
                    Expr::Const(BitConst::from_u64(0xCD, 8)),
                ],
                width: 24,
            }),
            hi: 19,
            lo: 4,
        },
    });
    // out_mux = Slice(Mux(cond, Concat([0xAA, 0xBB]), 0x1234), 7, 0) -> Mux(cond, 0xBB, 0x34)
    m.assigns.push(IrAssign {
        lhs: LValue::Whole { signal: out_mux },
        rhs: Expr::Slice {
            operand: Box::new(Expr::Mux {
                cond: Box::new(Expr::Signal { id: cond, width: 1 }),
                then_val: Box::new(Expr::Concat {
                    parts: vec![
                        Expr::Const(BitConst::from_u64(0xAA, 8)),
                        Expr::Const(BitConst::from_u64(0xBB, 8)),
                    ],
                    width: 16,
                }),
                else_val: Box::new(Expr::Const(BitConst::from_u64(0x1234, 16))),
                width: 16,
            }),
            hi: 7,
            lo: 0,
        },
    });
    // out_nested = Slice(Slice(Slice(wide, 13, 2), 9, 2), 7, 0) -> Slice(wide, 11, 4)
    m.assigns.push(IrAssign {
        lhs: LValue::Whole { signal: out_nested },
        rhs: Expr::Slice {
            operand: Box::new(Expr::Slice {
                operand: Box::new(Expr::Slice {
                    operand: Box::new(Expr::Signal {
                        id: wide,
                        width: 16,
                    }),
                    hi: 13,
                    lo: 2,
                }),
                hi: 9,
                lo: 2,
            }),
            hi: 7,
            lo: 0,
        },
    });
    // Drive unused `out` port so everything stays valid
    m.assigns.push(IrAssign {
        lhs: LValue::Whole { signal: SignalId(3) },
        rhs: Expr::Signal {
            id: SignalId(1),
            width: 8,
        },
    });

    let mut design = IrDesign {
        schema_version: IR_SCHEMA_VERSION,
        top_modules: vec![ModuleId(0)],
        modules: vec![m],
        module_locs: Default::default(),
        module_timing: Default::default(),
        module_debug: Default::default(),
    };
    assert_eq!(verify_design(&design), Ok(()));
    optimize_design(&mut design);
    assert_eq!(verify_design(&design), Ok(()));

    let opt = &design.modules[0];
    assert_eq!(
        opt.assigns[0].rhs,
        Expr::Concat {
            parts: vec![
                Expr::Const(BitConst::from_u64(0xB, 4)),
                Expr::Signal {
                    id: SignalId(1),
                    width: 8,
                },
                Expr::Const(BitConst::from_u64(0xC, 4)),
            ],
            width: 16,
        }
    );
    assert_eq!(
        opt.assigns[1].rhs,
        Expr::Mux {
            cond: Box::new(Expr::Signal { id: cond, width: 1 }),
            then_val: Box::new(Expr::Const(BitConst::from_u64(0xBB, 8))),
            else_val: Box::new(Expr::Const(BitConst::from_u64(0x34, 8))),
            width: 8,
        }
    );
    assert_eq!(
        opt.assigns[2].rhs,
        Expr::Slice {
            operand: Box::new(Expr::Signal {
                id: wide,
                width: 16,
            }),
            hi: 11,
            lo: 4,
        }
    );
}

#[test]
fn eliminate_dead_wires_handles_long_wire_chain_and_multi_slice_drivers() {
    let mut m = make_simple_module(0, "LongDceChain");
    m.assigns.clear();

    let mut prev_live = SignalId(1);
    for i in 0..1000u32 {
        let sid = SignalId(100 + i);
        m.signals.push(IrSignal {
            id: sid,
            name: format!("live_{i}"),
            kind: SignalKind::Wire,
            width: 8,
            hw_type: HwType::Bits { width: 8 },
        });
        m.assigns.push(IrAssign {
            lhs: LValue::Whole { signal: sid },
            rhs: Expr::Binary {
                op: BinaryOp::BitXor,
                lhs: Box::new(Expr::Signal {
                    id: prev_live,
                    width: 8,
                }),
                rhs: Box::new(Expr::Const(BitConst::from_u64(1, 8))),
                width: 8,
            },
        });
        prev_live = sid;
    }

    let mut prev_dead = SignalId(2);
    for i in 0..1000u32 {
        let sid = SignalId(2000 + i);
        m.signals.push(IrSignal {
            id: sid,
            name: format!("dead_{i}"),
            kind: SignalKind::Wire,
            width: 8,
            hw_type: HwType::Bits { width: 8 },
        });
        m.assigns.push(IrAssign {
            lhs: LValue::Whole { signal: sid },
            rhs: Expr::Binary {
                op: BinaryOp::BitXor,
                lhs: Box::new(Expr::Signal {
                    id: prev_dead,
                    width: 8,
                }),
                rhs: Box::new(Expr::Const(BitConst::from_u64(2, 8))),
                width: 8,
            },
        });
        prev_dead = sid;
    }

    let multi = SignalId(5000);
    m.signals.push(IrSignal {
        id: multi,
        name: "multi_slice".to_string(),
        kind: SignalKind::Wire,
        width: 8,
        hw_type: HwType::Bits { width: 8 },
    });
    m.assigns.push(IrAssign {
        lhs: LValue::Slice {
            signal: multi,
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
    });
    m.assigns.push(IrAssign {
        lhs: LValue::Slice {
            signal: multi,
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
    });
    m.assigns.push(IrAssign {
        lhs: LValue::Whole { signal: SignalId(3) },
        rhs: Expr::Binary {
            op: BinaryOp::BitXor,
            lhs: Box::new(Expr::Signal {
                id: prev_live,
                width: 8,
            }),
            rhs: Box::new(Expr::Signal {
                id: multi,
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
        module_debug: Default::default(),
    };
    assert_eq!(verify_design(&design), Ok(()));
    optimize_design(&mut design);
    assert_eq!(verify_design(&design), Ok(()));

    let opt = &design.modules[0];
    for i in 0..1000u32 {
        assert!(
            opt.signal(SignalId(100 + i)).is_some(),
            "live chain wire {i} must survive"
        );
        assert!(
            opt.signal(SignalId(2000 + i)).is_none(),
            "dead chain wire {i} must be pruned"
        );
    }
    assert!(opt.signal(multi).is_some());
    assert_eq!(
        opt.assigns
            .iter()
            .filter(|a| a.lhs.signal() == multi)
            .count(),
        2
    );
    assert_eq!(opt.assigns.len(), 1003);
}

#[test]
fn fold_expr_handles_deep_nested_identity_wrappers() {
    let wrap_identity_1500 = |mut expr: Expr| -> Expr {
        for i in 0..1500u32 {
            expr = match i % 5 {
                0 => Expr::ZeroExtend {
                    operand: Box::new(expr),
                    width: 8,
                },
                1 => Expr::SignExtend {
                    operand: Box::new(expr),
                    width: 8,
                },
                2 => Expr::Slice {
                    operand: Box::new(expr),
                    hi: 7,
                    lo: 0,
                },
                3 => Expr::Repeat {
                    operand: Box::new(expr),
                    count: 1,
                    width: 8,
                },
                _ => Expr::Mux {
                    cond: Box::new(Expr::Const(BitConst::from_u64(1, 1))),
                    then_val: Box::new(expr),
                    else_val: Box::new(Expr::Const(BitConst::zero(8))),
                    width: 8,
                },
            };
        }
        expr
    };

    let const_wrapped = wrap_identity_1500(Expr::Const(BitConst::from_u64(0x5A, 8)));
    assert_eq!(
        fold_const_expr(&const_wrapped),
        Some(BitConst::from_u64(0x5A, 8))
    );
    drop_expr_iteratively(const_wrapped);

    let mut m = make_simple_module(0, "DeepIdentity");
    m.assigns.clear();
    m.assigns.push(IrAssign {
        lhs: LValue::Whole { signal: SignalId(3) },
        rhs: wrap_identity_1500(Expr::Signal {
            id: SignalId(1),
            width: 8,
        }),
    });
    let mut design = IrDesign {
        schema_version: IR_SCHEMA_VERSION,
        top_modules: vec![ModuleId(0)],
        modules: vec![m],
        module_locs: Default::default(),
        module_timing: Default::default(),
        module_debug: Default::default(),
    };
    assert_eq!(verify_design(&design), Ok(()));
    optimize_design(&mut design);
    assert_eq!(verify_design(&design), Ok(()));
    assert_eq!(
        design.modules[0].assigns[0].rhs,
        Expr::Signal {
            id: SignalId(1),
            width: 8,
        }
    );
}

#[test]
fn verifier_handles_many_sliced_outputs_and_cross_instance_feedthrough() {
    let clk = SignalId(0);
    let x = SignalId(1);
    let reg_out = SignalId(2);
    let mut child_ports = vec![
        IrPort {
            signal: clk,
            name: "clk".to_string(),
            dir: PortDir::Input,
        },
        IrPort {
            signal: x,
            name: "x".to_string(),
            dir: PortDir::Input,
        },
        IrPort {
            signal: reg_out,
            name: "reg_out".to_string(),
            dir: PortDir::Output,
        },
    ];
    let mut child_signals = vec![
        IrSignal {
            id: clk,
            name: "clk".to_string(),
            kind: SignalKind::PortInput,
            width: 1,
            hw_type: HwType::Clock,
        },
        IrSignal {
            id: x,
            name: "x".to_string(),
            kind: SignalKind::PortInput,
            width: 64,
            hw_type: HwType::Bits { width: 64 },
        },
        IrSignal {
            id: reg_out,
            name: "reg_out".to_string(),
            kind: SignalKind::PortOutput,
            width: 64,
            hw_type: HwType::Bits { width: 64 },
        },
        IrSignal {
            id: SignalId(3),
            name: "reg_state".to_string(),
            kind: SignalKind::Reg,
            width: 64,
            hw_type: HwType::Bits { width: 64 },
        },
    ];
    let mut child_assigns = vec![IrAssign {
        lhs: LValue::Whole { signal: reg_out },
        rhs: Expr::Signal {
            id: SignalId(3),
            width: 64,
        },
    }];
    for i in 0..64u32 {
        let osid = SignalId(10 + i);
        child_ports.push(IrPort {
            signal: osid,
            name: format!("o{i}"),
            dir: PortDir::Output,
        });
        child_signals.push(IrSignal {
            id: osid,
            name: format!("o{i}"),
            kind: SignalKind::PortOutput,
            width: 1,
            hw_type: HwType::Bits { width: 1 },
        });
        child_assigns.push(IrAssign {
            lhs: LValue::Whole { signal: osid },
            rhs: Expr::Slice {
                operand: Box::new(Expr::Signal { id: x, width: 64 }),
                hi: i,
                lo: i,
            },
        });
    }
    let child = IrModule {
        id: ModuleId(1),
        name: "WideSlicedChild".to_string(),
        source_name: "WideSlicedChild".to_string(),
        is_top: false,
        ports: child_ports,
        interfaces: vec![],
        signals: child_signals,
        instances: vec![],
        assigns: child_assigns,
        comb_blocks: vec![],
        seq_blocks: vec![IrSeqBlock {
            name: None,
            clock: clk,
            edge: ClockEdge::Posedge,
            reset: None,
            stmts: vec![Stmt::Assign {
                lhs: LValue::Whole {
                    signal: SignalId(3),
                },
                rhs: Expr::Signal { id: x, width: 64 },
            }],
        }],
        implementation: Implementation::Rtl,
        properties: vec![],
    };

    let build_parent = |cyclic: bool| {
        let mut p = make_simple_module(0, if cyclic { "ParentCyclic" } else { "ParentAcyclic" });
        p.assigns.clear();
        let in64 = SignalId(10);
        let u_x = SignalId(11);
        let u_reg = SignalId(12);
        let out64 = SignalId(13);
        p.ports.push(IrPort {
            signal: in64,
            name: "in64".to_string(),
            dir: PortDir::Input,
        });
        p.ports.push(IrPort {
            signal: out64,
            name: "out64".to_string(),
            dir: PortDir::Output,
        });
        p.signals.extend([
            IrSignal {
                id: in64,
                name: "in64".to_string(),
                kind: SignalKind::PortInput,
                width: 64,
                hw_type: HwType::Bits { width: 64 },
            },
            IrSignal {
                id: u_x,
                name: "u_x".to_string(),
                kind: SignalKind::Wire,
                width: 64,
                hw_type: HwType::Bits { width: 64 },
            },
            IrSignal {
                id: u_reg,
                name: "u_reg".to_string(),
                kind: SignalKind::Wire,
                width: 64,
                hw_type: HwType::Bits { width: 64 },
            },
            IrSignal {
                id: out64,
                name: "out64".to_string(),
                kind: SignalKind::PortOutput,
                width: 64,
                hw_type: HwType::Bits { width: 64 },
            },
        ]);
        let mut conns = vec![
            ("clk".to_string(), SignalId(0)),
            ("x".to_string(), u_x),
            ("reg_out".to_string(), u_reg),
        ];
        let mut u_o_sids = Vec::with_capacity(64);
        for i in 0..64u32 {
            let sid = SignalId(100 + i);
            u_o_sids.push(sid);
            p.signals.push(IrSignal {
                id: sid,
                name: format!("u_o_{i}"),
                kind: SignalKind::Wire,
                width: 1,
                hw_type: HwType::Bits { width: 1 },
            });
            conns.push((format!("o{i}"), sid));
        }
        p.instances.push(IrInstance {
            name: "u".to_string(),
            module: ModuleId(1),
            connections: conns,
        });
        // Lower 32 bits of u_x come from in64[31:0]; bit 32..63 come from u_o_0..31 (acyclic),
        // or if `cyclic`, bit 17 of u_x also depends on u_o_17 (loop!).
        p.assigns.push(IrAssign {
            lhs: LValue::Slice {
                signal: u_x,
                lo: 0,
                width: 32,
            },
            rhs: if cyclic {
                Expr::Concat {
                    parts: vec![
                        Expr::Slice {
                            operand: Box::new(Expr::Signal {
                                id: in64,
                                width: 64,
                            }),
                            hi: 31,
                            lo: 18,
                        },
                        Expr::Signal {
                            id: u_o_sids[17],
                            width: 1,
                        },
                        Expr::Slice {
                            operand: Box::new(Expr::Signal {
                                id: in64,
                                width: 64,
                            }),
                            hi: 16,
                            lo: 0,
                        },
                    ],
                    width: 32,
                }
            } else {
                Expr::Slice {
                    operand: Box::new(Expr::Signal {
                        id: in64,
                        width: 64,
                    }),
                    hi: 31,
                    lo: 0,
                }
            },
        });
        for i in 0..32u32 {
            p.assigns.push(IrAssign {
                lhs: LValue::Slice {
                    signal: u_x,
                    lo: 32 + i,
                    width: 1,
                },
                rhs: Expr::Signal {
                    id: u_o_sids[i as usize],
                    width: 1,
                },
            });
        }
        p.assigns.push(IrAssign {
            lhs: LValue::Whole { signal: out64 },
            rhs: Expr::Binary {
                op: BinaryOp::BitXor,
                lhs: Box::new(Expr::Signal {
                    id: u_reg,
                    width: 64,
                }),
                rhs: Box::new(Expr::Concat {
                    parts: u_o_sids
                        .iter()
                        .rev()
                        .map(|&id| Expr::Signal { id, width: 1 })
                        .collect(),
                    width: 64,
                }),
                width: 64,
            },
        });
        p.assigns.push(IrAssign {
            lhs: LValue::Whole { signal: SignalId(3) },
            rhs: Expr::Signal {
                id: SignalId(1),
                width: 8,
            },
        });
        p
    };

    let acyclic_design = IrDesign {
        schema_version: IR_SCHEMA_VERSION,
        top_modules: vec![ModuleId(0)],
        modules: vec![child.clone(), build_parent(false)],
        module_locs: Default::default(),
        module_timing: Default::default(),
        module_debug: Default::default(),
    };
    assert_eq!(verify_design(&acyclic_design), Ok(()));

    let cyclic_design = IrDesign {
        schema_version: IR_SCHEMA_VERSION,
        top_modules: vec![ModuleId(0)],
        modules: vec![child, build_parent(true)],
        module_locs: Default::default(),
        module_timing: Default::default(),
        module_debug: Default::default(),
    };
    let errs = verify_design(&cyclic_design).unwrap_err();
    assert!(
        errs.iter()
            .any(|e| e.message.contains("combinational loop")),
        "expected combinational loop error, got: {errs:?}"
    );
}

#[test]
fn verifier_merges_same_source_drives_and_caches_child_ports() {
    // Part 1: 2,000-arm Stmt::Case + 64 out-of-order adjacent 8-bit slices on 512-bit Reg.
    let make_reg_module = |omit_slice: Option<u32>, second_seq_slice: Option<u32>| {
        let mut m = make_simple_module(0, "SameSourceMerge");
        m.assigns.clear();
        let sel = SignalId(10);
        let reg_big = SignalId(11);
        let out_big = SignalId(12);
        m.ports.push(IrPort {
            signal: sel,
            name: "sel".to_string(),
            dir: PortDir::Input,
        });
        m.ports.push(IrPort {
            signal: out_big,
            name: "out_big".to_string(),
            dir: PortDir::Output,
        });
        m.signals.extend([
            IrSignal {
                id: sel,
                name: "sel".to_string(),
                kind: SignalKind::PortInput,
                width: 11,
                hw_type: HwType::Bits { width: 11 },
            },
            IrSignal {
                id: reg_big,
                name: "reg_big".to_string(),
                kind: SignalKind::Reg,
                width: 512,
                hw_type: HwType::Bits { width: 512 },
            },
            IrSignal {
                id: out_big,
                name: "out_big".to_string(),
                kind: SignalKind::PortOutput,
                width: 512,
                hw_type: HwType::Bits { width: 512 },
            },
        ]);
        m.assigns.push(IrAssign {
            lhs: LValue::Whole { signal: out_big },
            rhs: Expr::Signal {
                id: reg_big,
                width: 512,
            },
        });
        m.assigns.push(IrAssign {
            lhs: LValue::Whole { signal: SignalId(3) },
            rhs: Expr::Signal {
                id: SignalId(1),
                width: 8,
            },
        });

        let mut case_items = Vec::with_capacity(2000);
        for i in 0..2000u64 {
            case_items.push(CaseItem {
                patterns: vec![BitConst::from_u64(i, 11)],
                stmts: vec![Stmt::Assign {
                    lhs: LValue::Slice {
                        signal: reg_big,
                        lo: 0,
                        width: 8,
                    },
                    rhs: Expr::Const(BitConst::from_u64(i & 0xff, 8)),
                }],
            });
        }
        let mut stmts = vec![Stmt::Case {
            scrutinee: Expr::Signal {
                id: sel,
                width: 11,
            },
            unique: false,
            items: case_items,
            default: vec![],
        }];
        // Out-of-order: even slices first, then odd slices
        for parity in [0u32, 1u32] {
            for i in (parity..64).step_by(2) {
                if omit_slice == Some(i) {
                    continue;
                }
                stmts.push(Stmt::Assign {
                    lhs: LValue::Slice {
                        signal: reg_big,
                        lo: i * 8,
                        width: 8,
                    },
                    rhs: Expr::Const(BitConst::from_u64(u64::from(i), 8)),
                });
            }
        }
        let mut seq_blocks = vec![IrSeqBlock {
            name: Some("blk0".into()),
            clock: SignalId(0),
            edge: ClockEdge::Posedge,
            reset: None,
            stmts,
        }];
        if let Some(slice_idx) = second_seq_slice {
            seq_blocks.push(IrSeqBlock {
                name: Some("blk1".into()),
                clock: SignalId(0),
                edge: ClockEdge::Posedge,
                reset: None,
                stmts: vec![Stmt::Assign {
                    lhs: LValue::Slice {
                        signal: reg_big,
                        lo: slice_idx * 8,
                        width: 8,
                    },
                    rhs: Expr::Const(BitConst::from_u64(0xFF, 8)),
                }],
            });
        }
        m.seq_blocks = seq_blocks;
        IrDesign {
            schema_version: IR_SCHEMA_VERSION,
            top_modules: vec![ModuleId(0)],
            modules: vec![m],
            module_locs: Default::default(),
            module_timing: Default::default(),
            module_debug: Default::default(),
        }
    };

    assert_eq!(verify_design(&make_reg_module(None, None)), Ok(()));
    let conflict_errs = verify_design(&make_reg_module(None, Some(25))).unwrap_err();
    assert!(
        conflict_errs
            .iter()
            .any(|e| e.message.contains("multiple/conflicting drivers")
                && e.message.contains("[200..208]")),
        "expected conflict on bits [200..208], got: {conflict_errs:?}"
    );
    // Leaving a gap at slice 62 and having seq_block #1 drive only slice 62 succeeds.
    assert_eq!(verify_design(&make_reg_module(Some(62), Some(62))), Ok(()));

    // Part 2: many child ports cached in child_port_maps.
    let mut child_ports = Vec::new();
    let mut child_signals = Vec::new();
    for i in 0..64u32 {
        let sid = SignalId(i);
        child_ports.push(IrPort {
            signal: sid,
            name: format!("p{i}"),
            dir: PortDir::Input,
        });
        child_signals.push(IrSignal {
            id: sid,
            name: format!("p{i}"),
            kind: SignalKind::PortInput,
            width: 8,
            hw_type: HwType::Bits { width: 8 },
        });
    }
    let q_id = SignalId(64);
    child_ports.push(IrPort {
        signal: q_id,
        name: "q".to_string(),
        dir: PortDir::Output,
    });
    child_signals.push(IrSignal {
        id: q_id,
        name: "q".to_string(),
        kind: SignalKind::PortOutput,
        width: 8,
        hw_type: HwType::Bits { width: 8 },
    });
    let child = IrModule {
        id: ModuleId(1),
        name: "ManyPortsChild".to_string(),
        source_name: "ManyPortsChild".to_string(),
        is_top: false,
        ports: child_ports,
        interfaces: vec![],
        signals: child_signals,
        instances: vec![],
        assigns: vec![IrAssign {
            lhs: LValue::Whole { signal: q_id },
            rhs: Expr::Signal {
                id: SignalId(0),
                width: 8,
            },
        }],
        comb_blocks: vec![],
        seq_blocks: vec![],
        implementation: Implementation::Rtl,
        properties: vec![],
    };

    let mut parent_ok = make_simple_module(0, "ParentManyPortsOk");
    let mut conns_ok: Vec<(String, SignalId)> =
        (0..64).map(|i| (format!("p{i}"), SignalId(1))).collect();
    conns_ok.push(("q".to_string(), SignalId(10)));
    parent_ok.signals.push(IrSignal {
        id: SignalId(10),
        name: "u_q".to_string(),
        kind: SignalKind::Wire,
        width: 8,
        hw_type: HwType::Bits { width: 8 },
    });
    parent_ok.instances.push(IrInstance {
        name: "u".to_string(),
        module: ModuleId(1),
        connections: conns_ok,
    });
    assert_eq!(
        verify_design(&IrDesign {
            schema_version: IR_SCHEMA_VERSION,
            top_modules: vec![ModuleId(0)],
            modules: vec![child.clone(), parent_ok],
            module_locs: Default::default(),
            module_timing: Default::default(),
            module_debug: Default::default(),
        }),
        Ok(())
    );

    let mut parent_bad = make_simple_module(0, "ParentManyPortsBad");
    parent_bad.signals.push(IrSignal {
        id: SignalId(10),
        name: "u_q".to_string(),
        kind: SignalKind::Wire,
        width: 8,
        hw_type: HwType::Bits { width: 8 },
    });
    parent_bad.signals.push(IrSignal {
        id: SignalId(11),
        name: "narrow".to_string(),
        kind: SignalKind::Wire,
        width: 4,
        hw_type: HwType::Bits { width: 4 },
    });
    parent_bad.assigns.push(IrAssign {
        lhs: LValue::Whole {
            signal: SignalId(11),
        },
        rhs: Expr::Const(BitConst::zero(4)),
    });
    let mut conns_bad: Vec<(String, SignalId)> = (0..64)
        .filter(|&i| i != 2) // missing input p2
        .map(|i| {
            let sid = if i == 1 { SignalId(11) } else { SignalId(1) }; // width mismatch on p1
            (format!("p{i}"), sid)
        })
        .collect();
    conns_bad.push(("p0".to_string(), SignalId(1))); // duplicate p0
    conns_bad.push(("bogus".to_string(), SignalId(1))); // unknown port
    conns_bad.push(("q".to_string(), SignalId(10)));
    parent_bad.instances.push(IrInstance {
        name: "u".to_string(),
        module: ModuleId(1),
        connections: conns_bad,
    });
    let bad_errs = verify_design(&IrDesign {
        schema_version: IR_SCHEMA_VERSION,
        top_modules: vec![ModuleId(0)],
        modules: vec![child, parent_bad],
        module_locs: Default::default(),
        module_timing: Default::default(),
        module_debug: Default::default(),
    })
    .unwrap_err();
    assert!(
        bad_errs
            .iter()
            .any(|e| e.message.contains("connects port 'p0' multiple times")),
        "expected duplicate port error, got: {bad_errs:?}"
    );
    assert!(
        bad_errs
            .iter()
            .any(|e| e.message.contains("connects unknown port 'bogus'")),
        "expected unknown port error, got: {bad_errs:?}"
    );
    assert!(
        bad_errs
            .iter()
            .any(|e| e.message.contains("port 'p1' width mismatch")),
        "expected width mismatch error, got: {bad_errs:?}"
    );
    assert!(
        bad_errs
            .iter()
            .any(|e| e.message.contains("missing connection for input port 'p2'")),
        "expected missing port error, got: {bad_errs:?}"
    );
}

#[test]
fn hw_type_bit_range_and_layout_helpers() {
    let op_enum = HwType::Enum {
        name: "AluOp".into(),
        width: 3,
        variants: vec![
            EnumVariant {
                name: "Add".into(),
                value: 0,
            },
            EnumVariant {
                name: "Sub".into(),
                value: 1,
            },
        ],
    };
    let req_struct = HwType::Struct {
        name: "AluReq".into(),
        fields: vec![
            StructField {
                name: "op".into(),
                ty: op_enum.clone(),
            },
            StructField {
                name: "a".into(),
                ty: HwType::Int { width: 16 },
            },
            StructField {
                name: "b".into(),
                ty: HwType::Int { width: 16 },
            },
        ],
    };
    let opt_req = HwType::Union {
        name: "Option".into(),
        tag_width: 1,
        data_width: req_struct.width(),
        variants: vec![
            UnionVariant {
                name: "Invalid".into(),
                tag: 0,
                payload: None,
            },
            UnionVariant {
                name: "Valid".into(),
                tag: 1,
                payload: Some(req_struct.clone()),
            },
        ],
    };
    let arr_ty = HwType::Array {
        element: Box::new(req_struct.clone()),
        length: 4,
    };

    assert_eq!(req_struct.describe_bit_range(0, 3), Some("op".into()));
    assert_eq!(req_struct.describe_bit_range(3, 16), Some("a".into()));
    assert_eq!(req_struct.describe_bit_range(0, 19), None);
    assert_eq!(req_struct.describe_bit_range(0, 35), None);

    assert_eq!(opt_req.describe_bit_range(0, 1), Some("tag".into()));
    assert_eq!(opt_req.describe_bit_range(1, 3), Some("data_op".into()));
    assert_eq!(arr_ty.describe_bit_range(35, 35), Some("1".into()));
    assert_eq!(arr_ty.describe_bit_range(38, 16), Some("1_a".into()));

    assert_eq!(
        req_struct.format_bit_range_path("req", 3, 16),
        Some("req.a".into())
    );
    assert_eq!(
        opt_req.format_bit_range_path("in", 0, 1),
        Some("in.tag".into())
    );
    assert_eq!(
        opt_req.format_bit_range_path("in", 4, 16),
        Some("in.Valid.a".into())
    );
    assert_eq!(
        arr_ty.format_bit_range_path("slots", 38, 8),
        Some("slots[1].a{7:0}".into())
    );

    assert_eq!(req_struct.resolve_slice_type(0, 3), Some(&op_enum));
    assert_eq!(opt_req.resolve_slice_type(1, 3), Some(&op_enum));
    assert_eq!(opt_req.resolve_union_tag(0, 1), Some(&opt_req));

    assert_eq!(
        req_struct.describe_layout(),
        Some("AluReq { op[2:0], a[18:3], b[34:19] }".into())
    );
    assert_eq!(
        opt_req.describe_layout(),
        Some("Option(AluReq) { tag[0]: 0=Invalid 1=Valid, Valid[35:1] }".into())
    );
    assert_eq!(
        op_enum.describe_layout(),
        Some("enum AluOp { 0=Add, 1=Sub }".into())
    );
    assert_eq!(HwType::Bits { width: 8 }.describe_layout(), None);
}

#[test]
fn copy_propagate_preserves_user_name_and_folds_output_alias() {
    let mut design = IrDesign::new();
    let m = IrModule {
        id: ModuleId(0),
        name: "Top".into(),
        source_name: "Top".into(),
        is_top: true,
        ports: vec![
            IrPort {
                signal: SignalId(0),
                name: "sel".into(),
                dir: PortDir::Input,
            },
            IrPort {
                signal: SignalId(1),
                name: "y".into(),
                dir: PortDir::Output,
            },
            IrPort {
                signal: SignalId(2),
                name: "z".into(),
                dir: PortDir::Output,
            },
        ],
        interfaces: vec![],
        signals: vec![
            IrSignal {
                id: SignalId(0),
                name: "sel".into(),
                kind: SignalKind::PortInput,
                width: 1,
                hw_type: HwType::Bits { width: 1 },
            },
            IrSignal {
                id: SignalId(1),
                name: "y".into(),
                kind: SignalKind::PortOutput,
                width: 8,
                hw_type: HwType::Int { width: 8 },
            },
            IrSignal {
                id: SignalId(2),
                name: "z".into(),
                kind: SignalKind::PortOutput,
                width: 8,
                hw_type: HwType::Int { width: 8 },
            },
            IrSignal {
                id: SignalId(3),
                name: "_case_0".into(),
                kind: SignalKind::Wire,
                width: 8,
                hw_type: HwType::Bits { width: 8 },
            },
            IrSignal {
                id: SignalId(4),
                name: "decoded".into(),
                kind: SignalKind::Wire,
                width: 8,
                hw_type: HwType::Enum {
                    name: "Mode".into(),
                    width: 8,
                    variants: vec![],
                },
            },
            IrSignal {
                id: SignalId(5),
                name: "_match_0".into(),
                kind: SignalKind::Wire,
                width: 8,
                hw_type: HwType::Int { width: 8 },
            },
        ],
        instances: vec![],
        assigns: vec![
            IrAssign {
                lhs: LValue::Whole { signal: SignalId(4) },
                rhs: Expr::Signal {
                    id: SignalId(3),
                    width: 8,
                },
            },
            IrAssign {
                lhs: LValue::Whole { signal: SignalId(1) },
                rhs: Expr::Signal {
                    id: SignalId(4),
                    width: 8,
                },
            },
            IrAssign {
                lhs: LValue::Whole { signal: SignalId(2) },
                rhs: Expr::Signal {
                    id: SignalId(5),
                    width: 8,
                },
            },
        ],
        comb_blocks: vec![IrCombBlock {
            name: None,
            stmts: vec![
                Stmt::If {
                    cond: Expr::Signal {
                        id: SignalId(0),
                        width: 1,
                    },
                    then_stmts: vec![Stmt::Assign {
                        lhs: LValue::Whole { signal: SignalId(3) },
                        rhs: Expr::Const(BitConst::from_u64(1, 8)),
                    }],
                    else_stmts: vec![Stmt::Assign {
                        lhs: LValue::Whole { signal: SignalId(3) },
                        rhs: Expr::Const(BitConst::from_u64(2, 8)),
                    }],
                },
                Stmt::If {
                    cond: Expr::Signal {
                        id: SignalId(0),
                        width: 1,
                    },
                    then_stmts: vec![Stmt::Assign {
                        lhs: LValue::Whole { signal: SignalId(5) },
                        rhs: Expr::Const(BitConst::from_u64(3, 8)),
                    }],
                    else_stmts: vec![Stmt::Assign {
                        lhs: LValue::Whole { signal: SignalId(5) },
                        rhs: Expr::Const(BitConst::from_u64(4, 8)),
                    }],
                },
            ],
        }],
        seq_blocks: vec![],
        implementation: Implementation::Rtl,
        properties: vec![],
    };
    let mut dbg = IrModuleDebug::default();
    dbg.synthetic_signals.insert(SignalId(3));
    dbg.synthetic_signals.insert(SignalId(5));
    design.top_modules.push(ModuleId(0));
    design.modules.push(m);
    design.module_debug.insert(ModuleId(0), dbg);

    optimize_design(&mut design);
    assert_eq!(verify_design(&design), Ok(()));

    let opt_m = &design.modules[0];
    let sig3 = opt_m.signal(SignalId(3)).expect("decoded target survives");
    assert_eq!(sig3.name, "decoded");
    assert!(matches!(sig3.hw_type, HwType::Enum { .. }));
    assert!(opt_m.signal(SignalId(4)).is_none(), "alias wire eliminated");
    assert!(
        opt_m.signal(SignalId(5)).is_none(),
        "output port temp _match_0 eliminated"
    );
    assert!(!design.module_debug[&ModuleId(0)]
        .synthetic_signals
        .contains(&SignalId(3)));
}

#[test]
fn algebraic_folding_simplifies_identities_preserves_onehot_and_folds_stmts() {
    let mut m = make_simple_module(0, "AlgFold");
    m.signals = vec![
        IrSignal {
            id: SignalId(0),
            name: "a".into(),
            kind: SignalKind::PortInput,
            width: 8,
            hw_type: HwType::Bits { width: 8 },
        },
        IrSignal {
            id: SignalId(1),
            name: "b".into(),
            kind: SignalKind::PortInput,
            width: 8,
            hw_type: HwType::Bits { width: 8 },
        },
        IrSignal {
            id: SignalId(2),
            name: "c".into(),
            kind: SignalKind::PortInput,
            width: 1,
            hw_type: HwType::Bits { width: 1 },
        },
        IrSignal {
            id: SignalId(3),
            name: "out_add".into(),
            kind: SignalKind::PortOutput,
            width: 8,
            hw_type: HwType::Bits { width: 8 },
        },
        IrSignal {
            id: SignalId(4),
            name: "out_concat".into(),
            kind: SignalKind::PortOutput,
            width: 8,
            hw_type: HwType::Bits { width: 8 },
        },
        IrSignal {
            id: SignalId(5),
            name: "out_neg".into(),
            kind: SignalKind::PortOutput,
            width: 8,
            hw_type: HwType::Bits { width: 8 },
        },
        IrSignal {
            id: SignalId(6),
            name: "out_or".into(),
            kind: SignalKind::PortOutput,
            width: 1,
            hw_type: HwType::Bits { width: 1 },
        },
        IrSignal {
            id: SignalId(7),
            name: "out_comb".into(),
            kind: SignalKind::PortOutput,
            width: 8,
            hw_type: HwType::Bits { width: 8 },
        },
    ];
    m.ports = vec![
        IrPort {
            signal: SignalId(0),
            name: "a".into(),
            dir: PortDir::Input,
        },
        IrPort {
            signal: SignalId(1),
            name: "b".into(),
            dir: PortDir::Input,
        },
        IrPort {
            signal: SignalId(2),
            name: "c".into(),
            dir: PortDir::Input,
        },
        IrPort {
            signal: SignalId(3),
            name: "out_add".into(),
            dir: PortDir::Output,
        },
        IrPort {
            signal: SignalId(4),
            name: "out_concat".into(),
            dir: PortDir::Output,
        },
        IrPort {
            signal: SignalId(5),
            name: "out_neg".into(),
            dir: PortDir::Output,
        },
        IrPort {
            signal: SignalId(6),
            name: "out_or".into(),
            dir: PortDir::Output,
        },
        IrPort {
            signal: SignalId(7),
            name: "out_comb".into(),
            dir: PortDir::Output,
        },
    ];

    let sig_a = Expr::Signal {
        id: SignalId(0),
        width: 8,
    };
    let sig_b = Expr::Signal {
        id: SignalId(1),
        width: 8,
    };
    let sig_c = Expr::Signal {
        id: SignalId(2),
        width: 1,
    };

    m.assigns = vec![
        // a + 0 -> a
        IrAssign {
            lhs: LValue::Whole { signal: SignalId(3) },
            rhs: Expr::Binary {
                op: BinaryOp::Add,
                lhs: Box::new(sig_a.clone()),
                rhs: Box::new(Expr::Const(BitConst::zero(8))),
                width: 8,
            },
        },
        // a[7:4] ++ a[3:0] -> a
        IrAssign {
            lhs: LValue::Whole { signal: SignalId(4) },
            rhs: Expr::Concat {
                parts: vec![
                    Expr::Slice {
                        operand: Box::new(sig_a.clone()),
                        hi: 7,
                        lo: 4,
                    },
                    Expr::Slice {
                        operand: Box::new(sig_a.clone()),
                        hi: 3,
                        lo: 0,
                    },
                ],
                width: 8,
            },
        },
        // Preserve 0 - a (matched by neo-sim one-hot pattern finder).
        IrAssign {
            lhs: LValue::Whole { signal: SignalId(5) },
            rhs: Expr::Binary {
                op: BinaryOp::Sub,
                lhs: Box::new(Expr::Const(BitConst::zero(8))),
                rhs: Box::new(sig_a.clone()),
                width: 8,
            },
        },
        // a[0] | a[1] -> |a[1:0]
        IrAssign {
            lhs: LValue::Whole { signal: SignalId(6) },
            rhs: Expr::Binary {
                op: BinaryOp::BitOr,
                lhs: Box::new(Expr::Slice {
                    operand: Box::new(sig_a.clone()),
                    hi: 0,
                    lo: 0,
                }),
                rhs: Box::new(Expr::Slice {
                    operand: Box::new(sig_a.clone()),
                    hi: 1,
                    lo: 1,
                }),
                width: 1,
            },
        },
    ];
    m.comb_blocks = vec![IrCombBlock {
        name: None,
        stmts: vec![
            Stmt::Assign {
                lhs: LValue::Whole { signal: SignalId(7) },
                rhs: sig_b.clone(),
            },
            Stmt::If {
                cond: Expr::Binary {
                    op: BinaryOp::Eq,
                    lhs: Box::new(sig_c.clone()),
                    rhs: Box::new(Expr::Const(BitConst::from_u64(0, 1))),
                    width: 1,
                },
                then_stmts: vec![],
                else_stmts: vec![Stmt::Assign {
                    lhs: LValue::Whole { signal: SignalId(7) },
                    rhs: Expr::Mux {
                        cond: Box::new(Expr::Unary {
                            op: UnaryOp::LogNot,
                            operand: Box::new(sig_c),
                            width: 1,
                        }),
                        then_val: Box::new(sig_b),
                        else_val: Box::new(sig_a),
                        width: 8,
                    },
                }],
            },
        ],
    }];

    let mut design = IrDesign::new();
    design.top_modules.push(ModuleId(0));
    design.modules.push(m);
    optimize_design(&mut design);
    assert_eq!(verify_design(&design), Ok(()));

    let opt_m = &design.modules[0];
    assert_eq!(
        opt_m.assigns[0].rhs,
        Expr::Signal {
            id: SignalId(0),
            width: 8
        }
    );
    assert_eq!(
        opt_m.assigns[1].rhs,
        Expr::Signal {
            id: SignalId(0),
            width: 8
        }
    );
    assert!(matches!(
        opt_m.assigns[2].rhs,
        Expr::Binary {
            op: BinaryOp::Sub,
            ..
        }
    ));
    assert!(matches!(
        opt_m.assigns[3].rhs,
        Expr::Unary {
            op: UnaryOp::RedOr,
            ..
        }
    ));
    let Stmt::If {
        cond,
        then_stmts,
        else_stmts,
    } = &opt_m.comb_blocks[0].stmts[1]
    else {
        panic!("expected simplified If");
    };
    assert!(else_stmts.is_empty());
    assert_eq!(
        *cond,
        Expr::Signal {
            id: SignalId(2),
            width: 1
        }
    );
    assert!(matches!(
        then_stmts[0],
        Stmt::Assign {
            rhs: Expr::Mux { .. },
            ..
        }
    ));
}

#[test]
fn fold_instance_passthroughs_rewires_shim_wires() {
    let child = IrModule {
        id: ModuleId(0),
        name: "Child".into(),
        source_name: "Child".into(),
        is_top: false,
        ports: vec![
            IrPort {
                signal: SignalId(0),
                name: "in_p".into(),
                dir: PortDir::Input,
            },
            IrPort {
                signal: SignalId(1),
                name: "out_p".into(),
                dir: PortDir::Output,
            },
        ],
        interfaces: vec![],
        signals: vec![
            IrSignal {
                id: SignalId(0),
                name: "in_p".into(),
                kind: SignalKind::PortInput,
                width: 8,
                hw_type: HwType::Bits { width: 8 },
            },
            IrSignal {
                id: SignalId(1),
                name: "out_p".into(),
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
        seq_blocks: vec![],
        implementation: Implementation::Rtl,
        properties: vec![],
    };

    let parent = IrModule {
        id: ModuleId(1),
        name: "Parent".into(),
        source_name: "Parent".into(),
        is_top: true,
        ports: vec![
            IrPort {
                signal: SignalId(0),
                name: "inp".into(),
                dir: PortDir::Input,
            },
            IrPort {
                signal: SignalId(1),
                name: "outp".into(),
                dir: PortDir::Output,
            },
        ],
        interfaces: vec![],
        signals: vec![
            IrSignal {
                id: SignalId(0),
                name: "inp".into(),
                kind: SignalKind::PortInput,
                width: 8,
                hw_type: HwType::Bits { width: 8 },
            },
            IrSignal {
                id: SignalId(1),
                name: "outp".into(),
                kind: SignalKind::PortOutput,
                width: 8,
                hw_type: HwType::Bits { width: 8 },
            },
            IrSignal {
                id: SignalId(2),
                name: "u_in_p".into(),
                kind: SignalKind::Wire,
                width: 8,
                hw_type: HwType::Bits { width: 8 },
            },
            IrSignal {
                id: SignalId(3),
                name: "u_out_p".into(),
                kind: SignalKind::Wire,
                width: 8,
                hw_type: HwType::Bits { width: 8 },
            },
        ],
        instances: vec![IrInstance {
            name: "u".into(),
            module: ModuleId(0),
            connections: vec![
                ("in_p".into(), SignalId(2)),
                ("out_p".into(), SignalId(3)),
            ],
        }],
        assigns: vec![
            IrAssign {
                lhs: LValue::Whole { signal: SignalId(2) },
                rhs: Expr::Signal {
                    id: SignalId(0),
                    width: 8,
                },
            },
            IrAssign {
                lhs: LValue::Whole { signal: SignalId(1) },
                rhs: Expr::Signal {
                    id: SignalId(3),
                    width: 8,
                },
            },
        ],
        comb_blocks: vec![],
        seq_blocks: vec![],
        implementation: Implementation::Rtl,
        properties: vec![],
    };

    let mut design = IrDesign::new();
    design.top_modules.push(ModuleId(1));
    design.modules.push(child);
    design.modules.push(parent);
    optimize_design(&mut design);
    assert_eq!(verify_design(&design), Ok(()));

    let opt_parent = &design.modules[1];
    assert!(opt_parent.assigns.is_empty());
    assert!(opt_parent.signal(SignalId(2)).is_none());
    assert!(opt_parent.signal(SignalId(3)).is_none());
    assert_eq!(
        opt_parent.instances[0].connections,
        vec![
            ("in_p".to_string(), SignalId(0)),
            ("out_p".to_string(), SignalId(1)),
        ]
    );
}
