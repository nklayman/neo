//! Registers and resets (design/clocks-and-resets.md §5–§6).
//!
//! Tracks every register of the module being checked, the data flow between signals, and the
//! signals that control decisions, then enforces the reset rules of §6.4:
//!
//! 1. A register whose type holds state (an enum, or a union without an `@reset` variant, not
//!    inside another union's payload) needs a reset value or `noreset`.
//! 2. A register whose value reaches a control decision (`if`/`?:` condition, `case`/`match`
//!    scrutinee) needs a reset value or `noreset`. Reads through a `match` payload binding are
//!    guarded by the match on the tag, so they don't require the matched register to be reset,
//!    but the decision still depends on whatever was written into that payload.

use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use neo_diag::{Diagnostic, Span};

use crate::checker::Checker;
use crate::context::DecisionKind;
use crate::types::{
    AssignPath, AssignRoot, CtrlRead, LogicTy, ModuleOrigin, RegResetDecision, RegisterInfo,
    TagPaths,
};

type Ports = Vec<(String, AssignRoot)>;

#[derive(Default)]
pub(crate) struct ResetGraph {
    pub ports: HashMap<crate::types::DeclId, (Ports, Ports)>,
    pub instances: Vec<crate::types::ModuleInstInfo>,
    ctrl: crate::context::CtrlState,
    flagged: HashSet<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Trace {
    root: AssignRoot,
    fields: Vec<String>,
    tag: bool,
    guarded: bool,
    // When walking from an instance output into a child, leave only via
    // that same instance. Identical module specializations must not alias.
    instances: Vec<u32>,
}

/// Whether a value of type `ty` can carry a union tag without bit reinterpretation.
pub(crate) fn ty_can_carry_tag(ty: &LogicTy) -> bool {
    matches!(
        ty,
        LogicTy::Union { .. }
            | LogicTy::Option(_)
            | LogicTy::Struct { .. }
            | LogicTy::Tuple(_)
            | LogicTy::Array { .. }
    )
}

impl Checker<'_> {
    // =========================================================================
    // Read collection
    // =========================================================================

    /// Records a hardware read into every active control-read collector.
    pub(crate) fn record_ctrl_read(&mut self, read: CtrlRead) {
        let depth = self.mod_ctx.ctrl.payload_depth;
        for (base, reads) in &mut self.mod_ctx.ctrl.sinks {
            reads.push((read.clone(), depth > *base));
        }
    }

    /// Runs `f`, returning the hardware reads it made and whether each was inside a union
    /// payload constructor (`.Valid(x)`), which doesn't affect the constructed value's tag.
    pub(crate) fn collect_ctrl_reads<R>(
        &mut self,
        f: impl FnOnce(&mut Self) -> R,
    ) -> (R, Vec<(CtrlRead, bool)>) {
        let base = self.mod_ctx.ctrl.payload_depth;
        self.mod_ctx.ctrl.sinks.push((base, Vec::new()));
        let res = f(self);
        let reads = self.mod_ctx.ctrl.sinks.pop().map(|(_, r)| r).unwrap_or_default();
        (res, reads)
    }

    /// Runs `f` while evaluating the payload of a union variant constructor.
    pub(crate) fn with_union_payload<R>(&mut self, f: impl FnOnce(&mut Self) -> R) -> R {
        self.mod_ctx.ctrl.payload_depth += 1;
        let res = f(self);
        self.mod_ctx.ctrl.payload_depth -= 1;
        res
    }

    /// Records that `dst` takes its value from `reads`.
    pub(crate) fn record_ctrl_edge(&mut self, dst: &AssignPath, reads: &[(CtrlRead, bool)]) {
        if reads.is_empty() {
            return;
        }
        self.mod_ctx.ctrl.edges.push((dst.clone(), reads.to_vec()));
    }

    /// Evaluates the RHS of a `let` binding, attaching a synthetic read path when it produces
    /// a computed hardware value so downstream control decisions still trace back to its inputs.
    pub(crate) fn eval_let_binding(
        &mut self,
        expr: &neo_syntax::Expr,
        name: &neo_syntax::Ident,
        scope: &crate::scope::Scope,
    ) -> crate::types::MetaVal {
        let (mut val, ctrl_reads) =
            self.collect_ctrl_reads(|this| this.eval_expr(expr, scope, None));
        if let crate::types::MetaVal::LogicVal(ref mut lv) = val
            && lv.effective_path().is_none()
            && lv.payload_reads.is_none()
            && !ctrl_reads.is_empty()
        {
            let sid = self.fresh_signal_id();
            let path = AssignPath::signal(sid, name.name.clone());
            self.record_ctrl_edge(&path, &ctrl_reads);
            lv.read_path = Some(path);
        }
        val
    }

