//! Safe RAII wrapper around the Z3 C API for Neo's symbolic integer/boolean reasoning.

use z3_sys as ffi;

use std::ffi::{CStr, CString, c_uint};
use std::fmt;
use std::hash::{Hash, Hasher};
use std::rc::Rc;

/// Default solver timeout in milliseconds.
pub const DEFAULT_TIMEOUT_MS: u32 = 2000;

/// Owned Z3 context managed via reference counting (`Rc<ContextInner>`).
///
/// Every Z3 AST (`IntExpr`, `BoolExpr`, `FuncDecl`) and `Z3Solver` keeps a strong
/// `Rc<ContextInner>` clone so no native Z3 handle can ever outlive its `Z3_context`.
struct ContextInner {
    raw: ffi::Z3_context,
    int_sort: ffi::Z3_sort,
    bool_sort: ffi::Z3_sort,
    clog2_decl: ffi::Z3_func_decl,
    timeout_ms: u32,
    rlimit: Option<u32>,
}

impl ContextInner {
    fn new(timeout_ms: u32, rlimit: Option<u32>) -> Self {
        unsafe {
            let cfg = ffi::Z3_mk_config();
            assert!(!cfg.is_null(), "Z3_mk_config returned null");

            let timeout_val = CString::new(timeout_ms.to_string()).expect("valid decimal timeout");
            ffi::Z3_set_param_value(cfg, c"timeout".as_ptr(), timeout_val.as_ptr());

            if let Some(limit) = rlimit {
                let rlimit_val = CString::new(limit.to_string()).expect("valid decimal rlimit");
                ffi::Z3_set_param_value(cfg, c"rlimit".as_ptr(), rlimit_val.as_ptr());
            }

            let raw = ffi::Z3_mk_context_rc(cfg);
            ffi::Z3_del_config(cfg);
            assert!(!raw.is_null(), "Z3_mk_context_rc returned null");

            let int_sort = ffi::Z3_mk_int_sort(raw);
            ffi::Z3_inc_ref(raw, ffi::Z3_sort_to_ast(raw, int_sort));

            let bool_sort = ffi::Z3_mk_bool_sort(raw);
            ffi::Z3_inc_ref(raw, ffi::Z3_sort_to_ast(raw, bool_sort));

            let clog2_sym = ffi::Z3_mk_string_symbol(raw, c"clog2".as_ptr());
            let domain = [int_sort];
            let clog2_decl = ffi::Z3_mk_func_decl(raw, clog2_sym, 1, domain.as_ptr(), int_sort);
            ffi::Z3_inc_ref(raw, ffi::Z3_func_decl_to_ast(raw, clog2_decl));

            Self {
                raw,
                int_sort,
                bool_sort,
                clog2_decl,
                timeout_ms,
                rlimit,
            }
        }
    }
}

impl Drop for ContextInner {
    fn drop(&mut self) {
        unsafe {
            ffi::Z3_dec_ref(self.raw, ffi::Z3_func_decl_to_ast(self.raw, self.clog2_decl));
            ffi::Z3_dec_ref(self.raw, ffi::Z3_sort_to_ast(self.raw, self.bool_sort));
            ffi::Z3_dec_ref(self.raw, ffi::Z3_sort_to_ast(self.raw, self.int_sort));
            ffi::Z3_del_context(self.raw);
        }
    }
}

/// Safe handle to a reference-counted Z3 logical context.
#[derive(Clone)]
pub struct Z3Context {
    inner: Rc<ContextInner>,
}

impl Default for Z3Context {
    fn default() -> Self {
        Self::new(DEFAULT_TIMEOUT_MS, None)
    }
}

impl fmt::Debug for Z3Context {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Z3Context")
            .field("timeout_ms", &self.inner.timeout_ms)
            .field("rlimit", &self.inner.rlimit)
            .finish()
    }
}

impl Z3Context {
    /// Creates a new Z3 context with the given timeout (in milliseconds) and optional `rlimit`.
    pub fn new(timeout_ms: u32, rlimit: Option<u32>) -> Self {
        Self {
            inner: Rc::new(ContextInner::new(timeout_ms, rlimit)),
        }
    }

    /// Returns the configured timeout in milliseconds.
    pub fn timeout_ms(&self) -> u32 {
        self.inner.timeout_ms
    }

    /// Returns the configured resource limit, if any.
    pub fn rlimit(&self) -> Option<u32> {
        self.inner.rlimit
    }

    /// Creates an integer literal expression from an `i64`.
    pub fn int_val(&self, v: i64) -> IntExpr {
        let ast = unsafe { ffi::Z3_mk_int64(self.inner.raw, v, self.inner.int_sort) };
        IntExpr::from_raw(Rc::clone(&self.inner), ast)
    }

    /// Creates an integer literal expression from a `u128` (using `Z3_mk_numeral` for large values).
    pub fn int_val_u128(&self, v: u128) -> IntExpr {
        if let Ok(signed) = i64::try_from(v) {
            return self.int_val(signed);
        }
        let s = CString::new(v.to_string()).expect("decimal string has no NUL");
        let ast = unsafe { ffi::Z3_mk_numeral(self.inner.raw, s.as_ptr(), self.inner.int_sort) };
        IntExpr::from_raw(Rc::clone(&self.inner), ast)
    }

