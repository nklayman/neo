//! Monomorphizing concrete elaborator lowering checked Neo programs to [`neo_ir::IrDesign`].

mod builder;
mod cdc;
mod eval;
mod lower;
mod resets;
mod value;

use std::collections::{BTreeMap, HashMap, HashSet};

use neo_check::CheckedProgram;
use neo_diag::{Diagnostic, FileId, Span};
use neo_ir::{
    HwType, IrDesign, IrLoc, IrModule, IrModuleTiming, IrPort, IrSignal, ModuleId, PortDir,
    SignalId, SignalKind, optimize_design, sanitize_ident, verify_design,
};
use neo_syntax::TopLevelItem;
use neo_workspace::LoadedProgram;

use crate::value::{Builtin, CallArg, ConcreteArg, ElabClock, ElabTiming, ElabType, Scope, Val};

/// How derived clocks (`c.divide(...)`, `c.gate(...)`) are lowered to hardware.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ClockMode {
    /// Emit clock enables (`clk_en`) and undivided base clocks. Required for native simulation.
    #[default]
    Enable,
    /// Emit derived clock wires driven by `neo_clock_gate(clk, en, gclk)` cells.
    Clock,
}

/// Options controlling monomorphizing elaboration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ElabOptions {
    pub clock_mode: ClockMode,
}

/// Output of monomorphizing elaboration.
#[derive(Debug, Clone)]
pub struct ElabResult {
    pub design: Option<IrDesign>,
    pub diagnostics: Vec<Diagnostic>,
}

/// Elaborates all `@top` modules in `program.entry_file` and their transitive specializations
/// into a verified [`IrDesign`].
pub fn elaborate(program: &LoadedProgram, checked: &CheckedProgram) -> ElabResult {
    elaborate_with_options(program, checked, None, ElabOptions::default())
}

/// Elaborates either the specified `top_override` module (if `Some`) or all `@top` modules
/// in `program.entry_file` and their transitive specializations into a verified [`IrDesign`].
pub fn elaborate_with_top(
    program: &LoadedProgram,
    checked: &CheckedProgram,
    top_override: Option<&str>,
) -> ElabResult {
    elaborate_with_options(program, checked, top_override, ElabOptions::default())
}

/// Elaborates with explicit [`ElabOptions`].
pub fn elaborate_with_options(
    program: &LoadedProgram,
    checked: &CheckedProgram,
    top_override: Option<&str>,
    options: ElabOptions,
) -> ElabResult {
    if checked.has_errors() {
        return ElabResult {
            design: None,
            diagnostics: Vec::new(),
        };
    }

    let elab = Elaborator::new(program, checked, options);
    elab.run(top_override)
}

/// A module specialization: the module, its concrete arguments, the reset `(kind, active_low)` of
/// each clock argument (active-low polarity is included because `@top` clocks can be active-low
/// while child clocks are always active-high), and whether each clock argument is gated.
pub(crate) type SpecKey = (
    FileId,
    usize,
    Vec<ConcreteArg>,
    Vec<Option<(neo_ir::IrResetKind, bool)>>,
    Vec<bool>,
);

pub(crate) const MAX_ELAB_DEPTH: usize = 128;
pub(crate) const MAX_EVAL_DEPTH: usize = 256;

pub(crate) struct ElaboratedIfaceMeta {
    pub(crate) name: String,
    pub(crate) is_consumer: bool,
    /// `(field_name, field_is_output, field_ty, flattened_port_name, clock_param)`
    pub(crate) fields: Vec<(String, bool, ElabType, String, Option<String>)>,
}

#[derive(Debug, Clone)]
pub(crate) enum ClockOutputKind {
    /// Exports a real `HwType::Clock` port (with optional local `<name>_rst` port on non-top,
    /// non-external modules when needed, plus optional family relationship `(src_param, k)`).
    ClockPort {
        port_name: String,
        rst_port: Option<String>,
        family_source: Option<(String, u64)>,
        stretch_sync_reset: bool,
        reset: Option<(neo_ir::IrResetKind, bool)>,
        scale: u64,
    },
    /// Enable-mode passthrough on a non-top, non-external RTL module whose derived clock
    /// runs on one of its own clock input parameters.
    EnablePassThrough {
        src_param: String,
        en_port: Option<String>,
        rst_port: Option<String>,
        scale: u64,
        reset: Option<(neo_ir::IrResetKind, bool)>,
    },
}

