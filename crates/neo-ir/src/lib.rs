use std::collections::{HashMap, HashSet};

pub mod opt;
pub mod types;
pub mod verify;

pub use opt::{fold_const_expr, optimize_design, optimize_module};
pub use types::*;
pub use verify::{VerifyError, verify_design};

/// Current concrete HW-IR schema version.
pub const IR_SCHEMA_VERSION: u32 = 4;

/// Sanitize a name into a valid, non-keyword identifier safe for SystemVerilog and FIRRTL.
pub fn sanitize_ident(name: &str) -> String {
    let mut out = String::with_capacity(name.len() + 2);
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    if out.is_empty() {
        return "_ident".to_string();
    }
    if out.as_bytes()[0].is_ascii_digit() {
        out.insert(0, '_');
    }
    if is_reserved_hw_keyword(&out) {
        out.push('_');
    }
    out
}

/// Allocates a deterministic unique identifier derived from `base`, recording it in `used`.
pub fn alloc_unique_ident(base: &str, used: &mut HashSet<String>) -> String {
    if used.insert(base.to_string()) {
        return base.to_string();
    }
    let mut idx = 1u32;
    loop {
        let candidate = format!("{base}_{idx}");
        if used.insert(candidate.clone()) {
            return candidate;
        }
        idx += 1;
    }
}

/// Computes deterministic sanitized and uniquified port names for `module` in port declaration
/// order so SystemVerilog, FIRRTL, and ROHD-stub emitters agree 1:1 on every port identifier.
pub fn module_port_names(module: &IrModule) -> Vec<(SignalId, String)> {
    let mut used = HashSet::new();
    module
        .ports
        .iter()
        .map(|port| {
            let base = sanitize_ident(&port.name);
            let unique = alloc_unique_ident(&base, &mut used);
            (port.signal, unique)
        })
        .collect()
}

/// Computes deterministic sanitized and uniquified module names for `design` in module
/// declaration order so SystemVerilog, FIRRTL, and ROHD-stub emitters agree 1:1 even when
/// two raw module names sanitize to the same identifier (e.g. `reg` and `reg_`).
pub fn design_module_names(design: &IrDesign) -> HashMap<ModuleId, String> {
    // All specializations of a fixed-layout external module must reference
    // its supplied definition. Reserve those names before allocating RTL names.
    let mut used: HashSet<_> = design
        .modules
        .iter()
        .filter(|m| matches!(m.implementation, Implementation::External | Implementation::ClockGate))
        .map(|m| sanitize_ident(&m.source_name))
        .collect();
    design
        .modules
        .iter()
        .map(|m| {
            if matches!(m.implementation, Implementation::External | Implementation::ClockGate) {
                return (m.id, sanitize_ident(&m.source_name));
            }
            let base = sanitize_ident(&m.name);
            let unique = alloc_unique_ident(&base, &mut used);
            (m.id, unique)
        })
        .collect()
}

fn is_reserved_hw_keyword(s: &str) -> bool {
    is_sv_keyword(s) || is_firrtl_keyword(s)
}