    /// Declares or retrieves a named symbolic integer constant.
    pub fn int_const(&self, name: &str) -> IntExpr {
        let cname = cstring_no_nul(name);
        let ast = unsafe {
            let sym = ffi::Z3_mk_string_symbol(self.inner.raw, cname.as_ptr());
            ffi::Z3_mk_const(self.inner.raw, sym, self.inner.int_sort)
        };
        IntExpr::from_raw(Rc::clone(&self.inner), ast)
    }

    /// Creates a fresh symbolic integer constant with the given name prefix.
    pub fn fresh_int(&self, prefix: &str) -> IntExpr {
        let cprefix = cstring_no_nul(prefix);
        let ast = unsafe {
            ffi::Z3_mk_fresh_const(self.inner.raw, cprefix.as_ptr(), self.inner.int_sort)
        };
        IntExpr::from_raw(Rc::clone(&self.inner), ast)
    }

    /// Creates a Boolean literal expression (`true` or `false`).
    pub fn bool_val(&self, v: bool) -> BoolExpr {
        let ast = unsafe {
            if v {
                ffi::Z3_mk_true(self.inner.raw)
            } else {
                ffi::Z3_mk_false(self.inner.raw)
            }
        };
        BoolExpr::from_raw(Rc::clone(&self.inner), ast)
    }

    /// Declares or retrieves a named symbolic Boolean constant.
    pub fn bool_const(&self, name: &str) -> BoolExpr {
        let cname = cstring_no_nul(name);
        let ast = unsafe {
            let sym = ffi::Z3_mk_string_symbol(self.inner.raw, cname.as_ptr());
            ffi::Z3_mk_const(self.inner.raw, sym, self.inner.bool_sort)
        };
        BoolExpr::from_raw(Rc::clone(&self.inner), ast)
    }

    /// Creates a fresh symbolic Boolean constant with the given name prefix.
    pub fn fresh_bool(&self, prefix: &str) -> BoolExpr {
        let cprefix = cstring_no_nul(prefix);
        let ast = unsafe {
            ffi::Z3_mk_fresh_const(self.inner.raw, cprefix.as_ptr(), self.inner.bool_sort)
        };
        BoolExpr::from_raw(Rc::clone(&self.inner), ast)
    }

    /// Returns the context-scoped uninterpreted `clog2: Int -> Int` function declaration.
    pub fn clog2_func(&self) -> FuncDecl {
        FuncDecl::from_raw(Rc::clone(&self.inner), self.inner.clog2_decl)
    }

    /// Computes `clog2(arg)` along with any ground axioms required when `arg` is symbolic.
    ///
    /// - If `arg.as_i64()` folds to a concrete integer `v >= 1`, returns `(int_val(clog2(v)), vec![])`.
    /// - Otherwise applies the uninterpreted `clog2: Int -> Int` declaration and returns the
    ///   ground axioms:
    ///   - `(arg >= 1) => (0 <= clog2(arg) && clog2(arg) < arg)`
    ///   - `(arg == 1) => (clog2(arg) == 0)`
    ///   - `(arg >= 2) => (clog2(arg) >= 1)`
    pub fn clog2(&self, arg: &IntExpr) -> (IntExpr, Vec<BoolExpr>) {
        assert_same_ctx(&self.inner, &arg.ctx);
        if let Some(v) = arg.as_i64()
            && v >= 1
        {
            return (self.int_val(concrete_clog2(v)), Vec::new());
        }
        let app = self.clog2_func().apply_int(&[arg]);
        let axioms = self.build_clog2_axioms(arg, &app);
        (app, axioms)
    }

    /// Returns the `clog2(arg)` expression (folding concretely when `arg.as_i64() >= Some(1)`).
    pub fn clog2_expr(&self, arg: &IntExpr) -> IntExpr {
        assert_same_ctx(&self.inner, &arg.ctx);
        if let Some(v) = arg.as_i64()
            && v >= 1
        {
            return self.int_val(concrete_clog2(v));
        }
        self.clog2_func().apply_int(&[arg])
    }

    /// Returns the ground axioms for `clog2(arg)` (empty if `arg` folds to a concrete `v >= 1`).
    pub fn clog2_axioms(&self, arg: &IntExpr) -> Vec<BoolExpr> {
        self.clog2(arg).1
    }

    fn build_clog2_axioms(&self, arg: &IntExpr, app: &IntExpr) -> Vec<BoolExpr> {
        let zero = self.int_val(0);
        let one = self.int_val(1);
        let two = self.int_val(2);

        let ax_bounds = arg
            .ge(&one)
            .implies(&zero.le(app).and(&app.lt(arg)));
        let ax_one = arg.eq(&one).implies(&app.eq(&zero));
        let ax_ge_two = arg.ge(&two).implies(&app.ge(&one));

        vec![ax_bounds, ax_one, ax_ge_two]
    }

    /// Creates a new incremental `Z3Solver` associated with this context.
    pub fn solver(&self) -> Z3Solver {
        Z3Solver::new(Rc::clone(&self.inner))
    }
}

/// Computes `ceil(log2(v))` for `v >= 1`.
fn concrete_clog2(v: i64) -> i64 {
    debug_assert!(v >= 1);
    if v == 1 {
        0
    } else {
        (64 - ((v - 1) as u64).leading_zeros()) as i64
    }
}

fn cstring_no_nul(s: &str) -> CString {
    CString::new(s).expect("Z3 string argument must not contain interior NUL bytes")
}

fn assert_same_ctx(a: &Rc<ContextInner>, b: &Rc<ContextInner>) {
    assert!(
        Rc::ptr_eq(a, b),
        "Z3 objects belong to different Z3Context instances"
    );
}

