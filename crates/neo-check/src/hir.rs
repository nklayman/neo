use std::collections::HashMap;

use neo_diag::{FileId, Span};

use crate::types::{DeclId, DeclKind};

/// Canonical declaration coordinates shared between [`neo_check`] and downstream passes (`neo-elab`, LSP).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeclOrigin {
    pub decl_id: DeclId,
    pub file_id: FileId,
    pub item_index: usize,
    pub kind: DeclKind,
    pub name: String,
    pub name_span: Span,
    pub is_top: bool,
}

/// Pre-computed concrete packing layout for a checked `enum` declaration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HirEnumLayout {
    pub width: u32,
    pub variants: Vec<(String, u64)>,
}

/// Semantic resolution recorded at an AST expression/identifier span during type checking.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HirResolution {
    DeclRef(DeclOrigin),
    EnumVariant {
        decl: DeclOrigin,
        variant_name: String,
        value: u64,
    },
    UnionVariant {
        decl: DeclOrigin,
        variant_name: String,
        tag: u32,
        has_payload: bool,
    },
    OptionVariant {
        is_valid: bool,
    },
    StructField {
        decl: DeclOrigin,
        field_name: String,
        field_index: usize,
    },
}

/// Typed HIR resolution tables produced unconditionally by [`crate::check_program`]
/// and consumed by downstream passes such as `neo-elab` so they do not re-resolve
/// imports, top-level scopes, enum layouts, or declaration references from raw ASTs.
#[derive(Debug, Clone, Default)]
pub struct CheckedHir {
    /// Canonical declaration table keyed by [`DeclId`].
    pub decls: HashMap<DeclId, DeclOrigin>,
    /// Pre-resolved top-level scope bindings per file: `(local_name, origin)`.
    pub file_bindings: HashMap<FileId, Vec<(String, DeclOrigin)>>,
    /// Pre-resolved `@top` modules in the entry file, in declaration order.
    pub top_modules: Vec<DeclOrigin>,
    /// All module declarations in the entry file keyed by module name (for `--top <Name>`).
    pub entry_modules: HashMap<String, DeclOrigin>,
    /// Pre-computed concrete layouts for every checked `enum` declaration.
    pub enum_layouts: HashMap<(FileId, usize), HirEnumLayout>,
    /// Span-indexed semantic resolutions recorded during primary checking passes.
    pub resolutions: HashMap<Span, HirResolution>,
}

impl CheckedHir {
    /// Records a span resolution if `span` is non-empty and has not already been recorded
    /// (preserving the primary declaration pass over polymorphic instantiations).
    pub(crate) fn record_resolution(&mut self, span: Span, res: HirResolution) {
        if !span.is_empty() {
            self.resolutions.entry(span).or_insert(res);
        }
    }

    /// Looks up the canonical [`DeclOrigin`] for `decl_id`.
    pub fn decl(&self, decl_id: DeclId) -> Option<&DeclOrigin> {
        self.decls.get(&decl_id)
    }

    /// Returns `true` if the HIR contains resolved file bindings.
    pub fn is_populated(&self) -> bool {
        !self.file_bindings.is_empty()
    }
}
