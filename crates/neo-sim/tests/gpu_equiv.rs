//! Differential GPU-vs-CPU equivalence tests for `--format sim-gpu` on RTX 5080.
//!
//! Compiles generated `<Top>.gpu.hpp` headers to native NVPTX PTX via `clang-22`,
//! drives them through the zero-toolkit `NEO_GPU_HOST_DRIVER` (`libcuda.so.1`),
//! and verifies bit-for-bit equivalence against CPU `neo-sim` (`emit_sim`) across
//! edge cases, wide BitVec ops, unpacked arrays, memories, OpenLoopVectorized
//! SoA/AoS 3-phase batches, gated islands, multi-clock designs, per-lane
//! assertions, `examples/advanced/processor`, and `../boom-neo` (`BoomCached` and `BoomSoc`).

use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use neo_check::check_program;
use neo_diag::DiagnosticFormatter;
use neo_elab::elaborate;
use neo_ir::{IrDesign, PortDir, verify_design};
use neo_sim::{
    BatchStrategy, GpuSimOptions, SimOptions, emit_gpu_sim_with_report, emit_sim_with_report,
    flatten::{FlatDesign, flatten_design},
};
use neo_workspace::{MemorySourceProvider, PhysicalSourceProvider, Workspace};

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Self {
        let id = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let path = std::env::temp_dir().join(format!("neo_gpu_equiv_{prefix}_{pid}_{id}"));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }
    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

fn boom_neo_root() -> Option<PathBuf> {
    let p = repo_root().parent()?.join("boom-neo");
    if p.join("src/cached.neo").is_file() && p.join("src/soc.neo").is_file() {
        Some(p)
    } else {
        None
    }
}

fn elaborate_source(src: &str) -> IrDesign {
    let provider = MemorySourceProvider::new().with_file("/proj/src/main.neo", src);
    let mut ws = Workspace::new();
    let prog = ws
        .load_program(
            Path::new("/proj/src/main.neo"),
            Path::new("/proj/src"),
            &provider,
        )
        .unwrap_or_else(|e| panic!("load failed: {e:?}"));
    let checked = check_program(&prog);
    if checked.has_errors() {
        let fmt = DiagnosticFormatter::new(false);
        panic!(
            "check errors:\n{}",
            fmt.format_all(&checked.diagnostics, ws.source_db())
        );
    }
    let res = elaborate(&prog, &checked);
    let design = res.design.unwrap_or_else(|| {
        let fmt = DiagnosticFormatter::new(false);
        panic!(
            "elab errors:\n{}",
            fmt.format_all(&res.diagnostics, ws.source_db())
        );
    });
    verify_design(&design).unwrap_or_else(|e| panic!("IR verify error: {e:?}"));
    design
}

fn elaborate_file(path: &Path, root: Option<&Path>) -> IrDesign {
    let abs = path.canonicalize().expect("canonicalize entry path");
    let root_dir = root
        .map(|r| r.canonicalize().expect("canonicalize root"))
        .unwrap_or_else(|| abs.parent().unwrap().to_path_buf());
    let provider = PhysicalSourceProvider::new();
    let mut ws = Workspace::new();
    let prog = ws
        .load_program(&abs, &root_dir, &provider)
        .unwrap_or_else(|e| panic!("load failed: {e:?}"));
    let checked = check_program(&prog);
    if checked.has_errors() {
        let fmt = DiagnosticFormatter::new(false);
        panic!(
            "check errors in {}:\n{}",
            path.display(),
            fmt.format_all(&checked.diagnostics, ws.source_db())
        );
    }
    let res = elaborate(&prog, &checked);
    let design = res.design.unwrap_or_else(|| {
        let fmt = DiagnosticFormatter::new(false);
        panic!(
            "elab errors in {}:\n{}",
            path.display(),
            fmt.format_all(&res.diagnostics, ws.source_db())
        );
    });
    verify_design(&design).unwrap_or_else(|e| panic!("IR verify error: {e:?}"));
    design
}

fn sanitize_ident_cpp(name: &str) -> String {
    let mut s = String::with_capacity(name.len());
    for (i, ch) in name.chars().enumerate() {
        let ok = if i == 0 {
            ch.is_ascii_alphabetic() || ch == '_'
        } else {
            ch.is_ascii_alphanumeric() || ch == '_'
        };
        s.push(if ok { ch } else { '_' });
    }
    match s.as_str() {
        "alignas" | "alignof" | "and" | "asm" | "auto" | "bool" | "break" | "case" | "catch"
        | "char" | "class" | "const" | "constexpr" | "continue" | "default" | "delete" | "do"
        | "double" | "else" | "enum" | "explicit" | "export" | "extern" | "false" | "float"
        | "for" | "friend" | "goto" | "if" | "inline" | "int" | "long" | "mutable" | "namespace"
        | "new" | "noexcept" | "not" | "nullptr" | "operator" | "or" | "private" | "protected"
        | "public" | "register" | "return" | "short" | "signed" | "sizeof" | "static"
        | "struct" | "switch" | "template" | "this" | "throw" | "true" | "try" | "typedef"
        | "typename" | "union" | "unsigned" | "using" | "virtual" | "void" | "volatile"
        | "while" | "Inputs" | "Outputs" | "step" | "eval" => {
            s.push('_');
            s
        }
        _ => s,
    }
}

fn data_inputs(flat: &FlatDesign) -> Vec<(String, u32)> {
    flat.ports
        .iter()
        .filter(|p| p.dir == PortDir::Input && !p.is_clock && !p.is_reset && p.width > 0)
        .map(|p| (sanitize_ident_cpp(&p.name), p.width))
        .collect()
}

fn data_outputs(flat: &FlatDesign) -> Vec<(String, u32)> {
    flat.ports
        .iter()
        .filter(|p| p.dir == PortDir::Output && p.width > 0)
        .map(|p| (sanitize_ident_cpp(&p.name), p.width))
        .collect()
}

fn port_words(ports: &[(String, u32)]) -> usize {
    ports.iter().map(|(_, w)| (*w as usize).div_ceil(64)).sum()
}

fn emit_pack_unpack_cpp(
    flat: &FlatDesign,
    sim_class: &str,
    header_file: &str,
    is_gpu: bool,
) -> String {
    let ins = data_inputs(flat);
    let outs = data_outputs(flat);
    let in_words = port_words(&ins);
    let out_words = port_words(&outs);

    let mut code = String::new();
    if is_gpu {
        let _ = writeln!(code, "#define NEO_GPU_HOST_DRIVER");
    }
    let _ = writeln!(code, "#include \"{header_file}\"");
    let _ = writeln!(code, "#include <array>");
    let _ = writeln!(code, "#include <cstdint>");
    let _ = writeln!(code);
    let ns = if is_gpu { "gpu_ser" } else { "cpu_ser" };
    let _ = writeln!(code, "namespace {ns} {{");
    let _ = writeln!(code, "static constexpr size_t IN_WORDS = {in_words};");
    let _ = writeln!(code, "static constexpr size_t OUT_WORDS = {out_words};");

    let _ = writeln!(
        code,
        "inline void unpack_inputs(const uint64_t* w, {sim_class}::Inputs& s) {{"
    );
    let mut off = 0usize;
    for (name, width) in &ins {
        let nw = (*width as usize).div_ceil(64);
        if *width <= 64 {
            let _ = writeln!(
                code,
                "  s.{name} = static_cast<neo_sim::storage_t<{width}>>(w[{off}]);"
            );
        } else if *width <= 128 {
            let _ = writeln!(
                code,
                "  s.{name} = neo_sim::mask<{width}>((static_cast<neo_sim::u128_t>(w[{p1}]) << 64) | static_cast<neo_sim::u128_t>(w[{off}]));",
                p1 = off + 1
            );
        } else {
            let _ = writeln!(code, "  {{");
            let _ = writeln!(code, "    std::array<uint64_t, {nw}> arr{{}};");
            for i in 0..nw {
                let _ = writeln!(code, "    arr[{i}] = w[{idx}];", idx = off + i);
            }
            let _ = writeln!(
                code,
                "    s.{name} = neo_sim::BitVec<{width}>::from_words(arr);"
            );
            let _ = writeln!(code, "  }}");
        }
        off += nw;
    }
    let _ = writeln!(code, "}}");

    let _ = writeln!(
        code,
        "inline void pack_outputs(const {sim_class}::Outputs& s, uint64_t* w) {{"
    );
    let mut ooff = 0usize;
    for (name, width) in &outs {
        let nw = (*width as usize).div_ceil(64);
        if *width <= 64 {
            let _ = writeln!(code, "  w[{ooff}] = static_cast<uint64_t>(s.{name});");
        } else if *width <= 128 {
            let _ = writeln!(code, "  w[{ooff}] = static_cast<uint64_t>(s.{name});");
            let _ = writeln!(
                code,
                "  w[{p1}] = static_cast<uint64_t>(s.{name} >> 64);",
                p1 = ooff + 1
            );
        } else {
            for i in 0..nw {
                if is_gpu {
                    let _ = writeln!(
                        code,
                        "  w[{idx}] = s.{name}.word64({i});",
                        idx = ooff + i
                    );
                } else {
                    let _ = writeln!(code, "  w[{idx}] = s.{name}.w[{i}];", idx = ooff + i);
                }
            }
        }
        ooff += nw;
    }
    let _ = writeln!(code, "}}");
    let _ = writeln!(code, "}} // namespace {ns}\n");
    code
}

