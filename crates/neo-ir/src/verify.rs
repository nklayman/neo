use std::collections::{HashMap, HashSet};
use std::fmt;

use crate::{
    BinaryOp, BitConst, ClockEdge, Expr, HwType, IR_SCHEMA_VERSION, IrDesign, IrModule, IrSignal,
    LValue, ModuleId, PortDir, SignalId, SignalKind, Stmt, UnaryOp,
};

/// Structural or semantic invariant violation found in an [`IrDesign`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifyError {
    pub module: Option<String>,
    pub message: String,
}

impl VerifyError {
    fn global(message: impl Into<String>) -> Self {
        Self {
            module: None,
            message: message.into(),
        }
    }

    fn in_module(module: &str, message: impl Into<String>) -> Self {
        Self {
            module: Some(module.to_string()),
            message: message.into(),
        }
    }
}

impl fmt::Display for VerifyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(m) = &self.module {
            write!(f, "[module {m}] {}", self.message)
        } else {
            write!(f, "{}", self.message)
        }
    }
}

impl std::error::Error for VerifyError {}

#[derive(Debug, Clone, PartialEq, Eq)]
enum DriverSource {
    Assign(usize),
    InstanceOutput(usize, String),
    CombBlock(usize),
    SeqBlock {
        block_idx: usize,
        clock: SignalId,
        edge: ClockEdge,
    },
}

impl DriverSource {
    fn describe(&self) -> String {
        match self {
            DriverSource::Assign(i) => format!("assign #{i}"),
            DriverSource::InstanceOutput(i, p) => format!("instance #{i} output port '{p}'"),
            DriverSource::CombBlock(i) => format!("comb block #{i}"),
            DriverSource::SeqBlock { block_idx, .. } => format!("seq block #{block_idx}"),
        }
    }
}

#[derive(Debug, Clone)]
struct BitDrive {
    lo: u32,
    hi_excl: u32,
    source: DriverSource,
}

