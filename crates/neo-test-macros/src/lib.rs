//! Procedural macro `neo_dut!` for generating compile-time typed Rust hardware testbenches.
//!
//! Usage:
//! ```ignore
//! // From a `.neo` file (resolved relative to `CARGO_MANIFEST_DIR`):
//! neo_test::neo_dut!("examples/alu_pipeline.neo");
//! neo_test::neo_dut!(path = "examples/alu_pipeline.neo", top = "AluPipeline");
//!
//! // Or directly inline inside a unit test file:
//! neo_test::neo_dut!(inline = r#"
//!   @top
//!   module Foo(t: Timing) { ... } { ... }
//! "#);
//! ```

use std::fs;
use std::path::PathBuf;

use neo_diag::DiagnosticFormatter;
use neo_sim::{RustBindgenOptions, emit_rust_bindings};
use neo_workspace::{PhysicalSourceProvider, Workspace};
use proc_macro::TokenStream;
use quote::quote;
use syn::parse::{Parse, ParseStream};
use syn::{Ident, LitStr, Token, parse_macro_input};

struct NeoDutArgs {
    path: Option<String>,
    inline: Option<String>,
    top: Option<String>,
}

impl Parse for NeoDutArgs {
    fn parse(input: ParseStream<'_>) -> syn::Result<Self> {
        let mut path = None;
        let mut inline = None;
        let mut top = None;

        // Shorthand: `neo_dut!("path/to/file.neo")`
        if input.peek(LitStr) {
            let lit: LitStr = input.parse()?;
            path = Some(lit.value());
            if input.peek(Token![,]) {
                let _: Token![,] = input.parse()?;
            }
        }

        while !input.is_empty() {
            let key: Ident = input.parse()?;
            let _: Token![=] = input.parse()?;
            let val: LitStr = input.parse()?;
            match key.to_string().as_str() {
                "path" => path = Some(val.value()),
                "inline" => inline = Some(val.value()),
                "top" => top = Some(val.value()),
                other => {
                    return Err(syn::Error::new(
                        key.span(),
                        format!(
                            "unknown neo_dut! option `{other}` (expected `path`, `inline`, or `top`)"
                        ),
                    ));
                }
            }
            if input.peek(Token![,]) {
                let _: Token![,] = input.parse()?;
            }
        }

        if path.is_none() && inline.is_none() {
            return Err(syn::Error::new(
                input.span(),
                "neo_dut! requires either a `.neo` file path or `inline = \"...\"`",
            ));
        }
        if path.is_some() && inline.is_some() {
            return Err(syn::Error::new(
                input.span(),
                "neo_dut! accepts either `path` or `inline`, not both",
            ));
        }

        Ok(Self { path, inline, top })
    }
}

fn compile_error(msg: impl AsRef<str>) -> TokenStream {
    let s = msg.as_ref();
    quote! { compile_error!(#s); }.into()
}

/// Generates typed Rust hardware value types (`Enum`, `Struct`, tagged `Union`, `HwOption`) and
/// a `<TopName>Dut` simulator struct backed by `neo-sim` + automatic panic-triggered waveform replay.
#[proc_macro]
pub fn neo_dut(input: TokenStream) -> TokenStream {
    let args = parse_macro_input!(input as NeoDutArgs);

    let mut temp_file_to_clean: Option<PathBuf> = None;
    let mut tracked_path: Option<String> = None;

    let entry_path = if let Some(rel) = args.path {
        let p = PathBuf::from(&rel);
        let resolved = if p.is_absolute() {
            p
        } else {
            let manifest = std::env::var("CARGO_MANIFEST_DIR").unwrap_or_else(|_| ".".to_string());
            PathBuf::from(manifest).join(p)
        };
        if resolved.is_file() {
            tracked_path = Some(resolved.to_string_lossy().into_owned());
        }
        resolved
    } else {
        let src = args.inline.unwrap();
        let mut hash: u64 = 0xcbf29ce484222325;
        for &b in src.as_bytes() {
            hash ^= u64::from(b);
            hash = hash.wrapping_mul(0x100000001b3);
        }
        let dir = std::env::temp_dir().join("neo-test-macro-inline");
        if let Err(e) = fs::create_dir_all(&dir) {
            return compile_error(format!("neo_dut!: failed to create temp dir: {e}"));
        }
        let tmp = dir.join(format!("inline_{hash:016x}_{}.neo", std::process::id()));
        if let Err(e) = fs::write(&tmp, src.as_bytes()) {
            return compile_error(format!("neo_dut!: failed to write inline source: {e}"));
        }
        temp_file_to_clean = Some(tmp.clone());
        tmp
    };

    let result = (|| -> Result<String, String> {
        let provider = PhysicalSourceProvider::new();
        let mut ws = Workspace::new();
        let (_cfg, prog) = ws
            .load_project(&entry_path, &provider, None)
            .map_err(|e| format!("neo_dut!: failed to load `{}`: {e}", entry_path.display()))?;
        let checked = neo_check::check_program(&prog);
        if checked.diagnostics.iter().any(|d| d.severity.is_error()) {
            let fmt = DiagnosticFormatter::new(false);
            return Err(format!(
                "neo_dut!: Neo check errors:\n{}",
                fmt.format_all(&checked.diagnostics, ws.source_db())
            ));
        }
        let elab = neo_elab::elaborate_with_top(&prog, &checked, args.top.as_deref());
        let Some(design) = elab.design else {
            let fmt = DiagnosticFormatter::new(false);
            return Err(format!(
                "neo_dut!: Neo elaboration errors:\n{}",
                fmt.format_all(&elab.diagnostics, ws.source_db())
            ));
        };
        neo_ir::verify_design(&design)
            .map_err(|e| format!("neo_dut!: IR verification failed: {e:?}"))?;
        let bindings = emit_rust_bindings(&design, &RustBindgenOptions::default())
            .map_err(|e| format!("neo_dut!: bindgen failed: {e}"))?;
        Ok(bindings.rust_code)
    })();

    if let Some(tmp) = temp_file_to_clean {
        let _ = fs::remove_file(tmp);
    }

    let mut rust_code = match result {
        Ok(code) => code,
        Err(msg) => return compile_error(msg),
    };

    // Track the external `.neo` file so Cargo automatically rebuilds when it changes.
    if let Some(track) = tracked_path {
        let escaped = track.replace('\\', "\\\\").replace('"', "\\\"");
        rust_code.push_str(&format!(
            "\nconst _: &[u8] = include_bytes!(\"{escaped}\");\n"
        ));
    }

    rust_code.parse().unwrap_or_else(|e| {
        compile_error(format!(
            "neo_dut!: failed to parse generated Rust bindings: {e}"
        ))
    })
}