fn format_ast(ctx: &ContextInner, ast: ffi::Z3_ast, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    let s = unsafe {
        let ptr = ffi::Z3_ast_to_string(ctx.raw, ast);
        assert!(!ptr.is_null(), "Z3_ast_to_string returned null");
        CStr::from_ptr(ptr).to_string_lossy()
    };
    f.write_str(&s)
}

/// Reference-counted Z3 function declaration (`Z3_func_decl`).
pub struct FuncDecl {
    ctx: Rc<ContextInner>,
    decl: ffi::Z3_func_decl,
}

impl FuncDecl {
    fn from_raw(ctx: Rc<ContextInner>, decl: ffi::Z3_func_decl) -> Self {
        assert!(!decl.is_null(), "Z3 returned a null Z3_func_decl");
        unsafe {
            let ast = ffi::Z3_func_decl_to_ast(ctx.raw, decl);
            ffi::Z3_inc_ref(ctx.raw, ast);
        }
        Self { ctx, decl }
    }

    /// Applies this `Int -> ... -> Int` function declaration to integer arguments.
    pub fn apply_int(&self, args: &[&IntExpr]) -> IntExpr {
        let mut raw_args = Vec::with_capacity(args.len());
        for arg in args {
            assert_same_ctx(&self.ctx, &arg.ctx);
            raw_args.push(arg.ast);
        }
        let ast = unsafe {
            ffi::Z3_mk_app(
                self.ctx.raw,
                self.decl,
                raw_args.len() as c_uint,
                raw_args.as_ptr(),
            )
        };
        IntExpr::from_raw(Rc::clone(&self.ctx), ast)
    }
}

impl Clone for FuncDecl {
    fn clone(&self) -> Self {
        unsafe {
            let ast = ffi::Z3_func_decl_to_ast(self.ctx.raw, self.decl);
            ffi::Z3_inc_ref(self.ctx.raw, ast);
        }
        Self {
            ctx: Rc::clone(&self.ctx),
            decl: self.decl,
        }
    }
}

impl Drop for FuncDecl {
    fn drop(&mut self) {
        unsafe {
            let ast = ffi::Z3_func_decl_to_ast(self.ctx.raw, self.decl);
            ffi::Z3_dec_ref(self.ctx.raw, ast);
        }
    }
}

impl PartialEq for FuncDecl {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.ctx, &other.ctx)
            && unsafe {
                let a = ffi::Z3_func_decl_to_ast(self.ctx.raw, self.decl);
                let b = ffi::Z3_func_decl_to_ast(self.ctx.raw, other.decl);
                ffi::Z3_is_eq_ast(self.ctx.raw, a, b)
            }
    }
}

impl Eq for FuncDecl {}

impl Hash for FuncDecl {
    fn hash<H: Hasher>(&self, state: &mut H) {
        (Rc::as_ptr(&self.ctx) as usize).hash(state);
        let h = unsafe {
            let a = ffi::Z3_func_decl_to_ast(self.ctx.raw, self.decl);
            ffi::Z3_get_ast_hash(self.ctx.raw, a)
        };
        h.hash(state);
    }
}

impl fmt::Display for FuncDecl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let ast = unsafe { ffi::Z3_func_decl_to_ast(self.ctx.raw, self.decl) };
        format_ast(&self.ctx, ast, f)
    }
}

impl fmt::Debug for FuncDecl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

/// Reference-counted Z3 integer expression (`Int` sort).
pub struct IntExpr {
    ctx: Rc<ContextInner>,
    ast: ffi::Z3_ast,
}

impl IntExpr {
    fn from_raw(ctx: Rc<ContextInner>, ast: ffi::Z3_ast) -> Self {
        assert!(!ast.is_null(), "Z3 returned a null Z3_ast");
        unsafe {
            ffi::Z3_inc_ref(ctx.raw, ast);
        }
        Self { ctx, ast }
    }

    /// Integer addition: `self + other`.
    pub fn add(&self, other: &IntExpr) -> IntExpr {
        assert_same_ctx(&self.ctx, &other.ctx);
        let args = [self.ast, other.ast];
        let ast = unsafe { ffi::Z3_mk_add(self.ctx.raw, 2, args.as_ptr()) };
        IntExpr::from_raw(Rc::clone(&self.ctx), ast)
    }

    /// Integer subtraction: `self - other`.
    pub fn sub(&self, other: &IntExpr) -> IntExpr {
        assert_same_ctx(&self.ctx, &other.ctx);
        let args = [self.ast, other.ast];
        let ast = unsafe { ffi::Z3_mk_sub(self.ctx.raw, 2, args.as_ptr()) };
        IntExpr::from_raw(Rc::clone(&self.ctx), ast)
    }

    /// Integer multiplication: `self * other`.
    pub fn mul(&self, other: &IntExpr) -> IntExpr {
        assert_same_ctx(&self.ctx, &other.ctx);
        let args = [self.ast, other.ast];
        let ast = unsafe { ffi::Z3_mk_mul(self.ctx.raw, 2, args.as_ptr()) };
        IntExpr::from_raw(Rc::clone(&self.ctx), ast)
    }

    /// Integer division: `self div other`.
    pub fn div(&self, other: &IntExpr) -> IntExpr {
        assert_same_ctx(&self.ctx, &other.ctx);
        let ast = unsafe { ffi::Z3_mk_div(self.ctx.raw, self.ast, other.ast) };
        IntExpr::from_raw(Rc::clone(&self.ctx), ast)
    }

