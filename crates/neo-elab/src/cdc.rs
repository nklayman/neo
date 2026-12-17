use neo_ir::{
    BinaryOp, BitConst, CaseItem, ClockEdge, Expr, HwType, InterfaceFieldPort, InterfacePortMeta,
    IrAssign, IrResetKind, IrTiming, LValue, ModuleId, PortDir, SignalId, SignalKind, Stmt,
    UnaryOp,
};

use crate::builder::ModuleBuilder;
use crate::eval::make_concat;
use crate::value::{ElabClock, ElabType};
use crate::{ElaboratedIfaceMeta, ElaboratedModMeta, Elaborator};

pub(crate) const MAX_ASYNC_FIFO_DEPTH: u64 = 4096;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum CdcModKey {
    HandshakeSync {
        payload_ty: ElabType,
        stages: u32,
        src_rst: IrResetKind,
        dst_rst: IrResetKind,
        src_gated: bool,
        dst_gated: bool,
    },
    AsyncFifo {
        payload_ty: ElabType,
        depth: u64,
        stages: u32,
        wr_rst: IrResetKind,
        rd_rst: IrResetKind,
        wr_gated: bool,
        rd_gated: bool,
    },
}

fn sig_expr(id: SignalId, width: u32) -> Expr {
    Expr::Signal { id, width }
}

fn bitnot(e: Expr) -> Expr {
    let width = e.width();
    Expr::Unary {
        op: UnaryOp::BitNot,
        operand: Box::new(e),
        width,
    }
}

fn bitand(a: Expr, b: Expr) -> Expr {
    let width = a.width();
    Expr::Binary {
        op: BinaryOp::BitAnd,
        lhs: Box::new(a),
        rhs: Box::new(b),
        width,
    }
}

fn bitxor(a: Expr, b: Expr) -> Expr {
    let width = a.width();
    Expr::Binary {
        op: BinaryOp::BitXor,
        lhs: Box::new(a),
        rhs: Box::new(b),
        width,
    }
}

fn assign_whole(signal: SignalId, rhs: Expr) -> Stmt {
    Stmt::Assign {
        lhs: LValue::Whole { signal },
        rhs,
    }
}

fn push_assign(builder: &mut ModuleBuilder, signal: SignalId, rhs: Expr) {
    builder.push_assign_raw(IrAssign {
        lhs: LValue::Whole { signal },
        rhs,
    });
}

fn sanitize_type_tag(ty: &ElabType) -> String {
    let s = neo_ir::sanitize_ident(&format!("t_{}", ty.width()));
    let mut hash = 0xcbf29ce484222325u64;
    fn mix(h: &mut u64, bytes: &[u8]) {
        for &b in bytes {
            *h ^= b as u64;
            *h = h.wrapping_mul(0x100000001b3);
        }
    }
    mix(&mut hash, format!("{ty:?}").as_bytes());
    format!("{s}_{:08x}", (hash & 0xffff_ffff) as u32)
}

pub(crate) fn pack_option_expr(valid: Expr, payload: Option<Expr>, payload_width: u32) -> Expr {
    let valid_tag = Expr::Const(BitConst::from_u64(1, 1));
    let then_val = match payload {
        Some(p) if payload_width > 0 => make_concat(vec![p, valid_tag]),
        _ => valid_tag,
    };
    let width = 1 + payload_width;
    Expr::Mux {
        cond: Box::new(valid),
        then_val: Box::new(then_val),
        else_val: Box::new(Expr::Const(BitConst::zero(width))),
        width,
    }
}

pub(crate) fn bin_to_gray_expr(bin_sig: SignalId, width: u32) -> Expr {
    let b = sig_expr(bin_sig, width);
    if width <= 1 {
        return b;
    }
    let shifted = make_concat(vec![
        Expr::Const(BitConst::zero(1)),
        Expr::Slice {
            operand: Box::new(b.clone()),
            hi: width - 1,
            lo: 1,
        },
    ]);
    bitxor(b, shifted)
}

fn add_wire(builder: &mut ModuleBuilder, name: &str, width: u32, clk_port: &str) -> SignalId {
    let id = builder.add_signal(name, SignalKind::Wire, HwType::Bits { width });
    builder.set_signal_timing(
        id,
        IrTiming::Dynamic {
            clock: clk_port.to_string(),
        },
    );
    id
}

