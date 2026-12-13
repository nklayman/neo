//! Unified symbolic type, width, timing, clock, assignability, and exhaustiveness checker for Neo.

pub mod assign;
mod builtins;
mod checker;
mod context;
mod coverage;
mod expr;
pub mod hir;
mod ide;
mod module;
mod regs;
pub use regs::{ClockResetSpec, ResetKind, parse_clock_reset_args};
pub mod scope;
pub mod timing;
pub mod types;

use neo_workspace::LoadedProgram;
pub use neo_z3::CancelToken;

pub use checker::{
    CheckOptions, CheckedProgram, CompletionItemInfo, CompletionKind, DotTargetInfo,
    FileSymbolTable, HoverInfo, InlayHintInfo, SymbolInfo, SymbolKind, SymbolRef,
};
pub use hir::{CheckedHir, DeclOrigin, HirClockPort, HirEnumLayout, HirResolution};
pub use timing::{ClockDomain, TimingAssign, TimingJoin, TimingVal};
pub use types::{
    AssignPath, AssignRoot, AssignStep, BuiltinKind, DeclId, DeclKind, InterfaceKind, LogicTy,
    LogicValInfo, MetaVal, TypeArg, bit_width, is_assignable_to, logic_ty_eq,
};

/// Runs symbolic checking on a [`LoadedProgram`] using default options (`z3_timeout_ms = 2000`).
pub fn check_program(program: &LoadedProgram) -> CheckedProgram {
    check_program_with_options(program, &CheckOptions::default())
}

/// Runs symbolic checking on a [`LoadedProgram`] with custom Z3 solver options.
pub fn check_program_with_options(
    program: &LoadedProgram,
    opts: &CheckOptions,
) -> CheckedProgram {
    neo_z3::with_context(opts.z3_timeout_ms, opts.z3_rlimit, |ctx| {
        checker::Checker::new(program, ctx, opts.collect_ide_info).run()
    })
}

/// Runs symbolic checking on a [`LoadedProgram`] with a [`CancelToken`] that interrupts
/// in-flight Z3 queries via `Z3_interrupt`. Returns `None` if cancelled before completion.
pub fn check_program_cancellable(
    program: &LoadedProgram,
    opts: &CheckOptions,
    cancel: CancelToken,
) -> Option<CheckedProgram> {
    if cancel.is_cancelled() {
        return None;
    }
    neo_z3::with_context_cancellable(opts.z3_timeout_ms, opts.z3_rlimit, cancel, |ctx| {
        checker::Checker::new(program, ctx, opts.collect_ide_info).run_cancellable()
    })
}

mod implementation;
mod operations;