#[derive(Debug, Clone)]
pub(crate) struct ElaboratedClockOutput {
    pub(crate) name: String,
    pub(crate) kind: ClockOutputKind,
}

pub(crate) struct ElaboratedModMeta {
    /// `(port_name, is_output, port_ty, clock_param)`
    pub(crate) ports: Vec<(String, bool, ElabType, Option<String>)>,
    pub(crate) interfaces: Vec<ElaboratedIfaceMeta>,
    pub(crate) clock_outputs: Vec<ElaboratedClockOutput>,
    /// Generated clock input ports the module uses, as `(port name, providing parameter)`.
    pub(crate) clock_ports: Vec<(String, String)>,
    /// Generated reset input ports the module uses, as `(port name, providing parameter)`.
    pub(crate) reset_ports: Vec<(String, String)>,
    /// Generated enable ports of gated clocks: `(enable port name, providing parameter)`.
    pub(crate) enable_ports: Vec<(String, String)>,
    /// Local trigger IDs allocated for each `Timing` parameter of this module.
    pub(crate) param_triggers: Vec<(String, u32)>,
}

pub(crate) struct Elaborator<'a> {
    pub(crate) program: &'a LoadedProgram,
    pub(crate) checked: &'a CheckedProgram,
    pub(crate) options: ElabOptions,
    pub(crate) file_scopes: HashMap<FileId, Scope>,
    pub(crate) diagnostics: Vec<Diagnostic>,
    pub(crate) spec_cache: HashMap<SpecKey, ModuleId>,
    pub(crate) active_modules: Vec<SpecKey>,
    pub(crate) eval_depth: usize,
    pub(crate) module_meta: HashMap<ModuleId, ElaboratedModMeta>,
    pub(crate) modules: Vec<IrModule>,
    pub(crate) module_locs: BTreeMap<ModuleId, IrLoc>,
    pub(crate) module_timing: BTreeMap<ModuleId, IrModuleTiming>,
    pub(crate) module_debug: BTreeMap<ModuleId, neo_ir::IrModuleDebug>,
    pub(crate) top_modules: Vec<ModuleId>,
    pub(crate) used_module_names: HashSet<String>,
    pub(crate) module_name_counters: HashMap<String, u32>,
    pub(crate) reserved_top_names: HashMap<SpecKey, String>,
    pub(crate) clock_gate_module: Option<ModuleId>,
    pub(crate) cdc_mod_cache: HashMap<cdc::CdcModKey, ModuleId>,
    pub(crate) reset_dep_cache: HashMap<(FileId, usize), bool>,
    pub(crate) binding_val_cache: HashMap<(FileId, usize), crate::value::Val>,
    pub(crate) next_module_id: u32,
}

impl<'a> Elaborator<'a> {
    fn new(program: &'a LoadedProgram, checked: &'a CheckedProgram, options: ElabOptions) -> Self {
        let mut used_module_names = HashSet::new();
        // Reserve `neo_clock_gate` so only `ensure_clock_gate_module` can emit that exact name.
        used_module_names.insert("neo_clock_gate".to_string());
        Self {
            program,
            checked,
            options,
            file_scopes: HashMap::new(),
            diagnostics: Vec::new(),
            spec_cache: HashMap::new(),
            active_modules: Vec::new(),
            eval_depth: 0,
            module_meta: HashMap::new(),
            modules: Vec::new(),
            module_locs: BTreeMap::new(),
            module_timing: BTreeMap::new(),
            module_debug: BTreeMap::new(),
            top_modules: Vec::new(),
            used_module_names,
            module_name_counters: HashMap::new(),
            reserved_top_names: HashMap::new(),
            clock_gate_module: None,
            cdc_mod_cache: HashMap::new(),
            reset_dep_cache: HashMap::new(),
            binding_val_cache: HashMap::new(),
            next_module_id: 0,
        }
    }

