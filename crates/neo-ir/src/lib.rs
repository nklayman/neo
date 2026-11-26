pub mod types;
pub mod verify;

pub use types::*;
pub use verify::{VerifyError, verify_design};

/// Current concrete HW-IR schema version.
pub const IR_SCHEMA_VERSION: u32 = 1;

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

fn is_reserved_hw_keyword(s: &str) -> bool {
    matches!(
        s,
        // Common SystemVerilog keywords
        "always"
            | "always_comb"
            | "always_ff"
            | "always_latch"
            | "and"
            | "assign"
            | "automatic"
            | "begin"
            | "bit"
            | "buf"
            | "byte"
            | "case"
            | "casex"
            | "casez"
            | "const"
            | "default"
            | "defparam"
            | "do"
            | "edge"
            | "else"
            | "end"
            | "endcase"
            | "endfunction"
            | "endgenerate"
            | "endinterface"
            | "endmodule"
            | "endpackage"
            | "endtask"
            | "enum"
            | "export"
            | "final"
            | "for"
            | "forever"
            | "function"
            | "generate"
            | "genvar"
            | "if"
            | "import"
            | "initial"
            | "inout"
            | "input"
            | "int"
            | "integer"
            | "interface"
            | "localparam"
            | "logic"
            | "longint"
            | "modport"
            | "module"
            | "nand"
            | "negedge"
            | "nor"
            | "not"
            | "or"
            | "output"
            | "package"
            | "packed"
            | "parameter"
            | "posedge"
            | "priority"
            | "real"
            | "ref"
            | "reg"
            | "repeat"
            | "return"
            | "shortint"
            | "signed"
            | "static"
            | "string"
            | "struct"
            | "supply0"
            | "supply1"
            | "task"
            | "time"
            | "tri"
            | "typedef"
            | "union"
            | "unique"
            | "unsigned"
            | "var"
            | "void"
            | "while"
            | "wire"
            | "xnor"
            | "xor"
            // Common FIRRTL 3.3.0 keywords & builtin type names
            | "circuit"
            | "extmodule"
            | "public"
            | "flip"
            | "UInt"
            | "SInt"
            | "Clock"
            | "Reset"
            | "AsyncReset"
            | "Probe"
            | "RWProbe"
            | "node"
            | "inst"
            | "of"
            | "mem"
            | "cmem"
            | "smem"
            | "infer"
            | "read"
            | "write"
            | "rdwr"
            | "when"
            | "skip"
            | "connect"
            | "invalidate"
            | "define"
            | "attach"
            | "printf"
            | "stop"
            | "assert"
            | "assume"
            | "cover"
            | "regreset"
    )
}

#[cfg(test)]
mod tests;