    /// Integer remainder: `self rem other`.
    pub fn rem(&self, other: &IntExpr) -> IntExpr {
        assert_same_ctx(&self.ctx, &other.ctx);
        let ast = unsafe { ffi::Z3_mk_rem(self.ctx.raw, self.ast, other.ast) };
        IntExpr::from_raw(Rc::clone(&self.ctx), ast)
    }

    /// Integer Euclidean modulus: `self mod other`.
    pub fn modulo(&self, other: &IntExpr) -> IntExpr {
        assert_same_ctx(&self.ctx, &other.ctx);
        let ast = unsafe { ffi::Z3_mk_mod(self.ctx.raw, self.ast, other.ast) };
        IntExpr::from_raw(Rc::clone(&self.ctx), ast)
    }

    /// Unary negation: `-self`.
    pub fn neg(&self) -> IntExpr {
        let ast = unsafe { ffi::Z3_mk_unary_minus(self.ctx.raw, self.ast) };
        IntExpr::from_raw(Rc::clone(&self.ctx), ast)
    }

    /// Equality: `self == other`.
    pub fn eq(&self, other: &IntExpr) -> BoolExpr {
        assert_same_ctx(&self.ctx, &other.ctx);
        let ast = unsafe { ffi::Z3_mk_eq(self.ctx.raw, self.ast, other.ast) };
        BoolExpr::from_raw(Rc::clone(&self.ctx), ast)
    }

    /// Inequality: `self != other`.
    pub fn neq(&self, other: &IntExpr) -> BoolExpr {
        self.eq(other).not()
    }

    /// Strict less-than: `self < other`.
    pub fn lt(&self, other: &IntExpr) -> BoolExpr {
        assert_same_ctx(&self.ctx, &other.ctx);
        let ast = unsafe { ffi::Z3_mk_lt(self.ctx.raw, self.ast, other.ast) };
        BoolExpr::from_raw(Rc::clone(&self.ctx), ast)
    }

    /// Less-than-or-equal: `self <= other`.
    pub fn le(&self, other: &IntExpr) -> BoolExpr {
        assert_same_ctx(&self.ctx, &other.ctx);
        let ast = unsafe { ffi::Z3_mk_le(self.ctx.raw, self.ast, other.ast) };
        BoolExpr::from_raw(Rc::clone(&self.ctx), ast)
    }

    /// Strict greater-than: `self > other`.
    pub fn gt(&self, other: &IntExpr) -> BoolExpr {
        assert_same_ctx(&self.ctx, &other.ctx);
        let ast = unsafe { ffi::Z3_mk_gt(self.ctx.raw, self.ast, other.ast) };
        BoolExpr::from_raw(Rc::clone(&self.ctx), ast)
    }

    /// Greater-than-or-equal: `self >= other`.
    pub fn ge(&self, other: &IntExpr) -> BoolExpr {
        assert_same_ctx(&self.ctx, &other.ctx);
        let ast = unsafe { ffi::Z3_mk_ge(self.ctx.raw, self.ast, other.ast) };
        BoolExpr::from_raw(Rc::clone(&self.ctx), ast)
    }

    /// Returns a simplified version of this integer expression via `Z3_simplify`.
    pub fn simplify(&self) -> IntExpr {
        let ast = unsafe { ffi::Z3_simplify(self.ctx.raw, self.ast) };
        IntExpr::from_raw(Rc::clone(&self.ctx), ast)
    }

    /// Attempts to extract a concrete `i64` value (simplifying first if needed).
    pub fn as_i64(&self) -> Option<i64> {
        if let Some(v) = self.try_numeral_i64() {
            return Some(v);
        }
        self.simplify().try_numeral_i64()
    }

    fn try_numeral_i64(&self) -> Option<i64> {
        unsafe {
            if ffi::Z3_get_ast_kind(self.ctx.raw, self.ast) != ffi::AstKind::Numeral {
                return None;
            }
            let mut out: i64 = 0;
            if ffi::Z3_get_numeral_int64(self.ctx.raw, self.ast, &mut out) {
                Some(out)
            } else {
                None
            }
        }
    }
}

impl Clone for IntExpr {
    fn clone(&self) -> Self {
        unsafe {
            ffi::Z3_inc_ref(self.ctx.raw, self.ast);
        }
        Self {
            ctx: Rc::clone(&self.ctx),
            ast: self.ast,
        }
    }
}

impl Drop for IntExpr {
    fn drop(&mut self) {
        unsafe {
            ffi::Z3_dec_ref(self.ctx.raw, self.ast);
        }
    }
}

impl PartialEq for IntExpr {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.ctx, &other.ctx)
            && unsafe { ffi::Z3_is_eq_ast(self.ctx.raw, self.ast, other.ast) }
    }
}

impl Eq for IntExpr {}

impl Hash for IntExpr {
    fn hash<H: Hasher>(&self, state: &mut H) {
        (Rc::as_ptr(&self.ctx) as usize).hash(state);
        let h = unsafe { ffi::Z3_get_ast_hash(self.ctx.raw, self.ast) };
        h.hash(state);
    }
}

impl fmt::Display for IntExpr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        format_ast(&self.ctx, self.ast, f)
    }
}

impl fmt::Debug for IntExpr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

/// Reference-counted Z3 Boolean expression (`Bool` sort).
pub struct BoolExpr {
    ctx: Rc<ContextInner>,
    ast: ffi::Z3_ast,
}

