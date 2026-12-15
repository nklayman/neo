//! Exhaustive bit-accurate tests for wide `neo_sim::slice`, `set_slice`, `set_slice_in_place`,
//! and `ashr` across aligned, unaligned, word-straddling, and top-bit
//! boundaries.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use neo_check::check_program;
use neo_elab::elaborate;
use neo_ir::verify_design;
use neo_sim::{SimOptions, emit_sim_with_report};
use neo_workspace::{MemorySourceProvider, Workspace};

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        let id = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("neo_sim_{prefix}_{}_{id}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn emit_runtime_header() -> String {
    let source = r#"
@top module Dummy(t: Timing) {
  input a(t): Int(8);
  output y(t): Int(8);
} {
  assign {
    y = a;
  }
}
"#;
    let provider = MemorySourceProvider::new().with_file("/proj/src/main.neo", source);
    let mut ws = Workspace::new();
    let prog = ws
        .load_program(Path::new("/proj/src/main.neo"), Path::new("/proj/src"), &provider)
        .expect("load_program");
    let checked = check_program(&prog);
    assert!(!checked.has_errors());
    let design = elaborate(&prog, &checked).design.expect("elaborate");
    verify_design(&design).expect("verify_design");
    let (hpp, _) = emit_sim_with_report(&design, &SimOptions::default()).expect("emit_sim");
    hpp
}

