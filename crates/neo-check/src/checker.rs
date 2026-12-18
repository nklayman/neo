use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use neo_diag::{Diagnostic, FileId, Span};
use neo_syntax::{
    EnumDecl, InterfaceDecl, ModuleDecl, StructDecl, TopLevelItem, UnionDecl,
};
use neo_workspace::LoadedProgram;
use neo_z3::{BoolExpr, IntExpr, SymbolicVar, Validity, Z3Context, Z3Solver};

use crate::context::{IdGen, IdeCollector, LogicBlockCtx, ModuleCheckCtx};
use crate::hir::{CheckedHir, DeclOrigin, HirEnumLayout, HirResolution};
use crate::scope::Scope;
use crate::timing::{ClockDomain, ClockFamilyInfo, ClockRelation, TimingVal};
use crate::types::{
    AssignPath, DeclEntry, DeclId, DeclKind, DeclStore, InterfaceInstInfo, LogicTy, MetaVal,
    PortInfo, TypeArg, TypeWidthResolver,
};

/// Configuration options for symbolic checking.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CheckOptions {
    pub z3_timeout_ms: u32,
    pub z3_rlimit: Option<u32>,
    /// Collect IDE metadata (hovers, references, dot-completion targets).
    /// Set to `false` in batch CLI workflows to avoid unnecessary work.
    pub collect_ide_info: bool,
}

impl Default for CheckOptions {
    fn default() -> Self {
        Self {
            z3_timeout_ms: 2000,
            z3_rlimit: None,
            collect_ide_info: true,
        }
    }
}

/// Classification of a symbol in a file's symbol table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SymbolKind {
    Binding,
    Enum,
    Struct,
    Union,
    Interface,
    Module,
    ImportAlias,
}

impl From<DeclKind> for SymbolKind {
    fn from(kind: DeclKind) -> Self {
        match kind {
            DeclKind::Binding => Self::Binding,
            DeclKind::Enum => Self::Enum,
            DeclKind::Struct => Self::Struct,
            DeclKind::Union => Self::Union,
            DeclKind::Interface => Self::Interface,
            DeclKind::Module => Self::Module,
        }
    }
}

/// Metadata for a declared or re-exported symbol in a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SymbolInfo {
    pub name: String,
    pub kind: SymbolKind,
    pub is_public: bool,
    pub span: Span,
    pub name_span: Span,
    pub decl_id: DeclId,
}

/// Declared items and public exports for a single `.neo` file.
#[derive(Debug, Clone, Default)]
pub struct FileSymbolTable {
    pub file_id: Option<FileId>,
    pub declarations: HashMap<String, SymbolInfo>,
    pub exports: HashMap<String, SymbolInfo>,
    pub imports: HashMap<String, SymbolInfo>,
    pub order: Vec<String>,
}

/// Resolved use-to-definition link (powers LSP `textDocument/definition` & `textDocument/references`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SymbolRef {
    pub use_span: Span,
    pub def_span: Span,
}

/// Hover tooltip metadata recorded during type checking (powers LSP `textDocument/hover`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HoverInfo {
    pub span: Span,
    pub title: String,
    pub detail: String,
    pub doc_key: Option<&'static str>,
}

/// Classification of a completion candidate (powers LSP `textDocument/completion`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CompletionKind {
    Module,
    Struct,
    Union,
    Enum,
    Interface,
    Field,
    Variant,
    Port,
    Variable,
    Function,
    Type,
    Keyword,
}

/// A single completion candidate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletionItemInfo {
    pub label: String,
    pub kind: CompletionKind,
    pub detail: Option<String>,
}

/// Member completions available after `<expr>.` for a checked receiver expression.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DotTargetInfo {
    pub expr_span: Span,
    pub members: Vec<CompletionItemInfo>,
}

/// Inline type hint metadata recorded during type checking (powers LSP `textDocument/inlayHint`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InlayHintInfo {
    pub span: Span,
    pub label: String,
    pub tooltip: Option<String>,
}

/// Complete output of symbolically checking a [`LoadedProgram`].
#[derive(Debug, Clone)]
pub struct CheckedProgram {
    pub diagnostics: Vec<Diagnostic>,
    pub file_symbols: HashMap<FileId, FileSymbolTable>,
    pub references: Vec<SymbolRef>,
    pub hovers: Vec<HoverInfo>,
    pub dot_targets: Vec<DotTargetInfo>,
    pub inlay_hints: Vec<InlayHintInfo>,
    /// Typed HIR resolution map populated unconditionally for downstream passes (`neo-elab`).
    pub hir: CheckedHir,
}

impl CheckedProgram {
    pub fn has_errors(&self) -> bool {
        Diagnostic::has_errors(&self.diagnostics)
    }
}

type InstCacheKey = (DeclId, Vec<TypeArg>);
type ModuleInstCacheKey = (DeclId, Vec<TypeArg>, Vec<(u32, Option<u32>, BoolExpr)>);
type CachedStructField = (String, LogicTy, Span);
type CachedUnionVariant = (String, Option<LogicTy>, Span);

#[derive(Clone)]
pub(crate) struct CachedModuleInst {
    pub(crate) ports: HashMap<String, PortInfo>,
    pub(crate) port_order: Vec<String>,
    pub(crate) interfaces: HashMap<String, InterfaceInstInfo>,
    pub(crate) interface_order: Vec<String>,
    pub(crate) comb_feedthroughs: Vec<(String, String)>,
}

