use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use neo_diag::{Diagnostic, FileId, Span};
use neo_syntax::{
    EnumDecl, InterfaceDecl, ModuleDecl, StructDecl, TopLevelItem, UnionDecl,
};
use neo_workspace::LoadedProgram;
use neo_z3::{BoolExpr, IntExpr, Validity, Z3Context, Z3Solver};

use crate::assign::AssignTracker;
use crate::module::{CombReadState, ModuleCombEdge, ModuleSink};
use crate::scope::Scope;
use crate::timing::{ClockDomain, TimingVal};
use crate::types::{
    DeclEntry, DeclId, DeclKind, DeclStore, LogicTy, MetaVal, TypeArg, TypeWidthResolver,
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
}

impl CheckedProgram {
    pub fn has_errors(&self) -> bool {
        Diagnostic::has_errors(&self.diagnostics)
    }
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
    pub(crate) references: Vec<SymbolRef>,
    pub(crate) hovers: Vec<HoverInfo>,
    pub(crate) dot_targets: Vec<DotTargetInfo>,
    pub(crate) inlay_hints: Vec<InlayHintInfo>,
    pub(crate) trigger_names: HashMap<u32, String>,
    pub(crate) generic_names: HashMap<u32, String>,
    pub(crate) suppress_ide_info: bool,
    pub(crate) next_trigger: u32,
    pub(crate) next_generic: u32,
    pub(crate) next_signal_id: u32,
    pub(crate) next_inst_id: u32,
    pub(crate) next_clock_id: u32,
    pub(crate) clock_names: HashMap<u32, String>,
    pub(crate) derived_clock_ids: HashMap<String, u32>,
    pub(crate) active_getters: HashSet<(DeclId, String)>,
    pub(crate) active_module_assigns: Option<AssignTracker>,
    pub(crate) active_module_sinks: Vec<ModuleSink>,
    pub(crate) active_seq_clock: Option<ClockDomain>,
    pub(crate) in_assign_lhs: bool,
    pub(crate) in_logic_block: bool,
    pub(crate) in_projection_base: bool,
    pub(crate) expr_depth: usize,
    pub(crate) active_comb_reads: Option<CombReadState>,
    pub(crate) active_guard_timings: Vec<(TimingVal, Span)>,
    pub(crate) active_guard_reads: Vec<Vec<crate::types::AssignPath>>,
    pub(crate) active_comb_edges: Vec<ModuleCombEdge>,
    pub(crate) comb_read_sink: Option<Vec<crate::types::AssignPath>>,
    pub(crate) module_comb_feedthroughs: HashMap<DeclId, Vec<(String, String)>>,
    pub(crate) active_logic_fn_capture: Option<crate::types::LogicFnCaptureState>,
    pub(crate) visiting_decls: Vec<(DeclId, Vec<crate::types::TypeArg>)>,
    pub(crate) current_module: Option<DeclId>,
    pub(crate) module_inst_edges: HashMap<DeclId, Vec<DeclId>>,
    pub(crate) seen_clog2_args: Vec<IntExpr>,
    pub(crate) struct_fields_cache: HashMap<String, Vec<(String, LogicTy, Span)>>,
    pub(crate) union_variants_cache: HashMap<String, Vec<(String, Option<LogicTy>, Span)>>,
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
            references: Vec::new(),
            hovers: Vec::new(),
            dot_targets: Vec::new(),
            inlay_hints: Vec::new(),
            trigger_names: HashMap::new(),
            generic_names: HashMap::new(),
            suppress_ide_info: !collect_ide_info,
            next_trigger: 0,
            next_generic: 0,
            next_signal_id: 0,
            next_inst_id: 0,
            next_clock_id: 0,
            clock_names: HashMap::new(),
            derived_clock_ids: HashMap::new(),
            active_getters: HashSet::new(),
            active_module_assigns: None,
            active_module_sinks: Vec::new(),
            active_seq_clock: None,
            in_assign_lhs: false,
            in_logic_block: false,
            in_projection_base: false,
            expr_depth: 0,
            active_comb_reads: None,
            active_guard_timings: Vec::new(),
            active_guard_reads: Vec::new(),
            active_comb_edges: Vec::new(),
            comb_read_sink: None,
            module_comb_feedthroughs: HashMap::new(),
            active_logic_fn_capture: None,
            visiting_decls: Vec::new(),
            current_module: None,
            module_inst_edges: HashMap::new(),
            seen_clog2_args: Vec::new(),
            struct_fields_cache: HashMap::new(),
            union_variants_cache: HashMap::new(),
        }
    }

    pub(crate) fn run(mut self) -> CheckedProgram {
        for &file_id in &self.program.topo_order {
            self.check_file(file_id);
        }
        CheckedProgram {
            diagnostics: self.diagnostics,
            file_symbols: self.file_symbols,
            references: self.references,
            hovers: self.hovers,
            dot_targets: self.dot_targets,
            inlay_hints: self.inlay_hints,
        }
    }

    pub(crate) fn fresh_trigger(&mut self) -> u32 {
        let id = self.next_trigger;
        self.next_trigger += 1;
        id
    }

    pub(crate) fn fresh_generic(&mut self) -> u32 {
        let id = self.next_generic;
        self.next_generic += 1;
        id
    }

    pub(crate) fn fresh_signal_id(&mut self) -> u32 {
        let id = self.next_signal_id;
        self.next_signal_id += 1;
        id
    }

    pub(crate) fn fresh_inst_id(&mut self) -> u32 {
        let id = self.next_inst_id;
        self.next_inst_id += 1;
        id
    }

    pub(crate) fn fresh_clock_id(&mut self, name: impl Into<String>) -> u32 {
        let id = self.next_clock_id;
        self.next_clock_id += 1;
        self.clock_names.insert(id, name.into());
        id
    }

    pub(crate) fn clock_domain_for_id(&self, id: u32) -> ClockDomain {
        let name = self
            .clock_names
            .get(&id)
            .cloned()
            .unwrap_or_else(|| format!("clk#{id}"));
        ClockDomain::Signal { id, name }
    }

    pub(crate) fn derived_clock_id_for_path(&mut self, path: &crate::types::AssignPath) -> u32 {
        let key = format!("{path:?}");
        if let Some(&cid) = self.derived_clock_ids.get(&key) {
            return cid;
        }
        let cid = self.fresh_clock_id(path.display_name());
        self.derived_clock_ids.insert(key, cid);
        cid
    }

    pub(crate) fn emit_error(&mut self, code: &'static str, span: Span, msg: impl Into<String>) {
        self.diagnostics.push(Diagnostic::error(code, span, msg));
    }

    pub(crate) fn emit_warning(&mut self, code: &'static str, span: Span, msg: impl Into<String>) {
        self.diagnostics.push(Diagnostic::warning(code, span, msg));
    }

    pub(crate) fn record_ref(&mut self, use_span: Span, def_span: Span) {
        if self.suppress_ide_info {
            return;
        }
        self.references.push(SymbolRef { use_span, def_span });
    }

    /// Runs `f` inside a pushed Z3 solver scope, guaranteeing rollback even on early return.
    pub(crate) fn with_solver_scope<R>(&mut self, f: impl FnOnce(&mut Self) -> R) -> R {
        let prev_clog2_len = self.seen_clog2_args.len();
        let solver = Rc::clone(&self.solver);
        let res = solver.with_scope(|_| f(self));
        self.seen_clog2_args.truncate(prev_clog2_len);
        res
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
                self.emit_error(invalid_code, span, invalid_msg());
                false
            }
            Validity::Unknown => {
                self.emit_error(
                    "solver_unknown",
                    span,
                    format!("Z3 solver could not decide constraint `{cond}`."),
                );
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

            let meta = self.decl_to_scope_val(decl_id);
            scope.insert(ident.name.clone(), meta, Some(ident.span));
            item_decls.push((item_idx, decl_id));
        }

        self.file_symbols.insert(file_id, table);
        self.file_scopes.insert(file_id, scope.clone());

        // 3. Validate each top-level declaration body.
        for (_item_idx, decl_id) in item_decls {
            let kind = self.decls.get(decl_id).kind;
            match kind {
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
            neo_syntax::TimingExpr::Dynamic(_) => TimingVal::Dynamic {
                clock: ClockDomain::Default,
            },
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
            &self.generic_names,
            &self.trigger_names,
        )
    }

    /// Formats a [`TypeArg`] using declaration, generic parameter, and timing trigger names.
    pub(crate) fn format_type_arg(&self, arg: &TypeArg) -> String {
        crate::types::format_type_arg_with_names(
            arg,
            &self.decls,
            &self.generic_names,
            &self.trigger_names,
        )
    }

    /// Formats a [`TimingVal`] for diagnostics using recorded trigger names where available.
    pub(crate) fn format_timing(&self, timing: &TimingVal) -> String {
        timing.format_with_names(&self.trigger_names)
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
        self.generic_names.get(&id).map(String::as_str)
    }
}
