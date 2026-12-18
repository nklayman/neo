use std::collections::{HashMap, HashSet, VecDeque};

use neo_diag::{Diagnostic, Span};
use neo_syntax::{
    AssignBody, BlockExpr, CasePattern, Expr, FieldName, Ident, InterfaceItem, MatchPattern,
    ModuleIo, ParamBlock, ParamDecl, Stmt, TimingExpr,
};
use neo_z3::{CheckResult, SymbolicVar, Validity, Z3Context, Z3Solver};

use crate::assign::{AssignOutcome, AssignTracker, ConcreteStep, path_to_concrete_steps};
use crate::checker::{CachedModuleInst, Checker};
use crate::expr::{CaseCheckState, MAX_EXPR_DEPTH};
use crate::scope::Scope;
use crate::hir::HirClockPort;
use crate::timing::{ClockDomain, TimingVal};
use crate::types::{
    AssignPath, AssignRoot, AssignStep, BuiltinKind, DeclId, DeclKind, ExternalAssignTiming,
    InterfaceFieldInfo, InterfaceInstInfo, InterfaceKind, InterfaceRefInfo, LogicTy, LogicValInfo,
    MetaVal, ModuleInstInfo, ModuleOrigin, PortInfo, TypeArg,
};

#[derive(Debug, Clone, Default)]
pub(crate) struct CombReadState {
    /// Signals/paths already written earlier along the current execution path in this `comb` block.
    pub written: AssignTracker,
    /// Signals/paths that were read BEFORE being written along the current execution path in this `comb` block.
    pub read_before_write: Vec<AssignPath>,
    rbw_by_root: HashMap<AssignRoot, Vec<usize>>,
    rbw_symbolic_by_root: HashMap<AssignRoot, Vec<usize>>,
    rbw_concrete: HashMap<AssignRoot, HashSet<(Vec<ConcreteStep>, Option<neo_z3::BoolExpr>)>>,
}

impl CombReadState {
    fn matches_any_rbw_idx(&self, idxs: &[usize], path: &AssignPath, solver: &Z3Solver) -> bool {
        idxs.iter().any(|&i| {
            let p = &self.read_before_write[i];
            p.guard == path.guard
                && crate::assign::paths_equal(p, path, solver) == Validity::Valid
        })
    }

    pub(crate) fn contains_rbw_exact(&self, path: &AssignPath, solver: &Z3Solver) -> bool {
        if path.bound_vars.is_empty()
            && let Some(csteps) = path_to_concrete_steps(&path.steps)
        {
            if let Some(set) = self.rbw_concrete.get(&path.root)
                && set.contains(&(csteps, path.guard.clone()))
            {
                return true;
            }
            return self
                .rbw_symbolic_by_root
                .get(&path.root)
                .is_some_and(|idxs| self.matches_any_rbw_idx(idxs, path, solver));
        }
        self.rbw_by_root
            .get(&path.root)
            .is_some_and(|idxs| self.matches_any_rbw_idx(idxs, path, solver))
    }

    pub(crate) fn push_rbw_dedup(&mut self, path: AssignPath, solver: &Z3Solver) {
        if path.bound_vars.is_empty()
            && let Some(csteps) = path_to_concrete_steps(&path.steps)
        {
            let key = (csteps, path.guard.clone());
            if self
                .rbw_concrete
                .get(&path.root)
                .is_some_and(|set| set.contains(&key))
            {
                return;
            }
            if let Some(sym_idxs) = self.rbw_symbolic_by_root.get(&path.root)
                && self.matches_any_rbw_idx(sym_idxs, &path, solver)
            {
                return;
            }
            self.rbw_concrete
                .entry(path.root.clone())
                .or_default()
                .insert(key);
            let idx = self.read_before_write.len();
            self.rbw_by_root
                .entry(path.root.clone())
                .or_default()
                .push(idx);
            self.read_before_write.push(path);
            return;
        }
        if let Some(idxs) = self.rbw_by_root.get(&path.root)
            && self.matches_any_rbw_idx(idxs, &path, solver)
        {
            return;
        }
        let idx = self.read_before_write.len();
        self.rbw_by_root
            .entry(path.root.clone())
            .or_default()
            .push(idx);
        self.rbw_symbolic_by_root
            .entry(path.root.clone())
            .or_default()
            .push(idx);
        self.read_before_write.push(path);
    }

    pub(crate) fn has_rbw_conflict(&self, write_path: &AssignPath, solver: &Z3Solver) -> bool {
        let Some(idxs) = self.rbw_by_root.get(&write_path.root) else {
            return false;
        };
        idxs.iter().any(|&i| {
            crate::assign::paths_disjoint(&self.read_before_write[i], write_path, solver)
                != Validity::Valid
        })
    }

    pub(crate) fn remove_signal_roots(&mut self, signal_ids: &HashSet<u32>) {
        self.written.remove_signal_roots(signal_ids);
        let has_rbw = self
            .rbw_by_root
            .keys()
            .any(|r| matches!(r, AssignRoot::Signal { id, .. } if signal_ids.contains(id)));
        if !has_rbw {
            return;
        }
        self.read_before_write
            .retain(|p| !matches!(p.root, AssignRoot::Signal { id, .. } if signal_ids.contains(&id)));
        self.rbw_by_root.clear();
        self.rbw_symbolic_by_root.clear();
        self.rbw_concrete.clear();
        for (idx, p) in self.read_before_write.iter().enumerate() {
            self.rbw_by_root.entry(p.root.clone()).or_default().push(idx);
            if p.bound_vars.is_empty()
                && let Some(csteps) = path_to_concrete_steps(&p.steps)
            {
                self.rbw_concrete
                    .entry(p.root.clone())
                    .or_default()
                    .insert((csteps, p.guard.clone()));
            } else {
                self.rbw_symbolic_by_root
                    .entry(p.root.clone())
                    .or_default()
                    .push(idx);
            }
        }
    }
}

/// Zero-clone lexical stack of `CombReadState` layers for nested branches inside a `comb` block.
#[derive(Debug, Clone)]
pub(crate) struct CombReadStack {
    layers: Vec<CombReadState>,
}

impl Default for CombReadStack {
    fn default() -> Self {
        Self::new()
    }
}

impl CombReadStack {
    pub(crate) fn new() -> Self {
        Self {
            layers: vec![CombReadState::default()],
        }
    }

    pub(crate) fn top(&self) -> &CombReadState {
        self.layers
            .last()
            .expect("CombReadStack always has at least one layer")
    }

    pub(crate) fn top_mut(&mut self) -> &mut CombReadState {
        self.layers
            .last_mut()
            .expect("CombReadStack always has at least one layer")
    }

    pub(crate) fn push_layer(&mut self) {
        self.layers.push(CombReadState::default());
    }

    pub(crate) fn pop_layer(&mut self) -> CombReadState {
        debug_assert!(self.layers.len() > 1, "cannot pop bottom CombReadStack layer");
        self.layers.pop().expect("CombReadStack layer")
    }

    pub(crate) fn is_written(&self, path: &AssignPath, ctx: &Z3Context, solver: &Z3Solver) -> bool {
        if self
            .layers
            .iter()
            .any(|l| l.written.covers_path(path, ctx, solver))
        {
            return true;
        }
        if self.layers.len() > 1 {
            let root_layers = self
                .layers
                .iter()
                .filter(|l| !l.written.paths_for_root(&path.root).is_empty())
                .count();
            if root_layers >= 2 {
                let mut combined = AssignTracker::new();
                for l in &self.layers {
                    for p in l.written.paths_for_root(&path.root) {
                        combined.insert_unchecked(p.clone(), solver);
                    }
                }
                return combined.covers_path(path, ctx, solver);
            }
        }
        false
    }

    pub(crate) fn contains_rbw_in_outer(&self, path: &AssignPath, solver: &Z3Solver) -> bool {
        let outer_len = self.layers.len().saturating_sub(1);
        self.layers[..outer_len]
            .iter()
            .any(|l| l.contains_rbw_exact(path, solver))
    }

    pub(crate) fn record_read(&mut self, path: AssignPath, ctx: &Z3Context, solver: &Z3Solver) {
        if self.is_written(&path, ctx, solver) || self.contains_rbw_in_outer(&path, solver) {
            return;
        }
        self.top_mut().push_rbw_dedup(path, solver);
    }

    pub(crate) fn has_rbw_conflict(&self, write_path: &AssignPath, solver: &Z3Solver) -> bool {
        self.layers
            .iter()
            .any(|l| l.has_rbw_conflict(write_path, solver))
    }

    pub(crate) fn record_write(&mut self, path: AssignPath, solver: &Z3Solver) {
        self.top_mut().written.insert_unchecked(path, solver);
    }

    pub(crate) fn remove_signal_roots(&mut self, signal_ids: &HashSet<u32>) {
        self.top_mut().remove_signal_roots(signal_ids);
    }

    pub(crate) fn merge_branches(
        &mut self,
        branches: Vec<CombReadState>,
        exhaustive: bool,
        ctx: &Z3Context,
        solver: &Z3Solver,
    ) {
        if exhaustive && let Some(first) = branches.first() {
            let mut to_insert = Vec::new();
            for p in first.written.assigned_paths() {
                if self.is_written(p, ctx, solver) {
                    continue;
                }
                let outer_has_root = self
                    .layers
                    .iter()
                    .any(|l| !l.written.paths_for_root(&p.root).is_empty());
                let all_cover = branches.iter().skip(1).all(|other| {
                    if other.written.covers_path(p, ctx, solver) {
                        return true;
                    }
                    if !outer_has_root {
                        return false;
                    }
                    let mut combined = AssignTracker::new();
                    for l in &self.layers {
                        for op in l.written.paths_for_root(&p.root) {
                            combined.insert_unchecked(op.clone(), solver);
                        }
                    }
                    for op in other.written.paths_for_root(&p.root) {
                        combined.insert_unchecked(op.clone(), solver);
                    }
                    combined.covers_path(p, ctx, solver)
                });
                if all_cover {
                    to_insert.push(p.clone());
                }
            }
            let top = self.top_mut();
            for p in to_insert {
                top.written.insert_unchecked(p, solver);
            }
        }
        for br in branches {
            for r in br.read_before_write {
                if !self.contains_rbw_in_outer(&r, solver) {
                    self.top_mut().push_rbw_dedup(r, solver);
                }
            }
        }
    }

    pub(crate) fn merge_symbolic_branches(
        &mut self,
        branches: Vec<CombReadState>,
        solver: &Z3Solver,
    ) {
        for br in branches {
            for r in br.read_before_write {
                if !self.contains_rbw_in_outer(&r, solver) {
                    self.top_mut().push_rbw_dedup(r, solver);
                }
            }
            for w in br.written.assigned_paths() {
                self.top_mut().written.insert_unchecked(w.clone(), solver);
            }
        }
    }
}