/// Validates all structural, width, reference, and driver invariants of an [`IrDesign`].
pub fn verify_design(design: &IrDesign) -> Result<(), Vec<VerifyError>> {
    let mut errors = Vec::new();

    if design.schema_version != IR_SCHEMA_VERSION {
        errors.push(VerifyError::global(format!(
            "unsupported IR schema_version {}: expected {}",
            design.schema_version, IR_SCHEMA_VERSION
        )));
    }

    let mut module_map: HashMap<ModuleId, &IrModule> = HashMap::new();
    for m in &design.modules {
        if module_map.insert(m.id, m).is_some() {
            errors.push(VerifyError::in_module(
                &m.name,
                format!("duplicate ModuleId({})", m.id.0),
            ));
        }
    }

    for &top_id in &design.top_modules {
        if !module_map.contains_key(&top_id) {
            errors.push(VerifyError::global(format!(
                "top_modules references unknown ModuleId({})",
                top_id.0
            )));
        }
    }

    for m in &design.modules {
        verify_module(m, &module_map, &mut errors);
    }

    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

fn verify_module(
    m: &IrModule,
    module_map: &HashMap<ModuleId, &IrModule>,
    errors: &mut Vec<VerifyError>,
) {
    let mut sig_map: HashMap<SignalId, &IrSignal> = HashMap::new();
    for sig in &m.signals {
        if sig_map.insert(sig.id, sig).is_some() {
            errors.push(VerifyError::in_module(
                &m.name,
                format!("duplicate SignalId({})", sig.id.0),
            ));
        }
        let type_width = sig.hw_type.width();
        if type_width != sig.width {
            errors.push(VerifyError::in_module(
                &m.name,
                format!(
                    "signal '{}' (id={}) has width {} but hw_type width is {}",
                    sig.name, sig.id.0, sig.width, type_width
                ),
            ));
        }
    }

    let mut seen_ports: HashSet<&str> = HashSet::new();
    for port in &m.ports {
        if !seen_ports.insert(port.name.as_str()) {
            errors.push(VerifyError::in_module(
                &m.name,
                format!("duplicate port name '{}'", port.name),
            ));
        }
        match sig_map.get(&port.signal) {
            None => errors.push(VerifyError::in_module(
                &m.name,
                format!(
                    "port '{}' references unknown SignalId({})",
                    port.name, port.signal.0
                ),
            )),
            Some(sig) => {
                let expected_kind = match port.dir {
                    PortDir::Input => SignalKind::PortInput,
                    PortDir::Output => SignalKind::PortOutput,
                };
                if sig.kind != expected_kind {
                    errors.push(VerifyError::in_module(
                        &m.name,
                        format!(
                            "port '{}' has dir {:?} but signal '{}' has kind {:?}",
                            port.name, port.dir, sig.name, sig.kind
                        ),
                    ));
                }
            }
        }
    }

    for iface in &m.interfaces {
        for field in &iface.fields {
            if !sig_map.contains_key(&field.signal) {
                errors.push(VerifyError::in_module(
                    &m.name,
                    format!(
                        "interface '{}.{}' references unknown SignalId({})",
                        iface.name, field.field_path, field.signal.0
                    ),
                ));
            }
        }
    }

    // Track per-signal bit-interval drivers.
    let mut drives: HashMap<SignalId, Vec<BitDrive>> = HashMap::new();

    // Check instances.
    for (inst_idx, inst) in m.instances.iter().enumerate() {
        let Some(child) = module_map.get(&inst.module) else {
            errors.push(VerifyError::in_module(
                &m.name,
                format!(
                    "instance '{}' references unknown ModuleId({})",
                    inst.name, inst.module.0
                ),
            ));
            continue;
        };
        let mut connected_ports: HashSet<&str> = HashSet::new();
        for (port_name, parent_sig_id) in &inst.connections {
            if !connected_ports.insert(port_name.as_str()) {
                errors.push(VerifyError::in_module(
                    &m.name,
                    format!(
                        "instance '{}' connects port '{}' multiple times",
                        inst.name, port_name
                    ),
                ));
            }
            let Some(child_port) = child.port_by_name(port_name) else {
                errors.push(VerifyError::in_module(
                    &m.name,
                    format!(
                        "instance '{}' connects unknown port '{}' on module '{}'",
                        inst.name, port_name, child.name
                    ),
                ));
                continue;
            };
            let Some(parent_sig) = sig_map.get(parent_sig_id) else {
                errors.push(VerifyError::in_module(
                    &m.name,
                    format!(
                        "instance '{}' port '{}' connects unknown SignalId({})",
                        inst.name, port_name, parent_sig_id.0
                    ),
                ));
                continue;
            };
            if let Some(child_sig) = child.signal(child_port.signal)
                && parent_sig.width != child_sig.width
            {
                errors.push(VerifyError::in_module(
                    &m.name,
                    format!(
                        "instance '{}' port '{}' width mismatch: parent signal '{}' is {} bits, child port is {} bits",
                        inst.name, port_name, parent_sig.name, parent_sig.width, child_sig.width
                    ),
                ));
            }
            if child_port.dir == PortDir::Output {
                record_drive(
                    m,
                    parent_sig,
                    0,
                    parent_sig.width,
                    DriverSource::InstanceOutput(inst_idx, port_name.clone()),
                    &mut drives,
                    errors,
                );
            }
        }
    }

    // Check continuous assigns.
    for (assign_idx, assign) in m.assigns.iter().enumerate() {
        verify_expr(m, &sig_map, &assign.rhs, errors);
        if let Some((sig, lo, width)) = verify_lvalue(m, &sig_map, &assign.lhs, errors) {
            if assign.rhs.width() != width {
                errors.push(VerifyError::in_module(
                    &m.name,
                    format!(
                        "assign #{assign_idx} width mismatch: lhs is {width} bits, rhs is {} bits",
                        assign.rhs.width()
                    ),
                ));
            }
            record_drive(
                m,
                sig,
                lo,
                lo.saturating_add(width),
                DriverSource::Assign(assign_idx),
                &mut drives,
                errors,
            );
        }
    }

    // Check comb blocks.
    for (block_idx, block) in m.comb_blocks.iter().enumerate() {
        let src = DriverSource::CombBlock(block_idx);
        for stmt in &block.stmts {
            verify_stmt(m, &sig_map, stmt, &src, &mut drives, errors);
        }
    }

    // Check seq blocks.
    for (block_idx, block) in m.seq_blocks.iter().enumerate() {
        match sig_map.get(&block.clock) {
            None => errors.push(VerifyError::in_module(
                &m.name,
                format!(
                    "seq block #{block_idx} references unknown clock SignalId({})",
                    block.clock.0
                ),
            )),
            Some(clk_sig) if !matches!(clk_sig.hw_type, HwType::Clock) => {
                errors.push(VerifyError::in_module(
                    &m.name,
                    format!(
                        "seq block #{block_idx} clock signal '{}' must have HwType::Clock, found {:?}",
                        clk_sig.name, clk_sig.hw_type
                    ),
                ))
            }
            Some(clk_sig) if clk_sig.width != 1 => errors.push(VerifyError::in_module(
                &m.name,
                format!(
                    "seq block #{block_idx} clock signal '{}' must have width 1, found {}",
                    clk_sig.name, clk_sig.width
                ),
            )),
            Some(_) => {}
        }
        let src = DriverSource::SeqBlock {
            block_idx,
            clock: block.clock,
            edge: block.edge,
        };
        for stmt in &block.stmts {
            verify_stmt(m, &sig_map, stmt, &src, &mut drives, errors);
        }
    }
}

fn verify_stmt(
    m: &IrModule,
    sig_map: &HashMap<SignalId, &IrSignal>,
    stmt: &Stmt,
    source: &DriverSource,
    drives: &mut HashMap<SignalId, Vec<BitDrive>>,
    errors: &mut Vec<VerifyError>,
) {
    match stmt {
        Stmt::Assign { lhs, rhs } => {
            verify_expr(m, sig_map, rhs, errors);
            if let Some((sig, lo, width)) = verify_lvalue(m, sig_map, lhs, errors) {
                if rhs.width() != width {
                    errors.push(VerifyError::in_module(
                        &m.name,
                        format!(
                            "{}: assignment width mismatch: lhs is {width} bits, rhs is {} bits",
                            source.describe(),
                            rhs.width()
                        ),
                    ));
                }
                record_drive(
                    m,
                    sig,
                    lo,
                    lo.saturating_add(width),
                    source.clone(),
                    drives,
                    errors,
                );
            }
        }
        Stmt::If {
            cond,
            then_stmts,
            else_stmts,
        } => {
            verify_expr(m, sig_map, cond, errors);
            if cond.width() != 1 {
                errors.push(VerifyError::in_module(
                    &m.name,
                    format!(
                        "{}: if condition must have width 1, found {}",
                        source.describe(),
                        cond.width()
                    ),
                ));
            }
            for s in then_stmts {
                verify_stmt(m, sig_map, s, source, drives, errors);
            }
            for s in else_stmts {
                verify_stmt(m, sig_map, s, source, drives, errors);
            }
        }
        Stmt::Case {
            scrutinee,
            items,
            default,
            ..
        } => {
            verify_expr(m, sig_map, scrutinee, errors);
            let sw = scrutinee.width();
            if sw == 0 {
                errors.push(VerifyError::in_module(
                    &m.name,
                    format!("{}: case scrutinee cannot have width 0", source.describe()),
                ));
            }
            for item in items {
                for pat in &item.patterns {
                    verify_bit_const(m, pat, errors);
                    if pat.width != sw {
                        errors.push(VerifyError::in_module(
                            &m.name,
                            format!(
                                "{}: case pattern width {} does not match scrutinee width {sw}",
                                source.describe(),
                                pat.width
                            ),
                        ));
                    }
                }
                for s in &item.stmts {
                    verify_stmt(m, sig_map, s, source, drives, errors);
                }
            }
            for s in default {
                verify_stmt(m, sig_map, s, source, drives, errors);
            }
        }
    }
}

fn verify_lvalue<'a>(
    m: &IrModule,
    sig_map: &HashMap<SignalId, &'a IrSignal>,
    lhs: &LValue,
    errors: &mut Vec<VerifyError>,
) -> Option<(&'a IrSignal, u32, u32)> {
    let sig_id = lhs.signal();
    let Some(&sig) = sig_map.get(&sig_id) else {
        errors.push(VerifyError::in_module(
            &m.name,
            format!("lvalue references unknown SignalId({})", sig_id.0),
        ));
        return None;
    };

    match lhs {
        LValue::Whole { .. } => Some((sig, 0, sig.width)),
        LValue::Slice { lo, width, .. } => {
            let end = lo.checked_add(*width);
            if end.is_none_or(|e| e > sig.width) {
                errors.push(VerifyError::in_module(
                    &m.name,
                    format!(
                        "lvalue slice [{lo} +: {width}] out of bounds for signal '{}' of width {}",
                        sig.name, sig.width
                    ),
                ));
                return None;
            }
            Some((sig, *lo, *width))
        }
    }
}