    /// Records a control decision made on `reads`.
    pub(crate) fn record_decision(
        &mut self,
        reads: &[(CtrlRead, bool)],
        kind: DecisionKind,
        span: Span,
    ) {
        if reads.is_empty() {
            return;
        }
        let reads = reads
            .iter()
            .filter(|(_, payload)| kind != DecisionKind::Match || !payload)
            .map(|(r, _)| r.clone())
            .collect();
        self.mod_ctx.ctrl.decisions.push((reads, kind, span));
    }

    /// Payload reads to attach to `match` bindings of a scrutinee whose evaluation made `reads`.
    pub(crate) fn payload_reads_of(reads: &[(CtrlRead, bool)]) -> Option<Rc<Vec<CtrlRead>>> {
        if reads.is_empty() {
            return None;
        }
        Some(Rc::new(
            reads
                .iter()
                .map(|(r, _)| CtrlRead {
                    guarded: true,
                    ..r.clone()
                })
                .collect(),
        ))
    }

    // =========================================================================
    // Registers
    // =========================================================================

    /// Declares register `sid` with the given reset decision.
    pub(crate) fn declare_register(
        &mut self,
        sid: u32,
        name: impl Into<String>,
        span: Span,
        ty: LogicTy,
        reset: RegResetDecision,
    ) {
        self.mod_ctx.ctrl.registers.insert(
            sid,
            RegisterInfo {
                name: name.into(),
                span,
                ty,
                reset,
            },
        );
    }

    /// Returns `true` if `root` is a register of the module being checked.
    pub(crate) fn is_register_root(&self, root: &AssignRoot) -> bool {
        matches!(root, AssignRoot::Signal { id, .. } if self.mod_ctx.ctrl.registers.contains_key(id))
    }

    /// The reset decision of a register with no reset value and no `noreset` (§6.3).
    pub(crate) fn default_reset_decision(&mut self, ty: &LogicTy) -> RegResetDecision {
        let whole = match ty {
            LogicTy::Option(_) => true,
            LogicTy::Union { decl, .. } => self.union_reset_variant(*decl).is_some(),
            _ => false,
        };
        if whole || self.has_reset_tags(ty) {
            RegResetDecision::DefaultTags { whole }
        } else {
            RegResetDecision::None
        }
    }

    /// Name of the `@reset` variant of union `decl`, if it has one.
    pub(crate) fn union_reset_variant(&self, decl: crate::types::DeclId) -> Option<String> {
        self.get_union_decl(decl)
            .variants
            .iter()
            .find(|v| v.reset_attr.is_some())
            .map(|v| v.name.name.clone())
    }

    /// Hover note describing an implied default reset value (§6.3), if any.
    pub(crate) fn implied_reset_note(
        &mut self,
        ty: &LogicTy,
        reset: &neo_syntax::RegReset,
    ) -> Option<String> {
        if !matches!(reset, neo_syntax::RegReset::Default) {
            return None;
        }
        match ty {
            LogicTy::Option(_) => Some("resets to `.Invalid`".to_string()),
            LogicTy::Union { decl, .. } => self
                .union_reset_variant(*decl)
                .map(|v| format!("resets to `.{v}`")),
            _ if self.has_reset_tags(ty) => Some("resets union tags by default".to_string()),
            _ => None,
        }
    }

    /// Whether a default reset applies to some union tag inside `ty` (not inside a payload).
    fn has_reset_tags(&mut self, ty: &LogicTy) -> bool {
        match ty {
            LogicTy::Option(_) => true,
            LogicTy::Union { decl, .. } => self.union_reset_variant(*decl).is_some(),
            LogicTy::Struct { decl, args } => {
                let fields = self.instantiate_struct_fields(*decl, args).unwrap_or_default();
                fields.iter().any(|(_, fty, _)| self.has_reset_tags(fty))
            }
            LogicTy::Tuple(elems) => elems.iter().any(|e| self.has_reset_tags(e)),
            LogicTy::Array { elem, .. } => self.has_reset_tags(elem),
            _ => false,
        }
    }

