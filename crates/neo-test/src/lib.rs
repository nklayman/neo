//! Type-safe Rust hardware unit-testing framework for Neo (`neo-test`).
//!
//! Features:
//! - Compile-time Rust hardware types generated directly from `.neo` designs (`Enum`, `Struct`,
//!   tagged `Union`, `HwOption<T>`, signed `Int`, unsigned `Bits`, tuples, arrays, and wide >128-bit
//!   vectors) via [`neo_dut!`] or [`Builder`].
//! - Native in-process C++20 fused simulation (`FastSim`) with zero tracing overhead on passing runs.
//! - **Dynamic waveform generation on failure**: when an assertion panics, [`SimRuntime::drop`]
//!   automatically replays the exact recorded stimulus through an unfused traced simulator
//!   (`TraceSim`) and writes a rich typed `.neowave` (and optional `.vcd`) file ready to open in
//!   VS Code or inspect with `neo wave`.

use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

pub use neo_sim::{
    NeoWaveHeader, NeoWaveScope, NeoWaveScopeSignal, RustBindgenOptions, RustBindings,
    emit_rust_bindings, format_neowave_table, neowave_to_vcd, parse_neowave,
};
pub use neo_test_macros::neo_dut;

// ============================================================================
// Arbitrary-width LSB-first bit buffer & Rust hardware value wrappers
// ============================================================================

/// LSB-first bit buffer used to pack/unpack arbitrary-width Neo `HwType` values across the C ABI.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct BitBuf {
    width: u32,
    words: Vec<u64>,
}

impl BitBuf {
    pub fn zeroed(width: u32) -> Self {
        let nw = (width as usize).div_ceil(64).max(1);
        Self {
            width,
            words: vec![0u64; nw],
        }
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn words(&self) -> &[u64] {
        &self.words
    }

    pub fn words_mut(&mut self) -> &mut [u64] {
        &mut self.words
    }

    pub fn zero_range(&mut self, lo: u32, width: u32) {
        let mut remaining = width;
        let mut pos = lo;
        while remaining > 0 {
            let chunk = remaining.min(64);
            self.set_u64(pos, chunk, 0);
            pos += chunk;
            remaining -= chunk;
        }
    }

    pub fn get_u64(&self, lo: u32, width: u32) -> u64 {
        if width == 0 {
            return 0;
        }
        debug_assert!(width <= 64);
        let word_idx = (lo / 64) as usize;
        let bit_off = lo % 64;
        let lo_part = self.words.get(word_idx).copied().unwrap_or(0) >> bit_off;
        let raw = if bit_off + width > 64 {
            let hi_part = self.words.get(word_idx + 1).copied().unwrap_or(0);
            lo_part | (hi_part << (64 - bit_off))
        } else {
            lo_part
        };
        if width == 64 {
            raw
        } else {
            raw & ((1u64 << width) - 1)
        }
    }

    pub fn set_u64(&mut self, lo: u32, width: u32, val: u64) {
        if width == 0 {
            return;
        }
        debug_assert!(width <= 64);
        let mask = if width == 64 {
            u64::MAX
        } else {
            (1u64 << width) - 1
        };
        let v = val & mask;
        let word_idx = (lo / 64) as usize;
        let bit_off = lo % 64;
        if word_idx < self.words.len() {
            let lo_mask = mask << bit_off;
            self.words[word_idx] = (self.words[word_idx] & !lo_mask) | (v << bit_off);
        }
        if bit_off + width > 64 && word_idx + 1 < self.words.len() {
            let spill = bit_off + width - 64;
            let hi_mask = (1u64 << spill) - 1;
            self.words[word_idx + 1] =
                (self.words[word_idx + 1] & !hi_mask) | ((v >> (64 - bit_off)) & hi_mask);
        }
    }

    pub fn get_u128(&self, lo: u32, width: u32) -> u128 {
        if width <= 64 {
            return u128::from(self.get_u64(lo, width));
        }
        let lo_w = self.get_u64(lo, 64);
        let hi_w = self.get_u64(lo + 64, width - 64);
        u128::from(lo_w) | (u128::from(hi_w) << 64)
    }

    pub fn set_u128(&mut self, lo: u32, width: u32, val: u128) {
        if width <= 64 {
            self.set_u64(lo, width, val as u64);
            return;
        }
        self.set_u64(lo, 64, val as u64);
        self.set_u64(lo + 64, width - 64, (val >> 64) as u64);
    }

    pub fn get_i64(&self, lo: u32, width: u32) -> i64 {
        if width == 0 {
            return 0;
        }
        let raw = self.get_u64(lo, width);
        if width >= 64 {
            raw as i64
        } else {
            let shift = 64 - width;
            ((raw << shift) as i64) >> shift
        }
    }

    pub fn set_i64(&mut self, lo: u32, width: u32, val: i64) {
        self.set_u64(lo, width, val as u64);
    }

    pub fn get_i128(&self, lo: u32, width: u32) -> i128 {
        if width == 0 {
            return 0;
        }
        let raw = self.get_u128(lo, width);
        if width >= 128 {
            raw as i128
        } else {
            let shift = 128 - width;
            ((raw << shift) as i128) >> shift
        }
    }

    pub fn set_i128(&mut self, lo: u32, width: u32, val: i128) {
        self.set_u128(lo, width, val as u128);
    }
}

/// Neo's built-in `Option(T)` hardware tagged union (`Invalid = 0`, `Valid(T) = 1`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum HwOption<T> {
    #[default]
    Invalid,
    Valid(T),
}