fn clang_ptx_compile(dir: &Path, src_path: &Path, ptx_path: &Path, opt: &str) {
    let out = Command::new("clang-22")
        .current_dir(dir)
        .args([
            "-x",
            "c++",
            "-std=c++20",
            "-ffreestanding",
            "-fno-exceptions",
            "-fno-rtti",
            "--target=nvptx64-nvidia-cuda",
            "-march=sm_120",
            "-Xclang",
            "-target-feature",
            "-Xclang",
            "+ptx87",
            opt,
            "-S",
            src_path.to_str().unwrap(),
            "-o",
            ptx_path.to_str().unwrap(),
        ])
        .output()
        .expect("spawn clang-22 for PTX");
    if !out.status.success() {
        panic!(
            "clang-22 NVPTX compilation failed for {}:\n{}",
            src_path.display(),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

fn clang_host_compile_and_run(dir: &Path, sources: &[&Path], exe_name: &str, opt: &str) -> String {
    let exe_path = dir.join(exe_name);
    let mut cmd = Command::new("clang++-22");
    cmd.current_dir(dir)
        .args(["-std=c++20", opt, "-I", dir.to_str().unwrap()]);
    for s in sources {
        cmd.arg(s.to_str().unwrap());
    }
    cmd.args(["-ldl", "-o", exe_path.to_str().unwrap()]);
    let comp = cmd.output().expect("spawn clang++-22");
    if !comp.status.success() {
        panic!(
            "clang++-22 host compilation failed:\n{}",
            String::from_utf8_lossy(&comp.stderr)
        );
    }
    let run = Command::new(&exe_path)
        .current_dir(dir)
        .output()
        .expect("run test binary");
    let stdout = String::from_utf8_lossy(&run.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&run.stderr).into_owned();
    if !run.status.success() {
        panic!(
            "{exe_name} failed (status={:?}):\nstdout:\n{stdout}\nstderr:\n{stderr}",
            run.status.code()
        );
    }
    stdout
}

fn assemble_riscv_asm(
    out_dir: &Path,
    boom_root: &Path,
    asm_rel: &str,
    name: &str,
    outer: u32,
    checksum: &str,
) -> PathBuf {
    let obj = out_dir.join(format!("{name}.o"));
    let elf = out_dir.join(format!("{name}.elf"));
    let bin = out_dir.join(format!("{name}.bin"));
    let asm_path = boom_root.join(asm_rel);
    let ld_path = boom_root.join("bench/link.ld");

    let c1 = Command::new("clang-22")
        .args([
            "--target=riscv64-unknown-elf",
            "-march=rv64imac",
            "-mabi=lp64",
            "-x",
            "assembler-with-cpp",
            &format!("-DOUTER={outer}"),
            &format!("-DFINAL_CHECKSUM={checksum}"),
            "-c",
            asm_path.to_str().unwrap(),
            "-o",
            obj.to_str().unwrap(),
        ])
        .output()
        .expect("clang-22 riscv64");
    assert!(
        c1.status.success(),
        "asm failed: {}",
        String::from_utf8_lossy(&c1.stderr)
    );

    let c2 = Command::new("ld.lld-22")
        .args([
            "-T",
            ld_path.to_str().unwrap(),
            obj.to_str().unwrap(),
            "-o",
            elf.to_str().unwrap(),
        ])
        .output()
        .expect("ld.lld-22");
    assert!(
        c2.status.success(),
        "ld.lld-22 failed: {}",
        String::from_utf8_lossy(&c2.stderr)
    );

    let c3 = Command::new("llvm-objcopy-22")
        .args(["-O", "binary", elf.to_str().unwrap(), bin.to_str().unwrap()])
        .output()
        .expect("llvm-objcopy-22");
    assert!(
        c3.status.success(),
        "objcopy failed: {}",
        String::from_utf8_lossy(&c3.stderr)
    );
    bin
}

/// Runs a standard single-clock differential test comparing `N` GPU lanes
/// (both io_mode=0 constant and io_mode=1 per-cycle per-lane stimulus) bit-for-bit against
/// `N` CPU simulator instances.
#[allow(clippy::too_many_arguments)]
fn run_standard_equiv(
    tag: &str,
    design: &IrDesign,
    fuse: bool,
    n_inst: usize,
    rst_cycles: u32,
    cycles_mode0: u32,
    cycles_mode1: u32,
    do_async_reset_after_mode0: bool,
) {
    let _ = run_standard_equiv_with_opts(
        tag,
        design,
        fuse,
        true,
        n_inst,
        rst_cycles,
        cycles_mode0,
        cycles_mode1,
        do_async_reset_after_mode0,
    );
}

#[allow(clippy::too_many_arguments)]
fn run_standard_equiv_with_opts(
    tag: &str,
    design: &IrDesign,
    fuse: bool,
    limbs_32bit: bool,
    n_inst: usize,
    rst_cycles: u32,
    cycles_mode0: u32,
    cycles_mode1: u32,
    do_async_reset_after_mode0: bool,
) -> String {
    let dir = TempDir::new(tag);
    let flat = flatten_design(design).expect("flatten design");
    let sim_name = format!("{}Sim", flat.top_name);
    let gpu_name = format!("{}GpuSim", flat.top_name);
    let (cpu_cpp, _) = emit_sim_with_report(
        design,
        &SimOptions {
            fuse_pipelines: fuse,
            class_name: Some(sim_name.clone()),
            enable_trace: false,
            ..SimOptions::default()
        },
    )
    .expect("emit cpu sim");
    let (gpu_hpp, _) = emit_gpu_sim_with_report(
        design,
        &GpuSimOptions {
            fuse_pipelines: fuse,
            class_name: Some(gpu_name.clone()),
            limbs_32bit,
            ..GpuSimOptions::default()
        },
    )
    .expect("emit gpu sim");

    fs::write(dir.path().join("design.sim.hpp"), &cpu_cpp).unwrap();
    fs::write(dir.path().join("design.gpu.hpp"), &gpu_hpp).unwrap();

    let ptx_driver = dir.path().join("ptx_unit.cpp");
    fs::write(&ptx_driver, "#include \"design.gpu.hpp\"\n").unwrap();
    let ptx_path = dir.path().join("design.ptx");
    clang_ptx_compile(dir.path(), &ptx_driver, &ptx_path, "-O3");

    let ins = data_inputs(&flat);
    let outs = data_outputs(&flat);
    let in_words = port_words(&ins);
    let out_words = port_words(&outs);
    let first_clk = sanitize_ident_cpp(&flat.clocks[0].name);
    let has_reset = flat.clocks.iter().any(|c| c.reset_port_name.is_some());

    let mut in_masks = String::new();
    for (_, w) in &ins {
        let full_w = *w as usize / 64;
        let rem = *w % 64;
        for _ in 0..full_w {
            let _ = write!(in_masks, "0xFFFFFFFFFFFFFFFFULL, ");
        }
        if rem > 0 {
            let mask = (1u64 << rem) - 1;
            let _ = write!(in_masks, "0x{mask:X}ULL, ");
        }
    }

    let mut gpu_cpp = emit_pack_unpack_cpp(&flat, &gpu_name, "design.gpu.hpp", true);
    let _ = writeln!(gpu_cpp, "#include <fstream>");
    let _ = writeln!(gpu_cpp, "#include <vector>");
    let _ = writeln!(gpu_cpp, "#include <cstring>");
    let _ = writeln!(
        gpu_cpp,
        r#"extern "C" void run_gpu_std(
    const char* ptx_path,
    uint32_t n_inst,
    uint32_t rst_cycles,
    uint32_t cycles0,
    uint32_t cycles1,
    bool do_async_reset,
    const uint64_t* flat_in0,
    const uint64_t* flat_in1,
    uint64_t* out0_flat,
    uint64_t* out_async_flat,
    uint64_t* out1_flat,
    uint32_t* out_asserts) {{
  neo_gpu::CudaDriver drv;
  drv.init();
  std::ifstream pf(ptx_path);
  std::string ptx((std::istreambuf_iterator<char>(pf)), {{}});
  neo_gpu::CudaModule mod;
  mod.load_ptx(&drv, ptx);
  neo_gpu::{gpu_name}Runner runner(drv, mod, n_inst);
  runner.init();

  size_t in_stride = {in_words} ? {in_words} : 1;
  size_t out_stride = {out_words} ? {out_words} : 1;
  std::vector<{gpu_name}::Inputs> h_in0(n_inst);
  for (uint32_t t = 0; t < n_inst; ++t) {{
    if ({in_words} > 0) gpu_ser::unpack_inputs(flat_in0 + size_t(t) * in_stride, h_in0[t]);
  }}
  neo_gpu::DeviceBuffer d_in0, d_out0, d_assert;
  d_in0.alloc(&drv, n_inst * sizeof({gpu_name}::Inputs));
  d_in0.upload(h_in0.data(), n_inst * sizeof({gpu_name}::Inputs));
  d_out0.alloc(&drv, n_inst * sizeof({gpu_name}::Outputs));
  d_out0.zero();
  d_assert.alloc(&drv, n_inst * sizeof(uint32_t));
  d_assert.zero();

  if (rst_cycles > 0) {{
    runner.reset(d_in0.ptr(), d_out0.ptr(), rst_cycles, d_assert.ptr());
  }}

  runner.step(d_in0.ptr(), d_out0.ptr(), cycles0, 0u, d_assert.ptr());
  drv.sync();
  std::vector<{gpu_name}::Outputs> h_out0(n_inst);
  d_out0.download(h_out0.data(), n_inst * sizeof({gpu_name}::Outputs));
  for (uint32_t t = 0; t < n_inst; ++t) {{
    if ({out_words} > 0) gpu_ser::pack_outputs(h_out0[t], out0_flat + size_t(t) * out_stride);
  }}

  if (do_async_reset) {{
    void* fn_ar = mod.get_function("neo_gpu_async_reset_{first_clk}");
    uint64_t p_tiles = runner.tiles.ptr();
    uint64_t p_out = d_out0.ptr();
    uint32_t n = n_inst;
    void* args[] = {{&p_tiles, &p_out, &n}};
    drv.launch(fn_ar, (n_inst + 127) / 128, 1, 1, 128, 1, 1, 0, nullptr, args);
    drv.sync();
    d_out0.download(h_out0.data(), n_inst * sizeof({gpu_name}::Outputs));
    for (uint32_t t = 0; t < n_inst; ++t) {{
      if ({out_words} > 0) gpu_ser::pack_outputs(h_out0[t], out_async_flat + size_t(t) * out_stride);
    }}
  }}

  if (cycles1 > 0) {{
    size_t total_vec = size_t(cycles1) * n_inst;
    std::vector<{gpu_name}::Inputs> h_in1(total_vec);
    for (size_t k = 0; k < total_vec; ++k) {{
      if ({in_words} > 0) gpu_ser::unpack_inputs(flat_in1 + k * in_stride, h_in1[k]);
    }}
    neo_gpu::DeviceBuffer d_in1, d_out1;
    d_in1.alloc(&drv, total_vec * sizeof({gpu_name}::Inputs));
    d_in1.upload(h_in1.data(), total_vec * sizeof({gpu_name}::Inputs));
    d_out1.alloc(&drv, total_vec * sizeof({gpu_name}::Outputs));
    d_out1.zero();
    runner.step(d_in1.ptr(), d_out1.ptr(), cycles1, 1u, d_assert.ptr());
    drv.sync();
    std::vector<{gpu_name}::Outputs> h_out1(total_vec);
    d_out1.download(h_out1.data(), total_vec * sizeof({gpu_name}::Outputs));
    for (size_t k = 0; k < total_vec; ++k) {{
      if ({out_words} > 0) gpu_ser::pack_outputs(h_out1[k], out1_flat + k * out_stride);
    }}
  }}

  d_assert.download(out_asserts, n_inst * sizeof(uint32_t));
}}"#
    );

    let mut cpu_cpp_src = emit_pack_unpack_cpp(&flat, &sim_name, "design.sim.hpp", false);
    let _ = writeln!(cpu_cpp_src, "#include <cstdio>");
    let _ = writeln!(cpu_cpp_src, "#include <vector>");
    let step_reset_line = if has_reset {
        format!("sims[t].step_{first_clk}_reset();")
    } else {
        format!("sims[t].step_{first_clk}();")
    };
    let async_reset_line = if do_async_reset_after_mode0 && has_reset {
        format!("sims[t].apply_async_reset_{first_clk}();")
    } else {
        "// no async reset".to_string()
    };

    let _ = writeln!(
        cpu_cpp_src,
        r#"extern "C" void run_gpu_std(
    const char*, uint32_t, uint32_t, uint32_t, uint32_t, bool,
    const uint64_t*, const uint64_t*, uint64_t*, uint64_t*, uint64_t*, uint32_t*);

static uint64_t splitmix64(uint64_t& state) {{
  uint64_t z = (state += 0x9e3779b97f4a7c15ULL);
  z = (z ^ (z >> 30)) * 0xbf58476d1ce4e5b9ULL;
  z = (z ^ (z >> 27)) * 0x94d049bb133111ebULL;
  return z ^ (z >> 31);
}}

int main() {{
  const uint32_t n_inst = {n_inst};
  const uint32_t rst_cycles = {rst_cycles};
  const uint32_t cycles0 = {cycles_mode0};
  const uint32_t cycles1 = {cycles_mode1};
  const bool do_async = {do_async_reset_after_mode0};
  const size_t in_words = {in_words};
  const size_t out_words = {out_words};
  const size_t in_stride = in_words ? in_words : 1;
  const size_t out_stride = out_words ? out_words : 1;
  const uint64_t in_masks[] = {{ {in_masks} 0ULL }};

  uint64_t rng = 0x123456789abcdef0ULL;
  std::vector<uint64_t> flat_in0(n_inst * in_stride, 0);
  for (uint32_t t = 0; t < n_inst; ++t) {{
    for (size_t w = 0; w < in_words; ++w) {{
      flat_in0[size_t(t) * in_stride + w] = splitmix64(rng) & in_masks[w];
    }}
  }}
  std::vector<uint64_t> flat_in1(size_t(cycles1) * n_inst * in_stride, 0);
  for (size_t k = 0; k < size_t(cycles1) * n_inst; ++k) {{
    for (size_t w = 0; w < in_words; ++w) {{
      flat_in1[k * in_stride + w] = splitmix64(rng) & in_masks[w];
    }}
  }}

  std::vector<uint64_t> g_out0(n_inst * out_stride, 0);
  std::vector<uint64_t> g_async(n_inst * out_stride, 0);
  std::vector<uint64_t> g_out1(size_t(cycles1) * n_inst * out_stride, 0);
  std::vector<uint32_t> g_asserts(n_inst, 0);
  run_gpu_std("{ptx}", n_inst, rst_cycles, cycles0, cycles1, do_async,
              flat_in0.data(), flat_in1.data(),
              g_out0.data(), g_async.data(), g_out1.data(), g_asserts.data());

  std::vector<{sim_name}> sims(n_inst);
  std::vector<uint32_t> c_asserts(n_inst, 0);
  for (uint32_t t = 0; t < n_inst; ++t) {{
    sims[t].neo_capture_assertions = true;
    {sim_name}::Inputs in0{{}};
    if (in_words > 0) cpu_ser::unpack_inputs(flat_in0.data() + size_t(t) * in_stride, in0);
    auto set_in = [&](const {sim_name}::Inputs& src) {{
"#,
        ptx = ptx_path.display()
    );
    for (name, _) in &ins {
        let _ = writeln!(cpu_cpp_src, "      sims[t].{name} = src.{name};");
    }
    let _ = writeln!(
        cpu_cpp_src,
        r#"    }};
    auto get_out = [&]() -> {sim_name}::Outputs {{
      {sim_name}::Outputs o{{}};
"#
    );
    for (name, _) in &outs {
        let _ = writeln!(cpu_cpp_src, "      o.{name} = sims[t].{name};");
    }
    let _ = writeln!(
        cpu_cpp_src,
        r#"      return o;
    }};

    set_in(in0);
    for (uint32_t c = 0; c < rst_cycles; ++c) {{
      {step_reset_line}
      if (sims[t].neo_assertion_failure) {{ c_asserts[t] = 1; break; }}
    }}
    if (!c_asserts[t]) {{
      if (cycles0 == 0) {{
        sims[t].eval_comb();
      }} else {{
        for (uint32_t c = 0; c < cycles0; ++c) {{
          sims[t].step_{first_clk}();
          if (sims[t].neo_assertion_failure) {{ c_asserts[t] = 1; break; }}
        }}
      }}
    }}
    if (bool(c_asserts[t]) != bool(g_asserts[t])) {{
      std::fprintf(stderr, "assert mismatch mode0 lane %u: cpu=%u gpu=%u\n", t, c_asserts[t], g_asserts[t]);
      return 1;
    }}
    if (!c_asserts[t] && out_words > 0) {{
      std::vector<uint64_t> cw(out_stride, 0);
      cpu_ser::pack_outputs(get_out(), cw.data());
      for (size_t w = 0; w < out_words; ++w) {{
        if (cw[w] != g_out0[size_t(t) * out_stride + w]) {{
          std::fprintf(stderr, "mode0 mismatch lane=%u word=%zu cpu=0x%llx gpu=0x%llx\n",
                       t, w, (unsigned long long)cw[w], (unsigned long long)g_out0[size_t(t) * out_stride + w]);
          return 1;
        }}
      }}
    }}

    if (do_async) {{
      {async_reset_line}
      if (out_words > 0) {{
        std::vector<uint64_t> cw(out_stride, 0);
        cpu_ser::pack_outputs(get_out(), cw.data());
        for (size_t w = 0; w < out_words; ++w) {{
          if (cw[w] != g_async[size_t(t) * out_stride + w]) {{
            std::fprintf(stderr, "async_reset mismatch lane=%u word=%zu cpu=0x%llx gpu=0x%llx\n",
                         t, w, (unsigned long long)cw[w], (unsigned long long)g_async[size_t(t) * out_stride + w]);
            return 1;
          }}
        }}
      }}
    }}

    for (uint32_t c = 0; c < cycles1; ++c) {{
      if (c_asserts[t]) break;
      {sim_name}::Inputs ink{{}};
      size_t idx = size_t(c) * n_inst + t;
      if (in_words > 0) cpu_ser::unpack_inputs(flat_in1.data() + idx * in_stride, ink);
      set_in(ink);
      sims[t].step_{first_clk}();
      if (sims[t].neo_assertion_failure) {{ c_asserts[t] = 1; break; }}
      if (out_words > 0) {{
        std::vector<uint64_t> cw(out_stride, 0);
        cpu_ser::pack_outputs(get_out(), cw.data());
        for (size_t w = 0; w < out_words; ++w) {{
          if (cw[w] != g_out1[idx * out_stride + w]) {{
            std::fprintf(stderr, "mode1 mismatch cycle=%u lane=%u word=%zu cpu=0x%llx gpu=0x%llx\n",
                         c, t, w, (unsigned long long)cw[w], (unsigned long long)g_out1[idx * out_stride + w]);
            return 1;
          }}
        }}
      }}
    }}
    if (bool(c_asserts[t]) != bool(g_asserts[t])) {{
      std::fprintf(stderr, "final assert mismatch lane %u: cpu=%u gpu=%u\n", t, c_asserts[t], g_asserts[t]);
      return 1;
    }}
  }}
  std::printf("OK {tag} (n=%u)\n", n_inst);
  return 0;
}}"#
    );

    let gpu_path = dir.path().join("gpu_dut.cpp");
    let cpu_path = dir.path().join("cpu_ref.cpp");
    fs::write(&gpu_path, gpu_cpp).unwrap();
    fs::write(&cpu_path, cpu_cpp_src).unwrap();
    let stdout = clang_host_compile_and_run(dir.path(), &[&gpu_path, &cpu_path], "run_test", "-O2");
    assert!(stdout.contains(&format!("OK {tag}")), "{stdout}");
    gpu_hpp
}

#[test]
fn equiv_sync_reset_divergent_128_lanes() {
    let design = elaborate_source(
        r#"
@top module SyncCounter(clk: Clock(reset: sync)) {
  input en(Dynamic(clk)): Bits(1);
  input mode(Dynamic(clk)): Int(2);
  input delta(Dynamic(clk)): Int(16);
  output count(Dynamic(clk)): Int(32);
  output acc(Dynamic(clk)): Int(16);
} {
  let d = Dynamic(clk);
  reg r_count(d): Int(32) = 7#32;
  reg r_acc(d): Int(16) = 3#16;
  assign count = r_count;
  assign acc = r_acc;
  seq clk {
    if en {
      r_count = case mode {
        0#2 => r_count + 1#32,
        1#2 => r_count + delta.zextend(32),
        2#2 => r_count ^ (delta.zextend(32) << 3#6),
        _ => r_count - 1#32,
      };
      r_acc = r_acc + delta;
    }
  }
}
"#,
    );
    run_standard_equiv("sync_cnt_fused", &design, true, 128, 3, 25, 35, false);
    run_standard_equiv("sync_cnt_nofuse", &design, false, 128, 3, 25, 35, false);
}

#[test]
fn equiv_async_reset_and_re_reset() {
    let design = elaborate_source(
        r#"
@top module AsyncFsm(clk: Clock(reset: async, active: low)) {
  input step_en(Dynamic(clk));
  input add_v(Dynamic(clk)): Int(24);
  output reg st(Dynamic(clk)): Int(24) = 0x123456#24;
  output comb_out(Dynamic(clk)): Int(24);
} {
  assign comb_out = st ^ 0xA5A5A5#24;
  seq clk {
    if step_en {
      st = (st + add_v) ^ (st >> 3#5);
    }
  }
}
"#,
    );
    run_standard_equiv("async_fsm", &design, true, 73, 2, 18, 24, true);
}

#[test]
fn equiv_wide_bitvec_ops() {
    let design = elaborate_source(
        r#"
@top module WideOps(clk: Clock(reset: sync)) {
  input op_tag(Dynamic(clk)): Bits(1);
  input a(Dynamic(clk)): Int(151);
  input b(Dynamic(clk)): Int(151);
  input sh(Dynamic(clk)): Bits(8);
  input big(Dynamic(clk)): Bits(512);
  output y151(Dynamic(clk)): Int(151);
  output y72(Dynamic(clk)): Int(72);
  output y128(Dynamic(clk)): Int(128);
  output y256(Dynamic(clk)): Bits(256);
  output y512(Dynamic(clk)): Bits(512);
  output y1024(Dynamic(clk)): Bits(1024);
  output cmp_flags(Dynamic(clk)): Bits(8);
} {
  let d = Dynamic(clk);
  reg r72(d): Int(72) = 0x123456789ABCDEF#72;
  reg r128(d): Int(128) = 0x0123456789ABCDEF0123456789ABCDEF#128;
  reg r151(d): Int(151) = 0;
  reg r256(d): Bits(256) = 0;
  reg r512(d): Bits(512) = 0;
  reg r1024(d): Bits(1024) = 0;
  reg rc(d): Bits(8) = 0;

  assign {
    y151 = r151;
    y72 = r72;
    y128 = r128;
    y256 = r256;
    y512 = r512;
    y1024 = r1024;
    cmp_flags = rc;
  }

  seq clk {
    logic sh7(d): Bits(8) = sh & 0x7F#8;
    logic sa72(d): Int(72) = a{71:0}.asInt();
    logic sb72(d): Int(72) = b{71:0}.asInt() | 1#72;
    logic sa128(d): Int(128) = a{127:0}.asInt();
    logic sb128(d): Int(128) = b{127:0}.asInt() | 3#128;
    logic safe_b151(d): Int(151) = b | 5#151;
    r72 = ((sa72 + sb72) * 13#72) - (sa72 / sb72);
    r128 = ((sa128 << sh{4:0}) ^ (sb128 >>> sh{3:0})).asInt() + (sa128 % sb128);
    r151 = if op_tag {
      ((a + b) ^ ((a >> sh7) | (b << sh{5:0}))).asInt()
    } else {
      (((a - b) + (a % safe_b151)) >>> sh{2:0}).asInt()
    };
    logic wide_sel(d): Bits(256) = big{255:0};
    logic rep256(d): Bits(256) = 128.toBits(128).repeat(2);
    r256 = case wide_sel {
      0.toBits(256) => big{255:0} ^ big{511:256},
      1.toBits(256) => a{104:0}.castTo(Bits(105)) ## b.castTo(Bits(151)),
      _ => (a{127:0}.castTo(Bits(128)) ## b{127:0}.castTo(Bits(128))) | rep256,
    };
    r512 = (r256 ## (r256 ^ big{255:0})) ^ big;
    r1024 = r512 ## big;
    rc = 1.toBits(1)
      ## a.slt(b)
      ## a.slte(b)
      ## a.sgt(b)
      ## a.sgte(b)
      ## (if a < b { 1.toBits(1) } else { 0.toBits(1) })
      ## (&r256)
      ## (^r512);
  }
}
"#,
    );
    run_standard_equiv("wide_ops_fused", &design, true, 64, 2, 16, 20, false);
    run_standard_equiv("wide_ops_nofuse", &design, false, 64, 2, 16, 20, false);
}

#[test]
fn equiv_unpacked_arrays() {
    let design = elaborate_source(
        r#"
@top module UnpackedArraysTest(clk: Clock(reset: sync)) {
  input wr_en(Dynamic(clk));
  input wr_idx(Dynamic(clk)): Int(3);
  input rd_idx(Dynamic(clk)): Int(3);
  input oh_sel(Dynamic(clk)): Bits(6);
  input val_s(Dynamic(clk)): Int(32);
  input val_w(Dynamic(clk)): Bits(160);
  output out_s(Dynamic(clk)): Int(32);
  output out_w(Dynamic(clk)): Bits(160);
  output oh_w(Dynamic(clk)): Bits(160);
} {
  let d = Dynamic(clk);
  reg scalar_arr(d): Array(Int(32), 8) = 0;
  // Non-uniform constant reset on wide >64-bit array elements (`std::array<BitVec<160>, 6>{...}` on GPU)
  reg wide_arr(d): Array(Bits(160), 6) = (
    60.toBits(160) ## 50.toBits(160) ## 40.toBits(160) ##
    30.toBits(160) ## 20.toBits(160) ## 10.toBits(160)
  ).castTo(Array(Bits(160), 6));
  assign out_s = scalar_arr.select(rd_idx);
  assign out_w = wide_arr.select(if rd_idx > 5#3 { 5#3 } else { rd_idx });
  assign oh_w =
      (if (oh_sel{0}) { wide_arr[0] } else { 0.toBits(160) })
    | (if (oh_sel{1}) { wide_arr[1] } else { 0.toBits(160) })
    | (if (oh_sel{2}) { wide_arr[2] } else { 0.toBits(160) })
    | (if (oh_sel{3}) { wide_arr[3] } else { 0.toBits(160) })
    | (if (oh_sel{4}) { wide_arr[4] } else { 0.toBits(160) })
    | (if (oh_sel{5}) { wide_arr[5] } else { 0.toBits(160) });

  seq clk {
    if wr_en {
      scalar_arr.write(wr_idx, val_s);
      if wr_idx <= 5#3 {
        wide_arr.write(wr_idx, val_w);
      }
    }
  }
}
"#,
    );
    run_standard_equiv("unpacked_arrays", &design, true, 64, 2, 16, 30, false);
}

#[test]
fn equiv_memories_exhaustive() {
    let design = elaborate_source(
        r#"
module RamD1(clk: Clock) {
  input raddr(Dynamic(clk)): Array(Bits(0), 1);
  output rdata(Dynamic(clk)): Array(Bits(16), 1);
  input waddr(Dynamic(clk)): Array(Bits(0), 1);
  input wdata(Dynamic(clk)): Array(Bits(16), 1);
  input wmask(Dynamic(clk)): Array(Bits(2), 1);
} {
  memory(clk, 1, false, 0xCAFE.toBits(16));
}

module RamD13(clk: Clock) {
  input raddr(Dynamic(clk)): Array(Bits(4), 1);
  output rdata(Dynamic(clk)): Array(Bits(32), 1);
  input waddr(Dynamic(clk)): Array(Bits(4), 2);
  input wdata(Dynamic(clk)): Array(Bits(32), 2);
  input wmask(Dynamic(clk)): Array(Bits(4), 2);
} {
  memory(clk, 13, true, 0x11223344.toBits(32));
}

module Ram(depth: UInt, bytes: UInt, reads: UInt, writes: UInt, sync_read: Bool, clk: Clock)
where depth >= 2, bytes >= 1, reads >= 1, writes >= 1 {
  input raddr(Dynamic(clk)): Array(Bits(clog2(depth)), reads);
  output rdata(Dynamic(clk)): Array(Bits(8 * bytes), reads);
  input waddr(Dynamic(clk)): Array(Bits(clog2(depth)), writes);
  input wdata(Dynamic(clk)): Array(Bits(8 * bytes), writes);
  input wmask(Dynamic(clk)): Array(Bits(bytes), writes);
} {
  memory(clk, depth, sync_read, 0);
}

@top module MemExhaustive(clk: Clock(reset: sync)) {
  input a1(Dynamic(clk)): Bits(1);
  input z0(Dynamic(clk)): Bits(0);
  input addr13(Dynamic(clk)): Bits(4);
  input waddr13(Dynamic(clk)): Bits(4);
  input we13(Dynamic(clk)): Bits(4);
  input wdata13(Dynamic(clk)): Bits(32);

  input addr_big(Dynamic(clk)): Bits(12);
  input we_big(Dynamic(clk)): Bits(16);
  input wdata_big(Dynamic(clk)): Bits(128);

  input we520(Dynamic(clk)): Bits(65);
  input wdata520(Dynamic(clk)): Bits(520);

  output r_d1(Dynamic(clk)): Bits(16);
  output r_d13(Dynamic(clk)): Bits(32);
  output r_big(Dynamic(clk)): Bits(128);
  output r_520(Dynamic(clk)): Bits(520);
} {
  // depth = 1 memory with non-zero init
  mod m_d1 = RamD1(clk);
  // depth = 13 non-pow2 sync memory with non-zero init + 2 write ports (port 1 wins overlapping bytes)
  mod m_d13 = RamD13(clk);
  // large memory (4096 x 128b = 64 KiB/instance -> large_mems section of WarpTile)
  mod m_big = Ram(4096, 16, 1, 1, true, clk);
  // > 64 byte enables (520 bits -> 65 byte-mask lanes)
  mod m_520 = Ram(4, 65, 1, 1, false, clk);

  comb {
    m_d1.raddr[0] = z0;
    m_d1.waddr[0] = z0;
    m_d1.wdata[0] = wdata13{15:0};
    m_d1.wmask[0] = if a1 { "11" } else { "00" };

    m_d13.raddr[0] = addr13;
    m_d13.waddr[0] = waddr13;
    m_d13.wdata[0] = wdata13;
    m_d13.wmask[0] = we13;
    m_d13.waddr[1] = waddr13;
    m_d13.wdata[1] = ~wdata13;
    m_d13.wmask[1] = we13 & "0101";

    m_big.raddr[0] = addr_big;
    m_big.waddr[0] = addr_big;
    m_big.wdata[0] = wdata_big;
    m_big.wmask[0] = we_big;

    m_520.raddr[0] = addr13{1:0};
    m_520.waddr[0] = waddr13{1:0};
    m_520.wdata[0] = wdata520;
    m_520.wmask[0] = we520;
  }

  assign r_d1 = m_d1.rdata[0];
  assign r_d13 = m_d13.rdata[0];
  assign r_big = m_big.rdata[0];
  assign r_520 = m_520.rdata[0];
}
"#,
    );
    // N = 41 (not multiple of 32) so partial warp + large SRAM coalescing are both tested!
    run_standard_equiv("memories", &design, true, 41, 2, 15, 25, false);
}

#[test]
fn equiv_open_loop_vectorized_soa_and_aos() {
    let pipe16_src = r#"
module MixStage0(t: Timing) {
  input en(t): Bits(1);
  input a(t): Int(32);
  input b(t): Int(32);
  output reg oa(t + 1): Int(32);
  output reg ob(t + 1): Int(32);
} {
  seq t.clock {
    oa = if en { (a + b) ^ ((a << 3#5) | (a >> 29#5)) } else { 0#32 };
    ob = (b ^ (a >> 5#5)) + 1#32;
  }
}

module MixStage(k: UInt, t: Timing)
where k < 64 {
  input a(t): Int(32);
  input b(t): Int(32);
  output reg oa(t + 1): Int(32);
  output reg ob(t + 1): Int(32);
} {
  seq t.clock {
    logic c(t): Int(32) = ((k * 0x9e3779b9 + 0x1234567) % 0x100000000).toInt(32);
    oa = (a + b + c) ^ ((a << 3#5) | (a >> 29#5));
    ob = (b ^ (a >> 5#5)) + (k + 1).toInt(32);
  }
}

@top module Pipe16(t: Timing) {
  input en(t): Bits(1);
  input a(t): Int(32);
  input b(t): Int(32);
  output y(t + 16): Int(32);
} {
  mod s0 = MixStage0(t);     mod s1 = MixStage(1, t + 1);
  mod s2 = MixStage(2, t + 2); mod s3 = MixStage(3, t + 3);
  mod s4 = MixStage(4, t + 4); mod s5 = MixStage(5, t + 5);
  mod s6 = MixStage(6, t + 6); mod s7 = MixStage(7, t + 7);
  mod s8 = MixStage(8, t + 8); mod s9 = MixStage(9, t + 9);
  mod s10 = MixStage(10, t + 10); mod s11 = MixStage(11, t + 11);
  mod s12 = MixStage(12, t + 12); mod s13 = MixStage(13, t + 13);
  mod s14 = MixStage(14, t + 14); mod s15 = MixStage(15, t + 15);
  assign {
    s0.en = en; s0.a = a; s0.b = b;
    s1.a = s0.oa; s1.b = s0.ob;
    s2.a = s1.oa; s2.b = s1.ob;
    s3.a = s2.oa; s3.b = s2.ob;
    s4.a = s3.oa; s4.b = s3.ob;
    s5.a = s4.oa; s5.b = s4.ob;
    s6.a = s5.oa; s6.b = s5.ob;
    s7.a = s6.oa; s7.b = s6.ob;
    s8.a = s7.oa; s8.b = s7.ob;
    s9.a = s8.oa; s9.b = s8.ob;
    s10.a = s9.oa; s10.b = s9.ob;
    s11.a = s10.oa; s11.b = s10.ob;
    s12.a = s11.oa; s12.b = s11.ob;
    s13.a = s12.oa; s13.b = s12.ob;
    s14.a = s13.oa; s14.b = s13.ob;
    s15.a = s14.oa; s15.b = s14.ob;
    y = s15.oa ^ s15.ob;
  }
}
"#;

    let wide_pipe16_src = r#"
module WideStage(k: UInt, t: Timing)
where k < 64 {
  input x(t): Int(256);
  output reg y(t + 1): Int(256);
} {
  seq t.clock {
    y = x + (0x9e3779b9.toInt(256) ^ (k + 1).toInt(256));
  }
}

@top module WidePipe16(t: Timing) {
  input a(t): Int(256);
  input b(t): Int(256);
  output y(t + 16): Int(256);
} {
  mod s0 = WideStage(0, t);   mod s1 = WideStage(1, t + 1);
  mod s2 = WideStage(2, t + 2); mod s3 = WideStage(3, t + 3);
  mod s4 = WideStage(4, t + 4); mod s5 = WideStage(5, t + 5);
  mod s6 = WideStage(6, t + 6); mod s7 = WideStage(7, t + 7);
  mod s8 = WideStage(8, t + 8); mod s9 = WideStage(9, t + 9);
  mod s10 = WideStage(10, t + 10); mod s11 = WideStage(11, t + 11);
  mod s12 = WideStage(12, t + 12); mod s13 = WideStage(13, t + 13);
  mod s14 = WideStage(14, t + 14); mod s15 = WideStage(15, t + 15);
  assign {
    s0.x = a ^ b;
    s1.x = s0.y; s2.x = s1.y; s3.x = s2.y; s4.x = s3.y;
    s5.x = s4.y; s6.x = s5.y; s7.x = s6.y; s8.x = s7.y;
    s9.x = s8.y; s10.x = s9.y; s11.x = s10.y; s12.x = s11.y;
    s13.x = s12.y; s14.x = s13.y; s15.x = s14.y;
    y = s15.y;
  }
}
"#;

    let invalid_guard_src = r#"
module OptMixStage(k: UInt, t: Timing)
where k < 64 {
  input req(t): Option(Int(32));
  output reg resp(t + 1): Option(Int(32));
} {
  seq t.clock {
    logic c(t): Int(32) = ((k * 0x9e3779b9 + 0x1234567) % 0x100000000).toInt(32);
    resp = match req {
      Valid(x) => .Valid(((x + c) ^ ((x << 5#5) | (x >> 27#5))) + (x << 2#5)),
      Invalid => .Invalid,
    };
  }
}

@top module OptPipe16(t: Timing) {
  input req(t): Option(Int(32));
  output resp(t + 16): Option(Int(32));
} {
  mod s0 = OptMixStage(0, t); mod s1 = OptMixStage(1, t + 1);
  mod s2 = OptMixStage(2, t + 2); mod s3 = OptMixStage(3, t + 3);
  mod s4 = OptMixStage(4, t + 4); mod s5 = OptMixStage(5, t + 5);
  mod s6 = OptMixStage(6, t + 6); mod s7 = OptMixStage(7, t + 7);
  mod s8 = OptMixStage(8, t + 8); mod s9 = OptMixStage(9, t + 9);
  mod s10 = OptMixStage(10, t + 10); mod s11 = OptMixStage(11, t + 11);
  mod s12 = OptMixStage(12, t + 12); mod s13 = OptMixStage(13, t + 13);
  mod s14 = OptMixStage(14, t + 14); mod s15 = OptMixStage(15, t + 15);
  assign {
    s0.req = req;
    s1.req = s0.resp; s2.req = s1.resp; s3.req = s2.resp; s4.req = s3.resp;
    s5.req = s4.resp; s6.req = s5.resp; s7.req = s6.resp; s8.req = s7.resp;
    s9.req = s8.resp; s10.req = s9.resp; s11.req = s10.resp; s12.req = s11.resp;
    s13.req = s12.resp; s14.req = s13.resp; s15.req = s14.resp;
    resp = s15.resp;
  }
}
"#;

    for (tag, src, expect_invalid_guard) in [
        ("pipe16", pipe16_src, false),
        ("wide_pipe16", wide_pipe16_src, false),
        ("opt_invalid_guard16", invalid_guard_src, true),
    ] {
        let design = elaborate_source(src);
        let flat = flatten_design(&design).expect("flatten");
        let dir = TempDir::new(&format!("open_loop_{tag}"));
        let sim_name = format!("{}Sim", flat.top_name);
        let gpu_name = format!("{}GpuSim", flat.top_name);
        let (cpu_cpp, cpu_rep) = emit_sim_with_report(
            &design,
            &SimOptions {
                fuse_pipelines: true,
                class_name: Some(sim_name.clone()),
                enable_trace: false,
                ..SimOptions::default()
            },
        )
        .unwrap();
        let (gpu_hpp, gpu_rep) = emit_gpu_sim_with_report(
            &design,
            &GpuSimOptions {
                fuse_pipelines: true,
                class_name: Some(gpu_name.clone()),
                ..GpuSimOptions::default()
            },
        )
        .unwrap();
        assert!(
            matches!(
                cpu_rep.batch_strategies[0].1,
                BatchStrategy::OpenLoopVectorized { .. }
            ),
            "{tag}: expected CPU OpenLoopVectorized, got {:?}",
            cpu_rep.batch_strategies
        );
        if expect_invalid_guard {
            assert_eq!(cpu_rep.invalid_guarded_islands, 1);
            assert_eq!(gpu_rep.sim.invalid_guarded_islands, 1);
        }
        assert!(
            gpu_rep.open_loop_gpu_eligible,
            "{tag}: expected GPU open-loop eligible"
        );

        let depth = match cpu_rep.batch_strategies[0].1 {
            BatchStrategy::OpenLoopVectorized { depth, .. } => depth,
            _ => unreachable!(),
        };

        fs::write(dir.path().join("design.sim.hpp"), &cpu_cpp).unwrap();
        fs::write(dir.path().join("design.gpu.hpp"), &gpu_hpp).unwrap();
        let ptx_driver = dir.path().join("ptx_unit.cpp");
        fs::write(&ptx_driver, "#include \"design.gpu.hpp\"\n").unwrap();
        let ptx_path = dir.path().join("design.ptx");
        clang_ptx_compile(dir.path(), &ptx_driver, &ptx_path, "-O3");

        let ins = data_inputs(&flat);
        let outs = data_outputs(&flat);
        let in_words = port_words(&ins);
        let out_words = port_words(&outs);
        let cname = sanitize_ident_cpp(&flat.clocks[0].name);

        let mut in_masks = String::new();
        for (_, w) in &ins {
            let full_w = *w as usize / 64;
            let rem = *w % 64;
            for _ in 0..full_w {
                let _ = write!(in_masks, "0xFFFFFFFFFFFFFFFFULL, ");
            }
            if rem > 0 {
                let _ = write!(in_masks, "0x{:X}ULL, ", (1u64 << rem) - 1);
            }
        }

        let mut soa_alloc_in = String::new();
        let mut soa_alloc_out = String::new();
        let mut soa_upload_in = String::new();
        let mut soa_download_out = String::new();
        let mut soa_arg_ptrs = String::new();
        let mut soa_in_arg_ptrs = String::new();
        let mut soa_out_arg_ptrs = String::new();
        let mut soa_args_small = vec!["&p_tile0".to_string()];
        let mut soa_args_drain = vec!["&p_tile0".to_string()];
        let mut soa_args_map = Vec::new();
        let mut soa_args_refill = vec!["&p_tile0".to_string()];

        for (pname, width) in &ins {
            let ty = format!("neo_sim::storage_t<{width}>");
            let _ = writeln!(soa_alloc_in, "  std::vector<{ty}> h_in_{pname}(n_max);");
            let _ = writeln!(
                soa_alloc_in,
                "  neo_gpu::DeviceBuffer d_in_{pname}; d_in_{pname}.alloc(&drv, n_max * sizeof({ty}));"
            );
            let _ = writeln!(
                soa_upload_in,
                "    for (size_t i = 0; i < bn; ++i) h_in_{pname}[i] = h_aos_in[i].{pname};"
            );
            let _ = writeln!(
                soa_upload_in,
                "    d_in_{pname}.upload(h_in_{pname}.data(), bn * sizeof({ty}));"
            );
            let _ = writeln!(soa_arg_ptrs, "  uint64_t p_in_{pname} = d_in_{pname}.ptr();");
            let _ = writeln!(soa_in_arg_ptrs, "  p_in_{pname} = d_in_{pname}.ptr();");
            soa_args_small.push(format!("&p_in_{pname}"));
            soa_args_map.push(format!("&p_in_{pname}"));
            soa_args_refill.push(format!("&p_in_{pname}"));
        }
        for (pname, width) in &outs {
            let ty = format!("neo_sim::storage_t<{width}>");
            let _ = writeln!(soa_alloc_out, "  std::vector<{ty}> h_out_{pname}(n_max);");
            let _ = writeln!(
                soa_alloc_out,
                "  neo_gpu::DeviceBuffer d_out_{pname}; d_out_{pname}.alloc(&drv, n_max * sizeof({ty}));"
            );
            let _ = writeln!(soa_arg_ptrs, "  uint64_t p_out_{pname} = d_out_{pname}.ptr();");
            let _ = writeln!(soa_out_arg_ptrs, "  p_out_{pname} = d_out_{pname}.ptr();");
            let _ = writeln!(
                soa_download_out,
                "    d_out_{pname}.download(h_out_{pname}.data(), bn * sizeof({ty}));"
            );
            let _ = writeln!(
                soa_download_out,
                "    for (size_t i = 0; i < bn; ++i) h_aos_out[i].{pname} = h_out_{pname}[i];"
            );
            soa_args_small.push(format!("&p_out_{pname}"));
            soa_args_drain.push(format!("&p_out_{pname}"));
            soa_args_map.push(format!("&p_out_{pname}"));
        }
        soa_args_small.push("&bn64".to_string());
        soa_args_map.push("&main_n".to_string());
        soa_args_refill.push("&bn64".to_string());

        let mut gpu_cpp_src = emit_pack_unpack_cpp(&flat, &gpu_name, "design.gpu.hpp", true);
        let _ = writeln!(gpu_cpp_src, "#include <fstream>");
        let _ = writeln!(gpu_cpp_src, "#include <vector>");
        let _ = writeln!(
            gpu_cpp_src,
            r#"extern "C" void run_gpu_open_loop(
    const char* ptx_path,
    const uint64_t* batch_ns,
    size_t n_batches,
    const uint64_t* flat_in,
    uint64_t* flat_out_aos,
    uint64_t* flat_out_soa) {{
  neo_gpu::CudaDriver drv;
  drv.init();
  std::ifstream pf(ptx_path);
  std::string ptx((std::istreambuf_iterator<char>(pf)), {{}});
  neo_gpu::CudaModule mod;
  mod.load_ptx(&drv, ptx);

  size_t n_max = 0;
  for (size_t b = 0; b < n_batches; ++b) if (batch_ns[b] > n_max) n_max = batch_ns[b];

  void* fn_aos_small  = mod.get_function("neo_gpu_batch_open_loop_{cname}_aos_small");
  void* fn_aos_drain  = mod.get_function("neo_gpu_batch_open_loop_{cname}_aos_drain");
  void* fn_aos_map    = mod.get_function("neo_gpu_batch_open_loop_{cname}_aos_map");
  void* fn_aos_refill = mod.get_function("neo_gpu_batch_open_loop_{cname}_aos_refill");

  void* fn_soa_small  = mod.get_function("neo_gpu_batch_open_loop_{cname}_soa_small");
  void* fn_soa_drain  = mod.get_function("neo_gpu_batch_open_loop_{cname}_soa_drain");
  void* fn_soa_map    = mod.get_function("neo_gpu_batch_open_loop_{cname}_soa_map");
  void* fn_soa_refill = mod.get_function("neo_gpu_batch_open_loop_{cname}_soa_refill");

  // --- Phase A: AoS 3-phase batches + trailing scalar steps ---
  {{
    neo_gpu::{gpu_name}Runner runner(drv, mod, 1);
    runner.init();
    neo_gpu::DeviceBuffer d_in, d_out;
    d_in.alloc(&drv, n_max * sizeof({gpu_name}::Inputs));
    d_out.alloc(&drv, n_max * sizeof({gpu_name}::Outputs));
    std::vector<{gpu_name}::Inputs> h_in(n_max);
    std::vector<{gpu_name}::Outputs> h_out(n_max);
    size_t offset = 0;
    for (size_t b = 0; b < n_batches; ++b) {{
      size_t bn = batch_ns[b];
      uint64_t bn64 = bn;
      for (size_t i = 0; i < bn; ++i) gpu_ser::unpack_inputs(flat_in + (offset + i) * {in_words}, h_in[i]);
      d_in.upload(h_in.data(), bn * sizeof({gpu_name}::Inputs));
      uint64_t p_tile0 = runner.tiles.ptr();
      uint64_t p_in = d_in.ptr();
      uint64_t p_out = d_out.ptr();
      if (b + 1 == n_batches) {{
        runner.step(p_in, p_out, uint32_t(bn), 1u);
      }} else if (bn < {depth}) {{
        void* a[] = {{&p_tile0, &p_in, &p_out, &bn64}};
        drv.launch(fn_aos_small, 1, 1, 1, 1, 1, 1, 0, nullptr, a);
      }} else {{
        void* a_drain[] = {{&p_tile0, &p_out}};
        drv.launch(fn_aos_drain, 1, 1, 1, 64, 1, 1, 0, nullptr, a_drain);
        uint64_t main_n = bn - {depth} + 1;
        void* a_map[] = {{&p_in, &p_out, &main_n}};
        drv.launch(fn_aos_map, uint32_t((main_n + 127) / 128), 1, 1, 128, 1, 1, 0, nullptr, a_map);
        void* a_ref[] = {{&p_tile0, &p_in, &bn64}};
        drv.launch(fn_aos_refill, 1, 1, 1, 64, 1, 1, 0, nullptr, a_ref);
      }}
      drv.sync();
      d_out.download(h_out.data(), bn * sizeof({gpu_name}::Outputs));
      for (size_t i = 0; i < bn; ++i) gpu_ser::pack_outputs(h_out[i], flat_out_aos + (offset + i) * {out_words});
      offset += bn;
    }}
  }}

  // --- Phase B: SoA 3-phase batches + trailing scalar steps ---
  {{
    neo_gpu::{gpu_name}Runner runner(drv, mod, 1);
    runner.init();
    neo_gpu::DeviceBuffer d_aos_in, d_aos_out;
    d_aos_in.alloc(&drv, n_max * sizeof({gpu_name}::Inputs));
    d_aos_out.alloc(&drv, n_max * sizeof({gpu_name}::Outputs));
    std::vector<{gpu_name}::Inputs> h_aos_in(n_max);
    std::vector<{gpu_name}::Outputs> h_aos_out(n_max);
{soa_alloc_in}
{soa_alloc_out}
{soa_arg_ptrs}
    size_t offset = 0;
    for (size_t b = 0; b < n_batches; ++b) {{
      size_t bn = batch_ns[b];
      uint64_t bn64 = bn;
      for (size_t i = 0; i < bn; ++i) gpu_ser::unpack_inputs(flat_in + (offset + i) * {in_words}, h_aos_in[i]);
      uint64_t p_tile0 = runner.tiles.ptr();
      if (b + 1 == n_batches) {{
        d_aos_in.upload(h_aos_in.data(), bn * sizeof({gpu_name}::Inputs));
        runner.step(d_aos_in.ptr(), d_aos_out.ptr(), uint32_t(bn), 1u);
        drv.sync();
        d_aos_out.download(h_aos_out.data(), bn * sizeof({gpu_name}::Outputs));
      }} else {{
{soa_upload_in}
{soa_in_arg_ptrs}
{soa_out_arg_ptrs}
        if (bn < {depth}) {{
          void* a[] = {{ {s_small} }};
          drv.launch(fn_soa_small, 1, 1, 1, 1, 1, 1, 0, nullptr, a);
        }} else {{
          void* a_drain[] = {{ {s_drain} }};
          drv.launch(fn_soa_drain, 1, 1, 1, 64, 1, 1, 0, nullptr, a_drain);
          uint64_t main_n = bn - {depth} + 1;
          void* a_map[] = {{ {s_map} }};
          drv.launch(fn_soa_map, uint32_t((main_n + 127) / 128), 1, 1, 128, 1, 1, 0, nullptr, a_map);
          void* a_ref[] = {{ {s_refill} }};
          drv.launch(fn_soa_refill, 1, 1, 1, 64, 1, 1, 0, nullptr, a_ref);
        }}
        drv.sync();
{soa_download_out}
      }}
      for (size_t i = 0; i < bn; ++i) gpu_ser::pack_outputs(h_aos_out[i], flat_out_soa + (offset + i) * {out_words});
      offset += bn;
    }}
  }}
}}"#,
            s_small = soa_args_small.join(", "),
            s_drain = soa_args_drain.join(", "),
            s_map = soa_args_map.join(", "),
            s_refill = soa_args_refill.join(", "),
        );

        let mut cpu_cpp_src = emit_pack_unpack_cpp(&flat, &sim_name, "design.sim.hpp", false);
        let _ = writeln!(cpu_cpp_src, "#include <cstdio>");
        let _ = writeln!(cpu_cpp_src, "#include <vector>");
        let _ = writeln!(
            cpu_cpp_src,
            r#"extern "C" void run_gpu_open_loop(const char*, const uint64_t*, size_t, const uint64_t*, uint64_t*, uint64_t*);

static uint64_t splitmix64(uint64_t& state) {{
  uint64_t z = (state += 0x9e3779b97f4a7c15ULL);
  z = (z ^ (z >> 30)) * 0xbf58476d1ce4e5b9ULL;
  z = (z ^ (z >> 27)) * 0x94d049bb133111ebULL;
  return z ^ (z >> 31);
}}

int main() {{
  const uint64_t batch_ns[] = {{ 3ULL, 250ULL, 173ULL, 7ULL }};
  const size_t n_batches = 4;
  size_t total_n = 0;
  for (size_t b = 0; b < n_batches; ++b) total_n += batch_ns[b];

  const uint64_t in_masks[] = {{ {in_masks} 0ULL }};
  uint64_t rng = 0xfeedfacecafebeefULL;
  std::vector<uint64_t> flat_in(total_n * {in_words});
  for (size_t k = 0; k < total_n; ++k) {{
    for (size_t w = 0; w < {in_words}; ++w) flat_in[k * {in_words} + w] = splitmix64(rng) & in_masks[w];
  }}

  std::vector<uint64_t> g_aos(total_n * {out_words}, 0);
  std::vector<uint64_t> g_soa(total_n * {out_words}, 0);
  run_gpu_open_loop("{ptx}", batch_ns, n_batches, flat_in.data(), g_aos.data(), g_soa.data());

  {sim_name} ref;
  std::vector<{sim_name}::Inputs> c_in(total_n);
  std::vector<{sim_name}::Outputs> c_out(total_n);
  for (size_t i = 0; i < total_n; ++i) cpu_ser::unpack_inputs(flat_in.data() + i * {in_words}, c_in[i]);
  size_t off = 0;
  for (size_t b = 0; b < n_batches; ++b) {{
    size_t bn = batch_ns[b];
    ref.step_batch(c_in.data() + off, c_out.data() + off, bn);
    off += bn;
  }}
  for (size_t i = 0; i < total_n; ++i) {{
    uint64_t cw[{out_words}];
    cpu_ser::pack_outputs(c_out[i], cw);
    for (size_t w = 0; w < {out_words}; ++w) {{
      if (cw[w] != g_aos[i * {out_words} + w] || cw[w] != g_soa[i * {out_words} + w]) {{
        std::fprintf(stderr, "open_loop mismatch {tag} cycle=%zu word=%zu cpu=0x%llx aos=0x%llx soa=0x%llx\n",
                     i, w, (unsigned long long)cw[w],
                     (unsigned long long)g_aos[i * {out_words} + w],
                     (unsigned long long)g_soa[i * {out_words} + w]);
        return 1;
      }}
    }}
  }}
  std::printf("OK {tag} (depth={depth}, batches=3+250+173+7)\n");
  return 0;
}}"#,
            ptx = ptx_path.display()
        );

        let gpu_path = dir.path().join("gpu_dut.cpp");
        let cpu_path = dir.path().join("cpu_ref.cpp");
        fs::write(&gpu_path, gpu_cpp_src).unwrap();
        fs::write(&cpu_path, cpu_cpp_src).unwrap();
        let stdout =
            clang_host_compile_and_run(dir.path(), &[&gpu_path, &cpu_path], "run_ol", "-O2");
        assert!(stdout.contains(&format!("OK {tag}")), "{stdout}");
    }
}

#[test]
fn equiv_gated_island_and_hybrid() {
    let design = elaborate_source(
        r#"
@top module GatedHybrid(clk: Clock(reset: sync)) {
  input gate_en(Dynamic(clk)): Bits(1);
  input x(Dynamic(clk)): Int(32);
  input y(Dynamic(clk)): Int(32);
  output pipe_out(Dynamic(clk)): Int(32);
  output acc_out(Dynamic(clk)): Int(32);
  output wide_out(Dynamic(clk)): Bits(160);
} {
  let d = Dynamic(clk);
  reg p1(d): Int(32) = 0;
  reg p2(d): Int(32) = 0;
  reg p3(d): Int(32) = 0;
  reg p4(d): Int(32) = 0;

  reg fb0(d): Int(32) = 1#32;
  reg fb1(d): Int(32) = 2#32;
  reg fb2(d): Int(32) = 3#32;
  reg fb3(d): Int(32) = 4#32;
  reg wreg(d): Bits(160) = 0;

  assign pipe_out = p4;
  assign acc_out = fb0 ^ fb3;
  assign wide_out = wreg;

  seq clk {
    if gate_en {
      p1 = x + fb0;
      p2 = p1 ^ y;
      p3 = p2 + 0x111#32;
      p4 = p3 ^ (p3 >> 2#5);

      fb0 = fb1 + p4;
      fb1 = fb2 ^ x;
      fb2 = fb3 + y;
      fb3 = fb0 - 7#32;
      wreg = wreg{127:0} ## (fb0 ^ fb2).castTo(Bits(32));
    }
  }
}
"#,
    );
    let (_, rep) = emit_gpu_sim_with_report(&design, &GpuSimOptions::default()).unwrap();
    assert!(rep.sim.fused_islands >= 1, "expected gated fused island");
    run_standard_equiv("gated_hybrid", &design, true, 64, 2, 40, 40, false);
}

#[test]
fn equiv_multi_clock() {
    let path = repo_root().join("examples/advanced/multi_clock/multi_clock.neo");
    let design = elaborate_file(&path, None);
    let flat = flatten_design(&design).expect("flatten");
    let dir = TempDir::new("multi_clock");
    let sim_name = format!("{}Sim", flat.top_name);
    let gpu_name = format!("{}GpuSim", flat.top_name);
    let (cpu_cpp, _) = emit_sim_with_report(
        &design,
        &SimOptions {
            fuse_pipelines: true,
            class_name: Some(sim_name.clone()),
            enable_trace: false,
            ..SimOptions::default()
        },
    )
    .unwrap();
    let (gpu_hpp, _) = emit_gpu_sim_with_report(
        &design,
        &GpuSimOptions {
            fuse_pipelines: true,
            class_name: Some(gpu_name.clone()),
            ..GpuSimOptions::default()
        },
    )
    .unwrap();
    fs::write(dir.path().join("design.sim.hpp"), &cpu_cpp).unwrap();
    fs::write(dir.path().join("design.gpu.hpp"), &gpu_hpp).unwrap();
    let ptx_driver = dir.path().join("ptx_unit.cpp");
    fs::write(&ptx_driver, "#include \"design.gpu.hpp\"\n").unwrap();
    let ptx_path = dir.path().join("design.ptx");
    clang_ptx_compile(dir.path(), &ptx_driver, &ptx_path, "-O3");

    let mut gpu_src = emit_pack_unpack_cpp(&flat, &gpu_name, "design.gpu.hpp", true);
    let _ = writeln!(gpu_src, "#include <fstream>\n#include <vector>");
    let _ = writeln!(
        gpu_src,
        r#"extern "C" void run_gpu_multiclk(
    const char* ptx_path, uint32_t n_inst, uint32_t steps,
    const uint64_t* flat_in, uint64_t* flat_out) {{
  neo_gpu::CudaDriver drv;
  drv.init();
  std::ifstream pf(ptx_path);
  std::string ptx((std::istreambuf_iterator<char>(pf)), {{}});
  neo_gpu::CudaModule mod;
  mod.load_ptx(&drv, ptx);
  neo_gpu::{gpu_name}Runner runner(drv, mod, n_inst);
  runner.init();
  void* fn_a = mod.get_function("neo_gpu_step_clk_a");
  void* fn_b = mod.get_function("neo_gpu_step_clk_b");

  std::vector<{gpu_name}::Inputs> h_in(n_inst);
  std::vector<{gpu_name}::Outputs> h_out(n_inst);
  neo_gpu::DeviceBuffer d_in, d_out;
  d_in.alloc(&drv, n_inst * sizeof({gpu_name}::Inputs));
  d_out.alloc(&drv, n_inst * sizeof({gpu_name}::Outputs));
  uint64_t p_tiles = runner.tiles.ptr(), p_in = d_in.ptr(), p_out = d_out.ptr(), p_null = 0;
  uint32_t n = n_inst, one = 1, io_mode = 0;
  void* args[] = {{&p_tiles, &p_in, &p_out, &n, &one, &io_mode, &p_null}};
  for (uint32_t s = 0; s < steps; ++s) {{
    for (uint32_t t = 0; t < n_inst; ++t) {{
      gpu_ser::unpack_inputs(flat_in + (size_t(s) * n_inst + t) * gpu_ser::IN_WORDS, h_in[t]);
    }}
    d_in.upload(h_in.data(), n_inst * sizeof({gpu_name}::Inputs));
    drv.launch((s % 3 == 0) ? fn_b : fn_a, (n_inst + 127) / 128, 1, 1, 128, 1, 1, 0, nullptr, args);
    drv.sync();
    d_out.download(h_out.data(), n_inst * sizeof({gpu_name}::Outputs));
    for (uint32_t t = 0; t < n_inst; ++t) {{
      gpu_ser::pack_outputs(h_out[t], flat_out + (size_t(s) * n_inst + t) * gpu_ser::OUT_WORDS);
    }}
  }}
}}"#
    );

    let mut cpu_src = emit_pack_unpack_cpp(&flat, &sim_name, "design.sim.hpp", false);
    let _ = writeln!(cpu_src, "#include <cstdio>\n#include <vector>");
    let _ = writeln!(
        cpu_src,
        r#"extern "C" void run_gpu_multiclk(const char*, uint32_t, uint32_t, const uint64_t*, uint64_t*);
int main() {{
  const uint32_t n_inst = 64, steps = 40;
  std::vector<uint64_t> fin(size_t(steps) * n_inst * cpu_ser::IN_WORDS);
  uint64_t s = 0xabcdef0123456789ULL;
  for (size_t i = 0; i < fin.size(); ++i) {{
    s = s * 6364136223846793005ULL + 1442695040888963407ULL;
    fin[i] = s;
  }}
  for (uint32_t k = 0; k < size_t(steps) * n_inst; ++k) {{
    fin[k * cpu_ser::IN_WORDS + 0] &= 1ULL;      // en_a
    fin[k * cpu_ser::IN_WORDS + 1] &= 0xFFFFULL; // in_a
    fin[k * cpu_ser::IN_WORDS + 2] &= 1ULL;      // en_b
    fin[k * cpu_ser::IN_WORDS + 3] &= 0xFFULL;   // in_b
  }}
  std::vector<uint64_t> gout(size_t(steps) * n_inst * cpu_ser::OUT_WORDS, 0);
  run_gpu_multiclk("{ptx}", n_inst, steps, fin.data(), gout.data());

  std::vector<{sim_name}> sims(n_inst);
  for (uint32_t st = 0; st < steps; ++st) {{
    for (uint32_t t = 0; t < n_inst; ++t) {{
      {sim_name}::Inputs ink{{}};
      cpu_ser::unpack_inputs(fin.data() + (size_t(st) * n_inst + t) * cpu_ser::IN_WORDS, ink);
      sims[t].en_a = ink.en_a; sims[t].in_a = ink.in_a;
      sims[t].en_b = ink.en_b; sims[t].in_b = ink.in_b;
      if (st % 3 == 0) sims[t].step_clk_b(); else sims[t].step_clk_a();
      if (sims[t].out_a != gout[(size_t(st) * n_inst + t) * 2 + 0] ||
          sims[t].out_b != gout[(size_t(st) * n_inst + t) * 2 + 1]) {{
        std::fprintf(stderr, "multi_clock mismatch st=%u t=%u\n", st, t);
        return 1;
      }}
    }}
  }}
  std::printf("OK multi_clock\n");
  return 0;
}}"#,
        ptx = ptx_path.display()
    );
    let gpu_path = dir.path().join("gpu_dut.cpp");
    let cpu_path = dir.path().join("cpu_ref.cpp");
    fs::write(&gpu_path, gpu_src).unwrap();
    fs::write(&cpu_path, cpu_src).unwrap();
    let stdout = clang_host_compile_and_run(dir.path(), &[&gpu_path, &cpu_path], "run_mc", "-O2");
    assert!(stdout.contains("OK multi_clock"), "{stdout}");
}

#[test]
fn equiv_per_lane_assertions() {
    let design = elaborate_source(
        r#"
@top module LaneAssert(clk: Clock(reset: sync)) {
  input lane_tag(Dynamic(clk)): Int(8);
  output reg count(Dynamic(clk)): Int(32) = 0;
} {
  seq clk {
    assert(count != 17#32 || lane_tag != 0xA5#8, "lane assertion triggered");
    count = count + 1#32;
  }
}
"#,
    );
    let dir = TempDir::new("per_lane_assert");
    let (cpu_cpp, _) = emit_sim_with_report(
        &design,
        &SimOptions {
            fuse_pipelines: true,
            class_name: Some("LaneAssertSim".to_string()),
            enable_trace: false,
            ..SimOptions::default()
        },
    )
    .unwrap();
    let (gpu_hpp, _) = emit_gpu_sim_with_report(
        &design,
        &GpuSimOptions {
            fuse_pipelines: true,
            class_name: Some("LaneAssertGpuSim".to_string()),
            ..GpuSimOptions::default()
        },
    )
    .unwrap();
    fs::write(dir.path().join("design.sim.hpp"), &cpu_cpp).unwrap();
    fs::write(dir.path().join("design.gpu.hpp"), &gpu_hpp).unwrap();
    let ptx_driver = dir.path().join("ptx_unit.cpp");
    fs::write(&ptx_driver, "#include \"design.gpu.hpp\"\n").unwrap();
    let ptx_path = dir.path().join("design.ptx");
    clang_ptx_compile(dir.path(), &ptx_driver, &ptx_path, "-O3");

    let gpu_src = r#"
#define NEO_GPU_HOST_DRIVER
#include "design.gpu.hpp"
#include <fstream>
#include <vector>
extern "C" void run_gpu_assert(const char* ptx_path, uint32_t n_inst, uint32_t cycles,
                                   uint32_t* counts_out, uint32_t* asserts_out) {
  neo_gpu::CudaDriver drv;
  drv.init();
  std::ifstream pf(ptx_path);
  std::string ptx((std::istreambuf_iterator<char>(pf)), {});
  neo_gpu::CudaModule mod;
  mod.load_ptx(&drv, ptx);
  neo_gpu::LaneAssertGpuSimRunner runner(drv, mod, n_inst);
  runner.init();
  std::vector<LaneAssertGpuSim::Inputs> h_in(n_inst);
  for (uint32_t t = 0; t < n_inst; ++t) h_in[t].lane_tag = (t % 7u == 0u) ? 0xA5u : uint8_t(t);
  neo_gpu::DeviceBuffer d_in, d_out, d_assert;
  d_in.alloc(&drv, n_inst * sizeof(LaneAssertGpuSim::Inputs));
  d_in.upload(h_in.data(), n_inst * sizeof(LaneAssertGpuSim::Inputs));
  d_out.alloc(&drv, n_inst * sizeof(LaneAssertGpuSim::Outputs));
  d_out.zero();
  d_assert.alloc(&drv, n_inst * sizeof(uint32_t));
  d_assert.zero();
  runner.reset(d_in.ptr(), d_out.ptr(), 2u, d_assert.ptr());
  runner.step(d_in.ptr(), d_out.ptr(), cycles, 0u, d_assert.ptr());
  drv.sync();
  std::vector<LaneAssertGpuSim::Outputs> h_out(n_inst);
  d_out.download(h_out.data(), n_inst * sizeof(LaneAssertGpuSim::Outputs));
  d_assert.download(asserts_out, n_inst * sizeof(uint32_t));
  for (uint32_t t = 0; t < n_inst; ++t) counts_out[t] = h_out[t].count;
}
"#;
    let cpu_src = format!(
        r#"
#include "design.sim.hpp"
#include <cstdio>
#include <vector>
extern "C" void run_gpu_assert(const char*, uint32_t, uint32_t, uint32_t*, uint32_t*);
int main() {{
  const uint32_t n_inst = 128, cycles = 30;
  std::vector<uint32_t> g_cnt(n_inst, 0), g_as(n_inst, 0);
  run_gpu_assert("{}", n_inst, cycles, g_cnt.data(), g_as.data());
  for (uint32_t t = 0; t < n_inst; ++t) {{
    bool expect_fail = (t % 7u == 0u);
    if (bool(g_as[t]) != expect_fail) {{
      std::fprintf(stderr, "assert flag mismatch lane %u: got=%u expect=%d\n", t, g_as[t], int(expect_fail));
      return 1;
    }}
    if (!expect_fail && g_cnt[t] != cycles) {{
      std::fprintf(stderr, "non-failing lane %u count mismatch: %u vs %u\n", t, g_cnt[t], cycles);
      return 1;
    }}
  }}
  std::printf("OK per_lane_assertions\n");
  return 0;
}}
"#,
        ptx_path.display()
    );
    let gpu_path = dir.path().join("gpu_dut.cpp");
    let cpu_path = dir.path().join("cpu_ref.cpp");
    fs::write(&gpu_path, gpu_src).unwrap();
    fs::write(&cpu_path, cpu_src).unwrap();
    let stdout = clang_host_compile_and_run(dir.path(), &[&gpu_path, &cpu_path], "run_assert", "-O2");
    assert!(stdout.contains("OK per_lane_assertions"), "{stdout}");
}

#[test]
fn equiv_processor_128_lanes() {
    let path = repo_root().join("examples/advanced/processor/src/main.neo");
    let root = repo_root().join("examples/advanced/processor/src");
    let design = elaborate_file(&path, Some(&root));
    run_standard_equiv("processor_128", &design, true, 128, 3, 40, 150, false);
}

#[test]
fn equiv_boom_cached_short() {
    let Some(boom_root) = boom_neo_root() else {
        eprintln!("skipping equiv_boom_cached_short (../boom-neo not found)");
        return;
    };
    let dir = TempDir::new("boom_cached");
    let bin_path = assemble_riscv_asm(
        dir.path(),
        &boom_root,
        "bench/cache_branch.S",
        "cache_branch_short",
        200,
        "0xf6d",
    );

    let cached_src = boom_root.join("src/cached.neo");
    let cached_root = boom_root.join("src");
    let design = elaborate_file(&cached_src, Some(&cached_root));
    let (cpu_cpp, _) = emit_sim_with_report(&design, &SimOptions::default()).unwrap();
    let (gpu_hpp, _) = emit_gpu_sim_with_report(&design, &GpuSimOptions::default()).unwrap();
    fs::write(dir.path().join("BoomCached.sim.hpp"), &cpu_cpp).unwrap();
    fs::write(dir.path().join("BoomCached.gpu.hpp"), &gpu_hpp).unwrap();

    let gpu_kernel_cpp = r#"
#define NEO_GPU_NO_DEFAULT_KERNELS
#include "BoomCached.gpu.hpp"

struct Flight {
  uint8_t valid = 0;
  uint8_t write = 0;
  uint32_t addr = 0;
  uint32_t due = 0;
  uint64_t data[8]{};
};

struct BoomStats {
  uint64_t guest_result = 0;
  uint64_t cycles = 0;
  uint64_t retired = 0;
  uint64_t redirects = 0;
  uint64_t replays = 0;
  uint64_t ifills = 0;
  uint64_t dfills = 0;
  uint64_t dwb = 0;
  uint32_t status = 0;
};

NEO_GPU_HD NEO_GPU_INLINE uint64_t extract_u64(neo_sim::u128_t v, unsigned id) noexcept {
  return uint64_t(v >> (64u * id));
}

extern "C" NEO_GPU_KERNEL void run_boom_cached_bench(
    BoomCachedGpuSimWarpTile* tiles,
    uint8_t* ram_all,
    uint32_t ram_stride,
    const uint32_t* latencies,
    BoomStats* stats_out,
    uint32_t n_inst,
    uint32_t max_cycles) {
  uint32_t tid = neo_gpu_global_id();
  if (tid >= n_inst) return;

  BoomCachedGpuSim sim(&tiles[tid / NEO_GPU_WARP_SIZE], tid & (NEO_GPU_WARP_SIZE - 1u));
  BoomCachedGpuSim::Inputs in{};
  in.trap_halt = 1;
  in.instruction_ready = 3;
  in.data_ready = 3;
  BoomCachedGpuSim::Outputs _discard{};
  sim.clk_rst = 1;
  sim.step_clk_reset(in, _discard);
  sim.clk_rst = 0;

  uint8_t* ram = ram_all + size_t(tid) * ram_stride;
  const uint32_t latency = latencies[tid];
  Flight inflight[2][2]{};
  BoomStats st{};
  uint32_t cycle = 0;
  bool done = false;

  sim.run_clk(in, _discard, [&](const BoomCachedGpuSim::Outputs& out, BoomCachedGpuSim::Inputs& next_in) noexcept -> bool {
    uint32_t cur_cyc = ++cycle;
    for (unsigned bus = 0; bus < 2; ++bus) {
      uint8_t ready = 0;
      uint8_t rvalid = 0;
      auto& rdata = bus ? next_in.data_refill_data : next_in.instruction_refill_data;
      for (unsigned id = 0; id < 2; ++id) {
        Flight& f = inflight[bus][id];
        if (!f.valid) {
          ready |= uint8_t(1u << id);
          continue;
        }
        if (cur_cyc >= f.due) {
          rvalid |= uint8_t(1u << id);
          if (!f.write) {
            const uint8_t* line = ram + f.addr;
            for (unsigned w = 0; w < 8; ++w) {
              uint64_t val = 0;
              for (unsigned b = 0; b < 8; ++b) val |= uint64_t(line[w * 8 + b]) << (8u * b);
              rdata.set_word64(id * 8 + w, val);
            }
          }
        }
      }
      if (bus) { next_in.data_ready = ready; next_in.data_refill_valid = rvalid; }
      else     { next_in.instruction_ready = ready; next_in.instruction_refill_valid = rvalid; }
    }

    if (out.trap) { st.status = 4; return false; }

    for (unsigned bus = 0; bus < 2; ++bus) {
      uint8_t ready = bus ? next_in.data_ready : next_in.instruction_ready;
      uint8_t rvalid = bus ? next_in.data_refill_valid : next_in.instruction_refill_valid;
      uint8_t rready = bus ? out.data_refill_ready : out.instruction_refill_ready;
      uint8_t valid = bus ? out.data_valid : out.instruction_valid;
      uint8_t writing = bus ? out.data_write : out.instruction_write;
      neo_sim::u128_t addrs = bus ? out.data_addr : out.instruction_addr;
      const auto& data = bus ? out.data_data : out.instruction_data;
      for (unsigned id = 0; id < 2; ++id) {
        uint8_t mask = uint8_t(1u << id);
        Flight& f = inflight[bus][id];
        if (rvalid & rready & mask) {
          if (f.write) {
            uint8_t* line = ram + f.addr;
            for (unsigned w = 0; w < 8; ++w) {
              uint64_t val = f.data[w];
              for (unsigned b = 0; b < 8; ++b) line[w * 8 + b] = uint8_t(val >> (8u * b));
            }
          }
          f.valid = 0;
        }
        if (valid & ready & mask) {
          uint64_t addr = extract_u64(addrs, id);
          if (addr >= 0x80000000ULL) addr -= 0x80000000ULL;
          if ((addr & 63u) || addr > uint64_t(ram_stride) - 64ULL) {
            st.status = 5;
            return false;
          }
          f.addr = uint32_t(addr);
          f.write = (writing & mask) != 0;
          f.valid = 1;
          f.due = cur_cyc + latency;
          if (f.write) {
            ++st.dwb;
            for (unsigned w = 0; w < 8; ++w) f.data[w] = data.word64(id * 8 + w);
          } else {
            if (bus) ++st.dfills; else ++st.ifills;
          }
        }
      }
    }

    st.redirects += bool(out.redirect);
    st.replays += bool(out.memory_replay);
    if (out.commit) {
      ++st.retired;
      if (out.commit_rd == 11) st.guest_result = out.commit_data;
      if (out.commit_insn == 0x00b53023u) {
        st.cycles = cur_cyc;
        done = true;
        return false;
      }
    }
    return true;
  }, max_cycles);

  if (!done && st.status == 0) st.status = 7;
  stats_out[tid] = st;
}
"#;

    let kernel_path = dir.path().join("boom_cached_kern.cpp");
    let ptx_path = dir.path().join("boom_cached.ptx");
    fs::write(&kernel_path, gpu_kernel_cpp).unwrap();
    clang_ptx_compile(dir.path(), &kernel_path, &ptx_path, "-O3");

    let gpu_host = r#"
#define NEO_GPU_HOST_DRIVER
#include "BoomCached.gpu.hpp"
#include <cstdio>
#include <cstring>
#include <fstream>
#include <vector>

struct BoomStats {
  uint64_t guest_result, cycles, retired, redirects, replays, ifills, dfills, dwb;
  uint32_t status;
};

extern "C" void run_boom_cached_gpu(
    const char* ptx_path, const uint8_t* prog_bytes, size_t prog_len,
    uint32_t n_inst, const uint32_t* latencies, BoomStats* out_stats) {
  neo_gpu::CudaDriver drv;
  drv.init();
  std::ifstream pf(ptx_path);
  std::string ptx((std::istreambuf_iterator<char>(pf)), {});
  neo_gpu::CudaModule mod;
  mod.load_ptx(&drv, ptx);
  neo_gpu::BoomCachedGpuSimRunner runner(drv, mod, n_inst);
  runner.init();
  void* fn_bench = mod.get_function("run_boom_cached_bench");
  auto st = mod.func_stats(fn_bench);
  std::printf("BoomCached GPU stats: tile=%zuB (%.2f KiB/inst) regs=%d local=%d max_blks_128=%d\n",
              sizeof(BoomCachedGpuSimWarpTile), sizeof(BoomCachedGpuSimWarpTile) / 32768.0,
              st.num_regs, st.local_bytes, mod.max_active_blocks(fn_bench, 128));

  const uint32_t ram_stride = 0x20000u;
  std::vector<uint8_t> h_ram(size_t(n_inst) * ram_stride, 0);
  for (uint32_t t = 0; t < n_inst; ++t) {
    std::memcpy(h_ram.data() + size_t(t) * ram_stride, prog_bytes, prog_len);
  }
  neo_gpu::DeviceBuffer d_ram, d_lat, d_stats;
  d_ram.alloc(&drv, h_ram.size());
  d_ram.upload(h_ram.data(), h_ram.size());
  d_lat.alloc(&drv, n_inst * sizeof(uint32_t));
  d_lat.upload(latencies, n_inst * sizeof(uint32_t));
  d_stats.alloc(&drv, n_inst * sizeof(BoomStats));
  d_stats.zero();

  uint64_t p_tiles = runner.tiles.ptr(), p_ram = d_ram.ptr(), p_lat = d_lat.ptr(), p_st = d_stats.ptr();
  uint32_t max_cyc = 2000000u;
  uint32_t rs = ram_stride, n = n_inst;
  void* args[] = {&p_tiles, &p_ram, &rs, &p_lat, &p_st, &n, &max_cyc};
  drv.launch(fn_bench, (n_inst + 127) / 128, 1, 1, 128, 1, 1, 0, nullptr, args);
  drv.sync();
  d_stats.download(out_stats, n_inst * sizeof(BoomStats));
}
"#;

    let cpu_main = format!(
        r#"
#include "BoomCached.sim.hpp"
#include <array>
#include <cstdio>
#include <cstring>
#include <fstream>
#include <map>
#include <vector>

struct BoomStats {{
  uint64_t guest_result, cycles, retired, redirects, replays, ifills, dfills, dwb;
  uint32_t status;
}};
extern "C" void run_boom_cached_gpu(const char*, const uint8_t*, size_t, uint32_t, const uint32_t*, BoomStats*);

struct Flight {{ bool valid=false, write=false; uint64_t addr=0, due=0; std::array<uint64_t,8> data{{}}; }};
static BoomStats run_cpu_one(const std::vector<uint8_t>& prog, uint32_t latency) {{
  std::vector<uint8_t> ram(0x20000, 0);
  std::memcpy(ram.data(), prog.data(), prog.size());
  BoomCachedSim core;
  core.trap_halt = 1;
  core.instruction_ready = 3;
  core.data_ready = 3;
  core.step_reset();
  std::array<std::array<Flight, 2>, 2> inflight{{}};
  BoomStats st{{}};
  uint64_t cycle = 0;
  bool finished = false;
  core.run([&](const BoomCachedSim::Outputs& out, BoomCachedSim::Inputs& in) -> bool {{
    ++cycle;
    for (unsigned bus = 0; bus < 2; ++bus) {{
      auto& ready = bus ? in.data_ready : in.instruction_ready;
      auto& rvalid = bus ? in.data_refill_valid : in.instruction_refill_valid;
      auto& rdata = bus ? in.data_refill_data : in.instruction_refill_data;
      ready = 0; rvalid = 0;
      for (unsigned id = 0; id < 2; ++id) {{
        Flight& f = inflight[bus][id];
        if (!f.valid) {{ ready |= 1u << id; continue; }}
        if (cycle >= f.due) {{
          rvalid |= 1u << id;
          if (!f.write) {{
            for (unsigned w = 0; w < 8; ++w) std::memcpy(&rdata.w[id * 8 + w], &ram[f.addr + w * 8], 8);
          }}
        }}
      }}
    }}
    if (out.trap) {{ st.status = 4; return false; }}
    for (unsigned bus = 0; bus < 2; ++bus) {{
      unsigned ready = bus ? in.data_ready : in.instruction_ready;
      unsigned rvalid = bus ? in.data_refill_valid : in.instruction_refill_valid;
      unsigned rready = bus ? out.data_refill_ready : out.instruction_refill_ready;
      unsigned valid = bus ? out.data_valid : out.instruction_valid;
      unsigned writing = bus ? out.data_write : out.instruction_write;
      neo_sim::u128_t addrs = bus ? out.data_addr : out.instruction_addr;
      const auto& data = bus ? out.data_data : out.instruction_data;
      for (unsigned id = 0; id < 2; ++id) {{
        unsigned mask = 1u << id;
        Flight& f = inflight[bus][id];
        if (rvalid & rready & mask) {{
          if (f.write) for (unsigned w = 0; w < 8; ++w) std::memcpy(&ram[f.addr + w * 8], &f.data[w], 8);
          f.valid = false;
        }}
        if (valid & ready & mask) {{
          uint64_t addr = uint64_t(addrs >> (64 * id));
          if (addr >= 0x80000000ULL) addr -= 0x80000000ULL;
          f.addr = addr; f.write = bool(writing & mask); f.valid = true; f.due = cycle + latency;
          if (f.write) {{ ++st.dwb; for (unsigned w = 0; w < 8; ++w) f.data[w] = data.w[id * 8 + w]; }}
          else {{ if (bus) ++st.dfills; else ++st.ifills; }}
        }}
      }}
    }}
    st.redirects += bool(out.redirect);
    st.replays += bool(out.memory_replay);
    if (out.commit) {{
      ++st.retired;
      if (out.commit_rd == 11) st.guest_result = out.commit_data;
      if (out.commit_insn == 0x00b53023u) {{ st.cycles = cycle; finished = true; return false; }}
    }}
    return true;
  }}, 2000000);
  if (!finished && st.status == 0) st.status = 7;
  return st;
}}

int main() {{
  std::ifstream bf("{}", std::ios::binary);
  std::vector<uint8_t> prog((std::istreambuf_iterator<char>(bf)), {{}});

  const uint32_t n_lock = 64, n_div = 64;
  std::vector<uint32_t> lats_lock(n_lock, 16), lats_div(n_div);
  std::map<uint32_t, BoomStats> cpu_ref;
  cpu_ref[16] = run_cpu_one(prog, 16);
  for (uint32_t t = 0; t < n_div; ++t) {{
    lats_div[t] = 8u + (t % 25u);
    if (!cpu_ref.count(lats_div[t])) cpu_ref[lats_div[t]] = run_cpu_one(prog, lats_div[t]);
  }}

  std::vector<BoomStats> g_lock(n_lock), g_div(n_div);
  run_boom_cached_gpu("{}", prog.data(), prog.size(), n_lock, lats_lock.data(), g_lock.data());
  run_boom_cached_gpu("{}", prog.data(), prog.size(), n_div, lats_div.data(), g_div.data());

  auto cmp = [&](const char* kind, uint32_t t, const BoomStats& g, const BoomStats& c) -> bool {{
    if (g.status != 0 || c.status != 0 || g.guest_result != 1 ||
        g.guest_result != c.guest_result || g.cycles != c.cycles || g.retired != c.retired ||
        g.redirects != c.redirects || g.replays != c.replays ||
        g.ifills != c.ifills || g.dfills != c.dfills || g.dwb != c.dwb) {{
      std::fprintf(stderr, "BoomCached %s mismatch lane=%u status=(%u,%u) res=(%llu,%llu) cyc=(%llu,%llu) ret=(%llu,%llu) redir=(%llu,%llu)\n",
                   kind, t, g.status, c.status, (unsigned long long)g.guest_result, (unsigned long long)c.guest_result,
                   (unsigned long long)g.cycles, (unsigned long long)c.cycles,
                   (unsigned long long)g.retired, (unsigned long long)c.retired,
                   (unsigned long long)g.redirects, (unsigned long long)c.redirects);
      return false;
    }}
    return true;
  }};
  for (uint32_t t = 0; t < n_lock; ++t) if (!cmp("lockstep", t, g_lock[t], cpu_ref[16])) return 1;
  for (uint32_t t = 0; t < n_div; ++t) if (!cmp("divergent", t, g_div[t], cpu_ref[lats_div[t]])) return 1;
  std::printf("OK BoomCached (cycles=%llu, retired=%llu, 64 lockstep + 64 divergent)\n",
              (unsigned long long)cpu_ref[16].cycles, (unsigned long long)cpu_ref[16].retired);
  return 0;
}}
"#,
        bin_path.display(),
        ptx_path.display(),
        ptx_path.display()
    );

    let gpu_path = dir.path().join("gpu_host.cpp");
    let cpu_path = dir.path().join("cpu_main.cpp");
    fs::write(&gpu_path, gpu_host).unwrap();
    fs::write(&cpu_path, cpu_main).unwrap();
    let stdout =
        clang_host_compile_and_run(dir.path(), &[&gpu_path, &cpu_path], "run_boom_cached", "-O2");
    eprintln!("{stdout}");
    assert!(stdout.contains("OK BoomCached"), "{stdout}");
    assert!(stdout.contains("cycles=98734, retired=52216"), "{stdout}");
}

#[test]
fn equiv_boom_soc_short() {
    let Some(boom_root) = boom_neo_root() else {
        eprintln!("skipping equiv_boom_soc_short (../boom-neo not found)");
        return;
    };
    let dir = TempDir::new("boom_soc");
    let cb_bin = assemble_riscv_asm(
        dir.path(),
        &boom_root,
        "bench/cache_branch.S",
        "cache_branch_short",
        200,
        "0xf6d",
    );
    let sio_bin = assemble_riscv_asm(
        dir.path(),
        &boom_root,
        "bench/soc_io.S",
        "soc_io_short",
        40,
        "0x127225ec",
    );

    let soc_src = boom_root.join("src/soc.neo");
    let soc_root = boom_root.join("src");
    let design = elaborate_file(&soc_src, Some(&soc_root));
    let (cpu_cpp, _) = emit_sim_with_report(&design, &SimOptions::default()).unwrap();
    let (gpu_hpp, _) = emit_gpu_sim_with_report(&design, &GpuSimOptions::default()).unwrap();
    fs::write(dir.path().join("BoomSoc.sim.hpp"), &cpu_cpp).unwrap();
    fs::write(dir.path().join("BoomSoc.gpu.hpp"), &gpu_hpp).unwrap();

    let gpu_kernel_cpp = r#"
#define NEO_GPU_NO_DEFAULT_KERNELS
#include "BoomSoc.gpu.hpp"

struct AxiReadTx {
  bool active = false;
  uint64_t addr = 0;
  uint8_t id = 0, len = 0, beat = 0;
  uint32_t ready_at = 0;
};
struct AxiWriteTx {
  bool aw_seen = false;
  uint64_t addr = 0;
  uint8_t id = 0, len = 0, beat = 0;
  bool b_pending = false;
  uint32_t b_ready_at = 0;
};
struct SocStats {
  uint64_t guest_result = 0;
  uint64_t cycles = 0;
  uint64_t retired = 0;
  uint64_t redirects = 0;
  uint64_t replays = 0;
  uint64_t axi_reads = 0;
  uint64_t axi_writes = 0;
  uint64_t wfi_cycles = 0;
  uint64_t uart_bytes = 0;
  uint64_t uart_hash = 0xcbf29ce484222325ULL;
  uint32_t status = 0;
};

extern "C" NEO_GPU_KERNEL void run_boom_soc_bench(
    BoomSocGpuSimWarpTile* tiles,
    uint8_t* dram_all,
    uint32_t dram_stride,
    const uint32_t* latencies,
    SocStats* stats_out,
    uint32_t n_inst,
    uint32_t max_cycles) {
  uint32_t tid = neo_gpu_global_id();
  if (tid >= n_inst) return;

  BoomSocGpuSim sim(&tiles[tid / NEO_GPU_WARP_SIZE], tid & (NEO_GPU_WARP_SIZE - 1u));
  BoomSocGpuSim::Inputs in{};
  in.uart_rxd = 1;
  in.serial_out_ready = 1;
  in.dmi_resp_ready = 1;
  BoomSocGpuSim::Outputs _discard{};
  sim.clk_rst = 1;
  sim.step_clk_reset(in, _discard);
  sim.clk_rst = 0;

  constexpr uint64_t DRAM_BASE = 0x80000000ULL;
  uint8_t* dram = dram_all + size_t(tid) * dram_stride;
  const uint32_t latency = latencies[tid];
  AxiReadTx ar_tx{};
  AxiWriteTx aw_tx{};
  SocStats st{};
  uint32_t cycle = 0;
  bool done = false;

  sim.run_clk(in, _discard, [&](const BoomSocGpuSim::Outputs& out, BoomSocGpuSim::Inputs& next_in) noexcept -> bool {
    uint32_t cur_cyc = ++cycle;
    next_in.trap_halt = 0;
    next_in.ext_irq = 0;
    next_in.uart_rxd = 1;
    next_in.serial_in_valid = 0;
    next_in.serial_in_phit = 0;
    next_in.serial_out_ready = 1;
    next_in.dmi_req_valid = 0;
    next_in.dmi_req_op = 0;
    next_in.dmi_req_addr = 0;
    next_in.dmi_req_data = 0;
    next_in.dmi_resp_ready = 1;

    next_in.mem_ar_ready = !ar_tx.active;
    next_in.mem_aw_ready = (!aw_tx.aw_seen) && (!aw_tx.b_pending);
    next_in.mem_w_ready = aw_tx.aw_seen && (!aw_tx.b_pending);

    next_in.mem_r_valid = 0;
    next_in.mem_r_data = 0;
    next_in.mem_r_id = 0;
    next_in.mem_r_resp = 0;
    next_in.mem_r_last = 0;
    if (ar_tx.active && cur_cyc >= ar_tx.ready_at) {
      uint64_t off = (ar_tx.addr - DRAM_BASE) + uint64_t(ar_tx.beat) * 8ULL;
      if (off + 8ULL > dram_stride) { st.status = 5; return false; }
      uint64_t word = 0;
      for (unsigned b = 0; b < 8; ++b) word |= uint64_t(dram[off + b]) << (8u * b);
      next_in.mem_r_valid = 1;
      next_in.mem_r_data = word;
      next_in.mem_r_id = ar_tx.id;
      next_in.mem_r_resp = 0;
      next_in.mem_r_last = (ar_tx.beat == ar_tx.len);
    }

    next_in.mem_b_valid = 0;
    next_in.mem_b_id = 0;
    next_in.mem_b_resp = 0;
    if (aw_tx.b_pending && cur_cyc >= aw_tx.b_ready_at) {
      next_in.mem_b_valid = 1;
      next_in.mem_b_id = aw_tx.id;
      next_in.mem_b_resp = 0;
    }

    if (out.trap && !out.trap_interrupt) { st.status = 4; return false; }

    if (out.mem_ar_valid && next_in.mem_ar_ready) {
      if (out.mem_ar_addr < DRAM_BASE || out.mem_ar_addr >= DRAM_BASE + dram_stride) {
        st.status = 5; return false;
      }
      ar_tx = {true, out.mem_ar_addr, uint8_t(out.mem_ar_id), uint8_t(out.mem_ar_len), 0, cur_cyc + latency};
      ++st.axi_reads;
    }
    if (next_in.mem_r_valid && out.mem_r_ready) {
      if (next_in.mem_r_last) ar_tx.active = false;
      else ++ar_tx.beat;
    }
    if (out.mem_aw_valid && next_in.mem_aw_ready) {
      if (out.mem_aw_addr < DRAM_BASE || out.mem_aw_addr >= DRAM_BASE + dram_stride) {
        st.status = 5; return false;
      }
      aw_tx.aw_seen = true;
      aw_tx.addr = out.mem_aw_addr;
      aw_tx.id = uint8_t(out.mem_aw_id);
      aw_tx.len = uint8_t(out.mem_aw_len);
      aw_tx.beat = 0;
      ++st.axi_writes;
    }
    if (out.mem_w_valid && next_in.mem_w_ready) {
      uint64_t off = (aw_tx.addr - DRAM_BASE) + uint64_t(aw_tx.beat) * 8ULL;
      if (off + 8ULL > dram_stride) { st.status = 5; return false; }
      for (unsigned b = 0; b < 8; ++b) {
        if ((out.mem_w_strb >> b) & 1u) dram[off + b] = uint8_t(out.mem_w_data >> (8u * b));
      }
      if (out.mem_w_last) {
        aw_tx.aw_seen = false;
        aw_tx.b_pending = true;
        aw_tx.b_ready_at = cur_cyc + latency;
      } else {
        ++aw_tx.beat;
      }
    }
    if (next_in.mem_b_valid && out.mem_b_ready) {
      aw_tx.b_pending = false;
    }

    st.redirects += bool(out.redirect);
    st.replays += bool(out.memory_replay);
    st.wfi_cycles += bool(out.wfi_waiting);
    if (out.uart_tx_valid) {
      ++st.uart_bytes;
      st.uart_hash = (st.uart_hash ^ uint64_t(out.uart_tx_byte)) * 0x100000001b3ULL;
    }
    if (out.commit) {
      ++st.retired;
      if (out.commit_rd == 11) st.guest_result = out.commit_data;
      if (out.commit_insn == 0x00b53023u) {
        st.cycles = cur_cyc;
        done = true;
        return false;
      }
    }
    return true;
  }, max_cycles);

  if (!done && st.status == 0) st.status = 7;
  stats_out[tid] = st;
}
"#;

    let kernel_path = dir.path().join("boom_soc_kern.cpp");
    let ptx_path = dir.path().join("boom_soc.ptx");
    fs::write(&kernel_path, gpu_kernel_cpp).unwrap();
    clang_ptx_compile(dir.path(), &kernel_path, &ptx_path, "-O3");

    let gpu_host = r#"
#define NEO_GPU_HOST_DRIVER
#include "BoomSoc.gpu.hpp"
#include <cstdio>
#include <cstring>
#include <fstream>
#include <vector>

struct SocStats {
  uint64_t guest_result, cycles, retired, redirects, replays, axi_reads, axi_writes, wfi_cycles, uart_bytes, uart_hash;
  uint32_t status;
};

extern "C" void run_boom_soc_gpu(
    const char* ptx_path, const uint8_t* prog_bytes, size_t prog_len,
    uint32_t n_inst, const uint32_t* latencies, SocStats* out_stats) {
  neo_gpu::CudaDriver drv;
  drv.init();
  std::ifstream pf(ptx_path);
  std::string ptx((std::istreambuf_iterator<char>(pf)), {});
  neo_gpu::CudaModule mod;
  mod.load_ptx(&drv, ptx);
  neo_gpu::BoomSocGpuSimRunner runner(drv, mod, n_inst);
  runner.init();
  void* fn_bench = mod.get_function("run_boom_soc_bench");
  auto st = mod.func_stats(fn_bench);
  std::printf("BoomSoc GPU stats: tile=%zuB (%.2f KiB/inst) regs=%d local=%d max_blks_128=%d\n",
              sizeof(BoomSocGpuSimWarpTile), sizeof(BoomSocGpuSimWarpTile) / 32768.0,
              st.num_regs, st.local_bytes, mod.max_active_blocks(fn_bench, 128));

  const uint32_t dram_stride = 0x20000u;
  std::vector<uint8_t> h_dram(size_t(n_inst) * dram_stride, 0);
  for (uint32_t t = 0; t < n_inst; ++t) {
    std::memcpy(h_dram.data() + size_t(t) * dram_stride, prog_bytes, prog_len);
  }
  neo_gpu::DeviceBuffer d_dram, d_lat, d_stats;
  d_dram.alloc(&drv, h_dram.size());
  d_dram.upload(h_dram.data(), h_dram.size());
  d_lat.alloc(&drv, n_inst * sizeof(uint32_t));
  d_lat.upload(latencies, n_inst * sizeof(uint32_t));
  d_stats.alloc(&drv, n_inst * sizeof(SocStats));
  d_stats.zero();

  uint64_t p_tiles = runner.tiles.ptr(), p_dram = d_dram.ptr(), p_lat = d_lat.ptr(), p_st = d_stats.ptr();
  uint32_t max_cyc = 2000000u;
  uint32_t ds = dram_stride, n = n_inst;
  void* args[] = {&p_tiles, &p_dram, &ds, &p_lat, &p_st, &n, &max_cyc};
  drv.launch(fn_bench, (n_inst + 127) / 128, 1, 1, 128, 1, 1, 0, nullptr, args);
  drv.sync();
  d_stats.download(out_stats, n_inst * sizeof(SocStats));
}
"#;

    let cpu_main = format!(
        r#"
#include "BoomSoc.sim.hpp"
#include <cstdio>
#include <cstring>
#include <fstream>
#include <map>
#include <vector>

struct SocStats {{
  uint64_t guest_result, cycles, retired, redirects, replays, axi_reads, axi_writes, wfi_cycles, uart_bytes, uart_hash;
  uint32_t status;
}};
extern "C" void run_boom_soc_gpu(const char*, const uint8_t*, size_t, uint32_t, const uint32_t*, SocStats*);

struct AxiReadTx {{ bool active=false; uint64_t addr=0; uint8_t id=0, len=0, beat=0; uint64_t ready_at=0; }};
struct AxiWriteTx {{ bool aw_seen=false; uint64_t addr=0; uint8_t id=0, len=0, beat=0; bool b_pending=false; uint64_t b_ready_at=0; }};

static SocStats run_cpu_one(const std::vector<uint8_t>& prog, uint32_t latency) {{
  constexpr uint64_t DRAM_BASE = 0x80000000ULL;
  std::vector<uint8_t> dram(0x20000, 0);
  std::memcpy(dram.data(), prog.data(), prog.size());
  BoomSocSim soc;
  soc.uart_rxd = 1; soc.serial_out_ready = 1; soc.dmi_resp_ready = 1;
  soc.step_reset();
  AxiReadTx ar_tx{{}};
  AxiWriteTx aw_tx{{}};
  SocStats st{{}};
  st.uart_hash = 0xcbf29ce484222325ULL;
  uint64_t cycle = 0;
  bool finished = false;
  soc.run([&](const BoomSocSim::Outputs& out, BoomSocSim::Inputs& in) -> bool {{
    ++cycle;
    in.trap_halt = 0; in.ext_irq = 0; in.uart_rxd = 1;
    in.serial_in_valid = 0; in.serial_in_phit = 0; in.serial_out_ready = 1;
    in.dmi_req_valid = 0; in.dmi_req_op = 0; in.dmi_req_addr = 0; in.dmi_req_data = 0; in.dmi_resp_ready = 1;
    in.mem_ar_ready = !ar_tx.active;
    in.mem_aw_ready = (!aw_tx.aw_seen) && (!aw_tx.b_pending);
    in.mem_w_ready = aw_tx.aw_seen && (!aw_tx.b_pending);
    in.mem_r_valid = 0; in.mem_r_data = 0; in.mem_r_id = 0; in.mem_r_resp = 0; in.mem_r_last = 0;
    if (ar_tx.active && cycle >= ar_tx.ready_at) {{
      uint64_t off = (ar_tx.addr - DRAM_BASE) + uint64_t(ar_tx.beat) * 8ULL;
      uint64_t word = 0; std::memcpy(&word, &dram[off], 8);
      in.mem_r_valid = 1; in.mem_r_data = word; in.mem_r_id = ar_tx.id; in.mem_r_resp = 0;
      in.mem_r_last = (ar_tx.beat == ar_tx.len);
    }}
    in.mem_b_valid = 0; in.mem_b_id = 0; in.mem_b_resp = 0;
    if (aw_tx.b_pending && cycle >= aw_tx.b_ready_at) {{
      in.mem_b_valid = 1; in.mem_b_id = aw_tx.id; in.mem_b_resp = 0;
    }}
    if (out.trap && !out.trap_interrupt) {{ st.status = 4; return false; }}
    if (out.mem_ar_valid && in.mem_ar_ready) {{
      ar_tx = {{true, out.mem_ar_addr, uint8_t(out.mem_ar_id), uint8_t(out.mem_ar_len), 0, cycle + latency}};
      ++st.axi_reads;
    }}
    if (in.mem_r_valid && out.mem_r_ready) {{ if (in.mem_r_last) ar_tx.active = false; else ++ar_tx.beat; }}
    if (out.mem_aw_valid && in.mem_aw_ready) {{
      aw_tx.aw_seen = true; aw_tx.addr = out.mem_aw_addr; aw_tx.id = uint8_t(out.mem_aw_id);
      aw_tx.len = uint8_t(out.mem_aw_len); aw_tx.beat = 0; ++st.axi_writes;
    }}
    if (out.mem_w_valid && in.mem_w_ready) {{
      uint64_t off = (aw_tx.addr - DRAM_BASE) + uint64_t(aw_tx.beat) * 8ULL;
      for (unsigned b = 0; b < 8; ++b) if ((out.mem_w_strb >> b) & 1u) dram[off + b] = uint8_t(out.mem_w_data >> (8 * b));
      if (out.mem_w_last) {{ aw_tx.aw_seen = false; aw_tx.b_pending = true; aw_tx.b_ready_at = cycle + latency; }}
      else {{ ++aw_tx.beat; }}
    }}
    if (in.mem_b_valid && out.mem_b_ready) aw_tx.b_pending = false;
    st.redirects += bool(out.redirect);
    st.replays += bool(out.memory_replay);
    st.wfi_cycles += bool(out.wfi_waiting);
    if (out.uart_tx_valid) {{
      ++st.uart_bytes;
      st.uart_hash = (st.uart_hash ^ uint64_t(out.uart_tx_byte)) * 0x100000001b3ULL;
    }}
    if (out.commit) {{
      ++st.retired;
      if (out.commit_rd == 11) st.guest_result = out.commit_data;
      if (out.commit_insn == 0x00b53023u) {{ st.cycles = cycle; finished = true; return false; }}
    }}
    return true;
  }}, 2000000);
  if (!finished && st.status == 0) st.status = 7;
  return st;
}}

static bool verify_workload(const char* name, const char* bin_path, const char* ptx_path) {{
  std::ifstream bf(bin_path, std::ios::binary);
  std::vector<uint8_t> prog((std::istreambuf_iterator<char>(bf)), {{}});
  const uint32_t n_lock = 32, n_div = 32;
  std::vector<uint32_t> lats_lock(n_lock, 16), lats_div(n_div);
  std::map<uint32_t, SocStats> cpu_ref;
  cpu_ref[16] = run_cpu_one(prog, 16);
  for (uint32_t t = 0; t < n_div; ++t) {{
    lats_div[t] = 8u + (t % 17u);
    if (!cpu_ref.count(lats_div[t])) cpu_ref[lats_div[t]] = run_cpu_one(prog, lats_div[t]);
  }}
  std::vector<SocStats> g_lock(n_lock), g_div(n_div);
  run_boom_soc_gpu(ptx_path, prog.data(), prog.size(), n_lock, lats_lock.data(), g_lock.data());
  run_boom_soc_gpu(ptx_path, prog.data(), prog.size(), n_div, lats_div.data(), g_div.data());

  auto cmp = [&](const char* kind, uint32_t t, const SocStats& g, const SocStats& c) -> bool {{
    if (g.status != 0 || c.status != 0 || g.guest_result != 1 ||
        g.guest_result != c.guest_result || g.cycles != c.cycles || g.retired != c.retired ||
        g.redirects != c.redirects || g.replays != c.replays ||
        g.axi_reads != c.axi_reads || g.axi_writes != c.axi_writes ||
        g.wfi_cycles != c.wfi_cycles || g.uart_bytes != c.uart_bytes || g.uart_hash != c.uart_hash) {{
      std::fprintf(stderr, "BoomSoc %s %s mismatch lane=%u status=(%u,%u) res=(%llu,%llu) cyc=(%llu,%llu) ret=(%llu,%llu) axi=(%llu,%llu/%llu,%llu) wfi=(%llu,%llu) uart=(%llu,%llu)\n",
                   name, kind, t, g.status, c.status, (unsigned long long)g.guest_result, (unsigned long long)c.guest_result,
                   (unsigned long long)g.cycles, (unsigned long long)c.cycles,
                   (unsigned long long)g.retired, (unsigned long long)c.retired,
                   (unsigned long long)g.axi_reads, (unsigned long long)c.axi_reads,
                   (unsigned long long)g.axi_writes, (unsigned long long)c.axi_writes,
                   (unsigned long long)g.wfi_cycles, (unsigned long long)c.wfi_cycles,
                   (unsigned long long)g.uart_bytes, (unsigned long long)c.uart_bytes);
      return false;
    }}
    return true;
  }};
  for (uint32_t t = 0; t < n_lock; ++t) if (!cmp("lockstep", t, g_lock[t], cpu_ref[16])) return false;
  for (uint32_t t = 0; t < n_div; ++t) if (!cmp("divergent", t, g_div[t], cpu_ref[lats_div[t]])) return false;
  std::printf("OK BoomSoc %s (cycles=%llu, retired=%llu, wfi=%llu, uart_bytes=%llu)\n",
              name, (unsigned long long)cpu_ref[16].cycles, (unsigned long long)cpu_ref[16].retired,
              (unsigned long long)cpu_ref[16].wfi_cycles, (unsigned long long)cpu_ref[16].uart_bytes);
  return true;
}}

int main() {{
  if (!verify_workload("cache_branch_short", "{}", "{}")) return 1;
  if (!verify_workload("soc_io_short", "{}", "{}")) return 1;
  return 0;
}}
"#,
        cb_bin.display(),
        ptx_path.display(),
        sio_bin.display(),
        ptx_path.display()
    );

    let gpu_path = dir.path().join("gpu_host.cpp");
    let cpu_path = dir.path().join("cpu_main.cpp");
    fs::write(&gpu_path, gpu_host).unwrap();
    fs::write(&cpu_path, cpu_main).unwrap();
    let stdout =
        clang_host_compile_and_run(dir.path(), &[&gpu_path, &cpu_path], "run_boom_soc", "-O2");
    eprintln!("{stdout}");
    assert!(stdout.contains("OK BoomSoc cache_branch_short"), "{stdout}");
    assert!(stdout.contains("cycles=167736, retired=52221"), "{stdout}");
    assert!(stdout.contains("OK BoomSoc soc_io_short"), "{stdout}");
}

#[test]
fn equiv_warp_slot_limbs32_and_limbs64() {
    let design = elaborate_source(
        r#"
struct Packet {
  tag: Bits(17),
  payload: Bits(149),
}

@top module WarpSlotOps(clk: Clock(reset: sync)) {
  input wr_en(Dynamic(clk)): Bits(1);
  input idx2(Dynamic(clk)): Int(2);
  input idx3(Dynamic(clk)): Int(3);
  input idx10(Dynamic(clk)): Int(4);
  input oh4(Dynamic(clk)): Bits(4);
  input oh4_raw(Dynamic(clk)): Bits(4);
  input in29(Dynamic(clk)): Bits(29);
  input in48(Dynamic(clk)): Bits(48);
  input in150(Dynamic(clk)): Bits(150);
  input in200(Dynamic(clk)): Bits(200);
  input in_pkt(Dynamic(clk)): Packet;

  output out_slice_static(Dynamic(clk)): Bits(83);
  output out_sel4_wide(Dynamic(clk)): Bits(150);
  output out_sel8_u48(Dynamic(clk)): Bits(48);
  output out_sel10_dyn(Dynamic(clk)): Bits(29);
  output out_oh_guar(Dynamic(clk)): Bits(150);
  output out_oh_raw(Dynamic(clk)): Bits(150);
  output out_unp_part(Dynamic(clk)): Bits(73);
  output out_packed_ip(Dynamic(clk)): Bits(200);
} {
  let d = Dynamic(clk);

  // Packed wide registers (> 128b) so WarpWideSlot limb-targeted reads/writes trigger directly.
  reg r_wide_ip(d): Bits(200) = 0;
  reg r_sel4(d): Array(Bits(150), 4) = 0;
  reg r_sel8(d): Array(Bits(48), 8) = 0;
  reg r_sel10(d): Array(Bits(29), 10) = 0;

  // Unpacked wide array (`Array(Packet, 6)`) where sub-field selection calls `WarpArrViewWide::select_array` with SubW < ElemW.
  reg r_unp(d): Array(Packet, 6) = 0;

  // Keep r_sel4/r_sel8/r_sel10 packed by using whole-register casts alongside element selects.
  logic p_sel4(d): Bits(600) = r_sel4.castTo(Bits(600));
  logic p_sel8(d): Bits(384) = r_sel8.castTo(Bits(384));
  logic p_sel10(d): Bits(290) = r_sel10.castTo(Bits(290));
  logic g_oh4(d): Bits(4) = oh4.firstOne();
  logic safe_idx6(d): Int(3) = if idx3 > 5#3 { 5#3 } else { idx3 };
  logic safe_idx10(d): Int(4) = if idx10 > 9#4 { 9#4 } else { idx10 };
  assign out_slice_static = r_wide_ip{147:65} ^ p_sel4{210:128} ^ p_sel8{199:117};
  assign out_sel4_wide = p_sel4.castTo(Array(Bits(150), 4)).select(idx2);
  assign out_sel8_u48 = p_sel8.castTo(Array(Bits(48), 8)).select(idx3);
  assign out_sel10_dyn = p_sel10.castTo(Array(Bits(29), 10)).select(safe_idx10);
  assign out_oh_guar = p_sel4.castTo(Array(Bits(150), 4)).selectOneHot(g_oh4);
  assign out_oh_raw = p_sel4.castTo(Array(Bits(150), 4)).selectOneHot(oh4_raw);
  assign out_unp_part = r_unp.select(safe_idx6).tag ## r_unp.select(safe_idx6).payload{72:17};
  assign out_packed_ip = r_wide_ip;

  seq clk {
    if wr_en {
      r_wide_ip{199:164} = in200{199:164};
      r_wide_ip{163:97} = in200{163:97};
      r_wide_ip{96:32} = in200{96:32} ^ r_wide_ip{96:32};
      r_wide_ip{31:0} = in200{31:0} ^ in200{199:168};
      for i in 0..4 {
        if idx2 == i.toInt(2) {
          r_sel4[i] = in150 ^ r_sel4[i];
        };
      }
      for i in 0..8 {
        if idx3 == i.toInt(3) {
          r_sel8[i] = in48;
        };
      }
      for i in 0..10 {
        if safe_idx10 == i.toInt(4) {
          r_sel10[i] = in29;
        };
      }
      r_unp.write(safe_idx6, in_pkt);
    } else {
      r_wide_ip{199:164} = r_wide_ip{199:164} ^ in200{35:0};
      r_wide_ip{163:97} = r_wide_ip{163:97} ^ in200{163:97};
      r_wide_ip{96:32} = r_wide_ip{96:32};
      r_wide_ip{31:0} = r_wide_ip{31:0} ^ in200{31:0};
    }
  }
}
"#
    );

    for (tag, limbs_32bit) in [
        ("warp_slot_limbs32", true),
        ("warp_slot_limbs64", false),
    ] {
        let gpu_hpp =
            run_standard_equiv_with_opts(tag, &design, true, limbs_32bit, 64, 2, 12, 24, false);
        assert!(
            gpu_hpp.contains("neo_sim::slice<")
                && gpu_hpp.contains(".at(_lane)")
                && !gpu_hpp.contains(".at(_lane).read())"),
            "expected direct WarpWideSlot slices without .read() wrapper for {tag}"
        );
        assert!(
            gpu_hpp.contains("neo_sim::select_strided<")
                && gpu_hpp.contains("neo_sim::select_onehot_strided<")
                && gpu_hpp.contains("neo_sim::select_array<")
                && gpu_hpp.contains("neo_sim::set_slice_in_place<")
                && gpu_hpp.contains("neo_sim::set_slice_strided<"),
            "expected strided/slice helpers on WarpWideSlot for {tag}"
        );
    }
}

#[test]
fn equiv_write_masked_bytes_widths() {
    let design = elaborate_source(
        r#"
module ByteMem(depth: UInt, bytes: UInt, sync_read: Bool, clk: Clock)
where depth >= 2, bytes >= 1 {
  input raddr(Dynamic(clk)): Array(Bits(clog2(depth)), 1);
  output rdata(Dynamic(clk)): Array(Bits(8 * bytes), 1);
  input waddr(Dynamic(clk)): Array(Bits(clog2(depth)), 1);
  input wdata(Dynamic(clk)): Array(Bits(8 * bytes), 1);
  input wmask(Dynamic(clk)): Array(Bits(bytes), 1);
} {
  memory(clk, depth, sync_read, 0);
}

@top module MaskedMemWidths(clk: Clock(reset: sync)) {
  input en(Dynamic(clk)): Bits(1);
  input raddr(Dynamic(clk)): Bits(3);
  input waddr(Dynamic(clk)): Bits(3);
  input wd64(Dynamic(clk)): Bits(64);
  input wm64(Dynamic(clk)): Bits(8);
  input wd72(Dynamic(clk)): Bits(72);
  input wm72(Dynamic(clk)): Bits(9);
  input wd128(Dynamic(clk)): Bits(128);
  input wm128(Dynamic(clk)): Bits(16);
  input wd256(Dynamic(clk)): Bits(256);
  input wm256(Dynamic(clk)): Bits(32);
  input wd512(Dynamic(clk)): Bits(512);
  input wm512(Dynamic(clk)): Bits(64);
  output rd64(Dynamic(clk)): Bits(64);
  output rd72(Dynamic(clk)): Bits(72);
  output rd128(Dynamic(clk)): Bits(128);
  output rd256(Dynamic(clk)): Bits(256);
  output rd512(Dynamic(clk)): Bits(512);
} {
  mod m64 = ByteMem(8, 8, true, clk);
  mod m72 = ByteMem(8, 9, true, clk);
  mod m128 = ByteMem(8, 16, true, clk);
  mod m256 = ByteMem(8, 32, false, clk);
  mod m512 = ByteMem(8, 64, true, clk);

  comb {
    m64.raddr[0] = raddr;
    m64.waddr[0] = waddr;
    m64.wdata[0] = wd64;
    m64.wmask[0] = if en { wm64 } else { 0#8 };

    m72.raddr[0] = raddr;
    m72.waddr[0] = waddr;
    m72.wdata[0] = wd72;
    m72.wmask[0] = if en { wm72 } else { 0#9 };

    m128.raddr[0] = raddr;
    m128.waddr[0] = waddr;
    m128.wdata[0] = wd128;
    m128.wmask[0] = if en { wm128 } else { 0#16 };

    m256.raddr[0] = raddr;
    m256.waddr[0] = waddr;
    m256.wdata[0] = wd256;
    m256.wmask[0] = if en { wm256 } else { 0#32 };

    m512.raddr[0] = raddr;
    m512.waddr[0] = waddr;
    m512.wdata[0] = wd512;
    m512.wmask[0] = if en { wm512 } else { 0#64 };
  }

  assign {
    rd64 = m64.rdata[0];
    rd72 = m72.rdata[0];
    rd128 = m128.rdata[0];
    rd256 = m256.rdata[0];
    rd512 = m512.rdata[0];
  }
}
"#
    );

    let gpu_hpp = run_standard_equiv_with_opts(
        "write_masked_bytes_widths",
        &design,
        true,
        true,
        64,
        2,
        15,
        30,
        false,
    );
    for w in [64u32, 72, 128, 256, 512] {
        assert!(
            gpu_hpp.contains(&format!("neo_sim::write_masked_bytes<{w}")),
            "expected neo_sim::write_masked_bytes<{w}> in generated GPU header"
        );
    }
}

#[test]
fn equiv_slice_mux_repeat_cone_promotion_and_split() {
    let design = elaborate_source(
        r#"
module SyncMem64(clk: Clock) {
  input raddr(Dynamic(clk)): Array(Bits(3), 1);
  output rdata(Dynamic(clk)): Array(Bits(64), 1);
  input waddr(Dynamic(clk)): Array(Bits(3), 1);
  input wdata(Dynamic(clk)): Array(Bits(64), 1);
  input wmask(Dynamic(clk)): Array(Bits(8), 1);
} {
  memory(clk, 8, true, 0);
}

module AsyncMem32(clk: Clock) {
  input raddr(Dynamic(clk)): Array(Bits(3), 1);
  output rdata(Dynamic(clk)): Array(Bits(32), 1);
  input waddr(Dynamic(clk)): Array(Bits(3), 1);
  input wdata(Dynamic(clk)): Array(Bits(32), 1);
  input wmask(Dynamic(clk)): Array(Bits(4), 1);
} {
  memory(clk, 8, false, 0);
}

@top module ConePromoteSplit(clk: Clock(reset: sync)) {
  input ga(Dynamic(clk)): Bits(1);
  input gb(Dynamic(clk)): Bits(1);
  input mux_en(Dynamic(clk)): Bits(1);
  input mux_idx(Dynamic(clk)): Int(3);
  input mux_val(Dynamic(clk)): Bits(24);
  input a8(Dynamic(clk)): Bits(8);
  input b13(Dynamic(clk)): Bits(13);
  input x(Dynamic(clk)): Int(64);
  input y(Dynamic(clk)): Int(64);
  input mem_addr(Dynamic(clk)): Bits(3);
  output out_a(Dynamic(clk)): Int(64);
  output out_cross(Dynamic(clk)): Int(96);
  output out_late(Dynamic(clk)): Int(234);
  output out_mem(Dynamic(clk)): Int(64);
  output out_amem(Dynamic(clk)): Bits(32);
  output out_mux_rep(Dynamic(clk)): Bits(192);
} {
  let d = Dynamic(clk);

  reg r_ga0(d): Int(64) = 0;
  reg r_ga1(d): Int(64) = 1#64;
  reg r_ga2(d): Int(64) = 2#64;
  reg r_gb(d): Int(64) = 5#64;
  reg r_cross(d): Int(96) = 0;
  reg r_late(d): Int(234) = 0;
  reg r_mux_rep(d): Bits(192) = 0;
  reg src_vec(d): Array(Bits(24), 8) = 0;

  mod sram = SyncMem64(clk);
  assign sram.raddr[0] = mem_addr;
  assign sram.waddr[0] = mem_addr;
  assign sram.wdata[0] = (x ^ y).castTo(Bits(64));
  assign sram.wmask[0] = if gb { 0xFF#8 } else { 0#8 };

  mod amem = AsyncMem32(clk);
  assign amem.raddr[0] = mem_addr;
  assign amem.waddr[0] = mem_addr;
  assign amem.wdata[0] = x{31:0};
  assign amem.wmask[0] = if ga { 0xF#4 } else { 0#4 };

  // Combinational slice-mux folding + wide repeat (ElemW = 1, 8, 13).
  logic src_packed(d): Bits(192) = src_vec.castTo(Bits(192));
  logic modified(d): Array(Bits(24), 8);
  for i in 0..8 {
    assign modified[i] = if mux_en && (mux_idx == i.toInt(3)) {
      mux_val
    } else {
      src_packed{i * 24 + 23 : i * 24}
    };
  }
  logic rep1(d): Bits(192) = (1#1).repeat(192);
  logic rep8(d): Bits(192) = a8.repeat(24);
  logic rep13(d): Bits(234) = b13.repeat(18);
  logic mux_folded(d): Bits(192) = modified.castTo(Bits(192)) ^ rep8 ^ rep1;

  // Early wire feeding assertion and gated group `ga`.
  logic early_guard_seed(d): Int(64) = x + 1#64;

  // Single-owner combinational cone (>= 12 nodes) consumed exclusively by gated group `ga`.
  logic ga_c0(d): Int(64) = x ^ y;
  logic ga_c1(d): Int(64) = ga_c0 + 0x11#64;
  logic ga_c2(d): Int(64) = ga_c1 ^ (x >> 3#6);
  logic ga_c3(d): Int(64) = ga_c2 + (y << 5#6);
  logic ga_c4(d): Int(64) = ga_c3 ^ 0x5555AAAA#64;
  logic ga_c5(d): Int(64) = ga_c4 + ga_c0;
  logic ga_c6(d): Int(64) = ga_c5 ^ ga_c2;
  logic ga_c7(d): Int(64) = ga_c6 + 0x99#64;
  logic ga_c8(d): Int(64) = ga_c7 ^ (r_ga0 >> 2#6);
  logic ga_c9(d): Int(64) = ga_c8 + r_ga1;
  logic ga_c10(d): Int(64) = ga_c9 ^ r_ga2;
  logic ga_c11(d): Int(64) = ga_c10 + sram.rdata[0].asInt();
  logic ga_c12(d): Int(64) = ga_c11 ^ early_guard_seed ^ amem.rdata[0].zextend(64).asInt();

  // Late combinational cone consumed only by unowned sequential `r_late` (reads cross-group `r_cross`).
  logic late_0(d): Int(234) = rep13.asInt() ^ (r_cross.castTo(Bits(96)) ## 0#138).asInt();
  logic late_1(d): Int(234) = late_0 + 7#234;
  logic late_2(d): Int(234) = late_1 ^ (mux_folded ## 0#42).asInt();

  assign out_a = r_ga0 ^ r_ga1 ^ r_ga2 ^ r_gb;
  assign out_cross = r_cross;
  assign out_late = r_late;
  assign out_mem = sram.rdata[0].asInt();
  assign out_amem = amem.rdata[0];
  assign out_mux_rep = r_mux_rep;

  seq clk {
    assert(early_guard_seed != 0#64 || x == y || x != y, "early assert sanity");
    if ga {
      r_ga0 = ga_c12;
      r_ga1 = ga_c10 ^ ga_c6;
      r_ga2 = ga_c8 + ga_c4;
      r_cross = (ga_c5{31:0} ## ga_c12).asInt();
    }
    if gb {
      r_gb = r_gb ^ r_cross{63:0}.asInt();
      src_vec.write(mux_idx, mux_val);
    }
    r_late = late_2;
    r_mux_rep = mux_folded;
  }
}
"#
    );

    let gpu_hpp = run_standard_equiv_with_opts(
        "slice_mux_repeat_cone_promote",
        &design,
        true,
        true,
        64,
        2,
        20,
        35,
        false,
    );
    assert!(
        gpu_hpp.contains("NEO_GPU_HD NEO_GPU_NOINLINE static void step_gated_"),
        "expected static outlined step_gated_ helper in generated GPU header"
    );
}

#[test]
fn equiv_outlined_submodule_16_tiles() {
    let design = elaborate_source(
        r#"
module SmallRam(clk: Clock) {
  input raddr(Dynamic(clk)): Array(Bits(4), 1);
  output rdata(Dynamic(clk)): Array(Bits(32), 1);
  input waddr(Dynamic(clk)): Array(Bits(4), 1);
  input wdata(Dynamic(clk)): Array(Bits(32), 1);
  input wmask(Dynamic(clk)): Array(Bits(4), 1);
} {
  memory(clk, 16, true, 0);
}

module BigTile(clk: Clock) where clk.hasReset {
  input en(Dynamic(clk));
  input op(Dynamic(clk)): Bits(2);
  input x(Dynamic(clk)): Int(32);
  input y(Dynamic(clk)): Int(32);
  output out(Dynamic(clk)): Int(32);
} {
  let d = Dynamic(clk);
  reg acc(d): Int(32) = 1#32;
  reg tag(d): Int(32) = 0#32;
  mod mem = SmallRam(clk);
  logic prod(d): Int(32) = (x ^ 0xA5A5#32) + y;
  logic mix(d): Int(32) = if op == 0#2 { prod ^ acc } else if op == 1#2 { prod + tag } else { acc - y };
  assign mem.raddr[0] = (x{3:0}).castTo(Bits(4));
  assign mem.waddr[0] = (y{3:0}).castTo(Bits(4));
  assign mem.wdata[0] = mix.castTo(Bits(32));
  assign mem.wmask[0] = if en { 0xF#4 } else { 0#4 };
  seq clk {
    if en {
      acc = mix ^ mem.rdata[0].asInt();
      tag = tag + 1#32;
    };
  }
  assign out = acc ^ mem.rdata[0].asInt();
}

@top module Top(clk: Clock(reset: sync)) {
  input en(Dynamic(clk));
  input op(Dynamic(clk)): Bits(2);
  input x(Dynamic(clk)): Int(32);
  input y(Dynamic(clk)): Int(32);
  output sum_out(Dynamic(clk)): Int(32);
  output tap_out(Dynamic(clk)): Int(32);
} {
  let d = Dynamic(clk);
  logic outs(d): Array(Int(32), 16);
  for i in 0..16 {
    mod tile = BigTile(clk);
    assign tile.en = en;
    assign tile.op = op;
    assign tile.x = x + i.toInt(32);
    assign tile.y = y ^ (i * 17).toInt(32);
    assign outs[i] = tile.out;
  }
  assign sum_out = outs[0] + outs[1] + outs[5] + outs[11] + outs[15];
  assign tap_out = outs[7] ^ outs[12];
}
"#,
    );

    let gpu_hpp = run_standard_equiv_with_opts(
        "outlined_submod_16",
        &design,
        true,
        true,
        64,
        2,
        25,
        25,
        false,
    );
    assert!(
        gpu_hpp.contains("struct _SubMod_0_WarpTile"),
        "expected _SubMod_0_WarpTile struct in GPU header"
    );
    assert!(
        gpu_hpp.contains("_SubMod_0_WarpTile sub_0_[16];"),
        "expected sub_0_[16] member in TopGpuSimWarpTile"
    );
    assert!(
        gpu_hpp.contains("struct _SubMod_0_"),
        "expected _SubMod_0_ handle struct in GPU header"
    );
}

fn check_tile_sizes_on_host(tag: &str, gpu_hpp: &str, extra_cpp_checks: &str) {
    let dir = TempDir::new(tag);
    fs::write(dir.path().join("design.gpu.hpp"), gpu_hpp).unwrap();
    let cpp = format!(
        "#include \"design.gpu.hpp\"\n#include <cstdio>\nint main() {{\n{extra_cpp_checks}\n  std::printf(\"OK {tag}\\n\");\n  return 0;\n}}\n"
    );
    let cpp_path = dir.path().join("check_layout.cpp");
    fs::write(&cpp_path, cpp).unwrap();
    let out = clang_host_compile_and_run(dir.path(), &[&cpp_path], "check_layout", "-O2");
    assert!(out.contains(&format!("OK {tag}")), "{out}");
}

#[test]
fn equiv_compact_wide_tail_memories_and_arrays() {
    let design = elaborate_source(
        r#"
module ByteMemWide(depth: UInt, bytes: UInt, clk: Clock)
where depth >= 2, bytes >= 1 {
  input raddr(Dynamic(clk)): Array(Bits(clog2(depth)), 1);
  output rdata(Dynamic(clk)): Array(Bits(8 * bytes), 1);
  input waddr(Dynamic(clk)): Array(Bits(clog2(depth)), 1);
  input wdata(Dynamic(clk)): Array(Bits(8 * bytes), 1);
  input wmask(Dynamic(clk)): Array(Bits(bytes), 1);
} {
  memory(clk, depth, true, 0);
}

@top module CompactWideTailTest(clk: Clock(reset: sync)) {
  input en(Dynamic(clk)): Bits(1);
  input op(Dynamic(clk)): Bits(2);
  input a64(Dynamic(clk)): Bits(6);
  input a32(Dynamic(clk)): Bits(5);
  input a16(Dynamic(clk)): Bits(4);
  input arr_idx(Dynamic(clk)): Int(4);
  input arr_widx(Dynamic(clk)): Int(4);
  input arr_idx8(Dynamic(clk)): Int(3);
  input wd72(Dynamic(clk)): Bits(72);
  input wm72(Dynamic(clk)): Bits(9);
  input wd80(Dynamic(clk)): Bits(80);
  input wm80(Dynamic(clk)): Bits(10);
  input wd136(Dynamic(clk)): Bits(136);
  input wm136(Dynamic(clk)): Bits(17);
  input slice21(Dynamic(clk)): Bits(21);
  input val144(Dynamic(clk)): Bits(144);
  output rd72(Dynamic(clk)): Bits(72);
  output rd80(Dynamic(clk)): Bits(80);
  output rd136(Dynamic(clk)): Bits(136);
  output out69(Dynamic(clk)): Bits(69);
  output out144(Dynamic(clk)): Bits(144);
  output out144_hi(Dynamic(clk)): Bits(40);
} {
  let d = Dynamic(clk);

  mod m72 = ByteMemWide(64, 9, clk);
  mod m80 = ByteMemWide(32, 10, clk);
  mod m136 = ByteMemWide(16, 17, clk);

  reg arr69(d): Array(Bits(69), 16) = 0;
  reg arr69_s(d): Array(Bits(69), 16) = 0;
  reg arr144(d): Array(Bits(144), 8) = (
    8.toBits(144) ## 7.toBits(144) ## 6.toBits(144) ## 5.toBits(144) ##
    4.toBits(144) ## 3.toBits(144) ## 2.toBits(144) ## 1.toBits(144)
  ).castTo(Array(Bits(144), 8));
  reg arr144_s(d): Array(Bits(144), 4) = 0;

  comb {
    m72.raddr[0] = a64;
    m72.waddr[0] = a64 ^ 0x15#6;
    m72.wdata[0] = wd72;
    m72.wmask[0] = if en { wm72 } else { 0#9 };

    m80.raddr[0] = a32;
    m80.waddr[0] = a32 ^ 0x0B#5;
    m80.wdata[0] = wd80;
    m80.wmask[0] = if en { wm80 } else { 0#10 };

    m136.raddr[0] = a16;
    m136.waddr[0] = a16 ^ 0x5#4;
    m136.wdata[0] = wd136;
    m136.wmask[0] = if en { wm136 } else { 0#17 };
  }

  assign rd72 = m72.rdata[0];
  assign rd80 = m80.rdata[0];
  assign rd136 = m136.rdata[0];
  assign out69 = arr69.select(arr_idx) ^ arr69_s.select(arr_idx);
  assign out144 = arr144.select(arr_idx8) ^ arr144_s.select(arr_idx8{1:0});
  assign out144_hi = arr144.select(arr_idx8 ^ 1#3){143:104} ^ arr144_s[2]{143:104};

  seq clk {
    if en {
      arr69.write(arr_widx, slice21 ## arr69.select(arr_widx){47:0});
      arr144.write(arr_idx8, val144);
    }
    for i in 0..16 {
      if en && (arr_widx == i.toInt(4)) {
        arr69_s[i]{68:48} = slice21;
        arr69_s[i]{47:27} = arr69_s[i]{47:27} ^ slice21;
        arr69_s[i]{26:0} = slice21 ## 0x3F#6;
      }
    }
    for i in 0..4 {
      if en && (arr_idx8{1:0} == i.toInt(2)) {
        arr144_s[i]{143:112} = val144{31:0};
        arr144_s[i]{111:0} = val144{111:0};
      }
    }
  }
}
"#,
    );

    let gpu_hpp32 = run_standard_equiv_with_opts(
        "compact_wide_tail_32",
        &design,
        true,
        true,
        64,
        2,
        20,
        35,
        false,
    );
    let _ = run_standard_equiv_with_opts(
        "compact_wide_tail_64",
        &design,
        true,
        false,
        64,
        2,
        20,
        35,
        false,
    );

    assert!(gpu_hpp32.contains("neo_sim::WarpMem<72, 64, 1, true>"));
    assert!(gpu_hpp32.contains("neo_sim::WarpMem<80, 32, 1, true>"));
    assert!(gpu_hpp32.contains("neo_sim::WarpMem<136, 16, 1, true>"));
    assert!(gpu_hpp32.contains("neo_sim::WarpArr<69, 16>"));
    assert!(gpu_hpp32.contains("neo_sim::WarpArr<144, 8>"));

    let (_, rep) = emit_gpu_sim_with_report(&design, &GpuSimOptions::default()).unwrap();
    let expected_min = 9 * 65 + 10 * 33 + 17 * 17 + 9 * 32 + 18 * 12;
    assert!(
        rep.est_bytes_per_instance >= expected_min && rep.est_bytes_per_instance < expected_min + 64,
        "unexpected packed wide-tail est_bytes_per_instance={} (expected around {})",
        rep.est_bytes_per_instance,
        expected_min
    );

    check_tile_sizes_on_host(
        "compact_wide_tail_sizes",
        &gpu_hpp32,
        &format!(
            r#"
  static_assert(sizeof(neo_sim::WarpArr<72, 64, 32>) == 64 * 9 * 32);
  static_assert(sizeof(neo_sim::WarpArr<80, 32, 32>) == 32 * 10 * 32);
  static_assert(sizeof(neo_sim::WarpArr<136, 16, 32>) == 16 * 17 * 32);
  static_assert(sizeof(neo_sim::WarpArr<69, 16, 32>) == 16 * 9 * 32);
  static_assert(sizeof(neo_sim::WarpArr<144, 8, 32>) == 8 * 18 * 32);
  static_assert(sizeof(CompactWideTailTestGpuSimWarpTile) == {} * 32);
"#,
            rep.est_bytes_per_instance
        ),
    );
}

#[test]
fn equiv_compact_split_33_48_and_subbyte_arrays() {
    let design = elaborate_source(
        r#"
module SyncMem40(clk: Clock) {
  input raddr(Dynamic(clk)): Array(Bits(5), 1);
  output rdata(Dynamic(clk)): Array(Bits(40), 1);
  input waddr(Dynamic(clk)): Array(Bits(5), 1);
  input wdata(Dynamic(clk)): Array(Bits(40), 1);
  input wmask(Dynamic(clk)): Array(Bits(5), 1);
} {
  memory(clk, 32, true, 0);
}

module AsyncMem32NoQ(clk: Clock) {
  input raddr(Dynamic(clk)): Array(Bits(4), 1);
  output rdata(Dynamic(clk)): Array(Bits(32), 1);
  input waddr(Dynamic(clk)): Array(Bits(4), 1);
  input wdata(Dynamic(clk)): Array(Bits(32), 1);
  input wmask(Dynamic(clk)): Array(Bits(4), 1);
} {
  memory(clk, 16, false, 0);
}

@top module CompactSplitSubByteTest(clk: Clock(reset: sync)) {
  input en(Dynamic(clk)): Bits(1);
  input op(Dynamic(clk)): Bits(1);
  input bit_in(Dynamic(clk)): Bits(1);
  input idx16(Dynamic(clk)): Int(4);
  input idx8(Dynamic(clk)): Int(3);
  input idx24(Dynamic(clk)): Int(5);
  input idx19(Dynamic(clk)): Int(5);
  input addr5(Dynamic(clk)): Bits(5);
  input v37(Dynamic(clk)): Bits(37);
  input v48(Dynamic(clk)): Bits(48);
  input v2(Dynamic(clk)): Bits(2);
  input v3(Dynamic(clk)): Bits(3);
  input v4(Dynamic(clk)): Bits(4);
  input v40(Dynamic(clk)): Bits(40);
  input wm5(Dynamic(clk)): Bits(5);
  input wm4(Dynamic(clk)): Bits(4);
  output o37(Dynamic(clk)): Bits(37);
  output o37_slices(Dynamic(clk)): Bits(44);
  output o48(Dynamic(clk)): Bits(48);
  output o2(Dynamic(clk)): Bits(2);
  output o3(Dynamic(clk)): Bits(3);
  output o4(Dynamic(clk)): Bits(4);
  output o_pipe1(Dynamic(clk)): Bits(1);
  output o_m40(Dynamic(clk)): Bits(40);
  output o_amem(Dynamic(clk)): Bits(32);
} {
  let d = Dynamic(clk);

  reg a37(d): Array(Bits(37), 16) = 0;
  reg a37_s(d): Array(Bits(37), 4) = 0;
  reg a48(d): Array(Bits(48), 8) = 0;
  reg a48_s(d): Array(Bits(48), 6) = 0;
  reg a2(d): Array(Bits(2), 24) = (
    3#2 ## 2#2 ## 1#2 ## 0#2 ## 3#2 ## 2#2 ## 1#2 ## 0#2 ##
    2#2 ## 1#2 ## 0#2 ## 3#2 ## 1#2 ## 2#2 ## 3#2 ## 0#2 ##
    0#2 ## 1#2 ## 2#2 ## 3#2 ## 3#2 ## 2#2 ## 1#2 ## 0#2
  ).castTo(Array(Bits(2), 24));
  reg a3(d): Array(Bits(3), 19) = (
    5#3 ## 4#3 ## 3#3 ## 2#3 ## 1#3 ## 0#3 ## 7#3 ## 6#3 ##
    5#3 ## 4#3 ## 3#3 ## 2#3 ## 1#3 ## 0#3 ## 6#3 ## 5#3 ##
    4#3 ## 2#3 ## 1#3
  ).castTo(Array(Bits(3), 19));
  reg a3_s(d): Array(Bits(3), 16) = 0;
  reg a4(d): Array(Bits(4), 16) = 0;
  reg a4_s(d): Array(Bits(4), 16) = 0;

  // 16-stage feed-forward 1-bit pipeline triggers WarpArr<1, 16> inside WarpPipeRing.
  reg p1(d): Bits(1) = 0;
  reg p2(d): Bits(1) = 0;
  reg p3(d): Bits(1) = 0;
  reg p4(d): Bits(1) = 0;
  reg p5(d): Bits(1) = 0;
  reg p6(d): Bits(1) = 0;
  reg p7(d): Bits(1) = 0;
  reg p8(d): Bits(1) = 0;
  reg p9(d): Bits(1) = 0;
  reg p10(d): Bits(1) = 0;
  reg p11(d): Bits(1) = 0;
  reg p12(d): Bits(1) = 0;
  reg p13(d): Bits(1) = 0;
  reg p14(d): Bits(1) = 0;
  reg p15(d): Bits(1) = 0;
  reg p16(d): Bits(1) = 0;

  mod m40 = SyncMem40(clk);
  mod amem = AsyncMem32NoQ(clk);

  comb {
    m40.raddr[0] = addr5;
    m40.waddr[0] = addr5 ^ 0xA#5;
    m40.wdata[0] = v40;
    m40.wmask[0] = if en { wm5 } else { 0#5 };

    amem.raddr[0] = addr5{3:0};
    amem.waddr[0] = addr5{3:0} ^ 0x5#4;
    amem.wdata[0] = v40{31:0};
    amem.wmask[0] = if en { wm4 } else { 0#4 };
  }

  logic safe24(d): Int(5) = if idx24 >= 24#5 { 23#5 } else { idx24 };
  logic safe19(d): Int(5) = if idx19 >= 19#5 { 18#5 } else { idx19 };

  assign o37 = a37.select(idx16) ^ a37_s.select(idx16{1:0});
  assign o37_slices = a37_s[1]{36:32} ## a37_s[2]{34:28} ## a37_s[3]{31:0};
  assign o48 = a48.select(idx8) ^ a48_s[4];
  assign o2 = a2.select(safe24);
  assign o3 = a3.select(safe19) ^ a3_s[5];
  assign o4 = a4.select(idx16) ^ a4_s[7];
  assign o_pipe1 = p16;
  assign o_m40 = m40.rdata[0];
  assign o_amem = amem.rdata[0];

  seq clk {
    p1 = bit_in; p2 = p1; p3 = p2; p4 = p3;
    p5 = p4; p6 = p5; p7 = p6; p8 = p7;
    p9 = p8; p10 = p9; p11 = p10; p12 = p11;
    p13 = p12; p14 = p13; p15 = p14; p16 = p15;
    if en && (op == 0#1) {
      a37.write(idx16, v37);
      a48.write(idx8, v48);
      a2.write(safe24, v2);
      if idx19 < 19#5 {
        a3.write(idx19, v3);
      }
      a4.write(idx16, v4);
    }
    if en && (op == 1#1) {
      for i in 0..4 {
        if (idx16{1:0}) == i.toInt(2) {
          a37_s[i]{36:35} = v37{1:0};
          a37_s[i]{34:28} = v37{11:5};
          a37_s[i]{27:0} = v37{27:0};
        }
      }
      for i in 0..6 {
        if idx8 == i.toInt(3) {
          a48_s[i]{47:32} = v48{15:0};
          a48_s[i]{31:0} = v48{31:0};
        }
      }
      for i in 0..16 {
        if idx16 == i.toInt(4) {
          a3_s[i]{2:1} = v3{1:0};
          a3_s[i]{0} = v3{2};
          a4_s[i]{3:2} = v4{1:0};
          a4_s[i]{1:0} = v4{3:2};
        }
      }
    }
  }
}
"#,
    );

    let gpu_hpp = run_standard_equiv_with_opts(
        "compact_split_subbyte",
        &design,
        true,
        true,
        64,
        3,
        25,
        40,
        false,
    );

    assert!(gpu_hpp.contains("neo_sim::WarpArr<37, 16>"));
    assert!(gpu_hpp.contains("neo_sim::WarpArr<48, 8>"));
    assert!(gpu_hpp.contains("neo_sim::WarpArr<2, 24>"));
    assert!(gpu_hpp.contains("neo_sim::WarpArr<3, 19>"));
    assert!(gpu_hpp.contains("neo_sim::WarpArr<4, 16>"));
    assert!(gpu_hpp.contains("neo_sim::WarpMem<40, 32, 1, true>"));
    assert!(gpu_hpp.contains("neo_sim::WarpMem<32, 16, 1, false>"));

    let (_, rep) = emit_gpu_sim_with_report(&design, &GpuSimOptions::default()).unwrap();
    check_tile_sizes_on_host(
        "compact_split_subbyte_sizes",
        &gpu_hpp,
        &format!(
            r#"
  static_assert(sizeof(neo_sim::WarpArr<37, 16, 32>) == 16 * 5 * 32);
  static_assert(sizeof(neo_sim::WarpArr<48, 8, 32>) == 8 * 6 * 32);
  static_assert(sizeof(neo_sim::WarpArr<1, 32, 32>) == 4 * 32);
  static_assert(sizeof(neo_sim::WarpArr<2, 24, 32>) == 6 * 32);
  static_assert(sizeof(neo_sim::WarpArr<3, 19, 32>) == 10 * 32);
  static_assert(sizeof(neo_sim::WarpArr<4, 16, 32>) == 8 * 32);
  static_assert(sizeof(neo_sim::WarpMem<40, 32, 1, true, 32>) == (32 * 5 + 8) * 32);
  static_assert(sizeof(neo_sim::WarpMem<32, 16, 1, false, 32>) == 16 * 4 * 32);
  static_assert(sizeof(CompactSplitSubByteTestGpuSimWarpTile) == {} * 32);
"#,
            rep.est_bytes_per_instance
        ),
    );
}

#[test]
fn equiv_tile_backed_wide_cached_wires_and_outlined_gated() {
    let design = elaborate_source(
        r#"
@top module TileWideCachedTest(clk: Clock(reset: sync)) {
  input en_g(Dynamic(clk)): Bits(1);
  input sel8(Dynamic(clk)): Bits(8);
  input sel3(Dynamic(clk)): Int(3);
  input x64(Dynamic(clk)): Bits(64);
  output out_a(Dynamic(clk)): Bits(160);
  output out_b(Dynamic(clk)): Bits(256);
  output out_oh(Dynamic(clk)): Bits(146);
  output out_g(Dynamic(clk)): Bits(128);
} {
  let d = Dynamic(clk);

  reg seed0(d): Bits(64) = 0x1122334455667788#64;
  reg seed1(d): Bits(64) = 0x99AABBCCDDEEFF01#64;
  reg r_guard(d): Bits(1) = 0;
  reg r_a(d): Bits(160) = 0;
  reg r_b(d): Bits(256) = 0;
  reg r_vec(d): Bits(1168) = 0;
  reg r_g0(d): Bits(64) = 1#64;
  reg r_g1(d): Bits(64) = 2#64;
  reg r_g2(d): Bits(64) = 3#64;
  reg r_g3(d): Bits(64) = 4#64;
  reg r_g_acc(d): Bits(128) = 0;

  // State-only wide (> 128b) wires:
  // 1) c_uncond: whole-wire unconditional assign (tests skip_zero on _tile->c_*)
  logic c_uncond(d): Bits(160) = seed0 ## (seed1 ^ 0xA5A5A5A5A5A5A5A5#64) ## seed0{31:0};

  // 2) c_guarded: state-only guarded wire (tests anchored_c_zero_inits via zero_lane)
  logic c_guarded(d): Bits(256) = if r_guard {
    seed0 ## seed1 ## (seed0 ^ seed1) ## (seed0.asInt() + seed1.asInt()).castTo(Bits(64))
  } else {
    0#256
  };

  // 3) c_parts: piece-wise partial slices into a 512-bit cached wire
  logic c_parts(d): Bits(512);
  assign c_parts{255:0} = c_guarded;
  assign c_parts{415:256} = c_uncond;
  assign c_parts{511:416} = seed0 ## seed1{31:0};

  // 4) c_vec: 1168-bit state-only wire read via select_onehot_strided (N=8, ElemW=146)
  logic c_vec(d): Bits(1168) = r_vec ^ (c_parts ## c_parts ## c_uncond{143:0});

  assign out_a = r_a;
  assign out_b = r_b;
  assign out_oh =
      (if (sel8{0}) { c_vec{145:0} } else { 0#146 })
    | (if (sel8{1}) { c_vec{291:146} } else { 0#146 })
    | (if (sel8{2}) { c_vec{437:292} } else { 0#146 })
    | (if (sel8{3}) { c_vec{583:438} } else { 0#146 })
    | (if (sel8{4}) { c_vec{729:584} } else { 0#146 })
    | (if (sel8{5}) { c_vec{875:730} } else { 0#146 })
    | (if (sel8{6}) { c_vec{1021:876} } else { 0#146 })
    | (if (sel8{7}) { c_vec{1167:1022} } else { 0#146 });
  assign out_g = r_g_acc;

  // Single-owner combinational cone (>= 12 nodes) consumed by `if en_g`, reading all >128b cached wires.
  logic vec_slice_64(d): Bits(64) = (c_vec.castTo(Array(Bits(146), 8)).select(sel3)){63:0};
  logic g0(d): Int(64) = (r_g0 ^ c_uncond{63:0}).asInt();
  logic g1(d): Int(64) = g0 + c_uncond{127:64}.asInt();
  logic g2(d): Int(64) = g1 ^ (if r_guard { c_guarded{63:0} } else { x64 }).asInt();
  logic g3(d): Int(64) = g2 + c_parts{511:448}.asInt();
  logic g4(d): Int(64) = g3 ^ c_parts{319:256}.asInt();
  logic g5(d): Int(64) = g4 + vec_slice_64.asInt();
  logic g6(d): Int(64) = g5 ^ r_g1.asInt();
  logic g7(d): Int(64) = g6 + r_g2.asInt();
  logic g8(d): Int(64) = g7 ^ c_vec{63:0}.asInt();
  logic g9(d): Int(64) = g8 + c_guarded{127:64}.asInt();
  logic g10(d): Int(64) = g9 ^ c_parts{127:64}.asInt();
  logic g11(d): Int(64) = g10 + c_uncond{159:128}.zextend(64).asInt();
  logic g12(d): Int(64) = g11 ^ r_g3.asInt();

  seq clk {
    seed0 = (seed0.asInt() + x64.asInt() + 1#64).castTo(Bits(64));
    seed1 = seed1 ^ (x64 << 3#6);
    r_guard = (x64{0}) ^ seed0{1};
    r_a = c_uncond ^ r_a;
    r_b = if r_guard { c_guarded ^ c_parts{255:0} } else { r_b };
    r_vec = (r_vec{1021:0} ## (c_uncond{145:0})) ^ c_vec;

    if en_g {
      r_g0 = g12.castTo(Bits(64)) ^ x64;
      r_g1 = (r_g0.asInt() + g3).castTo(Bits(64));
      r_g2 = (r_g1.asInt() ^ g5).castTo(Bits(64));
      r_g3 = (r_g2.asInt() + g6).castTo(Bits(64));
      r_g_acc = (g12.castTo(Bits(64)) ## g11.castTo(Bits(64))) ^ (r_g3 ## r_g0);
    }
  }
}
"#,
    );

    let gpu_hpp = run_standard_equiv_with_opts(
        "tile_wide_cached_outlined",
        &design,
        true,
        true,
        64,
        2,
        20,
        35,
        false,
    );

    for w in [160u32, 256, 512, 1168] {
        assert!(
            gpu_hpp.contains(&format!("neo_sim::WarpWide<{w}> c_")),
            "expected tile field WarpWide<{w}> c_* in GPU header"
        );
    }
    assert!(
        gpu_hpp.contains("NEO_GPU_HD NEO_GPU_NOINLINE static void step_gated_"),
        "expected outlined step_gated_ helper in GPU header"
    );
    let sig_start = gpu_hpp.find("NEO_GPU_HD NEO_GPU_NOINLINE static void step_gated_").unwrap();
    let sig_end = gpu_hpp[sig_start..].find('{').unwrap() + sig_start;
    let sig_line = &gpu_hpp[sig_start..sig_end];
    for w in [160u32, 256, 512, 1168] {
        assert!(
            !sig_line.contains(&format!("neo_sim::param_t<{w}>")),
            "tile-backed >128b cached wire ({w}b) should not be passed in step_gated params: {sig_line}"
        );
    }
}

