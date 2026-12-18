//! Safe wrapper around the public `z3` crate for Neo's symbolic integer/boolean reasoning.

mod fmt;

use std::cell::RefCell;
use std::fmt as std_fmt;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};

use z3::ast::{Ast, Dynamic};

thread_local! {
    /// Active cancellation token for the thread-local Z3 context, used to skip
    /// `Z3_simplify` calls once interrupted (older Z3 releases such as 4.8.12 return
    /// NULL from `Z3_simplify` on an interrupted context, which panics in `z3::ast::Ast::simplify`).
    static ACTIVE_CANCEL: RefCell<Option<CancelToken>> = const { RefCell::new(None) };
}

fn current_context_cancelled() -> bool {
    ACTIVE_CANCEL.with(|cell| {
        cell.borrow()
            .as_ref()
            .is_some_and(CancelToken::is_cancelled)
    })
}

struct ActiveCancelGuard {
    prev: Option<CancelToken>,
}

impl ActiveCancelGuard {
    fn enter(cancel: Option<CancelToken>) -> Self {
        let prev = ACTIVE_CANCEL.with(|cell| cell.replace(cancel));
        Self { prev }
    }
}

impl Drop for ActiveCancelGuard {
    fn drop(&mut self) {
        let prev = self.prev.take();
        ACTIVE_CANCEL.with(|cell| {
            *cell.borrow_mut() = prev;
        });
    }
}

/// Default solver timeout in milliseconds.
pub const DEFAULT_TIMEOUT_MS: u32 = 2000;

#[derive(Default)]
struct CancelState {
    cancelled: bool,
}

/// Thread-safe cooperative & mid-solve cancellation token for [`with_context_cancellable`].
///
/// Calling [`CancelToken::cancel`] wakes any active Z3 watchdog immediately and invokes
/// `Z3_interrupt` on the running solver context without busy-polling or `unsafe` code.
#[derive(Clone, Default)]
pub struct CancelToken {
    cancelled: Arc<AtomicBool>,
    signal: Arc<(Mutex<CancelState>, Condvar)>,
}

impl CancelToken {
    /// Creates a new uncancelled token.
    pub fn new() -> Self {
        Self::default()
    }

    /// Triggers cancellation and wakes any active Z3 interrupt watcher immediately.
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        if let Ok(mut state) = self.signal.0.lock() {
            state.cancelled = true;
            self.signal.1.notify_all();
        }
    }

    /// Returns `true` if [`CancelToken::cancel`] has been called.
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }
}

impl std_fmt::Debug for CancelToken {
    fn fmt(&self, f: &mut std_fmt::Formatter<'_>) -> std_fmt::Result {
        f.debug_struct("CancelToken")
            .field("cancelled", &self.is_cancelled())
            .finish()
    }
}

struct ContextInner {
    clog2_decl: Rc<z3::FuncDecl>,
    timeout_ms: u32,
    rlimit: Option<u32>,
    cancel: Option<CancelToken>,
}

/// Handle to the active scoped Z3 logical context.
///
/// Created via [`with_context`] or [`with_default_context`], which binds a fresh, isolated
/// `Rc`-backed [`z3::Context`] for the duration of the closure.
#[derive(Clone)]
pub struct Z3Context {
    inner: Rc<ContextInner>,
}

impl std_fmt::Debug for Z3Context {
    fn fmt(&self, f: &mut std_fmt::Formatter<'_>) -> std_fmt::Result {
        f.debug_struct("Z3Context")
            .field("timeout_ms", &self.inner.timeout_ms)
            .field("rlimit", &self.inner.rlimit)
            .finish()
    }
}

/// Runs `f` with a fresh, isolated Z3 context configured with `timeout_ms` and optional `rlimit`.
///
/// The underlying `z3::Context` is reference-counted (`Rc`) internally by the `z3` crate and is
/// automatically reclaimed once `f` returns.
pub fn with_context<R, F>(timeout_ms: u32, rlimit: Option<u32>, f: F) -> R
where
    F: FnOnce(Z3Context) -> R + Send + Sync,
    R: Send + Sync,
{
    with_context_inner(timeout_ms, rlimit, None, f)
}

/// Runs `f` with a fresh, isolated Z3 context that can be interrupted mid-solve via `cancel`.
///
/// When [`CancelToken::cancel`] is called from another thread while Z3 is solving, a scoped
/// condvar watcher wakes immediately and calls `z3::ContextHandle::interrupt()` (`Z3_interrupt`).
pub fn with_context_cancellable<R, F>(
    timeout_ms: u32,
    rlimit: Option<u32>,
    cancel: CancelToken,
    f: F,
) -> R
where
    F: FnOnce(Z3Context) -> R + Send + Sync,
    R: Send + Sync,
{
    with_context_inner(timeout_ms, rlimit, Some(cancel), f)
}

fn with_context_inner<R, F>(
    timeout_ms: u32,
    rlimit: Option<u32>,
    cancel: Option<CancelToken>,
    f: F,
) -> R
where
    F: FnOnce(Z3Context) -> R + Send + Sync,
    R: Send + Sync,
{
    let mut cfg = z3::Config::new();
    cfg.set_timeout_msec(u64::from(timeout_ms));
    if let Some(limit) = rlimit {
        cfg.set_param_value("rlimit", &limit.to_string());
    }
    z3::with_z3_config(&cfg, || {
        let _cancel_guard = ActiveCancelGuard::enter(cancel.clone());
        let raw_ctx = z3::Context::thread_local();
        let int_sort = z3::Sort::int();
        let clog2_decl = Rc::new(z3::FuncDecl::new("clog2", &[&int_sort], &int_sort));
        let ctx = Z3Context {
            inner: Rc::new(ContextInner {
                clog2_decl,
                timeout_ms,
                rlimit,
                cancel: cancel.clone(),
            }),
        };

        let Some(token) = cancel else {
            return f(ctx);
        };

        if token.is_cancelled() {
            raw_ctx.interrupt();
            return f(ctx);
        }

        #[cfg(target_arch = "wasm32")]
        {
            f(ctx)
        }

        #[cfg(not(target_arch = "wasm32"))]
        {
            let finished = AtomicBool::new(false);
            struct FinishGuard<'a> {
                signal: &'a (Mutex<CancelState>, Condvar),
                finished: &'a AtomicBool,
            }
            impl Drop for FinishGuard<'_> {
                fn drop(&mut self) {
                    // Hold the mutex while updating `finished` so the watcher cannot
                    // observe `false` and then enter `wait()` after `notify_all()`.
                    if let Ok(_guard) = self.signal.0.lock() {
                        self.finished.store(true, Ordering::Release);
                        self.signal.1.notify_all();
                    } else {
                        self.finished.store(true, Ordering::Release);
                    }
                }
            }

            let handle = raw_ctx.handle();
            let signal = &token.signal;
            let watcher_finished = &finished;
            std::thread::scope(|scope| {
                scope.spawn(move || {
                    let Ok(mut st) = signal.0.lock() else {
                        return;
                    };
                    while !st.cancelled && !watcher_finished.load(Ordering::Acquire) {
                        st = match signal.1.wait(st) {
                            Ok(guard) => guard,
                            Err(_) => return,
                        };
                    }
                    if st.cancelled {
                        handle.interrupt();
                    }
                });

                let _finish_guard = FinishGuard {
                    signal: &token.signal,
                    finished: &finished,
                };
                f(ctx)
            })
        }
    })
}

/// Runs `f` with a fresh, isolated Z3 context using [`DEFAULT_TIMEOUT_MS`] and no `rlimit`.
pub fn with_default_context<R, F>(f: F) -> R
where
    F: FnOnce(Z3Context) -> R + Send + Sync,
    R: Send + Sync,
{
    with_context(DEFAULT_TIMEOUT_MS, None, f)
}