impl<T> HwOption<T> {
    pub const fn is_valid(&self) -> bool {
        matches!(self, Self::Valid(_))
    }

    pub const fn is_invalid(&self) -> bool {
        matches!(self, Self::Invalid)
    }

    pub fn unwrap(self) -> T {
        match self {
            Self::Valid(v) => v,
            Self::Invalid => panic!("called `HwOption::unwrap()` on `HwOption::Invalid`"),
        }
    }

    pub fn into_option(self) -> Option<T> {
        match self {
            Self::Valid(v) => Some(v),
            Self::Invalid => None,
        }
    }
}

impl<T> From<Option<T>> for HwOption<T> {
    fn from(opt: Option<T>) -> Self {
        match opt {
            Some(v) => Self::Valid(v),
            None => Self::Invalid,
        }
    }
}

impl<T> From<HwOption<T>> for Option<T> {
    fn from(opt: HwOption<T>) -> Self {
        opt.into_option()
    }
}

/// Fixed-capacity `Copy` unsigned bitvector for wide Neo `Bits(W)` signals (`129 <= W <= 1024`).
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct WideBits<const W: u32> {
    words: [u64; 16],
}

impl<const W: u32> Default for WideBits<W> {
    fn default() -> Self {
        Self { words: [0; 16] }
    }
}

impl<const W: u32> WideBits<W> {
    pub const WIDTH: u32 = W;

    pub fn from_u64(v: u64) -> Self {
        let mut s = Self::default();
        s.words[0] = v;
        s.mask_top();
        s
    }

    pub fn from_u128(v: u128) -> Self {
        let mut s = Self::default();
        s.words[0] = v as u64;
        s.words[1] = (v >> 64) as u64;
        s.mask_top();
        s
    }

    pub fn from_words(words: &[u64]) -> Self {
        let mut s = Self::default();
        let n = words.len().min(16);
        s.words[..n].copy_from_slice(&words[..n]);
        s.mask_top();
        s
    }

    pub fn words(&self) -> &[u64] {
        let nw = (W as usize).div_ceil(64).min(16);
        &self.words[..nw]
    }

    pub fn from_hex(hex: &str) -> Result<Self, String> {
        let clean = hex.trim().trim_start_matches("0x").trim_start_matches("0X");
        let mut s = Self::default();
        let mut bit = 0u32;
        for ch in clean.chars().rev() {
            if ch == '_' {
                continue;
            }
            let d = ch
                .to_digit(16)
                .ok_or_else(|| format!("invalid hex digit `{ch}`"))?;
            for b in 0..4 {
                if bit < W && ((d >> b) & 1) != 0 {
                    let wi = (bit / 64) as usize;
                    if wi < 16 {
                        s.words[wi] |= 1u64 << (bit % 64);
                    }
                }
                bit += 1;
            }
        }
        s.mask_top();
        Ok(s)
    }

