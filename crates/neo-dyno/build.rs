use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let repo_root = manifest_dir
        .parent()
        .and_then(Path::parent)
        .expect("crates/neo-dyno should live two levels under workspace root");
    let dyno_dir = repo_root.join("third_party/dyno");
    let dyno_include = dyno_dir.join("include");

    println!("cargo:rerun-if-env-changed=NEO_DYNO_CXX");
    println!("cargo:rerun-if-env-changed=CXX");
    println!("cargo:rerun-if-changed=cpp/neo_dyno_bridge.h");
    println!("cargo:rerun-if-changed=cpp/neo_dyno_bridge.cpp");
    println!(
        "cargo:rerun-if-changed={}",
        dyno_dir.join("lib/hw/HWPrinter.cpp").display()
    );
    println!(
        "cargo:rerun-if-changed={}",
        dyno_dir.join("lib/support/ANSITerminal.cpp").display()
    );

    if !dyno_include.join("hw/HWAbstraction.h").is_file() {
        panic!(
            "Dyno headers not found at `{}`. Initialize the git submodule with:\n  git submodule update --init third_party/dyno",
            dyno_include.display()
        );
    }

    let target = env::var("TARGET").unwrap_or_default();
    let is_emscripten = target.contains("emscripten");
    let is_apple = target.contains("apple");

    let mut build = cc::Build::new();
    build
        .cpp(true)
        .flag("-isystem")
        .flag(dyno_include.to_str().expect("UTF-8 dyno include path"))
        .include(manifest_dir.join("cpp"))
        .file(manifest_dir.join("cpp/neo_dyno_bridge.cpp"))
        .file(dyno_dir.join("lib/hw/HWPrinter.cpp"))
        .file(dyno_dir.join("lib/support/ANSITerminal.cpp"))
        .flag("-std=c++23")
        .flag("-fno-rtti")
        .flag("-Wno-unused-variable")
        .flag("-Wno-unused-parameter")
        .flag("-Wno-unused-function")
        .flag("-Wno-invalid-offsetof")
        .flag("-Wno-sign-compare");

    if is_emscripten {
        // Emscripten uses Clang + libc++ automatically; match neo-wasm's exception ABI.
        build
            .compiler("em++")
            .flag("-fwasm-exceptions")
            .cpp_set_stdlib(None);
    } else {
        let cxx = find_clang_cxx();
        build
            .compiler(&cxx)
            .flag("-stdlib=libc++")
            .flag("-fvisibility=hidden")
            .cpp_set_stdlib(None);

        println!("cargo:rustc-link-lib=c++");
        if !is_apple {
            println!("cargo:rustc-link-lib=c++abi");
        }
    }

    build.compile("neo_dyno_bridge");
}

fn find_clang_cxx() -> String {
    if let Ok(explicit) = env::var("NEO_DYNO_CXX")
        && !explicit.trim().is_empty()
    {
        return explicit;
    }

    // Prefer Clang >= 22 (required for Dyno's __builtin_masked_* SIMD builtins).
    let mut candidates: Vec<String> = vec![
        "clang++-24".into(),
        "clang++-23".into(),
        "clang++-22".into(),
    ];
    if let Ok(cxx) = env::var("CXX")
        && !cxx.trim().is_empty()
    {
        candidates.push(cxx);
    }
    candidates.push("clang++".into());

    for cand in &candidates {
        if clang_major_version(cand).is_some_and(|v| v >= 22) {
            return cand.clone();
        }
    }

    // Fall back to `clang++` if present so the compiler error is actionable.
    for cand in &candidates {
        if Command::new(cand).arg("--version").output().is_ok() {
            return cand.clone();
        }
    }

    panic!(
        "Dyno-IR requires Clang >= 22 with libc++ (`clang-22 libc++-22-dev libc++abi-22-dev`). \
         Install Clang 22+ or set NEO_DYNO_CXX."
    );
}

fn clang_major_version(compiler: &str) -> Option<u32> {
    let out = Command::new(compiler).arg("--version").output().ok()?;
    if !out.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    if !stdout.to_ascii_lowercase().contains("clang") {
        return None;
    }
    let marker = "clang version ";
    let idx = stdout.find(marker)?;
    let rest = &stdout[idx + marker.len()..];
    let major: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    major.parse().ok()
}