/// Central stateful checker driving symbolic validation across a loaded program.
pub(crate) struct Checker<'a> {
    pub(crate) program: &'a LoadedProgram,
    pub(crate) ctx: Z3Context,
    pub(crate) solver: Rc<Z3Solver>,
    pub(crate) decls: DeclStore,
    pub(crate) file_symbols: HashMap<FileId, FileSymbolTable>,
    pub(crate) file_scopes: HashMap<FileId, Scope>,
    pub(crate) diagnostics: Vec<Diagnostic>,
    pub(crate) hir: CheckedHir,
    pub(crate) ids: IdGen,
    pub(crate) ide: IdeCollector,
    pub(crate) mod_ctx: ModuleCheckCtx,
    pub(crate) reset_graph: crate::regs::ResetGraph,
    pub(crate) logic_ctx: LogicBlockCtx,
    pub(crate) active_getters: HashSet<(DeclId, String)>,
    pub(crate) expr_depth: usize,
    pub(crate) module_comb_feedthroughs: HashMap<DeclId, Vec<(String, String)>>,
    pub(crate) visiting_decls: Vec<(DeclId, Vec<crate::types::TypeArg>)>,
    pub(crate) module_inst_edges: HashMap<DeclId, Vec<DeclId>>,
    pub(crate) seen_clog2_args: Vec<IntExpr>,
    /// `(divisor, phase)` in root cycles recorded when a single-cycle trigger is created.
    pub(crate) trigger_schedules: HashMap<u32, (IntExpr, IntExpr)>,
    pub(crate) active_symbolic_params: Vec<SymbolicVar>,
    pub(crate) active_path_guards: Vec<BoolExpr>,
    pub(crate) active_loop_vars: Vec<IntExpr>,
    pub(crate) loop_domains: HashMap<IntExpr, (BoolExpr, IntExpr)>,
    pub(crate) struct_fields_cache: HashMap<InstCacheKey, Vec<CachedStructField>>,
    pub(crate) union_variants_cache: HashMap<InstCacheKey, Vec<CachedUnionVariant>>,
    pub(crate) module_inst_cache: HashMap<ModuleInstCacheKey, CachedModuleInst>,
}

impl<'a> Checker<'a> {
    pub(crate) fn new(program: &'a LoadedProgram, ctx: Z3Context, collect_ide_info: bool) -> Self {
        let solver = Rc::new(ctx.solver());
        // `program.diagnostics` already includes every visited file's parse_diagnostics
        // plus workspace-level import resolution diagnostics.
        let diagnostics = program.diagnostics.clone();
        Self {
            program,
            ctx,
            solver,
            decls: DeclStore::new(),
            file_symbols: HashMap::new(),
            file_scopes: HashMap::new(),
            diagnostics,
            hir: CheckedHir::default(),
            ids: IdGen::default(),
            ide: IdeCollector::new(collect_ide_info),
            mod_ctx: ModuleCheckCtx::default(),
            reset_graph: Default::default(),
            logic_ctx: LogicBlockCtx::default(),
            active_getters: HashSet::new(),
            expr_depth: 0,
            module_comb_feedthroughs: HashMap::new(),
            visiting_decls: Vec::new(),
            module_inst_edges: HashMap::new(),
            seen_clog2_args: Vec::new(),
            trigger_schedules: HashMap::new(),
            active_symbolic_params: Vec::new(),
            active_path_guards: Vec::new(),
            active_loop_vars: Vec::new(),
            loop_domains: HashMap::new(),
            struct_fields_cache: HashMap::new(),
            union_variants_cache: HashMap::new(),
            module_inst_cache: HashMap::new(),
        }
    }

    pub(crate) fn run(mut self) -> CheckedProgram {
        for &file_id in &self.program.topo_order {
            if self.ctx.is_cancelled() {
                break;
            }
            self.check_file(file_id);
        }
        self.check_control_resets();
        CheckedProgram {
            diagnostics: self.diagnostics,
            file_symbols: self.file_symbols,
            references: self.ide.references,
            hovers: self.ide.hovers,
            dot_targets: self.ide.dot_targets,
            inlay_hints: self.ide.inlay_hints,
            hir: self.hir,
        }
    }

    pub(crate) fn run_cancellable(mut self) -> Option<CheckedProgram> {
        for &file_id in &self.program.topo_order {
            if self.ctx.is_cancelled() {
                return None;
            }
            self.check_file(file_id);
        }
        if self.ctx.is_cancelled() {
            return None;
        }
        self.check_control_resets();
        Some(CheckedProgram {
            diagnostics: self.diagnostics,
            file_symbols: self.file_symbols,
            references: self.ide.references,
            hovers: self.ide.hovers,
            dot_targets: self.ide.dot_targets,
            inlay_hints: self.ide.inlay_hints,
            hir: self.hir,
        })
    }

    pub(crate) fn fresh_trigger(&mut self) -> u32 {
        self.ids.fresh_trigger()
    }

    pub(crate) fn fresh_generic(&mut self) -> u32 {
        self.ids.fresh_generic()
    }

    pub(crate) fn fresh_signal_id(&mut self) -> u32 {
        self.ids.fresh_signal_id()
    }

    pub(crate) fn fresh_inst_id(&mut self) -> u32 {
        self.ids.fresh_inst_id()
    }

    /// Creates a new root clock named `name` (`clk`, `t.clock`) provided by module parameter
    /// `param`. `has_reset` is known for `@top` clocks and symbolic otherwise.
    pub(crate) fn fresh_clock(
        &mut self,
        name: impl Into<String>,
        param: Option<String>,
        has_reset: Option<bool>,
    ) -> ClockDomain {
        let name = name.into();
        let id = self.ids.fresh_clock_id();
        let expr = self.ctx.fresh_int(&name);
        let has_reset = match has_reset {
            Some(b) => self.ctx.bool_val(b),
            None => self.ctx.fresh_bool(&format!("{name}.hasReset")),
        };
        ClockDomain::Clock {
            id,
            name,
            expr,
            param,
            has_reset,
            family: None,
            reset_source: None,
        }
    }

    /// Returns a positive Z3 integer representing the root-cycle period scale of clock `id`,
    /// creating and constraining `scale >= 1` on first request within the current module.
    pub(crate) fn ensure_clock_scale(&mut self, id: u32, expr: &IntExpr, label: &str) -> IntExpr {
        if let Some((_, scale)) = self.mod_ctx.clock_scales.get(&id) {
            return scale.clone();
        }
        let scale = self.ctx.fresh_int(&format!("{label}.scale"));
        let one = self.ctx.int_val(1);
        self.solver.assert(&scale.ge(&one));
        self.mod_ctx
            .clock_scales
            .insert(id, (expr.clone(), scale.clone()));
        scale
    }