impl Z3Context {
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
        IntExpr(z3::ast::Int::from_i64(v))
    }

    /// Creates an integer literal expression from a `u128`.
    pub fn int_val_u128(&self, v: u128) -> IntExpr {
        IntExpr(z3::ast::Int::from_u128(v))
    }

    /// Declares or retrieves a named symbolic integer constant.
    pub fn int_const(&self, name: &str) -> IntExpr {
        IntExpr(z3::ast::Int::new_const(name))
    }

    /// Creates a fresh symbolic integer constant with the given name prefix.
    pub fn fresh_int(&self, prefix: &str) -> IntExpr {
        IntExpr(z3::ast::Int::fresh_const(prefix))
    }

    /// Creates a Boolean literal expression (`true` or `false`).
    pub fn bool_val(&self, v: bool) -> BoolExpr {
        BoolExpr(z3::ast::Bool::from_bool(v))
    }

    /// Declares or retrieves a named symbolic Boolean constant.
    pub fn bool_const(&self, name: &str) -> BoolExpr {
        BoolExpr(z3::ast::Bool::new_const(name))
    }

    /// Creates a fresh symbolic Boolean constant with the given name prefix.
    pub fn fresh_bool(&self, prefix: &str) -> BoolExpr {
        BoolExpr(z3::ast::Bool::fresh_const(prefix))
    }

    /// Returns the context-scoped uninterpreted `clog2: Int -> Int` function declaration.
    pub fn clog2_func(&self) -> FuncDecl {
        FuncDecl(Rc::clone(&self.inner.clog2_decl))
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

        let mut axioms = vec![
            arg.ge(&one).implies(&zero.le(app).and(&app.lt(arg))),
            arg.eq(&one).implies(&app.eq(&zero)),
            arg.ge(&two).implies(&app.ge(&one)),
        ];

        // Exact linear power-of-two thresholds for common hardware widths (up to 64):
        //   2^(k-1) < arg  ==> clog2(arg) >= k
        //   1 <= arg <= 2^k ==> clog2(arg) <= k
        for (k, lo, hi) in [
            (1i64, 2i64, 2i64),
            (2, 3, 4),
            (3, 5, 8),
            (4, 9, 16),
            (5, 17, 32),
            (6, 33, 64),
        ] {
            let kv = self.int_val(k);
            let lov = self.int_val(lo);
            let hiv = self.int_val(hi);
            if k >= 2 {
                axioms.push(arg.ge(&lov).implies(&app.ge(&kv)));
            }
            axioms.push(arg.ge(&one).and(&arg.le(&hiv)).implies(&app.le(&kv)));
        }

        axioms
    }

    /// Returns pairwise monotonicity and doubling ground axioms relating `clog2(a)` and `clog2(b)`.
    pub fn clog2_pair_axioms(&self, a: &IntExpr, b: &IntExpr) -> Vec<BoolExpr> {
        let one = self.int_val(1);
        let two = self.int_val(2);
        let ca = self.clog2_expr(a);
        let cb = self.clog2_expr(b);

        let two_a = two.mul(a);
        let two_b = two.mul(b);
        let two_a_minus_1 = two_a.sub(&one);
        let two_b_minus_1 = two_b.sub(&one);

        vec![
            // Monotonicity in both directions.
            a.ge(&one).and(&a.le(b)).implies(&ca.le(&cb)),
            b.ge(&one).and(&b.le(a)).implies(&cb.le(&ca)),
            // Doubling upper bounds: 1 <= y <= 2 * x ==> clog2(y) <= clog2(x) + 1 (for x >= 1).
            a.ge(&one)
                .and(&b.ge(&one))
                .and(&b.le(&two_a))
                .implies(&cb.le(&ca.add(&one))),
            b.ge(&one)
                .and(&a.ge(&one))
                .and(&a.le(&two_b))
                .implies(&ca.le(&cb.add(&one))),
            // Doubling lower bounds:
            //   x >= 1 && y >= 2 * x     ==> clog2(y) >= clog2(x) + 1
            //   x >= 2 && y >= 2 * x - 1 ==> clog2(y) >= clog2(x) + 1
            // Together with the upper bound, these yield exact identities for both
            // `clog2(2 * x)` (x >= 1) and `clog2(2 * x - 1)` (x >= 2), i.e.,
            // `clog2((n + 1) / 2) == clog2(n) - 1` for `n >= 3`.
            a.ge(&one).and(&b.ge(&two_a)).implies(&cb.ge(&ca.add(&one))),
            b.ge(&one).and(&a.ge(&two_b)).implies(&ca.ge(&cb.add(&one))),
            a.ge(&two)
                .and(&b.ge(&two_a_minus_1))
                .implies(&cb.ge(&ca.add(&one))),
            b.ge(&two)
                .and(&a.ge(&two_b_minus_1))
                .implies(&ca.ge(&cb.add(&one))),
        ]
    }

    /// Returns `true` if this context has an attached [`CancelToken`] that has been cancelled.
    pub fn is_cancelled(&self) -> bool {
        self.inner
            .cancel
            .as_ref()
            .is_some_and(CancelToken::is_cancelled)
    }

    /// Creates an existentially quantified Boolean formula: `exists vars. body`.
    ///
    /// If `vars` is empty, returns `body.clone()` unchanged.
    pub fn exists_ints(&self, vars: &[&IntExpr], body: &BoolExpr) -> BoolExpr {
        if vars.is_empty() {
            return body.clone();
        }
        let bounds: Vec<&dyn Ast> = vars.iter().map(|v| &v.0 as &dyn Ast).collect();
        BoolExpr(z3::ast::exists_const(&bounds, &[], &body.0))
    }

    /// Creates a new incremental `Z3Solver` associated with this context.
    pub fn solver(&self) -> Z3Solver {
        Z3Solver::new(
            self.inner.timeout_ms,
            self.inner.rlimit,
            self.inner.cancel.clone(),
        )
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

/// Reference-counted Z3 function declaration.
#[derive(Clone)]
pub struct FuncDecl(Rc<z3::FuncDecl>);

impl FuncDecl {
    /// Applies this `Int -> ... -> Int` function declaration to integer arguments.
    pub fn apply_int(&self, args: &[&IntExpr]) -> IntExpr {
        let raw_args: Vec<&dyn Ast> = args.iter().map(|a| &a.0 as &dyn Ast).collect();
        let res = self
            .0
            .apply(&raw_args)
            .as_int()
            .expect("FuncDecl::apply_int expected Int return sort");
        IntExpr(res)
    }
}

impl std_fmt::Display for FuncDecl {
    fn fmt(&self, f: &mut std_fmt::Formatter<'_>) -> std_fmt::Result {
        std_fmt::Display::fmt(&self.0, f)
    }
}

impl std_fmt::Debug for FuncDecl {
    fn fmt(&self, f: &mut std_fmt::Formatter<'_>) -> std_fmt::Result {
        std_fmt::Display::fmt(self, f)
    }
}

/// Reference-counted Z3 integer expression (`Int` sort).
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct IntExpr(z3::ast::Int);

impl IntExpr {
    /// Returns the concrete `i64` value if this AST is already a numeral, without calling `Z3_simplify`.
    pub fn try_i64(&self) -> Option<i64> {
        Self::try_numeral_i64(&self.0)
    }

    /// Integer addition: `self + other`.
    pub fn add(&self, other: &IntExpr) -> IntExpr {
        if let (Some(a), Some(b)) = (Self::try_numeral_i64(&self.0), Self::try_numeral_i64(&other.0))
            && let Some(sum) = a.checked_add(b)
        {
            return IntExpr(z3::ast::Int::from_i64(sum));
        }
        IntExpr(z3::ast::Int::add(&[&self.0, &other.0]))
    }

    /// Integer subtraction: `self - other`.
    pub fn sub(&self, other: &IntExpr) -> IntExpr {
        if let (Some(a), Some(b)) = (Self::try_numeral_i64(&self.0), Self::try_numeral_i64(&other.0))
            && let Some(diff) = a.checked_sub(b)
        {
            return IntExpr(z3::ast::Int::from_i64(diff));
        }
        IntExpr(z3::ast::Int::sub(&[&self.0, &other.0]))
    }

    /// Integer multiplication: `self * other`.
    pub fn mul(&self, other: &IntExpr) -> IntExpr {
        if let (Some(a), Some(b)) = (Self::try_numeral_i64(&self.0), Self::try_numeral_i64(&other.0))
            && let Some(prod) = a.checked_mul(b)
        {
            return IntExpr(z3::ast::Int::from_i64(prod));
        }
        IntExpr(z3::ast::Int::mul(&[&self.0, &other.0]))
    }

    /// Integer division: `self div other`.
    pub fn div(&self, other: &IntExpr) -> IntExpr {
        IntExpr(self.0.div(&other.0))
    }

    /// Integer remainder: `self rem other`.
    pub fn rem(&self, other: &IntExpr) -> IntExpr {
        IntExpr(self.0.rem(&other.0))
    }

    /// Integer Euclidean modulus: `self mod other`.
    pub fn modulo(&self, other: &IntExpr) -> IntExpr {
        IntExpr(self.0.modulo(&other.0))
    }

    /// Unary negation: `-self`.
    pub fn neg(&self) -> IntExpr {
        if let Some(a) = Self::try_numeral_i64(&self.0)
            && let Some(neg) = a.checked_neg()
        {
            return IntExpr(z3::ast::Int::from_i64(neg));
        }
        IntExpr(self.0.unary_minus())
    }

    /// Equality: `self == other`.
    pub fn eq(&self, other: &IntExpr) -> BoolExpr {
        if self.0 == other.0 {
            return BoolExpr(z3::ast::Bool::from_bool(true));
        }
        if let (Some(a), Some(b)) = (Self::try_numeral_i64(&self.0), Self::try_numeral_i64(&other.0)) {
            return BoolExpr(z3::ast::Bool::from_bool(a == b));
        }
        BoolExpr(self.0.eq(&other.0))
    }

    /// Inequality: `self != other`.
    pub fn neq(&self, other: &IntExpr) -> BoolExpr {
        if self.0 == other.0 {
            return BoolExpr(z3::ast::Bool::from_bool(false));
        }
        if let (Some(a), Some(b)) = (Self::try_numeral_i64(&self.0), Self::try_numeral_i64(&other.0)) {
            return BoolExpr(z3::ast::Bool::from_bool(a != b));
        }
        BoolExpr(self.0.ne(&other.0))
    }

    /// Strict less-than: `self < other`.
    pub fn lt(&self, other: &IntExpr) -> BoolExpr {
        if self.0 == other.0 {
            return BoolExpr(z3::ast::Bool::from_bool(false));
        }
        if let (Some(a), Some(b)) = (Self::try_numeral_i64(&self.0), Self::try_numeral_i64(&other.0)) {
            return BoolExpr(z3::ast::Bool::from_bool(a < b));
        }
        BoolExpr(self.0.lt(&other.0))
    }

    /// Less-than-or-equal: `self <= other`.
    pub fn le(&self, other: &IntExpr) -> BoolExpr {
        if self.0 == other.0 {
            return BoolExpr(z3::ast::Bool::from_bool(true));
        }
        if let (Some(a), Some(b)) = (Self::try_numeral_i64(&self.0), Self::try_numeral_i64(&other.0)) {
            return BoolExpr(z3::ast::Bool::from_bool(a <= b));
        }
        BoolExpr(self.0.le(&other.0))
    }

    /// Strict greater-than: `self > other`.
    pub fn gt(&self, other: &IntExpr) -> BoolExpr {
        if self.0 == other.0 {
            return BoolExpr(z3::ast::Bool::from_bool(false));
        }
        if let (Some(a), Some(b)) = (Self::try_numeral_i64(&self.0), Self::try_numeral_i64(&other.0)) {
            return BoolExpr(z3::ast::Bool::from_bool(a > b));
        }
        BoolExpr(self.0.gt(&other.0))
    }

    /// Greater-than-or-equal: `self >= other`.
    pub fn ge(&self, other: &IntExpr) -> BoolExpr {
        if self.0 == other.0 {
            return BoolExpr(z3::ast::Bool::from_bool(true));
        }
        if let (Some(a), Some(b)) = (Self::try_numeral_i64(&self.0), Self::try_numeral_i64(&other.0)) {
            return BoolExpr(z3::ast::Bool::from_bool(a >= b));
        }
        BoolExpr(self.0.ge(&other.0))
    }

    /// Returns a simplified version of this integer expression via `Z3_simplify`.
    ///
    /// Returns `self` unchanged if it is already a numeral or the active Z3 context has been cancelled.
    pub fn simplify(&self) -> IntExpr {
        if self.0.kind() == z3::AstKind::Numeral || current_context_cancelled() {
            return self.clone();
        }
        IntExpr(self.0.simplify())
    }

    /// Substitutes integer subexpressions (`from -> to`) simultaneously in this expression.
    pub fn substitute(&self, subs: &[(&IntExpr, &IntExpr)]) -> IntExpr {
        if subs.is_empty() {
            return self.clone();
        }
        let pairs: Vec<(&z3::ast::Int, &z3::ast::Int)> =
            subs.iter().map(|(a, b)| (&a.0, &b.0)).collect();
        IntExpr(self.0.substitute(&pairs))
    }

    /// Attempts to extract a concrete `i64` value (simplifying first if needed).
    pub fn as_i64(&self) -> Option<i64> {
        Self::try_numeral_i64(&self.0).or_else(|| {
            if current_context_cancelled() {
                return None;
            }
            Self::try_numeral_i64(&self.0.simplify())
        })
    }

    fn try_numeral_i64(ast: &z3::ast::Int) -> Option<i64> {
        if ast.kind() != z3::AstKind::Numeral {
            return None;
        }
        ast.as_i64()
    }
    /// Returns the raw Z3 SMT-LIB2 string representation (useful for solver debugging).
    pub fn to_smtlib(&self) -> String {
        self.0.to_string()
    }
}

impl std_fmt::Display for IntExpr {
    fn fmt(&self, f: &mut std_fmt::Formatter<'_>) -> std_fmt::Result {
        fmt::format_dynamic(&Dynamic::from_ast(&self.0), f)
    }
}

impl std_fmt::Debug for IntExpr {
    fn fmt(&self, f: &mut std_fmt::Formatter<'_>) -> std_fmt::Result {
        std_fmt::Display::fmt(self, f)
    }
}

/// Reference-counted Z3 Boolean expression (`Bool` sort).
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct BoolExpr(z3::ast::Bool);

impl BoolExpr {
    /// Logical negation: `!self`.
    pub fn not(&self) -> BoolExpr {
        if let Some(b) = self.0.as_bool() {
            return BoolExpr(z3::ast::Bool::from_bool(!b));
        }
        BoolExpr(self.0.not())
    }

    /// Logical conjunction: `self && other`.
    pub fn and(&self, other: &BoolExpr) -> BoolExpr {
        match (self.0.as_bool(), other.0.as_bool()) {
            (Some(false), _) | (_, Some(false)) => return BoolExpr(z3::ast::Bool::from_bool(false)),
            (Some(true), _) => return other.clone(),
            (_, Some(true)) => return self.clone(),
            (None, None) => {}
        }
        BoolExpr(z3::ast::Bool::and(&[&self.0, &other.0]))
    }

    /// Logical disjunction: `self || other`.
    pub fn or(&self, other: &BoolExpr) -> BoolExpr {
        match (self.0.as_bool(), other.0.as_bool()) {
            (Some(true), _) | (_, Some(true)) => return BoolExpr(z3::ast::Bool::from_bool(true)),
            (Some(false), _) => return other.clone(),
            (_, Some(false)) => return self.clone(),
            (None, None) => {}
        }
        BoolExpr(z3::ast::Bool::or(&[&self.0, &other.0]))
    }

    /// Logical exclusive-or: `self ^ other`.
    pub fn xor(&self, other: &BoolExpr) -> BoolExpr {
        if self.0 == other.0 {
            return BoolExpr(z3::ast::Bool::from_bool(false));
        }
        if let (Some(a), Some(b)) = (self.0.as_bool(), other.0.as_bool()) {
            return BoolExpr(z3::ast::Bool::from_bool(a ^ b));
        }
        BoolExpr(self.0.xor(&other.0))
    }

    /// Logical implication: `self => other`.
    pub fn implies(&self, other: &BoolExpr) -> BoolExpr {
        if self.0 == other.0 {
            return BoolExpr(z3::ast::Bool::from_bool(true));
        }
        if let (Some(a), Some(b)) = (self.0.as_bool(), other.0.as_bool()) {
            return BoolExpr(z3::ast::Bool::from_bool(!a || b));
        }
        BoolExpr(self.0.implies(&other.0))
    }

    /// Boolean equivalence: `self == other`.
    pub fn eq(&self, other: &BoolExpr) -> BoolExpr {
        if self.0 == other.0 {
            return BoolExpr(z3::ast::Bool::from_bool(true));
        }
        if let (Some(a), Some(b)) = (self.0.as_bool(), other.0.as_bool()) {
            return BoolExpr(z3::ast::Bool::from_bool(a == b));
        }
        BoolExpr(self.0.eq(&other.0))
    }

    /// Boolean inequality: `self != other`.
    pub fn neq(&self, other: &BoolExpr) -> BoolExpr {
        if self.0 == other.0 {
            return BoolExpr(z3::ast::Bool::from_bool(false));
        }
        if let (Some(a), Some(b)) = (self.0.as_bool(), other.0.as_bool()) {
            return BoolExpr(z3::ast::Bool::from_bool(a != b));
        }
        BoolExpr(self.0.ne(&other.0))
    }

    /// If-then-else returning an integer expression: `if self { then_v } else { else_v }`.
    pub fn ite_int(&self, then_v: &IntExpr, else_v: &IntExpr) -> IntExpr {
        IntExpr(self.0.ite(&then_v.0, &else_v.0))
    }

    /// If-then-else returning a Boolean expression: `if self { then_v } else { else_v }`.
    pub fn ite_bool(&self, then_v: &BoolExpr, else_v: &BoolExpr) -> BoolExpr {
        BoolExpr(self.0.ite(&then_v.0, &else_v.0))
    }

    /// Returns a simplified version of this Boolean expression via `Z3_simplify`.
    ///
    /// Returns `self` unchanged if it is already a constant or the active Z3 context has been cancelled.
    pub fn simplify(&self) -> BoolExpr {
        if self.0.as_bool().is_some() || current_context_cancelled() {
            return self.clone();
        }
        BoolExpr(self.0.simplify())
    }

    /// Substitutes integer subexpressions (`from -> to`) simultaneously in this Boolean expression.
    pub fn substitute(&self, subs: &[(&IntExpr, &IntExpr)]) -> BoolExpr {
        if subs.is_empty() {
            return self.clone();
        }
        let pairs: Vec<(&z3::ast::Int, &z3::ast::Int)> =
            subs.iter().map(|(a, b)| (&a.0, &b.0)).collect();
        BoolExpr(self.0.substitute(&pairs))
    }

    /// Attempts to extract a concrete `bool` value (simplifying first if needed).
    pub fn as_bool(&self) -> Option<bool> {
        self.0.as_bool().or_else(|| {
            if current_context_cancelled() {
                return None;
            }
            self.0.simplify().as_bool()
        })
    }
    /// Returns the raw Z3 SMT-LIB2 string representation (useful for solver debugging).
    pub fn to_smtlib(&self) -> String {
        self.0.to_string()
    }
}

impl std_fmt::Display for BoolExpr {
    fn fmt(&self, f: &mut std_fmt::Formatter<'_>) -> std_fmt::Result {
        fmt::format_dynamic(&Dynamic::from_ast(&self.0), f)
    }
}

impl std_fmt::Debug for BoolExpr {
    fn fmt(&self, f: &mut std_fmt::Formatter<'_>) -> std_fmt::Result {
        std_fmt::Display::fmt(self, f)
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

/// Concrete value assigned to a symbolic variable in a Z3 counterexample model.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ModelValue {
    Int(String),
    Bool(bool),
}

impl std_fmt::Display for ModelValue {
    fn fmt(&self, f: &mut std_fmt::Formatter<'_>) -> std_fmt::Result {
        match self {
            Self::Int(s) => f.write_str(s),
            Self::Bool(b) => write!(f, "{b}"),
        }
    }
}

/// A named symbolic constant tracked for counterexample extraction.
#[derive(Debug, Clone)]
pub enum SymbolicVar {
    Int { name: String, expr: IntExpr },
    Bool { name: String, expr: BoolExpr },
}

impl SymbolicVar {
    fn raw_const_name(&self) -> Option<String> {
        let dyn_ast = match self {
            Self::Int { expr, .. } => Dynamic::from_ast(&expr.0),
            Self::Bool { expr, .. } => Dynamic::from_ast(&expr.0),
        };
        if dyn_ast.kind() != z3::AstKind::App || dyn_ast.num_children() != 0 {
            return None;
        }
        Some(dyn_ast.safe_decl().ok()?.name())
    }
}

/// Incremental SMT solver bound to a [`Z3Context`].
pub struct Z3Solver {
    solver: z3::Solver,
    timeout_ms: u32,
    rlimit: Option<u32>,
    cancel: Option<CancelToken>,
    /// Per-scope validity memoization stack.
    ///
    /// Invariants:
    /// - Frame `i` caches validity results observed while scope depth `i` was active.
    /// - Adding assertions (`assert`) is monotonic: `Validity::Valid` remains valid under
    ///   stronger assumptions, whereas `Invalid`/`Unknown` entries in the current top frame
    ///   are invalidated on `assert`.
    /// - Ancestor frames are consulted only for `Validity::Valid`.
    validity_cache: std::cell::RefCell<Vec<std::collections::HashMap<BoolExpr, Validity>>>,
}

impl Z3Solver {
    fn new(timeout_ms: u32, rlimit: Option<u32>, cancel: Option<CancelToken>) -> Self {
        let s = Self {
            solver: z3::Solver::new(),
            timeout_ms,
            rlimit,
            cancel,
            validity_cache: std::cell::RefCell::new(vec![std::collections::HashMap::new()]),
        };
        s.apply_params();
        s
    }

    /// Returns `true` if the solver's attached [`CancelToken`] has been cancelled.
    pub fn is_cancelled(&self) -> bool {
        self.cancel
            .as_ref()
            .is_some_and(CancelToken::is_cancelled)
    }

    fn apply_params(&self) {
        let mut params = z3::Params::new();
        params.set_u32("timeout", self.timeout_ms);
        if let Some(limit) = self.rlimit {
            params.set_u32("rlimit", limit);
        }
        self.solver
            .set_params(&params)
            .expect("valid Z3 solver parameters");
    }

    /// Creates a new backtracking scope on the solver stack.
    pub fn push(&self) {
        self.solver.push();
        self.validity_cache
            .borrow_mut()
            .push(std::collections::HashMap::new());
    }

    /// Pops one backtracking scope from the solver stack.
    pub fn pop(&self) {
        self.solver
            .pop(1)
            .expect("Z3Solver::pop called with empty scope stack");
        let mut cache = self.validity_cache.borrow_mut();
        if cache.len() > 1 {
            cache.pop();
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
        self.solver.reset();
        self.apply_params();
        let mut cache = self.validity_cache.borrow_mut();
        cache.clear();
        cache.push(std::collections::HashMap::new());
    }

    /// Asserts a Boolean constraint into the current solver scope.
    pub fn assert(&self, expr: &BoolExpr) {
        self.solver.assert(&expr.0);
        if let Some(top) = self.validity_cache.borrow_mut().last_mut() {
            top.retain(|_, v| *v == Validity::Valid);
        }
    }

    /// Checks satisfiability of all currently asserted constraints.
    pub fn check(&self) -> CheckResult {
        if self.is_cancelled() {
            return CheckResult::Unknown;
        }
        match self.solver.check() {
            z3::SatResult::Sat => CheckResult::Sat,
            z3::SatResult::Unsat => CheckResult::Unsat,
            z3::SatResult::Unknown => CheckResult::Unknown,
        }
    }

    /// Checks whether `expr` is valid under the current solver assertions.
    ///
    /// Fast-paths constant Boolean expressions (`Some(true) => Valid`, `Some(false) => Invalid`)
    /// and consults the per-scope memoization cache before invoking Z3.
    /// Otherwise asserts `!expr` inside a temporary [`Self::with_scope`]:
    /// `Unsat => Valid`, `Sat => Invalid`, `Unknown => Unknown`.
    pub fn check_validity(&self, expr: &BoolExpr) -> Validity {
        if self.is_cancelled() {
            return Validity::Unknown;
        }
        match expr.as_bool() {
            Some(true) => return Validity::Valid,
            Some(false) => return Validity::Invalid,
            None => {}
        }
        {
            let cache = self.validity_cache.borrow();
            if let Some(top) = cache.last()
                && let Some(&cached) = top.get(expr)
            {
                return cached;
            }
            for frame in cache.iter().rev().skip(1) {
                if matches!(frame.get(expr), Some(Validity::Valid)) {
                    return Validity::Valid;
                }
            }
        }
        let negated = expr.not();
        let res = self.with_scope(|s| {
            s.assert(&negated);
            match s.check() {
                CheckResult::Unsat => Validity::Valid,
                CheckResult::Sat => Validity::Invalid,
                CheckResult::Unknown => Validity::Unknown,
            }
        });
        if !self.is_cancelled()
            && let Some(top) = self.validity_cache.borrow_mut().last_mut()
        {
            top.insert(expr.clone(), res);
        }
        res
    }

    /// Checks whether `premise => conclusion` is valid under the current solver assertions.
    pub fn check_implies(&self, premise: &BoolExpr, conclusion: &BoolExpr) -> Validity {
        self.check_validity(&premise.implies(conclusion))
    }

    /// Checks whether `a == b` is valid, fast-pathing identical ASTs and concrete numerals.
    pub fn check_int_eq(&self, a: &IntExpr, b: &IntExpr) -> Validity {
        if self.is_cancelled() {
            return Validity::Unknown;
        }
        if a == b {
            return Validity::Valid;
        }
        if let (Some(x), Some(y)) = (a.try_i64(), b.try_i64()) {
            return if x == y {
                Validity::Valid
            } else {
                Validity::Invalid
            };
        }
        self.check_validity(&a.eq(b))
    }

    /// Checks whether `a == b` is valid, fast-pathing identical ASTs and concrete Booleans.
    pub fn check_bool_eq(&self, a: &BoolExpr, b: &BoolExpr) -> Validity {
        if self.is_cancelled() {
            return Validity::Unknown;
        }
        if a == b {
            return Validity::Valid;
        }
        if let (Some(x), Some(y)) = (a.0.as_bool(), b.0.as_bool()) {
            return if x == y {
                Validity::Valid
            } else {
                Validity::Invalid
            };
        }
        self.check_validity(&a.eq(b))
    }

    /// Checks whether `a >= b` is valid, fast-pathing identical ASTs and concrete numerals.
    pub fn check_int_ge(&self, a: &IntExpr, b: &IntExpr) -> Validity {
        if self.is_cancelled() {
            return Validity::Unknown;
        }
        if a == b {
            return Validity::Valid;
        }
        if let (Some(x), Some(y)) = (a.try_i64(), b.try_i64()) {
            return if x >= y {
                Validity::Valid
            } else {
                Validity::Invalid
            };
        }
        self.check_validity(&a.ge(b))
    }

    /// Attempts to extract concrete counterexample values for the tracked `vars` that appear in
    /// `expr` and violate `expr` under the current solver assertions.
    ///
    /// - Returns `None` if no tracked variable appears in `expr` (e.g. a purely concrete failure),
    ///   if `expr` is actually valid, if the solver is cancelled/returns `Unknown`, or if a
    ///   symbolic `clog2` application in `expr` cannot be validated against exact `ceil(log2)`.
    /// - Returned `(name, value)` pairs preserve the order of `vars`.
    pub fn counterexample(
        &self,
        expr: &BoolExpr,
        vars: &[SymbolicVar],
    ) -> Option<Vec<(String, ModelValue)>> {
        if vars.is_empty() || self.is_cancelled() {
            return None;
        }
        let (free_consts, clog2_apps) =
            fmt::collect_free_consts_and_clog2(&Dynamic::from_ast(&expr.0));
        let relevant: Vec<&SymbolicVar> = vars
            .iter()
            .filter(|v| {
                v.raw_const_name()
                    .is_some_and(|raw| free_consts.contains(&raw))
            })
            .collect();
        if relevant.is_empty() {
            return None;
        }

        let negated = expr.not();
        self.with_scope(|s| {
            s.assert(&negated);
            if s.check() != CheckResult::Sat {
                return None;
            }
            let mut model = s.solver.get_model()?;
            if !clog2_apps.is_empty() && !model_is_clog2_sound(&model, &clog2_apps) {
                // Retry within the exact axiomatized `clog2` range `[1, 64]` so a spurious
                // uninterpreted-function model above 64 never masks a genuine small counterexample.
                let one = z3::ast::Int::from_i64(1);
                let max_exact = z3::ast::Int::from_i64(64);
                for (_, arg_int) in &clog2_apps {
                    s.solver.assert(arg_int.ge(&one));
                    s.solver.assert(arg_int.le(&max_exact));
                }
                if s.check() != CheckResult::Sat {
                    return None;
                }
                model = s.solver.get_model()?;
                if !model_is_clog2_sound(&model, &clog2_apps) {
                    return None;
                }
            }

            let mut out = Vec::with_capacity(relevant.len());
            for var in relevant {
                match var {
                    SymbolicVar::Int { name, expr } => {
                        let val = model.eval(&expr.0, true)?;
                        let (is_neg, mag) = fmt::numeral_parts(&Dynamic::from_ast(&val))?;
                        let formatted = if is_neg { format!("-{mag}") } else { mag };
                        out.push((name.clone(), ModelValue::Int(formatted)));
                    }
                    SymbolicVar::Bool { name, expr } => {
                        let val = model.eval(&expr.0, true)?;
                        let b = val.as_bool()?;
                        out.push((name.clone(), ModelValue::Bool(b)));
                    }
                }
            }
            (!out.is_empty()).then_some(out)
        })
    }
}

fn model_is_clog2_sound(
    model: &z3::Model,
    clog2_apps: &[(z3::ast::Int, z3::ast::Int)],
) -> bool {
    for (app_int, arg_int) in clog2_apps {
        let Some(eval_arg) = model.eval(arg_int, true) else {
            return false;
        };
        let Some(eval_app) = model.eval(app_int, true) else {
            return false;
        };
        let Some(v) = eval_arg.as_i64() else {
            return false;
        };
        if v < 1 || eval_app.as_i64() != Some(concrete_clog2(v)) {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn basic_arithmetic_and_simplification() {
        with_default_context(|ctx| {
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
            assert_eq!(
                ctx.bool_val(true).xor(&ctx.bool_val(true)).as_bool(),
                Some(false)
            );
            assert_eq!(
                ctx.bool_val(false).or(&ctx.bool_val(true)).as_bool(),
                Some(true)
            );
            assert_eq!(
                ctx.bool_val(true).eq(&ctx.bool_val(false)).as_bool(),
                Some(false)
            );
            assert_eq!(
                ctx.bool_val(true).neq(&ctx.bool_val(false)).as_bool(),
                Some(true)
            );

            // Display / Debug formatting
            assert_eq!(format!("{x}"), "x");
            assert_eq!(format!("{x:?}"), "x");
        });
    }

    #[test]
    fn validity_and_implies() {
        with_default_context(|ctx| {
            let solver = ctx.solver();
            let x = ctx.int_const("x");
            let y = ctx.int_const("y");

            // Fast-path constants
            assert_eq!(solver.check_validity(&ctx.bool_val(true)), Validity::Valid);
            assert_eq!(
                solver.check_validity(&ctx.bool_val(false)),
                Validity::Invalid
            );

            // Valid arithmetic identity: (x + 1) > x
            let one = ctx.int_val(1);
            assert_eq!(solver.check_validity(&x.add(&one).gt(&x)), Validity::Valid);

            // Invalid: x > 0 is not universally valid
            assert_eq!(
                solver.check_validity(&x.gt(&ctx.int_val(0))),
                Validity::Invalid
            );

            // Implication: (x > 5 && y > x) => (y >= 7)
            let premise = x.gt(&ctx.int_val(5)).and(&y.gt(&x));
            let conclusion = y.ge(&ctx.int_val(7));
            assert_eq!(solver.check_implies(&premise, &conclusion), Validity::Valid);

            // Invalid implication: (x > 5) => (x > 10)
            assert_eq!(
                solver.check_implies(&x.gt(&ctx.int_val(5)), &x.gt(&ctx.int_val(10))),
                Validity::Invalid
            );
        });
    }

    #[test]
    fn with_scope_rollback_and_reset() {
        with_default_context(|ctx| {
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
        });
    }

    #[test]
    fn eq_and_hash_in_hashmap() {
        with_default_context(|ctx| {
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
        });
    }

    #[test]
    fn clog2_concrete_and_symbolic() {
        with_default_context(|ctx| {
            let solver = ctx.solver();

            // Concrete folding produces empty axioms
            for (input, expected) in [(1, 0), (2, 1), (3, 2), (4, 2), (5, 3), (32, 5), (33, 6)] {
                let (expr, axioms) = ctx.clog2(&ctx.int_val(input));
                assert_eq!(expr.as_i64(), Some(expected), "clog2({input})");
                assert!(
                    axioms.is_empty(),
                    "concrete clog2({input}) must have no axioms"
                );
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
            assert!(axioms.len() >= 3);

            for ax in &axioms {
                solver.assert(ax);
            }

            let zero = ctx.int_val(0);
            let one = ctx.int_val(1);
            let two = ctx.int_val(2);

            // n >= 2 => clog2(n) >= 1
            assert_eq!(
                solver.check_implies(&n.ge(&two), &cn.ge(&one)),
                Validity::Valid
            );
            // n == 1 => clog2(n) == 0
            assert_eq!(
                solver.check_implies(&n.eq(&one), &cn.eq(&zero)),
                Validity::Valid
            );
            // n >= 1 => 0 <= clog2(n) && clog2(n) < n
            assert_eq!(
                solver.check_implies(&n.ge(&one), &zero.le(&cn).and(&cn.lt(&n))),
                Validity::Valid
            );
            // Unconstrained n >= 2 does NOT imply clog2(n) >= 2 (counterexample: n = 2)
            assert_eq!(
                solver.check_implies(&n.ge(&two), &cn.ge(&two)),
                Validity::Invalid
            );
        });
    }

    #[test]
    fn unknown_handling_with_tiny_rlimit() {
        // Non-linear integer arithmetic with rlimit=1 reliably triggers Unknown.
        with_context(2000, Some(1), |ctx| {
            let solver = ctx.solver();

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
        });
    }

    #[test]
    fn drop_stress_2000_asts_and_lifetime_safety() {
        with_default_context(|ctx| {
            // Create 2,000 ASTs, drop the Z3Context handle early, and ensure ASTs and solver
            // keep the underlying Rc<ContextInternal> alive until they are all dropped.
            let kept_expr: IntExpr;
            let kept_bool: BoolExpr;
            let kept_solver: Z3Solver;
            {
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
                drop(ctx);
            }
            assert_eq!(kept_solver.check_validity(&kept_bool), Validity::Valid);
            drop(kept_bool);
            drop(kept_expr);
            drop(kept_solver);
        });
    }

    #[test]
    fn pretty_display_strips_fresh_suffixes_and_formats_neo_syntax() {
        with_default_context(|ctx| {
            let len = ctx.fresh_int("len");
            let w = ctx.fresh_int("w");
            let a = ctx.fresh_int("a");
            let b = ctx.fresh_int("b");
            let en = ctx.fresh_bool("en");
            let flag = ctx.fresh_bool("flag");
            let zero = ctx.int_val(0);
            let one = ctx.int_val(1);
            let two = ctx.int_val(2);
            let eight = ctx.int_val(8);

            // Fresh symbolic constants strip Z3's `!<id>` suffix in Display while preserving raw SMT-LIB2.
            assert_eq!(format!("{len}"), "len");
            assert_eq!(format!("{len:?}"), "len");
            assert!(len.to_smtlib().starts_with("len!"));
            assert_eq!(format!("{en}"), "en");
            assert!(en.to_smtlib().starts_with("en!"));

            // Uninterpreted function calls (`clog2`).
            let clog = ctx.clog2_expr(&len);
            assert_eq!(format!("{clog}"), "clog2(len)");
            let clog_plus_one = ctx.clog2_expr(&len.add(&one).simplify());
            assert_eq!(format!("{clog_plus_one}"), "clog2(len + 1)");

            // Arithmetic & Z3-simplified subtraction/negation ordering.
            assert_eq!(format!("{}", w.add(&one).simplify()), "w + 1");
            assert_eq!(format!("{}", w.sub(&one).simplify()), "w - 1");
            assert_eq!(format!("{}", a.sub(&b).simplify()), "a - b");
            assert_eq!(format!("{}", one.sub(&a).simplify()), "1 - a");
            assert_eq!(format!("{}", a.sub(&b).add(&one).simplify()), "a - b + 1");
            assert_eq!(format!("{}", two.mul(&a.add(&b))), "2 * (a + b)");
            assert_eq!(format!("{}", a.div(&b.add(&one))), "a / (b + 1)");
            assert_eq!(format!("{}", a.modulo(&b)), "a % b");
            assert_eq!(format!("{}", a.rem(&b)), "rem(a, b)");
            assert_eq!(format!("{}", a.neg().simplify()), "-a");
            assert_eq!(format!("{}", ctx.int_val(-42)), "-42");

            // Boolean operators, negated comparisons, precedence, and ternary ITE.
            assert_eq!(format!("{}", w.ge(&eight)), "w >= 8");
            assert_eq!(format!("{}", w.neq(&zero)), "w != 0");
            assert_eq!(format!("{}", a.le(&b).not()), "a > b");
            assert_eq!(format!("{}", a.ge(&b).not()), "a < b");
            assert_eq!(format!("{}", a.lt(&b).not()), "a >= b");
            assert_eq!(format!("{}", a.gt(&b).not()), "a <= b");
            assert_eq!(format!("{}", en.and(&flag).not()), "!(en && flag)");
            assert_eq!(format!("{}", en.and(&flag).or(&w.eq(&eight))), "(en && flag) || w == 8");
            assert_eq!(format!("{}", en.implies(&flag)), "en => flag");
            assert_eq!(format!("{}", a.ge(&b).ite_int(&a, &b)), "a >= b ? a : b");

            // Generic width convention `<name>.width!<gid>` formats cleanly as `<name>.width`.
            let tw = ctx.int_const("T.width!0");
            assert_eq!(format!("{tw}"), "T.width");
            assert_eq!(format!("{}", one.add(&tw).simplify()), "T.width + 1");

            // Distinct fresh constants sharing the same prefix in a single expression are disambiguated
            // cleanly using `#` instead of leaking Z3's `!`.
            let dup1 = ctx.fresh_int("dup");
            let dup2 = ctx.fresh_int("dup");
            let dup_sum = format!("{}", dup1.add(&dup2));
            assert!(!dup_sum.contains('!'), "unexpected `!` in {dup_sum}");
            assert!(
                dup_sum.contains("dup#"),
                "expected disambiguated `#` suffixes in {dup_sum}"
            );
        });
    }

    #[test]
    fn clog2_stronger_axioms_and_pair_axioms() {
        with_default_context(|ctx| {
            let solver = ctx.solver();
            let n = ctx.fresh_int("n");
            let m = ctx.fresh_int("m");
            let two_n = ctx.int_val(2).mul(&n).simplify();

            for ax in ctx.clog2_axioms(&n) {
                solver.assert(&ax);
            }
            for ax in ctx.clog2_axioms(&m) {
                solver.assert(&ax);
            }
            for ax in ctx.clog2_axioms(&two_n) {
                solver.assert(&ax);
            }
            for ax in ctx.clog2_pair_axioms(&n, &two_n) {
                solver.assert(&ax);
            }
            for ax in ctx.clog2_pair_axioms(&n, &m) {
                solver.assert(&ax);
            }

            let cn = ctx.clog2_expr(&n);
            let cm = ctx.clog2_expr(&m);
            let c2n = ctx.clog2_expr(&two_n);

            // Power-of-two thresholds
            assert_eq!(
                solver.check_implies(&n.ge(&ctx.int_val(4)), &cn.ge(&ctx.int_val(2))),
                Validity::Valid
            );
            assert_eq!(
                solver.check_implies(
                    &n.ge(&ctx.int_val(1)).and(&n.le(&ctx.int_val(8))),
                    &cn.le(&ctx.int_val(3)),
                ),
                Validity::Valid
            );
            assert_eq!(
                solver.check_implies(
                    &n.ge(&ctx.int_val(17)).and(&n.le(&ctx.int_val(32))),
                    &cn.eq(&ctx.int_val(5)),
                ),
                Validity::Valid
            );
            assert_eq!(
                solver.check_implies(
                    &n.ge(&ctx.int_val(33)).and(&n.le(&ctx.int_val(64))),
                    &cn.eq(&ctx.int_val(6)),
                ),
                Validity::Valid
            );

            // Doubling axiom: n >= 1 => clog2(2 * n) == clog2(n) + 1
            assert_eq!(
                solver.check_implies(
                    &n.ge(&ctx.int_val(1)),
                    &c2n.eq(&cn.add(&ctx.int_val(1))),
                ),
                Validity::Valid
            );

            // Monotonicity axiom: 1 <= n <= m => clog2(n) <= clog2(m)
            assert_eq!(
                solver.check_implies(
                    &n.ge(&ctx.int_val(1)).and(&n.le(&m)),
                    &cn.le(&cm),
                ),
                Validity::Valid
            );

            // Ceiling-half and floor-half identities:
            //   n >= 3 => clog2((n + 1) / 2) == clog2(n) - 1
            //   n >= 2 => clog2(n / 2) <= clog2(n) - 1
            let ceil_half = n.add(&ctx.int_val(1)).div(&ctx.int_val(2));
            let floor_half = n.div(&ctx.int_val(2));
            for ax in ctx.clog2_axioms(&ceil_half) {
                solver.assert(&ax);
            }
            for ax in ctx.clog2_axioms(&floor_half) {
                solver.assert(&ax);
            }
            for ax in ctx.clog2_pair_axioms(&n, &ceil_half) {
                solver.assert(&ax);
            }
            for ax in ctx.clog2_pair_axioms(&n, &floor_half) {
                solver.assert(&ax);
            }
            let c_ceil_half = ctx.clog2_expr(&ceil_half);
            let c_floor_half = ctx.clog2_expr(&floor_half);

            assert_eq!(
                solver.check_implies(
                    &n.ge(&ctx.int_val(3)),
                    &c_ceil_half.eq(&cn.sub(&ctx.int_val(1))),
                ),
                Validity::Valid
            );
            assert_eq!(
                solver.check_implies(
                    &n.ge(&ctx.int_val(2)),
                    &c_floor_half.le(&cn.sub(&ctx.int_val(1))),
                ),
                Validity::Valid
            );
            assert_eq!(
                solver.check_implies(
                    &n.ge(&ctx.int_val(4)),
                    &c_floor_half.eq(&cn.sub(&ctx.int_val(1))),
                ),
                Validity::Invalid
            );
        });
    }

    #[test]
    fn solver_validity_memoization_respects_scopes_and_assert_invalidation() {
        with_default_context(|ctx| {
            let solver = ctx.solver();
            let x = ctx.fresh_int("x");
            let five = ctx.int_val(5);
            let ten = ctx.int_val(10);
            let ge5 = x.ge(&five);
            let ge10 = x.ge(&ten);

            // Initially invalid (cached as Invalid in root frame).
            assert_eq!(solver.check_validity(&ge5), Validity::Invalid);
            assert_eq!(solver.check_validity(&ge5), Validity::Invalid);

            // Pushing a scope and asserting `x >= 10` invalidates cached `Invalid` and makes both Valid.
            solver.with_scope(|s| {
                assert_eq!(s.check_validity(&ge5), Validity::Invalid);
                s.assert(&ge10);
                assert_eq!(s.check_validity(&ge5), Validity::Valid);
                assert_eq!(s.check_validity(&ge10), Validity::Valid);
                // Nested child scope inherits `Valid` from parent frame.
                s.with_scope(|inner| {
                    assert_eq!(inner.check_validity(&ge5), Validity::Valid);
                });
            });

            // After popping the scope, `ge5` must be Invalid again (no cache leak).
            assert_eq!(solver.check_validity(&ge5), Validity::Invalid);

            // Asserting in root frame invalidates cached Invalid, and `reset` clears cached Valid.
            solver.assert(&ge10);
            assert_eq!(solver.check_validity(&ge5), Validity::Valid);
            solver.reset();
            assert_eq!(solver.check_validity(&ge5), Validity::Invalid);
        });
    }

    #[test]
    fn dag_memoized_formatting_handles_shared_symbolic_union_widths() {
        with_default_context(|ctx| {
            // Build a 16-level shared max-chain DAG: e_k = ite(e_{k-1} >= w_k, e_{k-1}, w_k)
            let mut acc = ctx.fresh_int("w0");
            for i in 1..=16 {
                let wi = ctx.fresh_int(&format!("w{i}"));
                acc = acc.ge(&wi).ite_int(&acc, &wi);
            }
            let formatted = format!("{acc}");
            assert!(!formatted.is_empty());
            assert!(!formatted.contains('!'));
        });
    }

    #[test]
    fn cancel_token_interrupts_slow_z3_solve_mid_flight() {
        let token = CancelToken::new();
        let trigger = token.clone();
        let start = std::time::Instant::now();

        let (check_res, validity_res) = std::thread::scope(|scope| {
            scope.spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(25));
                trigger.cancel();
            });

            // 10s timeout, but cancellation should interrupt it in well under 1s.
            with_context_cancellable(10_000, None, token.clone(), |ctx| {
                let solver = ctx.solver();
                // Nonlinear integer factoring problem (hard for Z3 NIA solver -> takes >10s).
                let x = ctx.fresh_int("x");
                let y = ctx.fresh_int("y");
                let two = ctx.int_val(2);
                let prod = x.mul(&y);
                let target = ctx.int_val(999_999_937_i64).mul(&ctx.int_val(999_999_929_i64));
                solver.assert(&x.ge(&two));
                solver.assert(&y.ge(&two));
                solver.assert(&prod.eq(&target));
                let r1 = solver.check();
                // Subsequent query after cancellation must short-circuit immediately.
                let r2 = solver.check_validity(&x.ge(&ctx.int_val(10)));
                (r1, r2)
            })
        });

        let elapsed = start.elapsed();
        assert!(token.is_cancelled());
        assert_eq!(check_res, CheckResult::Unknown);
        assert_eq!(validity_res, Validity::Unknown);
        assert!(
            elapsed < std::time::Duration::from_secs(3),
            "expected mid-solve Z3 interrupt well before 10s timeout, took {elapsed:?}"
        );
    }

    #[test]
    fn pre_cancelled_token_short_circuits_without_solving() {
        let token = CancelToken::new();
        token.cancel();
        let res = with_context_cancellable(5_000, None, token, |ctx| {
            assert!(ctx.is_cancelled());
            let solver = ctx.solver();
            let x = ctx.fresh_int("x");
            let sum = x.add(&ctx.int_val(1));
            assert_eq!(sum.simplify(), sum);
            assert_eq!(sum.as_i64(), None);
            let eq = x.eq(&ctx.int_val(0));
            assert_eq!(eq.simplify(), eq);
            assert_eq!(eq.as_bool(), None);
            solver.check_validity(&eq)
        });
        assert_eq!(res, Validity::Unknown);
    }

    #[test]
    fn counterexample_extracts_only_relevant_params_in_order() {
        with_default_context(|ctx| {
            let solver = ctx.solver();
            let t_w = ctx.int_const("T.width!0");
            let len = ctx.fresh_int("len");
            let flag = ctx.fresh_bool("flag");
            let zero = ctx.int_val(0);
            let one = ctx.int_val(1);
            solver.assert(&t_w.ge(&zero));
            solver.assert(&len.ge(&zero));

            let vars = vec![
                SymbolicVar::Int {
                    name: "T.width".to_string(),
                    expr: t_w.clone(),
                },
                SymbolicVar::Int {
                    name: "len".to_string(),
                    expr: len.clone(),
                },
                SymbolicVar::Bool {
                    name: "flag".to_string(),
                    expr: flag.clone(),
                },
            ];

            // `len >= 1` fails ONLY for `len = 0`; unrelated `T.width` and `flag` must be omitted.
            let ce = solver.counterexample(&len.ge(&one), &vars);
            assert_eq!(
                ce,
                Some(vec![("len".to_string(), ModelValue::Int("0".to_string()))])
            );

            // Concrete failing condition `0 >= 1` mentions no tracked params -> None.
            assert_eq!(solver.counterexample(&zero.ge(&one), &vars), None);

            // Valid condition `len >= 0` -> None.
            assert_eq!(solver.counterexample(&len.ge(&zero), &vars), None);

            // Bool condition `ite(flag, 0, 8) >= 1` fails when `flag = true`.
            let ite_cond = flag.ite_int(&zero, &ctx.int_val(8)).ge(&one);
            assert_eq!(
                solver.counterexample(&ite_cond, &vars),
                Some(vec![("flag".to_string(), ModelValue::Bool(true))])
            );

            // Multiple relevant params preserve declaration order (`T.width`, then `len`).
            let both_cond = t_w.gt(&zero).and(&len.gt(&zero));
            let ce_both = solver
                .counterexample(&both_cond, &vars)
                .expect("expected counterexample");
            assert_eq!(ce_both.len(), 2);
            assert_eq!(ce_both[0].0, "T.width");
            assert_eq!(ce_both[1].0, "len");
        });
    }

    #[test]
    fn counterexample_validates_clog2_soundness() {
        with_default_context(|ctx| {
            let solver = ctx.solver();
            let w = ctx.fresh_int("w");
            let one = ctx.int_val(1);
            solver.assert(&w.ge(&one));
            let (cw, axioms) = ctx.clog2(&w);
            for ax in &axioms {
                solver.assert(ax);
            }
            let vars = vec![SymbolicVar::Int {
                name: "w".to_string(),
                expr: w.clone(),
            }];

            // `clog2(w) >= 1` fails uniquely for `w = 1` (since clog2(1) = 0).
            let ce = solver.counterexample(&cw.ge(&one), &vars);
            assert_eq!(
                ce,
                Some(vec![("w".to_string(), ModelValue::Int("1".to_string()))])
            );

            // With `w >= 65`, `clog2(w) >= 7` is mathematically true, so Z3's incomplete UF axioms
            // only have spurious counterexamples; `counterexample` must suppress them.
            solver.with_scope(|s| {
                s.assert(&w.ge(&ctx.int_val(65)));
                assert_eq!(s.counterexample(&cw.ge(&ctx.int_val(7)), &vars), None);
            });
        });
    }

    #[test]
    fn substitute_and_exists_ints_work_for_loop_reasoning() {
        with_default_context(|ctx| {
            let solver = ctx.solver();
            let n = ctx.fresh_int("N");
            let i1 = ctx.fresh_int("i1");
            let i2 = ctx.fresh_int("i2");
            let zero = ctx.int_val(0);
            let one = ctx.int_val(1);
            let two = ctx.int_val(2);

            let expr1 = two.mul(&i1).add(&one);
            let expr2 = expr1.substitute(&[(&i1, &i2)]);
            let g1 = i1.ge(&zero).and(&i1.lt(&n));
            let g2 = g1.substitute(&[(&i1, &i2)]);

            // Distinct iterations writing `2*i + 1` are provably disjoint.
            let disj = g1.and(&g2).and(&i1.lt(&i2)).implies(&expr1.neq(&expr2));
            assert_eq!(solver.check_validity(&disj), Validity::Valid);

            // Split range `(0..N-1) U {N-1}` covers `0..N` via `exists_ints`.
            solver.assert(&n.ge(&one));
            let n_minus_1 = n.sub(&one);
            let in_first = i1.ge(&zero).and(&i1.lt(&n_minus_1)).and(&i1.eq(&i2));
            let covered = ctx.exists_ints(&[&i1], &in_first).or(&i2.eq(&n_minus_1));
            assert_eq!(
                solver.check_validity(&g2.implies(&covered)),
                Validity::Valid
            );

            // Missing the last element is rejected.
            let missing_last = ctx.exists_ints(&[&i1], &in_first);
            assert_eq!(
                solver.check_validity(&g2.implies(&missing_last)),
                Validity::Invalid
            );
        });
    }

    #[test]
    fn shared_cancel_token_concurrent_and_nested_scopes_stay_interruptible() {
        fn solve_hard_nia(ctx: &Z3Context) -> CheckResult {
            let solver = ctx.solver();
            let x = ctx.fresh_int("x");
            let y = ctx.fresh_int("y");
            let two = ctx.int_val(2);
            let prod = x.mul(&y);
            let target = ctx.int_val(999_999_937_i64).mul(&ctx.int_val(999_999_929_i64));
            solver.assert(&x.ge(&two));
            solver.assert(&y.ge(&two));
            solver.assert(&prod.eq(&target));
            solver.check()
        }

        // 1. Concurrent case: thread A exits fast; thread B's watcher must stay active until cancel().
        let token = CancelToken::new();
        let (done_a_tx, done_a_rx) = std::sync::mpsc::channel();
        let (entered_b_tx, entered_b_rx) = std::sync::mpsc::channel();
        let (res_b, elapsed_b) = std::thread::scope(|scope| {
            let token_a = token.clone();
            let handle_a = scope.spawn(move || {
                let res = with_context_cancellable(10_000, None, token_a, |ctx| {
                    ctx.int_val(1).as_i64()
                });
                let _ = done_a_tx.send(());
                res
            });
            let token_b = token.clone();
            let handle_b = scope.spawn(move || {
                with_context_cancellable(10_000, None, token_b, |ctx| {
                    let _ = entered_b_tx.send(());
                    solve_hard_nia(&ctx)
                })
            });

            assert_eq!(handle_a.join().unwrap(), Some(1));
            done_a_rx.recv().unwrap();
            entered_b_rx.recv().unwrap();
            std::thread::sleep(std::time::Duration::from_millis(30));
            let cancel_start = std::time::Instant::now();
            token.cancel();
            let res_b = handle_b.join().unwrap();
            (res_b, cancel_start.elapsed())
        });
        assert_eq!(res_b, CheckResult::Unknown);
        assert!(
            elapsed_b < std::time::Duration::from_secs(3),
            "concurrent shared token took {elapsed_b:?} after cancel"
        );

        // 2. Nested case: inner scope exits before outer scope solves; outer watcher must stay active.
        let nested_token = CancelToken::new();
        let trigger = nested_token.clone();
        let (inner_done_tx, inner_done_rx) = std::sync::mpsc::channel();
        let nested_start = std::time::Instant::now();
        let outer_res = std::thread::scope(|scope| {
            scope.spawn(move || {
                inner_done_rx.recv().unwrap();
                std::thread::sleep(std::time::Duration::from_millis(30));
                trigger.cancel();
            });
            with_context_cancellable(10_000, None, nested_token.clone(), |ctx| {
                let inner_res =
                    with_context_cancellable(10_000, None, nested_token.clone(), |inner_ctx| {
                        inner_ctx.int_val(42).as_i64()
                    });
                assert_eq!(inner_res, Some(42));
                let _ = inner_done_tx.send(());
                solve_hard_nia(&ctx)
            })
        });
        let nested_elapsed = nested_start.elapsed();
        assert_eq!(outer_res, CheckResult::Unknown);
        assert!(
            nested_elapsed < std::time::Duration::from_secs(3),
            "nested shared token took {nested_elapsed:?}"
        );
    }

    #[test]
    fn negative_first_factor_in_negated_product_is_parenthesized() {
        with_default_context(|ctx| {
            let a = ctx.fresh_int("a");
            let x = ctx.fresh_int("x");
            let y = ctx.fresh_int("y");
            let z = ctx.fresh_int("z");
            let neg1 = ctx.int_val(-1);

            // Flat 3-ary `Mul` directly exercises `format_mul_factors(..., preceded_by_minus = true)`
            // regardless of Z3 version's simplifier layout.
            let flat_neg = IntExpr(z3::ast::Int::mul(&[&neg1.0, &a.0, &y.0]));
            let flat_sub = IntExpr(z3::ast::Int::add(&[&z.0, &flat_neg.0]));

            // Nested 2-ary `Mul` (produced by Z3 4.8.12's simplifier) exercises recursive
            // `starts_with_minus` via `format_unary_minus` and `format_negated_magnitude`.
            let nested_prod = a.mul(&y);
            let nested_neg = neg1.mul(&nested_prod);
            let nested_sub = z.add(&nested_neg);

            let neg5 = ctx.int_val(-5);
            let neg2x = ctx.int_val(-2).mul(&x);

            for (subst_expr, flat_neg_exp, flat_sub_exp, nested_neg_exp, nested_sub_exp) in [
                (
                    x.neg(),
                    "-(-x) * y",
                    "z - (-x) * y",
                    "-(-x * y)",
                    "z - (-x * y)",
                ),
                (
                    neg5,
                    "-(-5) * y",
                    "z - (-5) * y",
                    "-(-5 * y)",
                    "z - (-5 * y)",
                ),
                (
                    neg2x,
                    "-(-2 * x) * y",
                    "z - (-2 * x) * y",
                    "-(-2 * x * y)",
                    "z - (-2 * x * y)",
                ),
            ] {
                assert_eq!(
                    format!("{}", flat_neg.substitute(&[(&a, &subst_expr)])),
                    flat_neg_exp
                );
                assert_eq!(
                    format!("{}", flat_sub.substitute(&[(&a, &subst_expr)])),
                    flat_sub_exp
                );
                assert_eq!(
                    format!("{}", nested_neg.substitute(&[(&a, &subst_expr)])),
                    nested_neg_exp
                );
                assert_eq!(
                    format!("{}", nested_sub.substitute(&[(&a, &subst_expr)])),
                    nested_sub_exp
                );
            }

            let simplified_sub = z
                .sub(&a.mul(&y))
                .simplify()
                .substitute(&[(&a, &x.neg())]);
            let simplified_str = format!("{simplified_sub}");
            assert!(
                !simplified_str.contains("--") && !simplified_str.contains("- -"),
                "unexpected double-minus in {simplified_str}"
            );
        });
    }

    #[test]
    fn wide_and_truncates_cleanly_at_max_fmt_chars() {
        with_default_context(|ctx| {
            let zero = ctx.int_val(0);
            let terms: Vec<z3::ast::Bool> = (0..2000)
                .map(|i| ctx.int_const(&format!("x_{i}")).ge(&zero).0)
                .collect();
            let refs: Vec<&z3::ast::Bool> = terms.iter().collect();
            let wide = BoolExpr(z3::ast::Bool::and(&refs));
            let formatted = format!("{wide}");

            assert!(formatted.len() > 100, "unexpected short output: {formatted}");
            assert!(
                formatted.len() <= 8192 + 3,
                "output exceeded MAX_FMT_CHARS + 3: {}",
                formatted.len()
            );
            assert!(
                formatted.ends_with("..."),
                "expected trailing `...`, got tail: {:?}",
                &formatted[formatted.len().saturating_sub(32)..]
            );
            assert_eq!(
                formatted.matches("...").count(),
                1,
                "expected exactly one `...`, got {}",
                formatted.matches("...").count()
            );
        });
    }

    #[test]
    fn depth_limit_fallback_does_not_poison_fmt_memo() {
        with_default_context(|ctx| {
            let a = ctx.fresh_int("a");
            let b = ctx.fresh_int("b");
            let one = ctx.int_val(1);
            let shared = a.add(&b);

            let mut deep_branch = shared.clone();
            for _ in 0..126 {
                deep_branch = deep_branch.add(&one);
            }
            let root = deep_branch.add(&shared);
            let formatted = format!("{root}");

            let prefix = formatted
                .strip_suffix(" + a + b")
                .unwrap_or_else(|| panic!("expected clean `a + b` at end, got: {formatted}"));
            assert!(
                prefix.contains('!'),
                "expected depth-limited left branch to emit raw SMT-LIB2 with `!`, got: {prefix}"
            );
        });
    }

    #[test]
    fn double_negated_and_inside_or_is_parenthesized() {
        with_default_context(|ctx| {
            let a = ctx.fresh_bool("a");
            let b = ctx.fresh_bool("b");
            let c = ctx.fresh_bool("c");

            assert_eq!(format!("{}", a.and(&b).not().not().or(&c)), "(a && b) || c");
            assert_eq!(
                format!("{}", a.and(&b).not().not().not().not().or(&c)),
                "(a && b) || c"
            );
            assert_eq!(format!("{}", a.and(&b).not().or(&c)), "!(a && b) || c");
            assert_eq!(
                format!("{}", a.and(&b).not().not().not().or(&c)),
                "!(a && b) || c"
            );
        });
    }
}
