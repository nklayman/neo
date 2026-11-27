use std::collections::HashMap;
use std::rc::Rc;

use neo_diag::Span;

use crate::types::MetaVal;

/// A single lexical binding along with its definition span (if user-declared).
#[derive(Debug, Clone)]
pub struct Binding {
    pub val: MetaVal,
    pub def_span: Option<Span>,
}

/// Persistent parent-linked scope frame.
#[derive(Debug, Clone, Default)]
struct ScopeFrame {
    parent: Option<Rc<ScopeFrame>>,
    bindings: HashMap<String, Binding>,
}

/// Persistent layered lexical scope supporting O(1) child frames and O(1) closure snapshots.
#[derive(Debug, Clone)]
pub struct Scope {
    top: Rc<ScopeFrame>,
}

impl Default for Scope {
    fn default() -> Self {
        Self::new()
    }
}

impl Scope {
    pub fn new() -> Self {
        Self {
            top: Rc::new(ScopeFrame::default()),
        }
    }

    pub fn push_frame(&mut self) {
        let parent = Rc::clone(&self.top);
        self.top = Rc::new(ScopeFrame {
            parent: Some(parent),
            bindings: HashMap::new(),
        });
    }

    pub fn pop_frame(&mut self) {
        if let Some(parent) = self.top.parent.clone() {
            self.top = parent;
        }
    }

    /// Creates a child scope with a fresh empty top frame in O(1).
    pub fn child(&self) -> Self {
        Self {
            top: Rc::new(ScopeFrame {
                parent: Some(Rc::clone(&self.top)),
                bindings: HashMap::new(),
            }),
        }
    }

    /// Inserts a binding into the innermost frame (copy-on-write only on the top frame).
    pub fn insert(&mut self, name: impl Into<String>, val: MetaVal, def_span: Option<Span>) {
        Rc::make_mut(&mut self.top)
            .bindings
            .insert(name.into(), Binding { val, def_span });
    }

    /// Looks up `name` in the innermost frame only (for duplicate-declaration checks).
    pub fn get_local(&self, name: &str) -> Option<&Binding> {
        self.top.bindings.get(name)
    }

    /// Looks up `name` from innermost to outermost frame.
    pub fn lookup(&self, name: &str) -> Option<&Binding> {
        let mut cur = Some(self.top.as_ref());
        while let Some(frame) = cur {
            if let Some(binding) = frame.bindings.get(name) {
                return Some(binding);
            }
            cur = frame.parent.as_deref();
        }
        None
    }

    /// Returns a mutable reference to an existing binding (innermost match),
    /// using copy-on-write along the path to the containing frame.
    pub fn lookup_mut(&mut self, name: &str) -> Option<&mut Binding> {
        let mut depth = 0usize;
        let mut found = false;
        let mut cur = Some(self.top.as_ref());
        while let Some(frame) = cur {
            if frame.bindings.contains_key(name) {
                found = true;
                break;
            }
            depth += 1;
            cur = frame.parent.as_deref();
        }
        if !found {
            return None;
        }
        let mut frame = Rc::make_mut(&mut self.top);
        for _ in 0..depth {
            let parent = frame.parent.as_mut()?;
            frame = Rc::make_mut(parent);
        }
        frame.bindings.get_mut(name)
    }
}