    pub fn to_hex(&self) -> String {
        let nibbles = W.div_ceil(4);
        let mut out = String::with_capacity(nibbles as usize + 2);
        out.push_str("0x");
        let mut started = false;
        for ni in (0..nibbles).rev() {
            let mut nib = 0u8;
            for b in 0..4 {
                let bit = ni * 4 + b;
                if bit < W {
                    let wi = (bit / 64) as usize;
                    if wi < 16 && ((self.words[wi] >> (bit % 64)) & 1) != 0 {
                        nib |= 1 << b;
                    }
                }
            }
            if nib != 0 || started || ni == 0 {
                started = true;
                out.push(char::from_digit(u32::from(nib), 16).unwrap());
            }
        }
        out
    }

    fn mask_top(&mut self) {
        let nw = (W as usize).div_ceil(64).min(16);
        for w in &mut self.words[nw..] {
            *w = 0;
        }
        let rem = W % 64;
        if rem != 0 && nw > 0 {
            self.words[nw - 1] &= (1u64 << rem) - 1;
        }
    }

    pub fn pack_into(&self, buf: &mut BitBuf, lo: u32) {
        let mut rem = W;
        let mut wi = 0usize;
        let mut pos = lo;
        while rem > 0 && wi < 16 {
            let chunk = rem.min(64);
            buf.set_u64(pos, chunk, self.words[wi]);
            pos += chunk;
            rem -= chunk;
            wi += 1;
        }
    }

    pub fn unpack_from(buf: &BitBuf, lo: u32) -> Self {
        let mut s = Self::default();
        let mut rem = W;
        let mut wi = 0usize;
        let mut pos = lo;
        while rem > 0 && wi < 16 {
            let chunk = rem.min(64);
            s.words[wi] = buf.get_u64(pos, chunk);
            pos += chunk;
            rem -= chunk;
            wi += 1;
        }
        s.mask_top();
        s
    }
}

impl<const W: u32> fmt::Debug for WideBits<W> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "WideBits<{W}>({})", self.to_hex())
    }
}

impl<const W: u32> fmt::Display for WideBits<W> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

/// Fixed-capacity `Copy` signed two's-complement bitvector for wide Neo `Int(W)` signals (`129 <= W <= 1024`).
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct WideInt<const W: u32> {
    bits: WideBits<W>,
}

impl<const W: u32> Default for WideInt<W> {
    fn default() -> Self {
        Self {
            bits: WideBits::default(),
        }
    }
}

impl<const W: u32> WideInt<W> {
    pub const WIDTH: u32 = W;

    pub fn from_i64(v: i64) -> Self {
        let mut s = Self::default();
        s.bits.words[0] = v as u64;
        if v < 0 {
            let nw = (W as usize).div_ceil(64).min(16);
            for w in &mut s.bits.words[1..nw] {
                *w = u64::MAX;
            }
        }
        s.bits.mask_top();
        s
    }

    pub fn from_words(words: &[u64]) -> Self {
        Self {
            bits: WideBits::from_words(words),
        }
    }

    pub fn from_hex(hex: &str) -> Result<Self, String> {
        Ok(Self {
            bits: WideBits::from_hex(hex)?,
        })
    }

    pub fn to_hex(&self) -> String {
        self.bits.to_hex()
    }

    pub fn words(&self) -> &[u64] {
        self.bits.words()
    }

    pub fn pack_into(&self, buf: &mut BitBuf, lo: u32) {
        self.bits.pack_into(buf, lo);
    }

    pub fn unpack_from(buf: &BitBuf, lo: u32) -> Self {
        Self {
            bits: WideBits::unpack_from(buf, lo),
        }
    }
}

impl<const W: u32> fmt::Debug for WideInt<W> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "WideInt<{W}>({})", self.to_hex())
    }
}

impl<const W: u32> fmt::Display for WideInt<W> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

// ============================================================================
// POSIX dynamic shared library loader for zero-IPC in-process C++20 sims
// ============================================================================

#[cfg(unix)]
unsafe extern "C" {
    fn dlopen(filename: *const c_char, flags: c_int) -> *mut c_void;
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    fn dlclose(handle: *mut c_void) -> c_int;
    fn dlerror() -> *const c_char;
}

#[cfg(unix)]
const RTLD_NOW: c_int = 0x0002;

