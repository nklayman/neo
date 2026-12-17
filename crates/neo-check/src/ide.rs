use neo_diag::Span;

use crate::checker::{
    Checker, CompletionItemInfo, CompletionKind, DotTargetInfo, InlayHintInfo,
};
use crate::timing::TimingVal;
use crate::types::{
    BoolMethodKind, BuiltinKind, DeclId, DeclKind, InterfaceInstInfo, InterfaceKind,
    InterfaceRefInfo, LogicTy, LogicValInfo, MetaVal, ModuleInstInfo, ModuleOrigin,
    UIntMethodKind, ValueMethodKind,
};

impl Checker<'_> {
    /// Executes `f` with IDE metadata recording (`hovers`, `dot_targets`, `references`) suppressed.
    ///
    /// Used when re-evaluating declaration AST nodes during instantiation at a call site so
    /// callee spans are not polluted with caller-specific types or duplicate references.
    pub(crate) fn with_suppressed_ide_info<R>(&mut self, f: impl FnOnce(&mut Self) -> R) -> R {
        let prev = self.ide.suppressed;
        self.ide.suppressed = true;
        let result = f(self);
        self.ide.suppressed = prev;
        result
    }

    pub(crate) fn record_hover(
        &mut self,
        span: Span,
        title: impl Into<String>,
        detail: impl Into<String>,
    ) {
        self.ide.record_hover(span, title, detail);
    }

    pub(crate) fn record_hover_with_doc(
        &mut self,
        span: Span,
        title: impl Into<String>,
        detail: impl Into<String>,
        doc_key: Option<&'static str>,
    ) {
        self.ide.record_hover_with_doc(span, title, detail, doc_key);
    }

    pub(crate) fn record_hover_with<T, D>(
        &mut self,
        span: Span,
        build: impl FnOnce(&mut Self) -> (T, D),
    ) where
        T: Into<String>,
        D: Into<String>,
    {
        if self.ide.is_suppressed() || span.is_empty() {
            return;
        }
        let (title, detail) = build(self);
        self.ide.record_hover(span, title, detail);
    }

    pub(crate) fn record_type_inlay_hint(&mut self, name_span: Span, val: &MetaVal) {
        if self.ide.is_suppressed() || name_span.is_empty() {
            return;
        }
        let (label, tooltip) = match val {
            MetaVal::LogicVal(lv) => {
                if matches!(lv.ty, LogicTy::Invalid) {
                    return;
                }
                let ty_str = self.format_ty(&lv.ty);
                let detail = self.format_logic_val_detail(&lv.ty, &lv.timing);
                (format!(": {ty_str}"), Some(detail))
            }
            MetaVal::UInt(n) => (": UInt".to_string(), Some(format!("value: {n}"))),
            MetaVal::Bool(b) => (": Bool".to_string(), Some(format!("value: {b}"))),
            MetaVal::Range(r) => {
                let op = if r.inclusive { "..=" } else { ".." };
                (
                    ": Range".to_string(),
                    Some(format!("range: {}{op}{}", r.start, r.end)),
                )
            }
            MetaVal::Timing(t) => (
                ": Timing".to_string(),
                Some(format!("timing: {}", self.format_timing_hover(t))),
            ),
            MetaVal::Clock(c) => (": Clock".to_string(), Some(format!("clock: {c}"))),
            MetaVal::LogicType(ty) if !matches!(ty, LogicTy::Invalid) => (
                ": LogicType".to_string(),
                Some(format!("type: {}", self.format_ty(ty))),
            ),
            MetaVal::InterfaceInst(intf) => {
                let ty_str = self.format_interface_kind(&intf.kind, &intf.args);
                (format!(": {ty_str}"), None)
            }
            MetaVal::ModuleInst(inst) => {
                let decl_name = match &inst.origin {
                    ModuleOrigin::Decl(d) => self.decls.get(*d).name.clone(),
                    ModuleOrigin::Builtin(name) => (*name).to_string(),
                };
                (format!(": {decl_name}"), None)
            }
            _ => return,
        };
        self.ide.inlay_hints.push(InlayHintInfo {
            span: name_span,
            label,
            tooltip,
        });
    }

    pub(crate) fn record_trigger_name(&mut self, timing: &TimingVal, name: &str) {
        if let TimingVal::SingleCycle { trigger, .. } = timing {
            self.ids
                .trigger_names
                .entry(*trigger)
                .or_insert_with(|| name.to_string());
        }
    }

    pub(crate) fn format_timing_hover(&self, timing: &TimingVal) -> String {
        match timing {
            TimingVal::Constant => "Constant".to_string(),
            TimingVal::Dynamic { clock } => format!("Dynamic({clock})"),
            TimingVal::SingleCycle {
                trigger,
                offset,
                clock,
            } => {
                let base = self
                    .ids
                    .trigger_names
                    .get(trigger)
                    .cloned()
                    .unwrap_or_else(|| format!("t#{trigger}"));
                let cycle = crate::timing::format_cycle_for_clock(&base, offset, clock);
                format!("{cycle} (on {clock})")
            }
            TimingVal::Invalid => "<invalid timing>".to_string(),
        }
    }

    pub(crate) fn compute_bit_width_silent(&mut self, ty: &LogicTy) -> Option<neo_z3::IntExpr> {
        let diag_len = self.diagnostics.len();
        let w = self.with_suppressed_ide_info(|this| this.compute_bit_width(ty));
        self.diagnostics.truncate(diag_len);
        w
    }

    pub(crate) fn format_logic_val_detail(&mut self, ty: &LogicTy, timing: &TimingVal) -> String {
        let timing_str = self.format_timing_hover(timing);
        if let Some(w) = self.compute_bit_width_silent(ty) {
            format!("timing: {timing_str}, width: {w}")
        } else {
            format!("timing: {timing_str}")
        }
    }

    pub(crate) fn format_interface_kind(&self, kind: &InterfaceKind, args: &[crate::types::TypeArg]) -> String {
        match kind {
            InterfaceKind::Decoupled(inner) => {
                format!("Decoupled({})", self.format_ty(inner))
            }
            InterfaceKind::User(decl_id) => {
                let name = &self.decls.get(*decl_id).name;
                if args.is_empty() {
                    name.clone()
                } else {
                    let rendered: Vec<String> = args
                        .iter()
                        .map(|a| self.format_type_arg(a))
                        .collect();
                    format!("{name}({})", rendered.join(", "))
                }
            }
        }
    }

    pub(crate) fn format_interface_fields_summary(
        &self,
        fields: &std::collections::HashMap<String, crate::types::InterfaceFieldInfo>,
        field_order: &[String],
    ) -> String {
        if field_order.is_empty() {
            return "fields: (none)".to_string();
        }
        let items: Vec<String> = field_order
            .iter()
            .filter_map(|fname| fields.get(fname))
            .map(|f| {
                let dir = if f.is_output { "output" } else { "input" };
                format!("{dir} {}: {}", f.name, self.format_ty(&f.ty))
            })
            .collect();
        format!("fields: {}", items.join(", "))
    }

    pub(crate) fn format_module_inst_summary(&self, inst: &ModuleInstInfo) -> String {
        let mut parts = Vec::new();
        for cname in &inst.clock_output_order {
            parts.push(format!("output {cname}: Clock"));
        }
        for pname in &inst.port_order {
            if let Some(p) = inst.ports.get(pname) {
                let dir = if p.is_output { "output" } else { "input" };
                parts.push(format!(
                    "{dir} {}: {}",
                    p.name,
                    self.format_ty(&p.ty)
                ));
            }
        }
        for iname in &inst.interface_order {
            if let Some(intf) = inst.interfaces.get(iname) {
                let dir = if intf.is_consumer {
                    "consumes"
                } else {
                    "provides"
                };
                parts.push(format!(
                    "{dir} {}: {}",
                    iname,
                    self.format_interface_kind(&intf.kind, &intf.args)
                ));
            }
        }
        if parts.is_empty() {
            "ports: (none)".to_string()
        } else {
            format!("ports: {}", parts.join(", "))
        }
    }

    pub(crate) fn format_decl_hover(&mut self, decl_id: DeclId) -> (String, String) {
        let entry = self.decls.get(decl_id).clone();
        match entry.kind {
            DeclKind::Binding => (format!("let {}", entry.name), "compile-time binding".into()),
            DeclKind::Enum => {
                let d = self.get_enum_decl(decl_id);
                let variants: Vec<String> = d
                    .variants
                    .iter()
                    .map(|v| format!("{} = {}", v.name.name, v.value))
                    .collect();
                let w = crate::types::TypeWidthResolver::enum_bit_width(self, decl_id);
                (
                    format!("enum {}", d.name.name),
                    format!("variants: {}, width: {w}", variants.join(", ")),
                )
            }
            DeclKind::Struct => {
                let d = self.get_struct_decl(decl_id);
                let title = format_decl_header("struct", &d.name.name, &d.params);
                let fields: Vec<String> = d.fields.iter().map(|f| f.name.name.clone()).collect();
                let getters: Vec<String> = d.getters.iter().map(|g| g.name.name.clone()).collect();
                let detail = match (fields.is_empty(), getters.is_empty()) {
                    (true, true) => "fields: (none)".to_string(),
                    (false, true) => format!("fields: {}", fields.join(", ")),
                    (true, false) => format!("getters: {}", getters.join(", ")),
                    (false, false) => {
                        format!("fields: {}; getters: {}", fields.join(", "), getters.join(", "))
                    }
                };
                (title, detail)
            }
            DeclKind::Union => {
                let d = self.get_union_decl(decl_id);
                let title = format_decl_header("union", &d.name.name, &d.params);
                let variants: Vec<String> = d.variants.iter().map(|v| v.name.name.clone()).collect();
                (title, format!("variants: {}", variants.join(", ")))
            }
            DeclKind::Interface => {
                let d = self.get_interface_decl(decl_id);
                let title = format_decl_header("interface", &d.name.name, &d.params);
                let fields: Vec<String> = d
                    .fields()
                    .map(|f| {
                        let dir = if f.is_output { "output" } else { "input" };
                        format!("{dir} {}", f.name.name)
                    })
                    .collect();
                (title, format!("fields: {}", fields.join(", ")))
            }
            DeclKind::Module => {
                let d = self.get_module_decl(decl_id);
                let title = format_decl_header("module", &d.name.name, &d.params);
                let ios: Vec<String> = d
                    .io
                    .iter()
                    .filter_map(|io| match io {
                        neo_syntax::ModuleIo::Port {
                            is_output, name, ..
                        } => {
                            let dir = if *is_output { "output" } else { "input" };
                            Some(format!("{dir} {}", name.name))
                        }
                        neo_syntax::ModuleIo::Interface {
                            is_consumer, name, ..
                        } => {
                            let dir = if *is_consumer {
                                "consumes"
                            } else {
                                "provides"
                            };
                            Some(format!("{dir} {}", name.name))
                        }
                        neo_syntax::ModuleIo::ClockOutput { name, .. } => {
                            Some(format!("output {}: Clock", name.name))
                        }
                        neo_syntax::ModuleIo::Let { .. } => None,
                    })
                    .collect();
                let detail = if ios.is_empty() {
                    "ports: (none)".to_string()
                } else {
                    format!("ports: {}", ios.join(", "))
                };
                (title, detail)
            }
        }
    }

    pub(crate) fn record_decl_hover(&mut self, span: Span, decl_id: DeclId) {
        if self.ide.is_suppressed() || span.is_empty() {
            return;
        }
        let (title, detail) = self.format_decl_hover(decl_id);
        self.record_hover(span, title, detail);
    }

    pub(crate) fn record_meta_val_hover(&mut self, span: Span, name: &str, val: &MetaVal) {
        if self.ide.is_suppressed() || span.is_empty() {
            return;
        }
        match val {
            MetaVal::Invalid | MetaVal::Void => {}
            MetaVal::LogicVal(lv) => {
                let ty_str = self.format_ty(&lv.ty);
                let detail = self.format_logic_val_detail(&lv.ty, &lv.timing);
                self.record_hover_with_doc(
                    span,
                    format!("{name}: {ty_str}"),
                    detail,
                    logic_ty_doc_key(&lv.ty),
                );
            }
            MetaVal::UInt(n) => {
                self.record_hover(span, format!("{name}: UInt"), format!("value: {n}"));
            }
            MetaVal::Bool(b) => {
                self.record_hover(span, format!("{name}: Bool"), format!("value: {b}"));
            }
            MetaVal::Range(r) => {
                let op = if r.inclusive { "..=" } else { ".." };
                self.record_hover(
                    span,
                    format!("{name}: Range"),
                    format!("range: {}{op}{}", r.start, r.end),
                );
            }
            MetaVal::Timing(t) => {
                let timing_str = self.format_timing_hover(t);
                self.record_hover(span, format!("{name}: Timing"), format!("timing: {timing_str}"));
            }
            MetaVal::Clock(c) => {
                self.record_hover(span, format!("{name}: Clock"), format!("clock `{c}`"));
            }
            MetaVal::LogicType(ty) => match ty {
                LogicTy::Enum(decl_id) => self.record_decl_hover(span, *decl_id),
                LogicTy::Struct { decl, args } if args.is_empty() => {
                    self.record_decl_hover(span, *decl)
                }
                LogicTy::Union { decl, args } if args.is_empty() => {
                    self.record_decl_hover(span, *decl)
                }
                _ => {
                    let ty_str = self.format_ty(ty);
                    let detail = if let Some(w) = self.compute_bit_width_silent(ty) {
                        format!("type: {ty_str}, width: {w}")
                    } else {
                        format!("type: {ty_str}")
                    };
                    self.record_hover(span, format!("{name}: LogicType"), detail);
                }
            },
            MetaVal::DeclRef(decl_id) => {
                self.record_decl_hover(span, *decl_id);
            }
            MetaVal::ModuleInst(inst) => {
                let decl_name = match &inst.origin {
                    ModuleOrigin::Decl(d) => self.decls.get(*d).name.clone(),
                    ModuleOrigin::Builtin(name) => (*name).to_string(),
                };
                let detail = self.format_module_inst_summary(inst);
                self.record_hover(span, format!("mod {name}: {decl_name}"), detail);
            }
            MetaVal::InterfaceInst(intf) => {
                let dir = if intf.is_consumer {
                    "consumes"
                } else {
                    "provides"
                };
                let ty_str = self.format_interface_kind(&intf.kind, &intf.args);
                let detail = self.format_interface_fields_summary(&intf.fields, &intf.field_order);
                self.record_hover(span, format!("{dir} {name}: {ty_str}"), detail);
            }
            MetaVal::InterfaceRef(iref) => {
                let ty_str = self.format_interface_kind(&iref.kind, &iref.args);
                let detail = self.format_interface_fields_summary(&iref.fields, &iref.field_order);
                self.record_hover(span, format!("interface {ty_str}"), detail);
            }
            MetaVal::BuiltinFn(kind) => {
                let (title, detail, doc_key) = format_builtin_hover(kind);
                self.record_hover_with_doc(span, title, detail, doc_key);
            }
            MetaVal::Lambda(_) => {
                self.record_hover(span, format!("{name}: Lambda"), "compile-time function");
            }
            MetaVal::LogicFn(_) => {
                self.record_hover(
                    span,
                    format!("{name}: LogicFunction"),
                    "hardware logic function",
                );
            }
        }
    }

    pub(crate) fn record_dot_target(&mut self, expr_span: Span, val: &MetaVal) {
        if self.ide.is_suppressed() || expr_span.is_empty() {
            return;
        }
        let members = self.collect_dot_members(val);
        if !members.is_empty() {
            self.ide.dot_targets.push(DotTargetInfo { expr_span, members });
        }
    }

    pub(crate) fn collect_dot_members(&mut self, val: &MetaVal) -> Vec<CompletionItemInfo> {
        let diag_len = self.diagnostics.len();
        let members = self.with_suppressed_ide_info(|this| this.collect_dot_members_inner(val));
        self.diagnostics.truncate(diag_len);
        members
    }

    fn collect_dot_members_inner(&mut self, val: &MetaVal) -> Vec<CompletionItemInfo> {
        match val {
            MetaVal::LogicVal(lv) => self.collect_logic_val_dot_members(lv),

            MetaVal::Timing(t) => match t.clock_domain() {
                Some(clock) => vec![
                    CompletionItemInfo {
                        label: "clock".to_string(),
                        kind: CompletionKind::Field,
                        detail: Some(format!("Clock ({clock})")),
                    },
                    CompletionItemInfo {
                        label: "on".to_string(),
                        kind: CompletionKind::Function,
                        detail: Some("on(clk) -> Timing".to_string()),
                    },
                ],
                None => Vec::new(),
            },

            MetaVal::Clock(_) => vec![
                CompletionItemInfo {
                    label: "hasReset".to_string(),
                    kind: CompletionKind::Field,
                    detail: Some("Bool".to_string()),
                },
                CompletionItemInfo {
                    label: "divide".to_string(),
                    kind: CompletionKind::Function,
                    detail: Some("divide(k[, phase: p]) -> Clock".to_string()),
                },
                CompletionItemInfo {
                    label: "gate".to_string(),
                    kind: CompletionKind::Function,
                    detail: Some("gate(en) -> Clock".to_string()),
                },
                CompletionItemInfo {
                    label: "withResetFrom".to_string(),
                    kind: CompletionKind::Function,
                    detail: Some("withResetFrom(other) -> Clock".to_string()),
                },
            ],

            MetaVal::ModuleInst(inst) => {
                let mut members = Vec::new();
                for cname in &inst.clock_output_order {
                    members.push(CompletionItemInfo {
                        label: cname.clone(),
                        kind: CompletionKind::Port,
                        detail: Some("output Clock".to_string()),
                    });
                }
                for pname in &inst.port_order {
                    if let Some(port) = inst.ports.get(pname) {
                        let dir = if port.is_output { "output" } else { "input" };
                        let ty_str = self.format_ty(&port.ty);
                        let timing_str = self.format_timing_hover(&port.timing);
                        members.push(CompletionItemInfo {
                            label: port.name.clone(),
                            kind: CompletionKind::Port,
                            detail: Some(format!("{dir} {ty_str} ({timing_str})")),
                        });
                    }
                }
                for iname in &inst.interface_order {
                    if let Some(intf) = inst.interfaces.get(iname) {
                        let dir = if intf.is_consumer {
                            "consumes"
                        } else {
                            "provides"
                        };
                        let ty_str = self.format_interface_kind(&intf.kind, &intf.args);
                        members.push(CompletionItemInfo {
                            label: iname.clone(),
                            kind: CompletionKind::Interface,
                            detail: Some(format!("{dir} {ty_str}")),
                        });
                    }
                }
                members
            }

            MetaVal::InterfaceInst(intf) => self.collect_interface_dot_members(intf),

            MetaVal::LogicType(ty) => self.collect_logic_type_dot_members(ty),

            MetaVal::UInt(_) => vec![
                CompletionItemInfo {
                    label: "toBits".to_string(),
                    kind: CompletionKind::Function,
                    detail: Some("toBits(w: UInt) -> Bits(w)".to_string()),
                },
                CompletionItemInfo {
                    label: "toInt".to_string(),
                    kind: CompletionKind::Function,
                    detail: Some("toInt(w: UInt) -> Int(w)".to_string()),
                },
            ],

            MetaVal::Bool(_) => vec![CompletionItemInfo {
                label: "toBits".to_string(),
                kind: CompletionKind::Function,
                detail: Some("toBits() -> Bits(1)".to_string()),
            }],

            _ => Vec::new(),
        }
    }

    fn collect_interface_dot_members(&self, intf: &InterfaceInstInfo) -> Vec<CompletionItemInfo> {
        let mut members = Vec::new();
        for fname in &intf.field_order {
            if let Some(f) = intf.fields.get(fname) {
                let dir = if f.is_output { "output" } else { "input" };
                let ty_str = self.format_ty(&f.ty);
                let timing_str = self.format_timing_hover(&f.timing);
                members.push(CompletionItemInfo {
                    label: f.name.clone(),
                    kind: CompletionKind::Field,
                    detail: Some(format!("{dir} {ty_str} ({timing_str})")),
                });
            }
        }
        members
    }

    fn collect_logic_type_dot_members(&mut self, ty: &LogicTy) -> Vec<CompletionItemInfo> {
        if matches!(ty, LogicTy::Invalid) {
            return Vec::new();
        }
        let mut members = Vec::new();
        match ty {
            LogicTy::Enum(decl_id) => {
                let decl = self.get_enum_decl(*decl_id);
                for v in &decl.variants {
                    members.push(CompletionItemInfo {
                        label: v.name.name.clone(),
                        kind: CompletionKind::Variant,
                        detail: Some(format!("{} = {}", decl.name.name, v.value)),
                    });
                }
            }
            LogicTy::Union { decl, args } => {
                if let Some(variants) = self.instantiate_union_variants(*decl, args) {
                    for (vname, payload, _) in variants {
                        let detail = match payload {
                            Some(pty) => Some(self.format_ty(&pty)),
                            None => Some("unit variant".to_string()),
                        };
                        members.push(CompletionItemInfo {
                            label: vname,
                            kind: CompletionKind::Variant,
                            detail,
                        });
                    }
                }
            }
            LogicTy::Option(inner) => {
                let inner_str = self.format_ty(inner);
                members.push(CompletionItemInfo {
                    label: "Valid".to_string(),
                    kind: CompletionKind::Variant,
                    detail: Some(format!("Valid({inner_str})")),
                });
                members.push(CompletionItemInfo {
                    label: "Invalid".to_string(),
                    kind: CompletionKind::Variant,
                    detail: Some("Option::Invalid".to_string()),
                });
            }
            _ => {}
        }
        members.push(CompletionItemInfo {
            label: "width".to_string(),
            kind: CompletionKind::Field,
            detail: Some("UInt (bit width)".to_string()),
        });
        members
    }

    fn collect_logic_val_dot_members(&mut self, lv: &LogicValInfo) -> Vec<CompletionItemInfo> {
        let mut members = Vec::new();
        if let Some(ty) = lv.ty.receiver() {
            for op in neo_syntax::operations::Operation::ALL
                .iter()
                .filter(|op| op.supports(ty))
            {
                let (name, _, signature) = op.signature();
                members.push(CompletionItemInfo {
                    label: name.into(),
                    kind: CompletionKind::Function,
                    detail: Some(signature.into()),
                });
            }
        }
        match &lv.ty {
            LogicTy::Invalid => return members,

            LogicTy::Struct { decl, args } => {
                let decl_id = *decl;
                let args = args.clone();
                if let Some(fields) = self.instantiate_struct_fields(decl_id, &args) {
                    for (fname, fty, _) in fields {
                        members.push(CompletionItemInfo {
                            label: fname,
                            kind: CompletionKind::Field,
                            detail: Some(self.format_ty(&fty)),
                        });
                    }
                }
                let getter_names: Vec<String> = self
                    .get_struct_decl(decl_id)
                    .getters
                    .iter()
                    .map(|g| g.name.name.clone())
                    .collect();
                for gname in getter_names {
                    if let Some((gty, _)) = self.instantiate_struct_getter(decl_id, &args, &gname) {
                        members.push(CompletionItemInfo {
                            label: gname,
                            kind: CompletionKind::Field,
                            detail: Some(format!("get: {}", self.format_ty(&gty))),
                        });
                    }
                }
                members.push(cast_to_item());
            }

            LogicTy::Tuple(elems) => {
                for (i, ety) in elems.iter().enumerate() {
                    members.push(CompletionItemInfo {
                        label: i.to_string(),
                        kind: CompletionKind::Field,
                        detail: Some(self.format_ty(ety)),
                    });
                }
                members.push(cast_to_item());
            }

            LogicTy::Bits(_) => {
                members.extend([
                    CompletionItemInfo {
                        label: "zextend".to_string(),
                        kind: CompletionKind::Function,
                        detail: Some("zextend(w: UInt) -> Bits(w)".to_string()),
                    },
                    CompletionItemInfo {
                        label: "repeat".to_string(),
                        kind: CompletionKind::Function,
                        detail: Some("repeat(n: UInt) -> Bits(w * n)".to_string()),
                    },
                    CompletionItemInfo {
                        label: "asInt".to_string(),
                        kind: CompletionKind::Function,
                        detail: Some("asInt() -> Int(w)".to_string()),
                    },
                    cast_to_item(),
                ]);
            }

            LogicTy::Int(_) => {
                members.extend([
                    CompletionItemInfo {
                        label: "zextend".to_string(),
                        kind: CompletionKind::Function,
                        detail: Some("zextend(w: UInt) -> Int(w)".to_string()),
                    },
                    CompletionItemInfo {
                        label: "sextend".to_string(),
                        kind: CompletionKind::Function,
                        detail: Some("sextend(w: UInt) -> Int(w)".to_string()),
                    },
                    CompletionItemInfo {
                        label: "repeat".to_string(),
                        kind: CompletionKind::Function,
                        detail: Some("repeat(n: UInt) -> Int(w * n)".to_string()),
                    },
                    CompletionItemInfo {
                        label: "asInt".to_string(),
                        kind: CompletionKind::Function,
                        detail: Some("asInt() -> Int(w)".to_string()),
                    },
                    CompletionItemInfo {
                        label: "slt".to_string(),
                        kind: CompletionKind::Function,
                        detail: Some("slt(rhs) -> Bits(1)".to_string()),
                    },
                    CompletionItemInfo {
                        label: "slte".to_string(),
                        kind: CompletionKind::Function,
                        detail: Some("slte(rhs) -> Bits(1)".to_string()),
                    },
                    CompletionItemInfo {
                        label: "sgt".to_string(),
                        kind: CompletionKind::Function,
                        detail: Some("sgt(rhs) -> Bits(1)".to_string()),
                    },
                    CompletionItemInfo {
                        label: "sgte".to_string(),
                        kind: CompletionKind::Function,
                        detail: Some("sgte(rhs) -> Bits(1)".to_string()),
                    },
                    cast_to_item(),
                ]);
            }

            LogicTy::Array { .. } => {
                if lv
                    .assign_path
                    .as_ref()
                    .is_some_and(|p| self.is_register_root(&p.root))
                {
                    members.push(CompletionItemInfo {
                        label: "write".to_string(),
                        kind: CompletionKind::Function,
                        detail: Some("write(idx, value) in seq".to_string()),
                    });
                }
                members.extend([
                    CompletionItemInfo {
                        label: "select".to_string(),
                        kind: CompletionKind::Function,
                        detail: Some("select(idx) -> elem".to_string()),
                    },
                    CompletionItemInfo {
                        label: "map".to_string(),
                        kind: CompletionKind::Function,
                        detail: Some("map(fn) -> Array".to_string()),
                    },
                    cast_to_item(),
                ]);
            }

            _ => {
                members.push(cast_to_item());
            }
        }
        members
    }

    pub(crate) fn record_interface_ref_hover(&mut self, span: Span, iref: &InterfaceRefInfo) {
        if self.ide.is_suppressed() || span.is_empty() {
            return;
        }
        let ty_str = self.format_interface_kind(&iref.kind, &iref.args);
        let detail = self.format_interface_fields_summary(&iref.fields, &iref.field_order);
        self.record_hover(span, format!("interface {ty_str}"), detail);
    }
}