    /// Describes state in `ty` that a default reset doesn't cover: an enum, or a union with no
    /// `@reset` variant, that isn't inside another union's payload (§6.4 rule 1).
    fn unreset_state_in(&mut self, ty: &LogicTy) -> Option<String> {
        match ty {
            LogicTy::Enum(decl) => Some(format!("the enum `{}`", self.decls.get(*decl).name)),
            LogicTy::Union { decl, .. } => {
                if self.union_reset_variant(*decl).is_some() {
                    None
                } else {
                    Some(format!(
                        "the union `{}`, which has no `@reset` variant",
                        self.decls.get(*decl).name
                    ))
                }
            }
            LogicTy::Struct { decl, args } => {
                let fields = self.instantiate_struct_fields(*decl, args).unwrap_or_default();
                fields.iter().find_map(|(_, fty, _)| self.unreset_state_in(fty))
            }
            LogicTy::Tuple(elems) => elems.iter().find_map(|e| self.unreset_state_in(e)),
            LogicTy::Array { elem, .. } => self.unreset_state_in(elem),
            _ => None,
        }
    }

    fn line_of(&self, span: Span) -> u32 {
        self.program
            .files
            .get(&span.file)
            .map_or(0, |unit| unit.line_col(span.start).0)
    }

    /// Enforces the reset rules of §6.4 on the module that was just checked.
    pub(crate) fn check_register_resets(&mut self) {
        let ctrl = std::mem::take(&mut self.mod_ctx.ctrl);
        let mut regs: Vec<(u32, RegisterInfo)> = ctrl.registers.into_iter().collect();
        regs.sort_by_key(|(_, r)| (r.span.start, r.span.end));
        let mut flagged: HashSet<u32> = HashSet::new();

        // Rule 1: registers whose type holds state.
        for (sid, reg) in &regs {
            if matches!(
                reg.reset,
                RegResetDecision::Value | RegResetDecision::NoReset | RegResetDecision::ExplicitTags(_)
            ) {
                continue;
            }
            if let Some(what) = self.unreset_state_in(&reg.ty) {
                flagged.insert(*sid);
                self.diagnostics.push(
                    Diagnostic::error(
                        "unreset_state_register",
                        reg.span,
                        format!("`{}` holds {what}, but has no reset value.", reg.name),
                    )
                    .with_note(
                        "give it a reset value (`= v`), or mark it `noreset` if it is always written before it is read",
                    ),
                );
            }
        }

        self.reset_graph.ctrl.registers.extend(regs);
        self.reset_graph.ctrl.edges.extend(ctrl.edges);
        self.reset_graph.ctrl.decisions.extend(ctrl.decisions);
        self.reset_graph.flagged.extend(flagged);
    }

    pub(crate) fn warn_ineffective_reset(&mut self, timing: &crate::TimingVal, span: Span) {
        if let Some(crate::ClockDomain::Clock { has_reset, .. }) = timing.clock_domain()
            && self.solver.check_validity(&has_reset.not()) == neo_z3::Validity::Valid
        {
            self.emit_warning(
                "ineffective_reset",
                span,
                "This clock has no reset. The reset value has no effect.",
            );
        }
    }