impl BoolExpr {
    fn from_raw(ctx: Rc<ContextInner>, ast: ffi::Z3_ast) -> Self {
        assert!(!ast.is_null(), "Z3 returned a null Z3_ast");
        unsafe {
            ffi::Z3_inc_ref(ctx.raw, ast);
        }
        Self { ctx, ast }
    }

    /// Logical negation: `!self`.
    pub fn not(&self) -> BoolExpr {
        let ast = unsafe { ffi::Z3_mk_not(self.ctx.raw, self.ast) };
        BoolExpr::from_raw(Rc::clone(&self.ctx), ast)
    }

    /// Logical conjunction: `self && other`.
    pub fn and(&self, other: &BoolExpr) -> BoolExpr {
        assert_same_ctx(&self.ctx, &other.ctx);
        let args = [self.ast, other.ast];
        let ast = unsafe { ffi::Z3_mk_and(self.ctx.raw, 2, args.as_ptr()) };
        BoolExpr::from_raw(Rc::clone(&self.ctx), ast)
    }

    /// Logical disjunction: `self || other`.
    pub fn or(&self, other: &BoolExpr) -> BoolExpr {
        assert_same_ctx(&self.ctx, &other.ctx);
        let args = [self.ast, other.ast];
        let ast = unsafe { ffi::Z3_mk_or(self.ctx.raw, 2, args.as_ptr()) };
        BoolExpr::from_raw(Rc::clone(&self.ctx), ast)
    }

    /// Logical exclusive-or: `self ^ other`.
    pub fn xor(&self, other: &BoolExpr) -> BoolExpr {
        assert_same_ctx(&self.ctx, &other.ctx);
        let ast = unsafe { ffi::Z3_mk_xor(self.ctx.raw, self.ast, other.ast) };
        BoolExpr::from_raw(Rc::clone(&self.ctx), ast)
    }

    /// Logical implication: `self => other`.
    pub fn implies(&self, other: &BoolExpr) -> BoolExpr {
        assert_same_ctx(&self.ctx, &other.ctx);
        let ast = unsafe { ffi::Z3_mk_implies(self.ctx.raw, self.ast, other.ast) };
        BoolExpr::from_raw(Rc::clone(&self.ctx), ast)
    }

    /// Boolean equivalence: `self == other`.
    pub fn eq(&self, other: &BoolExpr) -> BoolExpr {
        assert_same_ctx(&self.ctx, &other.ctx);
        let ast = unsafe { ffi::Z3_mk_eq(self.ctx.raw, self.ast, other.ast) };
        BoolExpr::from_raw(Rc::clone(&self.ctx), ast)
    }

    /// Boolean inequality: `self != other`.
    pub fn neq(&self, other: &BoolExpr) -> BoolExpr {
        self.eq(other).not()
    }

    /// If-then-else returning an integer expression: `if self { then_v } else { else_v }`.
    pub fn ite_int(&self, then_v: &IntExpr, else_v: &IntExpr) -> IntExpr {
        assert_same_ctx(&self.ctx, &then_v.ctx);
        assert_same_ctx(&self.ctx, &else_v.ctx);
        let ast = unsafe { ffi::Z3_mk_ite(self.ctx.raw, self.ast, then_v.ast, else_v.ast) };
        IntExpr::from_raw(Rc::clone(&self.ctx), ast)
    }

    /// If-then-else returning a Boolean expression: `if self { then_v } else { else_v }`.
    pub fn ite_bool(&self, then_v: &BoolExpr, else_v: &BoolExpr) -> BoolExpr {
        assert_same_ctx(&self.ctx, &then_v.ctx);
        assert_same_ctx(&self.ctx, &else_v.ctx);
        let ast = unsafe { ffi::Z3_mk_ite(self.ctx.raw, self.ast, then_v.ast, else_v.ast) };
        BoolExpr::from_raw(Rc::clone(&self.ctx), ast)
    }

    /// Returns a simplified version of this Boolean expression via `Z3_simplify`.
    pub fn simplify(&self) -> BoolExpr {
        let ast = unsafe { ffi::Z3_simplify(self.ctx.raw, self.ast) };
        BoolExpr::from_raw(Rc::clone(&self.ctx), ast)
    }

    /// Attempts to extract a concrete `bool` value (simplifying first if needed).
    pub fn as_bool(&self) -> Option<bool> {
        if let Some(b) = self.try_bool_value() {
            return Some(b);
        }
        self.simplify().try_bool_value()
    }

    fn try_bool_value(&self) -> Option<bool> {
        match unsafe { ffi::Z3_get_bool_value(self.ctx.raw, self.ast) } {
            ffi::Z3_L_TRUE => Some(true),
            ffi::Z3_L_FALSE => Some(false),
            _ => None,
        }
    }
}

impl Clone for BoolExpr {
    fn clone(&self) -> Self {
        unsafe {
            ffi::Z3_inc_ref(self.ctx.raw, self.ast);
        }
        Self {
            ctx: Rc::clone(&self.ctx),
            ast: self.ast,
        }
    }
}

impl Drop for BoolExpr {
    fn drop(&mut self) {
        unsafe {
            ffi::Z3_dec_ref(self.ctx.raw, self.ast);
        }
    }
}

impl PartialEq for BoolExpr {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.ctx, &other.ctx)
            && unsafe { ffi::Z3_is_eq_ast(self.ctx.raw, self.ast, other.ast) }
    }
}

impl Eq for BoolExpr {}

