//! GPU simulation code generator and host CUDA Driver runtime (`--format sim-gpu`).
//!
//! Emits a self-contained header (`<Top>.gpu.hpp`) compilable both to native NVIDIA PTX
//! via freestanding `clang++ --target=nvptx64-nvidia-cuda` (or `nvcc`) AND included on the
//! host (`#define NEO_GPU_HOST_DRIVER`) with zero CUDA Toolkit dependency via `libcuda.so.1`.
//!
//! Memory layout uses warp-coalesced AoSoA-`WARP_SIZE` (`WarpTile`) tiles with:
//! - Exact-width 32-bit packed `WarpWide<W, WARP>` storage
//! - Native 32-bit limb `BitVec<W>` arithmetic
//! - Sector-aligned scalars and unpacked register arrays
//! - Hot-to-cold field ordering (hot registers first, large SRAMs last)
//! - Thin handle class (`_tile`, `_lane`) avoiding port-struct duplication on GPU stacks

use std::collections::HashMap;
use std::fmt::Write as _;

use neo_ir::{BitConst, IrDesign, IrResetKind, PortDir};

use crate::analysis::{self, AnalyzedDesign, BatchStrategy, PipelineIsland};
use crate::array_opt::{UnpackedArrayInfo, find_unpacked_array_regs};
use crate::delay;
use crate::emit::{self, cpp_ident, emit_const};
use crate::flatten::{self, FlatDesign, FlatPort, FlatSigId};
use crate::{SimError, SimReport};

/// Options controlling GPU simulator header code generation (`<Top>.gpu.hpp`).
#[derive(Debug, Clone)]
pub struct GpuSimOptions {
    /// Fuse pure feed-forward pipeline islands (depth >= 2) into collapsed
    /// stateless kernels and compact coalesced ring buffers.
    pub fuse_pipelines: bool,
    /// Optional override for the generated C++ class name (defaults to `<TopName>GpuSim`).
    pub class_name: Option<String>,
    /// Warp tile width (must be a power of two in `1..=64`; default `32`).
    pub warp_size: u32,
    /// Emit the `#if !defined(__NVPTX__) && defined(NEO_GPU_HOST_DRIVER)` host CUDA Driver API loader.
    pub emit_host_driver: bool,
    /// Use native 32-bit limbs for `BitVec<W>` (`true`, recommended for GPU) or 64-bit limbs (`false`).
    pub limbs_32bit: bool,
}

impl Default for GpuSimOptions {
    fn default() -> Self {
        Self {
            fuse_pipelines: true,
            class_name: None,
            warp_size: 32,
            emit_host_driver: true,
            limbs_32bit: true,
        }
    }
}

/// Summary report emitted alongside `<Top>.gpu.hpp`.
#[derive(Debug, Clone)]
pub struct GpuSimReport {
    pub sim: SimReport,
    pub warp_size: u32,
    pub open_loop_gpu_eligible: bool,
    pub state_scalars: usize,
    pub state_wides: usize,
    pub state_arrays: usize,
    pub memories: usize,
    pub est_bytes_per_instance: usize,
}

/// Compiles `design` into a self-contained GPU simulator header (`<Top>.gpu.hpp`).
pub fn emit_gpu_sim(design: &IrDesign, options: &GpuSimOptions) -> Result<String, SimError> {
    emit_gpu_sim_with_report(design, options).map(|(code, _)| code)
}

/// Compiles `design` into a self-contained GPU simulator header and returns a [`GpuSimReport`].
pub fn emit_gpu_sim_with_report(
    design: &IrDesign,
    options: &GpuSimOptions,
) -> Result<(String, GpuSimReport), SimError> {
    if options.warp_size == 0 || options.warp_size > 64 || !options.warp_size.is_power_of_two() {
        return Err(SimError::new(format!(
            "invalid GPU warp_size {}: expected power of two in 1..=64",
            options.warp_size
        )));
    }

    let (flat, analyzed) = match flatten::flatten_design_with_submodules(design, options.fuse_pipelines)
    {
        Ok(mut cand_flat) => {
            flatten::scalarize_disjoint_slice_wires(&mut cand_flat);
            if options.fuse_pipelines {
                delay::split_dynamic_delays(&mut cand_flat);
            }
            match analysis::analyze_design(&cand_flat, options.fuse_pipelines) {
                Ok(an) => (cand_flat, an),
                Err(_) => {
                    let mut fallback = flatten::flatten_design(design)?;
                    flatten::scalarize_disjoint_slice_wires(&mut fallback);
                    if options.fuse_pipelines {
                        delay::split_dynamic_delays(&mut fallback);
                    }
                    let an = analysis::analyze_design(&fallback, options.fuse_pipelines)?;
                    (fallback, an)
                }
            }
        }
        Err(_) => {
            let mut fallback = flatten::flatten_design(design)?;
            flatten::scalarize_disjoint_slice_wires(&mut fallback);
            if options.fuse_pipelines {
                delay::split_dynamic_delays(&mut fallback);
            }
            let an = analysis::analyze_design(&fallback, options.fuse_pipelines)?;
            (fallback, an)
        }
    };

    let class_name = options
        .class_name
        .clone()
        .unwrap_or_else(|| format!("{}GpuSim", flat.top_name));

    let unpacked_arrays = find_unpacked_array_regs(&flat, &analyzed);
    let sig_names: Vec<String> = flat.signals.iter().map(|s| cpp_ident(&s.name)).collect();
    let use_state_cache = use_state_cache_for(&flat, &analyzed);
    let layout = build_warp_tile_layout(
        &flat,
        &analyzed,
        &unpacked_arrays,
        &sig_names,
        use_state_cache,
        options.warp_size,
        true,
    );

    let code = emit::emit_gpu_cpp(&flat, &analyzed, options, &layout)?;

    let mut fused_islands = 0usize;
    let mut invalid_guarded_islands = 0usize;
    let mut max_fused_depth = 0usize;
    let mut stateful_regs = 0usize;
    let mut batch_strategies = Vec::with_capacity(analyzed.domains.len());
    for dom in &analyzed.domains {
        fused_islands += dom.fused_islands.len();
        for isl in &dom.fused_islands {
            if isl.invalid_guard.is_some() {
                invalid_guarded_islands += 1;
            }
            max_fused_depth = max_fused_depth.max(isl.depth);
        }
        stateful_regs += dom.stateful_regs.len();
        let cname = flat.clocks[dom.clock.0 as usize].name.clone();
        batch_strategies.push((cname, dom.batch_strategy));
    }

    let mut submod_fused_islands = 0usize;
    let mut submod_invalid_guarded = 0usize;
    let mut submod_stateful_regs = 0usize;
    let mut submod_eliminated_regs = 0usize;
    let mut submod_memories = 0usize;
    for tpl in &flat.submodules {
        if tpl.instance_count == 0 {
            continue;
        }
        let n = tpl.instance_count;
        submod_eliminated_regs += tpl.analyzed.eliminated_regs.len() * n;
        submod_memories += tpl.flat.memories.len() * n;
        for sdom in &tpl.analyzed.domains {
            submod_fused_islands += sdom.fused_islands.len() * n;
            submod_stateful_regs += sdom.stateful_regs.len() * n;
            for isl in &sdom.fused_islands {
                if isl.invalid_guard.is_some() {
                    submod_invalid_guarded += n;
                }
                max_fused_depth = max_fused_depth.max(isl.depth);
            }
        }
    }

    let sim_report = SimReport {
        top_name: class_name,
        num_clocks: flat.clocks.len(),
        fused_islands: fused_islands + submod_fused_islands,
        invalid_guarded_islands: invalid_guarded_islands + submod_invalid_guarded,
        max_fused_depth,
        eliminated_regs: analyzed.eliminated_regs.len() + submod_eliminated_regs,
        stateful_regs: stateful_regs + submod_stateful_regs,
        batch_strategies,
        threads: 1,
        independent_clock_domains: false,
        intra_cycle_partitions: Vec::new(),
    };

    let submod_state_scalars: usize = layout
        .submod_fields
        .iter()
        .map(|sf| sf.sub_layout.scalar_fields.len() * sf.instance_count)
        .sum();
    let submod_state_wides: usize = layout
        .submod_fields
        .iter()
        .map(|sf| sf.sub_layout.wide_fields.len() * sf.instance_count)
        .sum();
    let submod_state_arrays: usize = layout
        .submod_fields
        .iter()
        .map(|sf| sf.sub_layout.array_fields.len() * sf.instance_count)
        .sum();

    let report = GpuSimReport {
        sim: sim_report,
        warp_size: options.warp_size,
        open_loop_gpu_eligible: is_open_loop_gpu_eligible(&flat, &analyzed).is_some(),
        state_scalars: layout.scalar_fields.len() + submod_state_scalars,
        state_wides: layout.wide_fields.len() + submod_state_wides,
        state_arrays: layout.array_fields.len() + submod_state_arrays,
        memories: flat.memories.len() + submod_memories,
        est_bytes_per_instance: layout.est_bytes_per_instance,
    };

    Ok((code, report))
}

pub(crate) fn use_state_cache_for(flat: &FlatDesign, analyzed: &AnalyzedDesign) -> bool {
    let has_domain_soa = flat.clocks.len() > 1
        && analyzed
            .domains
            .iter()
            .any(|d| matches!(d.batch_strategy, BatchStrategy::OpenLoopVectorized { .. }));
    !analyzed.state_output_comb_nodes.is_empty() && !has_domain_soa
}

pub(crate) fn is_open_loop_gpu_eligible(
    flat: &FlatDesign,
    analyzed: &AnalyzedDesign,
) -> Option<(usize, usize)> {
    if flat.clocks.len() != 1 || analyzed.domains.len() != 1 || !flat.submodules.is_empty() {
        return None;
    }
    let dom = &analyzed.domains[0];
    if let BatchStrategy::OpenLoopVectorized { island_id, depth } = dom.batch_strategy
        && let Some(isl) = dom.fused_islands.iter().find(|i| i.id == island_id)
        && isl.gate.is_none()
    {
        return Some((island_id, depth));
    }
    None
}

#[derive(Debug, Clone)]
pub(crate) struct ScalarTileField {
    pub field_name: String,
    pub width: u32,
}

#[derive(Debug, Clone)]
pub(crate) struct WideTileField {
    pub field_name: String,
    pub width: u32,
}

#[derive(Debug, Clone)]
pub(crate) struct ArrayTileField {
    pub field_name: String,
    pub elem_w: u32,
    pub count: u32,
}

#[derive(Debug, Clone)]
pub(crate) struct RingTileField {
    pub island_id: usize,
    pub depth: usize,
    pub slot_widths: Vec<u32>,
}

#[derive(Debug, Clone)]
pub(crate) struct MemTileField {
    pub mem_idx: usize,
    pub depth: u32,
    pub width: u32,
    pub reads: u32,
    pub synchronous: bool,
    pub initial: Option<BitConst>,
}

#[derive(Debug, Clone)]
pub(crate) struct WarpTileLayout {
    pub scalar_fields: Vec<ScalarTileField>,
    pub wide_fields: Vec<WideTileField>,
    pub array_fields: Vec<ArrayTileField>,
    pub ring_fields: Vec<RingTileField>,
    pub cached_scalar_fields: Vec<ScalarTileField>,
    pub cached_wide_fields: Vec<WideTileField>,
    pub small_mems: Vec<MemTileField>,
    pub large_mems: Vec<MemTileField>,
    pub submod_fields: Vec<crate::submod::SubModTileField>,
    pub est_bytes_per_instance: usize,
}

pub(crate) const GPU_LOCAL_CACHED_WIRE_MAX_W: u32 = 128;

#[inline]
pub(crate) fn gpu_arr_uses_subbyte(elem_w: u32, count: u32) -> bool {
    (1..=4).contains(&elem_w) && count >= 16
}

#[inline]
pub(crate) fn gpu_arr_uses_wide_tail(elem_w: u32, count: u32) -> bool {
    (elem_w > 64 && (1..=16).contains(&(elem_w % 32)))
        || (count >= 4 && (33..=48).contains(&elem_w))
}

#[inline]
pub(crate) fn gpu_arr_uses_proxy(elem_w: u32, count: u32) -> bool {
    elem_w > 64
        || gpu_arr_uses_subbyte(elem_w, count)
        || gpu_arr_uses_wide_tail(elem_w, count)
}

pub(crate) fn build_warp_tile_layout(
    flat: &FlatDesign,
    analyzed: &AnalyzedDesign,
    unpacked_arrays: &HashMap<FlatSigId, UnpackedArrayInfo>,
    sig_names: &[String],
    use_state_cache: bool,
    warp_size: u32,
    is_top: bool,
) -> WarpTileLayout {
    let mut scalar_fields = Vec::new();
    let mut wide_fields = Vec::new();
    let mut array_fields = Vec::new();
    let mut ring_fields = Vec::new();
    let mut cached_scalar_fields = Vec::new();
    let mut cached_wide_fields = Vec::new();
    let mut small_mems = Vec::new();
    let mut large_mems = Vec::new();

    for dom in &analyzed.domains {
        for &r in &dom.stateful_regs {
            let rname = &sig_names[r.0 as usize];
            if let Some(&ua) = unpacked_arrays.get(&r) {
                array_fields.push(ArrayTileField {
                    field_name: format!("r_{rname}"),
                    elem_w: ua.elem_w,
                    count: ua.count,
                });
            } else {
                let w = flat.signal(r).width;
                if w <= 64 {
                    scalar_fields.push(ScalarTileField {
                        field_name: format!("r_{rname}"),
                        width: w,
                    });
                } else {
                    wide_fields.push(WideTileField {
                        field_name: format!("r_{rname}"),
                        width: w,
                    });
                }
            }
        }
        for isl in &dom.fused_islands {
            scalar_fields.push(ScalarTileField {
                field_name: format!("pipe_head_{}", isl.id),
                width: 32,
            });
            let slot_widths: Vec<u32> = isl
                .output_regs
                .iter()
                .map(|&oreg| flat.signal(oreg).width)
                .collect();
            ring_fields.push(RingTileField {
                island_id: isl.id,
                depth: isl.depth,
                slot_widths,
            });
        }
    }

    if use_state_cache {
        for &wsig in &analyzed.cached_state_wires {
            let w = flat.signal(wsig).width;
            let fname = format!("c_{}", sig_names[wsig.0 as usize]);
            if w <= 64 {
                cached_scalar_fields.push(ScalarTileField {
                    field_name: fname,
                    width: w,
                });
            } else {
                cached_wide_fields.push(WideTileField {
                    field_name: fname,
                    width: w,
                });
            }
        }
    }

    // Sort scalar fields descending by byte width (64 -> 32 -> 16 -> 8) to eliminate inter-field padding.
    scalar_fields.sort_by_key(|a| std::cmp::Reverse(scalar_bytes(a.width)));
    cached_scalar_fields.sort_by_key(|a| std::cmp::Reverse(scalar_bytes(a.width)));

    let ws = warp_size as usize;
    for (i, ram) in flat.memories.iter().enumerate() {
        let mf = MemTileField {
            mem_idx: i,
            depth: ram.depth,
            width: ram.width,
            reads: ram.reads,
            synchronous: ram.synchronous,
            initial: ram.initial.clone(),
        };
        let (mem_tile_bytes, _) = warp_mem_size_align(&mf, ws);
        let mem_bytes = mem_tile_bytes / ws;
        if mem_bytes <= 16384 {
            small_mems.push(mf);
        } else {
            large_mems.push(mf);
        }
    }

    // Keep hottest (smallest) memories closest to the tile base pointer.
    small_mems.sort_by_key(|m| warp_mem_size_align(m, ws).0);
    large_mems.sort_by_key(|m| warp_mem_size_align(m, ws).0);

    let mut submod_fields = Vec::new();
    for tpl in &flat.submodules {
        if !tpl.has_clock || tpl.instance_count == 0 {
            continue;
        }
        let sub_arrays = find_unpacked_array_regs(&tpl.flat, &tpl.analyzed);
        let sub_sigs: Vec<String> = tpl.flat.signals.iter().map(|s| cpp_ident(&s.name)).collect();
        let sub_layout = build_warp_tile_layout(
            &tpl.flat,
            &tpl.analyzed,
            &sub_arrays,
            &sub_sigs,
            false,
            warp_size,
            false,
        );
        submod_fields.push(crate::submod::SubModTileField {
            template_id: tpl.id,
            cpp_name: tpl.cpp_name.clone(),
            instance_count: tpl.instance_count,
            sub_layout,
        });
    }

    let mut layout = WarpTileLayout {
        scalar_fields,
        wide_fields,
        array_fields,
        ring_fields,
        cached_scalar_fields,
        cached_wide_fields,
        small_mems,
        large_mems,
        submod_fields,
        est_bytes_per_instance: 0,
    };
    let (mut tile_bytes, _) = compute_warp_tile_size_align(&layout, ws);
    if is_top && needs_cache_skew(tile_bytes, warp_size) {
        tile_bytes += 128;
    }
    layout.est_bytes_per_instance = tile_bytes.div_ceil(ws);
    layout
}

#[inline]
fn round_up_pow2(val: usize, align: usize) -> usize {
    if align <= 1 {
        val
    } else {
        (val + align - 1) & !(align - 1)
    }
}

#[inline]
fn warp_scalar_align(elem_bytes: usize, warp_size: usize) -> usize {
    let raw = elem_bytes * warp_size;
    if raw >= 128 {
        128
    } else if raw >= 64 {
        64
    } else if raw >= 32 {
        32
    } else {
        raw.max(1)
    }
}

fn warp_arr_size_align(elem_w: u32, count: usize, warp_size: usize) -> (usize, usize) {
    let count_u32 = u32::try_from(count).unwrap_or(u32::MAX);
    if gpu_arr_uses_subbyte(elem_w, count_u32) {
        let per_byte = if elem_w == 1 {
            8
        } else if elem_w == 2 {
            4
        } else {
            2
        };
        let groups = count.div_ceil(per_byte);
        let align = warp_scalar_align(1, warp_size);
        return (groups * warp_size, align);
    }
    if gpu_arr_uses_wide_tail(elem_w, count_u32) {
        let full32 = (elem_w as usize) / 32;
        let tail_bytes = if (1..=8).contains(&(elem_w % 32)) {
            1
        } else {
            2
        };
        let a_full = warp_scalar_align(4, warp_size);
        let a_tail = warp_scalar_align(tail_bytes, warp_size);
        let sz_full = count * full32 * 4 * warp_size;
        let off_tail = round_up_pow2(sz_full, a_tail) + count * tail_bytes * warp_size;
        let max_align = a_full.max(a_tail);
        return (round_up_pow2(off_tail, max_align), max_align);
    }
    if elem_w <= 64 {
        let eb = scalar_bytes(elem_w);
        let align = warp_scalar_align(eb, warp_size);
        return (count * eb * warp_size, align);
    }
    let n32 = (elem_w as usize).div_ceil(32);
    let align = warp_scalar_align(4, warp_size);
    (count * n32 * 4 * warp_size, align)
}

fn warp_mem_size_align(m: &MemTileField, warp_size: usize) -> (usize, usize) {
    let (sz_w, al_w) = warp_arr_size_align(m.width, m.depth as usize, warp_size);
    if !(m.synchronous && m.reads > 0) {
        return (sz_w, al_w);
    }
    let (sz_q, al_q) = warp_arr_size_align(m.width, m.reads as usize, warp_size);
    let off = round_up_pow2(sz_w, al_q) + sz_q;
    let max_align = al_w.max(al_q);
    (round_up_pow2(off, max_align), max_align)
}

fn warp_pipe_ring_size_align(rf: &RingTileField, warp_size: usize) -> (usize, usize) {
    let mut offset = 0usize;
    let mut max_align = 1usize;
    if rf.slot_widths.is_empty() {
        return (1, 1);
    }
    for &sw in &rf.slot_widths {
        let (sz, al) = warp_arr_size_align(sw, rf.depth, warp_size);
        offset = round_up_pow2(offset, al);
        offset += sz;
        max_align = max_align.max(al);
    }
    (round_up_pow2(offset, max_align), max_align)
}

pub(crate) fn compute_warp_tile_size_align(
    layout: &WarpTileLayout,
    warp_size: usize,
) -> (usize, usize) {
    let mut offset = 0usize;
    let mut max_align = 1usize;
    let mut any_field = false;
    let mut add_field = |sz: usize, al: usize| {
        any_field = true;
        let al = al.max(1);
        offset = round_up_pow2(offset, al);
        offset += sz;
        max_align = max_align.max(al);
    };

    for f in &layout.scalar_fields {
        let eb = scalar_bytes(f.width);
        let al = warp_scalar_align(eb, warp_size);
        add_field(eb * warp_size, al);
    }
    for f in &layout.wide_fields {
        let n32 = (f.width as usize).div_ceil(32);
        let al = warp_scalar_align(4, warp_size);
        add_field(n32 * 4 * warp_size, al);
    }
    for f in &layout.cached_wide_fields {
        if f.width > GPU_LOCAL_CACHED_WIRE_MAX_W {
            let n32 = (f.width as usize).div_ceil(32);
            let al = warp_scalar_align(4, warp_size);
            add_field(n32 * 4 * warp_size, al);
        }
    }
    for rf in &layout.ring_fields {
        let (sz, al) = warp_pipe_ring_size_align(rf, warp_size);
        add_field(sz, al);
    }
    for f in &layout.array_fields {
        let (sz, al) = warp_arr_size_align(f.elem_w, f.count as usize, warp_size);
        add_field(sz, al);
    }
    for m in &layout.small_mems {
        let (sz, al) = warp_mem_size_align(m, warp_size);
        add_field(sz, al);
    }
    for f in &layout.cached_scalar_fields {
        let eb = scalar_bytes(f.width);
        let al = warp_scalar_align(eb, warp_size);
        add_field(eb * warp_size, al);
    }
    for f in &layout.cached_wide_fields {
        if f.width <= GPU_LOCAL_CACHED_WIRE_MAX_W {
            let n32 = (f.width as usize).div_ceil(32);
            let al = warp_scalar_align(4, warp_size);
            add_field(n32 * 4 * warp_size, al);
        }
    }
    for m in &layout.large_mems {
        let (sz, al) = warp_mem_size_align(m, warp_size);
        add_field(sz, al);
    }
    for sf in &layout.submod_fields {
        let (sub_sz, sub_al) = compute_warp_tile_size_align(&sf.sub_layout, warp_size);
        add_field(sub_sz * sf.instance_count, sub_al);
    }

    if !any_field {
        return (1, 1);
    }
    (round_up_pow2(offset, max_align), max_align)
}

#[inline]
fn needs_cache_skew(tile_bytes: usize, warp_size: u32) -> bool {
    warp_size >= 32 && tile_bytes >= 4096 && tile_bytes.is_multiple_of(4096)
}

fn scalar_bytes(width: u32) -> usize {
    match width {
        0..=8 => 1,
        9..=16 => 2,
        17..=32 => 4,
        _ => 8,
    }
}

fn cpp_type_str(width: u32) -> String {
    match width {
        0..=8 => "uint8_t".to_string(),
        9..=16 => "uint16_t".to_string(),
        17..=32 => "uint32_t".to_string(),
        33..=64 => "uint64_t".to_string(),
        65..=128 => "neo_sim::u128_t".to_string(),
        w => format!("neo_sim::BitVec<{w}>"),
    }
}

pub(crate) fn emit_gpu_prelude(out: &mut String, warp_size: u32, limbs_32bit: bool) {
    let limbs_flag = if limbs_32bit { 1 } else { 0 };
    let _ = writeln!(
        out,
        "// Generated by neo-sim GPU backend (warp_size={warp_size}, 32bit_limbs={limbs_flag})"
    );
    out.push_str(
        "// Supports freestanding Clang NVPTX (`--target=nvptx64-nvidia-cuda`), nvcc, and host C++20.\n#pragma once\n\n",
    );
    let _ = writeln!(out, "#ifndef NEO_GPU_WARP_SIZE");
    let _ = writeln!(out, "#define NEO_GPU_WARP_SIZE {warp_size}u");
    let _ = writeln!(out, "#endif");
    let _ = writeln!(out, "#ifndef NEO_GPU_32BIT_LIMBS");
    let _ = writeln!(out, "#define NEO_GPU_32BIT_LIMBS {limbs_flag}");
    let _ = writeln!(out, "#endif\n");
    out.push_str(GPU_PRELUDE_AND_STL);
}

pub(crate) fn emit_gpu_runtime_helpers(out: &mut String) {
    out.push_str(GPU_RUNTIME_HELPERS);
}

pub(crate) fn emit_gpu_warptile_helpers(out: &mut String) {
    out.push_str(GPU_WARPTILE_HELPERS);
}