fn add_reset_reg(
    builder: &mut ModuleBuilder,
    name: &str,
    width: u32,
    clock: &ElabClock,
) -> SignalId {
    let id = builder.add_signal(name, SignalKind::Reg, HwType::Bits { width });
    builder.set_signal_timing(
        id,
        IrTiming::Dynamic {
            clock: clock.port.clone(),
        },
    );
    builder.set_signal_gate(id, Some(clock));
    builder.set_reg_reset(
        id,
        clock,
        vec![assign_whole(id, Expr::Const(BitConst::zero(width)))],
    );
    id
}

fn add_unreset_reg(
    builder: &mut ModuleBuilder,
    name: &str,
    width: u32,
    clock: &ElabClock,
) -> SignalId {
    let id = builder.add_signal(name, SignalKind::Reg, HwType::Bits { width });
    builder.set_signal_timing(
        id,
        IrTiming::Dynamic {
            clock: clock.port.clone(),
        },
    );
    builder.set_signal_gate(id, Some(clock));
    id
}

fn emit_reset_sync_chain(
    builder: &mut ModuleBuilder,
    base: &str,
    width: u32,
    stages: u32,
    clock: &ElabClock,
    src_expr: Expr,
) -> (SignalId, Vec<Stmt>) {
    let mut prev = src_expr;
    let mut stmts = Vec::with_capacity(stages as usize);
    let mut last_id = SignalId(0);
    for stage in 1..=stages {
        let reg_id = add_reset_reg(builder, &format!("{base}_{stage}"), width, clock);
        stmts.push(assign_whole(reg_id, prev));
        prev = sig_expr(reg_id, width);
        last_id = reg_id;
    }
    (last_id, stmts)
}

fn declare_cdc_clock(
    builder: &mut ModuleBuilder,
    name: &str,
    rst_kind: IrResetKind,
    gated: bool,
) -> (ElabClock, Option<SignalId>) {
    let clk = ElabClock {
        port: name.to_string(),
        param: name.to_string(),
        reset: Some((rst_kind, false)),
        gated,
        gate: None,
        divide: (1, 0),
        cycle_scale: 1,
        reset_signal: None,
    };
    builder.declare_clock_port(name, name, clk.reset);
    if gated {
        builder.mark_gated_port(name);
    }
    builder.ensure_clock_port(name);
    builder.ensure_reset(name);
    let en = builder.clock_enable(&clk);
    (clk, en)
}

struct CdcPorts {
    enq_ready: SignalId,
    enq_req: SignalId,
    deq_ready: SignalId,
    deq_req: SignalId,
    meta_ifaces: Vec<ElaboratedIfaceMeta>,
}