fn record_drive(
    m: &IrModule,
    sig: &IrSignal,
    lo: u32,
    hi_excl: u32,
    source: DriverSource,
    drives: &mut HashMap<SignalId, Vec<BitDrive>>,
    errors: &mut Vec<VerifyError>,
) {
    if sig.kind == SignalKind::PortInput {
        errors.push(VerifyError::in_module(
            &m.name,
            format!(
                "input port '{}' cannot be driven by {}",
                sig.name,
                source.describe()
            ),
        ));
        return;
    }

    match (&sig.kind, &source) {
        (SignalKind::Reg, DriverSource::SeqBlock { .. }) => {}
        (SignalKind::Reg, _) => {
            errors.push(VerifyError::in_module(
                &m.name,
                format!(
                    "register '{}' may only be driven in seq_blocks, not {}",
                    sig.name,
                    source.describe()
                ),
            ));
            return;
        }
        (_, DriverSource::SeqBlock { .. }) => {
            errors.push(VerifyError::in_module(
                &m.name,
                format!(
                    "non-register signal '{}' ({:?}) cannot be driven in {}",
                    sig.name,
                    sig.kind,
                    source.describe()
                ),
            ));
            return;
        }
        _ => {}
    }

    // Zero-width writes do not drive any physical bits.
    if lo == hi_excl {
        return;
    }

    let entry = drives.entry(sig.id).or_default();
    for prev in entry.iter() {
        let overlaps = prev.lo < hi_excl && lo < prev.hi_excl;
        if !overlaps {
            continue;
        }
        // Multiple writes within the exact same procedural block (e.g., if/else branches) are valid.
        if prev.source == source {
            continue;
        }
        match (&prev.source, &source) {
            (
                DriverSource::SeqBlock {
                    clock: c1,
                    edge: e1,
                    ..
                },
                DriverSource::SeqBlock {
                    clock: c2,
                    edge: e2,
                    ..
                },
            ) if c1 != c2 || e1 != e2 => {
                errors.push(VerifyError::in_module(
                    &m.name,
                    format!(
                        "register '{}' bits [{}..{}] driven by multiple clock domains ({} and {})",
                        sig.name,
                        lo.max(prev.lo),
                        hi_excl.min(prev.hi_excl),
                        prev.source.describe(),
                        source.describe()
                    ),
                ));
            }
            _ => {
                errors.push(VerifyError::in_module(
                    &m.name,
                    format!(
                        "signal '{}' bits [{}..{}] have multiple/conflicting drivers ({} and {})",
                        sig.name,
                        lo.max(prev.lo),
                        hi_excl.min(prev.hi_excl),
                        prev.source.describe(),
                        source.describe()
                    ),
                ));
            }
        }
    }
    entry.push(BitDrive {
        lo,
        hi_excl,
        source,
    });
}