    /// Returns the divided clock `source.divide(k, phase: p)` (§4.2 of the clocks spec), creating
    /// or reusing it within the current module.
    pub(crate) fn divided_clock(
        &mut self,
        source: &ClockDomain,
        k: IntExpr,
        p: IntExpr,
    ) -> ClockDomain {
        let ClockDomain::Clock {
            id: source_id,
            name: source_name,
            expr: source_expr,
            param,
            has_reset,
            reset_source,
            ..
        } = source
        else {
            return ClockDomain::Any;
        };

        if let Some((k1, p1)) = source.aligned_schedule(&self.ctx) {
            let one = self.ctx.int_val(1);
            let zero = self.ctx.int_val(0);
            let (divisor, phase) = if k1.as_i64() == Some(1) && p1.as_i64() == Some(0) {
                (k.clone(), p.clone())
            } else {
                (k1.mul(&k).simplify(), k1.mul(&p).add(&p1).simplify())
            };
            if k1.as_i64() == Some(1)
                && p1.as_i64() == Some(0)
                && self
                    .solver
                    .check_validity(&divisor.eq(&one).and(&phase.eq(&zero)))
                    == Validity::Valid
            {
                return source.clone();
            }
            let root = source.family_root().clone();
            let ClockDomain::Clock {
                id: root_id,
                name: root_name,
                expr: root_expr,
                reset_source: root_rs,
                ..
            } = &root
            else {
                return ClockDomain::Any;
            };
            let root_id = *root_id;
            let root_name = root_name.clone();
            let root_expr = root_expr.clone();
            let root_rs = *root_rs;

            if let Some(existing) = self.mod_ctx.divided_clocks.iter().find(|c| {
                let ClockDomain::Clock {
                    reset_source: crs, ..
                } = c
                else {
                    return false;
                };
                c.family_root().clone() == root
                    && *crs == *reset_source
                    && c.aligned_schedule(&self.ctx).is_some_and(|(dk, dp)| {
                        self.solver
                            .check_validity(&dk.eq(&divisor).and(&dp.eq(&phase)))
                            == Validity::Valid
                    })
            }) {
                return existing.clone();
            }

            let id = self.ids.fresh_clock_id();
            let name = match p.as_i64() {
                Some(0) => format!("{source_name}.divide({k})"),
                _ => format!("{source_name}.divide({k}, phase: {p})"),
            };
            let expr = self.ctx.fresh_int(&name);
            let root_scale = self.ensure_clock_scale(root_id, &root_expr, &root_name);
            let d_scale = root_scale.mul(&divisor).simplify();
            self.mod_ctx
                .clock_scales
                .insert(id, (expr.clone(), d_scale.clone()));

            // Equate `expr` with other aligned clocks in the same family and reset domain
            // according to `(divisor, phase)` equality so Z3 checks `where` clauses accurately.
            if *reset_source == root_rs {
                self.solver.assert(
                    &expr
                        .eq(&root_expr)
                        .eq(&divisor.eq(&one).and(&phase.eq(&zero))),
                );
            }
            for other in &self.mod_ctx.divided_clocks {
                if let ClockDomain::Clock {
                    expr: other_expr,
                    reset_source: other_rs,
                    ..
                } = other
                    && matches!(other.family_root(), ClockDomain::Clock { id: rid, .. } if *rid == root_id)
                    && *other_rs == *reset_source
                    && let Some((ok, op)) = other.aligned_schedule(&self.ctx)
                {
                    self.solver.assert(
                        &expr
                            .eq(other_expr)
                            .eq(&divisor.eq(&ok).and(&phase.eq(&op))),
                    );
                }
            }
            // Keep period scale congruent with Z3 clock equality across aligned clocks.
            if k1.as_i64() == Some(1) && p1.as_i64() == Some(0) {
                let _ = (source_id, source_expr);
            }

            let clock = ClockDomain::Clock {
                id,
                expr,
                name,
                param: param.clone(),
                has_reset: has_reset.clone(),
                family: Some(Box::new(ClockFamilyInfo {
                    root,
                    relation: ClockRelation::Aligned { divisor, phase },
                })),
                reset_source: *reset_source,
            };
            self.mod_ctx.divided_clocks.push(clock.clone());
            return clock;
        }

        // Gated clock divided by `(k, phase: p)` stays gated.
        if let Some((_, existing)) = self.mod_ctx.gated_divided_clocks.iter().find(|((sid, srs, sk, sp), _)| {
            *sid == *source_id
                && *srs == *reset_source
                && self.solver.check_validity(&sk.eq(&k).and(&sp.eq(&p))) == Validity::Valid
        }) {
            return existing.clone();
        }
        let id = self.ids.fresh_clock_id();
        let name = match p.as_i64() {
            Some(0) => format!("{source_name}.divide({k})"),
            _ => format!("{source_name}.divide({k}, phase: {p})"),
        };
        let clock = ClockDomain::Clock {
            id,
            expr: self.ctx.fresh_int(&name),
            name,
            param: param.clone(),
            has_reset: has_reset.clone(),
            family: Some(Box::new(ClockFamilyInfo {
                root: source.family_root().clone(),
                relation: ClockRelation::Gated,
            })),
            reset_source: *reset_source,
        };
        self.mod_ctx
            .gated_divided_clocks
            .push(((*source_id, *reset_source, k, p), clock.clone()));
        clock
    }

    fn is_divisible(&self, num: &IntExpr, den: &IntExpr) -> Validity {
        if den.as_i64() == Some(1) {
            return Validity::Valid;
        }
        let zero = self.ctx.int_val(0);
        if self.solver.check_validity(&num.eq(&zero)) == Validity::Valid
            || self.solver.check_validity(&num.eq(den)) == Validity::Valid
            || self.solver.check_validity(&num.eq(&den.neg())) == Validity::Valid
        {
            return Validity::Valid;
        }
        self.solver.check_validity(&num.modulo(den).eq(&zero))
    }