type FnNew = unsafe extern "C" fn() -> *mut c_void;
type FnFree = unsafe extern "C" fn(*mut c_void);
type FnSetPort = unsafe extern "C" fn(*mut c_void, u32, *const u64, u32);
type FnGetPort = unsafe extern "C" fn(*const c_void, u32, *mut u64, u32);
type FnEvalComb = unsafe extern "C" fn(*mut c_void);
type FnStep = unsafe extern "C" fn(*mut c_void, u32);
type FnTakeAssertion = unsafe extern "C" fn(*mut c_void) -> *const c_char;
type FnReplayTrace = unsafe extern "C" fn(
    *const u8,
    *const u32,
    *const u32,
    *const u32,
    u64,
    *const u64,
    *const c_char,
    *const c_char,
) -> c_int;

/// Loaded compiled C++20 dual (`FastSim` + `TraceSim`) shared library.
pub struct SimLibrary {
    _dl_handle: *mut c_void,
    sim_new: FnNew,
    sim_free: FnFree,
    sim_set_port: FnSetPort,
    sim_get_port: FnGetPort,
    sim_eval_comb: FnEvalComb,
    sim_step: FnStep,
    sim_step_reset: FnStep,
    sim_step_checked: FnStep,
    sim_take_assertion: Option<FnTakeAssertion>,
    sim_replay_trace: FnReplayTrace,
}

// Safety: all resolved function pointers are stateless C symbols safe to call from any thread
// on distinct simulator handles.
unsafe impl Send for SimLibrary {}
unsafe impl Sync for SimLibrary {}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

impl SimLibrary {
    /// Compiles `cpp_source` into a hash-cached shared library (if not already cached) and loads it.
    pub fn compile_and_load(top_name: &str, cpp_source: &str) -> Result<Self, String> {
        let hash = fnv1a_64(cpp_source.as_bytes());
        let cache_dir = std::env::temp_dir().join("neo-test-cache");
        fs::create_dir_all(&cache_dir)
            .map_err(|e| format!("failed to create neo-test cache dir: {e}"))?;

        let ext = if cfg!(target_os = "macos") {
            "dylib"
        } else {
            "so"
        };
        let so_path = cache_dir.join(format!("libneo_{top_name}_{hash:016x}.{ext}"));

        if !so_path.exists() {
            let pid = std::process::id();
            let tid = format!("{:?}", std::thread::current().id())
                .chars()
                .filter(|c| c.is_ascii_alphanumeric())
                .collect::<String>();
            let tmp_cpp = cache_dir.join(format!("neo_{top_name}_{hash:016x}_{pid}_{tid}.cpp"));
            let tmp_so = cache_dir.join(format!("libneo_{top_name}_{hash:016x}_{pid}_{tid}.{ext}"));

            fs::write(&tmp_cpp, cpp_source.as_bytes())
                .map_err(|e| format!("failed to write simulator C++ source: {e}"))?;

            let mut compiled = false;
            let mut last_err = String::new();
            for cxx in ["clang++", "g++", "c++"] {
                let res = Command::new(cxx)
                    .args([
                        "-O2",
                        "-std=c++20",
                        "-shared",
                        "-fPIC",
                        "-Wno-pragma-once-outside-header",
                    ])
                    .arg(&tmp_cpp)
                    .arg("-o")
                    .arg(&tmp_so)
                    .output();
                match res {
                    Ok(out) if out.status.success() => {
                        compiled = true;
                        break;
                    }
                    Ok(out) => {
                        last_err = format!(
                            "{cxx} failed compiling `{top_name}`:\n{}",
                            String::from_utf8_lossy(&out.stderr)
                        );
                        break;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        last_err = format!("compiler `{cxx}` not found");
                        continue;
                    }
                    Err(e) => {
                        last_err = format!("failed invoking `{cxx}`: {e}");
                        break;
                    }
                }
            }
            let _ = fs::remove_file(&tmp_cpp);
            if !compiled {
                let _ = fs::remove_file(&tmp_so);
                return Err(last_err);
            }
            // Atomic rename so concurrent test threads never observe a half-written .so.
            if let Err(e) = fs::rename(&tmp_so, &so_path) {
                let _ = fs::remove_file(&tmp_so);
                if !so_path.exists() {
                    return Err(format!("failed to move compiled shared library: {e}"));
                }
            }
        }

        Self::load_shared(&so_path)
    }