    pub(crate) fn ensure_clock_gate_module(&mut self) -> ModuleId {
        if let Some(id) = self.clock_gate_module {
            return id;
        }
        let id = self.alloc_module_id();
        let clk_sig = SignalId(0);
        let en_sig = SignalId(1);
        let gclk_sig = SignalId(2);
        let signals = vec![
            IrSignal {
                id: clk_sig,
                name: "clk".to_string(),
                kind: SignalKind::PortInput,
                width: 1,
                hw_type: HwType::Clock,
            },
            IrSignal {
                id: en_sig,
                name: "en".to_string(),
                kind: SignalKind::PortInput,
                width: 1,
                hw_type: HwType::Bits { width: 1 },
            },
            IrSignal {
                id: gclk_sig,
                name: "gclk".to_string(),
                kind: SignalKind::PortOutput,
                width: 1,
                hw_type: HwType::Clock,
            },
        ];
        let ports = vec![
            IrPort {
                signal: clk_sig,
                name: "clk".to_string(),
                dir: PortDir::Input,
            },
            IrPort {
                signal: en_sig,
                name: "en".to_string(),
                dir: PortDir::Input,
            },
            IrPort {
                signal: gclk_sig,
                name: "gclk".to_string(),
                dir: PortDir::Output,
            },
        ];
        self.modules.push(IrModule {
            id,
            name: "neo_clock_gate".to_string(),
            source_name: "neo_clock_gate".to_string(),
            is_top: false,
            ports,
            interfaces: Vec::new(),
            signals,
            instances: Vec::new(),
            assigns: Vec::new(),
            comb_blocks: Vec::new(),
            seq_blocks: Vec::new(),
            implementation: neo_ir::Implementation::ClockGate,
            properties: Vec::new(),
        });
        self.clock_gate_module = Some(id);
        id
    }

    pub(crate) fn emit_error(&mut self, code: &'static str, span: Span, msg: impl Into<String>) {
        self.diagnostics.push(Diagnostic::error(code, span, msg));
    }