    /// Verifies in Z3 whether `trigger + offset` (measured in root cycles) falls on an edge of
    /// aligned clock `dst_clk`: `k2 | k1` and `k2 | (offset + p1 - p2)` (§4.3).
    pub(crate) fn check_instant_on_clock(
        &self,
        trigger: u32,
        offset: &IntExpr,
        dst_clk: &ClockDomain,
    ) -> Validity {
        let Some((k2, p2)) = dst_clk.aligned_schedule(&self.ctx) else {
            return Validity::Invalid;
        };
        if k2.as_i64() == Some(1) && p2.as_i64() == Some(0) {
            return Validity::Valid;
        }
        let (k1, p1) = self
            .trigger_schedules
            .get(&trigger)
            .cloned()
            .unwrap_or_else(|| (self.ctx.int_val(1), self.ctx.int_val(0)));
        let v_k = self.is_divisible(&k1, &k2);
        if v_k != Validity::Valid {
            return v_k;
        }
        let shift = offset.add(&p1).sub(&p2).simplify();
        self.is_divisible(&shift, &k2)
    }

    /// Returns the gated clock `source.gate(enable)` (§4.2 of the clocks spec), creating it on
    /// first use in the current module. `enable` identifies the enable signal: its name and
    /// declaration. A gated clock keeps its source's parameter (its port) and reset.
    pub(crate) fn gated_clock(
        &mut self,
        source: &ClockDomain,
        enable: (String, Option<Span>),
    ) -> ClockDomain {
        let ClockDomain::Clock {
            id: source_id,
            name: source_name,
            param,
            has_reset,
            reset_source,
            ..
        } = source
        else {
            return ClockDomain::Any;
        };
        let key = (*source_id, *reset_source, enable.0.clone(), enable.1);
        if let Some((_, clock)) = self.mod_ctx.gated_clocks.iter().find(|(k, _)| *k == key) {
            return clock.clone();
        }
        // Share the physical clock id when the same source clock and enable are gated both with
        // and without `withResetFrom`, since they tick on identical edges.
        let id = self
            .mod_ctx
            .gated_clocks
            .iter()
            .find(|((sid, _, ename, espan), _)| {
                *sid == *source_id && *ename == enable.0 && *espan == enable.1
            })
            .and_then(|(_, c)| match c {
                ClockDomain::Clock { id, .. } => Some(*id),
                ClockDomain::Any => None,
            })
            .unwrap_or_else(|| self.ids.fresh_clock_id());
        let name = format!("{source_name}.gate({})", enable.0);
        let clock = ClockDomain::Clock {
            id,
            expr: self.ctx.fresh_int(&name),
            name,
            param: param.clone(),
            has_reset: has_reset.clone(),
            family: Some(Box::new(ClockFamilyInfo {
                root: source.family_root().clone(),
                relation: ClockRelation::Gated,
            })),
            reset_source: *reset_source,
        };
        self.mod_ctx.gated_clocks.push((key, clock.clone()));
        clock
    }

    /// Returns `target.withResetFrom(source)` (§5.3 of the clocks spec), creating it on first
    /// use in the current module. Preserves `target`'s physical `id`, `param`, and `family` so
    /// signals interoperate freely while distinguishing resets via `reset_source`.
    pub(crate) fn reset_synced_clock(
        &mut self,
        target: &ClockDomain,
        source: &ClockDomain,
    ) -> ClockDomain {
        let (
            ClockDomain::Clock {
                id: tid,
                name: tname,
                param: tparam,
                family: tfamily,
                ..
            },
            ClockDomain::Clock {
                id: sid,
                name: sname,
                reset_source: srs,
                ..
            },
        ) = (target, source)
        else {
            return ClockDomain::Any;
        };
        let key = (*tid, *sid, *srs);
        if let Some((_, clock)) = self
            .mod_ctx
            .reset_synced_clocks
            .iter()
            .find(|(k, _)| *k == key)
        {
            return clock.clone();
        }
        let sync_id = self.ids.fresh_clock_id();
        let name = format!("{tname}.withResetFrom({sname})");
        let clock = ClockDomain::Clock {
            id: *tid,
            expr: self.ctx.fresh_int(&name),
            name,
            param: tparam.clone(),
            has_reset: self.ctx.bool_val(true),
            family: tfamily.clone(),
            reset_source: Some(sync_id),
        };
        self.mod_ctx.reset_synced_clocks.push((key, clock.clone()));
        clock
    }

    pub(crate) fn emit_error(&mut self, code: &'static str, span: Span, msg: impl Into<String>) {
        self.diagnostics.push(Diagnostic::error(code, span, msg));
    }

    pub(crate) fn format_counterexample_note(&self, cond: &BoolExpr) -> Option<String> {
        let ce = self
            .solver
            .counterexample(cond, &self.active_symbolic_params)?;
        let assignments: Vec<String> = ce
            .into_iter()
            .map(|(name, val)| format!("`{name} = {val}`"))
            .collect();
        Some(format!("for example, when {}", assignments.join(", ")))
    }

    pub(crate) fn attach_counterexample(&self, diag: &mut Diagnostic, cond: &BoolExpr) {
        if let Some(note) = self.format_counterexample_note(cond) {
            diag.notes.push(note);
        }
    }

    pub(crate) fn emit_error_with_counterexample(
        &mut self,
        code: &'static str,
        span: Span,
        msg: impl Into<String>,
        cond: &BoolExpr,
    ) {
        let mut diag = Diagnostic::error(code, span, msg);
        self.attach_counterexample(&mut diag, cond);
        self.diagnostics.push(diag);
    }

    pub(crate) fn emit_error_with_opt_counterexample(
        &mut self,
        code: &'static str,
        span: Span,
        msg: impl Into<String>,
        cond: Option<&BoolExpr>,
    ) {
        let mut diag = Diagnostic::error(code, span, msg);
        if let Some(c) = cond {
            self.attach_counterexample(&mut diag, c);
        }
        self.diagnostics.push(diag);
    }

    pub(crate) fn emit_warning(&mut self, code: &'static str, span: Span, msg: impl Into<String>) {
        self.diagnostics.push(Diagnostic::warning(code, span, msg));
    }