    #[cfg(unix)]
    fn load_shared(path: &Path) -> Result<Self, String> {
        struct DlGuard(*mut c_void);
        impl Drop for DlGuard {
            fn drop(&mut self) {
                if !self.0.is_null() {
                    unsafe {
                        dlclose(self.0);
                    }
                }
            }
        }

        let c_path = CString::new(path.to_string_lossy().as_bytes())
            .map_err(|_| "invalid shared library path".to_string())?;
        unsafe {
            let handle = dlopen(c_path.as_ptr(), RTLD_NOW);
            if handle.is_null() {
                let err = dlerror();
                let msg = if err.is_null() {
                    "unknown dlopen error".to_string()
                } else {
                    CStr::from_ptr(err).to_string_lossy().into_owned()
                };
                return Err(format!("dlopen({}) failed: {msg}", path.display()));
            }
            let mut guard = DlGuard(handle);
            macro_rules! load_sym {
                ($name:literal, $ty:ty) => {{
                    let cname = CString::new($name).unwrap();
                    let ptr = dlsym(guard.0, cname.as_ptr());
                    if ptr.is_null() {
                        return Err(format!("missing symbol `{}` in {}", $name, path.display()));
                    }
                    std::mem::transmute::<*mut c_void, $ty>(ptr)
                }};
            }
            // Only models containing clocked assertions export this symbol.
            let take = dlsym(guard.0, c"neo_sim_take_assertion".as_ptr());
            let sim_new = load_sym!("neo_sim_new", FnNew);
            let sim_free = load_sym!("neo_sim_free", FnFree);
            let sim_set_port = load_sym!("neo_sim_set_port", FnSetPort);
            let sim_get_port = load_sym!("neo_sim_get_port", FnGetPort);
            let sim_eval_comb = load_sym!("neo_sim_eval_comb", FnEvalComb);
            let sim_step = load_sym!("neo_sim_step", FnStep);
            let sim_step_reset = load_sym!("neo_sim_step_reset", FnStep);
            let sim_step_checked = load_sym!("neo_sim_step_checked", FnStep);
            let sim_replay_trace = load_sym!("neo_sim_replay_trace", FnReplayTrace);
            let raw_handle = std::mem::replace(&mut guard.0, std::ptr::null_mut());
            Ok(Self {
                sim_take_assertion: (!take.is_null())
                    .then(|| std::mem::transmute::<*mut c_void, FnTakeAssertion>(take)),
                _dl_handle: raw_handle,
                sim_new,
                sim_free,
                sim_set_port,
                sim_get_port,
                sim_eval_comb,
                sim_step,
                sim_step_reset,
                sim_step_checked,
                sim_replay_trace,
            })
        }
    }

    #[cfg(not(unix))]
    fn load_shared(path: &Path) -> Result<Self, String> {
        Err(format!(
            "loading native simulator shared library `{}` is only supported on Unix targets",
            path.display()
        ))
    }
}

// ============================================================================
// Dynamic waveform configuration & panic-triggered replay runtime
// ============================================================================

/// Controls when a test DUT automatically writes a `.neowave` (and optional `.vcd`) waveform.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaveMode {
    /// Zero waveform overhead on passing runs; automatically replays and writes `.neowave` if
    /// the test panics (e.g. on an `assert_eq!` failure).
    OnFailure,
    /// Always dumps a `.neowave` file when the DUT is dropped, even if the test passes.
    Always,
    /// Disables op recording and automatic waveform generation completely.
    Never,
}

/// Configuration for automatic waveform generation on a [`SimRuntime`].
#[derive(Debug, Clone)]
pub struct WaveConfig {
    pub mode: WaveMode,
    /// Also emit a standard IEEE-1364 `.vcd` alongside `.neowave`.
    pub also_vcd: bool,
    /// Directory where automatic waveforms are written (defaults to `<target>/neo-waves`).
    pub output_dir: Option<PathBuf>,
    /// Override base filename (defaults to the current Rust test name).
    pub test_name: Option<String>,
}

impl Default for WaveConfig {
    fn default() -> Self {
        Self {
            mode: WaveMode::OnFailure,
            also_vcd: false,
            output_dir: None,
            test_name: None,
        }
    }
}

impl WaveConfig {
    pub fn effective_mode(&self) -> WaveMode {
        if let Ok(val) = std::env::var("NEO_WAVE") {
            match val.trim().to_ascii_lowercase().as_str() {
                "1" | "true" | "always" | "yes" => return WaveMode::Always,
                "0" | "false" | "never" | "off" | "no" => return WaveMode::Never,
                "fail" | "on_failure" => return WaveMode::OnFailure,
                _ => {}
            }
        }
        self.mode
    }