fn verify_bit_const(m: &IrModule, c: &BitConst, errors: &mut Vec<VerifyError>) {
    if c.bits.len() != c.width as usize {
        errors.push(VerifyError::in_module(
            &m.name,
            format!(
                "BitConst width {} does not match bit string length {} (\"{}\")",
                c.width,
                c.bits.len(),
                c.bits
            ),
        ));
    }
    for ch in c.bits.chars() {
        if !matches!(ch, '0' | '1') {
            errors.push(VerifyError::in_module(
                &m.name,
                format!(
                    "BitConst contains invalid non-binary character '{ch}' in \"{}\" (expected '0' or '1')",
                    c.bits
                ),
            ));
            break;
        }
    }
}

fn verify_expr(
    m: &IrModule,
    sig_map: &HashMap<SignalId, &IrSignal>,
    expr: &Expr,
    errors: &mut Vec<VerifyError>,
) {
    match expr {
        Expr::Const(c) => verify_bit_const(m, c, errors),
        Expr::Signal { id, width } => match sig_map.get(id) {
            None => errors.push(VerifyError::in_module(
                &m.name,
                format!("expression references unknown SignalId({})", id.0),
            )),
            Some(sig) if sig.width != *width => errors.push(VerifyError::in_module(
                &m.name,
                format!(
                    "expression Signal '{}' has width {} but declaration has width {}",
                    sig.name, width, sig.width
                ),
            )),
            Some(_) => {}
        },
        Expr::Unary { op, operand, width } => {
            verify_expr(m, sig_map, operand, errors);
            let expected = match op {
                UnaryOp::BitNot => operand.width(),
                UnaryOp::LogNot | UnaryOp::RedAnd | UnaryOp::RedOr | UnaryOp::RedXor => 1,
            };
            if *width != expected {
                errors.push(VerifyError::in_module(
                    &m.name,
                    format!(
                        "unary {op:?} width mismatch: declared {width}, expected {expected}"
                    ),
                ));
            }
        }
        Expr::Binary {
            op,
            lhs,
            rhs,
            width,
        } => {
            verify_expr(m, sig_map, lhs, errors);
            verify_expr(m, sig_map, rhs, errors);
            let lw = lhs.width();
            let rw = rhs.width();
            match op {
                BinaryOp::BitAnd
                | BinaryOp::BitOr
                | BinaryOp::BitXor
                | BinaryOp::Add
                | BinaryOp::Sub
                | BinaryOp::Mul
                | BinaryOp::Div
                | BinaryOp::Rem => {
                    if lw != rw {
                        errors.push(VerifyError::in_module(
                            &m.name,
                            format!("binary {op:?} operand width mismatch: lhs={lw}, rhs={rw}"),
                        ));
                    }
                    if *width != lw {
                        errors.push(VerifyError::in_module(
                            &m.name,
                            format!(
                                "binary {op:?} result width mismatch: declared {width}, expected {lw}"
                            ),
                        ));
                    }
                }
                BinaryOp::Shl | BinaryOp::LShr | BinaryOp::AShr => {
                    if *width != lw {
                        errors.push(VerifyError::in_module(
                            &m.name,
                            format!(
                                "shift {op:?} result width mismatch: declared {width}, expected lhs width {lw}"
                            ),
                        ));
                    }
                }
                BinaryOp::Eq
                | BinaryOp::Neq
                | BinaryOp::ULt
                | BinaryOp::ULte
                | BinaryOp::UGt
                | BinaryOp::UGte
                | BinaryOp::SLt
                | BinaryOp::SLte
                | BinaryOp::SGt
                | BinaryOp::SGte => {
                    if lw != rw {
                        errors.push(VerifyError::in_module(
                            &m.name,
                            format!("comparison {op:?} operand width mismatch: lhs={lw}, rhs={rw}"),
                        ));
                    }
                    if *width != 1 {
                        errors.push(VerifyError::in_module(
                            &m.name,
                            format!(
                                "comparison {op:?} result width must be 1, declared {width}"
                            ),
                        ));
                    }
                }
            }
        }
        Expr::Slice { operand, hi, lo } => {
            verify_expr(m, sig_map, operand, errors);
            let ow = operand.width();
            if ow == 0 || lo > hi || *hi >= ow {
                errors.push(VerifyError::in_module(
                    &m.name,
                    format!(
                        "slice [{hi}:{lo}] out of bounds for operand of width {ow}"
                    ),
                ));
            }
        }
        Expr::Concat { parts, width } => {
            let mut sum = 0u32;
            for p in parts {
                verify_expr(m, sig_map, p, errors);
                sum = sum.saturating_add(p.width());
            }
            if sum != *width {
                errors.push(VerifyError::in_module(
                    &m.name,
                    format!("concat width mismatch: declared {width}, sum of parts is {sum}"),
                ));
            }
        }
        Expr::Repeat {
            operand,
            count,
            width,
        } => {
            verify_expr(m, sig_map, operand, errors);
            let expected = operand.width().checked_mul(*count);
            if expected != Some(*width) {
                errors.push(VerifyError::in_module(
                    &m.name,
                    format!(
                        "repeat width mismatch: declared {width}, operand width {} * count {count}",
                        operand.width()
                    ),
                ));
            }
        }
        Expr::ZeroExtend { operand, width } | Expr::SignExtend { operand, width } => {
            verify_expr(m, sig_map, operand, errors);
            if *width < operand.width() {
                errors.push(VerifyError::in_module(
                    &m.name,
                    format!(
                        "extend target width {width} is smaller than operand width {}",
                        operand.width()
                    ),
                ));
            }
        }
        Expr::Mux {
            cond,
            then_val,
            else_val,
            width,
        } => {
            verify_expr(m, sig_map, cond, errors);
            verify_expr(m, sig_map, then_val, errors);
            verify_expr(m, sig_map, else_val, errors);
            if cond.width() != 1 {
                errors.push(VerifyError::in_module(
                    &m.name,
                    format!("mux condition width must be 1, found {}", cond.width()),
                ));
            }
            if then_val.width() != *width || else_val.width() != *width {
                errors.push(VerifyError::in_module(
                    &m.name,
                    format!(
                        "mux branch width mismatch: declared {width}, then={}, else={}",
                        then_val.width(),
                        else_val.width()
                    ),
                ));
            }
        }
        Expr::Select {
            index,
            elements,
            width,
            ..
        } => {
            verify_expr(m, sig_map, index, errors);
            if elements.len() < 2 {
                errors.push(VerifyError::in_module(
                    &m.name,
                    format!("select must have at least 2 elements, found {}", elements.len()),
                ));
            }
            if index.width() == 0 {
                errors.push(VerifyError::in_module(
                    &m.name,
                    "select index cannot have width 0",
                ));
            }
            for (i, elem) in elements.iter().enumerate() {
                verify_expr(m, sig_map, elem, errors);
                if elem.width() != *width {
                    errors.push(VerifyError::in_module(
                        &m.name,
                        format!(
                            "select element #{i} width {} does not match select width {width}",
                            elem.width()
                        ),
                    ));
                }
            }
        }
    }
}