impl Hash for BoolExpr {
    fn hash<H: Hasher>(&self, state: &mut H) {
        (Rc::as_ptr(&self.ctx) as usize).hash(state);
        let h = unsafe { ffi::Z3_get_ast_hash(self.ctx.raw, self.ast) };
        h.hash(state);
    }
}

impl fmt::Display for BoolExpr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        format_ast(&self.ctx, self.ast, f)
    }
}

impl fmt::Debug for BoolExpr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

/// Satisfiability result returned by [`Z3Solver::check`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CheckResult {
    Sat,
    Unsat,
    Unknown,
}

/// Validity result returned by [`Z3Solver::check_validity`] and [`Z3Solver::check_implies`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Validity {
    Valid,
    Invalid,
    Unknown,
}

/// Incremental SMT solver bound to a [`Z3Context`].
pub struct Z3Solver {
    ctx: Rc<ContextInner>,
    solver: ffi::Z3_solver,
}

impl Z3Solver {
    fn new(ctx: Rc<ContextInner>) -> Self {
        let solver = unsafe { ffi::Z3_mk_solver(ctx.raw) };
        assert!(!solver.is_null(), "Z3_mk_solver returned null");
        unsafe {
            ffi::Z3_solver_inc_ref(ctx.raw, solver);
        }
        let s = Self { ctx, solver };
        s.apply_params();
        s
    }

    fn apply_params(&self) {
        unsafe {
            let params = ffi::Z3_mk_params(self.ctx.raw);
            ffi::Z3_params_inc_ref(self.ctx.raw, params);

            let timeout_sym = ffi::Z3_mk_string_symbol(self.ctx.raw, c"timeout".as_ptr());
            ffi::Z3_params_set_uint(self.ctx.raw, params, timeout_sym, self.ctx.timeout_ms);

            if let Some(limit) = self.ctx.rlimit {
                let rlimit_sym = ffi::Z3_mk_string_symbol(self.ctx.raw, c"rlimit".as_ptr());
                ffi::Z3_params_set_uint(self.ctx.raw, params, rlimit_sym, limit);
            }

            ffi::Z3_solver_set_params(self.ctx.raw, self.solver, params);
            ffi::Z3_params_dec_ref(self.ctx.raw, params);
        }
    }

    /// Creates a new backtracking scope on the solver stack.
    pub fn push(&self) {
        unsafe {
            ffi::Z3_solver_push(self.ctx.raw, self.solver);
        }
    }

    /// Pops one backtracking scope from the solver stack.
    pub fn pop(&self) {
        unsafe {
            ffi::Z3_solver_pop(self.ctx.raw, self.solver, 1);
        }
    }

    /// Executes `f` inside a pushed solver scope, automatically popping even on panic.
    pub fn with_scope<R>(&self, f: impl FnOnce(&Self) -> R) -> R {
        struct ScopeGuard<'a>(&'a Z3Solver);
        impl Drop for ScopeGuard<'_> {
            fn drop(&mut self) {
                self.0.pop();
            }
        }
        self.push();
        let _guard = ScopeGuard(self);
        f(self)
    }

    /// Removes all assertions and scopes from the solver, preserving configured parameters.
    pub fn reset(&self) {
        unsafe {
            ffi::Z3_solver_reset(self.ctx.raw, self.solver);
        }
        self.apply_params();
    }

    /// Asserts a Boolean constraint into the current solver scope.
    pub fn assert(&self, expr: &BoolExpr) {
        assert_same_ctx(&self.ctx, &expr.ctx);
        unsafe {
            ffi::Z3_solver_assert(self.ctx.raw, self.solver, expr.ast);
        }
    }

    /// Checks satisfiability of all currently asserted constraints.
    pub fn check(&self) -> CheckResult {
        match unsafe { ffi::Z3_solver_check(self.ctx.raw, self.solver) } {
            ffi::Z3_L_TRUE => CheckResult::Sat,
            ffi::Z3_L_FALSE => CheckResult::Unsat,
            _ => CheckResult::Unknown,
        }
    }

    /// Checks whether `expr` is valid under the current solver assertions.
    ///
    /// Fast-paths constant Boolean expressions (`Some(true) => Valid`, `Some(false) => Invalid`).
    /// Otherwise asserts `!expr` inside a temporary [`Self::with_scope`]:
    /// `Unsat => Valid`, `Sat => Invalid`, `Unknown => Unknown`.
    pub fn check_validity(&self, expr: &BoolExpr) -> Validity {
        assert_same_ctx(&self.ctx, &expr.ctx);
        match expr.as_bool() {
            Some(true) => return Validity::Valid,
            Some(false) => return Validity::Invalid,
            None => {}
        }
        let negated = expr.not();
        self.with_scope(|s| {
            s.assert(&negated);
            match s.check() {
                CheckResult::Unsat => Validity::Valid,
                CheckResult::Sat => Validity::Invalid,
                CheckResult::Unknown => Validity::Unknown,
            }
        })
    }

    /// Checks whether `premise => conclusion` is valid under the current solver assertions.
    pub fn check_implies(&self, premise: &BoolExpr, conclusion: &BoolExpr) -> Validity {
        assert_same_ctx(&self.ctx, &premise.ctx);
        assert_same_ctx(&self.ctx, &conclusion.ctx);
        self.check_validity(&premise.implies(conclusion))
    }
}