    pub fn effective_also_vcd(&self) -> bool {
        if let Ok(val) = std::env::var("NEO_VCD") {
            match val.trim().to_ascii_lowercase().as_str() {
                "1" | "true" | "yes" => return true,
                "0" | "false" | "no" => return false,
                _ => {}
            }
        }
        self.also_vcd
    }

    pub fn effective_output_dir(&self) -> PathBuf {
        if let Some(ref d) = self.output_dir {
            return d.clone();
        }
        if let Ok(d) = std::env::var("NEO_WAVE_DIR")
            && !d.trim().is_empty()
        {
            return PathBuf::from(d);
        }
        if let Ok(d) = std::env::var("CARGO_TARGET_TMPDIR")
            && !d.trim().is_empty()
        {
            return PathBuf::from(d).join("neo-waves");
        }
        PathBuf::from("target").join("neo-waves")
    }
}

/// Live in-process simulator runtime with stimulus recording & automatic panic-triggered waveform replay.
pub struct SimRuntime {
    lib: &'static SimLibrary,
    handle: *mut c_void,
    top_name: &'static str,
    config: WaveConfig,
    record_ops: bool,
    cycle: u64,
    ops_kind: Vec<u8>,
    ops_target: Vec<u32>,
    ops_word_off: Vec<u32>,
    ops_word_len: Vec<u32>,
    words_pool: Vec<u64>,
}

const OP_SET_PORT: u8 = 0;
const OP_STEP: u8 = 1;
const OP_RESET: u8 = 2;
const OP_STEP_CHECKED: u8 = 3;
const OP_EVAL_COMB: u8 = 4;

impl SimRuntime {
    pub fn new(lib: &'static SimLibrary, top_name: &'static str, config: WaveConfig) -> Self {
        let handle = unsafe { (lib.sim_new)() };
        let record_ops = config.effective_mode() != WaveMode::Never;
        Self {
            lib,
            handle,
            top_name,
            config,
            record_ops,
            cycle: 0,
            ops_kind: Vec::new(),
            ops_target: Vec::new(),
            ops_word_off: Vec::new(),
            ops_word_len: Vec::new(),
            words_pool: Vec::new(),
        }
    }

    pub fn cycle(&self) -> u64 {
        self.cycle
    }

    pub fn set_port(&mut self, port_idx: u32, buf: &BitBuf) {
        let words = buf.words();
        unsafe {
            (self.lib.sim_set_port)(self.handle, port_idx, words.as_ptr(), words.len() as u32);
        }
        if self.record_ops {
            let off = self.words_pool.len() as u32;
            self.words_pool.extend_from_slice(words);
            self.ops_kind.push(OP_SET_PORT);
            self.ops_target.push(port_idx);
            self.ops_word_off.push(off);
            self.ops_word_len.push(words.len() as u32);
        }
    }

    pub fn get_port(&self, port_idx: u32, width: u32) -> BitBuf {
        let mut buf = BitBuf::zeroed(width);
        let words = buf.words_mut();
        unsafe {
            (self.lib.sim_get_port)(
                self.handle,
                port_idx,
                words.as_mut_ptr(),
                words.len() as u32,
            );
        }
        buf
    }

    pub fn eval_comb(&mut self) {
        unsafe {
            (self.lib.sim_eval_comb)(self.handle);
        }
        if self.record_ops {
            self.ops_kind.push(OP_EVAL_COMB);
            self.ops_target.push(0);
            self.ops_word_off.push(0);
            self.ops_word_len.push(0);
        }
    }

    pub fn step(&mut self, clk_idx: u32) {
        self.advance(clk_idx, self.lib.sim_step, OP_STEP);
    }

    pub fn step_reset(&mut self, clk_idx: u32) {
        self.advance(clk_idx, self.lib.sim_step_reset, OP_RESET);
    }

    pub fn step_checked(&mut self, clk_idx: u32) {
        self.advance(clk_idx, self.lib.sim_step_checked, OP_STEP_CHECKED);
    }