    pub(crate) fn record_ref(&mut self, use_span: Span, def_span: Span) {
        self.ide.record_ref(use_span, def_span);
    }

    /// Runs `f` with a fresh [`ModuleCheckCtx`] scoped to `decl_id`, returning `(result, final_mod_ctx)`
    /// and restoring the outer module and guard-read contexts unconditionally.
    pub(crate) fn with_module_ctx<R>(
        &mut self,
        decl_id: DeclId,
        f: impl FnOnce(&mut Self) -> R,
    ) -> (R, ModuleCheckCtx) {
        let prev_mod = std::mem::replace(
            &mut self.mod_ctx,
            ModuleCheckCtx {
                current_module: Some(decl_id),
                ..ModuleCheckCtx::default()
            },
        );
        let prev_guard_reads = std::mem::take(&mut self.logic_ctx.active_guard_reads);
        let prev_comb_sink = self.logic_ctx.comb_read_sink.take();
        let res = f(self);
        let finished = std::mem::replace(&mut self.mod_ctx, prev_mod);
        self.logic_ctx.active_guard_reads = prev_guard_reads;
        self.logic_ctx.comb_read_sink = prev_comb_sink;
        (res, finished)
    }

    /// Runs `f` inside a fresh [`LogicBlockCtx`] (for `comb`, `seq`, or `logic fn` bodies),
    /// returning `(result, final_logic_ctx)` and restoring the previous context unconditionally.
    pub(crate) fn with_logic_block_ctx<R>(
        &mut self,
        next: LogicBlockCtx,
        f: impl FnOnce(&mut Self) -> R,
    ) -> (R, LogicBlockCtx) {
        let prev = std::mem::replace(&mut self.logic_ctx, next);
        let res = f(self);
        let finished = std::mem::replace(&mut self.logic_ctx, prev);
        (res, finished)
    }

    /// Runs `f` with `logic_ctx.in_assign_lhs = flag`, restoring the previous value afterward.
    pub(crate) fn with_assign_lhs<R>(&mut self, flag: bool, f: impl FnOnce(&mut Self) -> R) -> R {
        let prev = self.logic_ctx.in_assign_lhs;
        self.logic_ctx.in_assign_lhs = flag;
        let res = f(self);
        self.logic_ctx.in_assign_lhs = prev;
        res
    }

    /// Runs `f` with `logic_ctx.in_projection_base = flag`, restoring the previous value afterward.
    pub(crate) fn with_projection_base<R>(
        &mut self,
        flag: bool,
        f: impl FnOnce(&mut Self) -> R,
    ) -> R {
        let prev = self.logic_ctx.in_projection_base;
        self.logic_ctx.in_projection_base = flag;
        let res = f(self);
        self.logic_ctx.in_projection_base = prev;
        res
    }

    /// Runs `f` with optional guard timing & read sets pushed onto `logic_ctx`, popping them afterward.
    pub(crate) fn with_guard<R>(
        &mut self,
        timing: Option<(TimingVal, Span)>,
        reads: Option<Vec<AssignPath>>,
        f: impl FnOnce(&mut Self) -> R,
    ) -> R {
        let pushed_timing = if let Some(t) = timing {
            self.logic_ctx.active_guard_timings.push(t);
            true
        } else {
            false
        };
        let pushed_reads = if let Some(r) = reads {
            self.logic_ctx.active_guard_reads.push(r);
            true
        } else {
            false
        };
        let res = f(self);
        if pushed_reads {
            self.logic_ctx.active_guard_reads.pop();
        }
        if pushed_timing {
            self.logic_ctx.active_guard_timings.pop();
        }
        res
    }

    /// Runs `f` inside a pushed Z3 solver scope, guaranteeing rollback even on early return.
    pub(crate) fn with_solver_scope<R>(&mut self, f: impl FnOnce(&mut Self) -> R) -> R {
        let prev_clog2_len = self.seen_clog2_args.len();
        let prev_params_len = self.active_symbolic_params.len();
        let solver = Rc::clone(&self.solver);
        let res = solver.with_scope(|_| f(self));
        self.seen_clog2_args.truncate(prev_clog2_len);
        self.active_symbolic_params.truncate(prev_params_len);
        res
    }

    /// Returns the conjunction of all active compile-time path guards (enclosing `for` loop
    /// bounds and symbolic `if` conditions), or `None` if unconditional.
    pub(crate) fn current_path_guard(&self) -> Option<BoolExpr> {
        self.active_path_guards
            .iter()
            .cloned()
            .reduce(|acc, g| acc.and(&g))
    }

    /// Stamps `path` with the currently active compile-time path guards and enclosing loop vars.
    pub(crate) fn stamp_path(&self, path: &AssignPath) -> AssignPath {
        let guard = self.current_path_guard();
        if guard.is_none() && self.active_loop_vars.is_empty() {
            path.clone()
        } else {
            path.with_context(guard.as_ref(), &self.active_loop_vars)
        }
    }

    /// Runs `f` inside a pushed solver scope with `guard` asserted and added to `active_path_guards`.
    pub(crate) fn with_path_guard<R>(
        &mut self,
        guard: BoolExpr,
        f: impl FnOnce(&mut Self) -> R,
    ) -> R {
        self.with_solver_scope(|this| {
            this.solver.assert(&guard);
            this.active_path_guards.push(guard);
            let res = f(this);
            this.active_path_guards.pop();
            res
        })
    }

    /// Checks a Boolean condition in Z3; emits `invalid_code` on `Invalid` or `solver_unknown` on `Unknown`.
    pub(crate) fn require_valid(
        &mut self,
        cond: &BoolExpr,
        span: Span,
        invalid_code: &'static str,
        invalid_msg: impl FnOnce() -> String,
    ) -> bool {
        match self.solver.check_validity(cond) {
            Validity::Valid => true,
            Validity::Invalid => {
                self.emit_error_with_counterexample(invalid_code, span, invalid_msg(), cond);
                false
            }
            Validity::Unknown => {
                if !self.ctx.is_cancelled() {
                    self.emit_error(
                        "solver_unknown",
                        span,
                        format!("Z3 solver could not decide constraint `{cond}`."),
                    );
                }
                false
            }
        }
    }

