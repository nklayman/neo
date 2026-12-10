use std::collections::{HashMap, HashSet};

use neo_ir::*;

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

/// Lightweight Dyno-IR structural checker verifying key invariants enforced by Dyno's
/// `HWParser`, `ModuleIRef`, and `CheckPass`:
/// - Balanced `{` / `}` braces
/// - Globally unique `%ident` definitions (no accidental collision/overwrite)
/// - Module block header ordering: ports -> internal regs -> triggers -> instances/processes
/// - All `INSTANCE` references point to previously defined `MODULE_DEF`s with exact port counts
/// - Every `wire` SSA use is defined before use, and simple/compare ops have matching widths
fn assert_valid_dyno_ir(dyno: &str) {
    let mut brace_depth: i32 = 0;
    let mut defined_modules: HashMap<String, usize> = HashMap::new();
    let mut defined_idents: HashSet<String> = HashSet::new();
    let mut wire_widths: HashMap<String, u32> = HashMap::new();
    let mut current_module: Option<(String, usize, u8)> = None; // (name, port_count, phase)

    for (line_idx, raw_line) in dyno.lines().enumerate() {
        let line_no = line_idx + 1;
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with("//") {
            continue;
        }

        let opens = line.chars().filter(|&c| c == '{').count() as i32;
        let closes = line.chars().filter(|&c| c == '}').count() as i32;

        if line.starts_with("MODULE_DEF ") {
            assert_eq!(brace_depth, 0, "line {line_no}: nested MODULE_DEF");
            let rest = line.strip_prefix("MODULE_DEF ").unwrap();
            let mod_ident = rest.split(':').next().unwrap().trim().to_string();
            assert!(
                defined_idents.insert(mod_ident.clone()),
                "line {line_no}: duplicate global ident {mod_ident}"
            );
            current_module = Some((mod_ident, 0, 0));
        } else if brace_depth == 1 && !line.starts_with('}') {
            let opc = line.split_whitespace().next().unwrap();
            if let Some((_, ref mut port_count, ref mut phase)) = current_module {
                let new_phase = match opc {
                    "INPUT_REGISTER_DEF" | "OUTPUT_REGISTER_DEF" => {
                        *port_count += 1;
                        0
                    }
                    "REGISTER_DEF" => 1,
                    "TRIGGER_DEF" => 2,
                    "INSTANCE" | "COMB_PROCESS_DEF" | "SEQ_PROCESS_DEF" => 3,
                    other => panic!("line {line_no}: unexpected module-level op `{other}`"),
                };
                assert!(
                    new_phase >= *phase,
                    "line {line_no}: module header out of order (`{opc}` after phase {phase})"
                );
                *phase = new_phase;
            }
            if opc == "INSTANCE" {
                // `INSTANCE %i0:string("u"), %Mod, %r0, %r1`
                let after = line.strip_prefix("INSTANCE ").unwrap();
                let parts: Vec<&str> = after.split(',').map(str::trim).collect();
                assert!(parts.len() >= 2, "line {line_no}: malformed INSTANCE");
                let target_mod = parts[1];
                let expected_ports = defined_modules.get(target_mod).unwrap_or_else(|| {
                    panic!(
                        "line {line_no}: INSTANCE references undefined module `{target_mod}` (must be defined earlier)"
                    )
                });
                assert_eq!(
                    parts.len() - 2,
                    *expected_ports,
                    "line {line_no}: INSTANCE port count mismatch for {target_mod}"
                );
            }
        }

        // Check SSA wire/def uniqueness and width invariants on instructions inside processes.
        if brace_depth >= 2 && !line.starts_with('}') {
            let mut tokens = line.split_whitespace();
            let opc = tokens.next().unwrap();
            let rest = line[opc.len()..].trim();
            let rest_no_braces = rest.split('{').next().unwrap().trim();
            let operands: Vec<&str> = if rest_no_braces.is_empty() {
                vec![]
            } else {
                rest_no_braces.split(',').map(str::trim).collect()
            };

            // Record defs and check width consistency on simple/compare ops.
            let mut def_width: Option<u32> = None;
            let mut use_widths: Vec<u32> = Vec::new();
            for op in &operands {
                if let Some((ident, ty)) = op.split_once(':') {
                    assert!(
                        ident.starts_with('%'),
                        "line {line_no}: expected %ident before `:` in `{op}`"
                    );
                    assert!(
                        defined_idents.insert(ident.to_string()),
                        "line {line_no}: duplicate SSA def `{ident}`"
                    );
                    if let Some(w_str) = ty.strip_prefix("wire(").and_then(|s| s.strip_suffix(')'))
                    {
                        let w: u32 = w_str
                            .parse()
                            .unwrap_or_else(|_| panic!("line {line_no}: bad wire width `{ty}`"));
                        wire_widths.insert(ident.to_string(), w);
                        def_width = Some(w);
                    }
                } else if op.starts_with('%') {
                    assert!(
                        defined_idents.contains(*op),
                        "line {line_no}: use of undefined SSA value `{op}`"
                    );
                    if let Some(&w) = wire_widths.get(*op) {
                        use_widths.push(w);
                    }
                } else if let Some(after_hash) = op.strip_prefix('#') {
                    let w_str = after_hash.split('\'').next().unwrap();
                    let w: u32 = w_str
                        .parse()
                        .unwrap_or_else(|_| panic!("line {line_no}: bad constant `{op}`"));
                    use_widths.push(w);
                }
            }

            if matches!(
                opc,
                "ADD"
                    | "SUB"
                    | "MUL"
                    | "UDIV"
                    | "UMOD"
                    | "AND"
                    | "OR"
                    | "XOR"
                    | "SLL"
                    | "SRL"
                    | "SRA"
            ) {
                let dw = def_width.unwrap_or_else(|| panic!("line {line_no}: missing def wire"));
                for &uw in &use_widths {
                    assert_eq!(
                        uw, dw,
                        "line {line_no}: `{opc}` operand width {uw} != def width {dw} in `{line}`"
                    );
                }
            } else if opc.starts_with("ICMP_") {
                assert_eq!(def_width, Some(1), "line {line_no}: `{opc}` must return wire(1)");
                assert_eq!(use_widths.len(), 2, "line {line_no}: `{opc}` expects 2 uses");
                assert_eq!(
                    use_widths[0], use_widths[1],
                    "line {line_no}: `{opc}` operand width mismatch in `{line}`"
                );
            }
        } else if brace_depth == 1 && !line.starts_with('}') {
            // Register/trigger/instance/process defs at module scope.
            let opc = line.split_whitespace().next().unwrap();
            let rest = line[opc.len()..].trim();
            let rest_no_braces = rest.split('{').next().unwrap().trim();
            for op in rest_no_braces.split(',').map(str::trim) {
                if let Some((ident, _)) = op.split_once(':')
                    && ident.starts_with('%')
                {
                    assert!(
                        defined_idents.insert(ident.to_string()),
                        "line {line_no}: duplicate module-level def `{ident}`"
                    );
                }
            }
        }

        brace_depth += opens - closes;
        assert!(brace_depth >= 0, "line {line_no}: unmatched closing brace");
        if brace_depth == 0
            && let Some((name, ports, _)) = current_module.take()
        {
            defined_modules.insert(name, ports);
        }
    }

    assert_eq!(brace_depth, 0, "unclosed braces in emitted Dyno-IR");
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
    assert!(dyno.contains("TRIGGER_DEF %t0:trigger(pos), %r0"));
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
    assert!(dyno.contains("TRIGGER_DEF %t0:trigger(neg), %r0"));
    assert!(dyno.contains("TRIGGER_DEF %t1:trigger(pos, pos), %r0, %r2"));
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
    assert!(dyno.contains("INSTANCE %i0:string(\"u0\"), %Child, "));
    assert!(dyno.contains("SWITCH "));
    assert!(dyno.contains("CASE "));
    assert!(dyno.contains("#2'd0, #2'd1"));
    assert!(dyno.contains("CASE_DEFAULT "));
    assert!(dyno.contains("CONCAT "));
    // Sliced reads of signals lower directly to sliced LOADs.
    assert!(dyno.contains("LOAD %w0:wire(4), %r0"));
    assert!(dyno.contains("LOAD %w1:wire(4), %r0, #32'd4"));
    assert!(dyno.contains("#80'h123456789abcdef01122"));
    assert!(dyno.contains("[\"top.neo:10:1\"]"));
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
        seq_blocks: vec![],
    };

    let mut design = IrDesign::new();
    design.top_modules = vec![ModuleId(0)];
    design.modules = vec![m];
    let err = emit_dyno(&design, &DynoOptions::default()).unwrap_err();
    assert!(matches!(err, DynoError::InvalidIr(_)));
}