impl Drop for Z3Solver {
    fn drop(&mut self) {
        unsafe {
            ffi::Z3_solver_dec_ref(self.ctx.raw, self.solver);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn basic_arithmetic_and_simplification() {
        let ctx = Z3Context::default();
        let a = ctx.int_val(10);
        let b = ctx.int_val(3);

        assert_eq!(a.add(&b).as_i64(), Some(13));
        assert_eq!(a.sub(&b).as_i64(), Some(7));
        assert_eq!(a.mul(&b).as_i64(), Some(30));
        assert_eq!(a.div(&b).as_i64(), Some(3));
        assert_eq!(a.rem(&b).as_i64(), Some(1));
        assert_eq!(a.neg().as_i64(), Some(-10));
        assert_eq!(ctx.int_val(-42).as_i64(), Some(-42));
        assert_eq!(ctx.int_val(i64::MIN).as_i64(), Some(i64::MIN));

        // Large u128 value beyond i64::MAX
        let big = ctx.int_val_u128(u128::from(u64::MAX) + 10);
        assert_eq!(big.as_i64(), None);
        let big_minus = big.sub(&ctx.int_val_u128(u128::from(u64::MAX)));
        assert_eq!(big_minus.as_i64(), Some(10));

        // Symbolic expression does not fold to i64
        let x = ctx.int_const("x");
        assert_eq!(x.as_i64(), None);
        assert_eq!(x.sub(&x).as_i64(), Some(0));

        // Boolean operations and ite_int
        let cond = a.gt(&b);
        assert_eq!(cond.as_bool(), Some(true));
        assert_eq!(cond.not().as_bool(), Some(false));
        assert_eq!(cond.ite_int(&a, &b).as_i64(), Some(10));
        assert_eq!(cond.not().ite_int(&a, &b).as_i64(), Some(3));
        assert_eq!(ctx.bool_val(true).xor(&ctx.bool_val(true)).as_bool(), Some(false));
        assert_eq!(ctx.bool_val(false).or(&ctx.bool_val(true)).as_bool(), Some(true));
        assert_eq!(ctx.bool_val(true).eq(&ctx.bool_val(false)).as_bool(), Some(false));
        assert_eq!(ctx.bool_val(true).neq(&ctx.bool_val(false)).as_bool(), Some(true));

        // Display / Debug formatting
        assert_eq!(format!("{x}"), "x");
        assert_eq!(format!("{x:?}"), "x");
    }

    #[test]
    fn validity_and_implies() {
        let ctx = Z3Context::default();
        let solver = ctx.solver();
        let x = ctx.int_const("x");
        let y = ctx.int_const("y");

        // Fast-path constants
        assert_eq!(solver.check_validity(&ctx.bool_val(true)), Validity::Valid);
        assert_eq!(solver.check_validity(&ctx.bool_val(false)), Validity::Invalid);

        // Valid arithmetic identity: (x + 1) > x
        let one = ctx.int_val(1);
        assert_eq!(solver.check_validity(&x.add(&one).gt(&x)), Validity::Valid);

        // Invalid: x > 0 is not universally valid
        assert_eq!(solver.check_validity(&x.gt(&ctx.int_val(0))), Validity::Invalid);

        // Implication: (x > 5 && y > x) => (y >= 7)
        let premise = x.gt(&ctx.int_val(5)).and(&y.gt(&x));
        let conclusion = y.ge(&ctx.int_val(7));
        assert_eq!(solver.check_implies(&premise, &conclusion), Validity::Valid);

        // Invalid implication: (x > 5) => (x > 10)
        assert_eq!(
            solver.check_implies(&x.gt(&ctx.int_val(5)), &x.gt(&ctx.int_val(10))),
            Validity::Invalid
        );
    }

    #[test]
    fn with_scope_rollback_and_reset() {
        let ctx = Z3Context::default();
        let solver = ctx.solver();
        let x = ctx.int_const("x");
        let zero = ctx.int_val(0);
        let ten = ctx.int_val(10);

        // Depth 0: x >= 0
        solver.assert(&x.ge(&zero));
        assert_eq!(solver.check_validity(&x.ge(&zero)), Validity::Valid);
        assert_eq!(solver.check_validity(&x.ge(&ten)), Validity::Invalid);

        // Inside scope: assert x >= 10 -> now x >= 10 is valid
        let inside = solver.with_scope(|s| {
            s.assert(&x.ge(&ten));
            s.check_validity(&x.ge(&ten))
        });
        assert_eq!(inside, Validity::Valid);

        // After scope rollback: depth 0 is NOT polluted
        assert_eq!(solver.check_validity(&x.ge(&ten)), Validity::Invalid);
        assert_eq!(solver.check_validity(&x.ge(&zero)), Validity::Valid);

        // After reset: depth 0 assertion x >= 0 is also gone
        solver.reset();
        assert_eq!(solver.check_validity(&x.ge(&zero)), Validity::Invalid);
        assert_eq!(solver.check(), CheckResult::Sat);
    }

    #[test]
    fn eq_and_hash_in_hashmap() {
        let ctx = Z3Context::default();
        let x1 = ctx.int_const("x");
        let x2 = ctx.int_const("x");
        let y = ctx.int_const("y");
        let f1 = ctx.fresh_int("tmp");
        let f2 = ctx.fresh_int("tmp");

        assert_eq!(x1, x2);
        assert_ne!(x1, y);
        assert_ne!(f1, f2);

        let mut int_map: HashMap<IntExpr, &str> = HashMap::new();
        int_map.insert(x1.clone(), "first");
        int_map.insert(y.clone(), "second");
        assert_eq!(int_map.get(&x2), Some(&"first"));
        assert_eq!(int_map.get(&y), Some(&"second"));
        assert_eq!(int_map.len(), 2);

        let b1 = x1.lt(&y);
        let b2 = x2.lt(&y);
        let b3 = x1.gt(&y);
        assert_eq!(b1, b2);
        assert_ne!(b1, b3);

        let mut bool_map: HashMap<BoolExpr, usize> = HashMap::new();
        bool_map.insert(b1, 1);
        assert_eq!(bool_map.get(&b2), Some(&1));
        assert_eq!(bool_map.get(&b3), None);

        // Separate contexts must never compare equal even for identical names
        let ctx2 = Z3Context::default();
        let x_other = ctx2.int_const("x");
        assert_ne!(x1, x_other);
    }

    #[test]
    fn clog2_concrete_and_symbolic() {
        let ctx = Z3Context::default();
        let solver = ctx.solver();

        // Concrete folding produces empty axioms
        for (input, expected) in [(1, 0), (2, 1), (3, 2), (4, 2), (5, 3), (32, 5), (33, 6)] {
            let (expr, axioms) = ctx.clog2(&ctx.int_val(input));
            assert_eq!(expr.as_i64(), Some(expected), "clog2({input})");
            assert!(axioms.is_empty(), "concrete clog2({input}) must have no axioms");
        }

        // Concrete expression that simplifies to 32 also folds
        let expr_32 = ctx.int_val(16).mul(&ctx.int_val(2));
        let (c32, ax32) = ctx.clog2(&expr_32);
        assert_eq!(c32.as_i64(), Some(5));
        assert!(ax32.is_empty());

        // Symbolic clog2 proofs
        let n = ctx.int_const("n");
        let (cn, axioms) = ctx.clog2(&n);
        assert_eq!(cn.as_i64(), None);
        assert_eq!(axioms.len(), 3);

        for ax in &axioms {
            solver.assert(ax);
        }

        let zero = ctx.int_val(0);
        let one = ctx.int_val(1);
        let two = ctx.int_val(2);

        // n >= 2 => clog2(n) >= 1
        assert_eq!(solver.check_implies(&n.ge(&two), &cn.ge(&one)), Validity::Valid);
        // n == 1 => clog2(n) == 0
        assert_eq!(solver.check_implies(&n.eq(&one), &cn.eq(&zero)), Validity::Valid);
        // n >= 1 => 0 <= clog2(n) && clog2(n) < n
        assert_eq!(
            solver.check_implies(&n.ge(&one), &zero.le(&cn).and(&cn.lt(&n))),
            Validity::Valid
        );
        // Unconstrained n >= 2 does NOT imply clog2(n) >= 2 (counterexample: n = 2)
        assert_eq!(solver.check_implies(&n.ge(&two), &cn.ge(&two)), Validity::Invalid);
    }

    #[test]
    fn unknown_handling_with_tiny_rlimit() {
        // Non-linear integer arithmetic with rlimit=1 reliably triggers Unknown.
        let ctx = Z3Context::new(2000, Some(1));
        assert_eq!(unsafe { ffi::Z3_get_error_code(ctx.inner.raw) }, ffi::ErrorCode::OK);
        let solver = ctx.solver();
        assert_eq!(unsafe { ffi::Z3_get_error_code(ctx.inner.raw) }, ffi::ErrorCode::OK);

        let x = ctx.int_const("x");
        let y = ctx.int_const("y");
        let z = ctx.int_const("z");

        // Fermat-style non-linear constraint: x^3 + y^3 == z^3 && x > 0 && y > 0 && z > 0
        let x3 = x.mul(&x).mul(&x);
        let y3 = y.mul(&y).mul(&y);
        let z3 = z.mul(&z).mul(&z);
        let zero = ctx.int_val(0);
        let hard = x3
            .add(&y3)
            .eq(&z3)
            .and(&x.gt(&zero))
            .and(&y.gt(&zero))
            .and(&z.gt(&zero));

        solver.assert(&hard);
        assert_eq!(solver.check(), CheckResult::Unknown);

        // Validity check on a hard formula also returns Unknown cleanly.
        solver.reset();
        assert_eq!(solver.check_validity(&hard.not()), Validity::Unknown);
    }

    #[test]
    fn drop_stress_2000_asts_and_lifetime_safety() {
        // Create 2,000 ASTs, drop the Z3Context handle early, and ensure ASTs still
        // safely keep ContextInner alive until they are all dropped.
        let kept_expr: IntExpr;
        let kept_bool: BoolExpr;
        let kept_solver: Z3Solver;
        {
            let ctx = Z3Context::default();
            let base = ctx.int_const("stress_x");
            let mut acc = base.clone();
            let mut exprs = Vec::with_capacity(2000);
            for i in 0..2000i64 {
                let c = ctx.int_val(i);
                let next = base.add(&c);
                acc = acc.add(&c);
                exprs.push(next);
            }
            assert_eq!(exprs.len(), 2000);
            kept_expr = acc;
            kept_bool = kept_expr.ge(&base);
            kept_solver = ctx.solver();
            drop(exprs);
        }
        // Z3Context is dropped here, but kept_expr, kept_bool, and kept_solver are still valid!
        assert_eq!(kept_solver.check_validity(&kept_bool), Validity::Valid);
        drop(kept_bool);
        drop(kept_expr);
        drop(kept_solver);
    }
}