    pub(crate) fn get_item(&self, file_id: FileId, item_idx: usize) -> &'a TopLevelItem {
        &self.program.files[&file_id].ast.items[item_idx]
    }

    pub(crate) fn alloc_module_id(&mut self) -> ModuleId {
        let id = ModuleId(self.next_module_id);
        self.next_module_id += 1;
        id
    }

    pub(crate) fn alloc_module_name(&mut self, raw: &str, keep_exact: bool) -> String {
        let base = if keep_exact {
            raw.to_string()
        } else {
            sanitize_ident(raw)
        };
        if self.used_module_names.insert(base.clone()) {
            return base;
        }
        let counter = self.module_name_counters.entry(base.clone()).or_insert(1);
        loop {
            let cand = format!("{base}_{}", *counter);
            *counter += 1;
            if self.used_module_names.insert(cand.clone()) {
                return cand;
            }
        }
    }

    fn make_global_scope() -> Scope {
        let mut scope = Scope::new();
        scope.insert("Bits", Val::builtin(Builtin::Bits));
        scope.insert("Int", Val::builtin(Builtin::Int));
        scope.insert("Array", Val::builtin(Builtin::Array));
        scope.insert("Option", Val::builtin(Builtin::Option));
        scope.insert("Decoupled", Val::builtin(Builtin::Decoupled));
        scope.insert("Tuple", Val::builtin(Builtin::Tuple));
        scope.insert("clog2", Val::builtin(Builtin::Clog2));
        scope.insert("Timing", Val::builtin(Builtin::Timing));
        scope.insert("Dynamic", Val::builtin(Builtin::Dynamic));
        scope.insert("Reg", Val::builtin(Builtin::Reg));
        scope.insert("Synchronize", Val::builtin(Builtin::Synchronize));
        scope.insert("UnsafeCross", Val::builtin(Builtin::UnsafeCross));
        scope.insert("GraySync", Val::builtin(Builtin::GraySync));
        scope.insert("HandshakeSync", Val::builtin(Builtin::HandshakeSync));
        scope.insert("AsyncFifo", Val::builtin(Builtin::AsyncFifo));
        scope.insert("true", Val::Bool(true));
        scope.insert("false", Val::Bool(false));
        scope
    }

    fn build_file_scopes(&mut self) {
        // Fast path: consume pre-resolved file bindings directly from `CheckedProgram::hir`
        // so elaboration does not re-walk imports/re-exports from raw ASTs.
        if self.checked.hir.is_populated() {
            for &file_id in &self.program.topo_order {
                let mut scope = Self::make_global_scope();
                if let Some(bindings) = self.checked.hir.file_bindings.get(&file_id) {
                    for (local_name, origin) in bindings {
                        scope.insert(
                            local_name.clone(),
                            Val::DeclRef(origin.file_id, origin.item_index),
                        );
                    }
                }
                self.file_scopes.insert(file_id, scope);
            }
            return;
        }

        // Fallback path when tests pass a synthetic empty `CheckedProgram` bypassing `neo-check`.
        let mut file_exports: HashMap<FileId, HashMap<String, (FileId, usize)>> = HashMap::new();

        for &file_id in &self.program.topo_order {
            let Some(unit) = self.program.files.get(&file_id) else {
                continue;
            };
            let mut scope = Self::make_global_scope();
            let mut exports: HashMap<String, (FileId, usize)> = HashMap::new();

            // 1. Resolve imports.
            for (import_idx, import_decl) in unit.ast.imports.iter().enumerate() {
                if let Some(Ok(target_fid)) =
                    self.program.resolved_imports.get(&(file_id, import_idx))
                    && let Some(target_exports) = file_exports.get(target_fid)
                {
                    for item in &import_decl.items {
                        if let Some(&origin) = target_exports.get(&item.symbol.name) {
                            let local = item.local_name().name.clone();
                            scope.insert(local.clone(), Val::DeclRef(origin.0, origin.1));
                            if import_decl.is_public {
                                exports.insert(local, origin);
                            }
                        }
                    }
                }
            }

            // 2. Register local top-level declarations.
            for (item_idx, item) in unit.ast.items.iter().enumerate() {
                let name = item.name().name.clone();
                scope.insert(name.clone(), Val::DeclRef(file_id, item_idx));
                if item.is_public() {
                    exports.insert(name, (file_id, item_idx));
                }
            }

            self.file_scopes.insert(file_id, scope);
            file_exports.insert(file_id, exports);
        }
    }

    fn run(mut self, top_override: Option<&str>) -> ElabResult {
        self.build_file_scopes();

        let entry_file = self.program.entry_file;
        let Some(entry_unit) = self.program.files.get(&entry_file) else {
            self.emit_error(
                "no_top_module",
                Span::point(entry_file, 0),
                "Entry file is missing from loaded program.",
            );
            return ElabResult {
                design: None,
                diagnostics: self.diagnostics,
            };
        };

        let mut top_indices: Vec<usize> = Vec::new();
        if let Some(target_name) = top_override {
            if self.checked.hir.is_populated() {
                if let Some(origin) = self.checked.hir.entry_modules.get(target_name) {
                    top_indices.push(origin.item_index);
                }
            } else {
                for (idx, item) in entry_unit.ast.items.iter().enumerate() {
                    if let TopLevelItem::Module(m) = item
                        && m.name.name == target_name
                    {
                        top_indices.push(idx);
                    }
                }
            }
            if top_indices.is_empty() {
                self.emit_error(
                    "unknown_top_module",
                    Span::point(entry_file, 0),
                    format!("No module named `{target_name}` found in the entry file."),
                );
                return ElabResult {
                    design: None,
                    diagnostics: self.diagnostics,
                };
            }
        } else {
            if self.checked.hir.is_populated() {
                top_indices.extend(self.checked.hir.top_modules.iter().map(|o| o.item_index));
            } else {
                for (idx, item) in entry_unit.ast.items.iter().enumerate() {
                    if let TopLevelItem::Module(m) = item
                        && m.is_top
                    {
                        top_indices.push(idx);
                    }
                }
            }

            if top_indices.is_empty() {
                self.emit_error(
                    "no_top_module",
                    Span::point(entry_file, 0),
                    "No `@top` module found in the entry file.",
                );
                return ElabResult {
                    design: None,
                    diagnostics: self.diagnostics,
                };
            }
        }

        // Pre-reserve all local `@top` module names (both exact and sanitized) so specialized
        // children like `Adder(8)` -> `Adder_8` can never steal a `@top` module's exact name.
        for &idx in &top_indices {
            if let TopLevelItem::Module(m) = self.get_item(entry_file, idx) {
                let raw_name = m.name.name.clone();
                let sanitized = sanitize_ident(&raw_name);
                let assigned = self.alloc_module_name(&raw_name, true);
                self.used_module_names.insert(sanitized);
                let params = &m.params.params;
                if params.iter().all(|p| matches!(p.ty.name.as_str(), "Timing" | "Clock")) {
                    let top_resets: Vec<Option<(neo_ir::IrResetKind, bool)>> =
                        params.iter().map(parse_top_param_reset).collect();
                    self.reserved_top_names.insert(
                        (
                            entry_file,
                            idx,
                            Vec::new(),
                            top_resets,
                            vec![false; params.len()],
                        ),
                        assigned,
                    );
                }
            }
        }

        for idx in top_indices {
            let TopLevelItem::Module(m) = self.get_item(entry_file, idx) else {
                continue;
            };
            let params = &m.params.params;
            if params.iter().all(|p| matches!(p.ty.name.as_str(), "Timing" | "Clock")) {
                // A `@top` module's clocks become its own ports; the arguments are placeholders.
                let args: Vec<CallArg> = params
                    .iter()
                    .map(|p| {
                        let clk = ElabClock {
                            port: p.name.name.clone(),
                            param: p.name.name.clone(),
                            reset: parse_top_param_reset(p),
                            gated: false,
                            gate: None,
                            divide: (1, 0),
                            cycle_scale: 1,
                            reset_signal: None,
                        };
                        if p.ty.name == "Clock" {
                            CallArg::Clock(clk)
                        } else {
                            CallArg::Timing(ElabTiming::SingleCycle {
                                trigger: 0,
                                offset: 0,
                                clock: clk,
                            })
                        }
                    })
                    .collect();
                self.elaborate_module(entry_file, idx, &args, true, m.span);
            } else {
                self.emit_error(
                    "invalid_top_module_params",
                    m.params.span,
                    format!(
                        "`@top` module `{}` may only take `Timing` and `Clock` parameters.",
                        m.name.name
                    ),
                );
            }
        }

        if Diagnostic::has_errors(&self.diagnostics) {
            return ElabResult {
                design: None,
                diagnostics: self.diagnostics,
            };
        }

        let mut design = IrDesign::new();
        design.top_modules = self.top_modules;
        design.modules = self.modules;
        design.module_locs = self.module_locs;
        design.module_timing = self.module_timing;
        design.module_debug = self.module_debug;

        if let Err(verify_errors) = verify_design(&design) {
            for err in verify_errors {
                self.diagnostics.push(Diagnostic::error(
                    "ir_verification_error",
                    Span::point(entry_file, 0),
                    err.to_string(),
                ));
            }
            return ElabResult {
                design: None,
                diagnostics: self.diagnostics,
            };
        }

        optimize_design(&mut design);

        if let Err(verify_errors) = verify_design(&design) {
            for err in verify_errors {
                self.diagnostics.push(Diagnostic::error(
                    "ir_verification_error",
                    Span::point(entry_file, 0),
                    err.to_string(),
                ));
            }
            return ElabResult {
                design: None,
                diagnostics: self.diagnostics,
            };
        }

        ElabResult {
            design: Some(design),
            diagnostics: self.diagnostics,
        }
    }
}

fn parse_top_param_reset(p: &neo_syntax::ParamDecl) -> Option<(neo_ir::IrResetKind, bool)> {
    if p.ty.name != "Clock" {
        return None;
    }
    let (spec, _) = neo_check::parse_clock_reset_args(&p.ty_args);
    spec.map(|s| {
        let kind = match s.kind {
            neo_check::ResetKind::Sync => neo_ir::IrResetKind::Sync,
            neo_check::ResetKind::Async => neo_ir::IrResetKind::Async,
        };
        (kind, s.active_low)
    })
}

mod implementation;
mod operations;