pub(crate) fn emit_warp_tile_struct(
    out: &mut String,
    class_name: &str,
    layout: &WarpTileLayout,
    warp_size: u32,
    emit_skew: bool,
) {
    // Emit PipeRing helper structs first.
    for rf in &layout.ring_fields {
        let id = rf.island_id;
        let depth = rf.depth;
        let _ = writeln!(out, "template <uint32_t WARP = NEO_GPU_WARP_SIZE>");
        let _ = writeln!(out, "struct {class_name}WarpPipeRing_{id} {{");
        for (slot, &sw) in rf.slot_widths.iter().enumerate() {
            let _ = writeln!(
                out,
                "  neo_sim::WarpArr<{sw}, {depth}, WARP> o{slot};"
            );
        }
        let _ = writeln!(
            out,
            "  template <size_t SLOT> NEO_GPU_HD NEO_GPU_INLINE auto get_o(uint32_t idx, uint32_t lane) const noexcept {{"
        );
        for (slot, _) in rf.slot_widths.iter().enumerate() {
            let _ = writeln!(
                out,
                "    if constexpr (SLOT == {slot}) return o{slot}.at_val(idx, lane);"
            );
        }
        let _ = writeln!(out, "  }}");
        for (slot, &sw) in rf.slot_widths.iter().enumerate() {
            let ty = cpp_type_str(sw);
            let _ = writeln!(
                out,
                "  NEO_GPU_HD NEO_GPU_INLINE void set_o{slot}(uint32_t idx, uint32_t lane, const {ty}& val) noexcept {{ o{slot}.set_val(idx, lane, val); }}"
            );
            let _ = writeln!(
                out,
                "  NEO_GPU_HD NEO_GPU_INLINE {ty} get_o{slot}(uint32_t idx, uint32_t lane) const noexcept {{ return o{slot}.at_val(idx, lane); }}"
            );
        }
        let _ = writeln!(out, "}};\n");
    }

    let hot_cached_wides: Vec<&WideTileField> = layout
        .cached_wide_fields
        .iter()
        .filter(|f| f.width > GPU_LOCAL_CACHED_WIRE_MAX_W)
        .collect();
    let cold_cached_wides: Vec<&WideTileField> = layout
        .cached_wide_fields
        .iter()
        .filter(|f| f.width <= GPU_LOCAL_CACHED_WIRE_MAX_W)
        .collect();

    let _ = writeln!(out, "struct {class_name}WarpTile {{");
    let _ = writeln!(out, "  // 1. Hot scalar stateful registers & pipeline ring heads");
    for f in &layout.scalar_fields {
        let ty = cpp_type_str(f.width);
        let _ = writeln!(out, "  neo_sim::WarpScalar<{ty}> {};", f.field_name);
    }
    if !layout.wide_fields.is_empty() {
        let _ = writeln!(out, "  // 2. Wide stateful registers (exact 32-bit limb count)");
        for f in &layout.wide_fields {
            let _ = writeln!(out, "  neo_sim::WarpWide<{}> {};", f.width, f.field_name);
        }
    }
    if !hot_cached_wides.is_empty() {
        let _ = writeln!(out, "  // 3. Hot tile-backed wide cached wires (> 128b)");
        for f in &hot_cached_wides {
            let _ = writeln!(out, "  neo_sim::WarpWide<{}> {};", f.width, f.field_name);
        }
    }
    if !layout.ring_fields.is_empty() {
        let _ = writeln!(out, "  // 4. Fused pipeline output rings");
        for rf in &layout.ring_fields {
            let id = rf.island_id;
            let _ = writeln!(out, "  {class_name}WarpPipeRing_{id}<> pipe_ring_{id};");
        }
    }
    if !layout.array_fields.is_empty() {
        let _ = writeln!(out, "  // 5. Unpacked array stateful registers");
        for f in &layout.array_fields {
            let _ = writeln!(
                out,
                "  neo_sim::WarpArr<{}, {}> {};",
                f.elem_w, f.count, f.field_name
            );
        }
    }
    if !layout.small_mems.is_empty() {
        let _ = writeln!(out, "  // 6. Small SRAMs (<= 16 KiB/instance)");
        for m in &layout.small_mems {
            let _ = writeln!(
                out,
                "  neo_sim::WarpMem<{}, {}, {}, {}> ram_{};",
                m.width, m.depth, m.reads, m.synchronous, m.mem_idx
            );
        }
    }
    if !layout.cached_scalar_fields.is_empty() || !cold_cached_wides.is_empty() {
        let _ = writeln!(out, "  // 7. Cold register-resident cached wires (eval_state_comb only)");
        for f in &layout.cached_scalar_fields {
            let ty = cpp_type_str(f.width);
            let _ = writeln!(out, "  neo_sim::WarpScalar<{ty}> {};", f.field_name);
        }
        for f in &cold_cached_wides {
            let _ = writeln!(out, "  neo_sim::WarpWide<{}> {};", f.width, f.field_name);
        }
    }
    if !layout.large_mems.is_empty() {
        let _ = writeln!(out, "  // 8. Large SRAMs (> 16 KiB/instance, cold tail)");
        for m in &layout.large_mems {
            let _ = writeln!(
                out,
                "  neo_sim::WarpMem<{}, {}, {}, {}> ram_{};",
                m.width, m.depth, m.reads, m.synchronous, m.mem_idx
            );
        }
    }
    if !layout.submod_fields.is_empty() {
        let _ = writeln!(out, "  // 9. Outlined submodule instance arrays");
        for sf in &layout.submod_fields {
            let _ = writeln!(
                out,
                "  {}WarpTile sub_{}_[{}];",
                sf.cpp_name, sf.template_id, sf.instance_count
            );
        }
    }
    if layout.scalar_fields.is_empty()
        && layout.wide_fields.is_empty()
        && layout.ring_fields.is_empty()
        && layout.array_fields.is_empty()
        && layout.cached_scalar_fields.is_empty()
        && layout.cached_wide_fields.is_empty()
        && layout.small_mems.is_empty()
        && layout.large_mems.is_empty()
        && layout.submod_fields.is_empty()
    {
        let _ = writeln!(out, "  uint8_t _pad = 0;");
    }
    let (tile_bytes, _) = compute_warp_tile_size_align(layout, warp_size as usize);
    if emit_skew && needs_cache_skew(tile_bytes, warp_size) {
        let _ = writeln!(out, "#if NEO_GPU_WARP_SIZE == {warp_size}u");
        let _ = writeln!(out, "  alignas(128) uint8_t _cache_skew_[128];");
        let _ = writeln!(out, "#endif");
    }
    let _ = writeln!(out, "}};\n");
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn emit_gpu_kernels(
    out: &mut String,
    class_name: &str,
    flat: &FlatDesign,
    analyzed: &AnalyzedDesign,
    layout: &WarpTileLayout,
    use_state_cache: bool,
    has_io_comb: bool,
    fused_run_eligible: bool,
    unique_resets: &[(String, bool)],
) {
    let open_loop = is_open_loop_gpu_eligible(flat, analyzed);
    let mut flags: u64 = 0;
    if open_loop.is_some() {
        flags |= 1;
    }
    if !flat.assertions.is_empty() {
        flags |= 2;
    }
    if fused_run_eligible {
        flags |= 4;
    }

    let _ = writeln!(out, "// --- Built-in GPU Kernels (`extern \"C\" NEO_GPU_KERNEL`) ---");
    let _ = writeln!(out, "#if defined(__NVPTX__) || defined(__CUDACC__)");
    let _ = writeln!(
        out,
        "extern \"C\" NEO_GPU_KERNEL void neo_gpu_layout(uint64_t* out6) {{"
    );
    let _ = writeln!(
        out,
        "  if (neo_gpu_global_id() == 0) {{"
    );
    let _ = writeln!(out, "    out6[0] = sizeof({class_name}WarpTile);");
    let _ = writeln!(out, "    out6[1] = alignof({class_name}WarpTile);");
    let _ = writeln!(out, "    out6[2] = NEO_GPU_WARP_SIZE;");
    let _ = writeln!(out, "    out6[3] = sizeof({class_name}::Inputs);");
    let _ = writeln!(out, "    out6[4] = sizeof({class_name}::Outputs);");
    let _ = writeln!(out, "    out6[5] = {flags}ULL;");
    let _ = writeln!(out, "  }}");
    let _ = writeln!(out, "}}\n");

    // neo_gpu_init
    let _ = writeln!(
        out,
        "extern \"C\" NEO_GPU_KERNEL void neo_gpu_init({class_name}WarpTile* tiles, uint32_t n_inst) {{"
    );
    let _ = writeln!(out, "  uint32_t tid = neo_gpu_global_id();");
    let _ = writeln!(out, "  if (tid >= n_inst) return;");
    let _ = writeln!(out, "  {class_name}WarpTile* tile = &tiles[tid / NEO_GPU_WARP_SIZE];");
    let _ = writeln!(out, "  uint32_t lane = tid & (NEO_GPU_WARP_SIZE - 1u);");
    for f in &layout.scalar_fields {
        let ty = cpp_type_str(f.width);
        let _ = writeln!(out, "  tile->{}.v[lane] = {ty}{{}};", f.field_name);
    }
    for f in &layout.wide_fields {
        let _ = writeln!(out, "  tile->{}.zero_lane(lane);", f.field_name);
    }
    for f in &layout.array_fields {
        let ty = cpp_type_str(f.elem_w);
        let _ = writeln!(out, "  tile->{}.fill_lane(lane, {ty}{{}});", f.field_name);
    }
    for f in &layout.cached_scalar_fields {
        let ty = cpp_type_str(f.width);
        let _ = writeln!(out, "  tile->{}.v[lane] = {ty}{{}};", f.field_name);
    }
    for f in &layout.cached_wide_fields {
        let _ = writeln!(out, "  tile->{}.zero_lane(lane);", f.field_name);
    }
    for m in layout.small_mems.iter().chain(layout.large_mems.iter()) {
        let ty = cpp_type_str(m.width);
        let init_expr = m
            .initial
            .as_ref()
            .map(emit_const)
            .unwrap_or_else(|| format!("{ty}{{}}"));
        let _ = writeln!(
            out,
            "  tile->ram_{}.words.fill_lane(lane, {init_expr});",
            m.mem_idx
        );
        if m.synchronous && m.reads > 0 {
            let _ = writeln!(
                out,
                "  tile->ram_{}.q.fill_lane(lane, {ty}{{}});",
                m.mem_idx
            );
        }
    }
    for sf in &layout.submod_fields {
        let tid = sf.template_id;
        let _ = writeln!(
            out,
            "  for (uint32_t _si = 0; _si < {}u; ++_si) {{",
            sf.instance_count
        );
        let _ = writeln!(out, "    auto* _st = &tile->sub_{tid}_[_si];");
        for f in &sf.sub_layout.scalar_fields {
            let ty = cpp_type_str(f.width);
            let _ = writeln!(out, "    _st->{}.v[lane] = {ty}{{}};", f.field_name);
        }
        for f in &sf.sub_layout.wide_fields {
            let _ = writeln!(out, "    _st->{}.zero_lane(lane);", f.field_name);
        }
        for f in &sf.sub_layout.array_fields {
            let ty = cpp_type_str(f.elem_w);
            let _ = writeln!(out, "    _st->{}.fill_lane(lane, {ty}{{}});", f.field_name);
        }
        for m in sf
            .sub_layout
            .small_mems
            .iter()
            .chain(sf.sub_layout.large_mems.iter())
        {
            let ty = cpp_type_str(m.width);
            let init_expr = m
                .initial
                .as_ref()
                .map(emit_const)
                .unwrap_or_else(|| format!("{ty}{{}}"));
            let _ = writeln!(
                out,
                "    _st->ram_{}.words.fill_lane(lane, {init_expr});",
                m.mem_idx
            );
            if m.synchronous && m.reads > 0 {
                let _ = writeln!(
                    out,
                    "    _st->ram_{}.q.fill_lane(lane, {ty}{{}});",
                    m.mem_idx
                );
            }
        }
        if !sf.sub_layout.ring_fields.is_empty() {
            let _ = writeln!(out, "    {} _sub(_st, lane);", sf.cpp_name);
            let _ = writeln!(out, "    _sub.init_all_pipes();");
        }
        let _ = writeln!(out, "  }}");
    }
    let _ = writeln!(out, "  {class_name} sim(tile, lane);");
    let _ = writeln!(out, "  sim.init_all_pipes();");
    if use_state_cache {
        let _ = writeln!(out, "  {class_name}::Outputs _out{{}};");
        let _ = writeln!(out, "  sim.eval_state_comb(_out);");
        if has_io_comb {
            let _ = writeln!(out, "  {class_name}::Inputs _in{{}};");
            let _ = writeln!(out, "  sim.eval_comb(_in, _out);");
        }
    } else {
        let _ = writeln!(out, "  {class_name}::Inputs _in{{}};");
        let _ = writeln!(out, "  {class_name}::Outputs _out{{}};");
        let _ = writeln!(out, "  sim.eval_comb(_in, _out);");
    }
    let _ = writeln!(out, "}}\n");

    let _ = writeln!(out, "#ifndef NEO_GPU_NO_DEFAULT_KERNELS");
    // 0-clock combinational design helper kernel
    if flat.clocks.is_empty() {
        let _ = writeln!(
            out,
            "extern \"C\" NEO_GPU_KERNEL void neo_gpu_eval_comb({class_name}WarpTile* tiles, const {class_name}::Inputs* in_or_null, {class_name}::Outputs* out_buf, uint32_t n_inst) {{"
        );
        let _ = writeln!(out, "  uint32_t tid = neo_gpu_global_id();");
        let _ = writeln!(out, "  if (tid >= n_inst) return;");
        let _ = writeln!(
            out,
            "  {class_name} sim(&tiles[tid / NEO_GPU_WARP_SIZE], tid & (NEO_GPU_WARP_SIZE - 1u));"
        );
        let _ = writeln!(
            out,
            "  {class_name}::Inputs _in = in_or_null ? in_or_null[tid] : {class_name}::Inputs{{}};"
        );
        let _ = writeln!(out, "  {class_name}::Outputs _out{{}};");
        if use_state_cache {
            let _ = writeln!(out, "  sim.eval_state_comb(_out);");
            if has_io_comb {
                let _ = writeln!(out, "  sim.eval_comb(_in, _out);");
            }
        } else {
            let _ = writeln!(out, "  sim.eval_comb(_in, _out);");
        }
        let _ = writeln!(out, "  if (out_buf) out_buf[tid] = _out;");
        let _ = writeln!(out, "}}\n");
    }

    // Per-clock step & reset kernels
    for clk in &flat.clocks {
        let cname = cpp_ident(&clk.name);
        if let Some(ref rst_name) = clk.reset_port_name {
            let rident = cpp_ident(rst_name);
            let active_val = if clk.reset_active_low { 0 } else { 1 };
            let inactive_val = if clk.reset_active_low { 1 } else { 0 };
            let dom_has_cascaded_async = analyzed
                .domains
                .iter()
                .find(|d| d.clock == clk.id)
                .is_some_and(|d| !d.cascaded_async_reset_stmts.is_empty());
            if clk.reset_kind == Some(IrResetKind::Async) || dom_has_cascaded_async {
                let _ = writeln!(
                    out,
                    "extern \"C\" NEO_GPU_KERNEL void neo_gpu_async_reset_{cname}({class_name}WarpTile* tiles, {class_name}::Outputs* out_or_null, uint32_t n_inst) {{"
                );
                let _ = writeln!(out, "  uint32_t tid = neo_gpu_global_id();");
                let _ = writeln!(out, "  if (tid >= n_inst) return;");
                let _ = writeln!(
                    out,
                    "  {class_name} sim(&tiles[tid / NEO_GPU_WARP_SIZE], tid & (NEO_GPU_WARP_SIZE - 1u));"
                );
                let _ = writeln!(out, "  {class_name}::Outputs _out{{}};");
                let _ = writeln!(out, "  sim.apply_async_reset_{cname}(_out);");
                let _ = writeln!(out, "  if (out_or_null) out_or_null[tid] = _out;");
                let _ = writeln!(out, "}}\n");
            }

            let _ = writeln!(
                out,
                "extern \"C\" NEO_GPU_KERNEL void neo_gpu_reset_{cname}({class_name}WarpTile* tiles, const {class_name}::Inputs* in_or_null, {class_name}::Outputs* out_or_null, uint32_t n_inst, uint32_t cycles, uint32_t* assert_flags_or_null) {{"
            );
            let _ = writeln!(out, "  uint32_t tid = neo_gpu_global_id();");
            let _ = writeln!(out, "  if (tid >= n_inst) return;");
            let _ = writeln!(
                out,
                "  {class_name} sim(&tiles[tid / NEO_GPU_WARP_SIZE], tid & (NEO_GPU_WARP_SIZE - 1u));"
            );
            let _ = writeln!(out, "  sim.{rident} = {active_val};");
            let _ = writeln!(
                out,
                "  {class_name}::Inputs _in = in_or_null ? in_or_null[tid] : {class_name}::Inputs{{}};"
            );
            let _ = writeln!(out, "  {class_name}::Outputs _out{{}};");
            let _ = writeln!(out, "  for (uint32_t c = 0; c < cycles; ++c) {{");
            let _ = writeln!(out, "    sim.step_{cname}_reset(_in, _out);");
            let _ = writeln!(out, "    if (sim.neo_assert_failed) break;");
            let _ = writeln!(out, "  }}");
            let _ = writeln!(out, "  sim.{rident} = {inactive_val};");
            let _ = writeln!(
                out,
                "  if (out_or_null && !sim.neo_assert_failed) out_or_null[tid] = _out;"
            );
            let _ = writeln!(
                out,
                "  if (assert_flags_or_null) assert_flags_or_null[tid] = sim.neo_assert_failed ? (sim.neo_assert_id + 1u) : 0u;"
            );
            let _ = writeln!(out, "}}\n");
        }

        // Steady-state step kernel
        let _ = writeln!(
            out,
            "extern \"C\" NEO_GPU_KERNEL void neo_gpu_step_{cname}({class_name}WarpTile* tiles, const {class_name}::Inputs* in_or_null, {class_name}::Outputs* out_or_null, uint32_t n_inst, uint32_t cycles, uint32_t io_mode, uint32_t* assert_flags_or_null) {{"
        );
        let _ = writeln!(out, "  uint32_t tid = neo_gpu_global_id();");
        let _ = writeln!(out, "  if (tid >= n_inst) return;");
        let _ = writeln!(
            out,
            "  {class_name} sim(&tiles[tid / NEO_GPU_WARP_SIZE], tid & (NEO_GPU_WARP_SIZE - 1u));"
        );
        for (rident, active_low) in unique_resets {
            let inactive = if *active_low { 1 } else { 0 };
            let _ = writeln!(out, "  sim.{rident} = {inactive};");
        }
        let _ = writeln!(out, "  {class_name}::Inputs _in{{}};");
        let _ = writeln!(out, "  {class_name}::Outputs _out{{}};");
        let _ = writeln!(out, "  if (cycles == 0u) {{");
        let _ = writeln!(out, "    if (in_or_null && io_mode == 0u) _in = in_or_null[tid];");
        if use_state_cache {
            let _ = writeln!(out, "    sim.eval_state_comb(_out);");
            if has_io_comb {
                let _ = writeln!(out, "    sim.eval_comb(_in, _out);");
            }
        } else {
            let _ = writeln!(out, "    sim.eval_comb(_in, _out);");
        }
        let _ = writeln!(out, "    if (out_or_null) out_or_null[tid] = _out;");
        let _ = writeln!(out, "    if (assert_flags_or_null) assert_flags_or_null[tid] = 0u;");
        let _ = writeln!(out, "    return;");
        let _ = writeln!(out, "  }}");

        if fused_run_eligible {
            // Fast register-resident `run_<cname>` path with single unified loop across io_mode 0 / 1 / 2.
            let _ = writeln!(
                out,
                "  if (io_mode == 0u && in_or_null) _in = in_or_null[tid];"
            );
            let _ = writeln!(out, "  uint32_t _c = 0u;");
            let _ = writeln!(
                out,
                "  uint64_t _stepped = sim.run_{cname}(_in, _out, [&](const {class_name}::Outputs& o, {class_name}::Inputs& next_in) noexcept -> bool {{"
            );
            let _ = writeln!(out, "    if (io_mode != 0u) {{");
            let _ = writeln!(out, "      if (io_mode == 1u) {{");
            let _ = writeln!(
                out,
                "        if (_c > 0u && out_or_null) out_or_null[size_t(_c - 1u) * n_inst + tid] = o;"
            );
            let _ = writeln!(
                out,
                "        if (in_or_null) next_in = in_or_null[size_t(_c) * n_inst + tid];"
            );
            let _ = writeln!(out, "      }} else {{");
            let _ = writeln!(out, "        if (in_or_null) next_in = in_or_null[_c];");
            let _ = writeln!(out, "      }}");
            let _ = writeln!(out, "      ++_c;");
            let _ = writeln!(out, "    }}");
            let _ = writeln!(out, "    return true;");
            let _ = writeln!(out, "  }}, cycles);");
            let _ = writeln!(out, "  if (out_or_null && !sim.neo_assert_failed) {{");
            let _ = writeln!(out, "    if (io_mode == 1u) {{");
            let _ = writeln!(
                out,
                "      if (_stepped == cycles) out_or_null[size_t(cycles - 1u) * n_inst + tid] = _out;"
            );
            let _ = writeln!(out, "    }} else {{");
            let _ = writeln!(out, "      out_or_null[tid] = _out;");
            let _ = writeln!(out, "    }}");
            let _ = writeln!(out, "  }}");
        } else {
            let _ = writeln!(
                out,
                "  if (io_mode == 0u && in_or_null) _in = in_or_null[tid];"
            );
            let _ = writeln!(out, "  for (uint32_t c = 0; c < cycles; ++c) {{");
            let _ = writeln!(
                out,
                "    if (io_mode == 1u && in_or_null) _in = in_or_null[size_t(c) * n_inst + tid];"
            );
            let _ = writeln!(
                out,
                "    else if (io_mode > 1u && in_or_null) _in = in_or_null[c];"
            );
            let _ = writeln!(out, "    sim.step_{cname}(_in, _out);");
            let _ = writeln!(out, "    if (sim.neo_assert_failed) break;");
            let _ = writeln!(
                out,
                "    if (io_mode == 1u && out_or_null) out_or_null[size_t(c) * n_inst + tid] = _out;"
            );
            let _ = writeln!(out, "  }}");
            let _ = writeln!(
                out,
                "  if (io_mode != 1u && out_or_null && !sim.neo_assert_failed) out_or_null[tid] = _out;"
            );
        }
        let _ = writeln!(
            out,
            "  if (assert_flags_or_null) assert_flags_or_null[tid] = sim.neo_assert_failed ? (sim.neo_assert_id + 1u) : 0u;"
        );
        let _ = writeln!(out, "}}\n");
    }

    // Open-loop GPU time-parallel batch kernels (when eligible)
    if let Some((isl_id, depth)) = open_loop {
        let clk = &flat.clocks[0];
        let cname = cpp_ident(&clk.name);
        let dom = &analyzed.domains[0];
        let isl = dom
            .fused_islands
            .iter()
            .find(|i| i.id == isl_id)
            .expect("open loop island");
        emit_open_loop_gpu_kernels(out, class_name, &cname, flat, isl, depth, unique_resets);
    }
    let _ = writeln!(out, "#endif // !NEO_GPU_NO_DEFAULT_KERNELS");
    let _ = writeln!(out, "#endif // defined(__NVPTX__) || defined(__CUDACC__)");
}

#[allow(clippy::too_many_arguments)]
fn emit_open_loop_gpu_kernels(
    out: &mut String,
    class_name: &str,
    cname: &str,
    flat: &FlatDesign,
    isl: &PipelineIsland,
    depth: usize,
    unique_resets: &[(String, bool)],
) {
    let data_inputs: Vec<&FlatPort> = flat
        .ports
        .iter()
        .filter(|p| p.dir == PortDir::Input && !p.is_clock && !p.is_reset && p.width > 0)
        .collect();
    let data_outputs: Vec<&FlatPort> = flat
        .ports
        .iter()
        .filter(|p| p.dir == PortDir::Output && p.width > 0)
        .collect();

    let mut soa_params = Vec::new();
    for p in &data_inputs {
        let pname = cpp_ident(&p.name);
        soa_params.push(format!("const {}* in_{pname}", cpp_type_str(p.width)));
    }
    for p in &data_outputs {
        let pname = cpp_ident(&p.name);
        soa_params.push(format!("{}* out_{pname}", cpp_type_str(p.width)));
    }
    let soa_in_params: Vec<String> = data_inputs
        .iter()
        .map(|p| format!("const {}* in_{}", cpp_type_str(p.width), cpp_ident(&p.name)))
        .collect();
    let soa_out_params: Vec<String> = data_outputs
        .iter()
        .map(|p| format!("{}* out_{}", cpp_type_str(p.width), cpp_ident(&p.name)))
        .collect();

    let eval_args_soa: Vec<String> = isl
        .input_signals
        .iter()
        .map(|&s| format!("in_{}[idx]", cpp_ident(&flat.signal(s).name)))
        .collect();
    let eval_args_aos: Vec<String> = isl
        .input_signals
        .iter()
        .map(|&s| format!("in[idx].{}", cpp_ident(&flat.signal(s).name)))
        .collect();
    let eval_args_refill_soa: Vec<String> = isl
        .input_signals
        .iter()
        .map(|&s| format!("in_{}[n - {depth}ULL + j]", cpp_ident(&flat.signal(s).name)))
        .collect();
    let eval_args_refill_aos: Vec<String> = isl
        .input_signals
        .iter()
        .map(|&s| format!("in[n - {depth}ULL + j].{}", cpp_ident(&flat.signal(s).name)))
        .collect();

    let id = isl.id;
    let emit_clear_resets = |out: &mut String| {
        for (rident, active_low) in unique_resets {
            let inactive = if *active_low { 1 } else { 0 };
            let _ = writeln!(out, "  sim.{rident} = {inactive};");
        }
    };

    // 1. SoA small (n < depth)
    let _ = writeln!(
        out,
        "extern \"C\" NEO_GPU_KERNEL void neo_gpu_batch_open_loop_{cname}_soa_small({class_name}WarpTile* tile0, {}, uint64_t n) {{",
        soa_params.join(", ")
    );
    let _ = writeln!(out, "  if (neo_gpu_global_id() != 0 || n == 0) return;");
    let _ = writeln!(out, "  {class_name} sim(tile0, 0u);");
    emit_clear_resets(out);
    let _ = writeln!(out, "  {class_name}::Inputs _in{{}};");
    let _ = writeln!(out, "  {class_name}::Outputs _out{{}};");
    let _ = writeln!(out, "  for (uint64_t i = 0; i < n; ++i) {{");
    for p in &data_inputs {
        let pname = cpp_ident(&p.name);
        let _ = writeln!(out, "    _in.{pname} = in_{pname}[i];");
    }
    let _ = writeln!(out, "    sim.step_{cname}(_in, _out);");
    for p in &data_outputs {
        let pname = cpp_ident(&p.name);
        let _ = writeln!(out, "    out_{pname}[i] = _out.{pname};");
    }
    let _ = writeln!(out, "  }}");
    let _ = writeln!(out, "}}\n");

    // 2. SoA drain (first depth - 1 outputs from tile0 lane 0)
    let _ = writeln!(
        out,
        "extern \"C\" NEO_GPU_KERNEL void neo_gpu_batch_open_loop_{cname}_soa_drain({class_name}WarpTile* tile0, {}) {{",
        soa_out_params.join(", ")
    );
    let _ = writeln!(out, "  uint32_t i = neo_gpu_global_id();");
    let _ = writeln!(out, "  if (i >= {}u) return;", depth - 1);
    let _ = writeln!(out, "  {class_name} sim(tile0, 0u);");
    let _ = writeln!(
        out,
        "  uint32_t ring_idx = (tile0->pipe_head_{id}.v[0] + 1u + i) % {depth}u;"
    );
    let _ = writeln!(out, "  {class_name}::PipeOut_{id} _po = sim.load_pipe_ring_{id}(ring_idx);");
    let _ = writeln!(
        out,
        "  const {class_name}::Outputs _o = sim.materialize_out_{id}(_po);"
    );
    for p in &data_outputs {
        let pname = cpp_ident(&p.name);
        let _ = writeln!(out, "  out_{pname}[i] = _o.{pname};");
    }
    let _ = writeln!(out, "}}\n");

    // 3. SoA map (parallel over 0 .. main_n - 1 where main_n = n - depth + 1)
    let _ = writeln!(
        out,
        "extern \"C\" NEO_GPU_KERNEL void neo_gpu_batch_open_loop_{cname}_soa_map({}, uint64_t main_n) {{",
        soa_params.join(", ")
    );
    let _ = writeln!(out, "  uint64_t idx = uint64_t(neo_gpu_global_id());");
    let _ = writeln!(out, "  if (idx >= main_n) return;");
    let _ = writeln!(out, "  {class_name} sim;");
    let _ = writeln!(
        out,
        "  const {class_name}::PipeOut_{id} _po = sim.eval_pipe_{id}({});",
        eval_args_soa.join(", ")
    );
    let _ = writeln!(
        out,
        "  const {class_name}::Outputs _o = sim.materialize_out_{id}(_po);"
    );
    let _ = writeln!(out, "  const uint64_t out_idx = idx + {}ULL;", depth - 1);
    for p in &data_outputs {
        let pname = cpp_ident(&p.name);
        let _ = writeln!(out, "  out_{pname}[out_idx] = _o.{pname};");
    }
    let _ = writeln!(out, "}}\n");

    // 4. SoA refill (refills depth ring entries in tile0 lane 0 for seamless continuation)
    let _ = writeln!(
        out,
        "extern \"C\" NEO_GPU_KERNEL void neo_gpu_batch_open_loop_{cname}_soa_refill({class_name}WarpTile* tile0, {}, uint64_t n) {{",
        soa_in_params.join(", ")
    );
    let _ = writeln!(out, "  uint32_t j = neo_gpu_global_id();");
    let _ = writeln!(out, "  if (j >= {depth}u) return;");
    let _ = writeln!(out, "  {class_name} sim(tile0, 0u);");
    let _ = writeln!(
        out,
        "  const {class_name}::PipeOut_{id} _po = sim.eval_pipe_{id}({});",
        eval_args_refill_soa.join(", ")
    );
    let _ = writeln!(out, "  sim.store_pipe_ring_{id}(j, _po);");
    let _ = writeln!(out, "  if (j == 0u) tile0->pipe_head_{id}.v[0] = 0u;");
    let _ = writeln!(out, "}}\n");

    // AoS variants (small, drain, map, refill)
    let _ = writeln!(
        out,
        "extern \"C\" NEO_GPU_KERNEL void neo_gpu_batch_open_loop_{cname}_aos_small({class_name}WarpTile* tile0, const {class_name}::Inputs* in, {class_name}::Outputs* out, uint64_t n) {{"
    );
    let _ = writeln!(out, "  if (neo_gpu_global_id() != 0 || n == 0) return;");
    let _ = writeln!(out, "  {class_name} sim(tile0, 0u);");
    emit_clear_resets(out);
    let _ = writeln!(out, "  {class_name}::Outputs _out{{}};");
    let _ = writeln!(out, "  for (uint64_t i = 0; i < n; ++i) {{");
    let _ = writeln!(out, "    sim.step_{cname}(in[i], _out);");
    let _ = writeln!(out, "    out[i] = _out;");
    let _ = writeln!(out, "  }}");
    let _ = writeln!(out, "}}\n");

    let _ = writeln!(
        out,
        "extern \"C\" NEO_GPU_KERNEL void neo_gpu_batch_open_loop_{cname}_aos_drain({class_name}WarpTile* tile0, {class_name}::Outputs* out) {{"
    );
    let _ = writeln!(out, "  uint32_t i = neo_gpu_global_id();");
    let _ = writeln!(out, "  if (i >= {}u) return;", depth - 1);
    let _ = writeln!(out, "  {class_name} sim(tile0, 0u);");
    let _ = writeln!(
        out,
        "  uint32_t ring_idx = (tile0->pipe_head_{id}.v[0] + 1u + i) % {depth}u;"
    );
    let _ = writeln!(out, "  {class_name}::PipeOut_{id} _po = sim.load_pipe_ring_{id}(ring_idx);");
    let _ = writeln!(out, "  out[i] = sim.materialize_out_{id}(_po);");
    let _ = writeln!(out, "}}\n");

    let _ = writeln!(
        out,
        "extern \"C\" NEO_GPU_KERNEL void neo_gpu_batch_open_loop_{cname}_aos_map(const {class_name}::Inputs* in, {class_name}::Outputs* out, uint64_t main_n) {{"
    );
    let _ = writeln!(out, "  uint64_t idx = uint64_t(neo_gpu_global_id());");
    let _ = writeln!(out, "  if (idx >= main_n) return;");
    let _ = writeln!(out, "  {class_name} sim;");
    let _ = writeln!(
        out,
        "  const {class_name}::PipeOut_{id} _po = sim.eval_pipe_{id}({});",
        eval_args_aos.join(", ")
    );
    let _ = writeln!(
        out,
        "  out[idx + {}ULL] = sim.materialize_out_{id}(_po);",
        depth - 1
    );
    let _ = writeln!(out, "}}\n");

    let _ = writeln!(
        out,
        "extern \"C\" NEO_GPU_KERNEL void neo_gpu_batch_open_loop_{cname}_aos_refill({class_name}WarpTile* tile0, const {class_name}::Inputs* in, uint64_t n) {{"
    );
    let _ = writeln!(out, "  uint32_t j = neo_gpu_global_id();");
    let _ = writeln!(out, "  if (j >= {depth}u) return;");
    let _ = writeln!(out, "  {class_name} sim(tile0, 0u);");
    let _ = writeln!(
        out,
        "  const {class_name}::PipeOut_{id} _po = sim.eval_pipe_{id}({});",
        eval_args_refill_aos.join(", ")
    );
    let _ = writeln!(out, "  sim.store_pipe_ring_{id}(j, _po);");
    let _ = writeln!(out, "  if (j == 0u) tile0->pipe_head_{id}.v[0] = 0u;");
    let _ = writeln!(out, "}}\n");
}

pub(crate) fn emit_gpu_host_driver(out: &mut String, class_name: &str, flat: &FlatDesign) {
    let first_clk = flat.clocks.first().map(|c| cpp_ident(&c.name));
    out.push_str(GPU_HOST_DRIVER_RUNTIME);
    if let Some(cname) = first_clk {
        let _ = writeln!(out, "namespace neo_gpu {{");
        let _ = writeln!(out, "class {class_name}Runner {{");
        let _ = writeln!(out, "public:");
        let _ = writeln!(out, "  CudaDriver* drv = nullptr;");
        let _ = writeln!(out, "  CudaModule* mod = nullptr;");
        let _ = writeln!(out, "  uint32_t n_inst = 0;");
        let _ = writeln!(out, "  DeviceBuffer tiles;");
        let _ = writeln!(out, "  void* fn_init = nullptr;");
        let _ = writeln!(out, "  void* fn_step = nullptr;");
        let _ = writeln!(out, "  void* fn_reset = nullptr;");
        let _ = writeln!(out, "  {class_name}Runner() = default;");
        let _ = writeln!(
            out,
            "  {class_name}Runner(CudaDriver& d, CudaModule& m, uint32_t n) : drv(&d), mod(&m), n_inst(n) {{"
        );
        let _ = writeln!(out, "    fn_init = mod->get_function(\"neo_gpu_init\");");
        let _ = writeln!(out, "    fn_step = mod->try_get_function(\"neo_gpu_step_{cname}\");");
        let _ = writeln!(out, "    fn_reset = mod->try_get_function(\"neo_gpu_reset_{cname}\");");
        let _ = writeln!(
            out,
            "    size_t n_tiles = (size_t(n_inst) + NEO_GPU_WARP_SIZE - 1) / NEO_GPU_WARP_SIZE;"
        );
        let _ = writeln!(
            out,
            "    tiles.alloc(drv, n_tiles * sizeof({class_name}WarpTile));"
        );
        let _ = writeln!(out, "  }}");
        let _ = writeln!(out, "  void init(uint32_t block = 128) {{");
        let _ = writeln!(out, "    uint64_t p_tiles = tiles.ptr(); uint32_t n = n_inst;");
        let _ = writeln!(out, "    void* args[] = {{&p_tiles, &n}};");
        let _ = writeln!(
            out,
            "    uint32_t grid = (n_inst + block - 1) / block;"
        );
        let _ = writeln!(
            out,
            "    drv->launch(fn_init, grid, 1, 1, block, 1, 1, 0, nullptr, args);"
        );
        let _ = writeln!(out, "  }}");
        let _ = writeln!(
            out,
            "  void reset(uint64_t d_in, uint64_t d_out, uint32_t cycles, uint64_t d_assert = 0, uint32_t block = 128) {{"
        );
        let _ = writeln!(out, "    if (!fn_reset) return;");
        let _ = writeln!(
            out,
            "    uint64_t p_tiles = tiles.ptr(); uint32_t n = n_inst;"
        );
        let _ = writeln!(
            out,
            "    void* args[] = {{&p_tiles, &d_in, &d_out, &n, &cycles, &d_assert}};"
        );
        let _ = writeln!(
            out,
            "    uint32_t grid = (n_inst + block - 1) / block;"
        );
        let _ = writeln!(
            out,
            "    drv->launch(fn_reset, grid, 1, 1, block, 1, 1, 0, nullptr, args);"
        );
        let _ = writeln!(out, "  }}");
        let _ = writeln!(
            out,
            "  void step(uint64_t d_in, uint64_t d_out, uint32_t cycles, uint32_t io_mode = 0, uint64_t d_assert = 0, uint32_t block = 128) {{"
        );
        let _ = writeln!(
            out,
            "    if (!fn_step) throw std::runtime_error(\"neo_gpu_step kernel not present (built with NEO_GPU_NO_DEFAULT_KERNELS)\");"
        );
        let _ = writeln!(
            out,
            "    uint64_t p_tiles = tiles.ptr(); uint32_t n = n_inst;"
        );
        let _ = writeln!(
            out,
            "    void* args[] = {{&p_tiles, &d_in, &d_out, &n, &cycles, &io_mode, &d_assert}};"
        );
        let _ = writeln!(
            out,
            "    uint32_t grid = (n_inst + block - 1) / block;"
        );
        let _ = writeln!(
            out,
            "    drv->launch(fn_step, grid, 1, 1, block, 1, 1, 0, nullptr, args);"
        );
        let _ = writeln!(out, "  }}");
        let _ = writeln!(out, "}};\n}} // namespace neo_gpu\n");
    }
    let _ = writeln!(out, "#endif // !defined(__NVPTX__) && defined(NEO_GPU_HOST_DRIVER)\n");
}

const GPU_PRELUDE_AND_STL: &str = r#"#if defined(__CUDACC__)
#define NEO_GPU_HD __host__ __device__
#define NEO_GPU_DEV __device__
#define NEO_GPU_KERNEL __global__
#define NEO_GPU_INLINE __forceinline__
#define NEO_GPU_NOINLINE __noinline__
#define NEO_GPU_RESTRICT __restrict__
#elif defined(__NVPTX__)
#define NEO_GPU_HD
#define NEO_GPU_DEV
#define NEO_GPU_KERNEL [[clang::nvptx_kernel]]
#define NEO_GPU_INLINE [[gnu::always_inline]] inline
#define NEO_GPU_NOINLINE [[gnu::noinline]]
#define NEO_GPU_RESTRICT __restrict__
#else
#define NEO_GPU_HD
#define NEO_GPU_DEV
#define NEO_GPU_KERNEL
#define NEO_GPU_INLINE inline
#define NEO_GPU_NOINLINE
#define NEO_GPU_RESTRICT __restrict__
#endif

#if defined(__NVPTX__) && !defined(__CUDACC__)
using uint8_t = unsigned char;
using uint16_t = unsigned short;
using uint32_t = unsigned int;
using uint64_t = unsigned long long;
using int8_t = signed char;
using int16_t = short;
using int32_t = int;
using int64_t = long long;
using size_t = unsigned long long;

namespace std {
template <typename T, size_t N>
struct array {
  T data_[N];
  constexpr T& operator[](size_t i) noexcept { return data_[i]; }
  constexpr const T& operator[](size_t i) const noexcept { return data_[i]; }
  constexpr T* data() noexcept { return data_; }
  constexpr const T* data() const noexcept { return data_; }
  static constexpr size_t size() noexcept { return N; }
  constexpr void fill(const T& v) noexcept { for (size_t i = 0; i < N; ++i) data_[i] = v; }
};
template <bool B, typename T, typename F> struct conditional { using type = T; };
template <typename T, typename F> struct conditional<false, T, F> { using type = F; };
template <bool B, typename T, typename F> using conditional_t = typename conditional<B, T, F>::type;
template <typename T, typename U> struct is_same { static constexpr bool value = false; };
template <typename T> struct is_same<T, T> { static constexpr bool value = true; };
template <typename T, typename U> inline constexpr bool is_same_v = is_same<T, U>::value;
template <typename T> struct is_integral { static constexpr bool value = false; };
template <> struct is_integral<bool> { static constexpr bool value = true; };
template <> struct is_integral<unsigned char> { static constexpr bool value = true; };
template <> struct is_integral<unsigned short> { static constexpr bool value = true; };
template <> struct is_integral<unsigned int> { static constexpr bool value = true; };
template <> struct is_integral<unsigned long long> { static constexpr bool value = true; };
template <> struct is_integral<signed char> { static constexpr bool value = true; };
template <> struct is_integral<short> { static constexpr bool value = true; };
template <> struct is_integral<int> { static constexpr bool value = true; };
template <> struct is_integral<long long> { static constexpr bool value = true; };
template <typename T> inline constexpr bool is_integral_v = is_integral<T>::value;

inline constexpr int countr_zero(uint8_t x) noexcept { return x ? __builtin_ctz(x) : 8; }
inline constexpr int countr_zero(uint16_t x) noexcept { return x ? __builtin_ctz(x) : 16; }
inline constexpr int countr_zero(uint32_t x) noexcept { return x ? __builtin_ctz(x) : 32; }
inline constexpr int countr_zero(uint64_t x) noexcept { return x ? __builtin_ctzll(x) : 64; }
inline constexpr int countl_zero(uint64_t x) noexcept { return x ? __builtin_clzll(x) : 64; }
} // namespace std
#else
#include <array>
#include <bit>
#include <cstddef>
#include <cstdint>
#include <cstring>
#include <type_traits>
#endif

NEO_GPU_DEV NEO_GPU_INLINE uint32_t neo_gpu_tid_x() noexcept {
#if defined(__CUDACC__)
  return threadIdx.x;
#elif defined(__NVPTX__)
  return __nvvm_read_ptx_sreg_tid_x();
#else
  return 0u;
#endif
}

NEO_GPU_DEV NEO_GPU_INLINE uint32_t neo_gpu_ctaid_x() noexcept {
#if defined(__CUDACC__)
  return blockIdx.x;
#elif defined(__NVPTX__)
  return __nvvm_read_ptx_sreg_ctaid_x();
#else
  return 0u;
#endif
}

NEO_GPU_DEV NEO_GPU_INLINE uint32_t neo_gpu_ntid_x() noexcept {
#if defined(__CUDACC__)
  return blockDim.x;
#elif defined(__NVPTX__)
  return __nvvm_read_ptx_sreg_ntid_x();
#else
  return 1u;
#endif
}

NEO_GPU_DEV NEO_GPU_INLINE uint32_t neo_gpu_global_id() noexcept {
  return neo_gpu_ctaid_x() * neo_gpu_ntid_x() + neo_gpu_tid_x();
}

"#;

const GPU_RUNTIME_HELPERS: &str = r#"#ifndef NEO_SIM_RUNTIME_DEFINED
#define NEO_SIM_RUNTIME_DEFINED
namespace neo_sim {

using u128_t = unsigned __int128;
using i128_t = __int128;

#if NEO_GPU_32BIT_LIMBS
inline constexpr uint32_t LIMB_BITS = 32u;
using limb_t = uint32_t;
using slimb_t = int32_t;
using dlimb_t = uint64_t;
#else
inline constexpr uint32_t LIMB_BITS = 64u;
using limb_t = uint64_t;
using slimb_t = int64_t;
using dlimb_t = u128_t;
#endif

NEO_GPU_HD NEO_GPU_INLINE constexpr u128_t make_u128(uint64_t hi, uint64_t lo) noexcept {
  return (static_cast<u128_t>(hi) << 64) | static_cast<u128_t>(lo);
}

NEO_GPU_HD NEO_GPU_INLINE constexpr dlimb_t make_dlimb(limb_t hi, limb_t lo) noexcept {
  return (static_cast<dlimb_t>(hi) << LIMB_BITS) | static_cast<dlimb_t>(lo);
}

template <uint32_t W>
struct BitVec {
  static constexpr size_t NW64 = (W + 63) / 64;
  static constexpr size_t NW = (W + LIMB_BITS - 1) / LIMB_BITS;
  static constexpr limb_t TOP_MASK =
      (W % LIMB_BITS == 0) ? ~limb_t(0) : ((limb_t(1) << (W % LIMB_BITS)) - 1);
  limb_t w[NW]{};

  NEO_GPU_HD NEO_GPU_INLINE static constexpr BitVec from_words(std::array<uint64_t, NW64> arr) noexcept {
    BitVec r{};
    if constexpr (LIMB_BITS == 64) {
      for (size_t i = 0; i < NW; ++i) r.w[i] = arr[i];
    } else {
      for (size_t i = 0; i < NW64; ++i) {
        r.w[2 * i] = static_cast<uint32_t>(arr[i]);
        if (2 * i + 1 < NW) r.w[2 * i + 1] = static_cast<uint32_t>(arr[i] >> 32);
      }
    }
    r.w[NW - 1] &= TOP_MASK;
    return r;
  }

  NEO_GPU_HD NEO_GPU_INLINE static constexpr BitVec from_u64(uint64_t v) noexcept {
    BitVec r{};
    for (size_t i = 0; i < NW && i * LIMB_BITS < 64; ++i) {
      r.w[i] = static_cast<limb_t>(v >> (i * LIMB_BITS));
    }
    r.w[NW - 1] &= TOP_MASK;
    return r;
  }

  NEO_GPU_HD NEO_GPU_INLINE static constexpr BitVec from_u128(u128_t v) noexcept {
    BitVec r{};
    for (size_t i = 0; i < NW && i * LIMB_BITS < 128; ++i) {
      r.w[i] = static_cast<limb_t>(v >> (i * LIMB_BITS));
    }
    r.w[NW - 1] &= TOP_MASK;
    return r;
  }

  NEO_GPU_HD NEO_GPU_INLINE constexpr uint64_t word64(size_t i) const noexcept {
    if constexpr (LIMB_BITS == 64) {
      return (i < NW) ? w[i] : 0ULL;
    } else {
      uint64_t lo = (2 * i < NW) ? static_cast<uint64_t>(w[2 * i]) : 0ULL;
      uint64_t hi = (2 * i + 1 < NW) ? static_cast<uint64_t>(w[2 * i + 1]) : 0ULL;
      return lo | (hi << 32);
    }
  }

  NEO_GPU_HD NEO_GPU_INLINE constexpr void set_word64(size_t i, uint64_t v) noexcept {
    if constexpr (LIMB_BITS == 64) {
      if (i < NW) w[i] = v;
    } else {
      if (2 * i < NW) w[2 * i] = static_cast<uint32_t>(v);
      if (2 * i + 1 < NW) w[2 * i + 1] = static_cast<uint32_t>(v >> 32);
    }
    mask_top();
  }

  NEO_GPU_HD NEO_GPU_INLINE constexpr void mask_top() noexcept { w[NW - 1] &= TOP_MASK; }

  NEO_GPU_HD NEO_GPU_INLINE constexpr bool nonzero() const noexcept {
    limb_t acc = 0;
    for (size_t i = 0; i < NW; ++i) acc |= w[i];
    return acc != 0;
  }

  NEO_GPU_HD NEO_GPU_INLINE constexpr bool get_bit(uint32_t pos) const noexcept {
    return (pos < W) ? (((w[pos / LIMB_BITS] >> (pos % LIMB_BITS)) & limb_t(1)) != 0) : false;
  }

  NEO_GPU_HD NEO_GPU_INLINE constexpr void set_bit(uint32_t pos, bool v) noexcept {
    if (pos < W) {
      if (v) w[pos / LIMB_BITS] |= (limb_t(1) << (pos % LIMB_BITS));
      else w[pos / LIMB_BITS] &= ~(limb_t(1) << (pos % LIMB_BITS));
    }
  }

  NEO_GPU_HD NEO_GPU_INLINE constexpr bool sign_bit() const noexcept { return get_bit(W - 1); }

  NEO_GPU_HD NEO_GPU_INLINE constexpr bool operator==(const BitVec& o) const noexcept {
    for (size_t i = 0; i < NW; ++i) if (w[i] != o.w[i]) return false;
    return true;
  }
  NEO_GPU_HD NEO_GPU_INLINE constexpr bool operator!=(const BitVec& o) const noexcept { return !(*this == o); }
  NEO_GPU_HD NEO_GPU_INLINE constexpr bool operator<(const BitVec& o) const noexcept {
    for (size_t i = NW; i-- > 0;) {
      if (w[i] != o.w[i]) return w[i] < o.w[i];
    }
    return false;
  }
  NEO_GPU_HD NEO_GPU_INLINE constexpr bool operator<=(const BitVec& o) const noexcept { return !(o < *this); }
  NEO_GPU_HD NEO_GPU_INLINE constexpr bool operator>(const BitVec& o) const noexcept { return o < *this; }
  NEO_GPU_HD NEO_GPU_INLINE constexpr bool operator>=(const BitVec& o) const noexcept { return !(*this < o); }
};

template <uint32_t W>
struct Storage {
  using type = std::conditional_t<(W <= 8), uint8_t,
               std::conditional_t<(W <= 16), uint16_t,
               std::conditional_t<(W <= 32), uint32_t,
               std::conditional_t<(W <= 64), uint64_t,
               std::conditional_t<(W <= 128), u128_t, BitVec<W>>>>>>;
};
template <uint32_t W> using storage_t = typename Storage<W>::type;
template <uint32_t W>
using param_t = std::conditional_t<(W <= 128), storage_t<W>, const BitVec<W>&>;

template <uint32_t W>
NEO_GPU_HD NEO_GPU_INLINE constexpr storage_t<W> mask(storage_t<W> x) noexcept {
  if constexpr (W == 0) {
    return 0;
  } else if constexpr (W <= 64) {
    if constexpr (W == 64) return x;
    else return static_cast<storage_t<W>>(x & ((uint64_t(1) << W) - 1));
  } else if constexpr (W <= 128) {
    if constexpr (W == 128) return x;
    else return x & ((u128_t(1) << W) - 1);
  } else {
    x.mask_top();
    return x;
  }
}

template <uint32_t W>
NEO_GPU_HD NEO_GPU_INLINE constexpr storage_t<W> bit_not(param_t<W> a) noexcept {
  if constexpr (W <= 128) {
    return mask<W>(static_cast<storage_t<W>>(~a));
  } else {
    BitVec<W> r{};
    for (size_t i = 0; i < BitVec<W>::NW; ++i) r.w[i] = ~a.w[i];
    r.mask_top();
    return r;
  }
}

template <uint32_t W>
NEO_GPU_HD NEO_GPU_INLINE constexpr uint8_t log_not(param_t<W> a) noexcept {
  if constexpr (W <= 128) return uint8_t(a == 0);
  else return uint8_t(!a.nonzero());
}

template <uint32_t W>
NEO_GPU_HD NEO_GPU_INLINE constexpr uint8_t red_and(param_t<W> a) noexcept {
  if constexpr (W == 0) return 1;
  else if constexpr (W <= 64) {
    constexpr uint64_t m = (W == 64) ? ~uint64_t(0) : ((uint64_t(1) << W) - 1);
    return uint8_t(static_cast<uint64_t>(a) == m);
  } else if constexpr (W <= 128) {
    constexpr u128_t m = (W == 128) ? ~u128_t(0) : ((u128_t(1) << W) - 1);
    return uint8_t(a == m);
  } else {
    for (size_t i = 0; i + 1 < BitVec<W>::NW; ++i) if (a.w[i] != ~limb_t(0)) return 0;
    return uint8_t(a.w[BitVec<W>::NW - 1] == BitVec<W>::TOP_MASK);
  }
}

template <uint32_t W>
NEO_GPU_HD NEO_GPU_INLINE constexpr uint8_t red_or(param_t<W> a) noexcept {
  if constexpr (W <= 128) return uint8_t(a != 0);
  else return uint8_t(a.nonzero());
}

template <uint32_t W>
NEO_GPU_HD NEO_GPU_INLINE constexpr uint8_t red_xor(param_t<W> a) noexcept {
  if constexpr (W <= 64) {
    return uint8_t(__builtin_parityll(static_cast<unsigned long long>(a)));
  } else if constexpr (W <= 128) {
    uint64_t x = static_cast<uint64_t>(a) ^ static_cast<uint64_t>(a >> 64);
    return uint8_t(__builtin_parityll(x));
  } else {
    limb_t x = 0;
    for (size_t i = 0; i < BitVec<W>::NW; ++i) x ^= a.w[i];
    if constexpr (LIMB_BITS == 32) return uint8_t(__builtin_parity(x));
    else return uint8_t(__builtin_parityll(x));
  }
}

template <uint32_t W>
NEO_GPU_HD NEO_GPU_INLINE constexpr storage_t<W> bit_and(param_t<W> a, param_t<W> b) noexcept {
  if constexpr (W <= 128) return static_cast<storage_t<W>>(a & b);
  else {
    BitVec<W> r{};
    for (size_t i = 0; i < BitVec<W>::NW; ++i) r.w[i] = a.w[i] & b.w[i];
    return r;
  }
}

template <uint32_t W>
NEO_GPU_HD NEO_GPU_INLINE constexpr storage_t<W> bit_or(param_t<W> a, param_t<W> b) noexcept {
  if constexpr (W <= 128) return static_cast<storage_t<W>>(a | b);
  else {
    BitVec<W> r{};
    for (size_t i = 0; i < BitVec<W>::NW; ++i) r.w[i] = a.w[i] | b.w[i];
    return r;
  }
}

template <uint32_t W>
NEO_GPU_HD NEO_GPU_INLINE constexpr storage_t<W> bit_xor(param_t<W> a, param_t<W> b) noexcept {
  if constexpr (W <= 128) return static_cast<storage_t<W>>(a ^ b);
  else {
    BitVec<W> r{};
    for (size_t i = 0; i < BitVec<W>::NW; ++i) r.w[i] = a.w[i] ^ b.w[i];
    return r;
  }
}

template <uint32_t W>
NEO_GPU_HD NEO_GPU_INLINE constexpr storage_t<W> add(param_t<W> a, param_t<W> b) noexcept {
  if constexpr (W <= 128) return mask<W>(static_cast<storage_t<W>>(a + b));
  else {
    BitVec<W> r{};
    dlimb_t carry = 0;
    for (size_t i = 0; i < BitVec<W>::NW; ++i) {
      dlimb_t s = dlimb_t(a.w[i]) + dlimb_t(b.w[i]) + carry;
      r.w[i] = static_cast<limb_t>(s);
      carry = s >> LIMB_BITS;
    }
    r.mask_top();
    return r;
  }
}

template <uint32_t W>
NEO_GPU_HD NEO_GPU_INLINE constexpr storage_t<W> sub(param_t<W> a, param_t<W> b) noexcept {
  if constexpr (W <= 128) return mask<W>(static_cast<storage_t<W>>(a - b));
  else {
    BitVec<W> r{};
    dlimb_t borrow = 0;
    for (size_t i = 0; i < BitVec<W>::NW; ++i) {
      dlimb_t av = dlimb_t(a.w[i]);
      dlimb_t bv = dlimb_t(b.w[i]) + borrow;
      r.w[i] = static_cast<limb_t>(av - bv);
      borrow = (av < bv) ? 1 : 0;
    }
    r.mask_top();
    return r;
  }
}

template <uint32_t W>
NEO_GPU_HD NEO_GPU_INLINE constexpr storage_t<W> mul(param_t<W> a, param_t<W> b) noexcept {
  if constexpr (W <= 128) return mask<W>(static_cast<storage_t<W>>(a * b));
  else {
    BitVec<W> r{};
    for (size_t i = 0; i < BitVec<W>::NW; ++i) {
      dlimb_t carry = 0;
      for (size_t j = 0; i + j < BitVec<W>::NW; ++j) {
        dlimb_t prod = dlimb_t(a.w[i]) * dlimb_t(b.w[j]) + dlimb_t(r.w[i + j]) + carry;
        r.w[i + j] = static_cast<limb_t>(prod);
        carry = prod >> LIMB_BITS;
      }
    }
    r.mask_top();
    return r;
  }
}

template <uint32_t W>
NEO_GPU_HD NEO_GPU_INLINE constexpr storage_t<W> udiv(param_t<W> a, param_t<W> b) noexcept {
  if constexpr (W <= 128) {
    return (b == 0) ? storage_t<W>(0) : static_cast<storage_t<W>>(a / b);
  } else {
    if (!b.nonzero()) return BitVec<W>{};
    BitVec<W> q{}, rem{};
    for (uint32_t i = W; i-- > 0;) {
      for (size_t k = BitVec<W>::NW; k-- > 0;) {
        rem.w[k] = (rem.w[k] << 1) | ((k > 0) ? (rem.w[k - 1] >> (LIMB_BITS - 1)) : 0);
      }
      rem.w[0] |= limb_t(a.get_bit(i));
      rem.mask_top();
      if (rem >= b) {
        rem = sub<W>(rem, b);
        q.set_bit(i, true);
      }
    }
    return q;
  }
}

template <uint32_t W>
NEO_GPU_HD NEO_GPU_INLINE constexpr storage_t<W> urem(param_t<W> a, param_t<W> b) noexcept {
  if constexpr (W <= 128) {
    return (b == 0) ? storage_t<W>(0) : static_cast<storage_t<W>>(a % b);
  } else {
    if (!b.nonzero()) return BitVec<W>{};
    BitVec<W> rem{};
    for (uint32_t i = W; i-- > 0;) {
      for (size_t k = BitVec<W>::NW; k-- > 0;) {
        rem.w[k] = (rem.w[k] << 1) | ((k > 0) ? (rem.w[k - 1] >> (LIMB_BITS - 1)) : 0);
      }
      rem.w[0] |= limb_t(a.get_bit(i));
      rem.mask_top();
      if (rem >= b) rem = sub<W>(rem, b);
    }
    return rem;
  }
}

template <typename ShT>
NEO_GPU_HD NEO_GPU_INLINE constexpr uint64_t to_shift_amt(const ShT& s) noexcept {
  if constexpr (std::is_integral_v<ShT> || std::is_same_v<ShT, u128_t>) {
    return (s >= 0x1000000ULL) ? 0x1000000ULL : static_cast<uint64_t>(s);
  } else if constexpr (requires { typename ShT::neo_warp_slot_tag; }) {
    return to_shift_amt(s.read());
  } else {
    for (size_t i = 1; i < ShT::NW; ++i) {
      if (i * LIMB_BITS >= 64 && s.w[i] != 0) return 0x1000000ULL;
    }
    return s.word64(0);
  }
}

template <uint32_t W, typename ShT>
NEO_GPU_HD NEO_GPU_INLINE constexpr storage_t<W> shl(param_t<W> a, const ShT& sh_in) noexcept {
  uint64_t sh = to_shift_amt(sh_in);
  if (sh >= W) return storage_t<W>{};
  if constexpr (W <= 128) {
    return mask<W>(static_cast<storage_t<W>>(a << sh));
  } else {
    BitVec<W> r{};
    uint32_t ws = static_cast<uint32_t>(sh / LIMB_BITS);
    uint32_t bs = static_cast<uint32_t>(sh % LIMB_BITS);
    for (size_t i = ws; i < BitVec<W>::NW; ++i) {
      r.w[i] = a.w[i - ws] << bs;
      if (bs != 0 && i > ws) r.w[i] |= a.w[i - ws - 1] >> (LIMB_BITS - bs);
    }
    r.mask_top();
    return r;
  }
}

template <uint32_t W, typename ShT>
NEO_GPU_HD NEO_GPU_INLINE constexpr storage_t<W> lshr(param_t<W> a, const ShT& sh_in) noexcept {
  uint64_t sh = to_shift_amt(sh_in);
  if (sh >= W) return storage_t<W>{};
  if constexpr (W <= 128) {
    return static_cast<storage_t<W>>(a >> sh);
  } else {
    BitVec<W> r{};
    uint32_t ws = static_cast<uint32_t>(sh / LIMB_BITS);
    uint32_t bs = static_cast<uint32_t>(sh % LIMB_BITS);
    for (size_t i = 0; i + ws < BitVec<W>::NW; ++i) {
      r.w[i] = a.w[i + ws] >> bs;
      if (bs != 0 && i + ws + 1 < BitVec<W>::NW) r.w[i] |= a.w[i + ws + 1] << (LIMB_BITS - bs);
    }
    r.mask_top();
    return r;
  }
}

template <uint32_t W, typename ShT>
NEO_GPU_HD NEO_GPU_INLINE constexpr storage_t<W> ashr(param_t<W> a, const ShT& sh_in) noexcept {
  uint64_t sh = to_shift_amt(sh_in);
  if constexpr (W <= 64) {
    constexpr uint32_t shift_top = 64 - W;
    int64_t s = static_cast<int64_t>(static_cast<uint64_t>(a) << shift_top) >> shift_top;
    if (sh >= W) return mask<W>(static_cast<storage_t<W>>(s < 0 ? ~uint64_t(0) : uint64_t(0)));
    return mask<W>(static_cast<storage_t<W>>(s >> sh));
  } else if constexpr (W <= 128) {
    constexpr uint32_t shift_top = 128 - W;
    i128_t s = static_cast<i128_t>(a << shift_top) >> shift_top;
    if (sh >= W) return mask<W>(s < 0 ? ~u128_t(0) : u128_t(0));
    return mask<W>(static_cast<u128_t>(s >> sh));
  } else {
    constexpr size_t top = BitVec<W>::NW - 1;
    constexpr uint32_t pad = BitVec<W>::NW * LIMB_BITS - W;
    const slimb_t high = static_cast<slimb_t>(a.w[top] << pad) >> pad;
    if (sh >= W) sh = W - 1;
    const size_t ws = sh / LIMB_BITS;
    const unsigned bs = sh % LIMB_BITS;
    const size_t last = top - ws;
    BitVec<W> r{};
    for (size_t i = 0; i < last; ++i) {
      const size_t j = i + ws;
      const limb_t upper = j + 1 == top ? static_cast<limb_t>(high) : a.w[j + 1];
      r.w[i] = static_cast<limb_t>(make_dlimb(upper, a.w[j]) >> bs);
    }
    r.w[last] = static_cast<limb_t>(high >> bs);
    for (size_t i = last + 1; i <= top; ++i) r.w[i] = static_cast<limb_t>(high >> (LIMB_BITS - 1));
    r.mask_top();
    return r;
  }
}

template <uint32_t W>
NEO_GPU_HD NEO_GPU_INLINE constexpr uint8_t slt(param_t<W> a, param_t<W> b) noexcept {
  if constexpr (W <= 64) {
    constexpr uint32_t st = 64 - W;
    int64_t sa = static_cast<int64_t>(static_cast<uint64_t>(a) << st) >> st;
    int64_t sb = static_cast<int64_t>(static_cast<uint64_t>(b) << st) >> st;
    return uint8_t(sa < sb);
  } else if constexpr (W <= 128) {
    constexpr uint32_t st = 128 - W;
    i128_t sa = static_cast<i128_t>(a << st) >> st;
    i128_t sb = static_cast<i128_t>(b << st) >> st;
    return uint8_t(sa < sb);
  } else {
    bool na = a.sign_bit(), nb = b.sign_bit();
    if (na != nb) return uint8_t(na);
    return uint8_t(a < b);
  }
}
template <uint32_t W> NEO_GPU_HD NEO_GPU_INLINE constexpr uint8_t slte(param_t<W> a, param_t<W> b) noexcept { return uint8_t(!slt<W>(b, a)); }
template <uint32_t W> NEO_GPU_HD NEO_GPU_INLINE constexpr uint8_t sgt(param_t<W> a, param_t<W> b) noexcept { return slt<W>(b, a); }
template <uint32_t W> NEO_GPU_HD NEO_GPU_INLINE constexpr uint8_t sgte(param_t<W> a, param_t<W> b) noexcept { return uint8_t(!slt<W>(a, b)); }

template <uint32_t FromW, uint32_t ToW>
NEO_GPU_HD NEO_GPU_INLINE constexpr storage_t<ToW> zext(param_t<FromW> a) noexcept {
  if constexpr (FromW <= 128 && ToW <= 128) {
    return mask<ToW>(static_cast<storage_t<ToW>>(a));
  } else if constexpr (FromW <= 64 && ToW > 128) {
    return BitVec<ToW>::from_u64(static_cast<uint64_t>(a));
  } else if constexpr (FromW <= 128 && ToW > 128) {
    return BitVec<ToW>::from_u128(static_cast<u128_t>(a));
  } else if constexpr (FromW > 128 && ToW <= 64) {
    return mask<ToW>(static_cast<storage_t<ToW>>(a.word64(0)));
  } else if constexpr (FromW > 128 && ToW <= 128) {
    return mask<ToW>(make_u128(a.word64(1), a.word64(0)));
  } else {
    BitVec<ToW> r{};
    constexpr size_t n = (BitVec<FromW>::NW < BitVec<ToW>::NW) ? BitVec<FromW>::NW : BitVec<ToW>::NW;
    for (size_t i = 0; i < n; ++i) r.w[i] = a.w[i];
    r.mask_top();
    return r;
  }
}

template <uint32_t FromW, uint32_t ToW>
NEO_GPU_HD NEO_GPU_INLINE constexpr storage_t<ToW> sext(param_t<FromW> a) noexcept {
  if constexpr (ToW <= FromW) {
    return zext<FromW, ToW>(a);
  } else if constexpr (FromW <= 64 && ToW <= 64) {
    constexpr uint32_t st = 64 - FromW;
    int64_t s = static_cast<int64_t>(static_cast<uint64_t>(a) << st) >> st;
    return mask<ToW>(static_cast<storage_t<ToW>>(s));
  } else if constexpr (FromW <= 128 && ToW <= 128) {
    constexpr uint32_t st = 128 - FromW;
    i128_t s = static_cast<i128_t>(static_cast<u128_t>(a) << st) >> st;
    return mask<ToW>(static_cast<storage_t<ToW>>(s));
  } else {
    auto r = zext<FromW, ToW>(a);
    bool neg = false;
    if constexpr (FromW <= 64) neg = ((static_cast<uint64_t>(a) >> (FromW - 1)) & 1ULL) != 0;
    else if constexpr (FromW <= 128) neg = ((static_cast<u128_t>(a) >> (FromW - 1)) & 1) != 0;
    else neg = a.sign_bit();
    if (neg) {
      if constexpr (ToW <= 128) {
        r = mask<ToW>(static_cast<storage_t<ToW>>(r | (~u128_t(0) << FromW)));
      } else {
        uint32_t first_limb = FromW / LIMB_BITS;
        uint32_t first_bit = FromW % LIMB_BITS;
        if (first_bit != 0) {
          r.w[first_limb] |= (~limb_t(0) << first_bit);
          ++first_limb;
        }
        for (size_t i = first_limb; i < BitVec<ToW>::NW; ++i) r.w[i] = ~limb_t(0);
        r.mask_top();
      }
    }
    return r;
  }
}

template <uint32_t SrcW>
NEO_GPU_HD NEO_GPU_INLINE constexpr uint64_t read_u64_bits_at(const BitVec<SrcW>& a, uint32_t lo) noexcept {
  if constexpr (LIMB_BITS == 64) {
    uint32_t ws = lo >> 6;
    uint32_t bs = lo & 63u;
    uint64_t v = (ws < BitVec<SrcW>::NW) ? (a.w[ws] >> bs) : 0ULL;
    if (bs != 0 && ws + 1 < BitVec<SrcW>::NW) v |= a.w[ws + 1] << (64u - bs);
    return v;
  } else {
    uint32_t ws = lo >> 5;
    uint32_t bs = lo & 31u;
    uint64_t v = (ws < BitVec<SrcW>::NW) ? static_cast<uint64_t>(a.w[ws] >> bs) : 0ULL;
    if (ws + 1 < BitVec<SrcW>::NW) v |= static_cast<uint64_t>(a.w[ws + 1]) << (32u - bs);
    if (bs != 0 && ws + 2 < BitVec<SrcW>::NW) v |= static_cast<uint64_t>(a.w[ws + 2]) << (64u - bs);
    return v;
  }
}

template <uint32_t SrcW>
NEO_GPU_HD NEO_GPU_INLINE constexpr limb_t read_limb_bits_at(const BitVec<SrcW>& a, uint32_t lo) noexcept {
  uint32_t ws = lo / LIMB_BITS;
  uint32_t bs = lo % LIMB_BITS;
  limb_t v = (ws < BitVec<SrcW>::NW) ? (a.w[ws] >> bs) : limb_t(0);
  if (bs != 0 && ws + 1 < BitVec<SrcW>::NW) v |= a.w[ws + 1] << (LIMB_BITS - bs);
  return v;
}

template <uint32_t SrcW, uint32_t Hi, uint32_t Lo>
NEO_GPU_HD NEO_GPU_INLINE constexpr storage_t<Hi - Lo + 1> slice(param_t<SrcW> a) noexcept {
  constexpr uint32_t OutW = Hi - Lo + 1;
  if constexpr (SrcW <= 128 && OutW <= 128) {
    return mask<OutW>(static_cast<storage_t<OutW>>(a >> Lo));
  } else if constexpr (OutW <= 32 && LIMB_BITS == 32) {
    constexpr size_t ws = Lo / 32;
    constexpr uint32_t bs = Lo % 32;
    uint32_t w0 = a.w[ws] >> bs;
    if constexpr (bs + OutW > 32 && ws + 1 < BitVec<SrcW>::NW) {
      w0 |= a.w[ws + 1] << (32 - bs);
    }
    return mask<OutW>(static_cast<storage_t<OutW>>(w0));
  } else if constexpr (OutW <= 64) {
    return mask<OutW>(static_cast<storage_t<OutW>>(read_u64_bits_at<SrcW>(a, Lo)));
  } else if constexpr (OutW <= 128) {
    uint64_t w0 = read_u64_bits_at<SrcW>(a, Lo);
    uint64_t w1 = read_u64_bits_at<SrcW>(a, Lo + 64u);
    return mask<OutW>(make_u128(w1, w0));
  } else {
    BitVec<OutW> r{};
    for (size_t i = 0; i < BitVec<OutW>::NW; ++i) {
      r.w[i] = read_limb_bits_at<SrcW>(a, Lo + static_cast<uint32_t>(i * LIMB_BITS));
    }
    r.mask_top();
    return r;
  }
}

template <uint32_t DstW>
NEO_GPU_HD NEO_GPU_INLINE constexpr void set_limb_bits_at(BitVec<DstW>& dst, uint32_t bit, limb_t v, uint32_t w) noexcept {
  uint32_t wi = bit / LIMB_BITS;
  uint32_t bo = bit % LIMB_BITS;
  limb_t m = (w == LIMB_BITS) ? ~limb_t(0) : ((limb_t(1) << w) - 1);
  v &= m;
  if (bo == 0) {
    if (w == LIMB_BITS) {
      if (wi < BitVec<DstW>::NW) dst.w[wi] = v;
    } else if (wi < BitVec<DstW>::NW) {
      dst.w[wi] = (dst.w[wi] & ~m) | v;
    }
  } else if (bo + w <= LIMB_BITS) {
    if (wi < BitVec<DstW>::NW) {
      dst.w[wi] = (dst.w[wi] & ~(m << bo)) | (v << bo);
    }
  } else {
    limb_t m0 = ~limb_t(0) << bo;
    uint32_t rem = bo + w - LIMB_BITS;
    limb_t hi_mask = (rem == LIMB_BITS) ? ~limb_t(0) : ((limb_t(1) << rem) - 1);
    if (wi < BitVec<DstW>::NW) dst.w[wi] = (dst.w[wi] & ~m0) | (v << bo);
    if (wi + 1 < BitVec<DstW>::NW) dst.w[wi + 1] = (dst.w[wi + 1] & ~hi_mask) | (v >> (LIMB_BITS - bo));
  }
}

template <uint32_t DstW, uint32_t Lo, uint32_t SW>
NEO_GPU_HD NEO_GPU_INLINE constexpr void set_slice_in_place(storage_t<DstW>& dst, param_t<SW> val) noexcept {
  if constexpr (DstW <= 64) {
    constexpr uint64_t sm = (SW == 64) ? ~uint64_t(0) : ((uint64_t(1) << SW) - 1);
    uint64_t cleared = static_cast<uint64_t>(dst) & ~(sm << Lo);
    uint64_t inserted = (static_cast<uint64_t>(val) & sm) << Lo;
    dst = mask<DstW>(static_cast<storage_t<DstW>>(cleared | inserted));
  } else if constexpr (DstW <= 128) {
    constexpr u128_t sm = (SW == 128) ? ~u128_t(0) : ((u128_t(1) << SW) - 1);
    u128_t cleared = dst & ~(sm << Lo);
    u128_t inserted = (static_cast<u128_t>(val) & sm) << Lo;
    dst = mask<DstW>(cleared | inserted);
  } else {
    if constexpr (SW <= 32) {
      set_limb_bits_at<DstW>(dst, Lo, static_cast<limb_t>(val), SW);
    } else if constexpr (SW <= 64) {
      if constexpr (LIMB_BITS == 64) {
        set_limb_bits_at<DstW>(dst, Lo, static_cast<uint64_t>(val), SW);
      } else {
        set_limb_bits_at<DstW>(dst, Lo, static_cast<uint32_t>(val), 32);
        set_limb_bits_at<DstW>(dst, Lo + 32u, static_cast<uint32_t>(static_cast<uint64_t>(val) >> 32), SW - 32u);
      }
    } else if constexpr (SW <= 128) {
      set_slice_in_place<DstW, Lo, 64>(dst, static_cast<uint64_t>(val));
      set_slice_in_place<DstW, Lo + 64u, SW - 64u>(dst, static_cast<storage_t<SW - 64>>(val >> 64));
    } else {
      constexpr size_t full = SW / LIMB_BITS;
      constexpr uint32_t rem = SW % LIMB_BITS;
      constexpr size_t ws = Lo / LIMB_BITS;
      constexpr uint32_t bs = Lo % LIMB_BITS;
      for (size_t i = 0; i < full; ++i) {
        limb_t v = val.w[i];
        if constexpr (bs == 0) {
          if (ws + i < BitVec<DstW>::NW) dst.w[ws + i] = v;
        } else {
          constexpr limb_t m0 = ~limb_t(0) << bs;
          if (ws + i < BitVec<DstW>::NW) dst.w[ws + i] = (dst.w[ws + i] & ~m0) | (v << bs);
          if (ws + i + 1 < BitVec<DstW>::NW) dst.w[ws + i + 1] = (dst.w[ws + i + 1] & m0) | (v >> (LIMB_BITS - bs));
        }
      }
      if constexpr (rem != 0) {
        set_limb_bits_at<DstW>(dst, Lo + static_cast<uint32_t>(full * LIMB_BITS), val.w[full], rem);
      }
    }
    if constexpr (Lo + SW > DstW) dst.mask_top();
  }
}

NEO_GPU_HD NEO_GPU_INLINE constexpr void set_bv_u32_split(
    uint32_t& w0, uint32_t& w1, uint32_t bs, uint32_t sw, uint32_t v) noexcept {
  uint32_t lo_bits = 32U - bs;
  uint32_t hi_bits = sw - lo_bits;
  uint32_t m0 = ~uint32_t(0) << bs;
  uint32_t m1 = (hi_bits == 32U) ? ~uint32_t(0) : ((uint32_t(1) << hi_bits) - 1U);
  w0 = (w0 & ~m0) | (v << bs);
  w1 = (w1 & ~m1) | ((v >> lo_bits) & m1);
}

NEO_GPU_HD NEO_GPU_INLINE constexpr void set_bv_u64_aligned32(
    uint32_t& w0, uint32_t& w1, uint64_t v) noexcept {
  w0 = static_cast<uint32_t>(v);
  w1 = static_cast<uint32_t>(v >> 32);
}

NEO_GPU_HD NEO_GPU_INLINE constexpr void set_bv_u64_split(
    uint64_t& w0, uint64_t& w1, uint32_t bs, uint32_t sw, uint64_t v) noexcept {
  uint32_t lo_bits = 64U - bs;
  uint32_t hi_bits = sw - lo_bits;
  uint64_t m0 = ~uint64_t(0) << bs;
  uint64_t m1 = (uint64_t(1) << hi_bits) - 1;
  w0 = (w0 & ~m0) | (v << bs);
  w1 = (w1 & ~m1) | (v >> lo_bits);
}

template <uint32_t DstW, uint32_t Lo, uint32_t SW>
NEO_GPU_HD NEO_GPU_INLINE constexpr storage_t<DstW> set_slice(storage_t<DstW> dst, param_t<SW> val) noexcept {
  set_slice_in_place<DstW, Lo, SW>(dst, val);
  return dst;
}

template <uint32_t ElemW, uint32_t Count, uint32_t OutW>
NEO_GPU_HD NEO_GPU_INLINE constexpr storage_t<OutW> repeat(param_t<ElemW> a) noexcept {
  if constexpr (OutW <= 128) {
    storage_t<OutW> r{};
    for (uint32_t i = 0; i < Count; ++i) {
      r = static_cast<storage_t<OutW>>(r | (static_cast<storage_t<OutW>>(a) << (i * ElemW)));
    }
    return mask<OutW>(r);
  } else {
    BitVec<OutW> r{};
    if constexpr (ElemW == 1) {
      limb_t fill = (a != 0) ? ~limb_t(0) : limb_t(0);
      for (size_t i = 0; i < BitVec<OutW>::NW; ++i) r.w[i] = fill;
    } else if constexpr (ElemW == 8) {
      limb_t b = static_cast<limb_t>(static_cast<uint8_t>(a));
      limb_t fill = b * ((LIMB_BITS == 32) ? limb_t(0x01010101U) : limb_t(0x0101010101010101ULL));
      for (size_t i = 0; i < BitVec<OutW>::NW; ++i) r.w[i] = fill;
    } else if constexpr (ElemW == LIMB_BITS) {
      limb_t fill = static_cast<limb_t>(a);
      for (size_t i = 0; i < Count && i < BitVec<OutW>::NW; ++i) r.w[i] = fill;
    } else {
      for (uint32_t i = 0; i < Count; ++i) {
        runtime_set_slice_in_place<OutW, ElemW>(r, i * ElemW, a);
      }
    }
    r.mask_top();
    return r;
  }
}

template <uint32_t SrcW, uint32_t OutW>
NEO_GPU_HD NEO_GPU_INLINE constexpr storage_t<OutW> runtime_slice(param_t<SrcW> a, uint32_t lo) noexcept {
  if constexpr (SrcW <= 128 && OutW <= 128) {
    return mask<OutW>(static_cast<storage_t<OutW>>(a >> lo));
  } else if constexpr (OutW <= 32 && LIMB_BITS == 32) {
    return mask<OutW>(static_cast<storage_t<OutW>>(read_limb_bits_at<SrcW>(a, lo)));
  } else if constexpr (OutW <= 64) {
    return mask<OutW>(static_cast<storage_t<OutW>>(read_u64_bits_at<SrcW>(a, lo)));
  } else if constexpr (OutW <= 128) {
    uint64_t w0 = read_u64_bits_at<SrcW>(a, lo);
    uint64_t w1 = read_u64_bits_at<SrcW>(a, lo + 64u);
    return mask<OutW>(make_u128(w1, w0));
  } else {
    BitVec<OutW> r{};
    for (size_t i = 0; i < BitVec<OutW>::NW; ++i) {
      r.w[i] = read_limb_bits_at<SrcW>(a, lo + static_cast<uint32_t>(i * LIMB_BITS));
    }
    r.mask_top();
    return r;
  }
}

template <uint32_t DstW, uint32_t SW>
NEO_GPU_HD NEO_GPU_INLINE constexpr void runtime_set_slice_in_place(storage_t<DstW>& dst, uint32_t lo, param_t<SW> val) noexcept {
  if constexpr (DstW <= 128) {
    constexpr storage_t<DstW> elem_mask = (SW >= DstW) ? ~storage_t<DstW>(0)
        : ((storage_t<DstW>(1) << SW) - 1);
    storage_t<DstW> v = static_cast<storage_t<DstW>>(val) & elem_mask;
    dst = static_cast<storage_t<DstW>>((dst & ~(elem_mask << lo)) | (v << lo));
  } else if constexpr (SW <= 32) {
    set_limb_bits_at<DstW>(dst, lo, static_cast<limb_t>(val), SW);
  } else if constexpr (SW <= 64) {
    if constexpr (LIMB_BITS == 64) {
      set_limb_bits_at<DstW>(dst, lo, static_cast<uint64_t>(val), SW);
    } else {
      set_limb_bits_at<DstW>(dst, lo, static_cast<uint32_t>(val), 32);
      set_limb_bits_at<DstW>(dst, lo + 32u, static_cast<uint32_t>(static_cast<uint64_t>(val) >> 32), SW - 32u);
    }
  } else if constexpr (SW <= 128) {
    runtime_set_slice_in_place<DstW, 64>(dst, lo, static_cast<uint64_t>(val));
    runtime_set_slice_in_place<DstW, SW - 64>(dst, lo + 64u, static_cast<storage_t<SW - 64>>(val >> 64));
  } else {
    constexpr size_t full = SW / LIMB_BITS;
    constexpr uint32_t rem = SW % LIMB_BITS;
    for (size_t i = 0; i < full; ++i) {
      set_limb_bits_at<DstW>(dst, lo + static_cast<uint32_t>(i * LIMB_BITS), val.w[i], LIMB_BITS);
    }
    if constexpr (rem != 0) {
      set_limb_bits_at<DstW>(dst, lo + static_cast<uint32_t>(full * LIMB_BITS), val.w[full], rem);
    }
  }
  if constexpr (DstW > 128) dst.mask_top();
}

template <uint32_t W, uint32_t BaseLo, uint32_t Stride, uint32_t ElemW, uint32_t N, bool DefaultZero, bool ExactPow2 = false>
NEO_GPU_HD NEO_GPU_INLINE constexpr storage_t<ElemW> select_strided(param_t<W> base, uint64_t idx) noexcept {
  if constexpr (!ExactPow2) {
    if (idx >= N) {
      if constexpr (DefaultZero) return storage_t<ElemW>{};
      else idx = N - 1;
    }
  }
  if constexpr (W <= 128) {
    uint32_t bit = BaseLo + static_cast<uint32_t>(idx) * Stride;
    return mask<ElemW>(static_cast<storage_t<ElemW>>(base >> bit));
  } else if constexpr (N <= 8) {
    switch (static_cast<uint32_t>(idx)) {
      case 0: if constexpr (0u < N) return slice<W, BaseLo + ElemW - 1u, BaseLo>(base); break;
      case 1: if constexpr (1u < N) return slice<W, BaseLo + Stride + ElemW - 1u, BaseLo + Stride>(base); break;
      case 2: if constexpr (2u < N) return slice<W, BaseLo + 2u * Stride + ElemW - 1u, BaseLo + 2u * Stride>(base); break;
      case 3: if constexpr (3u < N) return slice<W, BaseLo + 3u * Stride + ElemW - 1u, BaseLo + 3u * Stride>(base); break;
      case 4: if constexpr (4u < N) return slice<W, BaseLo + 4u * Stride + ElemW - 1u, BaseLo + 4u * Stride>(base); break;
      case 5: if constexpr (5u < N) return slice<W, BaseLo + 5u * Stride + ElemW - 1u, BaseLo + 5u * Stride>(base); break;
      case 6: if constexpr (6u < N) return slice<W, BaseLo + 6u * Stride + ElemW - 1u, BaseLo + 6u * Stride>(base); break;
      case 7: if constexpr (7u < N) return slice<W, BaseLo + 7u * Stride + ElemW - 1u, BaseLo + 7u * Stride>(base); break;
      default: break;
    }
    if constexpr (DefaultZero) return storage_t<ElemW>{};
    else {
      constexpr uint32_t LAST = (N > 0u) ? (N - 1u) : 0u;
      return slice<W, BaseLo + LAST * Stride + ElemW - 1u, BaseLo + LAST * Stride>(base);
    }
  } else if constexpr (ElemW == 32 && Stride == 32 && (BaseLo % 32 == 0)) {
    uint32_t slot = (BaseLo / 32) + static_cast<uint32_t>(idx);
    if constexpr (LIMB_BITS == 32) return base.w[slot];
    else return static_cast<uint32_t>(base.w[slot >> 1] >> ((slot & 1u) * 32u));
  } else if constexpr (ElemW == 64 && Stride == 64 && (BaseLo % 64 == 0)) {
    if constexpr (LIMB_BITS == 64) return base.w[(BaseLo / 64) + static_cast<uint32_t>(idx)];
    else return base.word64((BaseLo / 64) + static_cast<uint32_t>(idx));
  } else {
    uint32_t bit = BaseLo + static_cast<uint32_t>(idx) * Stride;
    return runtime_slice<W, ElemW>(base, bit);
  }
}

template <uint32_t DstW, uint32_t BaseLo, uint32_t Stride, uint32_t ElemW, uint32_t N, bool ExactPow2 = false>
NEO_GPU_HD NEO_GPU_INLINE constexpr void set_slice_strided(storage_t<DstW>& dst, uint64_t idx, param_t<ElemW> val) noexcept {
  if constexpr (!ExactPow2) {
    if (idx >= N) return;
  }
  uint32_t bit = BaseLo + static_cast<uint32_t>(idx) * Stride;
  if constexpr (DstW > 128 && ElemW == 32 && Stride == 32 && (BaseLo % 32 == 0)) {
    uint32_t slot = (BaseLo / 32) + static_cast<uint32_t>(idx);
    if constexpr (LIMB_BITS == 32) {
      dst.w[slot] = static_cast<uint32_t>(val);
    } else {
      uint32_t wi = slot >> 1;
      uint32_t sh = (slot & 1u) * 32u;
      dst.w[wi] = (dst.w[wi] & ~(0xFFFFFFFFULL << sh)) | (static_cast<uint64_t>(static_cast<uint32_t>(val)) << sh);
    }
  } else if constexpr (DstW > 128 && ElemW == 64 && Stride == 64 && (BaseLo % 64 == 0)) {
    dst.set_word64((BaseLo / 64) + static_cast<uint32_t>(idx), static_cast<uint64_t>(val));
  } else {
    runtime_set_slice_in_place<DstW, ElemW>(dst, bit, val);
  }
}

template <uint32_t W, uint32_t BaseLo, uint32_t Stride, uint32_t ElemW, uint32_t N, bool GuaranteedOneHot>
NEO_GPU_HD NEO_GPU_INLINE constexpr storage_t<ElemW> select_onehot_strided(param_t<W> base, uint64_t m) noexcept {
  if constexpr (GuaranteedOneHot) {
    if (m == 0) return storage_t<ElemW>{};
    uint32_t idx = static_cast<uint32_t>(std::countr_zero(m));
    return select_strided<W, BaseLo, Stride, ElemW, N, true>(base, idx);
  } else {
    if (__builtin_expect((m & (m - 1)) == 0, 1)) {
      if (m == 0) return storage_t<ElemW>{};
      uint32_t idx = static_cast<uint32_t>(std::countr_zero(m));
      return select_strided<W, BaseLo, Stride, ElemW, N, true>(base, idx);
    }
    storage_t<ElemW> acc{};
    while (m) {
      uint32_t idx = static_cast<uint32_t>(std::countr_zero(m));
      m &= m - 1;
      acc = neo_sim::bit_or<ElemW>(acc, select_strided<W, BaseLo, Stride, ElemW, N, true>(base, idx));
    }
    return acc;
  }
}

template <uint32_t ElemW, uint32_t BaseLo, uint32_t Stride, uint32_t SubW, uint32_t Count, bool DefaultZero, bool ExactPow2 = false, size_t N>
NEO_GPU_HD NEO_GPU_INLINE constexpr storage_t<SubW> select_array(
    const std::array<storage_t<ElemW>, N>& arr, uint64_t idx) noexcept {
  if constexpr (!ExactPow2) {
    if (idx >= Count) {
      if constexpr (DefaultZero) return storage_t<SubW>{};
      else idx = Count - 1;
    }
  }
  if constexpr (Stride % ElemW == 0) {
    constexpr uint32_t Elem0 = BaseLo / ElemW;
    constexpr uint32_t ElemStride = Stride / ElemW;
    constexpr uint32_t FieldLo = BaseLo % ElemW;
    constexpr bool Pow2Mask = ExactPow2 && (Count > 0u) && ((Count & (Count - 1u)) == 0u);
    const uint32_t safe_idx = Pow2Mask ? (static_cast<uint32_t>(idx) & (Count - 1u))
                                       : static_cast<uint32_t>(idx);
    const auto v = arr[Elem0 + safe_idx * ElemStride];
    if constexpr (FieldLo == 0 && SubW == ElemW) return v;
    else return slice<ElemW, FieldLo + SubW - 1, FieldLo>(v);
  } else {
    uint32_t bit = BaseLo + static_cast<uint32_t>(idx) * Stride;
    return runtime_slice<ElemW, SubW>(arr[bit / ElemW], bit % ElemW);
  }
}

template <uint32_t ElemW, uint32_t BaseLo, uint32_t Stride, uint32_t SubW, uint32_t Count, bool ExactPow2 = false, size_t N>
NEO_GPU_HD NEO_GPU_INLINE constexpr void set_array_strided(
    std::array<storage_t<ElemW>, N>& arr, uint64_t idx, param_t<SubW> val) noexcept {
  if constexpr (!ExactPow2) {
    if (idx >= Count) return;
  }
  if constexpr (Stride % ElemW == 0) {
    constexpr uint32_t Elem0 = BaseLo / ElemW;
    constexpr uint32_t ElemStride = Stride / ElemW;
    constexpr uint32_t FieldLo = BaseLo % ElemW;
    auto& dst = arr[Elem0 + static_cast<uint32_t>(idx) * ElemStride];
    if constexpr (FieldLo == 0 && SubW == ElemW) dst = mask<ElemW>(static_cast<storage_t<ElemW>>(val));
    else set_slice_in_place<ElemW, FieldLo, SubW>(dst, val);
  } else {
    uint32_t bit = BaseLo + static_cast<uint32_t>(idx) * Stride;
    runtime_set_slice_in_place<ElemW, SubW>(arr[bit / ElemW], bit % ElemW, val);
  }
}

template <uint32_t ElemW, uint32_t BaseLo, uint32_t Stride, uint32_t SubW, uint32_t Count, bool GuaranteedOneHot, size_t N>
NEO_GPU_HD NEO_GPU_INLINE constexpr storage_t<SubW> select_onehot_array(
    const std::array<storage_t<ElemW>, N>& arr, uint64_t m) noexcept {
  if constexpr (GuaranteedOneHot) {
    if (m == 0) return storage_t<SubW>{};
    uint32_t idx = static_cast<uint32_t>(std::countr_zero(m));
    return select_array<ElemW, BaseLo, Stride, SubW, Count, true, false>(arr, idx);
  } else {
    if (__builtin_expect((m & (m - 1)) == 0, 1)) {
      if (m == 0) return storage_t<SubW>{};
      uint32_t idx = static_cast<uint32_t>(std::countr_zero(m));
      return select_array<ElemW, BaseLo, Stride, SubW, Count, true, false>(arr, idx);
    }
    storage_t<SubW> acc{};
    while (m) {
      uint32_t idx = static_cast<uint32_t>(std::countr_zero(m));
      m &= m - 1;
      acc = neo_sim::bit_or<SubW>(acc, select_array<ElemW, BaseLo, Stride, SubW, Count, true, false>(arr, idx));
    }
    return acc;
  }
}

template <uint32_t InW, uint32_t OutW, uint32_t BaseVal>
NEO_GPU_HD NEO_GPU_INLINE constexpr storage_t<OutW> priority_index(uint64_t x) noexcept {
  if (x == 0) return storage_t<OutW>{};
  return mask<OutW>(static_cast<storage_t<OutW>>(BaseVal + static_cast<uint32_t>(std::countr_zero(x))));
}

template <uint32_t InW, uint32_t OutW, uint32_t BaseVal>
NEO_GPU_HD NEO_GPU_INLINE constexpr storage_t<OutW> priority_option(uint64_t x) noexcept {
  if (x == 0) return storage_t<OutW>{};
  uint64_t idx = BaseVal + static_cast<uint32_t>(std::countr_zero(x));
  return mask<OutW>(static_cast<storage_t<OutW>>((idx << 1) | 1ULL));
}

template <uint32_t W>
NEO_GPU_HD NEO_GPU_INLINE constexpr storage_t<W> bitreverse(uint64_t x) noexcept {
  static_assert(W >= 1 && W <= 64);
  constexpr uint64_t m = (W == 64) ? ~uint64_t(0) : ((uint64_t(1) << W) - 1);
  x &= m;
#if defined(__clang__) && defined(__has_builtin)
#if __has_builtin(__builtin_bitreverse64)
  uint64_t r = __builtin_bitreverse64(x);
#else
  uint64_t r = x;
  r = ((r & 0x5555555555555555ULL) << 1) | ((r >> 1) & 0x5555555555555555ULL);
  r = ((r & 0x3333333333333333ULL) << 2) | ((r >> 2) & 0x3333333333333333ULL);
  r = ((r & 0x0F0F0F0F0F0F0F0FULL) << 4) | ((r >> 4) & 0x0F0F0F0F0F0F0F0FULL);
  r = ((r & 0x00FF00FF00FF00FFULL) << 8) | ((r >> 8) & 0x00FF00FF00FF00FFULL);
  r = ((r & 0x0000FFFF0000FFFFULL) << 16) | ((r >> 16) & 0x0000FFFF0000FFFFULL);
  r = (r << 32) | (r >> 32);
#endif
#else
  uint64_t r = x;
  r = ((r & 0x5555555555555555ULL) << 1) | ((r >> 1) & 0x5555555555555555ULL);
  r = ((r & 0x3333333333333333ULL) << 2) | ((r >> 2) & 0x3333333333333333ULL);
  r = ((r & 0x0F0F0F0F0F0F0F0FULL) << 4) | ((r >> 4) & 0x0F0F0F0F0F0F0F0FULL);
  r = ((r & 0x00FF00FF00FF00FFULL) << 8) | ((r >> 8) & 0x00FF00FF00FF00FFULL);
  r = ((r & 0x0000FFFF0000FFFFULL) << 16) | ((r >> 16) & 0x0000FFFF0000FFFFULL);
  r = (r << 32) | (r >> 32);
#endif
  return static_cast<storage_t<W>>(r >> (64U - W));
}

template <uint32_t W>
NEO_GPU_HD NEO_GPU_INLINE constexpr storage_t<W> highest_one(uint64_t x) noexcept {
  static_assert(W >= 1 && W <= 64);
  constexpr uint64_t m = (W == 64) ? ~uint64_t(0) : ((uint64_t(1) << W) - 1);
  x &= m;
  if (x == 0) return storage_t<W>{};
  return static_cast<storage_t<W>>(1ULL << (63U - static_cast<uint32_t>(std::countl_zero(x))));
}

NEO_GPU_HD NEO_GPU_INLINE constexpr uint32_t expand_byte_mask4(uint32_t m4) noexcept {
  uint32_t x = m4 & 0xFu;
  x = (x | (x << 14)) & 0x00030003u;
  x = (x | (x << 7)) & 0x01010101u;
  return x * 0xFFu;
}

NEO_GPU_HD NEO_GPU_INLINE constexpr uint64_t expand_byte_mask8(uint8_t m) noexcept {
  uint64_t x = static_cast<uint64_t>(m);
  x = (x | (x << 28)) & 0x0000000F0000000FULL;
  x = (x | (x << 14)) & 0x0003000300030003ULL;
  x = (x | (x << 7)) & 0x0101010101010101ULL;
  return x * 0xFFULL;
}

template <uint32_t W>
NEO_GPU_HD NEO_GPU_INLINE constexpr void write_masked_bytes(
    storage_t<W>& dst, param_t<W> data, uint64_t wm) noexcept {
  static_assert(W >= 8 && (W % 8) == 0 && W <= 512);
  if constexpr (W <= 64) {
    uint64_t bm = expand_byte_mask8(static_cast<uint8_t>(wm));
    if constexpr (W < 64) bm &= ((uint64_t(1) << W) - 1);
    dst = static_cast<storage_t<W>>((static_cast<uint64_t>(dst) & ~bm) |
                                    (static_cast<uint64_t>(data) & bm));
  } else if constexpr (W <= 128) {
    u128_t bm = static_cast<u128_t>(expand_byte_mask8(static_cast<uint8_t>(wm))) |
                (static_cast<u128_t>(expand_byte_mask8(static_cast<uint8_t>(wm >> 8))) << 64);
    if constexpr (W < 128) bm &= ((u128_t(1) << W) - 1);
    dst = (dst & ~bm) | (data & bm);
  } else if constexpr (LIMB_BITS == 32) {
    for (size_t wi = 0; wi < BitVec<W>::NW && (wi * 4U) < 64U; ++wi) {
      uint32_t bm4 = static_cast<uint32_t>((wm >> (wi * 4U)) & 0xFu);
      if (bm4 != 0u) {
        uint32_t bm = expand_byte_mask4(bm4);
        if (wi + 1 == BitVec<W>::NW) bm &= BitVec<W>::TOP_MASK;
        dst.w[wi] = (dst.w[wi] & ~bm) | (data.w[wi] & bm);
      }
    }
  } else {
    for (size_t wi = 0; wi < BitVec<W>::NW && (wi * 8U) < 64U; ++wi) {
      uint8_t bmask = static_cast<uint8_t>(wm >> (wi * 8U));
      if (bmask != 0) {
        uint64_t bm = expand_byte_mask8(bmask);
        if (wi + 1 == BitVec<W>::NW) bm &= BitVec<W>::TOP_MASK;
        dst.w[wi] = (dst.w[wi] & ~bm) | (data.w[wi] & bm);
      }
    }
  }
}

} // namespace neo_sim
#endif // NEO_SIM_RUNTIME_DEFINED
"#;

const GPU_WARPTILE_HELPERS: &str = r#"#ifndef NEO_SIM_WARPTILE_DEFINED
#define NEO_SIM_WARPTILE_DEFINED
namespace neo_sim {

template <typename T> struct is_std_array { static constexpr bool value = false; };
template <typename T, size_t N> struct is_std_array<std::array<T, N>> { static constexpr bool value = true; };
template <typename T> inline constexpr bool is_std_array_v = is_std_array<T>::value;

template <typename T, uint32_t WARP = NEO_GPU_WARP_SIZE>
struct WarpScalar {
  static constexpr size_t RAW_BYTES = sizeof(T) * WARP;
  static constexpr size_t ALIGN = (RAW_BYTES >= 128) ? 128 : ((RAW_BYTES >= 64) ? 64 : ((RAW_BYTES >= 32) ? 32 : RAW_BYTES));
  alignas(ALIGN) T v[WARP];
};

struct NoTail {};

template <uint32_t W>
using wide_tail_t = std::conditional_t<
    ((W % 32u) >= 1u && (W % 32u) <= 8u), uint8_t,
    std::conditional_t<((W % 32u) >= 9u && (W % 32u) <= 16u), uint16_t, NoTail>>;

enum class WarpArrMode : uint8_t {
  Scalar = 0,
  SubByte = 1,
  WideFlat = 2,
  WideTail = 3,
};

template <uint32_t ElemW, size_t N>
consteval WarpArrMode warp_arr_mode() noexcept {
  if constexpr (ElemW <= 4u && N >= 16u) {
    return WarpArrMode::SubByte;
  } else if constexpr ((ElemW > 64u && (ElemW % 32u) >= 1u && (ElemW % 32u) <= 16u) ||
                       (N >= 4u && ElemW >= 33u && ElemW <= 48u)) {
    return WarpArrMode::WideTail;
  } else if constexpr (ElemW <= 64u) {
    return WarpArrMode::Scalar;
  } else {
    return WarpArrMode::WideFlat;
  }
}

template <uint32_t W, uint32_t WARP, typename TailT = NoTail>
NEO_GPU_HD NEO_GPU_INLINE uint32_t load_wide_limb(
    const uint32_t (*w)[WARP], const TailT* tail, uint32_t lane, size_t i) noexcept {
  constexpr bool HAS_TAIL = !std::is_same_v<TailT, NoTail>;
  constexpr size_t N32 = (W + 31) / 32;
  constexpr size_t FULL32 = (HAS_TAIL && N32 > 0) ? (N32 - 1) : N32;
  if constexpr (HAS_TAIL) {
    if (i == FULL32) return static_cast<uint32_t>(tail[lane]);
    return (i < FULL32) ? w[i][lane] : 0u;
  } else {
    (void)tail;
    return (i < N32) ? w[i][lane] : 0u;
  }
}

template <uint32_t W, uint32_t WARP, typename TailT = NoTail>
NEO_GPU_HD NEO_GPU_INLINE void store_wide_limb(
    uint32_t (*w)[WARP], TailT* tail, uint32_t lane, size_t i, uint32_t v) noexcept {
  constexpr bool HAS_TAIL = !std::is_same_v<TailT, NoTail>;
  constexpr size_t N32 = (W + 31) / 32;
  constexpr size_t FULL32 = (HAS_TAIL && N32 > 0) ? (N32 - 1) : N32;
  if constexpr (HAS_TAIL) {
    if (i == FULL32) {
      tail[lane] = static_cast<TailT>(v);
      return;
    }
    if (i < FULL32) w[i][lane] = v;
  } else {
    (void)tail;
    if (i < N32) w[i][lane] = v;
  }
}

template <uint32_t W, uint32_t WARP, typename TailT = NoTail>
NEO_GPU_HD NEO_GPU_INLINE storage_t<W> load_wide_lane_tail(
    const uint32_t (*w)[WARP], const TailT* tail, uint32_t lane) noexcept {
  constexpr size_t N32 = (W + 31) / 32;
  if constexpr (W <= 64) {
    uint64_t lo = static_cast<uint64_t>(load_wide_limb<W, WARP, TailT>(w, tail, lane, 0));
    uint64_t hi = (N32 > 1) ? (static_cast<uint64_t>(load_wide_limb<W, WARP, TailT>(w, tail, lane, 1)) << 32) : 0ULL;
    return mask<W>(static_cast<storage_t<W>>(lo | hi));
  } else if constexpr (W <= 128) {
    uint64_t lo = static_cast<uint64_t>(load_wide_limb<W, WARP, TailT>(w, tail, lane, 0)) |
                  (N32 > 1 ? (static_cast<uint64_t>(load_wide_limb<W, WARP, TailT>(w, tail, lane, 1)) << 32) : 0ULL);
    uint64_t hi = (N32 > 2 ? static_cast<uint64_t>(load_wide_limb<W, WARP, TailT>(w, tail, lane, 2)) : 0ULL) |
                  (N32 > 3 ? (static_cast<uint64_t>(load_wide_limb<W, WARP, TailT>(w, tail, lane, 3)) << 32) : 0ULL);
    return mask<W>(make_u128(hi, lo));
  } else {
    BitVec<W> r{};
    if constexpr (LIMB_BITS == 32) {
      for (size_t i = 0; i < N32; ++i) r.w[i] = load_wide_limb<W, WARP, TailT>(w, tail, lane, i);
    } else {
      for (size_t i = 0; i < BitVec<W>::NW; ++i) {
        uint64_t lo = static_cast<uint64_t>(load_wide_limb<W, WARP, TailT>(w, tail, lane, 2 * i));
        uint64_t hi = (2 * i + 1 < N32) ? static_cast<uint64_t>(load_wide_limb<W, WARP, TailT>(w, tail, lane, 2 * i + 1)) : 0ULL;
        r.w[i] = lo | (hi << 32);
      }
    }
    return r;
  }
}

template <uint32_t W, uint32_t WARP, typename TailT = NoTail>
NEO_GPU_HD NEO_GPU_INLINE void store_wide_lane_tail(
    uint32_t (*w)[WARP], TailT* tail, uint32_t lane, const storage_t<W>& raw_val) noexcept {
  constexpr size_t N32 = (W + 31) / 32;
  const storage_t<W> val = mask<W>(raw_val);
  if constexpr (W <= 64) {
    uint64_t v64 = static_cast<uint64_t>(val);
    store_wide_limb<W, WARP, TailT>(w, tail, lane, 0, static_cast<uint32_t>(v64));
    if constexpr (N32 > 1) store_wide_limb<W, WARP, TailT>(w, tail, lane, 1, static_cast<uint32_t>(v64 >> 32));
  } else if constexpr (W <= 128) {
    uint64_t lo = static_cast<uint64_t>(val);
    uint64_t hi = static_cast<uint64_t>(val >> 64);
    store_wide_limb<W, WARP, TailT>(w, tail, lane, 0, static_cast<uint32_t>(lo));
    if constexpr (N32 > 1) store_wide_limb<W, WARP, TailT>(w, tail, lane, 1, static_cast<uint32_t>(lo >> 32));
    if constexpr (N32 > 2) store_wide_limb<W, WARP, TailT>(w, tail, lane, 2, static_cast<uint32_t>(hi));
    if constexpr (N32 > 3) store_wide_limb<W, WARP, TailT>(w, tail, lane, 3, static_cast<uint32_t>(hi >> 32));
  } else {
    if constexpr (LIMB_BITS == 32) {
      for (size_t i = 0; i < N32; ++i) store_wide_limb<W, WARP, TailT>(w, tail, lane, i, val.w[i]);
    } else {
      for (size_t i = 0; i < BitVec<W>::NW; ++i) {
        uint64_t v = val.w[i];
        store_wide_limb<W, WARP, TailT>(w, tail, lane, 2 * i, static_cast<uint32_t>(v));
        if (2 * i + 1 < N32) store_wide_limb<W, WARP, TailT>(w, tail, lane, 2 * i + 1, static_cast<uint32_t>(v >> 32));
      }
    }
  }
}

template <uint32_t W, uint32_t WARP>
NEO_GPU_HD NEO_GPU_INLINE storage_t<W> load_wide_lane(const uint32_t (*w)[WARP], uint32_t lane) noexcept {
  return load_wide_lane_tail<W, WARP, NoTail>(w, nullptr, lane);
}

template <uint32_t W, uint32_t WARP>
NEO_GPU_HD NEO_GPU_INLINE void store_wide_lane(uint32_t (*w)[WARP], uint32_t lane, const storage_t<W>& val) noexcept {
  store_wide_lane_tail<W, WARP, NoTail>(w, nullptr, lane, val);
}

template <uint32_t W, uint32_t WARP = NEO_GPU_WARP_SIZE, typename TailT = NoTail>
struct WarpWideSlot {
  using neo_warp_slot_tag = void;
  static constexpr bool HAS_TAIL = !std::is_same_v<TailT, NoTail>;
  static constexpr size_t N32 = (W + 31) / 32;
  static constexpr size_t FULL32 = (HAS_TAIL && N32 > 0) ? (N32 - 1) : N32;
  uint32_t (*w)[WARP];
  TailT* tail;
  uint32_t lane;
  NEO_GPU_HD NEO_GPU_INLINE explicit WarpWideSlot(uint32_t (*p)[WARP], uint32_t l) noexcept
      : w(p), tail(nullptr), lane(l) {}
  NEO_GPU_HD NEO_GPU_INLINE explicit WarpWideSlot(uint32_t (*p)[WARP], TailT* t, uint32_t l) noexcept
      : w(p), tail(t), lane(l) {}
  WarpWideSlot(const WarpWideSlot&) = default;
  NEO_GPU_HD NEO_GPU_INLINE uint32_t load_limb(size_t i) const noexcept {
    return load_wide_limb<W, WARP, TailT>(w, tail, lane, i);
  }
  NEO_GPU_HD NEO_GPU_INLINE void store_limb(size_t i, uint32_t v) noexcept {
    store_wide_limb<W, WARP, TailT>(w, tail, lane, i, v);
  }
  NEO_GPU_HD NEO_GPU_INLINE storage_t<W> read() const noexcept {
    return load_wide_lane_tail<W, WARP, TailT>(w, tail, lane);
  }
  NEO_GPU_HD NEO_GPU_INLINE void write(const storage_t<W>& v) noexcept {
    store_wide_lane_tail<W, WARP, TailT>(w, tail, lane, v);
  }
  NEO_GPU_HD NEO_GPU_INLINE operator storage_t<W>() const noexcept { return read(); }
  NEO_GPU_HD NEO_GPU_INLINE WarpWideSlot& operator=(const storage_t<W>& v) noexcept {
    write(v);
    return *this;
  }
  NEO_GPU_HD NEO_GPU_INLINE WarpWideSlot& operator=(const WarpWideSlot& o) noexcept {
    write(o.read());
    return *this;
  }
  template <typename OtherTail>
  NEO_GPU_HD NEO_GPU_INLINE WarpWideSlot& operator=(const WarpWideSlot<W, WARP, OtherTail>& o) noexcept {
    write(o.read());
    return *this;
  }
  NEO_GPU_HD NEO_GPU_INLINE bool nonzero() const noexcept {
    if constexpr (W <= 128) return read() != 0;
    else {
      uint32_t acc = 0;
      for (size_t i = 0; i < N32; ++i) acc |= load_limb(i);
      return acc != 0;
    }
  }
  NEO_GPU_HD NEO_GPU_INLINE friend bool operator==(const WarpWideSlot& a, const WarpWideSlot& b) noexcept { return a.read() == b.read(); }
  NEO_GPU_HD NEO_GPU_INLINE friend bool operator!=(const WarpWideSlot& a, const WarpWideSlot& b) noexcept { return a.read() != b.read(); }
  NEO_GPU_HD NEO_GPU_INLINE friend bool operator<(const WarpWideSlot& a, const WarpWideSlot& b) noexcept { return a.read() < b.read(); }
  NEO_GPU_HD NEO_GPU_INLINE friend bool operator<=(const WarpWideSlot& a, const WarpWideSlot& b) noexcept { return a.read() <= b.read(); }
  NEO_GPU_HD NEO_GPU_INLINE friend bool operator>(const WarpWideSlot& a, const WarpWideSlot& b) noexcept { return a.read() > b.read(); }
  NEO_GPU_HD NEO_GPU_INLINE friend bool operator>=(const WarpWideSlot& a, const WarpWideSlot& b) noexcept { return a.read() >= b.read(); }
  NEO_GPU_HD NEO_GPU_INLINE friend bool operator==(const WarpWideSlot& a, const storage_t<W>& b) noexcept { return a.read() == b; }
  NEO_GPU_HD NEO_GPU_INLINE friend bool operator==(const storage_t<W>& a, const WarpWideSlot& b) noexcept { return a == b.read(); }
  NEO_GPU_HD NEO_GPU_INLINE friend bool operator!=(const WarpWideSlot& a, const storage_t<W>& b) noexcept { return a.read() != b; }
  NEO_GPU_HD NEO_GPU_INLINE friend bool operator!=(const storage_t<W>& a, const WarpWideSlot& b) noexcept { return a != b.read(); }
  NEO_GPU_HD NEO_GPU_INLINE friend bool operator<(const WarpWideSlot& a, const storage_t<W>& b) noexcept { return a.read() < b; }
  NEO_GPU_HD NEO_GPU_INLINE friend bool operator<(const storage_t<W>& a, const WarpWideSlot& b) noexcept { return a < b.read(); }
  NEO_GPU_HD NEO_GPU_INLINE friend bool operator<=(const WarpWideSlot& a, const storage_t<W>& b) noexcept { return a.read() <= b; }
  NEO_GPU_HD NEO_GPU_INLINE friend bool operator<=(const storage_t<W>& a, const WarpWideSlot& b) noexcept { return a <= b.read(); }
  NEO_GPU_HD NEO_GPU_INLINE friend bool operator>(const WarpWideSlot& a, const storage_t<W>& b) noexcept { return a.read() > b; }
  NEO_GPU_HD NEO_GPU_INLINE friend bool operator>(const storage_t<W>& a, const WarpWideSlot& b) noexcept { return a > b.read(); }
  NEO_GPU_HD NEO_GPU_INLINE friend bool operator>=(const WarpWideSlot& a, const storage_t<W>& b) noexcept { return a.read() >= b; }
  NEO_GPU_HD NEO_GPU_INLINE friend bool operator>=(const storage_t<W>& a, const WarpWideSlot& b) noexcept { return a >= b.read(); }
};

template <uint32_t W, uint32_t WARP, typename TA, typename TB>
requires (!std::is_same_v<TA, TB>)
NEO_GPU_HD NEO_GPU_INLINE bool operator==(const WarpWideSlot<W, WARP, TA>& a, const WarpWideSlot<W, WARP, TB>& b) noexcept { return a.read() == b.read(); }
template <uint32_t W, uint32_t WARP, typename TA, typename TB>
requires (!std::is_same_v<TA, TB>)
NEO_GPU_HD NEO_GPU_INLINE bool operator!=(const WarpWideSlot<W, WARP, TA>& a, const WarpWideSlot<W, WARP, TB>& b) noexcept { return a.read() != b.read(); }
template <uint32_t W, uint32_t WARP, typename TA, typename TB>
requires (!std::is_same_v<TA, TB>)
NEO_GPU_HD NEO_GPU_INLINE bool operator<(const WarpWideSlot<W, WARP, TA>& a, const WarpWideSlot<W, WARP, TB>& b) noexcept { return a.read() < b.read(); }
template <uint32_t W, uint32_t WARP, typename TA, typename TB>
requires (!std::is_same_v<TA, TB>)
NEO_GPU_HD NEO_GPU_INLINE bool operator<=(const WarpWideSlot<W, WARP, TA>& a, const WarpWideSlot<W, WARP, TB>& b) noexcept { return a.read() <= b.read(); }
template <uint32_t W, uint32_t WARP, typename TA, typename TB>
requires (!std::is_same_v<TA, TB>)
NEO_GPU_HD NEO_GPU_INLINE bool operator>(const WarpWideSlot<W, WARP, TA>& a, const WarpWideSlot<W, WARP, TB>& b) noexcept { return a.read() > b.read(); }
template <uint32_t W, uint32_t WARP, typename TA, typename TB>
requires (!std::is_same_v<TA, TB>)
NEO_GPU_HD NEO_GPU_INLINE bool operator>=(const WarpWideSlot<W, WARP, TA>& a, const WarpWideSlot<W, WARP, TB>& b) noexcept { return a.read() >= b.read(); }

template <uint32_t W, uint32_t WARP = NEO_GPU_WARP_SIZE>
struct WarpWide {
  static constexpr size_t N32 = (W + 31) / 32;
  alignas(WarpScalar<uint32_t, WARP>::ALIGN) uint32_t w[N32][WARP];
  NEO_GPU_HD NEO_GPU_INLINE WarpWideSlot<W, WARP, NoTail> at(uint32_t lane) noexcept { return WarpWideSlot<W, WARP, NoTail>(w, lane); }
  NEO_GPU_HD NEO_GPU_INLINE storage_t<W> at(uint32_t lane) const noexcept { return load_wide_lane<W, WARP>(w, lane); }
  NEO_GPU_HD NEO_GPU_INLINE void zero_lane(uint32_t lane) noexcept {
#if defined(__clang__)
    if constexpr (N32 > 4) {
#pragma clang loop unroll(disable)
      for (size_t i = 0; i < N32; ++i) w[i][lane] = 0u;
    } else {
      for (size_t i = 0; i < N32; ++i) w[i][lane] = 0u;
    }
#else
    for (size_t i = 0; i < N32; ++i) w[i][lane] = 0u;
#endif
  }
};

template <uint32_t ElemW, uint32_t WARP = NEO_GPU_WARP_SIZE>
struct WarpSubByteSlot {
  using neo_warp_slot_tag = void;
  static constexpr uint32_t PER_BYTE = (ElemW == 1u) ? 8u : ((ElemW == 2u) ? 4u : 2u);
  static constexpr uint32_t SLOT_BITS = 8u / PER_BYTE;
  static constexpr uint8_t VAL_MASK = static_cast<uint8_t>((1u << ElemW) - 1u);
  uint8_t* ptr;
  uint32_t bit;
  NEO_GPU_HD NEO_GPU_INLINE uint8_t read() const noexcept {
    return static_cast<uint8_t>(((*ptr) >> bit) & VAL_MASK);
  }
  NEO_GPU_HD NEO_GPU_INLINE operator uint8_t() const noexcept { return read(); }
  NEO_GPU_HD NEO_GPU_INLINE WarpSubByteSlot& operator=(uint8_t v) noexcept {
    uint8_t clear_m = static_cast<uint8_t>(~(uint32_t(VAL_MASK) << bit));
    uint8_t ins = static_cast<uint8_t>((v & VAL_MASK) << bit);
    *ptr = static_cast<uint8_t>((*ptr & clear_m) | ins);
    return *this;
  }
  NEO_GPU_HD NEO_GPU_INLINE WarpSubByteSlot& operator=(const WarpSubByteSlot& o) noexcept {
    return (*this = o.read());
  }
};

template <uint32_t ElemW, size_t N, uint32_t WARP = NEO_GPU_WARP_SIZE, WarpArrMode Mode = warp_arr_mode<ElemW, N>()>
struct WarpArr;

template <uint32_t ElemW, size_t N, uint32_t WARP>
struct WarpArrViewScalar {
  using T = storage_t<ElemW>;
  T (*data)[WARP];
  uint32_t lane;
  NEO_GPU_HD NEO_GPU_INLINE T& operator[](size_t i) noexcept { return data[i][lane]; }
  NEO_GPU_HD NEO_GPU_INLINE const T& operator[](size_t i) const noexcept { return data[i][lane]; }
  NEO_GPU_HD NEO_GPU_INLINE void fill(T v) noexcept { for (size_t i = 0; i < N; ++i) data[i][lane] = v; }
  NEO_GPU_HD NEO_GPU_INLINE operator std::array<T, N>() const noexcept {
    std::array<T, N> r{};
    for (size_t i = 0; i < N; ++i) r[i] = data[i][lane];
    return r;
  }
  NEO_GPU_HD NEO_GPU_INLINE WarpArrViewScalar& operator=(const std::array<T, N>& a) noexcept {
    for (size_t i = 0; i < N; ++i) data[i][lane] = a[i];
    return *this;
  }
};

template <uint32_t ElemW, size_t N, uint32_t WARP>
struct WarpArr<ElemW, N, WARP, WarpArrMode::Scalar> {
  using T = storage_t<ElemW>;
  alignas(WarpScalar<T, WARP>::ALIGN) T data[N][WARP];
  NEO_GPU_HD NEO_GPU_INLINE T& slot_at(size_t i, uint32_t lane) noexcept { return data[i][lane]; }
  NEO_GPU_HD NEO_GPU_INLINE WarpArrViewScalar<ElemW, N, WARP> view(uint32_t lane) noexcept { return {data, lane}; }
  NEO_GPU_HD NEO_GPU_INLINE WarpArrViewScalar<ElemW, N, WARP> view(uint32_t lane) const noexcept {
    return {const_cast<T(*)[WARP]>(data), lane};
  }
  NEO_GPU_HD NEO_GPU_INLINE T at_val(size_t i, uint32_t lane) const noexcept { return data[i][lane]; }
  NEO_GPU_HD NEO_GPU_INLINE void set_val(size_t i, uint32_t lane, T v) noexcept { data[i][lane] = v; }
  NEO_GPU_HD NEO_GPU_INLINE void fill_lane(uint32_t lane, T v) noexcept {
#if defined(__clang__)
    if constexpr (N > 4) {
#pragma clang loop unroll(disable)
      for (size_t i = 0; i < N; ++i) data[i][lane] = v;
    } else {
      for (size_t i = 0; i < N; ++i) data[i][lane] = v;
    }
#else
    for (size_t i = 0; i < N; ++i) data[i][lane] = v;
#endif
  }
};

template <uint32_t ElemW, size_t N, uint32_t WARP>
struct WarpArrViewSubByte {
  using T = uint8_t;
  static constexpr uint32_t PER_BYTE = WarpSubByteSlot<ElemW, WARP>::PER_BYTE;
  static constexpr uint32_t SLOT_BITS = WarpSubByteSlot<ElemW, WARP>::SLOT_BITS;
  static constexpr uint32_t GROUP_SHIFT = (PER_BYTE == 8u) ? 3u : ((PER_BYTE == 4u) ? 2u : 1u);
  static constexpr size_t GROUP_MASK = PER_BYTE - 1u;
  static constexpr size_t GROUPS = (N + PER_BYTE - 1u) / PER_BYTE;
  static constexpr uint8_t VAL_MASK = WarpSubByteSlot<ElemW, WARP>::VAL_MASK;
  uint8_t (*data)[WARP];
  uint32_t lane;
  NEO_GPU_HD NEO_GPU_INLINE WarpSubByteSlot<ElemW, WARP> operator[](size_t i) noexcept {
    return WarpSubByteSlot<ElemW, WARP>{&data[i >> GROUP_SHIFT][lane], static_cast<uint32_t>(i & GROUP_MASK) * SLOT_BITS};
  }
  NEO_GPU_HD NEO_GPU_INLINE uint8_t operator[](size_t i) const noexcept {
    return static_cast<uint8_t>((data[i >> GROUP_SHIFT][lane] >> (static_cast<uint32_t>(i & GROUP_MASK) * SLOT_BITS)) & VAL_MASK);
  }
  NEO_GPU_HD NEO_GPU_INLINE void fill(uint8_t v) noexcept {
    uint8_t p = static_cast<uint8_t>(v & VAL_MASK);
    if constexpr (PER_BYTE == 8u) p = p ? 0xFFu : 0x00u;
    else if constexpr (PER_BYTE == 4u) p = static_cast<uint8_t>(p * 0x55u);
    else p = static_cast<uint8_t>(p | (p << 4));
    for (size_t g = 0; g < GROUPS; ++g) data[g][lane] = p;
  }
  NEO_GPU_HD NEO_GPU_INLINE operator std::array<uint8_t, N>() const noexcept {
    std::array<uint8_t, N> r{};
    for (size_t g = 0; g < GROUPS; ++g) {
      uint8_t b = data[g][lane];
      size_t base = g * PER_BYTE;
      for (size_t k = 0; k < PER_BYTE && base + k < N; ++k) {
        r[base + k] = static_cast<uint8_t>((b >> (static_cast<uint32_t>(k) * SLOT_BITS)) & VAL_MASK);
      }
    }
    return r;
  }
  NEO_GPU_HD NEO_GPU_INLINE WarpArrViewSubByte& operator=(const std::array<uint8_t, N>& a) noexcept {
    for (size_t g = 0; g < GROUPS; ++g) {
      uint8_t b = 0u;
      size_t base = g * PER_BYTE;
      for (size_t k = 0; k < PER_BYTE && base + k < N; ++k) {
        b |= static_cast<uint8_t>((a[base + k] & VAL_MASK) << (static_cast<uint32_t>(k) * SLOT_BITS));
      }
      data[g][lane] = b;
    }
    return *this;
  }
};

template <uint32_t ElemW, size_t N, uint32_t WARP>
struct WarpArr<ElemW, N, WARP, WarpArrMode::SubByte> {
  using T = uint8_t;
  static constexpr uint32_t PER_BYTE = WarpSubByteSlot<ElemW, WARP>::PER_BYTE;
  static constexpr uint32_t SLOT_BITS = WarpSubByteSlot<ElemW, WARP>::SLOT_BITS;
  static constexpr uint32_t GROUP_SHIFT = WarpArrViewSubByte<ElemW, N, WARP>::GROUP_SHIFT;
  static constexpr size_t GROUP_MASK = WarpArrViewSubByte<ElemW, N, WARP>::GROUP_MASK;
  static constexpr size_t GROUPS = WarpArrViewSubByte<ElemW, N, WARP>::GROUPS;
  static constexpr uint8_t VAL_MASK = WarpSubByteSlot<ElemW, WARP>::VAL_MASK;
  alignas(WarpScalar<uint8_t, WARP>::ALIGN) uint8_t data[GROUPS][WARP];
  NEO_GPU_HD NEO_GPU_INLINE WarpSubByteSlot<ElemW, WARP> slot_at(size_t i, uint32_t lane) noexcept {
    return WarpSubByteSlot<ElemW, WARP>{&data[i >> GROUP_SHIFT][lane], static_cast<uint32_t>(i & GROUP_MASK) * SLOT_BITS};
  }
  NEO_GPU_HD NEO_GPU_INLINE WarpArrViewSubByte<ElemW, N, WARP> view(uint32_t lane) noexcept { return {data, lane}; }
  NEO_GPU_HD NEO_GPU_INLINE WarpArrViewSubByte<ElemW, N, WARP> view(uint32_t lane) const noexcept {
    return {const_cast<uint8_t(*)[WARP]>(data), lane};
  }
  NEO_GPU_HD NEO_GPU_INLINE uint8_t at_val(size_t i, uint32_t lane) const noexcept {
    return static_cast<uint8_t>((data[i >> GROUP_SHIFT][lane] >> (static_cast<uint32_t>(i & GROUP_MASK) * SLOT_BITS)) & VAL_MASK);
  }
  NEO_GPU_HD NEO_GPU_INLINE void set_val(size_t i, uint32_t lane, uint8_t v) noexcept {
    slot_at(i, lane) = v;
  }
  NEO_GPU_HD NEO_GPU_INLINE void fill_lane(uint32_t lane, uint8_t v) noexcept {
    uint8_t p = static_cast<uint8_t>(v & VAL_MASK);
    if constexpr (PER_BYTE == 8u) p = p ? 0xFFu : 0x00u;
    else if constexpr (PER_BYTE == 4u) p = static_cast<uint8_t>(p * 0x55u);
    else p = static_cast<uint8_t>(p | (p << 4));
#if defined(__clang__)
    if constexpr (GROUPS > 4) {
#pragma clang loop unroll(disable)
      for (size_t g = 0; g < GROUPS; ++g) data[g][lane] = p;
    } else {
      for (size_t g = 0; g < GROUPS; ++g) data[g][lane] = p;
    }
#else
    for (size_t g = 0; g < GROUPS; ++g) data[g][lane] = p;
#endif
  }
};

template <uint32_t ElemW, size_t N, uint32_t WARP, typename TailT = NoTail>
struct WarpArrViewWide {
  using T = storage_t<ElemW>;
  static constexpr bool HAS_TAIL = !std::is_same_v<TailT, NoTail>;
  static constexpr size_t N32 = (ElemW + 31) / 32;
  static constexpr size_t FULL32 = (HAS_TAIL && N32 > 0) ? (N32 - 1) : N32;
  uint32_t (*data)[FULL32][WARP];
  TailT (*tail)[WARP];
  uint32_t lane;
  NEO_GPU_HD NEO_GPU_INLINE WarpWideSlot<ElemW, WARP, TailT> operator[](size_t i) noexcept {
    if constexpr (HAS_TAIL) return WarpWideSlot<ElemW, WARP, TailT>(data[i], tail[i], lane);
    else return WarpWideSlot<ElemW, WARP, NoTail>(data[i], lane);
  }
  NEO_GPU_HD NEO_GPU_INLINE T operator[](size_t i) const noexcept {
    const TailT* tp = HAS_TAIL ? tail[i] : nullptr;
    return load_wide_lane_tail<ElemW, WARP, TailT>(data[i], tp, lane);
  }
  NEO_GPU_HD NEO_GPU_INLINE void fill(const T& v) noexcept {
    for (size_t i = 0; i < N; ++i) {
      TailT* tp = HAS_TAIL ? tail[i] : nullptr;
      store_wide_lane_tail<ElemW, WARP, TailT>(data[i], tp, lane, v);
    }
  }
  NEO_GPU_HD NEO_GPU_INLINE operator std::array<T, N>() const noexcept {
    std::array<T, N> r{};
    for (size_t i = 0; i < N; ++i) {
      const TailT* tp = HAS_TAIL ? tail[i] : nullptr;
      r[i] = load_wide_lane_tail<ElemW, WARP, TailT>(data[i], tp, lane);
    }
    return r;
  }
  NEO_GPU_HD NEO_GPU_INLINE WarpArrViewWide& operator=(const std::array<T, N>& a) noexcept {
    for (size_t i = 0; i < N; ++i) {
      TailT* tp = HAS_TAIL ? tail[i] : nullptr;
      store_wide_lane_tail<ElemW, WARP, TailT>(data[i], tp, lane, a[i]);
    }
    return *this;
  }
};

template <uint32_t ElemW, size_t N, uint32_t WARP>
struct WarpArr<ElemW, N, WARP, WarpArrMode::WideFlat> {
  using T = storage_t<ElemW>;
  static constexpr size_t N32 = (ElemW + 31) / 32;
  alignas(WarpScalar<uint32_t, WARP>::ALIGN) uint32_t data[N][N32][WARP];
  NEO_GPU_HD NEO_GPU_INLINE WarpWideSlot<ElemW, WARP, NoTail> slot_at(size_t i, uint32_t lane) noexcept {
    return WarpWideSlot<ElemW, WARP, NoTail>(data[i], lane);
  }
  NEO_GPU_HD NEO_GPU_INLINE WarpArrViewWide<ElemW, N, WARP, NoTail> view(uint32_t lane) noexcept {
    return {data, nullptr, lane};
  }
  NEO_GPU_HD NEO_GPU_INLINE WarpArrViewWide<ElemW, N, WARP, NoTail> view(uint32_t lane) const noexcept {
    return {const_cast<uint32_t(*)[N32][WARP]>(data), nullptr, lane};
  }
  NEO_GPU_HD NEO_GPU_INLINE T at_val(size_t i, uint32_t lane) const noexcept {
    return load_wide_lane_tail<ElemW, WARP, NoTail>(data[i], nullptr, lane);
  }
  NEO_GPU_HD NEO_GPU_INLINE void set_val(size_t i, uint32_t lane, const T& v) noexcept {
    store_wide_lane_tail<ElemW, WARP, NoTail>(data[i], nullptr, lane, v);
  }
  NEO_GPU_HD NEO_GPU_INLINE void fill_lane(uint32_t lane, const T& v) noexcept {
#if defined(__clang__)
    if constexpr (N > 4) {
#pragma clang loop unroll(disable)
      for (size_t i = 0; i < N; ++i) store_wide_lane_tail<ElemW, WARP, NoTail>(data[i], nullptr, lane, v);
    } else {
      for (size_t i = 0; i < N; ++i) store_wide_lane_tail<ElemW, WARP, NoTail>(data[i], nullptr, lane, v);
    }
#else
    for (size_t i = 0; i < N; ++i) store_wide_lane_tail<ElemW, WARP, NoTail>(data[i], nullptr, lane, v);
#endif
  }
};

template <uint32_t ElemW, size_t N, uint32_t WARP>
struct WarpArr<ElemW, N, WARP, WarpArrMode::WideTail> {
  using T = storage_t<ElemW>;
  using TailT = wide_tail_t<ElemW>;
  static constexpr size_t FULL32 = ElemW / 32u;
  alignas(WarpScalar<uint32_t, WARP>::ALIGN) uint32_t data[N][FULL32][WARP];
  alignas(WarpScalar<TailT, WARP>::ALIGN) TailT tail[N][WARP];
  NEO_GPU_HD NEO_GPU_INLINE WarpWideSlot<ElemW, WARP, TailT> slot_at(size_t i, uint32_t lane) noexcept {
    return WarpWideSlot<ElemW, WARP, TailT>(data[i], tail[i], lane);
  }
  NEO_GPU_HD NEO_GPU_INLINE WarpArrViewWide<ElemW, N, WARP, TailT> view(uint32_t lane) noexcept {
    return {data, tail, lane};
  }
  NEO_GPU_HD NEO_GPU_INLINE WarpArrViewWide<ElemW, N, WARP, TailT> view(uint32_t lane) const noexcept {
    return {const_cast<uint32_t(*)[FULL32][WARP]>(data), const_cast<TailT(*)[WARP]>(tail), lane};
  }
  NEO_GPU_HD NEO_GPU_INLINE T at_val(size_t i, uint32_t lane) const noexcept {
    return load_wide_lane_tail<ElemW, WARP, TailT>(data[i], tail[i], lane);
  }
  NEO_GPU_HD NEO_GPU_INLINE void set_val(size_t i, uint32_t lane, const T& v) noexcept {
    store_wide_lane_tail<ElemW, WARP, TailT>(data[i], tail[i], lane, v);
  }
  NEO_GPU_HD NEO_GPU_INLINE void fill_lane(uint32_t lane, const T& v) noexcept {
#if defined(__clang__)
    if constexpr (N > 4) {
#pragma clang loop unroll(disable)
      for (size_t i = 0; i < N; ++i) store_wide_lane_tail<ElemW, WARP, TailT>(data[i], tail[i], lane, v);
    } else {
      for (size_t i = 0; i < N; ++i) store_wide_lane_tail<ElemW, WARP, TailT>(data[i], tail[i], lane, v);
    }
#else
    for (size_t i = 0; i < N; ++i) store_wide_lane_tail<ElemW, WARP, TailT>(data[i], tail[i], lane, v);
#endif
  }
};

template <uint32_t W, size_t DEPTH, size_t READS, bool SYNC, uint32_t WARP = NEO_GPU_WARP_SIZE, bool HasQ = (SYNC && READS > 0)>
struct WarpMem;

template <uint32_t W, size_t DEPTH, size_t READS, bool SYNC, uint32_t WARP>
struct WarpMem<W, DEPTH, READS, SYNC, WARP, true> {
  WarpArr<W, DEPTH, WARP> words;
  WarpArr<W, READS, WARP> q;

  NEO_GPU_HD NEO_GPU_INLINE decltype(auto) words_at(size_t idx, uint32_t lane) noexcept {
    return words.slot_at(idx, lane);
  }
  NEO_GPU_HD NEO_GPU_INLINE storage_t<W> words_read(size_t idx, uint32_t lane) const noexcept {
    return words.at_val(idx, lane);
  }
  NEO_GPU_HD NEO_GPU_INLINE decltype(auto) q_at(size_t port, uint32_t lane) noexcept {
    return q.slot_at(port, lane);
  }
  NEO_GPU_HD NEO_GPU_INLINE storage_t<W> q_read(size_t port, uint32_t lane) const noexcept {
    return q.at_val(port, lane);
  }
};

template <uint32_t W, size_t DEPTH, size_t READS, bool SYNC, uint32_t WARP>
struct WarpMem<W, DEPTH, READS, SYNC, WARP, false> {
  WarpArr<W, DEPTH, WARP> words;

  NEO_GPU_HD NEO_GPU_INLINE decltype(auto) words_at(size_t idx, uint32_t lane) noexcept {
    return words.slot_at(idx, lane);
  }
  NEO_GPU_HD NEO_GPU_INLINE storage_t<W> words_read(size_t idx, uint32_t lane) const noexcept {
    return words.at_val(idx, lane);
  }
};

template <uint32_t SrcW, uint32_t WARP, typename TailT>
NEO_GPU_HD NEO_GPU_INLINE uint32_t read_warp_u32_bits_at(
    const WarpWideSlot<SrcW, WARP, TailT>& a, uint32_t lo) noexcept {
  constexpr size_t N32 = (SrcW + 31) / 32;
  uint32_t ws = lo >> 5;
  uint32_t bs = lo & 31u;
  uint32_t v = (ws < N32) ? (a.load_limb(ws) >> bs) : 0u;
  if (bs != 0u && ws + 1u < N32) v |= a.load_limb(ws + 1u) << (32u - bs);
  return v;
}

template <uint32_t SrcW, uint32_t WARP, typename TailT>
NEO_GPU_HD NEO_GPU_INLINE uint64_t read_warp_u64_bits_at(
    const WarpWideSlot<SrcW, WARP, TailT>& a, uint32_t lo) noexcept {
  constexpr size_t N32 = (SrcW + 31) / 32;
  uint32_t ws = lo >> 5;
  uint32_t bs = lo & 31u;
  uint64_t v = (ws < N32) ? (static_cast<uint64_t>(a.load_limb(ws)) >> bs) : 0ULL;
  if (ws + 1u < N32) v |= static_cast<uint64_t>(a.load_limb(ws + 1u)) << (32u - bs);
  if (bs != 0u && ws + 2u < N32) v |= static_cast<uint64_t>(a.load_limb(ws + 2u)) << (64u - bs);
  return v;
}

template <uint32_t DstW, uint32_t WARP, typename TailT>
NEO_GPU_HD NEO_GPU_INLINE void set_warp_u32_bits_at(
    WarpWideSlot<DstW, WARP, TailT>& dst, uint32_t bit, uint32_t v, uint32_t width) noexcept {
  constexpr size_t N32 = (DstW + 31) / 32;
  uint32_t wi = bit >> 5;
  uint32_t bo = bit & 31u;
  uint32_t m = (width == 32u) ? ~uint32_t(0) : ((uint32_t(1) << width) - 1u);
  v &= m;
  if (bo == 0u) {
    if (width == 32u) {
      if (wi < N32) dst.store_limb(wi, v);
    } else if (wi < N32) {
      dst.store_limb(wi, (dst.load_limb(wi) & ~m) | v);
    }
  } else if (bo + width <= 32u) {
    if (wi < N32) {
      dst.store_limb(wi, (dst.load_limb(wi) & ~(m << bo)) | (v << bo));
    }
  } else {
    uint32_t m0 = ~uint32_t(0) << bo;
    uint32_t rem = bo + width - 32u;
    uint32_t hi_mask = (rem == 32u) ? ~uint32_t(0) : ((uint32_t(1) << rem) - 1u);
    if (wi < N32) dst.store_limb(wi, (dst.load_limb(wi) & ~m0) | (v << bo));
    if (wi + 1u < N32) dst.store_limb(wi + 1u, (dst.load_limb(wi + 1u) & ~hi_mask) | (v >> (32u - bo)));
  }
}

template <uint32_t SrcW, uint32_t Hi, uint32_t Lo, uint32_t WARP, typename TailT>
NEO_GPU_HD NEO_GPU_INLINE storage_t<Hi - Lo + 1> slice(WarpWideSlot<SrcW, WARP, TailT> a) noexcept {
  constexpr uint32_t OutW = Hi - Lo + 1;
  constexpr size_t N32 = (SrcW + 31) / 32;
  if constexpr (OutW <= 32) {
    constexpr size_t ws = Lo / 32;
    constexpr uint32_t bs = Lo % 32;
    uint32_t w0 = (ws < N32) ? (a.load_limb(ws) >> bs) : 0u;
    if constexpr (bs + OutW > 32 && ws + 1 < N32) {
      w0 |= a.load_limb(ws + 1) << (32 - bs);
    }
    return mask<OutW>(static_cast<storage_t<OutW>>(w0));
  } else if constexpr (OutW <= 64) {
    return mask<OutW>(static_cast<storage_t<OutW>>(read_warp_u64_bits_at<SrcW, WARP, TailT>(a, Lo)));
  } else if constexpr (OutW <= 128) {
    uint64_t w0 = read_warp_u64_bits_at<SrcW, WARP, TailT>(a, Lo);
    uint64_t w1 = read_warp_u64_bits_at<SrcW, WARP, TailT>(a, Lo + 64u);
    return mask<OutW>(make_u128(w1, w0));
  } else {
    BitVec<OutW> r{};
    if constexpr (LIMB_BITS == 32) {
      for (size_t i = 0; i < BitVec<OutW>::NW; ++i) {
        r.w[i] = read_warp_u32_bits_at<SrcW, WARP, TailT>(a, Lo + static_cast<uint32_t>(i * 32u));
      }
    } else {
      for (size_t i = 0; i < BitVec<OutW>::NW; ++i) {
        r.w[i] = read_warp_u64_bits_at<SrcW, WARP, TailT>(a, Lo + static_cast<uint32_t>(i * 64u));
      }
    }
    r.mask_top();
    return r;
  }
}

template <uint32_t SrcW, uint32_t OutW, uint32_t WARP, typename TailT>
NEO_GPU_HD NEO_GPU_INLINE storage_t<OutW> runtime_slice(WarpWideSlot<SrcW, WARP, TailT> a, uint32_t lo) noexcept {
  if constexpr (OutW <= 32) {
    return mask<OutW>(static_cast<storage_t<OutW>>(read_warp_u32_bits_at<SrcW, WARP, TailT>(a, lo)));
  } else if constexpr (OutW <= 64) {
    return mask<OutW>(static_cast<storage_t<OutW>>(read_warp_u64_bits_at<SrcW, WARP, TailT>(a, lo)));
  } else if constexpr (OutW <= 128) {
    uint64_t w0 = read_warp_u64_bits_at<SrcW, WARP, TailT>(a, lo);
    uint64_t w1 = read_warp_u64_bits_at<SrcW, WARP, TailT>(a, lo + 64u);
    return mask<OutW>(make_u128(w1, w0));
  } else {
    BitVec<OutW> r{};
    if constexpr (LIMB_BITS == 32) {
      for (size_t i = 0; i < BitVec<OutW>::NW; ++i) {
        r.w[i] = read_warp_u32_bits_at<SrcW, WARP, TailT>(a, lo + static_cast<uint32_t>(i * 32u));
      }
    } else {
      for (size_t i = 0; i < BitVec<OutW>::NW; ++i) {
        r.w[i] = read_warp_u64_bits_at<SrcW, WARP, TailT>(a, lo + static_cast<uint32_t>(i * 64u));
      }
    }
    r.mask_top();
    return r;
  }
}

template <uint32_t W, uint32_t BaseLo, uint32_t Stride, uint32_t ElemW, uint32_t N, bool DefaultZero, bool ExactPow2 = false, uint32_t WARP = NEO_GPU_WARP_SIZE, typename TailT = NoTail>
NEO_GPU_HD NEO_GPU_INLINE storage_t<ElemW> select_strided(WarpWideSlot<W, WARP, TailT> base, uint64_t idx) noexcept {
  if constexpr (!ExactPow2) {
    if (idx >= N) {
      if constexpr (DefaultZero) return storage_t<ElemW>{};
      else idx = N - 1;
    }
  }
  if constexpr (ElemW == 32 && Stride == 32 && (BaseLo % 32 == 0)) {
    uint32_t slot = (BaseLo / 32) + static_cast<uint32_t>(idx);
    return base.load_limb(slot);
  } else if constexpr (ElemW == 64 && Stride == 64 && (BaseLo % 64 == 0)) {
    uint32_t slot0 = (BaseLo / 32) + static_cast<uint32_t>(idx) * 2u;
    uint64_t lo = static_cast<uint64_t>(base.load_limb(slot0));
    uint64_t hi = static_cast<uint64_t>(base.load_limb(slot0 + 1u));
    return lo | (hi << 32);
  } else if constexpr (N <= 8) {
    switch (static_cast<uint32_t>(idx)) {
      case 0: if constexpr (0u < N) return slice<W, BaseLo + ElemW - 1u, BaseLo>(base); break;
      case 1: if constexpr (1u < N) return slice<W, BaseLo + Stride + ElemW - 1u, BaseLo + Stride>(base); break;
      case 2: if constexpr (2u < N) return slice<W, BaseLo + 2u * Stride + ElemW - 1u, BaseLo + 2u * Stride>(base); break;
      case 3: if constexpr (3u < N) return slice<W, BaseLo + 3u * Stride + ElemW - 1u, BaseLo + 3u * Stride>(base); break;
      case 4: if constexpr (4u < N) return slice<W, BaseLo + 4u * Stride + ElemW - 1u, BaseLo + 4u * Stride>(base); break;
      case 5: if constexpr (5u < N) return slice<W, BaseLo + 5u * Stride + ElemW - 1u, BaseLo + 5u * Stride>(base); break;
      case 6: if constexpr (6u < N) return slice<W, BaseLo + 6u * Stride + ElemW - 1u, BaseLo + 6u * Stride>(base); break;
      case 7: if constexpr (7u < N) return slice<W, BaseLo + 7u * Stride + ElemW - 1u, BaseLo + 7u * Stride>(base); break;
      default: break;
    }
    if constexpr (DefaultZero) return storage_t<ElemW>{};
    else {
      constexpr uint32_t LAST = (N > 0u) ? (N - 1u) : 0u;
      return slice<W, BaseLo + LAST * Stride + ElemW - 1u, BaseLo + LAST * Stride>(base);
    }
  } else {
    uint32_t bit = BaseLo + static_cast<uint32_t>(idx) * Stride;
    return runtime_slice<W, ElemW, WARP, TailT>(base, bit);
  }
}

template <uint32_t W, uint32_t BaseLo, uint32_t Stride, uint32_t ElemW, uint32_t N, bool GuaranteedOneHot, uint32_t WARP = NEO_GPU_WARP_SIZE, typename TailT = NoTail>
NEO_GPU_HD NEO_GPU_INLINE storage_t<ElemW> select_onehot_strided(WarpWideSlot<W, WARP, TailT> base, uint64_t m) noexcept {
  if constexpr (GuaranteedOneHot) {
    if (m == 0) return storage_t<ElemW>{};
    uint32_t idx = static_cast<uint32_t>(std::countr_zero(m));
    return select_strided<W, BaseLo, Stride, ElemW, N, true, false, WARP, TailT>(base, idx);
  } else {
    if (__builtin_expect((m & (m - 1)) == 0, 1)) {
      if (m == 0) return storage_t<ElemW>{};
      uint32_t idx = static_cast<uint32_t>(std::countr_zero(m));
      return select_strided<W, BaseLo, Stride, ElemW, N, true, false, WARP, TailT>(base, idx);
    }
    storage_t<ElemW> acc{};
    while (m) {
      uint32_t idx = static_cast<uint32_t>(std::countr_zero(m));
      m &= m - 1;
      acc = neo_sim::bit_or<ElemW>(acc, select_strided<W, BaseLo, Stride, ElemW, N, true, false, WARP, TailT>(base, idx));
    }
    return acc;
  }
}

template <uint32_t W, uint32_t Lo, uint32_t ValW, uint32_t WARP, typename TailT>
NEO_GPU_HD NEO_GPU_INLINE void set_slice_in_place(WarpWideSlot<W, WARP, TailT> dst, param_t<ValW> val) noexcept {
  if constexpr (Lo == 0 && ValW == W) {
    dst = static_cast<storage_t<W>>(val);
  } else {
    if constexpr (ValW <= 32) {
      set_warp_u32_bits_at<W, WARP, TailT>(dst, Lo, static_cast<uint32_t>(val), ValW);
    } else if constexpr (ValW <= 64) {
      uint64_t v64 = static_cast<uint64_t>(val);
      set_warp_u32_bits_at<W, WARP, TailT>(dst, Lo, static_cast<uint32_t>(v64), 32u);
      set_warp_u32_bits_at<W, WARP, TailT>(dst, Lo + 32u, static_cast<uint32_t>(v64 >> 32), ValW - 32u);
    } else if constexpr (ValW <= 128) {
      set_slice_in_place<W, Lo, 64u, WARP, TailT>(dst, static_cast<uint64_t>(val));
      set_slice_in_place<W, Lo + 64u, ValW - 64u, WARP, TailT>(dst, static_cast<storage_t<ValW - 64u>>(val >> 64));
    } else {
      if constexpr (LIMB_BITS == 32) {
        constexpr size_t full = ValW / 32u;
        constexpr uint32_t rem = ValW % 32u;
        constexpr size_t ws = Lo / 32u;
        constexpr uint32_t bs = Lo % 32u;
        constexpr size_t N32 = (W + 31) / 32;
        for (size_t i = 0; i < full; ++i) {
          uint32_t v = val.w[i];
          if constexpr (bs == 0u) {
            if (ws + i < N32) dst.store_limb(ws + i, v);
          } else {
            constexpr uint32_t m0 = ~uint32_t(0) << bs;
            if (ws + i < N32) dst.store_limb(ws + i, (dst.load_limb(ws + i) & ~m0) | (v << bs));
            if (ws + i + 1 < N32) dst.store_limb(ws + i + 1, (dst.load_limb(ws + i + 1) & m0) | (v >> (32u - bs)));
          }
        }
        if constexpr (rem != 0u) {
          set_warp_u32_bits_at<W, WARP, TailT>(dst, Lo + static_cast<uint32_t>(full * 32u), val.w[full], rem);
        }
      } else {
        constexpr size_t full = ValW / 64u;
        constexpr uint32_t rem = ValW % 64u;
        for (size_t i = 0; i < full; ++i) {
          set_slice_in_place<W, Lo + static_cast<uint32_t>(i * 64u), 64u, WARP, TailT>(dst, val.w[i]);
        }
        if constexpr (rem != 0u) {
          uint64_t v = val.w[full];
          set_warp_u32_bits_at<W, WARP, TailT>(dst, Lo + static_cast<uint32_t>(full * 64u), static_cast<uint32_t>(v), (rem <= 32u) ? rem : 32u);
          if constexpr (rem > 32u) {
            set_warp_u32_bits_at<W, WARP, TailT>(dst, Lo + static_cast<uint32_t>(full * 64u) + 32u, static_cast<uint32_t>(v >> 32), rem - 32u);
          }
        }
      }
    }
    if constexpr (Lo + ValW > W && (W % 32u) != 0u) {
      constexpr size_t N32 = (W + 31) / 32;
      constexpr uint32_t TOP_M = (uint32_t(1) << (W % 32u)) - 1u;
      dst.store_limb(N32 - 1, dst.load_limb(N32 - 1) & TOP_M);
    }
  }
}

template <uint32_t W, uint32_t ValW, uint32_t WARP, typename TailT>
NEO_GPU_HD NEO_GPU_INLINE void runtime_set_slice_in_place(WarpWideSlot<W, WARP, TailT> dst, uint32_t lo, param_t<ValW> val) noexcept {
  if constexpr (ValW <= 32) {
    set_warp_u32_bits_at<W, WARP, TailT>(dst, lo, static_cast<uint32_t>(val), ValW);
  } else if constexpr (ValW <= 64) {
    uint64_t v64 = static_cast<uint64_t>(val);
    set_warp_u32_bits_at<W, WARP, TailT>(dst, lo, static_cast<uint32_t>(v64), 32u);
    set_warp_u32_bits_at<W, WARP, TailT>(dst, lo + 32u, static_cast<uint32_t>(v64 >> 32), ValW - 32u);
  } else if constexpr (ValW <= 128) {
    uint64_t lo64 = static_cast<uint64_t>(val);
    uint64_t hi64 = static_cast<uint64_t>(val >> 64);
    set_warp_u32_bits_at<W, WARP, TailT>(dst, lo, static_cast<uint32_t>(lo64), 32u);
    set_warp_u32_bits_at<W, WARP, TailT>(dst, lo + 32u, static_cast<uint32_t>(lo64 >> 32), 32u);
    set_warp_u32_bits_at<W, WARP, TailT>(dst, lo + 64u, static_cast<uint32_t>(hi64), (ValW - 64u <= 32u) ? (ValW - 64u) : 32u);
    if constexpr (ValW > 96u) {
      set_warp_u32_bits_at<W, WARP, TailT>(dst, lo + 96u, static_cast<uint32_t>(hi64 >> 32), ValW - 96u);
    }
  } else {
    if constexpr (LIMB_BITS == 32) {
      constexpr size_t full = ValW / 32u;
      constexpr uint32_t rem = ValW % 32u;
      for (size_t i = 0; i < full; ++i) {
        set_warp_u32_bits_at<W, WARP, TailT>(dst, lo + static_cast<uint32_t>(i * 32u), val.w[i], 32u);
      }
      if constexpr (rem != 0u) {
        set_warp_u32_bits_at<W, WARP, TailT>(dst, lo + static_cast<uint32_t>(full * 32u), val.w[full], rem);
      }
    } else {
      constexpr size_t full = ValW / 64u;
      constexpr uint32_t rem = ValW % 64u;
      for (size_t i = 0; i < full; ++i) {
        uint64_t v = val.w[i];
        set_warp_u32_bits_at<W, WARP, TailT>(dst, lo + static_cast<uint32_t>(i * 64u), static_cast<uint32_t>(v), 32u);
        set_warp_u32_bits_at<W, WARP, TailT>(dst, lo + static_cast<uint32_t>(i * 64u) + 32u, static_cast<uint32_t>(v >> 32), 32u);
      }
      if constexpr (rem != 0u) {
        uint64_t v = val.w[full];
        set_warp_u32_bits_at<W, WARP, TailT>(dst, lo + static_cast<uint32_t>(full * 64u), static_cast<uint32_t>(v), (rem <= 32u) ? rem : 32u);
        if constexpr (rem > 32u) {
          set_warp_u32_bits_at<W, WARP, TailT>(dst, lo + static_cast<uint32_t>(full * 64u) + 32u, static_cast<uint32_t>(v >> 32), rem - 32u);
        }
      }
    }
  }
  if constexpr ((W % 32u) != 0u) {
    if (lo + ValW > W) {
      constexpr size_t N32 = (W + 31) / 32;
      constexpr uint32_t TOP_M = (uint32_t(1) << (W % 32u)) - 1u;
      dst.store_limb(N32 - 1, dst.load_limb(N32 - 1) & TOP_M);
    }
  }
}

template <uint32_t W, uint32_t BaseLo, uint32_t Stride, uint32_t ElemW, uint32_t Count, bool ExactPow2 = false, uint32_t WARP = NEO_GPU_WARP_SIZE, typename TailT = NoTail>
NEO_GPU_HD NEO_GPU_INLINE void set_slice_strided(WarpWideSlot<W, WARP, TailT> dst, uint64_t idx, param_t<ElemW> val) noexcept {
  if constexpr (!ExactPow2) {
    if (idx >= Count) return;
  }
  if constexpr (ElemW == 32 && Stride == 32 && (BaseLo % 32 == 0)) {
    uint32_t slot = (BaseLo / 32) + static_cast<uint32_t>(idx);
    dst.store_limb(slot, static_cast<uint32_t>(val));
  } else if constexpr (ElemW == 64 && Stride == 64 && (BaseLo % 64 == 0)) {
    uint32_t slot0 = (BaseLo / 32) + static_cast<uint32_t>(idx) * 2u;
    uint64_t v64 = static_cast<uint64_t>(val);
    dst.store_limb(slot0, static_cast<uint32_t>(v64));
    dst.store_limb(slot0 + 1u, static_cast<uint32_t>(v64 >> 32));
  } else {
    uint32_t bit = BaseLo + static_cast<uint32_t>(idx) * Stride;
    runtime_set_slice_in_place<W, ElemW, WARP, TailT>(dst, bit, val);
  }
}

template <uint32_t W, uint32_t WARP = NEO_GPU_WARP_SIZE, typename TailT = NoTail>
NEO_GPU_HD NEO_GPU_INLINE void write_masked_bytes(
    WarpWideSlot<W, WARP, TailT> dst, param_t<W> data, uint64_t wm) noexcept {
  static_assert(W >= 8 && (W % 8) == 0 && W <= 512);
  constexpr size_t N32 = (W + 31) / 32;
  constexpr uint32_t TOP_BYTES = ((W % 32u) == 0u) ? 4u : ((W % 32u) / 8u);
  constexpr uint32_t TOP_BM4 = (1u << TOP_BYTES) - 1u;
  for (size_t i = 0; i < N32 && (i * 4u) < 64u; ++i) {
    uint32_t full_bm4 = (i + 1u == N32) ? TOP_BM4 : 0xFu;
    uint32_t bm4 = static_cast<uint32_t>(wm >> (i * 4u)) & full_bm4;
    if (bm4 == 0u) continue;
    uint32_t vw = 0u;
    if constexpr (W <= 64) {
      vw = static_cast<uint32_t>(static_cast<uint64_t>(data) >> (i * 32u));
    } else if constexpr (W <= 128) {
      vw = static_cast<uint32_t>(data >> (i * 32u));
    } else if constexpr (LIMB_BITS == 32) {
      vw = data.w[i];
    } else {
      vw = static_cast<uint32_t>(data.w[i >> 1] >> ((i & 1u) * 32u));
    }
    if (bm4 == full_bm4) {
      if constexpr (TOP_BYTES < 4u) {
        if (i + 1u == N32) vw &= ((1u << (TOP_BYTES * 8u)) - 1u);
      }
      dst.store_limb(i, vw);
    } else {
      uint32_t bm = expand_byte_mask4(bm4);
      dst.store_limb(i, (dst.load_limb(i) & ~bm) | (vw & bm));
    }
  }
}

template <uint32_t SrcW, uint32_t Hi, uint32_t Lo, uint32_t WARP>
NEO_GPU_HD NEO_GPU_INLINE storage_t<Hi - Lo + 1> slice(WarpSubByteSlot<SrcW, WARP> a) noexcept {
  return mask<Hi - Lo + 1>(static_cast<uint8_t>(a.read() >> Lo));
}

template <uint32_t SrcW, uint32_t OutW, uint32_t WARP>
NEO_GPU_HD NEO_GPU_INLINE storage_t<OutW> runtime_slice(WarpSubByteSlot<SrcW, WARP> a, uint32_t lo) noexcept {
  return mask<OutW>(static_cast<uint8_t>(a.read() >> lo));
}

template <uint32_t W, uint32_t Lo, uint32_t ValW, uint32_t WARP>
NEO_GPU_HD NEO_GPU_INLINE void set_slice_in_place(WarpSubByteSlot<W, WARP> dst, param_t<ValW> val) noexcept {
  if constexpr (Lo == 0 && ValW == W) {
    dst = static_cast<uint8_t>(val);
  } else {
    constexpr uint32_t SM = (ValW >= 32u) ? ~uint32_t(0) : ((1u << ValW) - 1u);
    uint8_t cur = dst.read();
    uint8_t next = static_cast<uint8_t>((cur & ~(SM << Lo)) | ((static_cast<uint32_t>(val) & SM) << Lo));
    dst = static_cast<uint8_t>(next & ((1u << W) - 1u));
  }
}

template <uint32_t W, uint32_t ValW, uint32_t WARP>
NEO_GPU_HD NEO_GPU_INLINE void runtime_set_slice_in_place(WarpSubByteSlot<W, WARP> dst, uint32_t lo, param_t<ValW> val) noexcept {
  constexpr uint32_t SM = (ValW >= 32u) ? ~uint32_t(0) : ((1u << ValW) - 1u);
  uint8_t cur = dst.read();
  uint8_t next = static_cast<uint8_t>((cur & ~(SM << lo)) | ((static_cast<uint32_t>(val) & SM) << lo));
  dst = static_cast<uint8_t>(next & ((1u << W) - 1u));
}

template <uint32_t ElemW, uint32_t BaseLo, uint32_t Stride, uint32_t SubW, uint32_t Count, bool DefaultZero, bool ExactPow2 = false, typename ArrView>
requires (!is_std_array_v<ArrView>)
NEO_GPU_HD NEO_GPU_INLINE storage_t<SubW> select_array(ArrView arr, uint64_t idx) noexcept {
  if constexpr (!ExactPow2) {
    if (idx >= Count) {
      if constexpr (DefaultZero) return storage_t<SubW>{};
      else idx = Count - 1;
    }
  }
  if constexpr (Stride % ElemW == 0) {
    constexpr uint32_t Elem0 = BaseLo / ElemW;
    constexpr uint32_t ElemStride = Stride / ElemW;
    constexpr uint32_t FieldLo = BaseLo % ElemW;
    constexpr bool Pow2Mask = ExactPow2 && (Count > 0u) && ((Count & (Count - 1u)) == 0u);
    const uint32_t safe_idx = Pow2Mask ? (static_cast<uint32_t>(idx) & (Count - 1u))
                                       : static_cast<uint32_t>(idx);
    if constexpr (FieldLo == 0 && SubW == ElemW) {
      return static_cast<storage_t<ElemW>>(arr[Elem0 + safe_idx * ElemStride]);
    } else {
      return slice<ElemW, FieldLo + SubW - 1, FieldLo>(arr[Elem0 + safe_idx * ElemStride]);
    }
  } else {
    uint32_t bit = BaseLo + static_cast<uint32_t>(idx) * Stride;
    return runtime_slice<ElemW, SubW>(arr[bit / ElemW], bit % ElemW);
  }
}

template <uint32_t ElemW, uint32_t BaseLo, uint32_t Stride, uint32_t SubW, uint32_t Count, bool ExactPow2 = false, typename ArrView>
requires (!is_std_array_v<ArrView>)
NEO_GPU_HD NEO_GPU_INLINE void set_array_strided(ArrView arr, uint64_t idx, param_t<SubW> val) noexcept {
  if constexpr (!ExactPow2) {
    if (idx >= Count) return;
  }
  if constexpr (Stride % ElemW == 0) {
    constexpr uint32_t Elem0 = BaseLo / ElemW;
    constexpr uint32_t ElemStride = Stride / ElemW;
    constexpr uint32_t FieldLo = BaseLo % ElemW;
    auto&& dst = arr[Elem0 + static_cast<uint32_t>(idx) * ElemStride];
    if constexpr (FieldLo == 0 && SubW == ElemW) dst = mask<ElemW>(static_cast<storage_t<ElemW>>(val));
    else set_slice_in_place<ElemW, FieldLo, SubW>(dst, val);
  } else {
    uint32_t bit = BaseLo + static_cast<uint32_t>(idx) * Stride;
    runtime_set_slice_in_place<ElemW, SubW>(arr[bit / ElemW], bit % ElemW, val);
  }
}

template <uint32_t ElemW, uint32_t BaseLo, uint32_t Stride, uint32_t SubW, uint32_t Count, bool GuaranteedOneHot, typename ArrView>
requires (!is_std_array_v<ArrView>)
NEO_GPU_HD NEO_GPU_INLINE storage_t<SubW> select_onehot_array(ArrView arr, uint64_t m) noexcept {
  if constexpr (GuaranteedOneHot) {
    if (m == 0) return storage_t<SubW>{};
    uint32_t idx = static_cast<uint32_t>(std::countr_zero(m));
    return select_array<ElemW, BaseLo, Stride, SubW, Count, true, false>(arr, idx);
  } else {
    if (__builtin_expect((m & (m - 1)) == 0, 1)) {
      if (m == 0) return storage_t<SubW>{};
      uint32_t idx = static_cast<uint32_t>(std::countr_zero(m));
      return select_array<ElemW, BaseLo, Stride, SubW, Count, true, false>(arr, idx);
    }
    storage_t<SubW> acc{};
    while (m) {
      uint32_t idx = static_cast<uint32_t>(std::countr_zero(m));
      m &= m - 1;
      acc = neo_sim::bit_or<SubW>(acc, select_array<ElemW, BaseLo, Stride, SubW, Count, true, false>(arr, idx));
    }
    return acc;
  }
}

} // namespace neo_sim
#endif // NEO_SIM_WARPTILE_DEFINED
"#;

const GPU_HOST_DRIVER_RUNTIME: &str = r#"#if !defined(__NVPTX__) && defined(NEO_GPU_HOST_DRIVER)
#include <cstdio>
#include <cstdlib>
#include <dlfcn.h>
#include <fstream>
#include <sstream>
#include <stdexcept>
#include <string>
#include <sys/wait.h>
#include <unistd.h>
#include <vector>

namespace neo_gpu {

struct FuncStats {
  int num_regs = 0;
  int local_bytes = 0;
  int const_bytes = 0;
  int shared_bytes = 0;
  int max_threads_per_block = 0;
};

class CudaModule;

class CudaDriver {
public:
  using CUresult = int;
  using CUdevice = int;
  using CUcontext = void*;
  using CUmodule = void*;
  using CUfunction = void*;
  using CUstream = void*;
  using CUdeviceptr = uint64_t;

  void* lib = nullptr;
  CUdevice dev = 0;
  CUcontext ctx = nullptr;
  int cc_major = 0;
  int cc_minor = 0;
  int sm_count = 0;
  std::string dev_name;

  CUresult (*cuInit)(unsigned int) = nullptr;
  CUresult (*cuDeviceGetCount)(int*) = nullptr;
  CUresult (*cuDeviceGet)(CUdevice*, int) = nullptr;
  CUresult (*cuDeviceGetName)(char*, int, CUdevice) = nullptr;
  CUresult (*cuDeviceGetAttribute)(int*, int, CUdevice) = nullptr;
  CUresult (*cuDevicePrimaryCtxRetain)(CUcontext*, CUdevice) = nullptr;
  CUresult (*cuDevicePrimaryCtxRelease)(CUdevice) = nullptr;
  CUresult (*cuCtxSetCurrent)(CUcontext) = nullptr;
  CUresult (*cuCtxSynchronize)() = nullptr;
  CUresult (*cuModuleLoadDataEx)(CUmodule*, const void*, unsigned int, int*, void**) = nullptr;
  CUresult (*cuModuleUnload)(CUmodule) = nullptr;
  CUresult (*cuModuleGetFunction)(CUfunction*, CUmodule, const char*) = nullptr;
  CUresult (*cuFuncGetAttribute)(int*, int, CUfunction) = nullptr;
  CUresult (*cuOccupancyMaxActiveBlocksPerMultiprocessor)(int*, CUfunction, int, size_t) = nullptr;
  CUresult (*cuMemAlloc)(CUdeviceptr*, size_t) = nullptr;
  CUresult (*cuMemFree)(CUdeviceptr) = nullptr;
  CUresult (*cuMemsetD8)(CUdeviceptr, unsigned char, size_t) = nullptr;
  CUresult (*cuMemcpyHtoD)(CUdeviceptr, const void*, size_t) = nullptr;
  CUresult (*cuMemcpyDtoH)(void*, CUdeviceptr, size_t) = nullptr;
  CUresult (*cuLaunchKernel)(CUfunction, unsigned, unsigned, unsigned, unsigned, unsigned, unsigned, unsigned, CUstream, void**, void**) = nullptr;
  CUresult (*cuGetErrorString)(CUresult, const char**) = nullptr;

  CudaDriver() = default;
  ~CudaDriver() {
    if (ctx && cuDevicePrimaryCtxRelease) {
      cuDevicePrimaryCtxRelease(dev);
      ctx = nullptr;
    }
    if (lib) {
      dlclose(lib);
      lib = nullptr;
    }
  }
  CudaDriver(const CudaDriver&) = delete;
  CudaDriver& operator=(const CudaDriver&) = delete;

  static void check(CUresult r, const char* where, CUresult (*err_fn)(CUresult, const char**) = nullptr) {
    if (r != 0) {
      const char* msg = nullptr;
      if (err_fn) err_fn(r, &msg);
      throw std::runtime_error(std::string("CUDA error ") + std::to_string(r) +
                               (msg ? (std::string(" (") + msg + ")") : "") + " at " + where);
    }
  }

  void init(int device_ordinal = 0) {
    const char* paths[] = {
      "libcuda.so.1",
      "/usr/lib/wsl/lib/libcuda.so.1",
      "/usr/lib/x86_64-linux-gnu/libcuda.so.1",
      "/usr/lib64/libcuda.so.1",
    };
    for (const char* p : paths) {
      lib = dlopen(p, RTLD_LAZY | RTLD_LOCAL);
      if (lib) break;
    }
    if (!lib) throw std::runtime_error("failed to dlopen libcuda.so.1");

    auto sym = [&](const char* name) {
      void* p = dlsym(lib, name);
      if (!p) throw std::runtime_error(std::string("missing CUDA symbol: ") + name);
      return p;
    };
    cuInit = reinterpret_cast<decltype(cuInit)>(sym("cuInit"));
    cuDeviceGetCount = reinterpret_cast<decltype(cuDeviceGetCount)>(sym("cuDeviceGetCount"));
    cuDeviceGet = reinterpret_cast<decltype(cuDeviceGet)>(sym("cuDeviceGet"));
    cuDeviceGetName = reinterpret_cast<decltype(cuDeviceGetName)>(sym("cuDeviceGetName"));
    cuDeviceGetAttribute = reinterpret_cast<decltype(cuDeviceGetAttribute)>(sym("cuDeviceGetAttribute"));
    cuDevicePrimaryCtxRetain = reinterpret_cast<decltype(cuDevicePrimaryCtxRetain)>(sym("cuDevicePrimaryCtxRetain"));
    cuDevicePrimaryCtxRelease = reinterpret_cast<decltype(cuDevicePrimaryCtxRelease)>(sym("cuDevicePrimaryCtxRelease_v2"));
    cuCtxSetCurrent = reinterpret_cast<decltype(cuCtxSetCurrent)>(sym("cuCtxSetCurrent"));
    cuCtxSynchronize = reinterpret_cast<decltype(cuCtxSynchronize)>(sym("cuCtxSynchronize"));
    cuModuleLoadDataEx = reinterpret_cast<decltype(cuModuleLoadDataEx)>(sym("cuModuleLoadDataEx"));
    cuModuleUnload = reinterpret_cast<decltype(cuModuleUnload)>(sym("cuModuleUnload"));
    cuModuleGetFunction = reinterpret_cast<decltype(cuModuleGetFunction)>(sym("cuModuleGetFunction"));
    cuFuncGetAttribute = reinterpret_cast<decltype(cuFuncGetAttribute)>(sym("cuFuncGetAttribute"));
    cuOccupancyMaxActiveBlocksPerMultiprocessor = reinterpret_cast<decltype(cuOccupancyMaxActiveBlocksPerMultiprocessor)>(sym("cuOccupancyMaxActiveBlocksPerMultiprocessor"));
    cuMemAlloc = reinterpret_cast<decltype(cuMemAlloc)>(sym("cuMemAlloc_v2"));
    cuMemFree = reinterpret_cast<decltype(cuMemFree)>(sym("cuMemFree_v2"));
    cuMemsetD8 = reinterpret_cast<decltype(cuMemsetD8)>(sym("cuMemsetD8_v2"));
    cuMemcpyHtoD = reinterpret_cast<decltype(cuMemcpyHtoD)>(sym("cuMemcpyHtoD_v2"));
    cuMemcpyDtoH = reinterpret_cast<decltype(cuMemcpyDtoH)>(sym("cuMemcpyDtoH_v2"));
    cuLaunchKernel = reinterpret_cast<decltype(cuLaunchKernel)>(sym("cuLaunchKernel"));
    cuGetErrorString = reinterpret_cast<decltype(cuGetErrorString)>(dlsym(lib, "cuGetErrorString"));

    check(cuInit(0), "cuInit", cuGetErrorString);
    int count = 0;
    check(cuDeviceGetCount(&count), "cuDeviceGetCount", cuGetErrorString);
    if (device_ordinal >= count) throw std::runtime_error("CUDA device ordinal out of range");
    check(cuDeviceGet(&dev, device_ordinal), "cuDeviceGet", cuGetErrorString);
    char nbuf[256]{};
    check(cuDeviceGetName(nbuf, sizeof(nbuf), dev), "cuDeviceGetName", cuGetErrorString);
    dev_name = nbuf;
    check(cuDeviceGetAttribute(&cc_major, 75, dev), "CU_DEVICE_ATTRIBUTE_COMPUTE_CAPABILITY_MAJOR", cuGetErrorString);
    check(cuDeviceGetAttribute(&cc_minor, 76, dev), "CU_DEVICE_ATTRIBUTE_COMPUTE_CAPABILITY_MINOR", cuGetErrorString);
    check(cuDeviceGetAttribute(&sm_count, 16, dev), "CU_DEVICE_ATTRIBUTE_MULTIPROCESSOR_COUNT", cuGetErrorString);
    check(cuDevicePrimaryCtxRetain(&ctx, dev), "cuDevicePrimaryCtxRetain", cuGetErrorString);
    check(cuCtxSetCurrent(ctx), "cuCtxSetCurrent", cuGetErrorString);
  }

  std::string sm_arch() const {
    return "sm_" + std::to_string(cc_major * 10 + cc_minor);
  }

  std::string ptx_feature() const {
    int sm = cc_major * 10 + cc_minor;
    if (sm >= 120) return "+ptx87";
    if (sm >= 90) return "+ptx85";
    if (sm >= 80) return "+ptx80";
    return "+ptx75";
  }

  void sync() const { check(cuCtxSynchronize(), "cuCtxSynchronize", cuGetErrorString); }

  void launch(CUfunction fn, unsigned gx, unsigned gy, unsigned gz,
              unsigned bx, unsigned by, unsigned bz,
              unsigned shared_bytes, CUstream stream, void** args) const {
    check(cuLaunchKernel(fn, gx, gy, gz, bx, by, bz, shared_bytes, stream, args, nullptr),
          "cuLaunchKernel", cuGetErrorString);
  }

  static std::string find_clang() {
    if (const char* env = std::getenv("NEO_GPU_CLANG")) {
      if (*env) return env;
    }
    const char* cands[] = {"clang-22", "clang-21", "clang-20", "clang-19", "clang-18", "clang"};
    for (const char* c : cands) {
      std::string cmd = std::string("command -v ") + c + " >/dev/null 2>&1";
      if (std::system(cmd.c_str()) == 0) return c;
    }
    throw std::runtime_error("no clang compiler found in PATH (set NEO_GPU_CLANG)");
  }

  std::string compile_cpp_to_ptx(const std::string& cpp_source,
                                 const std::vector<std::string>& extra_flags = {}) const {
    char tmp_dir[] = "/tmp/neo_gpu_XXXXXX";
    if (!mkdtemp(tmp_dir)) throw std::runtime_error("mkdtemp failed");
    std::string dir(tmp_dir);
    std::string src_path = dir + "/kernel.cpp";
    std::string ptx_path = dir + "/kernel.ptx";
    std::string log_path = dir + "/clang.err";
    {
      std::ofstream f(src_path);
      f << cpp_source;
    }
    std::string clang = find_clang();
    std::ostringstream cmd;
    cmd << clang << " -x c++ -std=c++20 -ffreestanding -fno-exceptions -fno-rtti"
        << " --target=nvptx64-nvidia-cuda -march=" << sm_arch()
        << " -Xclang -target-feature -Xclang " << ptx_feature()
        << " -O3";
    for (const auto& fl : extra_flags) cmd << " " << fl;
    cmd << " -S \"" << src_path << "\" -o \"" << ptx_path << "\" 2>\"" << log_path << "\"";
    int rc = std::system(cmd.str().c_str());
    std::string ptx;
    if (rc == 0) {
      std::ifstream pf(ptx_path);
      std::ostringstream ss;
      ss << pf.rdbuf();
      ptx = ss.str();
    }
    std::string err_txt;
    {
      std::ifstream lf(log_path);
      std::ostringstream ss;
      ss << lf.rdbuf();
      err_txt = ss.str();
    }
    std::remove(src_path.c_str());
    std::remove(ptx_path.c_str());
    std::remove(log_path.c_str());
    rmdir(dir.c_str());
    if (rc != 0 || ptx.empty()) {
      throw std::runtime_error("clang NVPTX compilation failed:\n" + err_txt);
    }
    return ptx;
  }
};

class DeviceBuffer {
public:
  const CudaDriver* drv = nullptr;
  uint64_t dev_ptr = 0;
  size_t byte_size = 0;

  DeviceBuffer() = default;
  ~DeviceBuffer() { free(); }
  DeviceBuffer(const DeviceBuffer&) = delete;
  DeviceBuffer& operator=(const DeviceBuffer&) = delete;
  DeviceBuffer(DeviceBuffer&& o) noexcept : drv(o.drv), dev_ptr(o.dev_ptr), byte_size(o.byte_size) {
    o.drv = nullptr; o.dev_ptr = 0; o.byte_size = 0;
  }
  DeviceBuffer& operator=(DeviceBuffer&& o) noexcept {
    if (this != &o) {
      free();
      drv = o.drv; dev_ptr = o.dev_ptr; byte_size = o.byte_size;
      o.drv = nullptr; o.dev_ptr = 0; o.byte_size = 0;
    }
    return *this;
  }

  void alloc(const CudaDriver* d, size_t bytes) {
    free();
    drv = d;
    byte_size = bytes ? bytes : 16;
    CudaDriver::check(drv->cuMemAlloc(&dev_ptr, byte_size), "cuMemAlloc", drv->cuGetErrorString);
  }
  void free() {
    if (drv && dev_ptr) {
      drv->cuMemFree(dev_ptr);
    }
    dev_ptr = 0;
    byte_size = 0;
  }
  uint64_t ptr() const noexcept { return dev_ptr; }
  void zero() const {
    if (drv && dev_ptr) CudaDriver::check(drv->cuMemsetD8(dev_ptr, 0, byte_size), "cuMemsetD8", drv->cuGetErrorString);
  }
  void upload(const void* src, size_t bytes) const {
    if (bytes > 0) CudaDriver::check(drv->cuMemcpyHtoD(dev_ptr, src, bytes), "cuMemcpyHtoD", drv->cuGetErrorString);
  }
  void download(void* dst, size_t bytes) const {
    if (bytes > 0) CudaDriver::check(drv->cuMemcpyDtoH(dst, dev_ptr, bytes), "cuMemcpyDtoH", drv->cuGetErrorString);
  }
};

class CudaModule {
public:
  const CudaDriver* drv = nullptr;
  void* mod = nullptr;
  std::string jit_info;

  CudaModule() = default;
  ~CudaModule() { unload(); }
  CudaModule(const CudaModule&) = delete;
  CudaModule& operator=(const CudaModule&) = delete;

  void load_ptx(const CudaDriver* d, const std::string& ptx, int max_regs = 0) {
    unload();
    drv = d;
    std::string info_buf(65536, '\0');
    std::string err_buf(65536, '\0');
    int keys[5] = {3, 4, 5, 6, 0};
    void* vals[5] = {
      info_buf.data(), reinterpret_cast<void*>(info_buf.size()),
      err_buf.data(), reinterpret_cast<void*>(err_buf.size()),
      reinterpret_cast<void*>(static_cast<uintptr_t>(max_regs))
    };
    unsigned n_opts = (max_regs > 0) ? 5u : 4u;
    int r = drv->cuModuleLoadDataEx(&mod, ptx.c_str(), n_opts, keys, vals);
    jit_info = info_buf.c_str();
    if (r != 0) {
      throw std::runtime_error(std::string("cuModuleLoadDataEx failed (") + std::to_string(r) + "):\n" + err_buf.c_str());
    }
  }
  void unload() {
    if (drv && mod) drv->cuModuleUnload(mod);
    mod = nullptr;
  }
  void* try_get_function(const char* name) const {
    void* fn = nullptr;
    int r = drv->cuModuleGetFunction(&fn, mod, name);
    return (r == 0) ? fn : nullptr;
  }
  void* get_function(const char* name) const {
    void* fn = nullptr;
    CudaDriver::check(drv->cuModuleGetFunction(&fn, mod, name), name, drv->cuGetErrorString);
    return fn;
  }
  FuncStats func_stats(void* fn) const {
    FuncStats s{};
    drv->cuFuncGetAttribute(&s.max_threads_per_block, 0, fn);
    drv->cuFuncGetAttribute(&s.shared_bytes, 1, fn);
    drv->cuFuncGetAttribute(&s.const_bytes, 2, fn);
    drv->cuFuncGetAttribute(&s.local_bytes, 3, fn);
    drv->cuFuncGetAttribute(&s.num_regs, 4, fn);
    return s;
  }
  int max_active_blocks(void* fn, int block_size) const {
    int blks = 0;
    drv->cuOccupancyMaxActiveBlocksPerMultiprocessor(&blks, fn, block_size, 0);
    return blks;
  }
};

} // namespace neo_gpu
"#;