    // Wait for forward declarations before connecting parent and child ports.
    pub(crate) fn check_control_resets(&mut self) {
        let ResetGraph {
            ctrl,
            ports,
            instances,
            mut flagged,
        } = std::mem::take(&mut self.reset_graph);
        let mut enter = HashMap::new();
        let mut leave: HashMap<AssignRoot, Vec<(u32, AssignRoot)>> = HashMap::new();
        for inst in instances {
            let ModuleOrigin::Decl(decl) = inst.origin else {
                continue;
            };
            let Some((inputs, outputs)) = ports.get(&decl) else {
                continue;
            };
            let resolve = |key: &str| -> Option<AssignRoot> {
                if let Some(port) = key.strip_prefix("port:") {
                    return Some(
                        AssignPath::submodule_port(inst.inst_id, &inst.inst_name, port).root,
                    );
                }
                let (interface, field) = key.strip_prefix("intf:")?.split_once('.')?;
                let intf = inst.interfaces.get(interface)?;
                Some(AssignPath::interface_field(intf.inst_id, &intf.inst_name, field).root)
            };
            for (key, root) in inputs {
                if let Some(parent) = resolve(key) {
                    leave
                        .entry(root.clone())
                        .or_default()
                        .push((inst.inst_id, parent));
                }
            }
            for (key, root) in outputs {
                if let Some(parent) = resolve(key) {
                    enter.insert(parent, (inst.inst_id, root.clone()));
                }
            }
        }
        let reg_map = ctrl.registers;
        let mut edges_by_dst: HashMap<_, Vec<_>> = HashMap::new();
        for (dst, reads) in &ctrl.edges {
            edges_by_dst
                .entry(&dst.root)
                .or_default()
                .push((dst.fields(), reads));
        }
        let mut work = Vec::new();
        for (reads, kind, span) in ctrl.decisions {
            for r in reads {
                work.push((
                    Trace {
                        root: r.root,
                        fields: r.fields,
                        tag: kind == DecisionKind::Match && r.is_union,
                        guarded: r.guarded,
                        instances: vec![],
                    },
                    kind,
                    span,
                ));
            }
        }
        work.reverse();
        let mut visited = HashSet::new();
        while let Some((trace, kind, span)) = work.pop() {
            if self.ctx.is_cancelled() {
                break;
            }
            if visited.contains(&trace) {
                continue;
            }
            let Trace {
                ref root,
                tag,
                guarded,
                ..
            } = trace;
            if let Some((id, child)) = enter.get(root)
                && !trace.instances.contains(id)
            {
                let mut next = trace.clone();
                next.instances.push(*id);
                next.root = child.clone();
                work.push((next, kind, span));
            }
            if let Some(parents) = leave.get(root) {
                for (id, parent) in parents {
                    if trace.instances.last().is_some_and(|last| last != id) {
                        continue;
                    }
                    let mut next = trace.clone();
                    next.instances.pop();
                    next.root = parent.clone();
                    work.push((next, kind, span));
                }
            }
            if !guarded
                && let AssignRoot::Signal { id, .. } = root
                && let Some(reg) = reg_map.get(id)
                && !flagged.contains(id)
            {
                let satisfied = match &reg.reset {
                    RegResetDecision::Value | RegResetDecision::NoReset => true,
                    RegResetDecision::ExplicitTags(paths) => tag || !paths.exposes_payload(&trace.fields),
                    RegResetDecision::DefaultTags { .. } => tag,
                    RegResetDecision::None => false,
                };
                if !satisfied {
                    flagged.insert(*id);
                    let line = self.line_of(span);
                    let detail = match reg.reset {
                        RegResetDecision::ExplicitTags(_) => "its reset leaves a union payload uninitialized",
                        RegResetDecision::DefaultTags { .. } => "only has a default reset for union tags",
                        _ => "has no reset value",
                    };
                    let note = if matches!(reg.reset, RegResetDecision::ExplicitTags(_)) {
                        "use `match` to guard payload reads, or reset every bit with `= 0`"
                    } else {
                        "give it a reset value (`= v`), or mark it `noreset` if it is always written before it is read"
                    };
                    self.diagnostics.push(
                        Diagnostic::error(
                            "unreset_control_register",
                            reg.span,
                            format!(
                                "`{}` controls {} on line {line}, but {detail}.",
                                reg.name,
                                kind.describe()
                            ),
                        )
                        .with_related(span, "decision here")
                        .with_note(note),
                    );
                }
            }
            if let Some(srcs) = edges_by_dst.get(root) {
                for (dst, edge_reads) in srcs {
                    if !trace.fields.starts_with(dst) && !dst.starts_with(&trace.fields) {
                        continue;
                    }
                    for (r, in_payload) in *edge_reads {
                        if tag && *in_payload {
                            continue;
                        }
                        // A payload read guarded by a matched union remains guarded across whole-
                        // union/struct copies (`!in_payload`), but becomes unguarded once we cross
                        // into a union constructor payload (`*in_payload`, e.g. `.Valid(raw)`).
                        let next_guarded = r.guarded || (guarded && !*in_payload);
                        let mut fields = r.fields.clone();
                        if r.is_union
                            && fields.is_empty()
                            && let Some(rest) = trace.fields.get(dst.len()..)
                        {
                            fields.extend_from_slice(rest);
                        }
                        work.push((
                            Trace {
                                root: r.root.clone(),
                                fields,
                                tag: tag && r.is_union,
                                guarded: next_guarded,
                                instances: trace.instances.clone(),
                            },
                            kind,
                            span,
                        ));
                    }
                }
            }
            // Mark visited after borrowing `trace` (no outer-loop early continues above).
            visited.insert(trace);
        }
    }
}