fn add_decoupled_ports(
    builder: &mut ModuleBuilder,
    payload_ty: &ElabType,
    src_clk: &ElabClock,
    dst_clk: &ElabClock,
) -> CdcPorts {
    let req_ty = ElabType::option(payload_ty.clone());
    let req_hw = req_ty.to_hw_type();
    let ready_hw = HwType::Bits { width: 1 };

    let enq_ready = builder.add_port("enq_ready", PortDir::Output, ready_hw.clone());
    let enq_req = builder.add_port("enq_req", PortDir::Input, req_hw.clone());
    let deq_ready = builder.add_port("deq_ready", PortDir::Input, ready_hw);
    let deq_req = builder.add_port("deq_req", PortDir::Output, req_hw);

    for (sig, clk) in [
        (enq_ready, src_clk),
        (enq_req, src_clk),
        (deq_ready, dst_clk),
        (deq_req, dst_clk),
    ] {
        builder.set_signal_timing(
            sig,
            IrTiming::Dynamic {
                clock: clk.port.clone(),
            },
        );
        builder.set_signal_gate(sig, Some(clk));
    }

    builder.add_interface_meta(InterfacePortMeta {
        name: "enq".to_string(),
        interface_type: "Decoupled".to_string(),
        fields: vec![
            InterfaceFieldPort {
                field_path: "ready".to_string(),
                port_name: "enq_ready".to_string(),
                signal: enq_ready,
                dir: PortDir::Output,
            },
            InterfaceFieldPort {
                field_path: "req".to_string(),
                port_name: "enq_req".to_string(),
                signal: enq_req,
                dir: PortDir::Input,
            },
        ],
    });
    builder.add_interface_meta(InterfacePortMeta {
        name: "deq".to_string(),
        interface_type: "Decoupled".to_string(),
        fields: vec![
            InterfaceFieldPort {
                field_path: "ready".to_string(),
                port_name: "deq_ready".to_string(),
                signal: deq_ready,
                dir: PortDir::Input,
            },
            InterfaceFieldPort {
                field_path: "req".to_string(),
                port_name: "deq_req".to_string(),
                signal: deq_req,
                dir: PortDir::Output,
            },
        ],
    });

    let meta_ifaces = vec![
        ElaboratedIfaceMeta {
            name: "enq".to_string(),
            is_consumer: true,
            fields: vec![
                (
                    "ready".to_string(),
                    false,
                    ElabType::Bits(1),
                    "enq_ready".to_string(),
                    Some(src_clk.param.clone()),
                ),
                (
                    "req".to_string(),
                    true,
                    req_ty.clone(),
                    "enq_req".to_string(),
                    Some(src_clk.param.clone()),
                ),
            ],
        },
        ElaboratedIfaceMeta {
            name: "deq".to_string(),
            is_consumer: false,
            fields: vec![
                (
                    "ready".to_string(),
                    false,
                    ElabType::Bits(1),
                    "deq_ready".to_string(),
                    Some(dst_clk.param.clone()),
                ),
                (
                    "req".to_string(),
                    true,
                    req_ty,
                    "deq_req".to_string(),
                    Some(dst_clk.param.clone()),
                ),
            ],
        },
    ];

    CdcPorts {
        enq_ready,
        enq_req,
        deq_ready,
        deq_req,
        meta_ifaces,
    }
}