    fn advance(&mut self, clk_idx: u32, step: FnStep, op: u8) {
        unsafe { step(self.handle, clk_idx) };
        self.cycle += 1;
        if self.record_ops {
            self.ops_kind.push(op);
            self.ops_target.push(clk_idx);
            self.ops_word_off.push(0);
            self.ops_word_len.push(0);
        }
        // Panic on the Rust side after recording the failing edge for waveform replay.
        if let Some(take) = self.lib.sim_take_assertion {
            let ptr = unsafe { take(self.handle) };
            if !ptr.is_null() {
                // The generated C++ returns a static, null-terminated diagnostic.
                let message = unsafe { CStr::from_ptr(ptr) }.to_string_lossy();
                panic!("cycle {}: {message}", self.cycle);
            }
        }
    }

    /// Replays all recorded operations through the unfused traced simulator and writes `.neowave`.
    pub fn export_neowave(&self, path: &Path) -> Result<(), String> {
        self.replay_to_files(Some(path), None)
    }

    /// Replays all recorded operations through the unfused traced simulator and writes `.vcd`.
    pub fn export_vcd(&self, path: &Path) -> Result<(), String> {
        self.replay_to_files(None, Some(path))
    }

    fn replay_to_files(&self, neowave: Option<&Path>, vcd: Option<&Path>) -> Result<(), String> {
        if let Some(p) = neowave
            && let Some(parent) = p.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)
                .map_err(|e| format!("failed to create dir `{}`: {e}", parent.display()))?;
        }
        if let Some(p) = vcd
            && let Some(parent) = p.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)
                .map_err(|e| format!("failed to create dir `{}`: {e}", parent.display()))?;
        }
        let nw_c = neowave
            .map(|p| CString::new(p.to_string_lossy().as_bytes()).map_err(|_| "invalid path"))
            .transpose()?;
        let vcd_c = vcd
            .map(|p| CString::new(p.to_string_lossy().as_bytes()).map_err(|_| "invalid path"))
            .transpose()?;

        let rc = unsafe {
            (self.lib.sim_replay_trace)(
                self.ops_kind.as_ptr(),
                self.ops_target.as_ptr(),
                self.ops_word_off.as_ptr(),
                self.ops_word_len.as_ptr(),
                self.ops_kind.len() as u64,
                self.words_pool.as_ptr(),
                nw_c.as_ref().map_or(std::ptr::null(), |c| c.as_ptr()),
                vcd_c.as_ref().map_or(std::ptr::null(), |c| c.as_ptr()),
            )
        };
        if rc != 0 {
            return Err(format!("neo_sim_replay_trace failed with code {rc}"));
        }
        Ok(())
    }

    fn resolved_base_name(&self) -> String {
        let raw = self
            .config
            .test_name
            .clone()
            .or_else(|| std::thread::current().name().map(ToString::to_string))
            .unwrap_or_else(|| self.top_name.to_string());
        let mut s = String::with_capacity(raw.len());
        for ch in raw.chars() {
            if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
                s.push(ch);
            } else {
                s.push('_');
            }
        }
        if s.is_empty() {
            self.top_name.to_string()
        } else {
            s
        }
    }
}

impl Drop for SimRuntime {
    fn drop(&mut self) {
        let mode = self.config.effective_mode();
        let panicked = std::thread::panicking();
        let should_dump = match mode {
            WaveMode::Always => true,
            WaveMode::OnFailure => panicked,
            WaveMode::Never => false,
        };
        if should_dump && self.record_ops {
            let dir = self.config.effective_output_dir();
            let base = self.resolved_base_name();
            let nw_path = dir.join(format!("{base}.neowave"));
            let vcd_path = if self.config.effective_also_vcd() {
                Some(dir.join(format!("{base}.vcd")))
            } else {
                None
            };
            match self.replay_to_files(Some(&nw_path), vcd_path.as_deref()) {
                Ok(()) => {
                    let reason = if panicked {
                        format!("Test panicked at cycle {}", self.cycle)
                    } else {
                        format!("Waveform dumped at cycle {}", self.cycle)
                    };
                    eprintln!("\n[neo-test] {reason} ({}):", self.top_name);
                    eprintln!("  .neowave: {}", nw_path.display());
                    if let Some(ref vp) = vcd_path {
                        eprintln!("  .vcd:     {}", vp.display());
                    }
                    eprintln!("  Inspect:  neo wave {}", nw_path.display());
                }
                Err(err) => {
                    eprintln!("[neo-test] warning: failed to dump failure waveform: {err}");
                }
            }
        }
        unsafe {
            (self.lib.sim_free)(self.handle);
        }
    }
}