impl Checker<'_> {
    /// Checks a register's clock, reset value, and reset decision, and records it.
    /// `sid` is the register's root signal.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn register_decl(
        &mut self,
        sid: u32,
        name: &neo_syntax::Ident,
        timing: &crate::timing::TimingVal,
        ty: &LogicTy,
        reset: &neo_syntax::RegReset,
        span: Span,
        scope: &crate::scope::Scope,
    ) {
        use crate::timing::TimingVal;
        match timing {
            TimingVal::Constant => {
                self.emit_error(
                    "reg_without_clock",
                    name.span,
                    format!(
                        "Register `{}` has `Constant` timing, so it has no clock. Give it a timing on a clock, like `reg {}(t + 1): T`.",
                        name.name, name.name
                    ),
                );
            }
            TimingVal::Invalid | TimingVal::SingleCycle { .. } | TimingVal::Dynamic { .. } => {}
        }
        let decision = match reset {
            neo_syntax::RegReset::Default => self.default_reset_decision(ty),
            neo_syntax::RegReset::NoReset(_) => RegResetDecision::NoReset,
            neo_syntax::RegReset::Value(v) => {
                self.warn_ineffective_reset(timing, v.span());
                self.check_reset_value(v, ty, scope)
            }
        };
        self.declare_register(sid, name.name.clone(), span, ty.clone(), decision);
    }

    /// A packed cast can construct the same tag-only resets as a literal.
    /// Follow the low-to-high layout used by the elaborator's reset mask.
    pub(crate) fn packed_reset_tags(&mut self, ty: &LogicTy, mut bits: Option<u128>) -> TagPaths {
        let mut tags = TagPaths::default();
        let fields = match ty {
            LogicTy::Option(_) => {
                return if bits.is_some_and(|v| v & 1 != 0) {
                    tags
                } else {
                    TagPaths::root()
                };
            }
            LogicTy::Union { decl, args } => {
                let variants = self
                    .instantiate_union_variants(*decl, args)
                    .unwrap_or_default();
                let mask = variants.len().next_power_of_two() - 1;
                let tag = bits.map(|v| v as usize & mask);
                if variants.iter().any(|(_, payload, _)| payload.is_some())
                    && variants
                        .iter()
                        .enumerate()
                        .any(|(i, (_, payload, _))| payload.is_none() && tag.is_none_or(|t| i == t))
                {
                    return TagPaths::root();
                }
                return tags;
            }
            LogicTy::Struct { decl, args } => self
                .instantiate_struct_fields(*decl, args)
                .unwrap_or_default()
                .into_iter()
                .map(|(name, ty, _)| (name, ty))
                .collect::<Vec<_>>(),
            LogicTy::Tuple(elems) => elems
                .iter()
                .enumerate()
                .map(|(i, ty)| (i.to_string(), ty.clone()))
                .collect(),
            LogicTy::Array { elem, len } => {
                // Control paths merge indices. Stop once the remaining elements
                // have identical bits, even for a very large or symbolic array.
                let count = len.as_i64().unwrap_or(i64::MAX);
                for _ in 0..count {
                    tags.merge(&self.packed_reset_tags(elem, bits));
                    let rest = self.remaining_bits(bits, elem);
                    if rest == bits {
                        break;
                    }
                    bits = rest;
                }
                return tags;
            }
            _ => return tags,
        };
        for (name, field) in fields {
            tags.add_field(&name, &self.packed_reset_tags(&field, bits));
            bits = self.remaining_bits(bits, &field);
        }
        tags
    }

    fn remaining_bits(&mut self, bits: Option<u128>, ty: &LogicTy) -> Option<u128> {
        let bits = bits?;
        if bits == 0 {
            return Some(0);
        }
        let width = self.compute_bit_width_silent(ty)?.as_i64()?;
        Some(bits.checked_shr(u32::try_from(width).ok()?).unwrap_or(0))
    }

    /// Checks that a reset value is a constant of type `ty`. `0` means all-zero bits and is
    /// accepted for any type (§6.2).
    pub(crate) fn check_reset_value(
        &mut self,
        expr: &neo_syntax::Expr,
        ty: &LogicTy,
        scope: &crate::scope::Scope,
    ) -> RegResetDecision {
        use crate::types::MetaVal;
        if matches!(
            expr,
            neo_syntax::Expr::Number {
                value: 0,
                width: None,
                ..
            }
        ) {
            return RegResetDecision::Value;
        }
        match self.eval_expr(expr, scope, Some(ty)) {
            MetaVal::LogicVal(v) => {
                self.check_logic_assignable(&v.ty, ty, expr.span());
                if !matches!(
                    v.timing,
                    crate::timing::TimingVal::Constant | crate::timing::TimingVal::Invalid
                ) {
                    self.emit_error(
                        "reset_value_not_constant",
                        expr.span(),
                        "A reset value must be a constant.",
                    );
                }
                if !v.tag_only.is_empty() {
                    return RegResetDecision::ExplicitTags(v.tag_only);
                }
            }
            MetaVal::Invalid => {}
            other => {
                self.emit_error(
                    "type_mismatch",
                    expr.span(),
                    format!("A reset value must be a logic value, got `{}`.", other.kind_name()),
                );
            }
        }
        RegResetDecision::Value
    }
}

