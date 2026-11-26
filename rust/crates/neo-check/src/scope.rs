use std::collections::HashMap;

use neo_diag::Span;

use crate::types::MetaVal;

/// A single lexical binding along with its definition span (if user-declared).
#[derive(Debug, Clone)]
pub struct Binding {
    pub val: MetaVal,
    pub def_span: Option<Span>,
}

/// Layered lexical scope supporting nested blocks and cheap snapshots for lambdas.
#[derive(Debug, Clone, Default)]
pub struct Scope {
    frames: Vec<HashMap<String, Binding>>,
}

impl Scope {
    pub fn new() -> Self {
        Self {
            frames: vec![HashMap::new()],
        }
    }

    pub fn push_frame(&mut self) {
        self.frames.push(HashMap::new());
    }

    pub fn pop_frame(&mut self) {
        if self.frames.len() > 1 {
            self.frames.pop();
        }
    }

    /// Creates a child scope with a fresh empty top frame.
    pub fn child(&self) -> Self {
        let mut cloned = self.clone();
        cloned.push_frame();
        cloned
    }

    /// Inserts a binding into the innermost frame.
    pub fn insert(&mut self, name: impl Into<String>, val: MetaVal, def_span: Option<Span>) {
        if let Some(top) = self.frames.last_mut() {
            top.insert(name.into(), Binding { val, def_span });
        }
    }

    /// Looks up `name` in the innermost frame only (for duplicate-declaration checks).
    pub fn get_local(&self, name: &str) -> Option<&Binding> {
        self.frames.last().and_then(|f| f.get(name))
    }

    /// Looks up `name` from innermost to outermost frame.
    pub fn lookup(&self, name: &str) -> Option<&Binding> {
        for frame in self.frames.iter().rev() {
            if let Some(binding) = frame.get(name) {
                return Some(binding);
            }
        }
        None
    }

    /// Returns a mutable reference to an existing binding (innermost match).
    pub fn lookup_mut(&mut self, name: &str) -> Option<&mut Binding> {
        for frame in self.frames.iter_mut().rev() {
            if let Some(binding) = frame.get_mut(name) {
                return Some(binding);
            }
        }
        None
    }
}
