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
use std::sync::atomic::{AtomicU64, Ordering};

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

static INLINE_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempFileGuard(PathBuf);

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn write_inline_temp_file(src: &str) -> Result<TempFileGuard, String> {
    let mut hash: u64 = 0xcbf29ce484222325;
    for &b in src.as_bytes() {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    let dir = std::env::temp_dir().join("neo-test-macro-inline");
    fs::create_dir_all(&dir)
        .map_err(|e| format!("neo_dut!: failed to create temp dir: {e}"))?;
    let seq = INLINE_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = dir.join(format!("inline_{hash:016x}_{}_{seq}.neo", std::process::id()));
    fs::write(&tmp, src.as_bytes())
        .map_err(|e| format!("neo_dut!: failed to write inline source: {e}"))?;
    Ok(TempFileGuard(tmp))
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

    let (entry_path, temp_guard, tracked_path) = if let Some(rel) = args.path {
        let p = PathBuf::from(&rel);
        let resolved = if p.is_absolute() {
            p
        } else {
            let manifest = std::env::var("CARGO_MANIFEST_DIR").unwrap_or_else(|_| ".".to_string());
            PathBuf::from(manifest).join(p)
        };
        let tracked = resolved.is_file().then(|| resolved.to_string_lossy().into_owned());
        (resolved, None, tracked)
    } else {
        let src = args.inline.unwrap();
        let guard = match write_inline_temp_file(&src) {
            Ok(g) => g,
            Err(msg) => return compile_error(msg),
        };
        (guard.0.clone(), Some(guard), None)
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

    drop(temp_guard);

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

#[cfg(test)]
mod tests {
    use super::write_inline_temp_file;
    use std::collections::HashSet;
    use std::path::PathBuf;

    #[test]
    fn write_inline_temp_file_uses_unique_paths_and_cleans_up_on_drop() {
        let src = "@top module InlineTest(t: Timing) {} {}\n";
        let mut handles = Vec::new();
        for _ in 0..8 {
            handles.push(std::thread::spawn(move || {
                let guard = write_inline_temp_file(src).expect("write inline temp file");
                assert!(guard.0.is_file());
                let path = guard.0.clone();
                (guard, path)
            }));
        }

        let mut paths = Vec::new();
        for h in handles {
            let (guard, path) = h.join().expect("thread join");
            assert!(path.is_file());
            drop(guard);
            assert!(!path.exists(), "temp file leaked on drop: {}", path.display());
            paths.push(path);
        }

        let unique: HashSet<PathBuf> = paths.into_iter().collect();
        assert_eq!(unique.len(), 8);
    }

    #[test]
    fn temp_file_guard_cleans_up_on_panic_unwind() {
        let guard = write_inline_temp_file("@top module UnwindTest(t: Timing) {} {}\n")
            .expect("write inline temp file");
        let path = guard.0.clone();
        assert!(path.is_file());

        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _held = guard;
            panic!("simulated failure inside macro expansion");
        }));
        assert!(res.is_err());
        assert!(
            !path.exists(),
            "temp file leaked after panic unwind: {}",
            path.display()
        );
    }
}