    /// Computes `clog2(arg)` and asserts any symbolic ground and pairwise axioms into the
    /// current solver scope (deduplicating repeated assertions for identical AST arguments).
    pub(crate) fn clog2_with_axioms(&mut self, arg: &IntExpr) -> IntExpr {
        let (expr, axioms) = self.ctx.clog2(arg);
        if !axioms.is_empty() && !self.seen_clog2_args.contains(arg) {
            for ax in &axioms {
                self.solver.assert(ax);
            }
            for prev in &self.seen_clog2_args {
                for pax in self.ctx.clog2_pair_axioms(prev, arg) {
                    self.solver.assert(&pax);
                }
            }
            self.seen_clog2_args.push(arg.clone());
        }
        expr
    }

    pub(crate) fn get_enum_decl(&self, id: DeclId) -> &'a EnumDecl {
        let entry = self.decls.get(id);
        let unit = &self.program.files[&entry.file_id];
        match &unit.ast.items[entry.item_index] {
            TopLevelItem::Enum(d) => d,
            _ => unreachable!("DeclId {:?} is not an Enum", id),
        }
    }

    pub(crate) fn get_struct_decl(&self, id: DeclId) -> &'a StructDecl {
        let entry = self.decls.get(id);
        let unit = &self.program.files[&entry.file_id];
        match &unit.ast.items[entry.item_index] {
            TopLevelItem::Struct(d) => d,
            _ => unreachable!("DeclId {:?} is not a Struct", id),
        }
    }

    pub(crate) fn get_union_decl(&self, id: DeclId) -> &'a UnionDecl {
        let entry = self.decls.get(id);
        let unit = &self.program.files[&entry.file_id];
        match &unit.ast.items[entry.item_index] {
            TopLevelItem::Union(d) => d,
            _ => unreachable!("DeclId {:?} is not a Union", id),
        }
    }

    pub(crate) fn get_interface_decl(&self, id: DeclId) -> &'a InterfaceDecl {
        let entry = self.decls.get(id);
        let unit = &self.program.files[&entry.file_id];
        match &unit.ast.items[entry.item_index] {
            TopLevelItem::Interface(d) => d,
            _ => unreachable!("DeclId {:?} is not an Interface", id),
        }
    }

    pub(crate) fn get_module_decl(&self, id: DeclId) -> &'a ModuleDecl {
        let entry = self.decls.get(id);
        let unit = &self.program.files[&entry.file_id];
        match &unit.ast.items[entry.item_index] {
            TopLevelItem::Module(d) => d,
            _ => unreachable!("DeclId {:?} is not a Module", id),
        }
    }

    fn check_file(&mut self, file_id: FileId) {
        let Some(unit) = self.program.files.get(&file_id) else {
            return;
        };
        let ast = &unit.ast;

        let mut scope = self.make_global_scope();
        let mut table = FileSymbolTable {
            file_id: Some(file_id),
            declarations: HashMap::new(),
            exports: HashMap::new(),
            imports: HashMap::new(),
            order: Vec::new(),
        };

        // Track names declared in this file's top-level namespace (imports + items) for duplicate checks.
        let mut local_spans: HashMap<String, Span> = HashMap::new();
        let mut file_hir_bindings: Vec<(String, DeclOrigin)> = Vec::new();

        // 1. Resolve imports.
        for (import_idx, import_decl) in ast.imports.iter().enumerate() {
            match self.program.resolved_imports.get(&(file_id, import_idx)) {
                Some(Ok(target_file_id)) => {
                    let target_table = self.file_symbols.get(target_file_id).cloned();
                    for item in &import_decl.items {
                        let local = item.local_name();
                        let sym_name = &item.symbol.name;

                        if let Some(&prev_span) = local_spans.get(&local.name) {
                            self.diagnostics.push(
                                Diagnostic::error(
                                    "duplicate_declaration",
                                    local.span,
                                    format!(
                                        "The name `{}` has already been declared in this file.",
                                        local.name
                                    ),
                                )
                                .with_related(prev_span, "first declared here"),
                            );
                            continue;
                        }

                        let Some(ref target_table) = target_table else {
                            local_spans.insert(local.name.clone(), local.span);
                            scope.insert(local.name.clone(), MetaVal::Invalid, Some(local.span));
                            continue;
                        };

                        if let Some(exported) = target_table.exports.get(sym_name) {
                            self.record_ref(item.symbol.span, exported.name_span);
                            if let Some(ref alias) = item.alias {
                                self.record_ref(alias.span, exported.name_span);
                            }
                            self.record_decl_hover(item.symbol.span, exported.decl_id);
                            if let Some(ref alias) = item.alias {
                                self.record_decl_hover(alias.span, exported.decl_id);
                            }
                            local_spans.insert(local.name.clone(), local.span);
                            let meta = self.decl_to_scope_val(exported.decl_id);
                            self.record_dot_target(local.span, &meta);
                            scope.insert(local.name.clone(), meta, Some(exported.name_span));
                            if let Some(origin) = self.hir.decls.get(&exported.decl_id).cloned() {
                                self.hir.record_resolution(
                                    item.symbol.span,
                                    HirResolution::DeclRef(origin.clone()),
                                );
                                file_hir_bindings.push((local.name.clone(), origin));
                            }

                            let orig_kind = SymbolKind::from(self.decls.get(exported.decl_id).kind);
                            table.imports.insert(
                                local.name.clone(),
                                SymbolInfo {
                                    name: local.name.clone(),
                                    kind: orig_kind,
                                    is_public: import_decl.is_public,
                                    span: item.span,
                                    name_span: exported.name_span,
                                    decl_id: exported.decl_id,
                                },
                            );

                            if import_decl.is_public {
                                let reexport_info = SymbolInfo {
                                    name: local.name.clone(),
                                    kind: SymbolKind::ImportAlias,
                                    is_public: true,
                                    span: item.span,
                                    name_span: exported.name_span,
                                    decl_id: exported.decl_id,
                                };
                                table.exports.insert(local.name.clone(), reexport_info);
                            }
                        } else if let Some(private_sym) = target_table.declarations.get(sym_name) {
                            self.diagnostics.push(
                                Diagnostic::error(
                                    "private_import",
                                    item.symbol.span,
                                    format!(
                                        "Cannot import private symbol `{sym_name}`; mark it `pub` to export it."
                                    ),
                                )
                                .with_related(private_sym.name_span, "declared here (not `pub`)"),
                            );
                            local_spans.insert(local.name.clone(), local.span);
                            scope.insert(local.name.clone(), MetaVal::Invalid, Some(local.span));
                        } else {
                            self.emit_error(
                                "unknown_import",
                                item.symbol.span,
                                format!("Symbol `{sym_name}` does not exist in the imported module."),
                            );
                            local_spans.insert(local.name.clone(), local.span);
                            scope.insert(local.name.clone(), MetaVal::Invalid, Some(local.span));
                        }
                    }
                }
                _ => {
                    // File-level import error already reported by `neo-workspace`;
                    // bind placeholders to suppress cascading `unknown_identifier` errors.
                    for item in &import_decl.items {
                        let local = item.local_name();
                        if !local_spans.contains_key(&local.name) {
                            local_spans.insert(local.name.clone(), local.span);
                            scope.insert(local.name.clone(), MetaVal::Invalid, Some(local.span));
                        }
                    }
                }
            }
        }

        // 2. Register all top-level items before checking their bodies (enables forward references).
        let mut item_decls: Vec<(usize, DeclId)> = Vec::new();
        for (item_idx, item) in ast.items.iter().enumerate() {
            let ident = item.name();
            let kind = match item {
                TopLevelItem::Binding(_) => DeclKind::Binding,
                TopLevelItem::Enum(_) => DeclKind::Enum,
                TopLevelItem::Struct(_) => DeclKind::Struct,
                TopLevelItem::Union(_) => DeclKind::Union,
                TopLevelItem::Interface(_) => DeclKind::Interface,
                TopLevelItem::Module(_) => DeclKind::Module,
            };

            if let Some(&prev_span) = local_spans.get(&ident.name) {
                self.diagnostics.push(
                    Diagnostic::error(
                        "duplicate_declaration",
                        ident.span,
                        format!(
                            "The name `{}` has already been declared in this file.",
                            ident.name
                        ),
                    )
                    .with_related(prev_span, "first declared here"),
                );
                continue;
            }

            let decl_id = self.decls.insert(DeclEntry {
                id: DeclId(0),
                file_id,
                item_index: item_idx,
                kind,
                name: ident.name.clone(),
                is_public: item.is_public(),
                span: item.span(),
                name_span: ident.span,
            });

            let is_top = matches!(item, TopLevelItem::Module(m) if m.is_top);
            let origin = DeclOrigin {
                decl_id,
                file_id,
                item_index: item_idx,
                kind,
                name: ident.name.clone(),
                name_span: ident.span,
                is_top,
            };
            self.hir.decls.insert(decl_id, origin.clone());
            file_hir_bindings.push((ident.name.clone(), origin.clone()));
            if file_id == self.program.entry_file && kind == DeclKind::Module {
                if is_top {
                    self.hir.top_modules.push(origin.clone());
                }
                self.hir.entry_modules.insert(ident.name.clone(), origin);
            }
            if let TopLevelItem::Enum(enum_decl) = item {
                let width = if enum_decl.variants.is_empty() {
                    0
                } else {
                    let max_val = enum_decl.variants.iter().map(|v| v.value).max().unwrap_or(0);
                    if max_val == 0 {
                        1
                    } else {
                        128 - max_val.leading_zeros()
                    }
                };
                let variants = enum_decl
                    .variants
                    .iter()
                    .map(|v| (v.name.name.clone(), v.value as u64))
                    .collect();
                self.hir
                    .enum_layouts
                    .insert((file_id, item_idx), HirEnumLayout { width, variants });
            }

            let info = SymbolInfo {
                name: ident.name.clone(),
                kind: SymbolKind::from(kind),
                is_public: item.is_public(),
                span: item.span(),
                name_span: ident.span,
                decl_id,
            };

            local_spans.insert(ident.name.clone(), ident.span);
            table.order.push(ident.name.clone());
            table.declarations.insert(ident.name.clone(), info.clone());
            if item.is_public() {
                table.exports.insert(ident.name.clone(), info);
            }

            let meta = if let TopLevelItem::Binding(b) = item {
                self.file_scopes.insert(file_id, scope.clone());
                let value = self.eval_expr(&b.expr, &scope, None);
                if !matches!(
                    value,
                    MetaVal::UInt(_) | MetaVal::Bool(_) | MetaVal::LogicType(_) | MetaVal::Invalid
                ) {
                    self.emit_error(
                        "invalid_binding",
                        b.span,
                        "File-level bindings require UInt, Bool or LogicType.",
                    );
                    MetaVal::Invalid
                } else {
                    self.record_meta_val_hover(ident.span, &ident.name, &value);
                    value
                }
            } else {
                self.decl_to_scope_val(decl_id)
            };
            scope.insert(ident.name.clone(), meta, Some(ident.span));
            item_decls.push((item_idx, decl_id));
        }

        self.hir.file_bindings.insert(file_id, file_hir_bindings);
        self.file_symbols.insert(file_id, table);
        self.file_scopes.insert(file_id, scope.clone());

        // 3. Validate each top-level declaration body.
        for (_item_idx, decl_id) in item_decls {
            if self.ctx.is_cancelled() {
                return;
            }
            let kind = self.decls.get(decl_id).kind;
            match kind {
                DeclKind::Binding => {}
                DeclKind::Enum => self.check_enum(decl_id),
                DeclKind::Struct => self.check_struct(decl_id, &scope),
                DeclKind::Union => self.check_union(decl_id, &scope),
                DeclKind::Interface => self.check_interface(decl_id, &scope),
                DeclKind::Module => self.check_module(decl_id, &scope),
            }
        }
    }

    /// Converts a top-level declaration into its scope value.
    ///
    /// - `Enum` -> `LogicType(Enum(id))` directly.
    /// - 0-param `Struct` / `Union` -> `LogicType(...)` directly.
    /// - 0-param `Interface` -> `DeclRef(id)` (resolved on lookup so forward-referenced
    ///   interfaces can evaluate their field types lazily!).
    /// - Parameterized declarations & all `Module`s -> `DeclRef(id)`.
    pub(crate) fn decl_to_scope_val(&self, id: DeclId) -> MetaVal {
        let entry = self.decls.get(id);
        match entry.kind {
            DeclKind::Binding => self
                .file_scopes
                .get(&entry.file_id)
                .and_then(|s| s.lookup(&entry.name))
                .map(|b| b.val.clone())
                .unwrap_or(MetaVal::Invalid),
            DeclKind::Enum => MetaVal::LogicType(LogicTy::Enum(id)),
            DeclKind::Struct => {
                let d = self.get_struct_decl(id);
                if d.params.params.is_empty() {
                    MetaVal::LogicType(LogicTy::Struct {
                        decl: id,
                        args: Vec::new(),
                    })
                } else {
                    MetaVal::DeclRef(id)
                }
            }
            DeclKind::Union => {
                let d = self.get_union_decl(id);
                if d.params.params.is_empty() {
                    MetaVal::LogicType(LogicTy::Union {
                        decl: id,
                        args: Vec::new(),
                    })
                } else {
                    MetaVal::DeclRef(id)
                }
            }
            DeclKind::Interface | DeclKind::Module => MetaVal::DeclRef(id),
        }
    }

    pub(crate) fn resolve_timing_expr(&mut self, expr: &neo_syntax::TimingExpr, scope: &Scope) -> TimingVal {
        match expr {
            neo_syntax::TimingExpr::Constant(_) => TimingVal::Constant,
            neo_syntax::TimingExpr::SingleCycle { expr, span } => {
                match self.eval_expr(expr, scope, None) {
                    MetaVal::Timing(t) => t,
                    MetaVal::Invalid => TimingVal::Invalid,
                    other => {
                        self.emit_error(
                            "type_mismatch",
                            *span,
                            format!(
                                "Expected a `Timing` expression, but got `{}`.",
                                other.kind_name()
                            ),
                        );
                        TimingVal::Invalid
                    }
                }
            }
        }
    }

    pub(crate) fn resolve_logic_type_opt(
        &mut self,
        ty_expr: Option<&neo_syntax::Expr>,
        scope: &Scope,
    ) -> LogicTy {
        match ty_expr {
            None => LogicTy::Bits(self.ctx.int_val(1)),
            Some(expr) => self.resolve_logic_type(expr, scope),
        }
    }

    pub(crate) fn resolve_logic_type(&mut self, expr: &neo_syntax::Expr, scope: &Scope) -> LogicTy {
        if let neo_syntax::Expr::Ident(id) = expr
            && id.name == "Clock"
            && scope.lookup("Clock").is_none()
        {
            self.emit_error(
                "clock_not_logic_type",
                expr.span(),
                "`Clock` is a compile-time type, not a logic type. Take input clocks as module parameters: `module M(clk: Clock)`.",
            );
            return LogicTy::Invalid;
        }
        match self.eval_expr(expr, scope, None) {
            MetaVal::LogicType(ty) => ty,
            MetaVal::Invalid => LogicTy::Invalid,
            other => {
                self.emit_error(
                    "type_mismatch",
                    expr.span(),
                    format!(
                        "Expected a `LogicType`, but got `{}`.",
                        other.kind_name()
                    ),
                );
                LogicTy::Invalid
            }
        }
    }

    /// Computes symbolic bit width of `ty`.
    pub(crate) fn compute_bit_width(&mut self, ty: &LogicTy) -> Option<IntExpr> {
        let ctx = self.ctx.clone();
        crate::types::bit_width(ty, self, &ctx)
    }

    /// Formats a [`LogicTy`] using declaration, generic parameter, and timing trigger names.
    pub(crate) fn format_ty(&self, ty: &LogicTy) -> String {
        crate::types::format_logic_ty_with_names(
            ty,
            &self.decls,
            &self.ids.generic_names,
            &self.ids.trigger_names,
        )
    }

    /// Formats a [`TypeArg`] using declaration, generic parameter, and timing trigger names.
    pub(crate) fn format_type_arg(&self, arg: &TypeArg) -> String {
        crate::types::format_type_arg_with_names(
            arg,
            &self.decls,
            &self.ids.generic_names,
            &self.ids.trigger_names,
        )
    }

    /// Formats a [`TimingVal`] for diagnostics using recorded trigger names where available.
    pub(crate) fn format_timing(&self, timing: &TimingVal) -> String {
        timing.format_with_names(&self.ids.trigger_names)
    }
}

impl TypeWidthResolver for Checker<'_> {
    fn enum_bit_width(&self, decl: DeclId) -> i64 {
        let d = self.get_enum_decl(decl);
        let max_val = d.variants.iter().map(|v| v.value).max().unwrap_or(0);
        if max_val == 0 {
            1
        } else {
            (128 - max_val.leading_zeros()) as i64
        }
    }

    fn struct_field_types(&mut self, decl: DeclId, args: &[TypeArg]) -> Option<Vec<LogicTy>> {
        let fields = self.instantiate_struct_fields(decl, args)?;
        Some(fields.into_iter().map(|(_, ty, _)| ty).collect())
    }

    fn union_variant_payloads(
        &mut self,
        decl: DeclId,
        args: &[TypeArg],
    ) -> Option<Vec<Option<LogicTy>>> {
        let variants = self.instantiate_union_variants(decl, args)?;
        Some(variants.into_iter().map(|(_, p, _)| p).collect())
    }

    fn generic_type_name(&self, id: u32) -> Option<&str> {
        self.ids.generic_names.get(&id).map(String::as_str)
    }
}