fn cast_to_item() -> CompletionItemInfo {
    CompletionItemInfo {
        label: "castTo".to_string(),
        kind: CompletionKind::Function,
        detail: Some("castTo(T: LogicType) -> T".to_string()),
    }
}

fn format_decl_header(kw: &str, name: &str, params: &neo_syntax::ParamBlock) -> String {
    if params.params.is_empty() {
        format!("{kw} {name}")
    } else {
        let rendered: Vec<String> = params
            .params
            .iter()
            .map(|p| format!("{}: {}", p.name.name, p.ty.name))
            .collect();
        format!("{kw} {name}({})", rendered.join(", "))
    }
}

fn logic_ty_doc_key(ty: &LogicTy) -> Option<&'static str> {
    match ty {
        LogicTy::Bits(_) => Some("Bits"),
        LogicTy::Int(_) => Some("Int"),
        LogicTy::Enum(_) => Some("enum"),
        LogicTy::Struct { .. } => Some("struct"),
        LogicTy::Union { .. } => Some("union"),
        LogicTy::Option(_) => Some("Option"),
        LogicTy::Tuple(_) => Some("Tuple"),
        LogicTy::Array { .. } => Some("Array"),
        LogicTy::Generic(_) => Some("LogicType"),
        LogicTy::Invalid => None,
    }
}