impl Checker<'_> {
    /// Enforces §6.1: inside `seq`, only registers (and `logic` temporaries declared in the
    /// block) may be assigned; registers may only be assigned inside `seq`.
    pub(crate) fn check_assign_target_kind(
        &mut self,
        path: &AssignPath,
        is_seq_local: bool,
        in_seq: bool,
        span: Span,
    ) {
        let is_reg = self.is_register_root(&path.root);
        if in_seq && !is_reg && !is_seq_local {
            let msg = match &path.root {
                AssignRoot::Signal { id, name: root } if self.mod_ctx.ctrl.outputs.contains(id) => {
                    format!(
                        "Output `{root}` is not a register, so it can't be assigned in `seq`. Declare it `output reg {root}(...)`."
                    )
                }
                AssignRoot::Signal { name: root, .. } => format!(
                    "`{root}` is a `logic`, which is always combinational, so it can't be assigned in `seq`. Declare it `reg {root}(...)` instead."
                ),
                AssignRoot::SubmodulePort { .. } | AssignRoot::InterfaceField { .. } => {
                    let name = path.display_name();
                    format!(
                        "`{name}` is not a register, so it can't be assigned in `seq`. Assign a `reg` in `seq` and drive `{name}` from it."
                    )
                }
            };
            self.emit_error("seq_assigns_non_register", span, msg);
        } else if !in_seq && is_reg {
            let name = path.display_name();
            self.emit_error(
                "reg_assigned_outside_seq",
                span,
                format!(
                    "Register `{name}` can only be assigned inside a `seq` block on its clock."
                ),
            );
        }
    }
}

/// Kind of a clock's reset, declared on a `@top` clock parameter (§5.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ResetKind {
    Sync,
    Async,
}

/// A `@top` clock's declared reset: `Clock(reset: async, active: low)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ClockResetSpec {
    pub kind: ResetKind,
    pub active_low: bool,
}

/// Parses the arguments of a `Clock(...)` parameter type. Returns the declared reset (or `None`
/// for a plain `Clock`) and any errors as `(span, message)`.
pub fn parse_clock_reset_args(
    args: &[neo_syntax::Expr],
) -> (Option<ClockResetSpec>, Vec<(Span, String)>) {
    use neo_syntax::Expr;
    let mut errors = Vec::new();
    let mut kind = None;
    let mut active_low = None;
    for a in args {
        let Expr::NamedArg { name, value, span } = a else {
            errors.push((
                a.span(),
                "Expected `reset: sync|async` or `active: high|low`.".to_string(),
            ));
            continue;
        };
        let word = match value.as_ref() {
            Expr::Ident(id) => id.name.as_str(),
            _ => "",
        };
        match (name.name.as_str(), word) {
            ("reset", "sync") if kind.is_none() => kind = Some(ResetKind::Sync),
            ("reset", "async") if kind.is_none() => kind = Some(ResetKind::Async),
            ("active", "high") if active_low.is_none() => active_low = Some(false),
            ("active", "low") if active_low.is_none() => active_low = Some(true),
            ("reset", _) => errors.push((*span, "Expected `reset: sync` or `reset: async`.".to_string())),
            ("active", _) => errors.push((*span, "Expected `active: high` or `active: low`.".to_string())),
            (other, _) => errors.push((
                name.span,
                format!("Unknown clock argument `{other}`; expected `reset` or `active`."),
            )),
        }
    }
    if kind.is_none() && active_low.is_some() {
        errors.push((
            args.first().map_or(Span::point(neo_diag::FileId(0), 0), neo_syntax::Expr::span),
            "`active:` requires a reset: write `Clock(reset: sync, active: low)`.".to_string(),
        ));
    }
    let spec = kind.map(|kind| ClockResetSpec {
        kind,
        active_low: active_low.unwrap_or(false),
    });
    (spec, errors)
}