impl Elaborator<'_> {
    /// Elaborates or returns the cached closed-loop toggle-handshake CDC module.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn elaborate_handshake_sync(
        &mut self,
        payload_ty: ElabType,
        stages: u32,
        src_rst: IrResetKind,
        dst_rst: IrResetKind,
        src_gated: bool,
        dst_gated: bool,
    ) -> ModuleId {
        let key = CdcModKey::HandshakeSync {
            payload_ty: payload_ty.clone(),
            stages,
            src_rst,
            dst_rst,
            src_gated,
            dst_gated,
        };
        if let Some(&id) = self.cdc_mod_cache.get(&key) {
            return id;
        }

        let mod_id = self.alloc_module_id();
        let raw_name = format!(
            "HandshakeSync_{}_{}_{}{}{}{}",
            stages,
            sanitize_type_tag(&payload_ty),
            match src_rst {
                IrResetKind::Async => "a",
                IrResetKind::Sync => "s",
            },
            match dst_rst {
                IrResetKind::Async => "a",
                IrResetKind::Sync => "s",
            },
            u8::from(src_gated),
            u8::from(dst_gated),
        );
        let mod_name = self.alloc_module_name(&raw_name, false);
        let mut builder = ModuleBuilder::new(mod_id, mod_name, "HandshakeSync".to_string(), false);

        let (src_clk, src_en) = declare_cdc_clock(&mut builder, "src_clk", src_rst, src_gated);
        let (dst_clk, dst_en) = declare_cdc_clock(&mut builder, "dst_clk", dst_rst, dst_gated);
        let ports = add_decoupled_ports(&mut builder, &payload_ty, &src_clk, &dst_clk);

        let w = payload_ty.width();
        let req_w = 1 + w;
        let src_toggle = add_reset_reg(&mut builder, "src_toggle", 1, &src_clk);
        let dst_toggle = add_reset_reg(&mut builder, "dst_toggle", 1, &dst_clk);

        let (ack_sync_n, mut src_stmts) = emit_reset_sync_chain(
            &mut builder,
            "ack_sync",
            1,
            stages,
            &src_clk,
            sig_expr(dst_toggle, 1),
        );
        let (req_sync_n, mut dst_stmts) = emit_reset_sync_chain(
            &mut builder,
            "req_sync",
            1,
            stages,
            &dst_clk,
            sig_expr(src_toggle, 1),
        );

        let enq_valid = crate::eval::make_slice(sig_expr(ports.enq_req, req_w), 0, 0);
        push_assign(
            &mut builder,
            ports.enq_ready,
            Expr::Binary {
                op: BinaryOp::Eq,
                lhs: Box::new(sig_expr(src_toggle, 1)),
                rhs: Box::new(sig_expr(ack_sync_n, 1)),
                width: 1,
            },
        );
        let do_enq = add_wire(&mut builder, "do_enq", 1, "src_clk");
        push_assign(
            &mut builder,
            do_enq,
            bitand(sig_expr(ports.enq_ready, 1), enq_valid),
        );
        src_stmts.push(Stmt::If {
            cond: sig_expr(do_enq, 1),
            then_stmts: vec![assign_whole(src_toggle, bitnot(sig_expr(src_toggle, 1)))],
            else_stmts: Vec::new(),
        });

        let data_reg = if w > 0 {
            let reg = add_unreset_reg(&mut builder, "data_reg", w, &src_clk);
            let payload = crate::eval::make_slice(sig_expr(ports.enq_req, req_w), w, 1);
            src_stmts.push(Stmt::If {
                cond: sig_expr(do_enq, 1),
                then_stmts: vec![assign_whole(reg, payload)],
                else_stmts: Vec::new(),
            });
            Some(reg)
        } else {
            None
        };
        builder.push_seq_block("src_clk", ClockEdge::Posedge, src_en, src_stmts);

        let pending = add_wire(&mut builder, "pending", 1, "dst_clk");
        push_assign(
            &mut builder,
            pending,
            Expr::Binary {
                op: BinaryOp::Neq,
                lhs: Box::new(sig_expr(req_sync_n, 1)),
                rhs: Box::new(sig_expr(dst_toggle, 1)),
                width: 1,
            },
        );
        let do_deq = add_wire(&mut builder, "do_deq", 1, "dst_clk");
        push_assign(
            &mut builder,
            do_deq,
            bitand(sig_expr(pending, 1), sig_expr(ports.deq_ready, 1)),
        );
        dst_stmts.push(Stmt::If {
            cond: sig_expr(do_deq, 1),
            then_stmts: vec![assign_whole(dst_toggle, bitnot(sig_expr(dst_toggle, 1)))],
            else_stmts: Vec::new(),
        });
        builder.push_seq_block("dst_clk", ClockEdge::Posedge, dst_en, dst_stmts);

        push_assign(
            &mut builder,
            ports.deq_req,
            pack_option_expr(sig_expr(pending, 1), data_reg.map(|id| sig_expr(id, w)), w),
        );

        let meta = ElaboratedModMeta {
            ports: Vec::new(),
            interfaces: ports.meta_ifaces,
            clock_outputs: Vec::new(),
            clock_ports: Vec::new(),
            reset_ports: Vec::new(),
            enable_ports: Vec::new(),
            param_triggers: Vec::new(),
        };
        self.module_meta.insert(mod_id, meta);
        self.finish_module(mod_id, builder);
        self.cdc_mod_cache.insert(key, mod_id);
        mod_id
    }

    /// Elaborates or returns the cached Gray-coded asynchronous FIFO module.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn elaborate_async_fifo(
        &mut self,
        payload_ty: ElabType,
        depth: u64,
        stages: u32,
        wr_rst: IrResetKind,
        rd_rst: IrResetKind,
        wr_gated: bool,
        rd_gated: bool,
    ) -> ModuleId {
        let key = CdcModKey::AsyncFifo {
            payload_ty: payload_ty.clone(),
            depth,
            stages,
            wr_rst,
            rd_rst,
            wr_gated,
            rd_gated,
        };
        if let Some(&id) = self.cdc_mod_cache.get(&key) {
            return id;
        }

        let mod_id = self.alloc_module_id();
        let raw_name = format!(
            "AsyncFifo_{}_{}_{}_{}{}{}{}",
            depth,
            stages,
            sanitize_type_tag(&payload_ty),
            match wr_rst {
                IrResetKind::Async => "a",
                IrResetKind::Sync => "s",
            },
            match rd_rst {
                IrResetKind::Async => "a",
                IrResetKind::Sync => "s",
            },
            u8::from(wr_gated),
            u8::from(rd_gated),
        );
        let mod_name = self.alloc_module_name(&raw_name, false);
        let mut builder = ModuleBuilder::new(mod_id, mod_name, "AsyncFifo".to_string(), false);

        let (wr_clk, wr_en) = declare_cdc_clock(&mut builder, "wr_clk", wr_rst, wr_gated);
        let (rd_clk, rd_en) = declare_cdc_clock(&mut builder, "rd_clk", rd_rst, rd_gated);
        let ports = add_decoupled_ports(&mut builder, &payload_ty, &wr_clk, &rd_clk);

        let w = payload_ty.width();
        let req_w = 1 + w;
        let aw = depth.trailing_zeros();
        let pw = aw + 1;

        let wr_bin = add_reset_reg(&mut builder, "wr_bin", pw, &wr_clk);
        let wr_gray = add_reset_reg(&mut builder, "wr_gray", pw, &wr_clk);
        let rd_bin = add_reset_reg(&mut builder, "rd_bin", pw, &rd_clk);
        let rd_gray = add_reset_reg(&mut builder, "rd_gray", pw, &rd_clk);

        let (rd_gray_sync_n, mut wr_stmts) = emit_reset_sync_chain(
            &mut builder,
            "rd_gray_sync",
            pw,
            stages,
            &wr_clk,
            sig_expr(rd_gray, pw),
        );
        let (wr_gray_sync_n, mut rd_stmts) = emit_reset_sync_chain(
            &mut builder,
            "wr_gray_sync",
            pw,
            stages,
            &rd_clk,
            sig_expr(wr_gray, pw),
        );

        let full_target = if pw == 2 {
            bitnot(sig_expr(rd_gray_sync_n, 2))
        } else {
            let sync_sig = sig_expr(rd_gray_sync_n, pw);
            let top2 = bitnot(crate::eval::make_slice(sync_sig.clone(), pw - 1, pw - 2));
            let lower = crate::eval::make_slice(sync_sig, pw - 3, 0);
            make_concat(vec![top2, lower])
        };
        let full = add_wire(&mut builder, "full", 1, "wr_clk");
        push_assign(
            &mut builder,
            full,
            Expr::Binary {
                op: BinaryOp::Eq,
                lhs: Box::new(sig_expr(wr_gray, pw)),
                rhs: Box::new(full_target),
                width: 1,
            },
        );
        push_assign(&mut builder, ports.enq_ready, bitnot(sig_expr(full, 1)));
        let enq_valid = crate::eval::make_slice(sig_expr(ports.enq_req, req_w), 0, 0);
        let do_push = add_wire(&mut builder, "do_push", 1, "wr_clk");
        push_assign(
            &mut builder,
            do_push,
            bitand(sig_expr(ports.enq_ready, 1), enq_valid),
        );

        let one_pw = Expr::Const(BitConst::from_u64(1, pw));
        let wr_bin_next = add_wire(&mut builder, "wr_bin_next", pw, "wr_clk");
        push_assign(
            &mut builder,
            wr_bin_next,
            Expr::Binary {
                op: BinaryOp::Add,
                lhs: Box::new(sig_expr(wr_bin, pw)),
                rhs: Box::new(one_pw.clone()),
                width: pw,
            },
        );
        let wr_gray_next = add_wire(&mut builder, "wr_gray_next", pw, "wr_clk");
        push_assign(&mut builder, wr_gray_next, bin_to_gray_expr(wr_bin_next, pw));

        let mem_regs: Vec<SignalId> = if w > 0 {
            (0..depth)
                .map(|i| add_unreset_reg(&mut builder, &format!("mem_{i}"), w, &wr_clk))
                .collect()
        } else {
            Vec::new()
        };

        let mut push_body = vec![
            assign_whole(wr_bin, sig_expr(wr_bin_next, pw)),
            assign_whole(wr_gray, sig_expr(wr_gray_next, pw)),
        ];
        if w > 0 {
            let payload = crate::eval::make_slice(sig_expr(ports.enq_req, req_w), w, 1);
            let wr_addr = crate::eval::make_slice(sig_expr(wr_bin, pw), aw - 1, 0);
            let items: Vec<CaseItem> = mem_regs
                .iter()
                .enumerate()
                .map(|(i, &reg)| CaseItem {
                    patterns: vec![BitConst::from_u64(i as u64, aw)],
                    stmts: vec![assign_whole(reg, payload.clone())],
                })
                .collect();
            push_body.push(Stmt::Case {
                scrutinee: wr_addr,
                unique: true,
                items,
                default: Vec::new(),
            });
        }
        wr_stmts.push(Stmt::If {
            cond: sig_expr(do_push, 1),
            then_stmts: push_body,
            else_stmts: Vec::new(),
        });
        builder.push_seq_block("wr_clk", ClockEdge::Posedge, wr_en, wr_stmts);

        let empty = add_wire(&mut builder, "empty", 1, "rd_clk");
        push_assign(
            &mut builder,
            empty,
            Expr::Binary {
                op: BinaryOp::Eq,
                lhs: Box::new(sig_expr(rd_gray, pw)),
                rhs: Box::new(sig_expr(wr_gray_sync_n, pw)),
                width: 1,
            },
        );
        let not_empty = add_wire(&mut builder, "not_empty", 1, "rd_clk");
        push_assign(&mut builder, not_empty, bitnot(sig_expr(empty, 1)));
        let do_pop = add_wire(&mut builder, "do_pop", 1, "rd_clk");
        push_assign(
            &mut builder,
            do_pop,
            bitand(sig_expr(not_empty, 1), sig_expr(ports.deq_ready, 1)),
        );

        let rd_bin_next = add_wire(&mut builder, "rd_bin_next", pw, "rd_clk");
        push_assign(
            &mut builder,
            rd_bin_next,
            Expr::Binary {
                op: BinaryOp::Add,
                lhs: Box::new(sig_expr(rd_bin, pw)),
                rhs: Box::new(one_pw),
                width: pw,
            },
        );
        let rd_gray_next = add_wire(&mut builder, "rd_gray_next", pw, "rd_clk");
        push_assign(&mut builder, rd_gray_next, bin_to_gray_expr(rd_bin_next, pw));
        rd_stmts.push(Stmt::If {
            cond: sig_expr(do_pop, 1),
            then_stmts: vec![
                assign_whole(rd_bin, sig_expr(rd_bin_next, pw)),
                assign_whole(rd_gray, sig_expr(rd_gray_next, pw)),
            ],
            else_stmts: Vec::new(),
        });
        builder.push_seq_block("rd_clk", ClockEdge::Posedge, rd_en, rd_stmts);

        let mem_rd = if w > 0 {
            let rd_wire = add_wire(&mut builder, "mem_rd", w, "rd_clk");
            let rd_addr = crate::eval::make_slice(sig_expr(rd_bin, pw), aw - 1, 0);
            let items: Vec<CaseItem> = mem_regs
                .iter()
                .enumerate()
                .map(|(i, &reg)| CaseItem {
                    patterns: vec![BitConst::from_u64(i as u64, aw)],
                    stmts: vec![assign_whole(rd_wire, sig_expr(reg, w))],
                })
                .collect();
            builder.push_comb_block(
                Some("fifo_read".to_string()),
                vec![Stmt::Case {
                    scrutinee: rd_addr,
                    unique: true,
                    items,
                    default: vec![assign_whole(rd_wire, Expr::Const(BitConst::zero(w)))],
                }],
            );
            Some(rd_wire)
        } else {
            None
        };

        push_assign(
            &mut builder,
            ports.deq_req,
            pack_option_expr(sig_expr(not_empty, 1), mem_rd.map(|id| sig_expr(id, w)), w),
        );

        let meta = ElaboratedModMeta {
            ports: Vec::new(),
            interfaces: ports.meta_ifaces,
            clock_outputs: Vec::new(),
            clock_ports: Vec::new(),
            reset_ports: Vec::new(),
            enable_ports: Vec::new(),
            param_triggers: Vec::new(),
        };
        self.module_meta.insert(mod_id, meta);
        self.finish_module(mod_id, builder);
        self.cdc_mod_cache.insert(key, mod_id);
        mod_id
    }
}