fn doc_entry_parts(key: &str) -> (String, String, Option<&'static str>) {
    let doc = neo_syntax::docs::lookup_hover_doc(key)
        .unwrap_or_else(|| panic!("missing canonical hover doc for `{key}`"));
    (
        doc.signature.to_string(),
        doc.excerpt.to_string(),
        Some(doc.key),
    )
}

fn format_builtin_hover(kind: &BuiltinKind) -> (String, String, Option<&'static str>) {
    match kind {
        BuiltinKind::Bits => doc_entry_parts("Bits"),
        BuiltinKind::Int => doc_entry_parts("Int"),
        BuiltinKind::Array => doc_entry_parts("Array"),
        BuiltinKind::Option => doc_entry_parts("Option"),
        BuiltinKind::Decoupled => doc_entry_parts("Decoupled"),
        BuiltinKind::Tuple => doc_entry_parts("Tuple"),
        BuiltinKind::Clog2 => doc_entry_parts("clog2"),
        BuiltinKind::Timing => doc_entry_parts("Timing"),
        BuiltinKind::Dynamic => doc_entry_parts("Dynamic"),
        BuiltinKind::Reg => doc_entry_parts("Reg"),
        BuiltinKind::Synchronize => doc_entry_parts("Synchronize"),
        BuiltinKind::UnsafeCross => doc_entry_parts("UnsafeCross"),
        BuiltinKind::GraySync => doc_entry_parts("GraySync"),
        BuiltinKind::HandshakeSync => doc_entry_parts("HandshakeSync"),
        BuiltinKind::AsyncFifo => doc_entry_parts("AsyncFifo"),
        BuiltinKind::Connect => doc_entry_parts("connect"),
        BuiltinKind::ClockDivide { clock } => {
            let doc = neo_syntax::docs::lookup_hover_doc(".divide")
                .expect("missing canonical hover doc for `.divide`");
            (
                doc.signature.to_string(),
                format!("`{clock}` divided: {}", doc.excerpt),
                Some(doc.key),
            )
        }
        BuiltinKind::TimingOn { .. } => doc_entry_parts(".on"),
        BuiltinKind::ClockGate { clock } => {
            let doc = neo_syntax::docs::lookup_hover_doc(".gate")
                .expect("missing canonical hover doc for `.gate`");
            (
                doc.signature.to_string(),
                format!("`{clock}` gated: {}", doc.excerpt),
                Some(doc.key),
            )
        }
        BuiltinKind::ClockWithResetFrom { clock } => {
            let doc = neo_syntax::docs::lookup_hover_doc(".withResetFrom")
                .expect("missing canonical hover doc for `.withResetFrom`");
            (
                doc.signature.to_string(),
                format!("`{clock}` reset-synchronized: {}", doc.excerpt),
                Some(doc.key),
            )
        }
        BuiltinKind::LogicValMethod { method, .. } => match method {
            ValueMethodKind::Operation(op) => {
                let doc = neo_syntax::docs::operation_doc(*op);
                (
                    doc.signature.to_string(),
                    doc.excerpt.to_string(),
                    Some(doc.key),
                )
            }
            ValueMethodKind::CastTo => doc_entry_parts(".castTo"),
            ValueMethodKind::Repeat => doc_entry_parts(".repeat"),
            ValueMethodKind::ZExtend => doc_entry_parts(".zextend"),
            ValueMethodKind::SExtend => doc_entry_parts(".sextend"),
            ValueMethodKind::AsInt => doc_entry_parts(".asInt"),
            ValueMethodKind::Slt => doc_entry_parts(".slt"),
            ValueMethodKind::Slte => doc_entry_parts(".slte"),
            ValueMethodKind::Sgt => doc_entry_parts(".sgt"),
            ValueMethodKind::Sgte => doc_entry_parts(".sgte"),
            ValueMethodKind::Select => doc_entry_parts(".select"),
            ValueMethodKind::Map => doc_entry_parts(".map"),
        },
        BuiltinKind::UIntMethod { method, .. } => match method {
            UIntMethodKind::ToBits => doc_entry_parts(".toBits"),
            UIntMethodKind::ToInt => doc_entry_parts(".toInt"),
        },
        BuiltinKind::BoolMethod { method, .. } => match method {
            BoolMethodKind::ToBits => doc_entry_parts(".toBits"),
        },
        BuiltinKind::UnionVariantCtor { variant_name, .. } => {
            let doc_key = match variant_name.as_str() {
                "Valid" => Some("Valid"),
                "Invalid" => Some("Invalid"),
                _ => Some("union"),
            };
            (
                format!("{variant_name}(payload)"),
                "union variant constructor".to_string(),
                doc_key,
            )
        }
    }
}
