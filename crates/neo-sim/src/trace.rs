//! `.neowave` rich typed waveform format, value decoder, and IEEE-1364 `.vcd` exporter.
//!
//! `.neowave` is a lightweight NDJSON format designed for Neo:
//! - Line 1 (header): full design metadata including every traced signal's `HwType` (structs,
//!   enums, tagged unions, `Option(T)`, tuples, arrays), clock domains, `SingleCycle` timing
//!   offsets, and the full module instance `hierarchy` tree (preserving submodule ports via
//!   zero-cost signal aliasing, monomorphized/source module names, and source locations).
//! - Subsequent lines (frames): delta-compressed per-cycle snapshots carrying minimal lowercase
//!   hex strings (lossless for arbitrary bit widths).

use std::collections::HashMap;
use std::fmt::Write as _;

use neo_ir::{HwType, IrLoc};
use serde::{Deserialize, Serialize};

use crate::SimError;
use crate::flatten::{FlatDesign, FlatScope, FlatSigId, FlatTiming};

/// Header line (line 1) of a `.neowave` trace file.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NeoWaveHeader {
    pub format: String,
    pub version: u32,
    pub top: String,
    pub fused: bool,
    pub clocks: Vec<NeoWaveClock>,
    pub signals: Vec<NeoWaveSignal>,
    pub hierarchy: NeoWaveScope,
}

/// A signal reference within a [`NeoWaveScope`] (local signal or aliased module port).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NeoWaveScopeSignal {
    /// Exact unmangled declared signal or port name within this module.
    pub name: String,
    /// Signal role within this module (`PortInput`, `PortOutput`, `Reg`, or `Wire`).
    pub kind: String,
    /// Index into [`NeoWaveHeader::signals`] (the underlying traced value stream).
    /// Multiple scope entries (e.g. parent wire + child port) may alias the same `signal` ID.
    pub signal: u32,
}

/// Hierarchical module instance node preserved in a `.neowave` header.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NeoWaveScope {
    /// Instance name in parent module (equals `NeoWaveHeader::top` for the root scope).
    pub name: String,
    /// Elaborated/monomorphized module name (e.g. `PipelinedAlu_16`).
    pub module: String,
    /// Original `.neo` source module name (e.g. `PipelinedAlu`), omitted when equal to `module`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_module: Option<String>,
    /// Optional source declaration location of this module.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loc: Option<IrLoc>,
    /// Ports and local signals declared in this module instance, in declaration order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub signals: Vec<NeoWaveScopeSignal>,
    /// Child module instances instantiated by this module, in declaration order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub children: Vec<NeoWaveScope>,
}