// ============================================================================
// `build.rs` codegen helper (`neo_test::Builder`)
// ============================================================================

/// Helper for generating typed Rust simulator bindings into `OUT_DIR` from `build.rs`.
pub struct Builder {
    path: PathBuf,
    top: Option<String>,
    out_file: Option<PathBuf>,
}

impl Builder {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            top: None,
            out_file: None,
        }
    }

    pub fn top(mut self, module: impl Into<String>) -> Self {
        self.top = Some(module.into());
        self
    }

    pub fn out_file(mut self, path: impl Into<PathBuf>) -> Self {
        self.out_file = Some(path.into());
        self
    }

    /// Elaborates the Neo design and writes the generated Rust bindings (returning the output path).
    pub fn build(self) -> Result<PathBuf, String> {
        let provider = neo_workspace::PhysicalSourceProvider::new();
        let mut ws = neo_workspace::Workspace::new();
        let (_cfg, prog) = ws
            .load_project(&self.path, &provider, None)
            .map_err(|e| format!("failed to load `{}`: {e}", self.path.display()))?;
        let checked = neo_check::check_program(&prog);
        if checked.diagnostics.iter().any(|d| d.severity.is_error()) {
            let fmt = neo_diag::DiagnosticFormatter::new(false);
            return Err(fmt.format_all(&checked.diagnostics, ws.source_db()));
        }
        let elab = neo_elab::elaborate_with_top(&prog, &checked, self.top.as_deref());
        let Some(design) = elab.design else {
            let fmt = neo_diag::DiagnosticFormatter::new(false);
            return Err(fmt.format_all(&elab.diagnostics, ws.source_db()));
        };
        neo_ir::verify_design(&design).map_err(|e| format!("IR verification failed: {e:?}"))?;
        let bindings = emit_rust_bindings(&design, &RustBindgenOptions::default())
            .map_err(|e| e.to_string())?;

        let dest = if let Some(out) = self.out_file {
            out
        } else {
            let out_dir = PathBuf::from(
                std::env::var("OUT_DIR")
                    .map_err(|_| "OUT_DIR not set; specify `.out_file(...)`")?,
            );
            out_dir.join(format!("{}_sim.rs", bindings.top_name.to_lowercase()))
        };
        if let Some(parent) = dest.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)
                .map_err(|e| format!("failed to create `{}`: {e}", parent.display()))?;
        }
        fs::write(&dest, bindings.rust_code.as_bytes())
            .map_err(|e| format!("failed to write `{}`: {e}", dest.display()))?;

        // Emit cargo rerun hints if running inside build.rs
        if std::env::var_os("OUT_DIR").is_some() {
            println!("cargo:rerun-if-changed={}", self.path.display());
        }
        Ok(dest)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::io::Write;
    use std::process::Stdio;

    #[test]
    fn load_shared_returns_err_and_closes_handle_on_missing_symbol() {
        let dir = std::env::temp_dir().join("neo-test-unit");
        fs::create_dir_all(&dir).expect("create temp dir");
        let ext = if cfg!(target_os = "macos") {
            "dylib"
        } else {
            "so"
        };
        let stub_path = dir.join(format!("missing_syms_{}.{ext}", std::process::id()));
        struct RemoveOnDrop(PathBuf);
        impl Drop for RemoveOnDrop {
            fn drop(&mut self) {
                let _ = fs::remove_file(&self.0);
            }
        }
        let _guard = RemoveOnDrop(stub_path.clone());

        let mut child = Command::new("c++")
            .args(["-shared", "-x", "c++", "-", "-o"])
            .arg(&stub_path)
            .stdin(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn c++");
        child
            .stdin
            .as_mut()
            .expect("stdin")
            .write_all(b"extern \"C\" int dummy_sym() { return 0; }\n")
            .expect("write stub");
        let output = child.wait_with_output().expect("wait c++");
        assert!(
            output.status.success(),
            "c++ failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );

        let err = SimLibrary::load_shared(&stub_path)
            .err()
            .expect("expected missing symbol error");
        assert!(
            err.contains("missing symbol `neo_sim_new`"),
            "unexpected error: {err}"
        );
    }
}