fn is_sv_keyword(s: &str) -> bool {
    // Structural, module, interface, program, package, class, and OOP keywords
    matches!(
        s,
        "module"
            | "endmodule"
            | "macromodule"
            | "interface"
            | "endinterface"
            | "modport"
            | "package"
            | "endpackage"
            | "import"
            | "export"
            | "program"
            | "endprogram"
            | "checker"
            | "endchecker"
            | "class"
            | "endclass"
            | "extends"
            | "implements"
            | "virtual"
            | "super"
            | "this"
            | "new"
            | "null"
            | "local"
            | "protected"
            | "extern"
            | "pure"
            | "context"
            | "static"
            | "automatic"
            | "const"
            | "ref"
            | "type"
            | "typedef"
            | "bind"
            | "std"
            | "let"
            | "alias"
            | "global"
    )
    // Data types, nets, ports, parameters, and modifiers
    || matches!(
        s,
        "bit"
            | "logic"
            | "reg"
            | "wire"
            | "uwire"
            | "tri"
            | "tri0"
            | "tri1"
            | "triand"
            | "trior"
            | "trireg"
            | "wand"
            | "wor"
            | "supply0"
            | "supply1"
            | "interconnect"
            | "nettype"
            | "var"
            | "byte"
            | "shortint"
            | "int"
            | "longint"
            | "integer"
            | "time"
            | "real"
            | "shortreal"
            | "realtime"
            | "string"
            | "chandle"
            | "event"
            | "void"
            | "untyped"
            | "enum"
            | "struct"
            | "union"
            | "packed"
            | "tagged"
            | "signed"
            | "unsigned"
            | "scalared"
            | "vectored"
            | "input"
            | "output"
            | "inout"
            | "parameter"
            | "localparam"
            | "specparam"
            | "defparam"
            | "genvar"
    )
    // Procedural blocks, control flow, tasks, functions, and concurrency
    || matches!(
        s,
        "always"
            | "always_comb"
            | "always_ff"
            | "always_latch"
            | "initial"
            | "final"
            | "assign"
            | "deassign"
            | "force"
            | "release"
            | "begin"
            | "end"
            | "if"
            | "else"
            | "case"
            | "casex"
            | "casez"
            | "endcase"
            | "default"
            | "unique"
            | "unique0"
            | "priority"
            | "for"
            | "foreach"
            | "while"
            | "do"
            | "repeat"
            | "forever"
            | "break"
            | "continue"
            | "return"
            | "function"
            | "endfunction"
            | "task"
            | "endtask"
            | "generate"
            | "endgenerate"
            | "fork"
            | "join"
            | "join_any"
            | "join_none"
            | "forkjoin"
            | "disable"
            | "wait"
            | "wait_order"
            | "posedge"
            | "negedge"
            | "edge"
            | "iff"
            | "inside"
            | "matches"
            | "with"
            | "within"
    )
    // Verification, assertions, properties, sequences, randomization, and coverage
    || matches!(
        s,
        "assert"
            | "assume"
            | "cover"
            | "expect"
            | "restrict"
            | "property"
            | "endproperty"
            | "sequence"
            | "endsequence"
            | "clocking"
            | "endclocking"
            | "covergroup"
            | "endgroup"
            | "coverpoint"
            | "cross"
            | "bins"
            | "binsof"
            | "illegal_bins"
            | "ignore_bins"
            | "wildcard"
            | "intersect"
            | "first_match"
            | "throughout"
            | "implies"
            | "nexttime"
            | "s_nexttime"
            | "eventually"
            | "s_eventually"
            | "s_always"
            | "until"
            | "s_until"
            | "until_with"
            | "s_until_with"
            | "accept_on"
            | "reject_on"
            | "sync_accept_on"
            | "sync_reject_on"
            | "strong"
            | "weak"
            | "soft"
            | "rand"
            | "randc"
            | "randcase"
            | "randsequence"
            | "randomize"
            | "constraint"
            | "dist"
            | "solve"
            | "before"
            | "option"
            | "type_option"
    )
    // Gates, primitives, drive strengths, specify, timing, and configuration
    || matches!(
        s,
        "and"
            | "nand"
            | "or"
            | "nor"
            | "xor"
            | "xnor"
            | "not"
            | "buf"
            | "bufif0"
            | "bufif1"
            | "notif0"
            | "notif1"
            | "cmos"
            | "rcmos"
            | "nmos"
            | "pmos"
            | "rnmos"
            | "rpmos"
            | "tran"
            | "rtran"
            | "tranif0"
            | "tranif1"
            | "rtranif0"
            | "rtranif1"
            | "pullup"
            | "pulldown"
            | "primitive"
            | "endprimitive"
            | "table"
            | "endtable"
            | "highz0"
            | "highz1"
            | "strong0"
            | "strong1"
            | "pull0"
            | "pull1"
            | "weak0"
            | "weak1"
            | "small"
            | "medium"
            | "large"
            | "specify"
            | "endspecify"
            | "ifnone"
            | "noshowcancelled"
            | "showcancelled"
            | "pulsestyle_ondetect"
            | "pulsestyle_onevent"
            | "timeunit"
            | "timeprecision"
            | "config"
            | "endconfig"
            | "design"
            | "instance"
            | "liblist"
            | "library"
            | "use"
            | "cell"
            | "incdir"
            | "include"
    )
}

fn is_firrtl_keyword(s: &str) -> bool {
    matches!(
        s,
        "circuit"
            | "extmodule"
            | "intmodule"
            | "public"
            | "regreset"
            | "node"
            | "inst"
            | "of"
            | "connect"
            | "invalidate"
            | "define"
            | "when"
            | "skip"
            | "mem"
            | "cmem"
            | "smem"
            | "mport"
            | "infer"
            | "read"
            | "write"
            | "rdwr"
            | "stop"
            | "printf"
            | "UInt"
            | "SInt"
            | "Clock"
            | "Reset"
            | "AsyncReset"
            | "Analog"
            | "Fixed"
            | "Interval"
            | "Probe"
            | "RWProbe"
            | "flip"
            | "attach"
            | "is"
            | "invalid"
            | "validif"
            | "mux"
            | "cat"
            | "bits"
            | "head"
            | "tail"
            | "pad"
            | "shl"
            | "shr"
            | "dshl"
            | "dshr"
            | "cvt"
            | "asUInt"
            | "asSInt"
            | "asClock"
            | "asAsyncReset"
            | "add"
            | "sub"
            | "mul"
            | "div"
            | "rem"
            | "lt"
            | "leq"
            | "gt"
            | "geq"
            | "eq"
            | "neq"
            | "andr"
            | "orr"
            | "xorr"
            | "neg"
    )
}

#[cfg(test)]
mod tests;