impl NeoWaveScope {
    /// Returns the original `.neo` source module name (falling back to [`Self::module`]).
    pub fn source_module_name(&self) -> &str {
        self.source_module.as_deref().unwrap_or(&self.module)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NeoWaveClock {
    pub id: u32,
    pub name: String,
    pub reset: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NeoWaveTiming {
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trigger: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub offset: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub clock: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NeoWaveSignal {
    pub id: u32,
    pub name: String,
    pub kind: String,
    pub width: u32,
    pub hw_type: HwType,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timing: Option<NeoWaveTiming>,
}

/// A single delta-encoded cycle frame in a `.neowave` file.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NeoWaveFrame {
    /// Monotonic cycle / event index (`0` = initial state before first clock edge).
    pub c: u64,
    /// Clock name that triggered this step (`None` for initial cycle 0 or combinational update).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clk: Option<String>,
    /// Whether reset was active during this step.
    #[serde(default, skip_serializing_if = "is_false")]
    pub rst: bool,
    /// Changed signals: `[signal_id, minimal_lowercase_hex]`.
    pub d: Vec<(u32, String)>,
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// Builds a [`NeoWaveHeader`] for the subset of signals traced by `neo-sim`.
pub fn build_header(flat: &FlatDesign, traced_signal_ids: &[u32], fused: bool) -> NeoWaveHeader {
    let clocks = flat
        .clocks
        .iter()
        .map(|c| NeoWaveClock {
            id: c.id.0,
            name: c.name.clone(),
            reset: c.reset_port_name.clone(),
        })
        .collect();

    let mut flat_to_trace: HashMap<FlatSigId, u32> = HashMap::with_capacity(traced_signal_ids.len());
    let signals = traced_signal_ids
        .iter()
        .enumerate()
        .map(|(trace_idx, &flat_id)| {
            let trace_id = trace_idx as u32;
            flat_to_trace.insert(FlatSigId(flat_id), trace_id);
            let s = &flat.signals[flat_id as usize];
            let timing = s.timing.as_ref().map(|t| match t {
                FlatTiming::Constant => NeoWaveTiming {
                    kind: "Constant".to_string(),
                    trigger: None,
                    offset: None,
                    clock: None,
                },
                FlatTiming::SingleCycle {
                    trigger,
                    offset,
                    clock,
                } => NeoWaveTiming {
                    kind: "SingleCycle".to_string(),
                    trigger: Some(*trigger),
                    offset: Some(*offset),
                    clock: Some(clock.0),
                },
                FlatTiming::Dynamic { clock } => NeoWaveTiming {
                    kind: "Dynamic".to_string(),
                    trigger: None,
                    offset: None,
                    clock: Some(clock.0),
                },
            });
            let canonical_name = if s.path.is_empty() {
                s.name.clone()
            } else {
                s.path.join(".")
            };
            NeoWaveSignal {
                id: trace_id,
                name: canonical_name,
                kind: format!("{:?}", s.kind),
                width: s.width,
                hw_type: s.hw_type.clone(),
                timing,
            }
        })
        .collect();

    let hierarchy = build_scope(&flat.hierarchy, &flat_to_trace);

    NeoWaveHeader {
        format: "neowave".to_string(),
        version: 1,
        top: flat.top_name.clone(),
        fused,
        clocks,
        signals,
        hierarchy,
    }
}

fn build_scope(scope: &FlatScope, flat_to_trace: &HashMap<FlatSigId, u32>) -> NeoWaveScope {
    let signals = scope
        .signals
        .iter()
        .filter_map(|ss| {
            let &trace_id = flat_to_trace.get(&ss.signal)?;
            Some(NeoWaveScopeSignal {
                name: ss.name.clone(),
                kind: format!("{:?}", ss.kind),
                signal: trace_id,
            })
        })
        .collect();
    let children = scope
        .children
        .iter()
        .map(|c| build_scope(c, flat_to_trace))
        .collect();
    let source_module = if scope.source_module != scope.module {
        Some(scope.source_module.clone())
    } else {
        None
    };
    NeoWaveScope {
        name: scope.name.clone(),
        module: scope.module.clone(),
        source_module,
        loc: scope.loc.clone(),
        signals,
        children,
    }
}

fn validate_scope(scope: &NeoWaveScope, num_signals: usize) -> Result<(), SimError> {
    for ss in &scope.signals {
        if (ss.signal as usize) >= num_signals {
            return Err(SimError::new(format!(
                "invalid .neowave hierarchy: signal `{}` in scope `{}` references out-of-range signal id {} (signals: {})",
                ss.name, scope.name, ss.signal, num_signals
            )));
        }
    }
    for child in &scope.children {
        validate_scope(child, num_signals)?;
    }
    Ok(())
}

/// Parses a `.neowave` text document into its header and delta frames.
pub fn parse_neowave(text: &str) -> Result<(NeoWaveHeader, Vec<NeoWaveFrame>), SimError> {
    let mut lines = text.lines().filter(|l| !l.trim().is_empty());
    let first = lines
        .next()
        .ok_or_else(|| SimError::new("empty .neowave file"))?;
    let header: NeoWaveHeader = serde_json::from_str(first)
        .map_err(|e| SimError::new(format!("invalid .neowave header: {e}")))?;
    if header.format != "neowave" {
        return Err(SimError::new(format!(
            "unexpected waveform format `{}` (expected `neowave`)",
            header.format
        )));
    }
    if header.version != 1 {
        return Err(SimError::new(format!(
            "unsupported .neowave version {} (expected 1)",
            header.version
        )));
    }
    validate_scope(&header.hierarchy, header.signals.len())?;
    let mut frames = Vec::new();
    for (idx, line) in lines.enumerate() {
        let frame: NeoWaveFrame = serde_json::from_str(line).map_err(|e| {
            SimError::new(format!("invalid .neowave frame on line {}: {e}", idx + 2))
        })?;
        frames.push(frame);
    }
    Ok((header, frames))
}

fn emit_vcd_scope(
    scope: &NeoWaveScope,
    header: &NeoWaveHeader,
    codes: &[String],
    out: &mut String,
) {
    let _ = writeln!(out, "$scope module {} $end", scope.name);
    for ssig in &scope.signals {
        if let Some(sig) = header.signals.get(ssig.signal as usize) {
            let var_kind = if ssig.kind == "Reg" { "reg" } else { "wire" };
            let code = &codes[ssig.signal as usize];
            let _ = writeln!(
                out,
                "$var {var_kind} {} {code} {} $end",
                sig.width, ssig.name
            );
        }
    }
    for child in &scope.children {
        emit_vcd_scope(child, header, codes, out);
    }
    out.push_str("$upscope $end\n");
}

/// Formats the hierarchical IEEE-1364 VCD `$scope`/`$var`/`$upscope`/`$enddefinitions` block
/// for `header`. Shared by [`neowave_to_vcd`] and `neo-sim` C++ `open_vcd` emission.
pub fn format_vcd_definitions(header: &NeoWaveHeader) -> String {
    let codes: Vec<String> = (0..header.signals.len()).map(vcd_id).collect();
    let mut out = String::new();
    emit_vcd_scope(&header.hierarchy, header, &codes, &mut out);
    out.push_str("$enddefinitions $end\n");
    out
}

/// Converts a `.neowave` document to standard IEEE-1364 `.vcd` text.
pub fn neowave_to_vcd(text: &str) -> Result<String, SimError> {
    let (header, frames) = parse_neowave(text)?;
    let mut out = String::with_capacity(text.len() * 2);
    out.push_str("$version neo-sim neowave->vcd $end\n");
    out.push_str("$timescale 1ns $end\n");
    out.push_str(&format_vcd_definitions(&header));

    let codes: Vec<String> = (0..header.signals.len()).map(vcd_id).collect();

    let mut cur_vals: Vec<String> = header
        .signals
        .iter()
        .map(|s| "0".repeat(s.width as usize))
        .collect();

    for (fi, frame) in frames.iter().enumerate() {
        let _ = writeln!(out, "#{}", frame.c * 10);
        if fi == 0 {
            out.push_str("$dumpvars\n");
            for &(sid, ref hex) in &frame.d {
                if let Some(sig) = header.signals.get(sid as usize) {
                    cur_vals[sid as usize] = hex_to_bin(hex, sig.width);
                }
            }
            for (sid, sig) in header.signals.iter().enumerate() {
                emit_vcd_val(&mut out, sig.width, &codes[sid], &cur_vals[sid]);
            }
            out.push_str("$end\n");
        } else {
            for &(sid, ref hex) in &frame.d {
                if let Some(sig) = header.signals.get(sid as usize) {
                    let bin = hex_to_bin(hex, sig.width);
                    if bin != cur_vals[sid as usize] {
                        cur_vals[sid as usize] = bin;
                        emit_vcd_val(
                            &mut out,
                            sig.width,
                            &codes[sid as usize],
                            &cur_vals[sid as usize],
                        );
                    }
                }
            }
        }
    }
    Ok(out)
}

fn emit_vcd_val(out: &mut String, width: u32, code: &str, bin: &str) {
    if width == 1 {
        let b = bin.chars().last().unwrap_or('0');
        let _ = writeln!(out, "{b}{code}");
    } else {
        let _ = writeln!(out, "b{bin} {code}");
    }
}

/// Encodes an integer signal index as a compact printable ASCII VCD identifier (`!`..`~`).
pub fn vcd_id(mut idx: usize) -> String {
    let mut chars = Vec::new();
    loop {
        chars.push((b'!' + (idx % 94) as u8) as char);
        idx /= 94;
        if idx == 0 {
            break;
        }
        idx -= 1;
    }
    chars.into_iter().collect()
}

/// Converts a hex string (no `0x` prefix) into an exact `width`-bit MSB-first binary string.
pub fn hex_to_bin(hex: &str, width: u32) -> String {
    let w = width as usize;
    if w == 0 {
        return String::new();
    }
    let trimmed = hex.trim();
    let num_chars = if trimmed.is_ascii() {
        trimmed.len()
    } else {
        trimmed.chars().count()
    };
    let total_bits = num_chars.saturating_mul(4);
    let mut out = String::with_capacity(w);
    if total_bits <= w {
        for _ in 0..(w - total_bits) {
            out.push('0');
        }
        for ch in trimmed.chars() {
            let nib = ch.to_digit(16).unwrap_or(0);
            for bit in (0..4).rev() {
                out.push(if ((nib >> bit) & 1) != 0 { '1' } else { '0' });
            }
        }
    } else {
        let skip_bits = total_bits - w;
        let skip_chars = skip_bits / 4;
        let skip_in_first = skip_bits % 4;
        let mut chars = trimmed.chars().skip(skip_chars);
        if let Some(first_ch) = chars.next() {
            let nib = first_ch.to_digit(16).unwrap_or(0);
            for bit in (0..(4 - skip_in_first)).rev() {
                out.push(if ((nib >> bit) & 1) != 0 { '1' } else { '0' });
            }
        }
        for ch in chars {
            let nib = ch.to_digit(16).unwrap_or(0);
            for bit in (0..4).rev() {
                out.push(if ((nib >> bit) & 1) != 0 { '1' } else { '0' });
            }
        }
    }
    out
}

/// Extracts bits `[lo .. lo + width)` from an MSB-first binary string `bits` (LSB at end).
fn slice_bin(bits: &str, lo: u32, width: u32) -> &str {
    let len = bits.len();
    let end = len.saturating_sub(lo as usize);
    let start = end.saturating_sub(width as usize);
    &bits[start..end]
}

fn bin_to_u128(bits: &str) -> Option<u128> {
    if bits.len() > 128 {
        return None;
    }
    let mut v = 0u128;
    for b in bits.bytes() {
        v = (v << 1) | u128::from(b == b'1');
    }
    Some(v)
}

fn bin_to_hex(bits: &str) -> String {
    let trimmed = bits.trim_start_matches('0');
    if trimmed.is_empty() {
        return "0".to_string();
    }
    let bytes = trimmed.as_bytes();
    let rem = bytes.len() % 4;
    let mut out = String::with_capacity(bytes.len().div_ceil(4));
    if rem != 0 {
        let mut nib = 0u8;
        for &b in &bytes[..rem] {
            nib = (nib << 1) | u8::from(b == b'1');
        }
        out.push(char::from_digit(u32::from(nib), 16).unwrap_or('0'));
    }
    let (chunks, _) = bytes[rem..].as_chunks::<4>();
    for chunk in chunks {
        let mut nib = 0u8;
        for &b in chunk {
            nib = (nib << 1) | u8::from(b == b'1');
        }
        out.push(char::from_digit(u32::from(nib), 16).unwrap_or('0'));
    }
    out
}

/// Decodes a packed minimal-hex hardware value against its [`HwType`] into a human-readable
/// Neo representation (e.g., `Valid({ op: .Add, a: -12, b: 42 })`, `Invalid`, `[0: 1, 1: 2]`).
pub fn format_typed_value(hex: &str, ty: &HwType) -> String {
    let w = ty.width();
    if w == 0 {
        return "()".to_string();
    }
    let bits = hex_to_bin(hex, w);
    format_typed_bits(&bits, ty)
}

fn format_typed_bits(bits: &str, ty: &HwType) -> String {
    match ty {
        HwType::Bits { width } => {
            if *width <= 4 {
                format!("0b{bits}")
            } else {
                format!("0x{}", bin_to_hex(bits))
            }
        }
        HwType::Clock => bits.to_string(),
        HwType::Int { width } => {
            if let Some(u) = bin_to_u128(bits) {
                let w = *width;
                if w == 0 {
                    "0".to_string()
                } else if w < 128 {
                    let sign_bit = 1u128 << (w - 1);
                    if (u & sign_bit) != 0 {
                        let mask = (1u128 << w) - 1;
                        let neg = ((!u) & mask) + 1;
                        format!("-{neg}")
                    } else {
                        format!("{u}")
                    }
                } else {
                    format!("{}", u as i128)
                }
            } else {
                format!("0x{}", bin_to_hex(bits))
            }
        }
        HwType::Enum { variants, .. } => {
            if let Some(v) = bin_to_u128(bits)
                && let Some(var) = variants.iter().find(|var| u128::from(var.value) == v)
            {
                return format!(".{}", var.name);
            }
            format!("0x{}", bin_to_hex(bits))
        }
        HwType::Struct { fields, .. } => {
            let mut parts = Vec::with_capacity(fields.len());
            let mut lo = 0u32;
            for f in fields {
                let fw = f.ty.width();
                let fbits = slice_bin(bits, lo, fw);
                parts.push(format!("{}: {}", f.name, format_typed_bits(fbits, &f.ty)));
                lo += fw;
            }
            format!("{{ {} }}", parts.join(", "))
        }
        HwType::Tuple { elements } => {
            let mut parts = Vec::with_capacity(elements.len());
            let mut lo = 0u32;
            for el in elements {
                let ew = el.width();
                let ebits = slice_bin(bits, lo, ew);
                parts.push(format_typed_bits(ebits, el));
                lo += ew;
            }
            format!("({})", parts.join(", "))
        }
        HwType::Array { element, length } => {
            let ew = element.width();
            let mut parts = Vec::with_capacity(*length as usize);
            for i in 0..*length {
                let ebits = slice_bin(bits, i * ew, ew);
                parts.push(format_typed_bits(ebits, element));
            }
            format!("[{}]", parts.join(", "))
        }
        HwType::Union {
            tag_width,
            variants,
            ..
        } => {
            let tag_bits = slice_bin(bits, 0, *tag_width);
            if let Some(tag_val) = bin_to_u128(tag_bits)
                && let Some(var) = variants.iter().find(|v| u128::from(v.tag) == tag_val)
            {
                return match &var.payload {
                    None => format!(".{}", var.name),
                    Some(pty) => {
                        let pbits = slice_bin(bits, *tag_width, pty.width());
                        format!(".{}({})", var.name, format_typed_bits(pbits, pty))
                    }
                };
            }
            format!("?tag(0x{})", bin_to_hex(bits))
        }
    }
}

/// Renders a `.neowave` trace as a formatted terminal table with rich Neo type decoding.
pub fn format_neowave_table(
    text: &str,
    start_cycle: u64,
    max_cycles: usize,
) -> Result<String, SimError> {
    let (header, frames) = parse_neowave(text)?;
    let mut cur: HashMap<u32, String> = header
        .signals
        .iter()
        .map(|s| (s.id, "0".to_string()))
        .collect();

    let mut out = String::new();
    let _ = writeln!(
        out,
        "NeoWave `{}` (signals: {}, frames: {}, fused: {})",
        header.top,
        header.signals.len(),
        frames.len(),
        header.fused
    );
    let mut shown = 0usize;
    for frame in &frames {
        for (sid, hex) in &frame.d {
            cur.insert(*sid, hex.clone());
        }
        if frame.c < start_cycle {
            continue;
        }
        if shown >= max_cycles {
            break;
        }
        let clk_str = frame.clk.as_deref().unwrap_or("init");
        let rst_str = if frame.rst { " [RST]" } else { "" };
        let _ = writeln!(out, "── cycle {} ({clk_str}){rst_str} ──", frame.c);
        format_scope_table(&header.hierarchy, &header, &cur, 1, &mut out);
        shown += 1;
    }
    Ok(out)
}

fn format_scope_table(
    scope: &NeoWaveScope,
    header: &NeoWaveHeader,
    cur: &HashMap<u32, String>,
    depth: usize,
    out: &mut String,
) {
    let indent = "  ".repeat(depth);
    for ssig in &scope.signals {
        let Some(sig) = header.signals.get(ssig.signal as usize) else {
            continue;
        };
        let hex = cur.get(&sig.id).map(String::as_str).unwrap_or("0");
        let decoded = format_typed_value(hex, &sig.hw_type);
        let timing_tag = match &sig.timing {
            Some(t) if t.kind == "SingleCycle" => {
                format!(" [t+{}]", t.offset.unwrap_or(0))
            }
            _ => String::new(),
        };
        let _ = writeln!(out, "{indent}{:<24}{:<8} = {decoded}", ssig.name, timing_tag);
    }
    for child in &scope.children {
        let _ = writeln!(out, "{indent}{} [{}]:", child.name, child.module);
        format_scope_table(child, header, cur, depth + 1, out);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ref_hex_to_bin(hex: &str, width: u32) -> String {
        let mut full = String::with_capacity(hex.len() * 4);
        for ch in hex.trim().chars() {
            let nib = ch.to_digit(16).unwrap_or(0);
            for bit in (0..4).rev() {
                full.push(if ((nib >> bit) & 1) != 0 { '1' } else { '0' });
            }
        }
        let w = width as usize;
        if full.len() >= w {
            full[full.len() - w..].to_string()
        } else {
            format!("{}{full}", "0".repeat(w - full.len()))
        }
    }

    fn ref_bin_to_hex(bits: &str) -> String {
        let trimmed = bits.trim_start_matches('0');
        if trimmed.is_empty() {
            return "0".to_string();
        }
        let rem = trimmed.len() % 4;
        let padded = if rem == 0 {
            trimmed.to_string()
        } else {
            format!("{}{trimmed}", "0".repeat(4 - rem))
        };
        let mut out = String::with_capacity(padded.len() / 4);
        for chunk in padded.as_bytes().chunks(4) {
            let mut nib = 0u8;
            for &b in chunk {
                nib = (nib << 1) | u8::from(b == b'1');
            }
            out.push(char::from_digit(u32::from(nib), 16).unwrap_or('0'));
        }
        out
    }

    #[test]
    fn hex_to_bin_matches_reference_across_widths_and_edge_cases() {
        let inputs = [
            "",
            "0",
            "1",
            "a",
            "f",
            "1a",
            "  1a\n",
            "deadbeef",
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        ];
        let widths = [0u32, 1, 3, 4, 5, 8, 128, 256];
        for &inp in &inputs {
            for &w in &widths {
                assert_eq!(
                    hex_to_bin(inp, w),
                    ref_hex_to_bin(inp, w),
                    "mismatch for hex={inp:?} width={w}"
                );
            }
        }
        assert_eq!(hex_to_bin("1a", 5), "11010");
        assert_eq!(hex_to_bin("a", 3), "010");
        assert_eq!(hex_to_bin("f", 1), "1");
        assert_eq!(hex_to_bin("1a", 8), "00011010");
        assert_eq!(hex_to_bin("a", 5), "01010");
        assert_eq!(hex_to_bin("  1a\n", 0), "");
    }

    #[test]
    fn bin_to_hex_matches_reference_and_roundtrips_with_hex_to_bin() {
        let bit_cases = [
            "".to_string(),
            "0".to_string(),
            "0000".to_string(),
            "1".to_string(),
            "101".to_string(),
            "1010".to_string(),
            "000101011".to_string(),
            "10101100".repeat(32),
        ];
        for b in &bit_cases {
            assert_eq!(bin_to_hex(b), ref_bin_to_hex(b), "mismatch for bits={b}");
        }

        let hex_cases = [
            "0",
            "5",
            "1a",
            "deadbeef",
            "123456789abcdef0fedcba9876543210",
            "f00dbabe1234567890abcdef112233445566778899aabbccddeeff0011223344",
        ];
        for &hx in &hex_cases {
            let bits = hex_to_bin(hx, 256);
            let rt = bin_to_hex(&bits);
            let expected = hx.trim_start_matches('0');
            let expected = if expected.is_empty() { "0" } else { expected };
            assert_eq!(rt, expected);
        }
    }
}