#[test]
fn wide_slices_and_arithmetic_shifts_match_bit_reference() {
    let hpp = emit_runtime_header();
    let dir = TempDir::new("wide_slices");
    fs::write(dir.0.join("Dummy.sim.hpp"), hpp).expect("write header");

    let test_cpp = r#"
#include "Dummy.sim.hpp"
#include <cstdint>
#include <iostream>

using namespace neo_sim;

template <uint32_t W>
static BitVec<W> pattern(uint64_t seed) {
  BitVec<W> v{};
  uint64_t s = seed;
  for (size_t i = 0; i < BitVec<W>::NW; ++i) {
    s = s * 6364136223846793005ULL + 1442695040888963407ULL;
    v.w[i] = s ^ (s >> 29);
  }
  v.mask_top();
  return v;
}

template <uint32_t W>
static storage_t<W> scalar_pattern(uint64_t seed) {
  if constexpr (W <= 64) {
    uint64_t s = seed * 6364136223846793005ULL + 1442695040888963407ULL;
    return mask<W>(static_cast<storage_t<W>>(s ^ (s >> 17)));
  } else if constexpr (W <= 128) {
    uint64_t lo = seed * 6364136223846793005ULL + 1ULL;
    uint64_t hi = (seed ^ 0x9e3779b97f4a7c15ULL) * 2862933555777941757ULL + 3ULL;
    return mask<W>(make_u128(hi, lo));
  } else {
    return pattern<W>(seed);
  }
}

template <uint32_t W>
static bool bit_of(const storage_t<W>& v, uint32_t i) {
  if constexpr (W <= 64) {
    return ((static_cast<uint64_t>(v) >> i) & 1ULL) != 0;
  } else if constexpr (W <= 128) {
    return ((static_cast<u128_t>(v) >> i) & 1U) != 0;
  } else {
    return v.get_bit(i);
  }
}

template <uint32_t W>
static void set_bit_of(storage_t<W>& v, uint32_t i, bool b) {
  if constexpr (W <= 64) {
    uint64_t x = static_cast<uint64_t>(v);
    if (b) x |= (1ULL << i);
    else x &= ~(1ULL << i);
    v = mask<W>(static_cast<storage_t<W>>(x));
  } else if constexpr (W <= 128) {
    u128_t x = v;
    if (b) x |= (u128_t(1) << i);
    else x &= ~(u128_t(1) << i);
    v = mask<W>(x);
  } else {
    v.set_bit(i, b);
  }
}

template <uint32_t SrcW, uint32_t OutW, uint32_t Lo>
static void check_case(uint64_t seed) {
  constexpr uint32_t Hi = Lo + OutW - 1;
  auto src = pattern<SrcW>(seed);

  // Reference slice via bit-by-bit copy
  storage_t<OutW> ref_slice{};
  for (uint32_t i = 0; i < OutW; ++i) {
    set_bit_of<OutW>(ref_slice, i, src.get_bit(Lo + i));
  }
  auto got_slice = slice<SrcW, Hi, Lo>(src);
  if (got_slice != ref_slice) {
    std::cerr << "slice mismatch SrcW=" << SrcW << " OutW=" << OutW << " Lo=" << Lo << "\n";
    std::exit(1);
  }

  // Reference set_slice via bit-by-bit update
  auto val = scalar_pattern<OutW>(seed ^ 0xdeadbeefULL);
  BitVec<SrcW> ref_dst = src;
  for (uint32_t i = 0; i < OutW; ++i) {
    ref_dst.set_bit(Lo + i, bit_of<OutW>(val, i));
  }
  ref_dst.mask_top();

  BitVec<SrcW> got_ip = src;
  set_slice_in_place<SrcW, Lo, OutW>(got_ip, val);
  if (got_ip != ref_dst) {
    std::cerr << "set_slice_in_place mismatch SrcW=" << SrcW << " SW=" << OutW << " Lo=" << Lo << "\n";
    std::exit(2);
  }

  BitVec<SrcW> got_cp = set_slice<SrcW, Lo, OutW>(src, val);
  if (got_cp != ref_dst) {
    std::cerr << "set_slice mismatch SrcW=" << SrcW << " SW=" << OutW << " Lo=" << Lo << "\n";
    std::exit(3);
  }

  // Round-trip: slicing back what we just wrote must return val.
  auto rt = slice<SrcW, Hi, Lo>(got_ip);
  if (rt != val) {
    std::cerr << "round-trip mismatch SrcW=" << SrcW << " W=" << OutW << " Lo=" << Lo << "\n";
    std::exit(4);
  }
}

template <uint32_t SrcW, uint32_t W>
static void check_offsets() {
  for (uint64_t seed = 1; seed <= 3; ++seed) {
    check_case<SrcW, W, 0>(seed);
    if constexpr (1 + W <= SrcW) check_case<SrcW, W, 1>(seed);
    if constexpr (31 + W <= SrcW) check_case<SrcW, W, 31>(seed);
    if constexpr (32 + W <= SrcW) check_case<SrcW, W, 32>(seed);
    if constexpr (35 + W <= SrcW) check_case<SrcW, W, 35>(seed);
    if constexpr (63 + W <= SrcW) check_case<SrcW, W, 63>(seed);
    if constexpr (64 + W <= SrcW) check_case<SrcW, W, 64>(seed);
    if constexpr (65 + W <= SrcW) check_case<SrcW, W, 65>(seed);
    if constexpr (127 + W <= SrcW) check_case<SrcW, W, 127>(seed);
    if constexpr (128 + W <= SrcW) check_case<SrcW, W, 128>(seed);
    if constexpr (129 + W <= SrcW) check_case<SrcW, W, 129>(seed);
    check_case<SrcW, W, SrcW - W>(seed);
  }
}

template <uint32_t W>
static void check_ashr() {
  for (bool negative : {false, true}) {
    auto src = pattern<W>(42);
    src.set_bit(W - 1, negative);
    for (uint64_t sh = 0; sh <= W + 1; ++sh) {
      BitVec<W> expected{};
      for (uint32_t bit = 0; bit < W; ++bit) {
        expected.set_bit(bit, bit + sh < W ? src.get_bit(bit + sh) : negative);
      }
      if (ashr<W>(src, sh) != expected) {
        std::cerr << "ashr mismatch W=" << W << " sh=" << sh << " negative=" << negative << "\n";
        std::exit(5);
      }
    }
  }
}

// Verify constexpr usability.
constexpr bool check_constexpr() {
  BitVec<257> v{};
  set_slice_in_place<257, 35, 35>(v, uint64_t(0x5a5a5a5a5ULL));
  auto out = slice<257, 69, 35>(v);
  return out == uint64_t(0x5a5a5a5a5ULL);
}
static_assert(check_constexpr());

int main() {
  check_ashr<129>();
  check_ashr<191>();
  check_ashr<192>();
  check_ashr<256>();
  check_ashr<257>();
  check_ashr<1120>();
  check_offsets<257, 1>();
  check_offsets<257, 5>();
  check_offsets<257, 32>();
  check_offsets<257, 35>();
  check_offsets<257, 63>();
  check_offsets<257, 64>();
  check_offsets<257, 65>();
  check_offsets<257, 66>();
  check_offsets<257, 96>();
  check_offsets<257, 127>();
  check_offsets<257, 128>();
  check_offsets<257, 129>();
  check_offsets<257, 160>();
  check_offsets<257, 192>();
  check_offsets<257, 193>();
  check_offsets<257, 256>();
  check_offsets<320, 32>();
  check_offsets<320, 64>();
  check_offsets<320, 128>();
  check_offsets<320, 192>();
  check_offsets<1120, 35>();
  check_offsets<1120, 64>();
  check_offsets<1120, 128>();
  check_offsets<1120, 195>();
  return 0;
}
"#;
    let cpp_path = dir.0.join("test_wide_slices.cpp");
    let bin_path = dir.0.join("test_wide_slices");
    fs::write(&cpp_path, test_cpp).expect("write cpp");

    let compile = Command::new("c++")
        .args(["-O3", "-std=c++20", "-Wall", "-Wextra", "-Werror", "-I"])
        .arg(&dir.0)
        .arg(&cpp_path)
        .arg("-o")
        .arg(&bin_path)
        .output()
        .expect("run c++");
    assert!(
        compile.status.success(),
        "c++ compile failed:\n{}\n{}",
        String::from_utf8_lossy(&compile.stdout),
        String::from_utf8_lossy(&compile.stderr)
    );

    let run = Command::new(&bin_path).output().expect("run test binary");
    assert!(
        run.status.success(),
        "test binary failed:\n{}\n{}",
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr)
    );
}