/// Directed combinational dependency recorded within a module (`dst` depends on `srcs`).
#[derive(Debug, Clone)]
pub(crate) struct ModuleCombEdge {
    pub(crate) dst: AssignPath,
    pub(crate) srcs: Vec<AssignPath>,
    pub(crate) span: Span,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LogicMode {
    Comb,
    Seq,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SinkKind {
    Output,
    InterfaceField,
    SubmoduleInput,
    SubmoduleInterfaceField,
    Logic,
    Register,
}

#[derive(Debug, Clone)]
pub(crate) struct ModuleSink {
    pub ty: LogicTy,
    pub root: AssignRoot,
    pub span: Span,
    pub kind: SinkKind,
}

impl Checker<'_> {
    // =========================================================================
    // Top-level declaration validation
    // =========================================================================

    pub(crate) fn check_enum(&mut self, decl_id: DeclId) {
        // Parser already checks duplicate variant names; enum width is >= 1 (Q12).
        let decl = self.get_enum_decl(decl_id);
        if decl.variants.is_empty() {
            self.emit_error(
                "empty_enum",
                decl.span,
                format!("Enum `{}` must declare at least one variant.", decl.name.name),
            );
            return;
        }
        self.record_decl_hover(decl.name.span, decl_id);
        let enum_ty = MetaVal::LogicType(LogicTy::Enum(decl_id));
        self.record_dot_target(decl.name.span, &enum_ty);
        let mut seen_values: HashMap<u128, (&str, Span)> = HashMap::new();
        for v in &decl.variants {
            if v.value > u64::MAX as u128 {
                self.emit_error(
                    "enum_value_out_of_range",
                    v.span,
                    format!(
                        "Enum variant `{}.{}` discriminant `{}` exceeds the maximum supported 64-bit value ({}).",
                        decl.name.name,
                        v.name.name,
                        v.value,
                        u64::MAX
                    ),
                );
            }
            if let Some(&(first_name, first_span)) = seen_values.get(&v.value) {
                self.diagnostics.push(
                    Diagnostic::error(
                        "duplicate_enum_value",
                        v.span,
                        format!(
                            "Duplicate discriminant value `{}` for enum variant `{}.{}` (already used by `{}`).",
                            v.value, decl.name.name, v.name.name, first_name
                        ),
                    )
                    .with_related(first_span, format!("first used by `{first_name}` here")),
                );
            } else {
                seen_values.insert(v.value, (v.name.name.as_str(), v.span));
            }
            self.record_hover(
                v.name.span,
                format!("{}.{}: {}", decl.name.name, v.name.name, decl.name.name),
                format!("enum variant = {}", v.value),
            );
        }
    }

    pub(crate) fn check_struct(&mut self, decl_id: DeclId, file_scope: &Scope) {
        let decl = self.get_struct_decl(decl_id);
        self.with_solver_scope(|this| {
            let (param_scope, param_args, _) =
                this.bind_symbolic_params(file_scope, &decl.params, false);

            // Validate field types under recursion guard.
            this.visiting_decls.push((decl_id, param_args.clone()));
            let mut field_entries: Vec<(String, LogicTy, Span)> = Vec::new();
            let mut field_summaries: Vec<String> = Vec::new();
            let emit_ide = !this.ide.is_suppressed();
            for field in &decl.fields {
                let fty = this.resolve_logic_type_opt(field.ty.as_ref(), &param_scope);
                this.check_type_for_recursion(&fty, field.span);
                if emit_ide {
                    let fty_str = this.format_ty(&fty);
                    let width_suffix = this
                        .compute_bit_width_silent(&fty)
                        .map(|w| format!(", width: {w}"))
                        .unwrap_or_default();
                    this.record_hover(
                        field.name.span,
                        format!("{}: {fty_str}", field.name.name),
                        format!("field of struct {}{width_suffix}", decl.name.name),
                    );
                    field_summaries.push(format!("{}: {fty_str}", field.name.name));
                }
                field_entries.push((field.name.name.clone(), fty, field.name.span));
            }
            this.visiting_decls.pop();

            let mut getter_summaries: Vec<String> = Vec::new();
            let mut getter_ret_tys: Vec<(String, LogicTy, Span)> = Vec::new();
            for getter in &decl.getters {
                let gty = this.resolve_logic_type_opt(getter.ty.as_ref(), &param_scope);
                if emit_ide {
                    let gty_str = this.format_ty(&gty);
                    let width_suffix = this
                        .compute_bit_width_silent(&gty)
                        .map(|w| format!(", width: {w}"))
                        .unwrap_or_default();
                    this.record_hover(
                        getter.name.span,
                        format!("get {}: {gty_str}", getter.name.name),
                        format!("getter on struct {}{width_suffix}", decl.name.name),
                    );
                    getter_summaries.push(format!("{}: {gty_str}", getter.name.name));
                }
                getter_ret_tys.push((getter.name.name.clone(), gty, getter.name.span));
            }

            if emit_ide {
                let (struct_title, _) = this.format_decl_hover(decl_id);
                let struct_detail = match (field_summaries.is_empty(), getter_summaries.is_empty()) {
                    (true, true) => "fields: (none)".to_string(),
                    (false, true) => format!("fields: {}", field_summaries.join(", ")),
                    (true, false) => format!("getters: {}", getter_summaries.join(", ")),
                    (false, false) => format!(
                        "fields: {}; getters: {}",
                        field_summaries.join(", "),
                        getter_summaries.join(", ")
                    ),
                };
                this.record_hover(decl.name.span, struct_title, struct_detail);
            }
            if decl.params.params.is_empty() {
                this.record_dot_target(
                    decl.name.span,
                    &MetaVal::LogicType(LogicTy::Struct {
                        decl: decl_id,
                        args: Vec::new(),
                    }),
                );
            }

            if decl.getters.is_empty() {
                return;
            }

            // Detect direct & mutual getter recursion cycles before evaluating bodies.
            this.check_getter_cycles(decl_id);

            // Build getter evaluation scope: `this` + all fields + declared getter signatures.
            let self_ty = LogicTy::Struct {
                decl: decl_id,
                args: param_args,
            };
            let mut getter_scope = param_scope.child();
            getter_scope.insert(
                "this",
                MetaVal::LogicVal(LogicValInfo::rvalue(self_ty, TimingVal::Constant)),
                Some(decl.name.span),
            );
            for (fname, fty, fspan) in &field_entries {
                getter_scope.insert(
                    fname.clone(),
                    MetaVal::LogicVal(LogicValInfo::rvalue(fty.clone(), TimingVal::Constant)),
                    Some(*fspan),
                );
            }

            for (gname, gty, gspan) in &getter_ret_tys {
                getter_scope.insert(
                    gname.clone(),
                    MetaVal::LogicVal(LogicValInfo::rvalue(gty.clone(), TimingVal::Constant)),
                    Some(*gspan),
                );
            }

            for (getter, (_, ret_ty, _)) in decl.getters.iter().zip(getter_ret_tys.iter()) {
                this.active_getters
                    .insert((decl_id, getter.name.name.clone()));
                let body_val = this.eval_expr(&getter.body, &getter_scope, Some(ret_ty));
                this.active_getters
                    .remove(&(decl_id, getter.name.name.clone()));

                match body_val {
                    MetaVal::LogicVal(lv) => {
                        this.check_logic_assignable(&lv.ty, ret_ty, getter.body.span());
                    }
                    MetaVal::Invalid => {}
                    other => {
                        this.emit_error(
                            "type_mismatch",
                            getter.body.span(),
                            format!(
                                "Struct getter `{}` must return a logic value, got `{}`.",
                                getter.name.name,
                                other.kind_name()
                            ),
                        );
                    }
                }
            }
        });
    }

    fn check_getter_cycles(&mut self, decl_id: DeclId) {
        let decl = self.get_struct_decl(decl_id);
        let getter_names: HashSet<&str> = decl
            .getters
            .iter()
            .map(|g| g.name.name.as_str())
            .collect();
        let mut deps: HashMap<&str, Vec<(&str, Span)>> = HashMap::new();
        for g in &decl.getters {
            let mut refs = Vec::new();
            collect_getter_refs(&g.body, &getter_names, &mut refs);
            deps.insert(g.name.name.as_str(), refs);
        }

        let mut visited: HashSet<&str> = HashSet::new();
        let mut on_stack: HashSet<&str> = HashSet::new();
        let mut reported: HashSet<&str> = HashSet::new();

        for g in &decl.getters {
            let start = g.name.name.as_str();
            if !visited.contains(start) {
                self.dfs_getter_cycle(
                    decl.name.name.as_str(),
                    start,
                    &deps,
                    &mut visited,
                    &mut on_stack,
                    &mut reported,
                );
            }
        }
    }

    fn dfs_getter_cycle<'s>(
        &mut self,
        struct_name: &str,
        node: &'s str,
        deps: &HashMap<&'s str, Vec<(&'s str, Span)>>,
        visited: &mut HashSet<&'s str>,
        on_stack: &mut HashSet<&'s str>,
        reported: &mut HashSet<&'s str>,
    ) {
        visited.insert(node);
        on_stack.insert(node);
        if let Some(edges) = deps.get(node) {
            for &(target, span) in edges {
                if on_stack.contains(target) {
                    if reported.insert(target) {
                        self.emit_error(
                            "recursive_getter",
                            span,
                            format!(
                                "Recursive getter cycle detected involving `{struct_name}.{target}`."
                            ),
                        );
                    }
                } else if !visited.contains(target) {
                    self.dfs_getter_cycle(struct_name, target, deps, visited, on_stack, reported);
                }
            }
        }
        on_stack.remove(node);
    }

    pub(crate) fn check_union(&mut self, decl_id: DeclId, file_scope: &Scope) {
        let decl = self.get_union_decl(decl_id);
        if decl.variants.is_empty() {
            self.emit_error(
                "empty_union",
                decl.span,
                format!("Union `{}` must declare at least one variant.", decl.name.name),
            );
            return;
        }
        // At most one `@reset` variant, and it must hold nothing (§6.3).
        let mut first_reset: Option<Span> = None;
        for variant in &decl.variants {
            let Some(attr) = variant.reset_attr else {
                continue;
            };
            if let Some(prev) = first_reset {
                self.diagnostics.push(
                    Diagnostic::error(
                        "duplicate_reset_variant",
                        attr,
                        format!("Union `{}` already has a `@reset` variant.", decl.name.name),
                    )
                    .with_related(prev, "first `@reset` variant here"),
                );
            } else {
                first_reset = Some(attr);
            }
            if variant.payload.is_some() {
                self.emit_error(
                    "reset_variant_with_payload",
                    attr,
                    format!(
                        "`@reset` variant `{}` must have no payload, so that its default reset means \"holds nothing\".",
                        variant.name.name
                    ),
                );
            }
        }
        self.with_solver_scope(|this| {
            let (param_scope, param_args, _) = this.bind_symbolic_params(file_scope, &decl.params, false);
            this.visiting_decls.push((decl_id, param_args));
            let mut variant_summaries = Vec::new();
            for variant in &decl.variants {
                if let Some(ref payload) = variant.payload {
                    let pty = this.resolve_logic_type(payload, &param_scope);
                    this.check_type_for_recursion(&pty, variant.span);
                    let pty_str = this.format_ty(&pty);
                    this.record_hover(
                        variant.name.span,
                        format!("{}.{}({pty_str})", decl.name.name, variant.name.name),
                        format!("variant of union {}", decl.name.name),
                    );
                    variant_summaries.push(format!("{}({pty_str})", variant.name.name));
                } else {
                    this.record_hover(
                        variant.name.span,
                        format!("{}.{}", decl.name.name, variant.name.name),
                        format!("unit variant of union {}", decl.name.name),
                    );
                    variant_summaries.push(variant.name.name.clone());
                }
            }
            this.visiting_decls.pop();
            let (title, _) = this.format_decl_hover(decl_id);
            this.record_hover(
                decl.name.span,
                title,
                format!("variants: {}", variant_summaries.join(", ")),
            );
            if decl.params.params.is_empty() {
                this.record_dot_target(
                    decl.name.span,
                    &MetaVal::LogicType(LogicTy::Union {
                        decl: decl_id,
                        args: Vec::new(),
                    }),
                );
            }
        });
    }

    pub(crate) fn check_interface(&mut self, decl_id: DeclId, file_scope: &Scope) {
        let decl = self.get_interface_decl(decl_id);
        self.with_solver_scope(|this| {
            let (mut param_scope, param_args, _) =
                this.bind_symbolic_params(file_scope, &decl.params, false);
            this.visiting_decls.push((decl_id, param_args));
            let mut field_summaries = Vec::new();
            for item in &decl.items {
                match item {
                    InterfaceItem::Let { name, expr, .. } => {
                        if let Some(prev) = param_scope.get_local(&name.name) {
                            let mut diag = Diagnostic::error(
                                "duplicate_declaration",
                                name.span,
                                format!("`{}` has already been declared in this scope.", name.name),
                            );
                            if let Some(ps) = prev.def_span {
                                diag = diag.with_related(ps, "first declared here");
                            }
                            this.diagnostics.push(diag);
                        }
                        let val = this.eval_expr(expr, &param_scope, None);
                        let val = if matches!(
                            val,
                            MetaVal::LogicVal(_)
                                | MetaVal::InterfaceInst(_)
                                | MetaVal::ModuleInst(_)
                        ) {
                            this.emit_error(
                                "invalid_io_let",
                                expr.span(),
                                "Interface `let` bindings must be compile-time values, not hardware signals.",
                            );
                            MetaVal::Invalid
                        } else {
                            val
                        };
                        if let MetaVal::Timing(ref tv) = val {
                            this.record_trigger_name(tv, &name.name);
                        }
                        this.record_meta_val_hover(name.span, &name.name, &val);
                        this.record_type_inlay_hint(name.span, &val);
                        this.record_dot_target(name.span, &val);
                        param_scope.insert(name.name.clone(), val, Some(name.span));
                    }
                    InterfaceItem::Field(field) => {
                        let timing = this.resolve_timing_expr(&field.timing, &param_scope);
                        let fty = this.resolve_logic_type_opt(field.ty.as_ref(), &param_scope);
                        let dir = if field.is_output { "output" } else { "input" };
                        let fty_str = this.format_ty(&fty);
                        let detail = this.format_logic_val_detail(&fty, &timing);
                        this.record_hover(
                            field.name.span,
                            format!("{dir} {}: {fty_str}", field.name.name),
                            detail,
                        );
                        field_summaries.push(format!("{dir} {}: {fty_str}", field.name.name));
                    }
                }
            }
            this.visiting_decls.pop();
            let (title, _) = this.format_decl_hover(decl_id);
            let detail = if field_summaries.is_empty() {
                "fields: (none)".to_string()
            } else {
                format!("fields: {}", field_summaries.join(", "))
            };
            this.record_hover(decl.name.span, title, detail);
        });
    }

    pub(crate) fn check_module(&mut self, decl_id: DeclId, file_scope: &Scope) {
        let decl = self.get_module_decl(decl_id);
        self.with_solver_scope(|this| {
            let ((port_inputs, port_outputs), finished_mod) =
                this.with_module_ctx(decl_id, |this| {
                    let (mut mod_scope, param_args, clock_ports) =
                        this.bind_symbolic_params(file_scope, &decl.params, decl.is_top);
                    this.visiting_decls.push((decl_id, param_args));
                    let entry = this.decls.get(decl_id).clone();
                    // Generated clock/reset port names (`clk`, `t_clk`, `clk_rst`) must not
                    // collide with each other or with user ports. This is checked for every
                    // clock parameter, used or not, so the rule doesn't depend on the body.
                    let mut clock_port_names: HashMap<String, String> = HashMap::new();
                    for cp in &clock_ports {
                        if cp.param != cp.canonical_param {
                            continue;
                        }
                        let param_span = decl
                            .params
                            .params
                            .iter()
                            .find(|p| p.name.name == cp.canonical_param)
                            .map_or(decl.params.span, |p| p.name.span);
                        let origin = if cp.param == cp.port {
                            format!("clock parameter `{}`", cp.param)
                        } else {
                            format!("the generated clock port for `{}.clock`", cp.canonical_param)
                        };
                        let mut clock_collided = false;
                        if let Some(prev) = clock_port_names.get(&cp.port) {
                            clock_collided = true;
                            this.emit_error(
                                "clock_port_collision",
                                param_span,
                                format!(
                                    "Generated port `{}` from {origin} collides with {prev} on module `{}`; rename one of the parameters.",
                                    cp.port, decl.name.name
                                ),
                            );
                        } else {
                            clock_port_names.insert(cp.port.clone(), origin);
                        }
                        // The clock's reset port: always possible below `@top`; at `@top`,
                        // only for clocks that declare a reset.
                        let reset_port = if decl.is_top {
                            decl.params
                                .params
                                .iter()
                                .find(|p| p.name.name == cp.canonical_param)
                                .and_then(|p| crate::regs::parse_clock_reset_args(&p.ty_args).0)
                                .map(|spec| {
                                    if spec.active_low {
                                        format!("{}_rst_n", cp.port)
                                    } else {
                                        format!("{}_rst", cp.port)
                                    }
                                })
                        } else {
                            Some(format!("{}_rst", cp.port))
                        };
                        if let Some(rp) = reset_port {
                            let rst_origin = format!("the generated reset port for `{}`", cp.canonical_param);
                            if let Some(prev) = clock_port_names.get(&rp) {
                                if !clock_collided {
                                    this.emit_error(
                                        "clock_port_collision",
                                        param_span,
                                        format!(
                                            "Generated port `{rp}` from {rst_origin} collides with {prev} on module `{}`; rename one of the parameters.",
                                            decl.name.name
                                        ),
                                    );
                                }
                            } else {
                                clock_port_names.insert(rp, rst_origin);
                            }
                        }
                    }
                    this.hir
                        .module_clocks
                        .insert((entry.file_id, entry.item_index), clock_ports);
                    mod_scope.insert("connect", MetaVal::BuiltinFn(BuiltinKind::Connect), None);

                    // Track outputs, interface fields, submodule inputs, and internal logic sinks for
                    // undriven-sink warnings (Q13), plus port roots for comb cycle/feedthrough analysis.
                    let mut port_inputs: Vec<(String, AssignRoot)> = Vec::new();
                    let mut port_outputs: Vec<(String, AssignRoot)> = Vec::new();
                    let mut seen_io: HashMap<String, Span> = HashMap::new();
                    let mut seen_flat_ports: HashMap<String, (Span, String)> = HashMap::new();
                    let mut io_summaries: Vec<String> = Vec::new();

            for io in &decl.io {
                if let ModuleIo::Let { name, expr, .. } = io {
                    if let Some(prev) = mod_scope.get_local(&name.name) {
                        let mut diag = Diagnostic::error(
                            "duplicate_declaration",
                            name.span,
                            format!("`{}` has already been declared in this scope.", name.name),
                        );
                        if let Some(ps) = prev.def_span {
                            diag = diag.with_related(ps, "first declared here");
                        }
                        this.diagnostics.push(diag);
                    }
                    let val = this.eval_expr(expr, &mod_scope, None);
                    let val = if matches!(
                        val,
                        MetaVal::LogicVal(_)
                            | MetaVal::InterfaceInst(_)
                            | MetaVal::ModuleInst(_)
                    ) {
                        this.emit_error(
                            "invalid_io_let",
                            expr.span(),
                            "IO-block `let` bindings must be compile-time values, not hardware signals.",
                        );
                        MetaVal::Invalid
                    } else {
                        val
                    };
                    if let MetaVal::Timing(ref tv) = val {
                        this.record_trigger_name(tv, &name.name);
                    }
                    this.record_meta_val_hover(name.span, &name.name, &val);
                    this.record_type_inlay_hint(name.span, &val);
                    this.record_dot_target(name.span, &val);
                    seen_io.insert(name.name.clone(), name.span);
                    mod_scope.insert(name.name.clone(), val, Some(name.span));
                    continue;
                }

                let io_ident = io.name();
                if let Some(&prev_span) = seen_io.get(&io_ident.name) {
                    this.diagnostics.push(
                        Diagnostic::error(
                            "duplicate_declaration",
                            io_ident.span,
                            format!(
                                "Port or interface `{}` has already been declared on module `{}`.",
                                io_ident.name, decl.name.name
                            ),
                        )
                        .with_related(prev_span, "first declared here"),
                    );
                    continue;
                }
                let is_clock_port_collision =
                    matches!(io, ModuleIo::Port { .. } | ModuleIo::ClockOutput { .. })
                        && clock_port_names.contains_key(&io_ident.name);
                if !is_clock_port_collision
                    && let Some(prev) = mod_scope.get_local(&io_ident.name)
                    && let Some(prev_span) = prev.def_span
                {
                    this.diagnostics.push(
                        Diagnostic::error(
                            "duplicate_declaration",
                            io_ident.span,
                            format!(
                                "Port or interface `{}` collides with parameter `{}` on module `{}`.",
                                io_ident.name, io_ident.name, decl.name.name
                            ),
                        )
                        .with_related(prev_span, "first declared here"),
                    );
                    continue;
                }
                seen_io.insert(io_ident.name.clone(), io_ident.span);

                match io {
                    ModuleIo::Let { .. } => unreachable!(),
                    ModuleIo::ClockOutput {
                        name,
                        ty_args,
                        expr,
                        ..
                    } => {
                        let is_external = matches!(decl.implementation(), Some(("external", _)));
                        if let Some(origin) = clock_port_names.get(&name.name) {
                            this.emit_error(
                                "clock_port_collision",
                                name.span,
                                format!(
                                    "Clock output `{}` collides with {origin} on module `{}`; rename the port or the parameter.",
                                    name.name, decl.name.name
                                ),
                            );
                        }
                        if let Some((prev_span, prev_origin)) = seen_flat_ports.get(&name.name) {
                            this.diagnostics.push(
                                Diagnostic::error(
                                    "duplicate_port_name",
                                    name.span,
                                    format!(
                                        "Clock output `{}` collides with flattened {prev_origin} on module `{}`.",
                                        name.name, decl.name.name
                                    ),
                                )
                                .with_related(*prev_span, format!("first declared as {prev_origin} here")),
                            );
                        } else {
                            seen_flat_ports.insert(
                                name.name.clone(),
                                (name.span, format!("clock output `{}`", name.name)),
                            );
                        }
                        let clk = this.resolve_clock_output(
                            name,
                            ty_args,
                            expr.as_ref(),
                            is_external,
                            &mod_scope,
                            &name.name,
                        );
                        let meta_val = MetaVal::Clock(clk);
                        this.record_meta_val_hover(name.span, &name.name, &meta_val);
                        this.record_dot_target(name.span, &meta_val);
                        if !this.ide.is_suppressed() {
                            io_summaries.push(format!("output {}: Clock", name.name));
                        }
                        mod_scope.insert(name.name.clone(), meta_val, Some(name.span));
                    }
                    ModuleIo::Port {
                        is_output,
                        name,
                        timing,
                        ty,
                        reg,
                        span: port_span,
                    } => {
                        if let Some(origin) = clock_port_names.get(&name.name) {
                            this.emit_error(
                                "clock_port_collision",
                                name.span,
                                format!(
                                    "Port `{}` collides with {origin} on module `{}`; rename the port or the parameter.",
                                    name.name, decl.name.name
                                ),
                            );
                        }
                        if let Some((prev_span, prev_origin)) = seen_flat_ports.get(&name.name) {
                            this.diagnostics.push(
                                Diagnostic::error(
                                    "duplicate_port_name",
                                    name.span,
                                    format!(
                                        "Port `{}` collides with flattened {prev_origin} on module `{}`.",
                                        name.name, decl.name.name
                                    ),
                                )
                                .with_related(*prev_span, format!("first declared as {prev_origin} here")),
                            );
                        } else {
                            seen_flat_ports.insert(
                                name.name.clone(),
                                (name.span, format!("port `{}`", name.name)),
                            );
                        }
                        let t = this.resolve_timing_expr(timing, &mod_scope);
                        let lty = this.resolve_logic_type_opt(ty.as_ref(), &mod_scope);
                        let dir = if *is_output {
                            if reg.is_some() { "output reg" } else { "output" }
                        } else {
                            "input"
                        };
                        if !this.ide.is_suppressed() {
                            let ty_str = this.format_ty(&lty);
                            let mut detail = this.format_logic_val_detail(&lty, &t);
                            if let Some(reset) = reg
                                && let Some(note) = this.implied_reset_note(&lty, reset)
                            {
                                detail.push_str("; ");
                                detail.push_str(&note);
                            }
                            this.record_hover(
                                name.span,
                                format!("{dir} {}: {ty_str}", name.name),
                                detail,
                            );
                            io_summaries.push(format!("{dir} {}: {ty_str}", name.name));
                        }
                        let val = if *is_output {
                            let sid = this.fresh_signal_id();
                            this.mod_ctx.ctrl.outputs.insert(sid);
                            if let Some(reset) = reg {
                                this.register_decl(sid, name, &t, &lty, reset, *port_span, &mod_scope);
                            }
                            let path = AssignPath::signal(sid, name.name.clone());
                            port_outputs.push((format!("port:{}", name.name), path.root.clone()));
                            this.mod_ctx.push_sink(ModuleSink {
                                ty: lty.clone(),
                                root: path.root.clone(),
                                span: name.span,
                                kind: SinkKind::Output,
                            });
                            LogicValInfo::assignable(lty.clone(), t, path)
                        } else {
                            let sid = this.fresh_signal_id();
                            let path = AssignPath::signal(sid, name.name.clone());
                            port_inputs.push((format!("port:{}", name.name), path.root.clone()));
                            LogicValInfo::rvalue_with_path(lty.clone(), t, path)
                        };
                        let meta_val = MetaVal::LogicVal(val);
                        this.record_dot_target(name.span, &meta_val);
                        mod_scope.insert(
                            name.name.clone(),
                            meta_val,
                            Some(name.span),
                        );
                    }
                    ModuleIo::Interface {
                        is_consumer,
                        name,
                        ty,
                        ..
                    } => {
                        let intf_ref = match this.eval_expr(ty, &mod_scope, None) {
                            MetaVal::InterfaceRef(r) => r,
                            MetaVal::Invalid => {
                                mod_scope.insert(
                                    name.name.clone(),
                                    MetaVal::Invalid,
                                    Some(name.span),
                                );
                                continue;
                            }
                            other => {
                                this.emit_error(
                                    "type_mismatch",
                                    ty.span(),
                                    format!(
                                        "Expected an `interface` type, got `{}`.",
                                        other.kind_name()
                                    ),
                                );
                                mod_scope.insert(
                                    name.name.clone(),
                                    MetaVal::Invalid,
                                    Some(name.span),
                                );
                                continue;
                            }
                        };

                        let inst_id = this.fresh_inst_id();
                        let inst = InterfaceInstInfo {
                            kind: intf_ref.kind,
                            args: intf_ref.args,
                            inst_id,
                            inst_name: name.name.clone(),
                            is_consumer: *is_consumer,
                            from_submodule: false,
                            fields: intf_ref.fields,
                            field_order: intf_ref.field_order,
                            def_span: name.span,
                        };
                        let dir = if *is_consumer { "consumes" } else { "provides" };
                        if !this.ide.is_suppressed() {
                            let intf_ty_str = this.format_interface_kind(&inst.kind, &inst.args);
                            let intf_detail =
                                this.format_interface_fields_summary(&inst.fields, &inst.field_order);
                            this.record_hover(
                                name.span,
                                format!("{dir} {}: {intf_ty_str}", name.name),
                                intf_detail,
                            );
                            io_summaries.push(format!("{dir} {}: {intf_ty_str}", name.name));
                        }
                        for fname in &inst.field_order {
                            let finfo = &inst.fields[fname];
                            let flat_name = format!("{}_{}", name.name, finfo.name);
                            let origin = format!("interface field `{}.{}`", name.name, finfo.name);
                            if let Some(clock_origin) = clock_port_names.get(&flat_name) {
                                this.emit_error(
                                    "clock_port_collision",
                                    name.span,
                                    format!(
                                        "Flattened port `{flat_name}` from {origin} collides with {clock_origin} on module `{}`; rename the interface or the parameter.",
                                        decl.name.name
                                    ),
                                );
                            }
                            if let Some((prev_span, prev_origin)) = seen_flat_ports.get(&flat_name) {
                                this.diagnostics.push(
                                    Diagnostic::error(
                                        "duplicate_port_name",
                                        name.span,
                                        format!(
                                            "Flattened port `{flat_name}` from {origin} collides with {prev_origin} on module `{}`.",
                                            decl.name.name
                                        ),
                                    )
                                    .with_related(*prev_span, format!("first declared as {prev_origin} here")),
                                );
                            } else {
                                seen_flat_ports.insert(flat_name, (name.span, origin));
                            }
                            let field_root = AssignRoot::InterfaceField {
                                inst_id,
                                inst_name: name.name.clone(),
                                field: finfo.name.clone(),
                            };
                            let field_key = format!("intf:{}.{}", name.name, finfo.name);
                            if inst.field_is_assignable(finfo) {
                                port_outputs.push((field_key, field_root.clone()));
                                this.mod_ctx.push_sink(ModuleSink {
                                    ty: finfo.ty.clone(),
                                    root: field_root,
                                    span: name.span,
                                    kind: SinkKind::InterfaceField,
                                });
                            } else {
                                port_inputs.push((field_key, field_root));
                            }
                        }
                        let meta_intf = MetaVal::InterfaceInst(inst);
                        this.record_dot_target(name.span, &meta_intf);
                        mod_scope.insert(
                            name.name.clone(),
                            meta_intf,
                            Some(name.span),
                        );
                    }
                }
            }

            if !this.ide.is_suppressed() {
                let (mod_title, _) = this.format_decl_hover(decl_id);
                let mod_detail = if io_summaries.is_empty() {
                    "ports: (none)".to_string()
                } else {
                    format!("ports: {}", io_summaries.join(", "))
                };
                this.record_hover(decl.name.span, mod_title, mod_detail);
            }

            this.mod_ctx.assigns = Some(AssignTracker::new());

            if let Some((kind, args)) = decl.implementation() {
                this.check_implementation(decl, kind, args, &mod_scope);
            } else {
                for stmt in &decl.body.stmts {
                    this.check_module_stmt(stmt, &mut mod_scope);
                }
            }
            this.reset_graph.ports.insert(decl_id, (port_inputs.clone(), port_outputs.clone()));
            this.check_register_resets();

            this.visiting_decls.pop();
            (port_inputs, port_outputs)
        });
            let final_assigns = finished_mod.assigns.unwrap_or_default();
            let final_sinks = finished_mod.sinks;
            let final_comb_edges = finished_mod.comb_edges;
            let final_root_loop_vars = finished_mod.root_loop_vars;

            this.check_module_comb_cycles(
                decl_id,
                decl.is_top,
                &final_comb_edges,
                &final_root_loop_vars,
                &port_inputs,
                &port_outputs,
            );

            // All required sinks must be completely driven, even in parameterized modules.
            this.check_sinks_driven(final_sinks, &final_assigns);
        });
    }

    fn check_sinks_driven(&mut self, sinks: Vec<ModuleSink>, tracker: &AssignTracker) {
        for sink in sinks {
            let code = match sink.kind {
                SinkKind::Output => "undriven_output",
                SinkKind::InterfaceField => "undriven_interface_field",
                SinkKind::SubmoduleInput | SinkKind::SubmoduleInterfaceField => {
                    "undriven_submodule_input"
                }
                SinkKind::Register => "undriven_register",
                SinkKind::Logic => "undriven_logic",
            };
            self.require_coverage(&sink.ty, sink.root, tracker, sink.span, code);
        }
    }

    // =========================================================================
    // Symbolic parameters, `where` invariants & declaration instantiation
    // =========================================================================

    fn bind_symbolic_params(
        &mut self,
        parent_scope: &Scope,
        param_block: &ParamBlock,
        is_top: bool,
    ) -> (Scope, Vec<TypeArg>, Vec<HirClockPort>) {
        let mut scope = parent_scope.child();
        let mut args = Vec::with_capacity(param_block.params.len());
        let mut param_names: HashSet<String> = HashSet::new();

        for param in &param_block.params {
            if !param_names.insert(param.name.name.clone()) {
                self.emit_error(
                    "duplicate_declaration",
                    param.name.span,
                    format!("Duplicate parameter `{}`.", param.name.name),
                );
                args.push(TypeArg::Invalid);
                continue;
            }
            if param.ty.name != "Clock" && !param.ty_args.is_empty() {
                self.emit_error(
                    "unexpected_type_arguments",
                    param.span,
                    format!("Parameter type `{}` takes no arguments.", param.ty.name),
                );
            }
            match param.ty.name.as_str() {
                // Q1: `UInt` is assumed >= 0.
                "UInt" => {
                    let sym = self.ctx.fresh_int(&param.name.name);
                    let zero = self.ctx.int_val(0);
                    self.solver.assert(&sym.ge(&zero));
                    self.active_symbolic_params.push(SymbolicVar::Int {
                        name: param.name.name.clone(),
                        expr: sym.clone(),
                    });
                    let meta = MetaVal::UInt(sym.clone());
                    self.record_hover(
                        param.name.span,
                        format!("{}: UInt", param.name.name),
                        "non-negative compile-time integer (>= 0)",
                    );
                    self.record_dot_target(param.name.span, &meta);
                    scope.insert(param.name.name.clone(), meta, Some(param.name.span));
                    args.push(TypeArg::UInt(sym));
                }
                "LogicType" => {
                    let gid = self.fresh_generic();
                    self.ids.generic_names.insert(gid, param.name.name.clone());
                    let w = crate::types::generic_width_expr(
                        &self.ctx,
                        gid,
                        Some(&param.name.name),
                    );
                    let zero = self.ctx.int_val(0);
                    self.solver.assert(&w.ge(&zero));
                    self.active_symbolic_params.push(SymbolicVar::Int {
                        name: format!("{}.width", param.name.name),
                        expr: w,
                    });
                    let ty = LogicTy::Generic(gid);
                    let meta = MetaVal::LogicType(ty.clone());
                    self.record_hover(
                        param.name.span,
                        format!("{}: LogicType", param.name.name),
                        "compile-time hardware type parameter",
                    );
                    self.record_dot_target(param.name.span, &meta);
                    scope.insert(param.name.name.clone(), meta, Some(param.name.span));
                    args.push(TypeArg::LogicType(ty));
                }
                "Timing" => {
                    // Each timing parameter has its own trigger and its own clock (§2.3).
                    let trigger = self.fresh_trigger();
                    self.ids.trigger_names.insert(trigger, param.name.name.clone());
                    let one = self.ctx.int_val(1);
                    let zero = self.ctx.int_val(0);
                    self.trigger_schedules.insert(trigger, (one, zero.clone()));
                    // `@top` timing parameters carry no reset; elsewhere it is symbolic.
                    let clock = self.fresh_clock(
                        format!("{}.clock", param.name.name),
                        Some(param.name.name.clone()),
                        is_top.then_some(false),
                    );
                    let tv = TimingVal::SingleCycle {
                        trigger,
                        offset: zero,
                        clock,
                    };
                    let timing_str = self.format_timing_hover(&tv);
                    self.record_hover(
                        param.name.span,
                        format!("{}: Timing", param.name.name),
                        format!("symbolic timing parameter ({timing_str})"),
                    );
                    let meta = MetaVal::Timing(tv.clone());
                    self.record_dot_target(param.name.span, &meta);
                    scope.insert(param.name.name.clone(), meta, Some(param.name.span));
                    args.push(TypeArg::Timing(tv));
                }
                "Clock" => {
                    // Resets are declared where a clock enters the design: on `@top` clock
                    // parameters. Elsewhere `hasReset` is symbolic (§5.1–§5.2).
                    let (spec, errors) = crate::regs::parse_clock_reset_args(&param.ty_args);
                    for (span, msg) in errors {
                        self.emit_error("invalid_clock_argument", span, msg);
                    }
                    if !is_top && !param.ty_args.is_empty() {
                        self.emit_error(
                            "reset_on_non_top_clock",
                            param.span,
                            format!(
                                "Resets are declared only on `@top` clock parameters. To require a reset here, write `where {0}.hasReset`.",
                                param.name.name
                            ),
                        );
                    }
                    let has_reset = is_top.then_some(spec.is_some());
                    let clock = self.fresh_clock(
                        param.name.name.clone(),
                        Some(param.name.name.clone()),
                        has_reset,
                    );
                    let meta = MetaVal::Clock(clock.clone());
                    self.record_hover(
                        param.name.span,
                        format!("{}: Clock", param.name.name),
                        "compile-time clock parameter",
                    );
                    self.record_dot_target(param.name.span, &meta);
                    scope.insert(param.name.name.clone(), meta, Some(param.name.span));
                    args.push(TypeArg::Clock(clock));
                }
                "Bool" => {
                    let b = self.ctx.fresh_bool(&param.name.name);
                    self.active_symbolic_params.push(SymbolicVar::Bool {
                        name: param.name.name.clone(),
                        expr: b.clone(),
                    });
                    let meta = MetaVal::Bool(b.clone());
                    self.record_hover(
                        param.name.span,
                        format!("{}: Bool", param.name.name),
                        "compile-time boolean parameter",
                    );
                    self.record_dot_target(param.name.span, &meta);
                    scope.insert(param.name.name.clone(), meta, Some(param.name.span));
                    args.push(TypeArg::Bool(b));
                }
                unknown => {
                    self.emit_error(
                        "unknown_parameter_type",
                        param.ty.span,
                        format!("Unknown parameter type `{unknown}`."),
                    );
                    scope.insert(
                        param.name.name.clone(),
                        MetaVal::Invalid,
                        Some(param.name.span),
                    );
                    args.push(TypeArg::Invalid);
                }
            }
        }

        // Initialize positive period scales and congruence for all clock parameters, then evaluate
        // `where` invariants to a fixed point (so chained `where b == a.divide(3), a == fast.divide(2)`
        // resolves regardless of clause order).
        let init_scales: Vec<(u32, neo_z3::IntExpr, String)> = args
            .iter()
            .filter_map(|arg| match arg {
                TypeArg::Clock(ClockDomain::Clock { id, expr, name, .. }) => {
                    Some((*id, expr.clone(), name.clone()))
                }
                TypeArg::Timing(t) => match t.clock_domain() {
                    Some(ClockDomain::Clock { id, expr, name, .. }) => {
                        Some((*id, expr.clone(), name.clone()))
                    }
                    _ => None,
                },
                _ => None,
            })
            .collect();
        for (id, expr, name) in init_scales {
            self.ensure_clock_scale(id, &expr, &name);
        }
        self.assert_clock_congruences(&args);

        let max_passes = param_block.params.len().max(1);
        for pass in 0..=max_passes {
            if pass == 0 {
                for cond_expr in &param_block.invariants {
                    match self.eval_expr(cond_expr, &scope, None) {
                        MetaVal::Bool(b) => {
                            self.solver.assert(&b);
                        }
                        MetaVal::Invalid => {}
                        other => {
                            self.emit_error(
                                "type_mismatch",
                                cond_expr.span(),
                                format!(
                                    "`where` invariant must evaluate to `Bool`, got `{}`.",
                                    other.kind_name()
                                ),
                            );
                        }
                    }
                }
            } else {
                self.with_suppressed_ide_info(|this| {
                    for cond_expr in &param_block.invariants {
                        if let MetaVal::Bool(b) = this.eval_expr(cond_expr, &scope, None) {
                            this.solver.assert(&b);
                        }
                    }
                });
            }

            self.assert_clock_congruences(&args);
            if param_block.invariants.is_empty() || self.solver.check() == neo_z3::CheckResult::Unsat
            {
                break;
            }
            if !self.resolve_param_clock_families(param_block, &mut scope, &mut args) {
                break;
            }
        }

        let mut satisfiable = true;
        if !param_block.invariants.is_empty() && self.solver.check() == CheckResult::Unsat {
            satisfiable = false;
            let span = param_block
                .invariants
                .last()
                .map_or(param_block.span, |inv| inv.span());
            self.emit_error(
                "unsatisfiable_where_clause",
                span,
                "Parameter `where` constraints are contradictory (unsatisfiable).",
            );
        }

        let clock_ports =
            self.canonicalize_param_clocks(param_block, &mut scope, &mut args, satisfiable);
        (scope, args, clock_ports)
    }

    fn assert_clock_congruences(&self, args: &[TypeArg]) {
        // Congruence: equal clocks agree on `hasReset` and positive period scale.
        let mut clock_vars: Vec<(neo_z3::IntExpr, neo_z3::BoolExpr, Option<neo_z3::IntExpr>)> =
            Vec::new();
        for arg in args {
            let clk = match arg {
                TypeArg::Clock(c) => Some(c),
                TypeArg::Timing(t) => t.clock_domain(),
                _ => None,
            };
            if let Some(ClockDomain::Clock {
                id,
                expr,
                has_reset,
                ..
            }) = clk
            {
                let scale = self.mod_ctx.clock_scales.get(id).map(|(_, s)| s.clone());
                clock_vars.push((expr.clone(), has_reset.clone(), scale));
            }
        }
        for c in &self.mod_ctx.divided_clocks {
            if let ClockDomain::Clock {
                id,
                expr,
                has_reset,
                ..
            } = c
            {
                let scale = self.mod_ctx.clock_scales.get(id).map(|(_, s)| s.clone());
                clock_vars.push((expr.clone(), has_reset.clone(), scale));
            }
        }
        for (i, (ea, ha, sa)) in clock_vars.iter().enumerate() {
            for (eb, hb, sb) in &clock_vars[i + 1..] {
                let eq = ea.eq(eb);
                let mut rhs = ha.eq(hb);
                if let (Some(sa), Some(sb)) = (sa, sb) {
                    rhs = rhs.and(&sa.eq(sb));
                }
                self.solver.assert(&eq.implies(&rhs));
            }
        }
    }

    /// Resolves parameter clocks constrained to divided clocks (e.g. `where slow == fast.divide(2)`)
    /// or equal to earlier root parameters, returning `true` if any parameter binding changed so
    /// chained `where` constraints can re-evaluate against the resolved family root.
    fn resolve_param_clock_families(
        &mut self,
        param_block: &ParamBlock,
        scope: &mut Scope,
        args: &mut [TypeArg],
    ) -> bool {
        let mut changed = false;

        // First unify parameters proven equal to an earlier parameter without an existing family.
        for i in 0..args.len() {
            let clk_i = match &args[i] {
                TypeArg::Clock(c) => Some(c.clone()),
                TypeArg::Timing(t) => t.clock_domain().cloned(),
                _ => None,
            };
            let Some(ClockDomain::Clock {
                id: id_i,
                expr: expr_i,
                family: None,
                ..
            }) = clk_i
            else {
                continue;
            };
            for j in 0..i {
                let clk_j = match &args[j] {
                    TypeArg::Clock(c) => Some(c.clone()),
                    TypeArg::Timing(t) => t.clock_domain().cloned(),
                    _ => None,
                };
                let Some(ClockDomain::Clock {
                    id: id_j,
                    expr: expr_j,
                    has_reset: hr_j,
                    family: fam_j,
                    reset_source: rs_j,
                    ..
                }) = clk_j
                else {
                    continue;
                };
                if id_i == id_j {
                    break;
                }
                if self.solver.check_validity(&expr_i.eq(&expr_j)) == Validity::Valid {
                    let pname = param_block.params[i].name.name.clone();
                    let pspan = param_block.params[i].name.span;
                    let new_meta = match &mut args[i] {
                        TypeArg::Clock(c) => {
                            let cname = match c {
                                ClockDomain::Clock { name, .. } => name.clone(),
                                _ => pname.clone(),
                            };
                            let updated = ClockDomain::Clock {
                                id: id_j,
                                name: cname,
                                expr: expr_j,
                                param: Some(pname.clone()),
                                has_reset: hr_j,
                                family: fam_j,
                                reset_source: rs_j,
                            };
                            *c = updated.clone();
                            MetaVal::Clock(updated)
                        }
                        TypeArg::Timing(t) => {
                            let cname = match t.clock_domain() {
                                Some(ClockDomain::Clock { name, .. }) => name.clone(),
                                _ => format!("{pname}.clock"),
                            };
                            let updated_clk = ClockDomain::Clock {
                                id: id_j,
                                name: cname,
                                expr: expr_j,
                                param: Some(pname.clone()),
                                has_reset: hr_j,
                                family: fam_j,
                                reset_source: rs_j,
                            };
                            let updated_t = t.with_clock(updated_clk.clone());
                            if let TimingVal::SingleCycle { trigger, .. } = &updated_t
                                && let Some(sched) = updated_clk.aligned_schedule(&self.ctx)
                            {
                                self.trigger_schedules.insert(*trigger, sched);
                            }
                            *t = updated_t.clone();
                            MetaVal::Timing(updated_t)
                        }
                        _ => unreachable!(),
                    };
                    scope.insert(pname, new_meta, Some(pspan));
                    changed = true;
                    break;
                }
            }
        }

        // Next bind parameter clocks matching a derived clock in `divided_clocks` whose root
        // is already terminal (not itself proven equal to another divided clock).
        let div_snapshot = self.mod_ctx.divided_clocks.clone();
        let root_is_terminal = |root: &ClockDomain| -> bool {
            let ClockDomain::Clock { expr: rexpr, .. } = root else {
                return false;
            };
            !div_snapshot.iter().any(|d| match d {
                ClockDomain::Clock { expr: dexpr, .. } => {
                    self.solver.check_validity(&rexpr.eq(dexpr)) == Validity::Valid
                }
                ClockDomain::Any => false,
            })
        };

        for (param, arg) in param_block.params.iter().zip(args.iter_mut()) {
            let pname = &param.name.name;
            let clk = match arg {
                TypeArg::Clock(c) => c,
                TypeArg::Timing(t) => match t.clock_domain() {
                    Some(c) => c,
                    None => continue,
                },
                _ => continue,
            };
            let ClockDomain::Clock {
                id: cur_id,
                name: cur_name,
                expr: cur_expr,
                family: cur_family,
                ..
            } = clk
            else {
                continue;
            };
            if cur_family.is_some() {
                continue;
            }
            let cur_expr = cur_expr.clone();
            let cur_name = cur_name.clone();
            let cur_id = *cur_id;
            let matched = div_snapshot.iter().find(|d| {
                let ClockDomain::Clock {
                    id: did,
                    expr: dexpr,
                    ..
                } = d
                else {
                    return false;
                };
                *did != cur_id
                    && root_is_terminal(d.family_root())
                    && self.solver.check_validity(&cur_expr.eq(dexpr)) == Validity::Valid
            });
            if let Some(ClockDomain::Clock {
                id: did,
                expr: dexpr,
                has_reset: dhr,
                family: dfam,
                reset_source: drs,
                ..
            }) = matched
            {
                let updated_clk = ClockDomain::Clock {
                    id: *did,
                    name: cur_name,
                    expr: dexpr.clone(),
                    param: Some(pname.clone()),
                    has_reset: dhr.clone(),
                    family: dfam.clone(),
                    reset_source: *drs,
                };
                let new_meta = match arg {
                    TypeArg::Clock(_) => {
                        *arg = TypeArg::Clock(updated_clk);
                        MetaVal::Clock(match arg {
                            TypeArg::Clock(c) => c.clone(),
                            _ => unreachable!(),
                        })
                    }
                    TypeArg::Timing(t) => {
                        let updated_t = t.with_clock(updated_clk.clone());
                        if let TimingVal::SingleCycle { trigger, .. } = &updated_t
                            && let Some(sched) = updated_clk.aligned_schedule(&self.ctx)
                        {
                            self.trigger_schedules.insert(*trigger, sched);
                        }
                        *arg = TypeArg::Timing(updated_t.clone());
                        MetaVal::Timing(updated_t)
                    }
                    _ => unreachable!(),
                };
                scope.insert(pname.clone(), new_meta, Some(param.name.span));
                changed = true;
            }
        }
        changed
    }

    /// Merges parameter clocks that the `where` clauses prove equal
    /// (`where tb.clock == ta.clock`), so later parameters use the first parameter's clock,
    /// and returns the generated clock port of each clock parameter (§2.5).
    fn canonicalize_param_clocks(
        &mut self,
        param_block: &ParamBlock,
        scope: &mut Scope,
        args: &mut [TypeArg],
        satisfiable: bool,
    ) -> Vec<HirClockPort> {
        // (param name, clock, port name) of each canonical clock so far.
        let mut canonical: Vec<(String, ClockDomain, String)> = Vec::new();
        let mut ports = Vec::new();
        for (param, arg) in param_block.params.iter().zip(args.iter_mut()) {
            let name = &param.name.name;
            let (clock, own_port) = match arg {
                TypeArg::Clock(c) => (c.clone(), name.clone()),
                TypeArg::Timing(t) => match t.clock_domain() {
                    Some(c) => (c.clone(), format!("{name}_clk")),
                    None => continue,
                },
                _ => continue,
            };
            let ClockDomain::Clock { expr, .. } = &clock else {
                continue;
            };
            let equal_to = if satisfiable && !param_block.invariants.is_empty() {
                canonical.iter().find(|(_, c, _)| match c {
                    ClockDomain::Clock { expr: e2, .. } => {
                        self.solver.check_validity(&expr.eq(e2)) == Validity::Valid
                    }
                    ClockDomain::Any => false,
                })
            } else {
                None
            };
            match equal_to {
                Some((canon_param, canon_clock, canon_port)) => {
                    ports.push(HirClockPort {
                        param: name.clone(),
                        canonical_param: canon_param.clone(),
                        port: canon_port.clone(),
                    });
                    let canon_clock = canon_clock.clone();
                    let new_val = match arg {
                        TypeArg::Clock(_) => {
                            *arg = TypeArg::Clock(canon_clock.clone());
                            MetaVal::Clock(canon_clock)
                        }
                        TypeArg::Timing(t) => {
                            let t2 = t.with_clock(canon_clock.clone());
                            if let TimingVal::SingleCycle { trigger, .. } = &t2
                                && let Some(sched) = canon_clock.aligned_schedule(&self.ctx)
                            {
                                self.trigger_schedules.insert(*trigger, sched);
                            }
                            *arg = TypeArg::Timing(t2.clone());
                            MetaVal::Timing(t2)
                        }
                        _ => unreachable!(),
                    };
                    scope.insert(name.clone(), new_val, Some(param.name.span));
                }
                None => {
                    ports.push(HirClockPort {
                        param: name.clone(),
                        canonical_param: name.clone(),
                        port: own_port.clone(),
                    });
                    canonical.push((name.clone(), clock, own_port));
                }
            }
        }
        ports
    }

    /// Evaluates arguments at a declaration call site, verifies `where` invariants via Z3,
    /// and returns the instantiated `LogicType`, `InterfaceRef`, or `ModuleInst`.
    pub(crate) fn instantiate_decl_call(
        &mut self,
        decl_id: DeclId,
        arg_exprs: &[Expr],
        call_span: Span,
        caller_scope: &Scope,
    ) -> MetaVal {
        let entry = self.decls.get(decl_id).clone();
        let params: &ParamBlock = match entry.kind {
            DeclKind::Struct => &self.get_struct_decl(decl_id).params,
            DeclKind::Union => &self.get_union_decl(decl_id).params,
            DeclKind::Interface => &self.get_interface_decl(decl_id).params,
            DeclKind::Module => &self.get_module_decl(decl_id).params,
            DeclKind::Binding | DeclKind::Enum => {
                self.emit_error(
                    "not_callable",
                    call_span,
                    format!("Enum `{}` does not take parameters.", entry.name),
                );
                return MetaVal::Invalid;
            }
        };

        if arg_exprs.len() != params.params.len() {
            self.emit_error(
                "argument_count_mismatch",
                call_span,
                format!(
                    "`{}` expects {} argument(s), but got {}.",
                    entry.name,
                    params.params.len(),
                    arg_exprs.len()
                ),
            );
            return MetaVal::Invalid;
        }

        let Some(decl_file_scope) = self.file_scopes.get(&entry.file_id).cloned() else {
            return MetaVal::Invalid;
        };
        let mut subst_scope = decl_file_scope.child();
        let mut type_args = Vec::with_capacity(arg_exprs.len());
        let mut args_valid = true;

        for (param, arg_expr) in params.params.iter().zip(arg_exprs.iter()) {
            let val = self.eval_expr(arg_expr, caller_scope, None);
            if matches!(val, MetaVal::Invalid) {
                args_valid = false;
                subst_scope.insert(param.name.name.clone(), MetaVal::Invalid, Some(param.name.span));
                type_args.push(TypeArg::Invalid);
                continue;
            }
            match param.ty.name.as_str() {
                "UInt" => match val {
                    MetaVal::UInt(n) => {
                        let zero = self.ctx.int_val(0);
                        self.require_valid(
                            &n.ge(&zero),
                            arg_expr.span(),
                            "argument_invariant_error",
                            || {
                                format!(
                                    "Parameter `{}` of `{}` requires `UInt` (>= 0), got `{n}`.",
                                    param.name.name, entry.name
                                )
                            },
                        );
                        subst_scope.insert(
                            param.name.name.clone(),
                            MetaVal::UInt(n.clone()),
                            Some(param.name.span),
                        );
                        type_args.push(TypeArg::UInt(n));
                    }
                    other => {
                        self.emit_error(
                            "type_mismatch",
                            arg_expr.span(),
                            format!(
                                "Parameter `{}` expects `UInt`, got `{}`.",
                                param.name.name,
                                other.kind_name()
                            ),
                        );
                        args_valid = false;
                        type_args.push(TypeArg::Invalid);
                    }
                },
                "LogicType" => match val {
                    MetaVal::LogicType(ty) => {
                        subst_scope.insert(
                            param.name.name.clone(),
                            MetaVal::LogicType(ty.clone()),
                            Some(param.name.span),
                        );
                        type_args.push(TypeArg::LogicType(ty));
                    }
                    other => {
                        self.emit_error(
                            "type_mismatch",
                            arg_expr.span(),
                            format!(
                                "Parameter `{}` expects `LogicType`, got `{}`.",
                                param.name.name,
                                other.kind_name()
                            ),
                        );
                        args_valid = false;
                        type_args.push(TypeArg::Invalid);
                    }
                },
                "Timing" => match val {
                    MetaVal::Timing(t) => {
                        subst_scope.insert(
                            param.name.name.clone(),
                            MetaVal::Timing(t.clone()),
                            Some(param.name.span),
                        );
                        type_args.push(TypeArg::Timing(t));
                    }
                    other => {
                        self.emit_error(
                            "type_mismatch",
                            arg_expr.span(),
                            format!(
                                "Parameter `{}` expects `Timing`, got `{}`.",
                                param.name.name,
                                other.kind_name()
                            ),
                        );
                        args_valid = false;
                        type_args.push(TypeArg::Invalid);
                    }
                },
                "Clock" => match val {
                    MetaVal::Clock(c) => {
                        subst_scope.insert(
                            param.name.name.clone(),
                            MetaVal::Clock(c.clone()),
                            Some(param.name.span),
                        );
                        type_args.push(TypeArg::Clock(c));
                    }
                    other => {
                        let hint = if matches!(other, MetaVal::Timing(_)) {
                            " Use `.clock` to pass a timing's clock."
                        } else {
                            ""
                        };
                        self.emit_error(
                            "type_mismatch",
                            arg_expr.span(),
                            format!(
                                "Parameter `{}` expects `Clock`, got `{}`.{hint}",
                                param.name.name,
                                other.kind_name()
                            ),
                        );
                        args_valid = false;
                        type_args.push(TypeArg::Invalid);
                    }
                },
                "Bool" => match val {
                    MetaVal::Bool(b) => {
                        subst_scope.insert(
                            param.name.name.clone(),
                            MetaVal::Bool(b.clone()),
                            Some(param.name.span),
                        );
                        type_args.push(TypeArg::Bool(b));
                    }
                    other => {
                        self.emit_error(
                            "type_mismatch",
                            arg_expr.span(),
                            format!(
                                "Parameter `{}` expects `Bool`, got `{}`.",
                                param.name.name,
                                other.kind_name()
                            ),
                        );
                        args_valid = false;
                        type_args.push(TypeArg::Invalid);
                    }
                },
                _ => {
                    args_valid = false;
                    type_args.push(TypeArg::Invalid);
                }
            }
        }

        // Verify `where` invariants at the instantiation site using Z3.
        if args_valid {
            for cond_expr in &params.invariants {
                if let MetaVal::Bool(b) = self.with_suppressed_ide_info(|this| {
                    this.eval_expr(cond_expr, &subst_scope, None)
                }) {
                    let diag_span = sole_referenced_param(cond_expr, &params.params)
                        .map_or(call_span, |idx| arg_exprs[idx].span());
                    match self.solver.check_validity(&b) {
                        Validity::Valid => {}
                        Validity::Invalid => {
                            let mut diag = Diagnostic::error(
                                "argument_invariant_error",
                                diag_span,
                                format!(
                                    "Parameter invariant `{b}` on `{}` is not satisfied.",
                                    entry.name
                                ),
                            )
                            .with_related(cond_expr.span(), "invariant declared here");
                            self.attach_counterexample(&mut diag, &b);
                            self.diagnostics.push(diag);
                        }
                        Validity::Unknown => {
                            self.diagnostics.push(
                                Diagnostic::error(
                                    "solver_unknown",
                                    diag_span,
                                    format!(
                                        "Z3 solver could not verify parameter invariant `{b}` for `{}`.",
                                        entry.name
                                    ),
                                )
                                .with_related(cond_expr.span(), "invariant declared here"),
                            );
                        }
                    }
                }
            }
        }

        match entry.kind {
            DeclKind::Struct => MetaVal::LogicType(LogicTy::Struct {
                decl: decl_id,
                args: type_args,
            }),
            DeclKind::Union => MetaVal::LogicType(LogicTy::Union {
                decl: decl_id,
                args: type_args,
            }),
            DeclKind::Interface => self.instantiate_interface_ref(decl_id, &type_args, call_span),
            DeclKind::Module => {
                self.instantiate_module(decl_id, &type_args, &subst_scope, call_span)
            }
            DeclKind::Binding | DeclKind::Enum => unreachable!(),
        }
    }

    fn build_subst_scope(&self, decl_id: DeclId, params: &ParamBlock, args: &[TypeArg]) -> Option<Scope> {
        let entry = self.decls.get(decl_id);
        let file_scope = self.file_scopes.get(&entry.file_id)?;
        let mut scope = file_scope.child();
        for (param, arg) in params.params.iter().zip(args.iter()) {
            let val = match arg {
                TypeArg::UInt(n) => MetaVal::UInt(n.clone()),
                TypeArg::Bool(b) => MetaVal::Bool(b.clone()),
                TypeArg::LogicType(t) => MetaVal::LogicType(t.clone()),
                TypeArg::Timing(t) => MetaVal::Timing(t.clone()),
                TypeArg::Clock(c) => MetaVal::Clock(c.clone()),
                TypeArg::Invalid => MetaVal::Invalid,
            };
            scope.insert(param.name.name.clone(), val, Some(param.name.span));
        }
        Some(scope)
    }


    pub(crate) fn format_decl_cycle(&self, target: DeclId) -> String {
        let start = self
            .visiting_decls
            .iter()
            .position(|(id, _)| *id == target)
            .unwrap_or(0);
        let mut names: Vec<String> = self.visiting_decls[start..]
            .iter()
            .map(|(id, _)| format!("`{}`", self.decls.get(*id).name))
            .collect();
        names.push(format!("`{}`", self.decls.get(target).name));
        names.join(" -> ")
    }

    fn type_args_equivalent(&self, a: &[TypeArg], b: &[TypeArg]) -> bool {
        if a.len() != b.len() {
            return false;
        }
        a.iter().zip(b.iter()).all(|(x, y)| match (x, y) {
            (TypeArg::UInt(i1), TypeArg::UInt(i2)) => {
                i1 == i2 || self.solver.check_validity(&i1.eq(i2)) == Validity::Valid
            }
            (TypeArg::Bool(b1), TypeArg::Bool(b2)) => {
                b1 == b2 || self.solver.check_validity(&b1.eq(b2)) == Validity::Valid
            }
            (TypeArg::Timing(t1), TypeArg::Timing(t2)) => {
                t1.eq_with_solver(t2, &self.solver) == Validity::Valid
            }
            (TypeArg::Clock(c1), TypeArg::Clock(c2)) => ClockDomain::compatible(c1, c2),
            (TypeArg::LogicType(l1), TypeArg::LogicType(l2)) => {
                self.logic_ty_equivalent_strict(l1, l2)
            }
            (TypeArg::Invalid, TypeArg::Invalid) => true,
            _ => false,
        })
    }

    fn logic_ty_equivalent_strict(&self, a: &LogicTy, b: &LogicTy) -> bool {
        match (a, b) {
            (LogicTy::Bits(w1), LogicTy::Bits(w2)) | (LogicTy::Int(w1), LogicTy::Int(w2)) => {
                w1 == w2 || self.solver.check_validity(&w1.eq(w2)) == Validity::Valid
            }
            (LogicTy::Enum(d1), LogicTy::Enum(d2)) => d1 == d2,
            (LogicTy::Generic(g1), LogicTy::Generic(g2)) => g1 == g2,
            (LogicTy::Option(i1), LogicTy::Option(i2)) => self.logic_ty_equivalent_strict(i1, i2),
            (LogicTy::Tuple(e1), LogicTy::Tuple(e2)) => {
                e1.len() == e2.len()
                    && e1
                        .iter()
                        .zip(e2.iter())
                        .all(|(x, y)| self.logic_ty_equivalent_strict(x, y))
            }
            (
                LogicTy::Array { elem: e1, len: l1 },
                LogicTy::Array { elem: e2, len: l2 },
            ) => {
                self.logic_ty_equivalent_strict(e1, e2)
                    && (l1 == l2 || self.solver.check_validity(&l1.eq(l2)) == Validity::Valid)
            }
            (
                LogicTy::Struct { decl: d1, args: a1 },
                LogicTy::Struct { decl: d2, args: a2 },
            )
            | (
                LogicTy::Union { decl: d1, args: a1 },
                LogicTy::Union { decl: d2, args: a2 },
            ) => d1 == d2 && self.type_args_equivalent(a1, a2),
            (LogicTy::Invalid, LogicTy::Invalid) => true,
            _ => false,
        }
    }

    fn is_recursive_type_visit(&self, decl_id: DeclId, args: &[TypeArg]) -> bool {
        const MAX_TYPE_INST_RECURSION_DEPTH: usize = 8;
        let mut same_decl_count = 0usize;
        for (id, prev_args) in &self.visiting_decls {
            if *id == decl_id {
                if self.type_args_equivalent(prev_args, args) {
                    return true;
                }
                same_decl_count += 1;
                if same_decl_count >= MAX_TYPE_INST_RECURSION_DEPTH {
                    return true;
                }
            }
        }
        false
    }

    fn check_type_for_recursion(&mut self, ty: &LogicTy, span: Span) {
        match ty {
            LogicTy::Struct { decl, args } => {
                if self.is_recursive_type_visit(*decl, args) {
                    let cycle = self.format_decl_cycle(*decl);
                    self.emit_error(
                        "recursive_type",
                        span,
                        format!("Recursive type cycle detected: {cycle}."),
                    );
                    return;
                }
                if let Some(fields) = self.instantiate_struct_fields(*decl, args) {
                    self.visiting_decls.push((*decl, args.clone()));
                    for (_, fty, _) in &fields {
                        self.check_type_for_recursion(fty, span);
                    }
                    self.visiting_decls.pop();
                }
            }
            LogicTy::Union { decl, args } => {
                if self.is_recursive_type_visit(*decl, args) {
                    let cycle = self.format_decl_cycle(*decl);
                    self.emit_error(
                        "recursive_type",
                        span,
                        format!("Recursive type cycle detected: {cycle}."),
                    );
                    return;
                }
                if let Some(variants) = self.instantiate_union_variants(*decl, args) {
                    self.visiting_decls.push((*decl, args.clone()));
                    for (_, payload, _) in &variants {
                        if let Some(pty) = payload {
                            self.check_type_for_recursion(pty, span);
                        }
                    }
                    self.visiting_decls.pop();
                }
            }
            LogicTy::Option(inner) | LogicTy::Array { elem: inner, .. } => {
                self.check_type_for_recursion(inner, span);
            }
            LogicTy::Tuple(elems) => {
                for el in elems {
                    self.check_type_for_recursion(el, span);
                }
            }
            LogicTy::Bits(_)
            | LogicTy::Int(_)
            | LogicTy::Enum(_)
            | LogicTy::Generic(_)
            | LogicTy::Invalid => {}
        }
    }

    fn module_can_reach(&self, start: DeclId, target: DeclId) -> Option<Vec<DeclId>> {
        let mut queue: VecDeque<DeclId> = VecDeque::new();
        let mut parent: HashMap<DeclId, DeclId> = HashMap::new();
        let mut visited: HashSet<DeclId> = HashSet::new();
        queue.push_back(start);
        visited.insert(start);
        while let Some(cur) = queue.pop_front() {
            if cur == target {
                let mut path = vec![target];
                let mut node = target;
                while let Some(&prev) = parent.get(&node) {
                    path.push(prev);
                    node = prev;
                }
                path.reverse();
                return Some(path);
            }
            if let Some(neighbors) = self.module_inst_edges.get(&cur) {
                for &next in neighbors {
                    if visited.insert(next) {
                        parent.insert(next, cur);
                        queue.push_back(next);
                    }
                }
            }
        }
        None
    }

    pub(crate) fn instantiate_struct_fields(
        &mut self,
        decl_id: DeclId,
        args: &[TypeArg],
    ) -> Option<Vec<(String, LogicTy, Span)>> {
        if self.is_recursive_type_visit(decl_id, args) {
            let cycle = self.format_decl_cycle(decl_id);
            let span = self.decls.get(decl_id).name_span;
            self.emit_error(
                "recursive_type",
                span,
                format!("Recursive type cycle detected: {cycle}."),
            );
            return None;
        }
        let cache_key = (decl_id, args.to_vec());
        if let Some(cached) = self.struct_fields_cache.get(&cache_key) {
            return Some(cached.clone());
        }
        let decl = self.get_struct_decl(decl_id);
        let diag_before = self.diagnostics.len();
        let scope = self.build_subst_scope(decl_id, &decl.params, args)?;
        self.visiting_decls.push((decl_id, args.to_vec()));
        let res = self.with_suppressed_ide_info(|this| {
            let mut out = Vec::with_capacity(decl.fields.len());
            for field in &decl.fields {
                let ty = this.resolve_logic_type_opt(field.ty.as_ref(), &scope);
                out.push((field.name.name.clone(), ty, field.name.span));
            }
            Some(out)
        });
        self.visiting_decls.pop();
        if self.diagnostics.len() == diag_before
            && let Some(ref fields) = res
        {
            self.struct_fields_cache.insert(cache_key, fields.clone());
        }
        res
    }

    pub(crate) fn instantiate_struct_getter(
        &mut self,
        decl_id: DeclId,
        args: &[TypeArg],
        getter_name: &str,
    ) -> Option<(LogicTy, Span)> {
        let decl = self.get_struct_decl(decl_id);
        let getter = decl.getters.iter().find(|g| g.name.name == getter_name)?;
        let scope = self.build_subst_scope(decl_id, &decl.params, args)?;
        self.with_suppressed_ide_info(|this| {
            let ty = this.resolve_logic_type_opt(getter.ty.as_ref(), &scope);
            Some((ty, getter.name.span))
        })
    }

    pub(crate) fn instantiate_union_variants(
        &mut self,
        decl_id: DeclId,
        args: &[TypeArg],
    ) -> Option<Vec<(String, Option<LogicTy>, Span)>> {
        if self.is_recursive_type_visit(decl_id, args) {
            let cycle = self.format_decl_cycle(decl_id);
            let span = self.decls.get(decl_id).name_span;
            self.emit_error(
                "recursive_type",
                span,
                format!("Recursive type cycle detected: {cycle}."),
            );
            return None;
        }
        let cache_key = (decl_id, args.to_vec());
        if let Some(cached) = self.union_variants_cache.get(&cache_key) {
            return Some(cached.clone());
        }
        let decl = self.get_union_decl(decl_id);
        let diag_before = self.diagnostics.len();
        let scope = self.build_subst_scope(decl_id, &decl.params, args)?;
        self.visiting_decls.push((decl_id, args.to_vec()));
        let res = self.with_suppressed_ide_info(|this| {
            let mut out = Vec::with_capacity(decl.variants.len());
            for variant in &decl.variants {
                let payload = variant
                    .payload
                    .as_ref()
                    .map(|e| this.resolve_logic_type(e, &scope));
                out.push((variant.name.name.clone(), payload, variant.name.span));
            }
            Some(out)
        });
        self.visiting_decls.pop();
        if self.diagnostics.len() == diag_before
            && let Some(ref variants) = res
        {
            self.union_variants_cache.insert(cache_key, variants.clone());
        }
        res
    }

    pub(crate) fn instantiate_interface_ref(
        &mut self,
        decl_id: DeclId,
        args: &[TypeArg],
        span: Span,
    ) -> MetaVal {
        if self.is_recursive_type_visit(decl_id, args) {
            let cycle = self.format_decl_cycle(decl_id);
            self.emit_error(
                "recursive_type",
                span,
                format!("Recursive type cycle detected: {cycle}."),
            );
            return MetaVal::Invalid;
        }
        let decl = self.get_interface_decl(decl_id);
        let Some(mut scope) = self.build_subst_scope(decl_id, &decl.params, args) else {
            return MetaVal::Invalid;
        };
        self.visiting_decls.push((decl_id, args.to_vec()));
        let res = self.with_suppressed_ide_info(|this| {
            let mut fields = HashMap::new();
            let mut field_order = Vec::new();
            for item in &decl.items {
                match item {
                    InterfaceItem::Let { name, expr, .. } => {
                        let val = this.eval_expr(expr, &scope, None);
                        scope.insert(name.name.clone(), val, Some(name.span));
                    }
                    InterfaceItem::Field(field) => {
                        let timing = this.resolve_timing_expr(&field.timing, &scope);
                        let ty = this.resolve_logic_type_opt(field.ty.as_ref(), &scope);
                        field_order.push(field.name.name.clone());
                        fields.insert(
                            field.name.name.clone(),
                            InterfaceFieldInfo {
                                name: field.name.name.clone(),
                                is_output: field.is_output,
                                ty,
                                timing,
                                span: field.name.span,
                            },
                        );
                    }
                }
            }
            MetaVal::InterfaceRef(InterfaceRefInfo {
                kind: InterfaceKind::User(decl_id),
                args: args.to_vec(),
                fields,
                field_order,
            })
        });
        self.visiting_decls.pop();
        res
    }

    fn instantiate_module(
        &mut self,
        decl_id: DeclId,
        args: &[TypeArg],
        subst_scope: &Scope,
        call_span: Span,
    ) -> MetaVal {
        if self.visiting_decls.iter().any(|(id, _)| *id == decl_id) {
            let cycle = self.format_decl_cycle(decl_id);
            self.emit_error(
                "recursive_module",
                call_span,
                format!("Recursive module instantiation detected: {cycle}."),
            );
            return MetaVal::Invalid;
        }
        if let Some(caller_mod) = self.mod_ctx.current_module {
            let already_edge = self
                .module_inst_edges
                .get(&caller_mod)
                .is_some_and(|edges| edges.contains(&decl_id));
            if !already_edge {
                if let Some(path) = self.module_can_reach(decl_id, caller_mod) {
                    let mut names = vec![format!("`{}`", self.decls.get(caller_mod).name)];
                    for id in path {
                        names.push(format!("`{}`", self.decls.get(id).name));
                    }
                    self.emit_error(
                        "recursive_module",
                        call_span,
                        format!(
                            "Recursive module instantiation cycle detected: {}.",
                            names.join(" -> ")
                        ),
                    );
                    return MetaVal::Invalid;
                }
                self.module_inst_edges
                    .entry(caller_mod)
                    .or_default()
                    .push(decl_id);
            }
        }
        let decl = self.get_module_decl(decl_id);
        let can_cache = self.active_path_guards.is_empty()
            && decl.implementation().is_none()
            && !decl
                .io
                .iter()
                .any(|io| matches!(io, ModuleIo::ClockOutput { .. }));
        let cache_key = can_cache.then(|| {
            let clock_sigs = collect_arg_clock_sigs(args);
            (decl_id, args.to_vec(), clock_sigs)
        });
        if let Some(ref key) = cache_key
            && let Some(cached) = self.module_inst_cache.get(key).cloned()
        {
            let mod_inst_id = self.fresh_inst_id();
            let mut interfaces = cached.interfaces;
            for iname in &cached.interface_order {
                if let Some(intf) = interfaces.get_mut(iname) {
                    intf.inst_id = self.fresh_inst_id();
                }
            }
            return MetaVal::ModuleInst(ModuleInstInfo {
                comb_feedthroughs: cached.comb_feedthroughs,
                origin: ModuleOrigin::Decl(decl_id),
                args: args.to_vec(),
                inst_id: mod_inst_id,
                inst_name: decl.name.name.clone(),
                ports: cached.ports,
                port_order: cached.port_order,
                clock_outputs: HashMap::new(),
                clock_output_order: Vec::new(),
                interfaces,
                interface_order: cached.interface_order,
                def_span: call_span,
            });
        }
        let diag_start = self.diagnostics.len();
        self.visiting_decls.push((decl_id, args.to_vec()));
        let res = self.with_suppressed_ide_info(|this| {
            let mod_inst_id = this.fresh_inst_id();
            let is_external = matches!(decl.implementation(), Some(("external", _)));
            let mut ports = HashMap::new();
            let mut port_order = Vec::new();
            let mut clock_outputs = HashMap::new();
            let mut clock_output_order = Vec::new();
            let mut interfaces = HashMap::new();
            let mut interface_order = Vec::new();

            let mut io_scope = subst_scope.child();
            for io in &decl.io {
                match io {
                    ModuleIo::Let { name, expr, .. } => {
                        let val = this.eval_expr(expr, &io_scope, None);
                        io_scope.insert(name.name.clone(), val, Some(name.span));
                    }
                    ModuleIo::ClockOutput {
                        name,
                        ty_args,
                        expr,
                        ..
                    } => {
                        let clk = this.resolve_clock_output(
                            name,
                            ty_args,
                            expr.as_ref(),
                            is_external,
                            &io_scope,
                            &format!("{}.{}", decl.name.name, name.name),
                        );
                        clock_output_order.push(name.name.clone());
                        clock_outputs.insert(name.name.clone(), (clk.clone(), name.span));
                        io_scope.insert(name.name.clone(), MetaVal::Clock(clk), Some(name.span));
                    }
                    ModuleIo::Port {
                        is_output,
                        name,
                        timing,
                        ty,
                        ..
                    } => {
                        let t = this.resolve_timing_expr(timing, &io_scope);
                        let lty = this.resolve_logic_type_opt(ty.as_ref(), &io_scope);
                        let port_val = LogicValInfo::rvalue(lty.clone(), t.clone());
                        io_scope.insert(
                            name.name.clone(),
                            MetaVal::LogicVal(port_val),
                            Some(name.span),
                        );
                        port_order.push(name.name.clone());
                        ports.insert(
                            name.name.clone(),
                            PortInfo {
                                name: name.name.clone(),
                                is_output: *is_output,
                                ty: lty,
                                timing: t,
                                def_span: name.span,
                            },
                        );
                    }
                    ModuleIo::Interface {
                        is_consumer,
                        name,
                        ty,
                        ..
                    } => {
                        if let MetaVal::InterfaceRef(iref) = this.eval_expr(ty, &io_scope, None) {
                            let intf_inst_id = this.fresh_inst_id();
                            interface_order.push(name.name.clone());
                            interfaces.insert(
                                name.name.clone(),
                                InterfaceInstInfo {
                                    kind: iref.kind,
                                    args: iref.args,
                                    inst_id: intf_inst_id,
                                    inst_name: name.name.clone(),
                                    is_consumer: *is_consumer,
                                    from_submodule: true,
                                    fields: iref.fields,
                                    field_order: iref.field_order,
                                    def_span: name.span,
                                },
                            );
                        }
                    }
                }
            }

            // A RAM's read latency can depend on parameters and IO bindings.
            // Keep the address path unless this instance proves synchronous.
            let comb_feedthroughs = match decl.implementation() {
                Some(("memory", args)) if args.len() >= 3 => {
                    let sync_expr = if args.len() >= 4
                        && matches!(this.eval_expr(&args[1], &io_scope, None), MetaVal::Clock(_))
                    {
                        &args[3]
                    } else {
                        &args[2]
                    };
                    match this.eval_expr(sync_expr, &io_scope, None) {
                        MetaVal::Bool(b) if this.solver.check_validity(&b) == Validity::Valid => {
                            Vec::new()
                        }
                        _ => vec![("port:rdata".into(), "port:raddr".into())],
                    }
                }
                _ => this.module_comb_feedthroughs.get(&decl_id).cloned().unwrap_or_default(),
            };
            if let Some(key) = cache_key
                && this.diagnostics.len() == diag_start
            {
                this.module_inst_cache.insert(
                    key,
                    CachedModuleInst {
                        ports: ports.clone(),
                        port_order: port_order.clone(),
                        interfaces: interfaces.clone(),
                        interface_order: interface_order.clone(),
                        comb_feedthroughs: comb_feedthroughs.clone(),
                    },
                );
            }
            MetaVal::ModuleInst(ModuleInstInfo {
                comb_feedthroughs,
                origin: ModuleOrigin::Decl(decl_id),
                args: args.to_vec(),
                inst_id: mod_inst_id,
                inst_name: decl.name.name.clone(),
                ports,
                port_order,
                clock_outputs,
                clock_output_order,
                interfaces,
                interface_order,
                def_span: call_span,
            })
        });
        self.visiting_decls.pop();
        res
    }

    // =========================================================================
    // Module statements & logic blocks (`assign`, `comb`, `seq`)
    // =========================================================================

    /// Records a newly declared hardware root (`logic`, `reg`, submodule port, or submodule
    /// interface field) so enclosing scoped blocks (`for`, `if`) can clean it up on exit and
    /// cycle analysis knows which `for` loops own distinct instances of it.
    fn register_local_root(&mut self, root: &AssignRoot) {
        self.mod_ctx.local_roots.push(root.clone());
        if !self.active_loop_vars.is_empty() {
            self.mod_ctx
                .root_loop_vars
                .insert(root.clone(), self.active_loop_vars.clone());
        }
    }

    fn check_module_stmt(&mut self, stmt: &Stmt, scope: &mut Scope) {
        match stmt {
            Stmt::RegDecl {
                name,
                timing,
                ty,
                reset,
                span,
            } => {
                if let Some(prev) = scope.get_local(&name.name) {
                    let mut diag = Diagnostic::error(
                        "duplicate_declaration",
                        name.span,
                        format!("`{}` has already been declared in this scope.", name.name),
                    );
                    if let Some(ps) = prev.def_span {
                        diag = diag.with_related(ps, "first declared here");
                    }
                    self.diagnostics.push(diag);
                    return;
                }
                let t = self.resolve_timing_expr(timing, scope);
                let lty = self.resolve_logic_type_opt(ty.as_ref(), scope);
                let sid = self.fresh_signal_id();
                let path = AssignPath::signal(sid, name.name.clone());
                self.register_local_root(&path.root);
                let val_info = LogicValInfo::assignable(lty.clone(), t.clone(), path);
                if !self.ide.is_suppressed() {
                    let ty_str = self.format_ty(&lty);
                    let mut detail = self.format_logic_val_detail(&lty, &t);
                    if let Some(note) = self.implied_reset_note(&lty, reset) {
                        detail.push_str("; ");
                        detail.push_str(&note);
                    }
                    self.record_hover(name.span, format!("reg {}: {ty_str}", name.name), detail);
                }
                let meta_val = MetaVal::LogicVal(val_info);
                self.record_dot_target(name.span, &meta_val);
                scope.insert(name.name.clone(), meta_val, Some(name.span));
                self.register_decl(sid, name, &t, &lty, reset, *span, scope);
                self.mod_ctx.push_sink(ModuleSink {
                    ty: lty,
                    root: AssignRoot::Signal {
                        id: sid,
                        name: name.name.clone(),
                    },
                    span: name.span,
                    kind: SinkKind::Register,
                });
            }

            Stmt::LogicDecl {
                name,
                timing,
                ty,
                init,
                span,
            } => {
                let mut tracker = self.mod_ctx.assigns.take().unwrap_or_default();
                if let Some((sid, lty)) = self.check_logic_decl_stmt(
                    name,
                    timing,
                    ty.as_ref(),
                    init.as_ref(),
                    *span,
                    scope,
                    &mut tracker,
                    false,
                ) && init.is_none()
                {
                    self.mod_ctx.push_sink(ModuleSink {
                        ty: lty,
                        root: AssignRoot::Signal {
                            id: sid,
                            name: name.name.clone(),
                        },
                        span: name.span,
                        kind: SinkKind::Logic,
                    });
                }
                self.mod_ctx.assigns = Some(tracker);
            }

            Stmt::Assign { body, .. } => match body {
                AssignBody::Expr(expr) => {
                    let mut tracker = self.mod_ctx.assigns.take().unwrap_or_default();
                    self.check_single_assign(expr, scope, &mut tracker);
                    self.mod_ctx.assigns = Some(tracker);
                }
                AssignBody::Block(block) => {
                    let mut tracker = self.mod_ctx.assigns.take().unwrap_or_default();
                    self.check_assign_block(block, scope, &mut tracker);
                    self.mod_ctx.assigns = Some(tracker);
                }
            },

            Stmt::Comb { body, .. } => {
                let mut outer = self.mod_ctx.assigns.take().unwrap_or_default();
                let (block_assigns, _) =
                    self.with_logic_block_ctx(crate::context::LogicBlockCtx::for_comb(), |this| {
                        this.check_logic_block_expr(body, scope, LogicMode::Comb, None)
                    });
                self.merge_block_assigns(&block_assigns, body.span(), &mut outer);
                self.mod_ctx.assigns = Some(outer);
            }

            Stmt::Seq { clock, body, .. } => {
                let seq_clock = self.expect_clock_arg(clock, scope);
                let mut outer = self.mod_ctx.assigns.take().unwrap_or_default();
                let (block_assigns, _) = self.with_logic_block_ctx(
                    crate::context::LogicBlockCtx::for_seq(seq_clock),
                    |this| this.check_logic_block_expr(body, scope, LogicMode::Seq, None),
                );
                self.merge_block_assigns(&block_assigns, body.span(), &mut outer);
                self.mod_ctx.assigns = Some(outer);
            }

            Stmt::ModInst { name, expr, .. } => {
                if let Some(prev) = scope.get_local(&name.name) {
                    let mut diag = Diagnostic::error(
                        "duplicate_declaration",
                        name.span,
                        format!("`{}` has already been declared in this scope.", name.name),
                    );
                    if let Some(ps) = prev.def_span {
                        diag = diag.with_related(ps, "first declared here");
                    }
                    self.diagnostics.push(diag);
                }
                match self.eval_expr(expr, scope, None) {
                    MetaVal::ModuleInst(mut inst) => {
                        inst.inst_name = name.name.clone();
                        let mut fresh_names: HashMap<u32, String> = HashMap::new();
                        for (cname, (clk, _)) in &mut inst.clock_outputs {
                            if let ClockDomain::Clock {
                                id,
                                name: clk_name,
                                family: None,
                                param: None,
                                ..
                            } = clk
                            {
                                let renamed = format!("{}.{}", name.name, cname);
                                *clk_name = renamed.clone();
                                fresh_names.insert(*id, renamed);
                            }
                        }
                        if !fresh_names.is_empty() {
                            for port in inst.ports.values_mut() {
                                rename_fresh_timing_clock(&mut port.timing, &fresh_names);
                            }
                            for intf in inst.interfaces.values_mut() {
                                for field in intf.fields.values_mut() {
                                    rename_fresh_timing_clock(&mut field.timing, &fresh_names);
                                }
                            }
                        }
                        for intf in inst.interfaces.values_mut() {
                            intf.inst_name = format!("{}.{}", name.name, intf.inst_name);
                        }
                        // Track all submodule inputs & assignable interface fields as sinks.
                        for pname in &inst.port_order {
                            if let Some(port) = inst.ports.get(pname) {
                                let port_root = AssignRoot::SubmodulePort {
                                    inst_id: inst.inst_id,
                                    inst_name: name.name.clone(),
                                    port: port.name.clone(),
                                };
                                self.register_local_root(&port_root);
                                if !port.is_output {
                                    self.mod_ctx.push_sink(ModuleSink {
                                        ty: port.ty.clone(),
                                        root: port_root,
                                        span: name.span,
                                        kind: SinkKind::SubmoduleInput,
                                    });
                                }
                            }
                        }
                        for iname in &inst.interface_order {
                            if let Some(intf) = inst.interfaces.get(iname) {
                                for fname in &intf.field_order {
                                    let finfo = &intf.fields[fname];
                                    let field_root = AssignRoot::InterfaceField {
                                        inst_id: intf.inst_id,
                                        inst_name: intf.inst_name.clone(),
                                        field: finfo.name.clone(),
                                    };
                                    self.register_local_root(&field_root);
                                    if intf.field_is_assignable(finfo) {
                                        self.mod_ctx.push_sink(ModuleSink {
                                            ty: finfo.ty.clone(),
                                            root: field_root,
                                            span: name.span,
                                            kind: SinkKind::SubmoduleInterfaceField,
                                        });
                                    }
                                }
                            }
                        }
                        if matches!(
                            inst.origin,
                            ModuleOrigin::Builtin("HandshakeSync" | "AsyncFifo")
                        ) && let (Some(enq), Some(deq)) =
                            (inst.interfaces.get("enq"), inst.interfaces.get("deq"))
                        {
                            let enq_req = AssignPath::interface_field(
                                enq.inst_id,
                                enq.inst_name.clone(),
                                "req".to_string(),
                            );
                            let deq_ready = AssignPath::interface_field(
                                deq.inst_id,
                                deq.inst_name.clone(),
                                "ready".to_string(),
                            );
                            let deq_req = AssignPath::interface_field(
                                deq.inst_id,
                                deq.inst_name.clone(),
                                "req".to_string(),
                            );
                            let enq_req_read = crate::types::CtrlRead {
                                root: enq_req.root,
                                fields: Vec::new(),
                                guarded: false,
                                is_union: true,
                            };
                            let deq_ready_read = crate::types::CtrlRead {
                                root: deq_ready.root,
                                fields: Vec::new(),
                                guarded: false,
                                is_union: false,
                            };
                            self.record_decision(
                                &[(enq_req_read.clone(), false)],
                                crate::context::DecisionKind::Match,
                                name.span,
                            );
                            self.record_decision(
                                &[(deq_ready_read, false)],
                                crate::context::DecisionKind::If,
                                name.span,
                            );
                            self.record_ctrl_edge(&deq_req, &[(enq_req_read, false)]);
                        }
                        // Record cross-instance combinational feedthrough edges for cycle detection.
                        for (out_key, in_key) in std::mem::take(&mut inst.comb_feedthroughs) {
                            let resolve_key = |key: &str| -> Option<AssignPath> {
                                if let Some(pname) = key.strip_prefix("port:") {
                                    Some(AssignPath::submodule_port(
                                        inst.inst_id,
                                        inst.inst_name.clone(),
                                        pname.to_string(),
                                    ))
                                } else if let Some(rest) = key.strip_prefix("intf:")
                                    && let Some((iname, fname)) = rest.split_once('.')
                                    && let Some(sub_intf) = inst.interfaces.get(iname)
                                {
                                    Some(AssignPath::interface_field(
                                        sub_intf.inst_id,
                                        sub_intf.inst_name.clone(),
                                        fname.to_string(),
                                    ))
                                } else {
                                    None
                                }
                            };
                            if let (Some(dst), Some(src)) =
                                (resolve_key(&out_key), resolve_key(&in_key))
                            {
                                let dst = self.stamp_path(&dst);
                                let src = self.stamp_path(&src);
                                self.mod_ctx.comb_edges.push(ModuleCombEdge {
                                    dst,
                                    srcs: vec![src],
                                    span: name.span,
                                });
                            }
                        }
                        self.reset_graph.instances.push(inst.clone());
                        let meta_mod = MetaVal::ModuleInst(inst);
                        self.record_meta_val_hover(name.span, &name.name, &meta_mod);
                        self.record_dot_target(name.span, &meta_mod);
                        scope.insert(name.name.clone(), meta_mod, Some(name.span));
                    }
                    MetaVal::Invalid => {
                        scope.insert(name.name.clone(), MetaVal::Invalid, Some(name.span));
                    }
                    other => {
                        self.emit_error(
                            "type_mismatch",
                            expr.span(),
                            format!(
                                "`mod` statement requires a module instantiation, got `{}`.",
                                other.kind_name()
                            ),
                        );
                        scope.insert(name.name.clone(), MetaVal::Invalid, Some(name.span));
                    }
                }
            }

            Stmt::Let { name, expr, .. } => {
                if let Some(prev) = scope.get_local(&name.name) {
                    let mut diag = Diagnostic::error(
                        "duplicate_declaration",
                        name.span,
                        format!("`{}` has already been declared in this scope.", name.name),
                    );
                    if let Some(ps) = prev.def_span {
                        diag = diag.with_related(ps, "first declared here");
                    }
                    self.diagnostics.push(diag);
                }
                let val = self.eval_let_binding(expr, name, scope);
                if let MetaVal::Timing(ref tv) = val {
                    self.record_trigger_name(tv, &name.name);
                }
                self.record_meta_val_hover(name.span, &name.name, &val);
                self.record_type_inlay_hint(name.span, &val);
                self.record_dot_target(name.span, &val);
                scope.insert(name.name.clone(), val, Some(name.span));
            }

            Stmt::For {
                var,
                iter,
                body,
                span,
            } => {
                self.check_module_for(var, iter, body, *span, scope);
            }

            Stmt::ExprStmt { expr, span } => match expr {
                Expr::Call { .. } => {
                    self.eval_expr(expr, scope, None);
                }
                Expr::If {
                    cond,
                    then_branch,
                    else_branch,
                    span: if_span,
                    ..
                } => {
                    self.check_module_if(
                        cond,
                        then_branch,
                        else_branch.as_deref(),
                        *if_span,
                        scope,
                    );
                }
                _ => {
                    self.emit_error(
                        "invalid_top_level_expression",
                        *span,
                        "Only function calls (such as `connect(...)`) and compile-time `if` are allowed as top-level expressions in a module.",
                    );
                }
            },
        }
    }

    fn eval_for_range_header(
        &mut self,
        var: &Ident,
        iter: &Expr,
        scope: &Scope,
    ) -> Option<(neo_z3::IntExpr, neo_z3::BoolExpr)> {
        let range = match self.eval_expr(iter, scope, None) {
            MetaVal::Range(r) => r,
            MetaVal::Invalid => return None,
            other => {
                self.emit_error(
                    "type_mismatch",
                    iter.span(),
                    format!(
                        "`for` loop iterator must be a `Range` (e.g. `0..N`), got `{}`.",
                        other.kind_name()
                    ),
                );
                return None;
            }
        };
        let i_sym = self.ctx.fresh_int(&var.name);
        let lo = i_sym.ge(&range.start);
        let hi = if range.inclusive {
            i_sym.le(&range.end)
        } else {
            i_sym.lt(&range.end)
        };
        let guard = lo.and(&hi);
        let count = range
            .end
            .sub(&range.start)
            .add(&self.ctx.int_val(i64::from(range.inclusive)));
        self.loop_domains
            .insert(i_sym.clone(), (guard.clone(), count.simplify()));
        if !self.ide.is_suppressed() {
            let op = if range.inclusive { "..=" } else { ".." };
            self.record_hover(
                var.span,
                format!("{}: UInt", var.name),
                format!("loop variable in {}{op}{}", range.start, range.end),
            );
        }
        self.record_dot_target(var.span, &MetaVal::UInt(i_sym.clone()));
        Some((i_sym, guard))
    }

    fn check_module_block_body(&mut self, block: &BlockExpr, scope: &mut Scope) {
        for stmt in &block.stmts {
            self.check_module_stmt(stmt, scope);
        }
        if let Some(ref tail) = block.tail {
            match tail.as_ref() {
                Expr::If {
                    cond,
                    then_branch,
                    else_branch,
                    span,
                    ..
                } => {
                    self.check_module_if(cond, then_branch, else_branch.as_deref(), *span, scope);
                }
                _ => {
                    self.emit_error(
                        "trailing_expression_in_module_body",
                        tail.span(),
                        "A module-level block cannot have a trailing (return) expression.",
                    );
                }
            }
        }
    }

    fn check_module_branch_expr(&mut self, branch: &Expr, scope: &Scope) {
        let mut child = scope.child();
        let sinks_start = self.mod_ctx.sinks.len();
        let roots_start = self.mod_ctx.local_roots.len();
        match branch {
            Expr::Block(block) => self.check_module_block_body(block, &mut child),
            Expr::If {
                cond,
                then_branch,
                else_branch,
                span,
                ..
            } => {
                self.check_module_if(cond, then_branch, else_branch.as_deref(), *span, &child);
            }
            other => {
                self.emit_error(
                    "invalid_top_level_expression",
                    other.span(),
                    "Module-level `if` branch must be a `{ ... }` block or `else if`.",
                );
            }
        }
        let local_sinks = self.mod_ctx.drain_sinks_from(sinks_start);
        let local_roots: HashSet<AssignRoot> = self
            .mod_ctx
            .local_roots
            .split_off(roots_start)
            .into_iter()
            .collect();
        if let Some(mut tracker) = self.mod_ctx.assigns.take() {
            self.check_sinks_driven(local_sinks, &tracker);
            tracker.remove_roots(&local_roots);
            self.mod_ctx.assigns = Some(tracker);
        }
    }

    fn check_compile_time_if(
        &mut self,
        cond: &Expr,
        then_branch: &Expr,
        else_branch: Option<&Expr>,
        scope: &Scope,
        err_prefix: &str,
        mut check_branch: impl FnMut(&mut Self, &Expr),
    ) {
        let cond_bool = match self.eval_expr(cond, scope, None) {
            MetaVal::Bool(b) => b,
            MetaVal::Invalid => return,
            other => {
                self.emit_error(
                    "type_mismatch",
                    cond.span(),
                    format!("{err_prefix}, got `{}`.", other.kind_name()),
                );
                return;
            }
        };
        if let Some(v) = cond_bool.as_bool() {
            if v {
                check_branch(self, then_branch);
            } else if let Some(eb) = else_branch {
                check_branch(self, eb);
            }
            return;
        }
        self.with_path_guard(cond_bool.clone(), |this| {
            check_branch(this, then_branch);
        });
        if let Some(eb) = else_branch {
            self.with_path_guard(cond_bool.not(), |this| {
                check_branch(this, eb);
            });
        }
    }

    fn check_module_if(
        &mut self,
        cond: &Expr,
        then_branch: &Expr,
        else_branch: Option<&Expr>,
        _span: Span,
        scope: &Scope,
    ) {
        self.check_compile_time_if(
            cond,
            then_branch,
            else_branch,
            scope,
            "Module-level `if` condition must be a compile-time `Bool`",
            |this, branch| this.check_module_branch_expr(branch, scope),
        );
    }

    fn collect_loop_inner_vars(
        &self,
        i_sym: &neo_z3::IntExpr,
        paths: &[AssignPath],
    ) -> Vec<neo_z3::IntExpr> {
        let mut vars = vec![i_sym.clone()];
        for p in paths {
            for v in &p.bound_vars {
                if !self.active_loop_vars.contains(v) && !vars.contains(v) {
                    vars.push(v.clone());
                }
            }
        }
        vars
    }

    fn check_loop_self_conflicts(
        &mut self,
        var_name: &str,
        i1: &neo_z3::IntExpr,
        loop_assigns: &AssignTracker,
        loop_clog2_args: &[neo_z3::IntExpr],
        span: Span,
    ) {
        if loop_assigns.is_empty() {
            return;
        }
        let vars1 = self.collect_loop_inner_vars(i1, loop_assigns.assigned_paths());
        let vars2: Vec<neo_z3::IntExpr> = vars1
            .iter()
            .enumerate()
            .map(|(k, _)| {
                if k == 0 {
                    self.ctx.fresh_int(&format!("{var_name}'"))
                } else {
                    self.ctx.fresh_int(&format!("__loop_inner_{k}'"))
                }
            })
            .collect();
        let subs: Vec<(&neo_z3::IntExpr, &neo_z3::IntExpr)> =
            vars1.iter().zip(vars2.iter()).collect();
        let i2 = vars2[0].clone();

        let paths1: Vec<AssignPath> = loop_assigns.assigned_paths().to_vec();
        let paths2: Vec<AssignPath> = paths1.iter().map(|p| p.substitute(&subs)).collect();

        self.with_solver_scope(|this| {
            for arg in loop_clog2_args {
                this.clog2_with_axioms(arg);
                let arg2 = arg.substitute(&subs);
                this.clog2_with_axioms(&arg2);
            }
            this.solver.assert(&i1.lt(&i2));
            this.active_symbolic_params.push(SymbolicVar::Int {
                name: var_name.to_string(),
                expr: i1.clone(),
            });
            this.active_symbolic_params.push(SymbolicVar::Int {
                name: format!("{var_name}'"),
                expr: i2.clone(),
            });

            for (idx_b, b) in paths2.iter().enumerate() {
                let mut saw_unknown = false;
                let mut conflicted = false;
                for a in &paths1 {
                    match crate::assign::paths_disjoint(a, b, &this.solver) {
                        Validity::Valid => {}
                        Validity::Invalid => {
                            let cond =
                                crate::assign::paths_disjoint_failing_cond(a, b, &this.solver);
                            this.emit_error_with_opt_counterexample(
                                "multi_assignment",
                                span,
                                format!(
                                    "Signal `{}` may be assigned by multiple iterations of `for` loop.",
                                    paths1[idx_b].display_name()
                                ),
                                cond.as_ref(),
                            );
                            conflicted = true;
                            break;
                        }
                        Validity::Unknown => saw_unknown = true,
                    }
                }
                if !conflicted && saw_unknown {
                    this.emit_error(
                        "solver_unknown",
                        span,
                        format!(
                            "Z3 solver could not prove `{}` is disjoint across iterations of `for` loop.",
                            paths1[idx_b].display_name()
                        ),
                    );
                }
            }
        });
    }

    fn with_for_loop_scope<R>(
        &mut self,
        var: &Ident,
        iter: &Expr,
        span: Span,
        scope: &Scope,
        body_fn: impl FnOnce(&mut Self, &mut Scope) -> (AssignTracker, R),
    ) -> Option<ForLoopScopeResult<R>> {
        let (i1, iter_guard) = self.eval_for_range_header(var, iter, scope)?;
        let (assigns, extra, clog2_args) = self.with_solver_scope(|this| {
            let clog2_start = this.seen_clog2_args.len();
            this.solver.assert(&iter_guard);
            this.active_path_guards.push(iter_guard);
            this.active_loop_vars.push(i1.clone());
            this.active_symbolic_params.push(SymbolicVar::Int {
                name: var.name.clone(),
                expr: i1.clone(),
            });

            let mut child = scope.child();
            child.insert(var.name.clone(), MetaVal::UInt(i1.clone()), Some(var.span));

            let (tracker, extra) = body_fn(this, &mut child);

            let clog2_args = this.seen_clog2_args[clog2_start..].to_vec();
            this.active_loop_vars.pop();
            this.active_path_guards.pop();
            (tracker, extra, clog2_args)
        });
        self.check_loop_self_conflicts(&var.name, &i1, &assigns, &clog2_args, span);
        Some(ForLoopScopeResult {
            iter_var: i1,
            assigns,
            clog2_args,
            extra,
        })
    }

    fn check_module_for(
        &mut self,
        var: &Ident,
        iter: &Expr,
        body: &BlockExpr,
        span: Span,
        scope: &Scope,
    ) {
        let Some(res) = self.with_for_loop_scope(var, iter, span, scope, |this, child| {
            let outer_assigns = this.mod_ctx.assigns.take().unwrap_or_default();
            this.mod_ctx.assigns = Some(AssignTracker::new());

            let sinks_start = this.mod_ctx.sinks.len();
            let roots_start = this.mod_ctx.local_roots.len();

            this.check_module_block_body(body, child);

            let local_sinks = this.mod_ctx.drain_sinks_from(sinks_start);
            let local_roots: HashSet<AssignRoot> = this
                .mod_ctx
                .local_roots
                .split_off(roots_start)
                .into_iter()
                .collect();
            let mut tracker = this.mod_ctx.assigns.take().unwrap_or_default();
            this.check_sinks_driven(local_sinks, &tracker);
            tracker.remove_roots(&local_roots);
            (tracker, outer_assigns)
        }) else {
            return;
        };

        let mut merged = res.extra;
        self.merge_block_assigns(&res.assigns, span, &mut merged);
        self.mod_ctx.assigns = Some(merged);
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn check_logic_decl_stmt(
        &mut self,
        name: &Ident,
        timing: &TimingExpr,
        ty: Option<&Expr>,
        init: Option<&Expr>,
        span: Span,
        scope: &mut Scope,
        tracker: &mut AssignTracker,
        is_seq_local: bool,
    ) -> Option<(u32, LogicTy)> {
        if let Some(prev) = scope.get_local(&name.name) {
            let mut diag = Diagnostic::error(
                "duplicate_declaration",
                name.span,
                format!("Logic signal `{}` has already been declared in this scope.", name.name),
            );
            if let Some(ps) = prev.def_span {
                diag = diag.with_related(ps, "first declared here");
            }
            self.diagnostics.push(diag);
            return None;
        }

        let t = self.resolve_timing_expr(timing, scope);
        let lty = self.resolve_logic_type_opt(ty, scope);
        let sid = self.fresh_signal_id();
        let path = AssignPath::signal(sid, name.name.clone());
        self.register_local_root(&path.root);

        let mut val_info = LogicValInfo::assignable(lty.clone(), t.clone(), path.clone());
        self.mod_ctx
            .local_types
            .insert(path.root.clone(), lty.clone());
        if is_seq_local {
            self.mod_ctx.seq_locals.insert(path.root.clone());
        }
        val_info.is_seq_local = is_seq_local;
        if !self.ide.is_suppressed() {
            let ty_str = self.format_ty(&lty);
            let detail = self.format_logic_val_detail(&lty, &t);
            self.record_hover(name.span, format!("logic {}: {ty_str}", name.name), detail);
        }
        let meta_val = MetaVal::LogicVal(val_info.clone());
        if ty.is_none() {
            self.record_type_inlay_hint(name.span, &meta_val);
        }
        self.record_dot_target(name.span, &meta_val);
        scope.insert(name.name.clone(), meta_val, Some(name.span));

        if let Some(init_expr) = init {
            if is_seq_local
                && let Some(ref seq_clk) = self.logic_ctx.active_seq_clock
                && let Some(target_clk) = t.clock_domain()
                && !ClockDomain::compatible(seq_clk, target_clk)
            {
                let seq_clk_str = seq_clk.describe_clock();
                let target_clk_str = target_clk.describe_domain();
                self.emit_error(
                    "seq_block_clock_mismatch",
                    name.span,
                    format!(
                        "Cannot assign to `{}` in {target_clk_str} inside `seq` block clocked by {seq_clk_str}.",
                        name.name
                    ),
                );
            }
            let ((init_res, init_reads), ctrl_reads) = self.collect_ctrl_reads(|this| {
                this.collect_comb_reads(|this| this.eval_expr(init_expr, scope, Some(&lty)))
            });
            self.record_ctrl_edge(&path, &ctrl_reads);
            match init_res {
                MetaVal::LogicVal(rv) => {
                    self.check_logic_assignable(&rv.ty, &lty, init_expr.span());
                    // Note: Q9 — local `logic` inside `seq` is a combinational wire (no +1 delay).
                    self.check_timing_assignable(&t, &rv.timing, init_expr.span());
                    let guards = self.logic_ctx.active_guard_timings.clone();
                    for (guard_timing, guard_span) in &guards {
                        self.check_timing_assignable(&t, guard_timing, *guard_span);
                    }
                }
                MetaVal::Invalid => {}
                other => {
                    self.emit_error(
                        "type_mismatch",
                        init_expr.span(),
                        format!(
                            "Initializer for `{}` must be a logic value, got `{}`.",
                            name.name,
                            other.kind_name()
                        ),
                    );
                }
            }
            if !self.is_zero_width_ty(&lty) {
                self.record_comb_dep(path.clone(), init_reads, span);
            }
            self.check_and_record_comb_write(&path, span);
            self.record_module_assign(path, span, tracker);
        }

        Some((sid, lty))
    }

    fn check_single_assign(
        &mut self,
        expr: &Expr,
        scope: &mut Scope,
        tracker: &mut AssignTracker,
    ) {
        let Expr::Assign { lhs, rhs, span } = expr else {
            self.emit_error(
                "non_assignment_expression",
                expr.span(),
                "Expected an assignment expression `lhs = rhs` after `assign`.",
            );
            return;
        };

        let lhs_val = self.with_assign_lhs(true, |this| this.eval_expr(lhs, scope, None));

        let target = match lhs_val {
            MetaVal::LogicVal(lv) => lv,
            MetaVal::Invalid => {
                self.eval_expr(rhs, scope, None);
                return;
            }
            other => {
                self.emit_error(
                    "unassignable_target",
                    lhs.span(),
                    format!(
                        "Cannot assign to expression of kind `{}`.",
                        other.kind_name()
                    ),
                );
                self.eval_expr(rhs, scope, None);
                return;
            }
        };

        let Some(path) = target.assign_path.clone() else {
            self.emit_error(
                "unassignable_target",
                lhs.span(),
                "Target is not assignable (it may be an input or computed expression).",
            );
            self.eval_expr(rhs, scope, Some(&target.ty));
            return;
        };
        self.check_assign_target_kind(&path, false, false, lhs.span());

        let ((rhs_val, rhs_reads), ctrl_reads) = self.collect_ctrl_reads(|this| {
            this.collect_comb_reads(|this| this.eval_expr(rhs, scope, Some(&target.ty)))
        });
        self.record_ctrl_edge(&path, &ctrl_reads);
        match rhs_val {
            MetaVal::LogicVal(rv) => {
                self.check_logic_assignable(&rv.ty, &target.ty, rhs.span());
                self.check_timing_assignable(&target.timing, &rv.timing, rhs.span());
            }
            MetaVal::Invalid => {}
            other => {
                self.emit_error(
                    "type_mismatch",
                    rhs.span(),
                    format!(
                        "Assignment RHS must be a logic value, got `{}`.",
                        other.kind_name()
                    ),
                );
            }
        }

        if !self.is_zero_width_ty(&target.ty) {
            self.record_comb_dep(path.clone(), rhs_reads, *span);
        }
        self.record_module_assign(path, *span, tracker);
    }

    fn check_assign_block(
        &mut self,
        block: &BlockExpr,
        scope: &mut Scope,
        tracker: &mut AssignTracker,
    ) {
        scope.push_frame();
        let mut local_ids = Vec::new();
        let mut uninit_locals: Vec<(String, LogicTy, u32, Span)> = Vec::new();
        for stmt in &block.stmts {
            match stmt {
                Stmt::ExprStmt { expr, .. } => match expr {
                    Expr::If {
                        cond,
                        then_branch,
                        else_branch,
                        span,
                        ..
                    } => {
                        self.check_assign_if(
                            cond,
                            then_branch,
                            else_branch.as_deref(),
                            *span,
                            scope,
                            tracker,
                        );
                    }
                    _ => self.check_single_assign(expr, scope, tracker),
                },
                Stmt::For {
                    var,
                    iter,
                    body,
                    span,
                } => {
                    self.check_assign_for(var, iter, body, *span, scope, tracker);
                }
                Stmt::Let { name, expr, .. } => {
                    let v = self.eval_let_binding(expr, name, scope);
                    if let MetaVal::Timing(ref tv) = v {
                        self.record_trigger_name(tv, &name.name);
                    }
                    self.record_meta_val_hover(name.span, &name.name, &v);
                    self.record_type_inlay_hint(name.span, &v);
                    self.record_dot_target(name.span, &v);
                    scope.insert(name.name.clone(), v, Some(name.span));
                }
                Stmt::LogicDecl {
                    name,
                    timing,
                    ty,
                    init,
                    span,
                } => {
                    if let Some((sid, lty)) = self.check_logic_decl_stmt(
                        name,
                        timing,
                        ty.as_ref(),
                        init.as_ref(),
                        *span,
                        scope,
                        tracker,
                        false,
                    ) {
                        local_ids.push(sid);
                        if init.is_none() {
                            uninit_locals.push((name.name.clone(), lty, sid, name.span));
                        }
                    }
                }
                Stmt::RegDecl { span, .. } => {
                    self.emit_error(
                        "reg_in_block",
                        *span,
                        "Registers are declared at module level (`reg x(t + 1): T;`), not inside a block.",
                    );
                }
                Stmt::Comb { span, .. } | Stmt::Seq { span, .. } | Stmt::Assign { span, .. } => {
                    self.emit_error(
                        "nested_logic_block",
                        *span,
                        "Logic blocks cannot be nested inside an `assign` block.",
                    );
                }
                Stmt::ModInst { span, .. } => {
                    self.emit_error(
                        "invalid_statement",
                        *span,
                        "Module instantiation is not allowed inside an `assign` block.",
                    );
                }
            }
        }
        if let Some(ref tail) = block.tail {
            match tail.as_ref() {
                Expr::If {
                    cond,
                    then_branch,
                    else_branch,
                    span,
                    ..
                } => {
                    self.check_assign_if(
                        cond,
                        then_branch,
                        else_branch.as_deref(),
                        *span,
                        scope,
                        tracker,
                    );
                }
                _ => self.check_single_assign(tail, scope, tracker),
            }
        }
        for (lname, lty, sid, lspan) in uninit_locals {
            let root = AssignRoot::Signal {
                id: sid,
                name: lname.clone(),
            };
            self.require_coverage(&lty, root, tracker, lspan, "undriven_logic");
        }
        if !local_ids.is_empty() {
            let id_set: HashSet<u32> = local_ids.into_iter().collect();
            tracker.remove_signal_roots(&id_set);
        }
        scope.pop_frame();
    }

    fn check_assign_branch_expr(
        &mut self,
        branch: &Expr,
        scope: &Scope,
        tracker: &mut AssignTracker,
    ) {
        let mut child = scope.child();
        match branch {
            Expr::Block(block) => self.check_assign_block(block, &mut child, tracker),
            Expr::If {
                cond,
                then_branch,
                else_branch,
                span,
                ..
            } => {
                self.check_assign_if(
                    cond,
                    then_branch,
                    else_branch.as_deref(),
                    *span,
                    &child,
                    tracker,
                );
            }
            other => self.check_single_assign(other, &mut child, tracker),
        }
    }

    fn check_assign_if(
        &mut self,
        cond: &Expr,
        then_branch: &Expr,
        else_branch: Option<&Expr>,
        _span: Span,
        scope: &Scope,
        tracker: &mut AssignTracker,
    ) {
        self.check_compile_time_if(
            cond,
            then_branch,
            else_branch,
            scope,
            "`if` inside an `assign` block requires a compile-time `Bool`",
            |this, branch| this.check_assign_branch_expr(branch, scope, tracker),
        );
    }

    fn check_assign_for(
        &mut self,
        var: &Ident,
        iter: &Expr,
        body: &BlockExpr,
        span: Span,
        scope: &Scope,
        outer_tracker: &mut AssignTracker,
    ) {
        let Some(res) = self.with_for_loop_scope(var, iter, span, scope, |this, child| {
            let mut local_tracker = AssignTracker::new();
            this.check_assign_block(body, child, &mut local_tracker);
            (local_tracker, ())
        }) else {
            return;
        };
        self.merge_block_assigns(&res.assigns, span, outer_tracker);
    }

    fn report_assign_outcome(
        &mut self,
        outcome: AssignOutcome,
        path: &AssignPath,
        tracker: &AssignTracker,
        span: Span,
    ) {
        match outcome {
            AssignOutcome::Ok => {}
            AssignOutcome::Conflict => {
                let cond = tracker.conflict_condition(path, &self.solver);
                self.emit_error_with_opt_counterexample(
                    "multi_assignment",
                    span,
                    format!(
                        "Signal `{}` may have already been assigned.",
                        path.display_name()
                    ),
                    cond.as_ref(),
                );
            }
            AssignOutcome::SolverUnknown => {
                self.emit_error(
                    "solver_unknown",
                    span,
                    format!(
                        "Z3 solver could not prove `{}` is disjoint from prior assignments.",
                        path.display_name()
                    ),
                );
            }
        }
    }

    fn record_module_assign(
        &mut self,
        path: AssignPath,
        span: Span,
        tracker: &mut AssignTracker,
    ) {
        let path = self.stamp_path(&path);
        let outcome = tracker.record(path.clone(), &self.solver);
        self.report_assign_outcome(outcome, &path, tracker, span);
    }

    fn merge_block_assigns(
        &mut self,
        block_assigns: &AssignTracker,
        span: Span,
        outer: &mut AssignTracker,
    ) {
        // Check each path written by this block against prior module-level assignments (`outer`)
        // without flagging mutually-exclusive branch paths from the same block against each other.
        for path in block_assigns.assigned_paths() {
            let outcome = outer.check_conflict(path, &self.solver);
            self.report_assign_outcome(outcome, path, outer, span);
        }
        for path in block_assigns.assigned_paths() {
            outer.insert_unchecked(path.clone(), &self.solver);
        }
    }

    /// Records a hardware value read for `comb` read-before-write tracking and `LogicFn` external
    /// capture tracking.
    pub(crate) fn record_hardware_read(&mut self, lv: &LogicValInfo, span: Span) {
        if let Some(path) = lv.effective_path() {
            let is_union = crate::regs::ty_can_carry_tag(&lv.ty);
            self.record_ctrl_read(crate::types::CtrlRead {
                fields: path.fields(),
                root: path.root.clone(),
                guarded: false,
                is_union,
            });
            self.record_hardware_read_parts(path, lv.assign_path.is_some(), &lv.timing, span);
        }
    }

    pub(crate) fn collect_comb_reads<R>(&mut self, f: impl FnOnce(&mut Self) -> R) -> (R, Vec<AssignPath>) {
        let prev = self.logic_ctx.comb_read_sink.replace(Vec::new());
        let res = f(self);
        let reads = self.logic_ctx.comb_read_sink.take().unwrap_or_default();
        self.logic_ctx.comb_read_sink = prev;
        (res, reads)
    }

    fn is_zero_width_ty(&mut self, ty: &LogicTy) -> bool {
        if let LogicTy::Bits(w) | LogicTy::Int(w) = ty
            && let Some(cw) = w.as_i64()
        {
            return cw == 0;
        }
        if let Some(w) = self.compute_bit_width_silent(ty) {
            let zero = self.ctx.int_val(0);
            self.solver.check_int_eq(&w, &zero) == Validity::Valid
        } else {
            false
        }
    }

    pub(crate) fn record_comb_dep(&mut self, dst: AssignPath, srcs: Vec<AssignPath>, span: Span) {
        let has_guards = self
            .logic_ctx
            .active_guard_reads
            .iter()
            .any(|gr| !gr.is_empty());
        if srcs.is_empty() && !has_guards {
            return;
        }
        let guard = self.current_path_guard();
        let loop_vars = &self.active_loop_vars;
        let stamp = |p: &AssignPath| {
            if guard.is_none() && loop_vars.is_empty() {
                p.clone()
            } else {
                p.with_context(guard.as_ref(), loop_vars)
            }
        };
        let mut seen: HashSet<&AssignPath> = HashSet::new();
        let mut deduped: Vec<AssignPath> = Vec::new();
        for s in srcs
            .iter()
            .chain(self.logic_ctx.active_guard_reads.iter().flatten())
        {
            if seen.insert(s) {
                deduped.push(stamp(s));
            }
        }
        if !deduped.is_empty() {
            let dst = stamp(&dst);
            self.mod_ctx.comb_edges.push(ModuleCombEdge {
                dst,
                srcs: deduped,
                span,
            });
        }
    }

    fn check_module_comb_cycles(
        &mut self,
        decl_id: DeclId,
        is_top: bool,
        edges: &[ModuleCombEdge],
        root_loop_vars: &HashMap<AssignRoot, Vec<neo_z3::IntExpr>>,
        port_inputs: &[(String, AssignRoot)],
        port_outputs: &[(String, AssignRoot)],
    ) {
        if edges.is_empty() {
            if !is_top {
                self.module_comb_feedthroughs.insert(decl_id, Vec::new());
            }
            return;
        }

        let mut root_to_edges: HashMap<&AssignRoot, Vec<usize>> = HashMap::new();
        for (idx, edge) in edges.iter().enumerate() {
            root_to_edges.entry(&edge.dst.root).or_default().push(idx);
        }

        // Each directed dependency edge `i -> j` optionally carries per-shared-loop-level
        // `(can_lt, can_eq, can_gt)` relations between consumer `i`'s loop var and producer `j`'s.
        type LoopRels = Vec<(bool, bool, bool)>;
        type EdgeRel = Option<LoopRels>;
        let mut adj: Vec<Vec<(usize, EdgeRel)>> = vec![Vec::new(); edges.len()];
        let mut adj_index: Vec<HashMap<usize, usize>> = vec![HashMap::new(); edges.len()];

        for (i, edge) in edges.iter().enumerate() {
            for src in &edge.srcs {
                let Some(cand_dsts) = root_to_edges.get(&src.root) else {
                    continue;
                };
                for &j in cand_dsts {
                    if let Some(&edge_pos) = adj_index[i].get(&j) {
                        match &adj[i][edge_pos].1 {
                            None => continue,
                            Some(rels) if rels.iter().all(|&(lt, eq, gt)| lt && eq && gt) => {
                                continue;
                            }
                            Some(_) => {}
                        }
                    }
                    let shared_len = edge
                        .dst
                        .bound_vars
                        .iter()
                        .zip(edges[j].dst.bound_vars.iter())
                        .take_while(|(a, b)| a == b)
                        .count();

                    let (overlaps, rel): (bool, EdgeRel) = if shared_len == 0 {
                        let ov = crate::assign::paths_disjoint(src, &edges[j].dst, &self.solver)
                            != Validity::Valid;
                        (ov, None)
                    } else {
                        let shared_vars = &edge.dst.bound_vars[..shared_len];
                        let fresh_vars: Vec<neo_z3::IntExpr> = (0..shared_len)
                            .map(|k| self.ctx.fresh_int(&format!("__cyc_{k}")))
                            .collect();
                        let subs: Vec<(&neo_z3::IntExpr, &neo_z3::IntExpr)> =
                            shared_vars.iter().zip(fresh_vars.iter()).collect();
                        let mut dst2 = edges[j].dst.substitute(&subs);
                        // If `src.root` was declared inside a shared `for` loop, each iteration
                        // owns a distinct hardware signal/instance, so `src` and `dst2` can only
                        // refer to the same wire when those owning loop indices are equal.
                        let mut owner_eq: Option<neo_z3::BoolExpr> = None;
                        if let Some(owner_vars) = root_loop_vars.get(&src.root) {
                            for k in 0..shared_len {
                                if owner_vars.contains(&shared_vars[k]) {
                                    let eq = shared_vars[k].eq(&fresh_vars[k]);
                                    owner_eq = Some(match owner_eq {
                                        Some(acc) => acc.and(&eq),
                                        None => eq,
                                    });
                                }
                            }
                        }
                        if let Some(ref eq) = owner_eq {
                            dst2.guard = Some(match dst2.guard {
                                Some(g) => g.and(eq),
                                None => eq.clone(),
                            });
                        }
                        let ov = crate::assign::paths_disjoint(src, &dst2, &self.solver)
                            != Validity::Valid;
                        if !ov {
                            (false, None)
                        } else {
                            let ov_cond = paths_overlap_cond(src, &dst2, &self.ctx);
                            let mut level_rels = Vec::with_capacity(shared_len);
                            for k in 0..shared_len {
                                let v1 = &shared_vars[k];
                                let v2 = &fresh_vars[k];
                                let can_lt = self.solver.check_implies(&ov_cond, &v1.ge(v2))
                                    != Validity::Valid;
                                let can_eq = self.solver.check_implies(&ov_cond, &v1.neq(v2))
                                    != Validity::Valid;
                                let can_gt = self.solver.check_implies(&ov_cond, &v1.le(v2))
                                    != Validity::Valid;
                                level_rels.push((can_lt, can_eq, can_gt));
                            }
                            (true, Some(level_rels))
                        }
                    };

                    if overlaps {
                        if let Some(&edge_pos) = adj_index[i].get(&j) {
                            // Merge relations if multiple `srcs` of edge `i` hit `j`.
                            let existing = &mut adj[i][edge_pos];
                            existing.1 = match (existing.1.take(), rel) {
                                (Some(mut r1), Some(r2)) if r1.len() == r2.len() => {
                                    for (a, b) in r1.iter_mut().zip(r2.iter()) {
                                        a.0 |= b.0;
                                        a.1 |= b.1;
                                        a.2 |= b.2;
                                    }
                                    Some(r1)
                                }
                                _ => None,
                            };
                        } else {
                            let edge_pos = adj[i].len();
                            adj_index[i].insert(j, edge_pos);
                            adj[i].push((j, rel));
                        }
                    }
                }
            }
        }

        // Compute Tarjan SCCs on `adj` and check each non-trivial SCC for lexicographic
        // loop-index monotonicity; any SCC that cannot be ranked is a combinational cycle.
        let sccs = tarjan_sccs(edges.len(), &adj);
        let mut found_cycle = false;
        for scc in &sccs {
            let scc_set: HashSet<usize> = scc.iter().copied().collect();
            let mut intra_edges: Vec<(usize, usize, &EdgeRel)> = Vec::new();
            for &u in scc {
                for (v, rel) in &adj[u] {
                    if scc_set.contains(v) {
                        intra_edges.push((u, *v, rel));
                    }
                }
            }
            if intra_edges.is_empty() {
                continue;
            }

            // Determine common loop-var prefix length across all nodes in the SCC.
            let first_vars = &edges[scc[0]].dst.bound_vars;
            let common_depth = scc.iter().skip(1).fold(first_vars.len(), |acc, &n| {
                first_vars[..acc]
                    .iter()
                    .zip(edges[n].dst.bound_vars.iter())
                    .take_while(|(a, b)| a == b)
                    .count()
            });

            let all_have_rel = common_depth > 0
                && intra_edges
                    .iter()
                    .all(|(_, _, r)| r.as_ref().is_some_and(|v| v.len() >= common_depth));

            let mut proven_acyclic = false;
            if all_have_rel {
                let mut active: Vec<(usize, usize, &LoopRels)> = intra_edges
                    .iter()
                    .map(|(u, v, r)| (*u, *v, r.as_ref().unwrap()))
                    .collect();
                for level in 0..common_depth {
                    let all_le = active.iter().all(|(_, _, r)| !r[level].2);
                    let all_ge = active.iter().all(|(_, _, r)| !r[level].0);
                    if !all_le && !all_ge {
                        break;
                    }
                    active.retain(|(_, _, r)| r[level].1);
                    if !subgraph_has_cycle(scc, &active) {
                        proven_acyclic = true;
                        break;
                    }
                }
            }

            if !proven_acyclic {
                let mut names: Vec<String> = Vec::new();
                for &n in scc {
                    let name = edges[n].dst.display_name();
                    if !names.contains(&name) {
                        names.push(name);
                    }
                }
                if let Some(first) = names.first().cloned() {
                    names.push(first);
                }
                self.emit_error(
                    "combinational_loop",
                    edges[scc[0]].span,
                    format!(
                        "Combinational loop detected involving signal(s): {}.",
                        names.join(" -> ")
                    ),
                );
                found_cycle = true;
                break;
            }
        }

        if found_cycle || is_top {
            return;
        }

        // Compute module-level output -> input combinational feedthroughs for parent modules.
        let input_map: HashMap<&AssignRoot, &str> = port_inputs
            .iter()
            .map(|(k, r)| (r, k.as_str()))
            .collect();
        let mut feedthroughs: Vec<(String, String)> = Vec::new();
        for (out_key, out_root) in port_outputs {
            let Some(start_edges) = root_to_edges.get(out_root) else {
                continue;
            };
            let mut visited = vec![false; edges.len()];
            let mut queue = VecDeque::new();
            for &e in start_edges {
                if !visited[e] {
                    visited[e] = true;
                    queue.push_back(e);
                }
            }
            let mut reached_inputs: HashSet<&str> = HashSet::new();
            while let Some(u) = queue.pop_front() {
                for src in &edges[u].srcs {
                    if let Some(&in_key) = input_map.get(&src.root) {
                        reached_inputs.insert(in_key);
                    }
                }
                for &(v, _) in &adj[u] {
                    if !visited[v] {
                        visited[v] = true;
                        queue.push_back(v);
                    }
                }
            }
            let mut sorted_inputs: Vec<&str> = reached_inputs.into_iter().collect();
            sorted_inputs.sort_unstable();
            for in_key in sorted_inputs {
                feedthroughs.push((out_key.clone(), in_key.to_string()));
            }
        }
        self.module_comb_feedthroughs.insert(decl_id, feedthroughs);
    }

    pub(crate) fn record_hardware_read_parts(
        &mut self,
        path: &AssignPath,
        is_assignable: bool,
        timing: &TimingVal,
        span: Span,
    ) {
        if is_assignable {
            self.record_comb_read(path);
        }
        if let Some(ref mut sink) = self.logic_ctx.comb_read_sink {
            sink.push(path.clone());
        }
        if let Some(ref mut cap) = self.logic_ctx.active_logic_fn_capture
            && is_external_to_logic_fn(path, cap.min_local_sid)
        {
            cap.reads.push(crate::types::ExternalReadInfo {
                path: path.clone(),
                is_assignable,
                timing: timing.clone(),
                span,
            });
        }
    }

    /// Replays external reads captured by a `LogicFn` at a call site:
    /// - propagates `comb` read-before-write tracking,
    /// - forwards to any enclosing `LogicFn` capture,
    /// - enforces `seq` block clock-domain compatibility on captured reads.
    pub(crate) fn replay_logic_fn_external_reads(
        &mut self,
        reads: &[crate::types::ExternalReadInfo],
        target_timing: Option<&TimingVal>,
        call_span: Span,
    ) {
        for r in reads {
            self.record_ctrl_read(crate::types::CtrlRead {
                fields: r.path.fields(),
                root: r.path.root.clone(),
                guarded: false,
                is_union: false,
            });
            if r.is_assignable {
                self.record_comb_read(&r.path);
            }
            if let Some(ref mut sink) = self.logic_ctx.comb_read_sink {
                sink.push(r.path.clone());
            }
            if let Some(ref mut cap) = self.logic_ctx.active_logic_fn_capture
                && is_external_to_logic_fn(&r.path, cap.min_local_sid)
            {
                cap.reads.push(r.clone());
            }
            if let Some(ref seq_clk) = self.logic_ctx.active_seq_clock
                && let Some(read_clk) = r.timing.clock_domain()
                && !ClockDomain::readable_in(seq_clk, read_clk)
            {
                let seq_clk_str = seq_clk.describe_clock();
                let read_clk_str = read_clk.describe_domain();
                self.emit_error(
                    "clock_domain_mismatch",
                    call_span,
                    format!(
                        "Logic function reads `{}` in {read_clk_str} inside `seq` block clocked by {seq_clk_str}.",
                        r.path.display_name()
                    ),
                );
            } else if let Some(tt) = target_timing
                && let (Some(tc), Some(rc)) = (tt.clock_domain(), r.timing.clock_domain())
                && !ClockDomain::readable_in(tc, rc)
            {
                let tc_str = tc.describe_domain();
                let rc_str = rc.describe_domain();
                self.emit_error(
                    "clock_domain_mismatch",
                    call_span,
                    format!(
                        "Logic function reads `{}` in {rc_str}, which is incompatible with target in {tc_str}.",
                        r.path.display_name()
                    ),
                );
            }
        }
    }

    /// Records a read of an assignable hardware location inside an active `comb` block
    /// unless that location was already written earlier along the current execution path.
    pub(crate) fn record_comb_read(&mut self, path: &AssignPath) {
        if self.logic_ctx.active_comb_reads.is_none() {
            return;
        }
        let stamped = self.stamp_path(path);
        let Some(ref mut stack) = self.logic_ctx.active_comb_reads else {
            return;
        };
        stack.record_read(stamped, &self.ctx, &self.solver);
    }

    /// Checks whether writing `path` in an active `comb` block violates read-before-write
    /// ordering, and records `path` as written along the current execution path.
    pub(crate) fn check_and_record_comb_write(&mut self, path: &AssignPath, span: Span) {
        if self.logic_ctx.active_comb_reads.is_none() {
            return;
        }
        let stamped = self.stamp_path(path);
        let Some(ref stack) = self.logic_ctx.active_comb_reads else {
            return;
        };
        let conflict = stack.has_rbw_conflict(&stamped, &self.solver);
        if conflict {
            self.emit_error(
                "comb_read_before_write",
                span,
                format!(
                    "Signal `{}` is read before being written in the same `comb` block.",
                    stamped.display_name()
                ),
            );
        }
        if let Some(ref mut stack) = self.logic_ctx.active_comb_reads {
            stack.record_write(stamped, &self.solver);
        }
    }

    fn with_expr_depth(
        &mut self,
        span: Span,
        f: impl FnOnce(&mut Self) -> AssignTracker,
    ) -> AssignTracker {
        if self.expr_depth >= MAX_EXPR_DEPTH {
            self.emit_error(
                "max_expression_depth_exceeded",
                span,
                format!(
                    "Expression nesting depth exceeded maximum limit of {MAX_EXPR_DEPTH}."
                ),
            );
            return AssignTracker::new();
        }
        self.expr_depth += 1;
        let res = f(self);
        self.expr_depth -= 1;
        res
    }

    /// Recursively checks expressions inside `comb` / `seq` blocks and returns the set of
    /// assigned targets produced by this expression.
    pub(crate) fn check_logic_block_expr(
        &mut self,
        expr: &Expr,
        scope: &Scope,
        mode: LogicMode,
        ret: Option<&LogicValInfo>,
    ) -> AssignTracker {
        self.with_expr_depth(expr.span(), |this| {
            this.check_logic_block_expr_inner(expr, scope, mode, ret)
        })
    }

    fn check_logic_block_expr_inner(
        &mut self,
        expr: &Expr,
        scope: &Scope,
        mode: LogicMode,
        ret: Option<&LogicValInfo>,
    ) -> AssignTracker {
        if let Some((kind, args, span)) = expr.property_call() {
            if mode != LogicMode::Seq || ret.is_some() {
                self.emit_error(
                    "invalid_property",
                    span,
                    format!("`{kind}` must be a statement in `seq`."),
                );
            }
            if let [condition, Expr::BitString { .. }] = args {
                let ty = LogicTy::Bits(self.ctx.int_val(1));
                if let Some(v) = self.expect_logic_val_arg(condition, scope, Some(&ty)) {
                    self.check_logic_assignable(&v.ty, &ty, condition.span());
                }
            } else {
                self.emit_error(
                    "invalid_property",
                    span,
                    format!("Expected `{kind}(condition, \"message\")`."),
                );
            }
            return AssignTracker::new();
        }
        if let Some((base, args, name)) = expr.array_write() {
            if mode != LogicMode::Seq || ret.is_some() {
                self.emit_error(
                    "invalid_write",
                    name,
                    "`write` is a statement for register arrays inside `seq`.",
                );
                return AssignTracker::new();
            }
            if !self.check_arg_count(2, args.len(), expr.span()) {
                return AssignTracker::new();
            }
            let MetaVal::LogicVal(mut target) =
                self.with_assign_lhs(true, |this| this.eval_expr(base, scope, None))
            else {
                self.emit_error(
                    "invalid_write",
                    base.span(),
                    "Expected a writable register array.",
                );
                return AssignTracker::new();
            };
            let (LogicTy::Array { elem, len }, Some(path)) = (&target.ty, &mut target.assign_path)
            else {
                self.emit_error(
                    "invalid_write",
                    base.span(),
                    "Expected a writable register array.",
                );
                return AssignTracker::new();
            };
            if !self.is_register_root(&path.root) {
                self.emit_error(
                    "invalid_write",
                    base.span(),
                    "Only a register array can have a write port.",
                );
                return AssignTracker::new();
            }
            if let (Some(clk), Some(dst)) = (
                &self.logic_ctx.active_seq_clock,
                target.timing.clock_domain(),
            ) && !ClockDomain::compatible(clk, dst)
            {
                self.emit_error(
                    "seq_block_clock_mismatch",
                    base.span(),
                    "Write port and register array use different clocks.",
                );
            }
            if !self.require_valid(
                &len.ge(&self.ctx.int_val(1)),
                name,
                "argument_invariant_error",
                || "`write` requires a nonempty array.".to_string(),
            ) {
                return AssignTracker::new();
            }
            let Some(addr) = self.dynamic_address(&args[0], scope, len, "write") else {
                return AssignTracker::new();
            };
            self.record_hover(
                name,
                "write(idx, value)",
                "Decoded register write. Other entries hold.",
            );
            // Claim the entire port for conflict checking, but check the payload as one element.
            path.span = Some(name);
            target.ty = (**elem).clone();
            return self.with_guard(Some((addr.timing, args[0].span())), None, |this| {
                this.check_logic_block_expr(&args[1], scope, mode, Some(&target))
            });
        }
        match expr {
            Expr::Error(_) => AssignTracker::new(),

            Expr::Paren { expr, .. } => self.check_logic_block_expr(expr, scope, mode, ret),

            Expr::Assign { lhs, rhs, span } => {
                if ret.is_some() {
                    self.emit_error(
                        "unexpected_assignment",
                        *span,
                        "Assignment expression cannot be used where a value is expected.",
                    );
                    return AssignTracker::new();
                }
                let lhs_val = self.with_assign_lhs(true, |this| this.eval_expr(lhs, scope, None));

                let mut target = match lhs_val {
                    MetaVal::LogicVal(lv) => lv,
                    MetaVal::Invalid => {
                        self.eval_expr(rhs, scope, None);
                        return AssignTracker::new();
                    }
                    other => {
                        self.emit_error(
                            "unassignable_target",
                            lhs.span(),
                            format!(
                                "Cannot assign to expression of kind `{}`.",
                                other.kind_name()
                            ),
                        );
                        self.eval_expr(rhs, scope, None);
                        return AssignTracker::new();
                    }
                };
                if target.assign_path.is_none() {
                    self.emit_error(
                        "unassignable_target",
                        lhs.span(),
                        "Target is not assignable (it may be an input or computed expression).",
                    );
                    self.eval_expr(rhs, scope, Some(&target.ty));
                    return AssignTracker::new();
                }
                if let Some(ref p) = target.assign_path {
                    // A logic function's assignments to outer signals are checked at its calls.
                    let external_in_fn = self
                        .logic_ctx
                        .active_logic_fn_capture
                        .as_ref()
                        .is_some_and(|cap| is_external_to_logic_fn(p, cap.min_local_sid));
                    if !external_in_fn {
                        self.check_assign_target_kind(
                            p,
                            target.is_seq_local,
                            mode == LogicMode::Seq,
                            lhs.span(),
                        );
                    }
                }
                if mode == LogicMode::Seq
                    && let Some(ref seq_clk) = self.logic_ctx.active_seq_clock
                    && let Some(target_clk) = target.timing.clock_domain()
                    && !ClockDomain::compatible(seq_clk, target_clk)
                {
                    let seq_clk_str = seq_clk.describe_clock();
                    let target_clk_str = target_clk.describe_domain();
                    let target_name = target
                        .assign_path
                        .as_ref()
                        .map_or_else(|| "<target>".to_string(), AssignPath::display_name);
                    self.emit_error(
                        "seq_block_clock_mismatch",
                        lhs.span(),
                        format!(
                            "Cannot assign to `{target_name}` in {target_clk_str} inside `seq` block clocked by {seq_clk_str}."
                        ),
                    );
                    target.timing = target.timing.with_clock(ClockDomain::Any);
                }
                if let Some(ref mut p) = target.assign_path {
                    p.span = Some(lhs.span());
                }
                self.check_logic_block_expr(rhs, scope, mode, Some(&target))
            }

            Expr::Block(block) => self.check_logic_block(block, scope, mode, ret),

            Expr::If {
                cond,
                then_branch,
                else_branch,
                else_span,
                span,
            } => self.check_logic_if_chain(
                cond,
                then_branch,
                else_branch.as_deref(),
                *else_span,
                *span,
                scope,
                mode,
                ret,
            ),

            Expr::Case {
                scrutinee,
                arms,
                span,
            } => {
                let scrutinee_opt = self.resolve_case_scrutinee(scrutinee, scope, true);
                let (scrutinee_ty, guard_timing, guard_reads) = match scrutinee_opt {
                    Some((sv, reads)) => (
                        Some(sv.ty),
                        Some((sv.timing, scrutinee.span())),
                        Some(reads),
                    ),
                    None => (None, None, None),
                };

                let mut case_state = CaseCheckState::default();
                let branch_groups = self.with_guard(guard_timing, guard_reads, |this| {
                    let has_comb = this.logic_ctx.active_comb_reads.is_some();
                    let mut branch_reads: Vec<CombReadState> = if has_comb {
                        Vec::with_capacity(arms.len())
                    } else {
                        Vec::new()
                    };
                    let mut groups = Vec::with_capacity(arms.len());

                    for (arm_idx, arm) in arms.iter().enumerate() {
                        if let Some(ref mut stack) = this.logic_ctx.active_comb_reads {
                            stack.push_layer();
                        }
                        let pat_guard = this.check_case_arm_pattern(
                            arm_idx,
                            arms.len(),
                            &arm.pattern,
                            scrutinee_ty.as_ref(),
                            scope,
                            &mut case_state,
                        );
                        let arm_assigns = this.with_guard(pat_guard, None, |this| {
                            this.check_logic_block_expr(&arm.body, scope, mode, ret)
                        });
                        groups.push(BranchAssigns {
                            kind_label: "`case` arm",
                            other_noun: "arm",
                            span: arm.pattern.span(),
                            assigns: arm_assigns,
                        });
                        if let Some(ref mut stack) = this.logic_ctx.active_comb_reads {
                            branch_reads.push(stack.pop_layer());
                        }
                    }

                    if let Some(ref mut stack) = this.logic_ctx.active_comb_reads {
                        let exhaustive = !branch_reads.is_empty();
                        stack.merge_branches(branch_reads, exhaustive, &this.ctx, &this.solver);
                    }
                    groups
                });

                if let Some(ref sty) = scrutinee_ty {
                    self.check_case_exhaustiveness(sty, &case_state, *span);
                }

                self.merge_branch_assignments(mode, branch_groups)
            }

            Expr::Match {
                scrutinee,
                arms,
                span,
            } => {
                let Some((scrutinee_val, variants, scr_reads)) =
                    self.resolve_match_scrutinee(scrutinee, scope, true)
                else {
                    return AssignTracker::new();
                };

                let mut covered = HashSet::new();
                let mut has_wildcard = false;
                let branch_groups = self.with_guard(
                    Some((scrutinee_val.timing.clone(), scrutinee.span())),
                    Some(scr_reads),
                    |this| {
                        let has_comb = this.logic_ctx.active_comb_reads.is_some();
                        let mut branch_reads: Vec<CombReadState> = if has_comb {
                            Vec::with_capacity(arms.len())
                        } else {
                            Vec::new()
                        };
                        let mut groups = Vec::with_capacity(arms.len());

                        for arm in arms {
                            if let Some(ref mut stack) = this.logic_ctx.active_comb_reads {
                                stack.push_layer();
                            }
                            let arm_scope = this.bind_match_pattern(
                                &arm.pattern,
                                &variants,
                                &scrutinee_val,
                                scope,
                                &mut covered,
                                &mut has_wildcard,
                            );
                            let arm_assigns = this.check_logic_block_expr(
                                &arm.body,
                                &arm_scope,
                                mode,
                                ret,
                            );
                            groups.push(BranchAssigns {
                                kind_label: "`match` arm",
                                other_noun: "arm",
                                span: arm.pattern.span(),
                                assigns: arm_assigns,
                            });
                            if let Some(ref mut stack) = this.logic_ctx.active_comb_reads {
                                branch_reads.push(stack.pop_layer());
                            }
                        }

                        if let Some(ref mut stack) = this.logic_ctx.active_comb_reads {
                            let exhaustive = !branch_reads.is_empty();
                            stack.merge_branches(
                                branch_reads,
                                exhaustive,
                                &this.ctx,
                                &this.solver,
                            );
                        }
                        groups
                    },
                );

                self.check_match_exhaustiveness(&variants, &covered, has_wildcard, *span);
                self.merge_branch_assignments(mode, branch_groups)
            }

            Expr::LogicCall { callee, args, span } => {
                let mut tracker = AssignTracker::new();
                let ((info_opt, mut call_reads), mut ctrl_reads) = self.collect_ctrl_reads(|this| {
                    this.collect_comb_reads(|this| {
                        this.validate_logic_call_args(callee, args, *span, scope)
                    })
                });
                let Some(info) = info_opt else {
                    if let Some(r) = ret
                        && let Some(ref p) = r.assign_path
                    {
                        self.check_and_record_comb_write(p, *span);
                        tracker.insert_unchecked(self.stamp_path(p), &self.solver);
                    }
                    return tracker;
                };

                let ((), replayed) = self.collect_ctrl_reads(|this| {
                    this.replay_logic_fn_external_reads(
                        &info.external_reads,
                        ret.map(|r| &r.timing).or_else(|| info.output.as_ref().map(|o| &o.timing)),
                        *span,
                    );
                });
                ctrl_reads.extend(replayed);
                if let Some(r) = ret
                    && let Some(ref p) = r.assign_path
                {
                    self.record_ctrl_edge(p, &ctrl_reads);
                }
                for ext_path in &info.external_assigns {
                    self.record_ctrl_edge(ext_path, &ctrl_reads);
                }
                for r in &info.external_reads {
                    call_reads.push(r.path.clone());
                }

                for ext in &info.external_assign_timings {
                    self.check_assign_target_kind(
                        &ext.path,
                        ext.target_is_seq_local,
                        mode == LogicMode::Seq,
                        *span,
                    );
                }
                for ext_path in &info.external_assigns {
                    let stamped_ext = self.stamp_path(ext_path).with_span(*span);
                    if mode == LogicMode::Comb {
                        self.record_comb_dep(stamped_ext.clone(), call_reads.clone(), *span);
                    }
                    self.check_and_record_comb_write(&stamped_ext, *span);
                    tracker.insert_unchecked(stamped_ext, &self.solver);
                }

                // Check timing & clock domain of every external assignment performed by the
                // logic function, applying `+1` cycle shift when invoked inside `seq`.
                let guards = self.logic_ctx.active_guard_timings.clone();
                for rec in &info.external_assign_timings {
                    if let Some(ref mut cap) = self.logic_ctx.active_logic_fn_capture
                        && is_external_to_logic_fn(&rec.path, cap.min_local_sid)
                    {
                        cap.assigns.push(rec.clone());
                        for (gt, gs) in &guards {
                            cap.assigns.push(ExternalAssignTiming {
                                path: rec.path.clone(),
                                target_timing: rec.target_timing.clone(),
                                target_is_seq_local: rec.target_is_seq_local,
                                source_timing: gt.clone(),
                                span: *gs,
                            });
                        }
                        continue;
                    }

                    let mut target_timing = rec.target_timing.clone();
                    let mut source_timing = rec.source_timing.clone();
                    if mode == LogicMode::Seq
                        && let Some(seq_clk) = self.logic_ctx.active_seq_clock.clone()
                    {
                        if let Some(target_clk) = target_timing.clock_domain()
                            && !ClockDomain::compatible(&seq_clk, target_clk)
                        {
                            let seq_clk_str = seq_clk.describe_clock();
                            let target_clk_str = target_clk.describe_domain();
                            self.emit_error(
                                "seq_block_clock_mismatch",
                                *span,
                                format!(
                                    "Cannot assign to `{}` in {target_clk_str} inside `seq` block clocked by {seq_clk_str}.",
                                    rec.path.display_name()
                                ),
                            );
                            target_timing = target_timing.with_clock(ClockDomain::Any);
                        }
                        if let Some(src_clk) = source_timing.clock_domain()
                            && !ClockDomain::readable_in(&seq_clk, src_clk)
                        {
                            let seq_clk_str = seq_clk.describe_clock();
                            let src_clk_str = src_clk.describe_domain();
                            self.emit_error(
                                "clock_domain_mismatch",
                                *span,
                                format!(
                                    "Cannot read signal in {src_clk_str} inside `seq` block clocked by {seq_clk_str}."
                                ),
                            );
                            source_timing = source_timing.with_clock(ClockDomain::Any);
                        }
                    }

                    let effective_src = if mode == LogicMode::Seq && !rec.target_is_seq_local {
                        self.capture_seq_timing(&target_timing, &source_timing, *span)
                    } else {
                        source_timing
                    };
                    self.check_timing_assignable(&target_timing, &effective_src, *span);

                    for (gt, gs) in &guards {
                        let effective_guard = if mode == LogicMode::Seq && !rec.target_is_seq_local
                        {
                            self.capture_seq_timing(&target_timing, gt, *gs)
                        } else {
                            gt.clone()
                        };
                        self.check_timing_assignable(&target_timing, &effective_guard, *gs);
                    }
                }

                match (&info.output, ret) {
                    (Some(out), Some(target)) => {
                        self.check_logic_assignable(&out.ty, &target.ty, *span);
                        if let Some(ref p) = target.assign_path {
                            let captured_ext = if let Some(ref mut cap) =
                                self.logic_ctx.active_logic_fn_capture
                                && is_external_to_logic_fn(p, cap.min_local_sid)
                            {
                                cap.assigns.push(ExternalAssignTiming {
                                    path: p.clone(),
                                    target_timing: target.timing.clone(),
                                    target_is_seq_local: target.is_seq_local,
                                    source_timing: out.timing.clone(),
                                    span: *span,
                                });
                                for (gt, gs) in &guards {
                                    cap.assigns.push(ExternalAssignTiming {
                                        path: p.clone(),
                                        target_timing: target.timing.clone(),
                                        target_is_seq_local: target.is_seq_local,
                                        source_timing: gt.clone(),
                                        span: *gs,
                                    });
                                }
                                true
                            } else {
                                false
                            };
                            if !captured_ext {
                                let effective_src_timing =
                                    self.effective_source_timing(&out.timing, mode, target, *span);
                                self.check_timing_assignable(
                                    &target.timing,
                                    &effective_src_timing,
                                    *span,
                                );
                                for (gt, gs) in &guards {
                                    let effective_guard =
                                        self.effective_source_timing(gt, mode, target, *gs);
                                    self.check_timing_assignable(
                                        &target.timing,
                                        &effective_guard,
                                        *gs,
                                    );
                                }
                            }
                            if mode == LogicMode::Comb || target.is_seq_local {
                                self.record_comb_dep(p.clone(), call_reads.clone(), *span);
                            }
                            self.check_and_record_comb_write(p, *span);
                            self.record_module_assign(p.clone(), *span, &mut tracker);
                        } else {
                            let effective_src_timing =
                                self.effective_source_timing(&out.timing, mode, target, *span);
                            self.check_timing_assignable(
                                &target.timing,
                                &effective_src_timing,
                                *span,
                            );
                        }
                    }
                    (Some(_), None) => {
                        self.emit_error(
                            "unexpected_return",
                            *span,
                            "Logic function returns a value, but it is not assigned to anything.",
                        );
                    }
                    (None, Some(_)) => {
                        self.emit_error(
                            "missing_return",
                            *span,
                            "Logic function does not return a value.",
                        );
                    }
                    (None, None) => {}
                }
                tracker
            }

            _ => {
                let Some(target) = ret else {
                    self.emit_error(
                        "unexpected_return",
                        expr.span(),
                        "Expression evaluates to a value inside a logic block without being assigned.",
                    );
                    self.eval_expr(expr, scope, None);
                    return AssignTracker::new();
                };

                let guards = self.logic_ctx.active_guard_timings.clone();
                let is_comb_write = mode == LogicMode::Comb || target.is_seq_local;
                let ((eval_res, rhs_reads), ctrl_reads) = self.collect_ctrl_reads(|this| {
                    if is_comb_write {
                        this.collect_comb_reads(|this| {
                            this.eval_expr(expr, scope, Some(&target.ty))
                        })
                    } else {
                        (this.eval_expr(expr, scope, Some(&target.ty)), Vec::new())
                    }
                });
                if let Some(ref p) = target.assign_path {
                    self.record_ctrl_edge(p, &ctrl_reads);
                }
                if is_comb_write
                    && let Some(ref p) = target.assign_path
                    && !self.is_zero_width_ty(&target.ty)
                {
                    self.record_comb_dep(p.clone(), rhs_reads, expr.span());
                }
                match eval_res {
                    MetaVal::LogicVal(rv) => {
                        self.check_logic_assignable(&rv.ty, &target.ty, expr.span());
                        let captured_ext = if let Some(ref p) = target.assign_path
                            && let Some(ref mut cap) = self.logic_ctx.active_logic_fn_capture
                            && is_external_to_logic_fn(p, cap.min_local_sid)
                        {
                            cap.assigns.push(ExternalAssignTiming {
                                path: p.clone(),
                                target_timing: target.timing.clone(),
                                target_is_seq_local: target.is_seq_local,
                                source_timing: rv.timing.clone(),
                                span: expr.span(),
                            });
                            for (gt, gs) in &guards {
                                cap.assigns.push(ExternalAssignTiming {
                                    path: p.clone(),
                                    target_timing: target.timing.clone(),
                                    target_is_seq_local: target.is_seq_local,
                                    source_timing: gt.clone(),
                                    span: *gs,
                                });
                            }
                            true
                        } else {
                            false
                        };
                        if !captured_ext {
                            let effective_src_timing =
                                self.effective_source_timing(&rv.timing, mode, target, expr.span());
                            self.check_timing_assignable(
                                &target.timing,
                                &effective_src_timing,
                                expr.span(),
                            );
                            for (gt, gs) in &guards {
                                let effective_guard =
                                    self.effective_source_timing(gt, mode, target, *gs);
                                self.check_timing_assignable(
                                    &target.timing,
                                    &effective_guard,
                                    *gs,
                                );
                            }
                        }
                    }
                    MetaVal::Invalid => {}
                    other => {
                        self.emit_error(
                            "type_mismatch",
                            expr.span(),
                            format!(
                                "Expected a logic value for assignment, got `{}`.",
                                other.kind_name()
                            ),
                        );
                    }
                }

                let mut tracker = AssignTracker::new();
                if let Some(ref path) = target.assign_path {
                    self.check_and_record_comb_write(path, expr.span());
                    tracker.insert_unchecked(self.stamp_path(path), &self.solver);
                }
                tracker
            }
        }
    }

    fn check_logic_block(
        &mut self,
        block: &BlockExpr,
        scope: &Scope,
        mode: LogicMode,
        ret: Option<&LogicValInfo>,
    ) -> AssignTracker {
        let mut child = scope.child();
        let mut block_tracker = AssignTracker::new();
        let mut local_ids = Vec::new();
        let mut uninit_locals: Vec<(String, LogicTy, u32, Span)> = Vec::new();

        for stmt in &block.stmts {
            match stmt {
                Stmt::RegDecl { span, .. } => {
                    self.emit_error(
                        "reg_in_block",
                        *span,
                        "Registers are declared at module level (`reg x(t + 1): T;`), not inside a block.",
                    );
                }
                Stmt::Comb { span, .. }
                | Stmt::Seq { span, .. }
                | Stmt::Assign { span, .. } => {
                    self.emit_error(
                        "nested_logic_block",
                        *span,
                        "Logic blocks (`assign`, `comb`, `seq`) cannot be nested.",
                    );
                }
                Stmt::ModInst { span, .. } => {
                    self.emit_error(
                        "invalid_statement",
                        *span,
                        "Module instantiation is not allowed inside a `comb`/`seq` block.",
                    );
                }
                Stmt::Let { name, expr, .. } => {
                    let v = self.eval_let_binding(expr, name, &child);
                    if let MetaVal::Timing(ref tv) = v {
                        self.record_trigger_name(tv, &name.name);
                    }
                    self.record_meta_val_hover(name.span, &name.name, &v);
                    self.record_type_inlay_hint(name.span, &v);
                    self.record_dot_target(name.span, &v);
                    child.insert(name.name.clone(), v, Some(name.span));
                }
                Stmt::LogicDecl {
                    name,
                    timing,
                    ty,
                    init,
                    span,
                } => {
                    // Q9: local `logic` inside `seq` is a combinational wire.
                    if let Some((sid, lty)) = self.check_logic_decl_stmt(
                        name,
                        timing,
                        ty.as_ref(),
                        init.as_ref(),
                        *span,
                        &mut child,
                        &mut block_tracker,
                        mode == LogicMode::Seq,
                    ) {
                        local_ids.push(sid);
                        if init.is_none() {
                            uninit_locals.push((name.name.clone(), lty, sid, name.span));
                        }
                    }
                }
                Stmt::For {
                    var,
                    iter,
                    body,
                    span,
                } => {
                    let loop_assigns =
                        self.check_logic_for(var, iter, body, *span, &child, mode);
                    self.merge_block_assigns(&loop_assigns, *span, &mut block_tracker);
                }
                Stmt::ExprStmt { expr, span } => {
                    let stmt_assigns = self.check_logic_block_expr(expr, &child, mode, None);
                    self.merge_block_assigns(&stmt_assigns, *span, &mut block_tracker);
                }
            }
        }

        if let Some(ref tail) = block.tail {
            let tail_assigns = self.check_logic_block_expr(tail, &child, mode, ret);
            self.merge_block_assigns(&tail_assigns, tail.span(), &mut block_tracker);
        }

        for (lname, lty, sid, lspan) in uninit_locals {
            let root = AssignRoot::Signal {
                id: sid,
                name: lname.clone(),
            };
            self.require_coverage(&lty, root, &block_tracker, lspan, "undriven_logic");
        }

        if !local_ids.is_empty() {
            let id_set: HashSet<u32> = local_ids.into_iter().collect();
            block_tracker.remove_signal_roots(&id_set);
            if let Some(ref mut reads) = self.logic_ctx.active_comb_reads {
                reads.remove_signal_roots(&id_set);
            }
        }
        block_tracker
    }

    fn check_logic_for(
        &mut self,
        var: &Ident,
        iter: &Expr,
        body: &BlockExpr,
        span: Span,
        scope: &Scope,
        mode: LogicMode,
    ) -> AssignTracker {
        let Some(res) = self.with_for_loop_scope(var, iter, span, scope, |this, child| {
            let rbw_start_len = this
                .logic_ctx
                .active_comb_reads
                .as_ref()
                .map_or(0, |s| s.top().read_before_write.len());
            let assigns = this.with_expr_depth(body.span, |this| {
                this.check_logic_block(body, child, mode, None)
            });
            let loop_rbw: Vec<AssignPath> = this
                .logic_ctx
                .active_comb_reads
                .as_ref()
                .map(|s| s.top().read_before_write[rbw_start_len..].to_vec())
                .unwrap_or_default();
            (assigns, loop_rbw)
        }) else {
            return AssignTracker::new();
        };

        let i1 = res.iter_var;
        let loop_assigns = res.assigns;
        let loop_clog2_args = res.clog2_args;
        let loop_rbw = res.extra;

        // Directional cross-iteration `comb` read-before-write check: an earlier iteration `i1`
        // must not read a signal before a later iteration `i2 > i1` writes it.
        if mode == LogicMode::Comb && !loop_rbw.is_empty() && !loop_assigns.is_empty() {
            let mut all_paths = loop_assigns.assigned_paths().to_vec();
            all_paths.extend(loop_rbw.iter().cloned());
            let vars1 = self.collect_loop_inner_vars(&i1, &all_paths);
            let vars2: Vec<neo_z3::IntExpr> = vars1
                .iter()
                .enumerate()
                .map(|(k, _)| {
                    if k == 0 {
                        self.ctx.fresh_int(&format!("{}'", var.name))
                    } else {
                        self.ctx.fresh_int(&format!("__rbw_inner_{k}'"))
                    }
                })
                .collect();
            let subs: Vec<(&neo_z3::IntExpr, &neo_z3::IntExpr)> =
                vars1.iter().zip(vars2.iter()).collect();
            let i2 = vars2[0].clone();
            let writes2: Vec<AssignPath> = loop_assigns
                .assigned_paths()
                .iter()
                .map(|w| w.substitute(&subs))
                .collect();

            self.with_solver_scope(|this| {
                for arg in &loop_clog2_args {
                    this.clog2_with_axioms(arg);
                    let arg2 = arg.substitute(&subs);
                    this.clog2_with_axioms(&arg2);
                }
                this.solver.assert(&i1.lt(&i2));
                this.active_symbolic_params.push(SymbolicVar::Int {
                    name: var.name.clone(),
                    expr: i1.clone(),
                });
                this.active_symbolic_params.push(SymbolicVar::Int {
                    name: format!("{}'", var.name),
                    expr: i2.clone(),
                });
                for (w_idx, w2) in writes2.iter().enumerate() {
                    for r1 in &loop_rbw {
                        if crate::assign::paths_disjoint(r1, w2, &this.solver) != Validity::Valid {
                            let cond =
                                crate::assign::paths_disjoint_failing_cond(r1, w2, &this.solver);
                            this.emit_error_with_opt_counterexample(
                                "comb_read_before_write",
                                span,
                                format!(
                                    "Signal `{}` is read in an earlier iteration before being written in a later iteration of `for` loop.",
                                    loop_assigns.assigned_paths()[w_idx].display_name()
                                ),
                                cond.as_ref(),
                            );
                            break;
                        }
                    }
                }
            });
        }

        loop_assigns
    }

    /// Advances `source` by 1 cycle of the enclosing `seq` clock when assigning to a
    /// non-local register, proving aligned crossing validity via Z3 when `source` is a
    /// `SingleCycle` timing on another aligned clock in the same family (§4.3).
    fn capture_seq_timing(
        &mut self,
        target: &TimingVal,
        source: &TimingVal,
        span: Span,
    ) -> TimingVal {
        let one = self.ctx.int_val(1);
        if !matches!(target, TimingVal::Dynamic { .. })
            && let TimingVal::SingleCycle {
                trigger,
                offset,
                clock: src_clk,
            } = source
            && let Some(dst_clk) = self.logic_ctx.active_seq_clock.clone()
            && !ClockDomain::compatible(&dst_clk, src_clk)
            && ClockDomain::same_aligned_family(&dst_clk, src_clk)
        {
            return match self.check_instant_on_clock(*trigger, offset, &dst_clk) {
                Validity::Valid => TimingVal::SingleCycle {
                    trigger: *trigger,
                    offset: offset.clone(),
                    clock: dst_clk,
                }
                .add_cycles(&one, &self.ctx),
                Validity::Invalid => {
                    let s = self.format_timing(source);
                    let dst_s = dst_clk.describe_clock();
                    self.emit_error(
                        "unaligned_clock_crossing",
                        span,
                        format!(
                            "Timing `{s}` is not proven to fall on an edge of {dst_s} for sequential capture."
                        ),
                    );
                    TimingVal::Invalid
                }
                Validity::Unknown => {
                    let s = self.format_timing(source);
                    let dst_s = dst_clk.describe_clock();
                    self.emit_error(
                        "solver_unknown",
                        span,
                        format!(
                            "Z3 solver could not decide whether timing `{s}` falls on an edge of {dst_s}."
                        ),
                    );
                    TimingVal::Invalid
                }
            };
        }
        source.add_cycles(&one, &self.ctx)
    }

    /// Q5 & Q9: In `seq`, assigning to a non-local register advances source timing by `+1` cycle.
    fn effective_source_timing(
        &mut self,
        source: &TimingVal,
        mode: LogicMode,
        target: &LogicValInfo,
        span: Span,
    ) -> TimingVal {
        if mode == LogicMode::Seq && !target.is_seq_local {
            self.capture_seq_timing(&target.timing, source, span)
        } else {
            source.clone()
        }
    }

    fn merge_branch_assignments(
        &mut self,
        mode: LogicMode,
        branches: Vec<BranchAssigns>,
    ) -> AssignTracker {
        if branches.is_empty() {
            return AssignTracker::new();
        }
        match mode {
            LogicMode::Comb => {
                // Build a covering union of all paths assigned across all branches.
                let mut union = AssignTracker::new();
                for branch in &branches {
                    for p in branch.assigns.assigned_paths() {
                        union.insert_unchecked(p.clone(), &self.solver);
                    }
                }

                // Report each branch that fails to assign signals driven by other branches.
                for branch in &branches {
                    let mut missing: Vec<&AssignPath> = Vec::new();
                    for p in union.assigned_paths() {
                        if !self.branch_covers(&branch.assigns, p) {
                            if missing.iter().any(|m| {
                                m.display_name() == p.display_name()
                                    || crate::assign::path_covers(m, p, &self.solver)
                            }) {
                                continue;
                            }
                            missing.retain(|m| !crate::assign::path_covers(p, m, &self.solver));
                            missing.push(p);
                        }
                    }
                    if !missing.is_empty() {
                        let names: Vec<String> = missing.iter().map(|p| p.display_name()).collect();
                        let formatted = format_backtick_list(&names);
                        let mut diag = Diagnostic::error(
                            "inconsistent_conditional_assignments",
                            branch.span,
                            format!(
                                "{} inside `comb` does not assign {formatted}.",
                                branch.kind_label
                            ),
                        );
                        let mut seen_related = HashSet::new();
                        for p in &missing {
                            if let Some(assign_span) = p.span
                                && seen_related.insert(assign_span)
                            {
                                diag = diag.with_related(
                                    assign_span,
                                    format!(
                                        "`{}` is assigned in another {} here",
                                        p.display_name(),
                                        branch.other_noun
                                    ),
                                );
                            }
                        }
                        self.diagnostics.push(diag);
                    }
                }
                union
            }
            LogicMode::Seq => {
                let mut union = AssignTracker::new();
                for branch in &branches {
                    for p in branch.assigns.assigned_paths() {
                        union.insert_unchecked(p.clone(), &self.solver);
                    }
                }
                for p in union.assigned_paths() {
                    let temporary = self.mod_ctx.seq_locals.contains(&p.root);
                    // A register may hold for a cycle. Branches which do write it
                    // must agree on which parts this statement drives.
                    if let Some(other) = branches.iter().find(|other| {
                        (temporary || other.assigns.has_any_for_root(&p.root, &self.solver))
                            && !self.branch_covers(&other.assigns, p)
                    }) {
                        let message = if temporary {
                            format!(
                                "Sequential temporary `{}` needs an explicit value on every path.",
                                p.display_name()
                            )
                        } else {
                            format!(
                                "This branch updates only part of a register. Also assign `{}` or hold the entire register.",
                                p.display_name()
                            )
                        };
                        self.emit_error(
                            "inconsistent_conditional_assignments",
                            other.span,
                            message,
                        );
                    }
                }
                union
            }
        }
    }

    /// Resolves a module's `output <name>: Clock[(...)] [= expr];` IO declaration (§4.4).
    fn resolve_clock_output(
        &mut self,
        name: &Ident,
        ty_args: &[Expr],
        expr: Option<&Expr>,
        is_external: bool,
        scope: &Scope,
        display_name: &str,
    ) -> ClockDomain {
        if expr.is_some() && !ty_args.is_empty() {
            self.emit_error(
                "invalid_clock_output",
                name.span,
                "A clock output cannot specify both a `Clock(...)` relationship and a `= <clock>` definition.",
            );
            return ClockDomain::Any;
        }
        if let Some(def_expr) = expr {
            if is_external {
                self.emit_error(
                    "invalid_clock_output",
                    def_expr.span(),
                    "External module clock outputs cannot have a `= <expr>` definition; use `Clock(family: ..., divide: ...)` or bare `Clock`.",
                );
                return ClockDomain::Any;
            }
            return match self.eval_expr(def_expr, scope, None) {
                MetaVal::Clock(c) => c,
                MetaVal::Invalid => ClockDomain::Any,
                other => {
                    self.emit_error(
                        "type_mismatch",
                        def_expr.span(),
                        format!(
                            "Expected a `Clock` value for clock output `{}`, got `{}`.",
                            name.name,
                            other.kind_name()
                        ),
                    );
                    ClockDomain::Any
                }
            };
        }
        if !ty_args.is_empty() {
            if !is_external {
                self.emit_error(
                    "invalid_clock_output",
                    name.span,
                    "Trusted clock relationships `Clock(family: ..., divide: ...)` are only allowed on `external(...)` modules.",
                );
                return ClockDomain::Any;
            }
            let mut family_expr: Option<&Expr> = None;
            let mut divide_expr: Option<&Expr> = None;
            let mut phase_expr: Option<&Expr> = None;
            let mut arg_err = false;
            for arg in ty_args {
                match arg {
                    Expr::NamedArg {
                        name: arg_name,
                        value,
                        ..
                    } => match arg_name.name.as_str() {
                        "family" if family_expr.is_none() => family_expr = Some(value),
                        "divide" if divide_expr.is_none() => divide_expr = Some(value),
                        "phase" if phase_expr.is_none() => phase_expr = Some(value),
                        other => {
                            self.emit_error(
                                "invalid_clock_output",
                                arg.span(),
                                format!(
                                    "Unexpected or duplicate argument `{other}` in `Clock(...)`; expected `family:`, `divide:`, and optional `phase:`."
                                ),
                            );
                            arg_err = true;
                        }
                    },
                    _ => {
                        self.emit_error(
                            "invalid_clock_output",
                            arg.span(),
                            "Trusted clock relationships require named arguments: `Clock(family: clk, divide: k[, phase: p])`.",
                        );
                        arg_err = true;
                    }
                }
            }
            if arg_err {
                return ClockDomain::Any;
            }
            let (Some(fam_e), Some(div_e)) = (family_expr, divide_expr) else {
                self.emit_error(
                    "invalid_clock_output",
                    name.span,
                    "Trusted clock relationship requires both `family:` and `divide:` arguments.",
                );
                return ClockDomain::Any;
            };
            let Some(family_clk) = self.expect_clock_arg(fam_e, scope) else {
                return ClockDomain::Any;
            };
            if matches!(family_clk, ClockDomain::Any) {
                return ClockDomain::Any;
            }
            let Some(k) = self.expect_uint_arg(div_e, scope) else {
                return ClockDomain::Any;
            };
            let one = self.ctx.int_val(1);
            let zero = self.ctx.int_val(0);
            if !self.require_valid(
                &k.ge(&one),
                div_e.span(),
                "argument_invariant_error",
                || format!("Clock output `divide` must be at least 1, got `{k}`."),
            ) {
                return ClockDomain::Any;
            }
            let phase = match phase_expr {
                None => zero,
                Some(pe) => {
                    let Some(p) = self.expect_uint_arg(pe, scope) else {
                        return ClockDomain::Any;
                    };
                    if !self.require_valid(
                        &p.ge(&zero).and(&p.lt(&k)),
                        pe.span(),
                        "argument_invariant_error",
                        || format!("Clock output `phase` must satisfy `0 <= phase < {k}`, got `{p}`."),
                    ) {
                        return ClockDomain::Any;
                    }
                    p
                }
            };
            return self.divided_clock(&family_clk, k, phase);
        }
        if !is_external {
            self.emit_error(
                "invalid_clock_output",
                name.span,
                format!(
                    "Clock output `{}` requires a definition (`= <clock>`), unless the module is `external(...)`.",
                    name.name
                ),
            );
            return ClockDomain::Any;
        }
        let clk = self.fresh_clock(display_name, None, Some(false));
        if let ClockDomain::Clock { id, expr, name, .. } = &clk {
            self.ensure_clock_scale(*id, expr, name);
        }
        clk
    }

    #[allow(clippy::too_many_arguments)]
    fn check_logic_if_chain(
        &mut self,
        cond_expr: &Expr,
        then_expr: &Expr,
        else_expr: Option<&Expr>,
        else_span: Option<Span>,
        span: Span,
        scope: &Scope,
        mode: LogicMode,
        ret: Option<&LogicValInfo>,
    ) -> AssignTracker {
        let has_comb = self.logic_ctx.active_comb_reads.is_some();
        if let Some(ref mut stack) = self.logic_ctx.active_comb_reads {
            stack.push_layer();
        }
        let mut pushed_timings = 0usize;
        let mut pushed_reads = 0usize;
        let mut seen_concrete_guard_reads: HashSet<(AssignRoot, Vec<ConcreteStep>)> =
            HashSet::new();
        let mut hw_branches: Vec<BranchAssigns> = Vec::new();
        let mut hw_branch_reads: Vec<CombReadState> = Vec::new();

        let mut cur_cond = cond_expr;
        let mut cur_then = then_expr;
        let mut cur_else = else_expr;
        let mut cur_else_span = else_span;
        let mut cur_span = span;
        let mut prev_else_head_span = span;
        let mut last_if_head_span = span;
        let mut last_arm_full_span = span;
        let mut early_result: Option<AssignTracker> = None;
        let mut has_final_else = false;

        loop {
            let if_head_span = Span::new(cur_span.file, cur_span.start, cur_cond.span().end);
            let resolved_cond = self.resolve_if_condition(cur_cond, scope, true);

            let (guard_timing, guard_reads) = match resolved_cond {
                crate::expr::ResolvedIfCond::ConstBool(true) => {
                    if hw_branches.is_empty() {
                        let assigns = self.check_logic_block_expr(cur_then, scope, mode, ret);
                        if let Some(ref mut stack) = self.logic_ctx.active_comb_reads {
                            let cond_layer = stack.pop_layer();
                            stack.merge_symbolic_branches(vec![cond_layer], &self.solver);
                        }
                        early_result = Some(assigns);
                        break;
                    }
                    if let Some(ref mut stack) = self.logic_ctx.active_comb_reads {
                        stack.push_layer();
                    }
                    let assigns = self.check_logic_block_expr(cur_then, scope, mode, ret);
                    if let Some(ref mut stack) = self.logic_ctx.active_comb_reads {
                        hw_branch_reads.push(stack.pop_layer());
                    }
                    hw_branches.push(BranchAssigns {
                        kind_label: "`else` branch",
                        other_noun: "branch",
                        span: prev_else_head_span,
                        assigns,
                    });
                    has_final_else = true;
                    break;
                }
                crate::expr::ResolvedIfCond::ConstBool(false) => {
                    if let Some(eb) = cur_else {
                        let next_else_head = cur_else_span.unwrap_or_else(|| eb.span());
                        if let Expr::If {
                            cond,
                            then_branch,
                            else_branch,
                            else_span: next_es,
                            span: next_span,
                        } = eb
                        {
                            prev_else_head_span = next_else_head;
                            cur_cond = cond;
                            cur_then = then_branch;
                            cur_else = else_branch.as_deref();
                            cur_else_span = *next_es;
                            cur_span = *next_span;
                            continue;
                        }
                        if hw_branches.is_empty() {
                            let assigns = self.check_logic_block_expr(eb, scope, mode, ret);
                            if let Some(ref mut stack) = self.logic_ctx.active_comb_reads {
                                let cond_layer = stack.pop_layer();
                                stack.merge_symbolic_branches(vec![cond_layer], &self.solver);
                            }
                            early_result = Some(assigns);
                            break;
                        }
                        if let Some(ref mut stack) = self.logic_ctx.active_comb_reads {
                            stack.push_layer();
                        }
                        let assigns = self.check_logic_block_expr(eb, scope, mode, ret);
                        if let Some(ref mut stack) = self.logic_ctx.active_comb_reads {
                            hw_branch_reads.push(stack.pop_layer());
                        }
                        hw_branches.push(BranchAssigns {
                            kind_label: "`else` branch",
                            other_noun: "branch",
                            span: next_else_head,
                            assigns,
                        });
                        has_final_else = true;
                        break;
                    }
                    if hw_branches.is_empty() {
                        if let Some(ref mut stack) = self.logic_ctx.active_comb_reads {
                            let cond_layer = stack.pop_layer();
                            stack.merge_symbolic_branches(vec![cond_layer], &self.solver);
                        }
                        early_result = Some(AssignTracker::new());
                        break;
                    }
                    if has_comb {
                        hw_branch_reads.push(CombReadState::default());
                    }
                    hw_branches.push(BranchAssigns {
                        kind_label: "`else` branch",
                        other_noun: "branch",
                        span: prev_else_head_span,
                        assigns: AssignTracker::new(),
                    });
                    has_final_else = true;
                    break;
                }
                crate::expr::ResolvedIfCond::SymbolicBool(b) => {
                    let (assigns, sym_reads) = self.check_symbolic_logic_if(
                        &b, cur_then, cur_else, cur_span, scope, mode, ret,
                    );
                    if hw_branches.is_empty() {
                        if let Some(ref mut stack) = self.logic_ctx.active_comb_reads {
                            let cond_layer = stack.pop_layer();
                            stack.merge_symbolic_branches(vec![cond_layer], &self.solver);
                            stack.merge_symbolic_branches(sym_reads, &self.solver);
                        }
                        early_result = Some(assigns);
                        break;
                    }
                    if has_comb {
                        let mut combined = CombReadState::default();
                        for br in sym_reads {
                            for r in br.read_before_write {
                                combined.push_rbw_dedup(r, &self.solver);
                            }
                            for w in br.written.assigned_paths() {
                                combined.written.insert_unchecked(w.clone(), &self.solver);
                            }
                        }
                        hw_branch_reads.push(combined);
                    }
                    hw_branches.push(BranchAssigns {
                        kind_label: "`else` branch",
                        other_noun: "branch",
                        span: prev_else_head_span,
                        assigns,
                    });
                    has_final_else = true;
                    break;
                }
                crate::expr::ResolvedIfCond::Logic { val, reads } => {
                    (Some((val.timing, cur_cond.span())), Some(reads))
                }
                crate::expr::ResolvedIfCond::Invalid => (None, None),
            };

            if let Some(t) = guard_timing {
                self.logic_ctx.active_guard_timings.push(t);
                pushed_timings += 1;
            }
            if let Some(reads) = guard_reads
                && let Some(filtered) = dedup_guard_reads(reads, &mut seen_concrete_guard_reads)
            {
                self.logic_ctx.active_guard_reads.push(filtered);
                pushed_reads += 1;
            }

            if let Some(ref mut stack) = self.logic_ctx.active_comb_reads {
                stack.push_layer();
            }
            let then_assigns = self.check_logic_block_expr(cur_then, scope, mode, ret);
            if let Some(ref mut stack) = self.logic_ctx.active_comb_reads {
                hw_branch_reads.push(stack.pop_layer());
            }
            hw_branches.push(BranchAssigns {
                kind_label: "`if` branch",
                other_noun: "branch",
                span: if_head_span,
                assigns: then_assigns,
            });

            if let Some(else_e) = cur_else {
                let next_else_head = cur_else_span.unwrap_or_else(|| else_e.span());
                if let Expr::If {
                    cond,
                    then_branch,
                    else_branch,
                    else_span: next_es,
                    span: next_span,
                } = else_e
                {
                    prev_else_head_span = next_else_head;
                    cur_cond = cond;
                    cur_then = then_branch;
                    cur_else = else_branch.as_deref();
                    cur_else_span = *next_es;
                    cur_span = *next_span;
                    continue;
                }
                if let Some(ref mut stack) = self.logic_ctx.active_comb_reads {
                    stack.push_layer();
                }
                let else_assigns = self.check_logic_block_expr(else_e, scope, mode, ret);
                if let Some(ref mut stack) = self.logic_ctx.active_comb_reads {
                    hw_branch_reads.push(stack.pop_layer());
                }
                hw_branches.push(BranchAssigns {
                    kind_label: "`else` branch",
                    other_noun: "branch",
                    span: next_else_head,
                    assigns: else_assigns,
                });
                has_final_else = true;
                break;
            } else {
                last_if_head_span = if_head_span;
                last_arm_full_span = cur_span;
                has_final_else = false;
                break;
            }
        }

        let new_read_len = self.logic_ctx.active_guard_reads.len() - pushed_reads;
        self.logic_ctx.active_guard_reads.truncate(new_read_len);
        let new_timing_len = self.logic_ctx.active_guard_timings.len() - pushed_timings;
        self.logic_ctx
            .active_guard_timings
            .truncate(new_timing_len);

        if let Some(res) = early_result {
            return res;
        }

        if let Some(ref mut stack) = self.logic_ctx.active_comb_reads {
            let cond_layer = stack.pop_layer();
            stack.merge_symbolic_branches(vec![cond_layer], &self.solver);
            stack.merge_branches(hw_branch_reads, has_final_else, &self.ctx, &self.solver);
        }

        if has_final_else {
            self.merge_branch_assignments(mode, hw_branches)
        } else {
            if let Some(last) = hw_branches.last() {
                self.emit_missing_else_error(
                    last_if_head_span,
                    last_arm_full_span,
                    &last.assigns,
                    mode,
                    ret,
                );
            }
            if hw_branches.len() == 1 {
                hw_branches.pop().unwrap().assigns
            } else {
                self.merge_branch_assignments(mode, hw_branches)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn check_symbolic_logic_if(
        &mut self,
        b: &neo_z3::BoolExpr,
        then_branch: &Expr,
        else_branch: Option<&Expr>,
        span: Span,
        scope: &Scope,
        mode: LogicMode,
        ret: Option<&LogicValInfo>,
    ) -> (AssignTracker, Vec<CombReadState>) {
        let mut sym_reads = Vec::with_capacity(2);
        if let Some(ref mut stack) = self.logic_ctx.active_comb_reads {
            stack.push_layer();
        }
        let then_assigns = self.with_path_guard(b.clone(), |this| {
            this.check_logic_block_expr(then_branch, scope, mode, ret)
        });
        if let Some(ref mut stack) = self.logic_ctx.active_comb_reads {
            sym_reads.push(stack.pop_layer());
        }
        if let Some(else_e) = else_branch {
            if let Some(ref mut stack) = self.logic_ctx.active_comb_reads {
                stack.push_layer();
            }
            let else_assigns = self.with_path_guard(b.not(), |this| {
                this.check_logic_block_expr(else_e, scope, mode, ret)
            });
            if let Some(ref mut stack) = self.logic_ctx.active_comb_reads {
                sym_reads.push(stack.pop_layer());
            }
            let mut union = AssignTracker::new();
            for p in then_assigns.assigned_paths() {
                union.insert_unchecked(p.clone(), &self.solver);
            }
            for p in else_assigns.assigned_paths() {
                union.insert_unchecked(p.clone(), &self.solver);
            }
            (union, sym_reads)
        } else {
            if ret.is_some() {
                self.emit_error(
                    "inconsistent_conditional_assignments",
                    span,
                    "`if` returning a value must include an `else` branch.",
                );
            }
            (then_assigns, sym_reads)
        }
    }

    fn emit_missing_else_error(
        &mut self,
        if_head_span: Span,
        full_span: Span,
        then_assigns: &AssignTracker,
        mode: LogicMode,
        ret: Option<&LogicValInfo>,
    ) {
        if ret.is_some() {
            self.emit_error(
                "inconsistent_conditional_assignments",
                full_span,
                "`if` returning a value must include an `else` branch.",
            );
        } else if (mode == LogicMode::Comb
            || then_assigns
                .assigned_paths()
                .iter()
                .any(|p| self.mod_ctx.seq_locals.contains(&p.root)))
            && then_assigns.has_any_satisfiable(&self.solver)
        {
            // Q5: hardware `if` in `comb` requires `else` when `then` makes any assignment.
            let mut names: Vec<String> = Vec::new();
            let mut related_spans: Vec<(Span, String)> = Vec::new();
            let mut seen_related = HashSet::new();
            for p in then_assigns.assigned_paths() {
                let satisfiable = p
                    .guard
                    .as_ref()
                    .is_none_or(|g| self.solver.check_validity(&g.not()) != Validity::Valid);
                if satisfiable
                    && (mode == LogicMode::Comb || self.mod_ctx.seq_locals.contains(&p.root))
                {
                    let name = p.display_name();
                    if !names.contains(&name) {
                        names.push(name.clone());
                    }
                    if let Some(assign_span) = p.span
                        && seen_related.insert(assign_span)
                    {
                        related_spans.push((assign_span, name));
                    }
                }
            }
            let formatted = format_backtick_list(&names);
            let mut diag = Diagnostic::error(
                "inconsistent_conditional_assignments",
                if_head_span,
                format!(
                    "`if` inside `{}` assigns {formatted} without an `else` branch (would infer a latch).",
                    if mode == LogicMode::Comb { "comb" } else { "seq" }
                ),
            );
            for (assign_span, name) in related_spans {
                diag = diag.with_related(assign_span, format!("`{name}` is assigned here"));
            }
            self.diagnostics.push(diag);
        }
    }
}

fn collect_arg_clock_sigs(args: &[TypeArg]) -> Vec<(u32, Option<u32>, neo_z3::BoolExpr)> {
    let mut out = Vec::new();
    for arg in args {
        match arg {
            TypeArg::Clock(ClockDomain::Clock {
                id,
                reset_source,
                has_reset,
                ..
            }) => {
                out.push((*id, *reset_source, has_reset.clone()));
            }
            TypeArg::Timing(t) => {
                if let Some(ClockDomain::Clock {
                    id,
                    reset_source,
                    has_reset,
                    ..
                }) = t.clock_domain()
                {
                    out.push((*id, *reset_source, has_reset.clone()));
                }
            }
            _ => {}
        }
    }
    out
}

fn dedup_guard_reads(
    reads: Vec<AssignPath>,
    seen_concrete: &mut HashSet<(AssignRoot, Vec<ConcreteStep>)>,
) -> Option<Vec<AssignPath>> {
    let mut filtered = Vec::with_capacity(reads.len());
    for p in reads {
        if p.bound_vars.is_empty()
            && p.guard.is_none()
            && let Some(csteps) = path_to_concrete_steps(&p.steps)
        {
            if seen_concrete.insert((p.root.clone(), csteps)) {
                filtered.push(p);
            }
        } else {
            filtered.push(p);
        }
    }
    (!filtered.is_empty()).then_some(filtered)
}

fn rename_fresh_timing_clock(timing: &mut TimingVal, fresh_names: &HashMap<u32, String>) {
    match timing {
        TimingVal::Dynamic {
            clock: ClockDomain::Clock { id, name, .. },
        }
        | TimingVal::SingleCycle {
            clock: ClockDomain::Clock { id, name, .. },
            ..
        } => {
            if let Some(renamed) = fresh_names.get(id) {
                *name = renamed.clone();
            }
        }
        _ => {}
    }
}

struct ForLoopScopeResult<R> {
    iter_var: neo_z3::IntExpr,
    assigns: AssignTracker,
    clog2_args: Vec<neo_z3::IntExpr>,
    extra: R,
}

struct BranchAssigns {
    kind_label: &'static str,
    other_noun: &'static str,
    span: Span,
    assigns: AssignTracker,
}

fn format_backtick_list(items: &[String]) -> String {
    match items {
        [] => String::new(),
        [one] => format!("`{one}`"),
        [first, second] => format!("`{first}` and `{second}`"),
        [init @ .., last] => {
            let head: Vec<String> = init.iter().map(|s| format!("`{s}`")).collect();
            format!("{}, and `{last}`", head.join(", "))
        }
    }
}

/// Returns `true` iff `path` targets a signal/port/interface declared outside the current
/// `LogicFn` body (whose local signals all have `id >= min_local_sid`).
fn is_external_to_logic_fn(path: &AssignPath, min_local_sid: u32) -> bool {
    match path.root {
        AssignRoot::Signal { id, .. } => id < min_local_sid,
        AssignRoot::SubmodulePort { .. } | AssignRoot::InterfaceField { .. } => true,
    }
}

/// Walks an expression collecting references to other getters on the same struct
/// (both `this.g` and direct `g`).
fn collect_getter_refs<'a>(
    expr: &Expr,
    getter_names: &HashSet<&'a str>,
    out: &mut Vec<(&'a str, Span)>,
) {
    match expr {
        Expr::Ident(id) => {
            if let Some(&name) = getter_names.get(id.name.as_str()) {
                out.push((name, id.span));
            }
        }
        Expr::FieldAccess { base, field, .. } => {
            if let Some(b) = base {
                if let Expr::Ident(bid) = b.as_ref()
                    && bid.name == "this"
                    && let FieldName::Named(fid) = field
                    && let Some(&name) = getter_names.get(fid.name.as_str())
                {
                    out.push((name, fid.span));
                }
                collect_getter_refs(b, getter_names, out);
            }
        }
        Expr::Paren { expr, .. }
        | Expr::Unary { operand: expr, .. }
        | Expr::NamedArg { value: expr, .. } => {
            collect_getter_refs(expr, getter_names, out);
        }
        Expr::Binary { lhs, rhs, .. } | Expr::Assign { lhs, rhs, .. } => {
            collect_getter_refs(lhs, getter_names, out);
            collect_getter_refs(rhs, getter_names, out);
        }
        Expr::Ternary {
            cond,
            then_expr,
            else_expr,
            ..
        } => {
            collect_getter_refs(cond, getter_names, out);
            collect_getter_refs(then_expr, getter_names, out);
            collect_getter_refs(else_expr, getter_names, out);
        }
        Expr::Index { base, index, .. } => {
            collect_getter_refs(base, getter_names, out);
            collect_getter_refs(index, getter_names, out);
        }
        Expr::BitSelect { base, ranges, .. } => {
            collect_getter_refs(base, getter_names, out);
            for r in ranges {
                collect_getter_refs(&r.msb, getter_names, out);
                if let Some(ref l) = r.lsb {
                    collect_getter_refs(l, getter_names, out);
                }
            }
        }
        Expr::Call { callee, args, .. } | Expr::LogicCall { callee, args, .. } => {
            collect_getter_refs(callee, getter_names, out);
            for a in args {
                collect_getter_refs(a, getter_names, out);
            }
        }
        Expr::Tuple { elements, .. } => {
            for e in elements {
                collect_getter_refs(e, getter_names, out);
            }
        }
        Expr::StructLit { target, fields, .. } => {
            if let Some(t) = target {
                collect_getter_refs(t, getter_names, out);
            }
            for f in fields {
                if let Some(ref v) = f.value {
                    collect_getter_refs(v, getter_names, out);
                } else if let Some(&name) = getter_names.get(f.name.name.as_str()) {
                    out.push((name, f.name.span));
                }
            }
        }
        Expr::If {
            cond,
            then_branch,
            else_branch,
            ..
        } => {
            collect_getter_refs(cond, getter_names, out);
            collect_getter_refs(then_branch, getter_names, out);
            if let Some(eb) = else_branch {
                collect_getter_refs(eb, getter_names, out);
            }
        }
        Expr::Case {
            scrutinee, arms, ..
        } => {
            collect_getter_refs(scrutinee, getter_names, out);
            for arm in arms {
                if let CasePattern::Expr(pe) = &arm.pattern {
                    collect_getter_refs(pe, getter_names, out);
                }
                collect_getter_refs(&arm.body, getter_names, out);
            }
        }
        Expr::Match {
            scrutinee, arms, ..
        } => {
            collect_getter_refs(scrutinee, getter_names, out);
            for arm in arms {
                collect_getter_refs(&arm.body, getter_names, out);
            }
        }
        Expr::Block(b) => collect_getter_refs_block(b, getter_names, out),
        Expr::Range { start, end, .. } => {
            collect_getter_refs(start, getter_names, out);
            collect_getter_refs(end, getter_names, out);
        }
        Expr::Lambda { body, .. } | Expr::LogicFn { body, .. } => {
            collect_getter_refs(body, getter_names, out);
        }
        Expr::Number { .. } | Expr::BitString { .. } | Expr::Error(_) => {}
    }
}

fn collect_getter_refs_block<'a>(
    b: &BlockExpr,
    getter_names: &HashSet<&'a str>,
    out: &mut Vec<(&'a str, Span)>,
) {
    for s in &b.stmts {
        match s {
            Stmt::ExprStmt { expr, .. } | Stmt::Let { expr, .. } => {
                collect_getter_refs(expr, getter_names, out);
            }
            Stmt::LogicDecl { init: Some(e), .. } => {
                collect_getter_refs(e, getter_names, out);
            }
            Stmt::For { iter, body, .. } => {
                collect_getter_refs(iter, getter_names, out);
                collect_getter_refs_block(body, getter_names, out);
            }
            _ => {}
        }
    }
    if let Some(ref t) = b.tail {
        collect_getter_refs(t, getter_names, out);
    }
}

/// Builds a symbolic Boolean condition that holds whenever `a` and `b` access overlapping locations.
fn paths_overlap_cond(
    a: &AssignPath,
    b: &AssignPath,
    ctx: &neo_z3::Z3Context,
) -> neo_z3::BoolExpr {
    let mut conjuncts: Vec<neo_z3::BoolExpr> = Vec::new();
    if let Some(ref ga) = a.guard {
        conjuncts.push(ga.clone());
    }
    if let Some(ref gb) = b.guard {
        conjuncts.push(gb.clone());
    }
    for (s1, s2) in a.steps.iter().zip(b.steps.iter()) {
        match (s1, s2) {
            (AssignStep::Field(f1), AssignStep::Field(f2)) => {
                if f1 != f2 {
                    return ctx.bool_val(false);
                }
            }
            (AssignStep::TupleIndex(i1), AssignStep::TupleIndex(i2)) => {
                if i1 != i2 {
                    return ctx.bool_val(false);
                }
            }
            (AssignStep::ArrayIndex(i1), AssignStep::ArrayIndex(i2)) => {
                conjuncts.push(i1.eq(i2));
            }
            (AssignStep::BitSelect(r1), AssignStep::BitSelect(r2)) => {
                let mut pair_ov = Vec::new();
                for (m1, l1) in r1 {
                    for (m2, l2) in r2 {
                        pair_ov.push(m1.ge(l2).and(&m2.ge(l1)));
                    }
                }
                if let Some(any_ov) = pair_ov.into_iter().reduce(|acc, c| acc.or(&c)) {
                    conjuncts.push(any_ov);
                }
                break;
            }
            _ => break,
        }
    }
    conjuncts
        .into_iter()
        .reduce(|acc, c| acc.and(&c))
        .unwrap_or_else(|| ctx.bool_val(true))
}

/// Iterative Tarjan's strongly connected components algorithm.
fn tarjan_sccs<T>(n: usize, adj: &[Vec<(usize, T)>]) -> Vec<Vec<usize>> {
    let mut index = 0usize;
    let mut indices: Vec<Option<usize>> = vec![None; n];
    let mut lowlink = vec![0usize; n];
    let mut on_stack = vec![false; n];
    let mut stack: Vec<usize> = Vec::new();
    let mut sccs: Vec<Vec<usize>> = Vec::new();

    for start in 0..n {
        if indices[start].is_some() {
            continue;
        }
        // Frame: (node, next neighbor index)
        let mut call_stack: Vec<(usize, usize)> = vec![(start, 0)];
        indices[start] = Some(index);
        lowlink[start] = index;
        index += 1;
        stack.push(start);
        on_stack[start] = true;

        while let Some((v, next_idx)) = call_stack.last_mut() {
            let v = *v;
            if *next_idx < adj[v].len() {
                let w = adj[v][*next_idx].0;
                *next_idx += 1;
                if indices[w].is_none() {
                    indices[w] = Some(index);
                    lowlink[w] = index;
                    index += 1;
                    stack.push(w);
                    on_stack[w] = true;
                    call_stack.push((w, 0));
                } else if on_stack[w] {
                    lowlink[v] = lowlink[v].min(indices[w].unwrap());
                }
            } else {
                call_stack.pop();
                if let Some(&(parent, _)) = call_stack.last() {
                    lowlink[parent] = lowlink[parent].min(lowlink[v]);
                }
                if lowlink[v] == indices[v].unwrap() {
                    let mut scc = Vec::new();
                    while let Some(w) = stack.pop() {
                        on_stack[w] = false;
                        scc.push(w);
                        if w == v {
                            break;
                        }
                    }
                    sccs.push(scc);
                }
            }
        }
    }
    sccs
}

/// Returns true if the directed subgraph defined by `nodes` and `edges` contains a cycle.
fn subgraph_has_cycle<T>(nodes: &[usize], edges: &[(usize, usize, T)]) -> bool {
    if edges.is_empty() {
        return false;
    }
    let mut adj: HashMap<usize, Vec<usize>> = HashMap::new();
    for &(u, v, _) in edges {
        adj.entry(u).or_default().push(v);
    }
    let mut color: HashMap<usize, u8> = HashMap::with_capacity(nodes.len());
    for &start in nodes {
        if color.get(&start).copied().unwrap_or(0) != 0 {
            continue;
        }
        color.insert(start, 1);
        let mut frames: Vec<(usize, usize)> = vec![(start, 0)];
        while let Some((u, idx)) = frames.last_mut() {
            let u = *u;
            let neighbors = adj.get(&u).map_or(&[][..], Vec::as_slice);
            if *idx < neighbors.len() {
                let v = neighbors[*idx];
                *idx += 1;
                match color.get(&v).copied().unwrap_or(0) {
                    0 => {
                        color.insert(v, 1);
                        frames.push((v, 0));
                    }
                    1 => return true,
                    _ => {}
                }
            } else {
                frames.pop();
                color.insert(u, 2);
            }
        }
    }
    false
}

/// Returns the sole parameter index referenced by `expr`, or `None` if `expr`
/// references zero or multiple declared parameters.
fn sole_referenced_param(expr: &Expr, params: &[ParamDecl]) -> Option<usize> {
    let mut found: Option<usize> = None;
    let mut multiple = false;
    let mut shadowed: Vec<String> = Vec::new();
    collect_referenced_params(expr, params, &mut shadowed, &mut found, &mut multiple);
    if multiple { None } else { found }
}

fn collect_referenced_params(
    expr: &Expr,
    params: &[ParamDecl],
    shadowed: &mut Vec<String>,
    found: &mut Option<usize>,
    multiple: &mut bool,
) {
    if *multiple {
        return;
    }
    let record_name = |name: &str, shadowed: &[String], found: &mut Option<usize>, multiple: &mut bool| {
        if shadowed.iter().any(|s| s == name) {
            return;
        }
        if let Some(idx) = params.iter().position(|p| p.name.name == name) {
            match *found {
                None => *found = Some(idx),
                Some(prev) if prev != idx => *multiple = true,
                Some(_) => {}
            }
        }
    };
    match expr {
        Expr::Ident(id) => record_name(&id.name, shadowed, found, multiple),
        Expr::Number { width, .. } => {
            if let Some(w) = width {
                collect_referenced_params(w, params, shadowed, found, multiple);
            }
        }
        Expr::BitString { .. } | Expr::Error(_) => {}
        Expr::Tuple { elements, .. } => {
            for e in elements {
                collect_referenced_params(e, params, shadowed, found, multiple);
            }
        }
        Expr::Paren { expr, .. } => {
            collect_referenced_params(expr, params, shadowed, found, multiple);
        }
        Expr::Lambda {
            params: lparams,
            body,
            ..
        } => {
            let base_len = shadowed.len();
            for p in lparams {
                shadowed.push(p.name.clone());
            }
            collect_referenced_params(body, params, shadowed, found, multiple);
            shadowed.truncate(base_len);
        }
        Expr::LogicFn { assigns, body, .. } => {
            for a in assigns {
                collect_referenced_params(a, params, shadowed, found, multiple);
            }
            collect_referenced_params(body, params, shadowed, found, multiple);
        }
        Expr::Block(block) => {
            let base_len = shadowed.len();
            for stmt in &block.stmts {
                match stmt {
                    Stmt::Let { name, expr, .. } => {
                        collect_referenced_params(expr, params, shadowed, found, multiple);
                        shadowed.push(name.name.clone());
                    }
                    Stmt::ExprStmt { expr, .. } => {
                        collect_referenced_params(expr, params, shadowed, found, multiple);
                    }
                    _ => {}
                }
            }
            if let Some(tail) = &block.tail {
                collect_referenced_params(tail, params, shadowed, found, multiple);
            }
            shadowed.truncate(base_len);
        }
        Expr::If {
            cond,
            then_branch,
            else_branch,
            ..
        } => {
            let mut cur_cond = cond.as_ref();
            let mut cur_then = then_branch.as_ref();
            let mut cur_else = else_branch.as_deref();
            loop {
                collect_referenced_params(cur_cond, params, shadowed, found, multiple);
                collect_referenced_params(cur_then, params, shadowed, found, multiple);
                let Some(e) = cur_else else {
                    break;
                };
                if let Expr::If {
                    cond: next_c,
                    then_branch: next_t,
                    else_branch: next_e,
                    ..
                } = e
                {
                    cur_cond = next_c;
                    cur_then = next_t;
                    cur_else = next_e.as_deref();
                } else {
                    collect_referenced_params(e, params, shadowed, found, multiple);
                    break;
                }
            }
        }
        Expr::Case {
            scrutinee, arms, ..
        } => {
            collect_referenced_params(scrutinee, params, shadowed, found, multiple);
            for arm in arms {
                if let CasePattern::Expr(pe) = &arm.pattern {
                    collect_referenced_params(pe, params, shadowed, found, multiple);
                }
                collect_referenced_params(&arm.body, params, shadowed, found, multiple);
            }
        }
        Expr::Match {
            scrutinee, arms, ..
        } => {
            collect_referenced_params(scrutinee, params, shadowed, found, multiple);
            for arm in arms {
                let base_len = shadowed.len();
                if let MatchPattern::Variant {
                    binding: Some(b), ..
                } = &arm.pattern
                {
                    shadowed.push(b.name.clone());
                }
                collect_referenced_params(&arm.body, params, shadowed, found, multiple);
                shadowed.truncate(base_len);
            }
        }
        Expr::StructLit { target, fields, .. } => {
            if let Some(t) = target {
                collect_referenced_params(t, params, shadowed, found, multiple);
            }
            for f in fields {
                if let Some(v) = &f.value {
                    collect_referenced_params(v, params, shadowed, found, multiple);
                } else {
                    record_name(&f.name.name, shadowed, found, multiple);
                }
            }
        }
        Expr::FieldAccess { base, .. } => {
            if let Some(b) = base {
                collect_referenced_params(b, params, shadowed, found, multiple);
            }
        }
        Expr::Index { base, index, .. } => {
            collect_referenced_params(base, params, shadowed, found, multiple);
            collect_referenced_params(index, params, shadowed, found, multiple);
        }
        Expr::Call { callee, args, .. } | Expr::LogicCall { callee, args, .. } => {
            collect_referenced_params(callee, params, shadowed, found, multiple);
            for a in args {
                collect_referenced_params(a, params, shadowed, found, multiple);
            }
        }
        Expr::BitSelect { base, ranges, .. } => {
            collect_referenced_params(base, params, shadowed, found, multiple);
            for r in ranges {
                collect_referenced_params(&r.msb, params, shadowed, found, multiple);
                if let Some(lsb) = &r.lsb {
                    collect_referenced_params(lsb, params, shadowed, found, multiple);
                }
            }
        }
        Expr::Unary { operand, .. } => {
            collect_referenced_params(operand, params, shadowed, found, multiple);
        }
        Expr::Binary { lhs, rhs, .. } | Expr::Assign { lhs, rhs, .. } => {
            collect_referenced_params(lhs, params, shadowed, found, multiple);
            collect_referenced_params(rhs, params, shadowed, found, multiple);
        }
        Expr::Range { start, end, .. } => {
            collect_referenced_params(start, params, shadowed, found, multiple);
            collect_referenced_params(end, params, shadowed, found, multiple);
        }
        Expr::NamedArg { value, .. } => {
            collect_referenced_params(value, params, shadowed, found, multiple);
        }
        Expr::Ternary {
            cond,
            then_expr,
            else_expr,
            ..
        } => {
            collect_referenced_params(cond, params, shadowed, found, multiple);
            collect_referenced_params(then_expr, params, shadowed, found, multiple);
            collect_referenced_params(else_expr, params, shadowed, found, multiple);
        }
    }
}
