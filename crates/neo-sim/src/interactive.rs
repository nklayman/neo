//! Interactive time-travel simulator & batch runner C++20 driver generator.
//!
//! Emits a single self-contained C++20 translation unit embedding a traced reference
//! simulator (`fuse_pipelines: false, enable_trace: true`) plus a lightweight NDJSON
//! stdin/stdout JSON-RPC loop for live IDE debugging (`neo sim --interactive`) and
//! batch waveform generation (`neo sim --cycles N --wave ... --vcd ...`).

use std::fmt::Write as _;

use neo_ir::{IrDesign, PortDir};
use serde::Serialize;

use crate::SimError;
use crate::analysis;
use crate::emit::{self, SimOptions, cpp_ident};
use crate::flatten::{self, FlatDesign};
use crate::mt::ClockIndependenceInfo;
use crate::split::{self, SplitSimOptions, SplitSimOutput, SplitUnit};

#[derive(Serialize)]
struct InputPortMeta<'a> {
    name: &'a str,
    width: u32,
    is_reset: bool,
    active_low: bool,
    hw_type: &'a neo_ir::HwType,
}

/// Returns `true` when `design` is large enough to benefit from split multi-TU compilation
/// in `neo sim` without regressing single-file caching/compile speed on small designs.
pub fn should_split_interactive(design: &IrDesign) -> bool {
    let weight: usize = design
        .modules
        .iter()
        .map(|m| {
            m.assigns.len()
                + m.comb_blocks.len() * 4
                + m.seq_blocks.len() * 4
                + m.signals.len() / 2
        })
        .sum();
    weight >= 400
}

/// Emits a self-contained C++20 source file (`.cpp`) that compiles into an executable
/// supporting both `--interactive` NDJSON debugging and batch `--cycles N --wave/--vcd`.
pub fn emit_interactive_cpp(design: &IrDesign) -> Result<String, SimError> {
    let flat = flatten::flatten_design(design)?;
    // Use untraced-fusion = false so every pipeline stage register & internal wire is
    // visible during interactive debugging and waveform inspection.
    let analyzed = analysis::analyze_design(&flat, false)?;
    let class_name = format!("{}Sim", flat.top_name);
    let opts = SimOptions {
        fuse_pipelines: false,
        class_name: Some(class_name.clone()),
        enable_trace: true,
        ..SimOptions::default()
    };
    let header_cpp = emit::emit_cpp(&flat, &analyzed, &opts)?;
    let driver = emit_interactive_driver(&flat, &class_name, None)?;
    let mut out = String::with_capacity(header_cpp.len() + driver.len());
    out.push_str(&header_cpp);
    out.push_str(&driver);
    Ok(out)
}

/// Emits a split multi-TU traced interactive/batch C++20 simulator plus `{Top}_driver.cpp`.
pub fn emit_interactive_split(
    design: &IrDesign,
    max_units: usize,
    codegen_threads: usize,
) -> Result<SplitSimOutput, SimError> {
    let flat = flatten::flatten_design(design)?;
    let analyzed = analysis::analyze_design(&flat, false)?;
    let top_name = flat.top_name.clone();
    let class_name = format!("{top_name}Sim");
    let header_name = format!("{top_name}.sim.hpp");
    let opts = SimOptions {
        fuse_pipelines: false,
        class_name: Some(class_name.clone()),
        enable_trace: true,
        codegen_threads,
        ..SimOptions::default()
    };
    let split_opts = SplitSimOptions {
        sim: opts,
        max_units,
        header_name: header_name.clone(),
        unit_stem: top_name.clone(),
    };
    let clock_indep = ClockIndependenceInfo::empty(flat.clocks.len());
    let partition_plans = vec![None; analyzed.domains.len()];
    let mut output = split::emit_sim_split_with_mt(
        &flat,
        &analyzed,
        &clock_indep,
        &partition_plans,
        &split_opts,
    )?;
    let driver = emit_interactive_driver(&flat, &class_name, Some(&header_name))?;
    output.units.push(SplitUnit {
        filename: format!("{top_name}_driver.cpp"),
        source: driver,
    });
    Ok(output)
}

fn emit_interactive_driver(
    flat: &FlatDesign,
    class_name: &str,
    include_header: Option<&str>,
) -> Result<String, SimError> {
    // Collect settable input ports (data inputs + clock reset ports).
    let mut settable_ports: Vec<(String, u32, bool, bool, &neo_ir::HwType)> = Vec::new();
    for p in &flat.ports {
        if p.dir == PortDir::Input && !p.is_clock && !p.is_reset && p.width > 0 {
            let sig = flat.signal(p.signal);
            settable_ports.push((p.name.clone(), p.width, false, false, &sig.hw_type));
        }
    }
    for clk in &flat.clocks {
        if let Some(ref rname) = clk.reset_port_name {
            // Find matching port hw_type (defaults to Bits(1)).
            let hw_ty = flat
                .ports
                .iter()
                .find(|p| p.name == *rname)
                .map(|p| &flat.signal(p.signal).hw_type);
            static BIT1: neo_ir::HwType = neo_ir::HwType::Bits { width: 1 };
            settable_ports.push((
                rname.clone(),
                1,
                true,
                clk.reset_active_low,
                hw_ty.unwrap_or(&BIT1),
            ));
        }
    }

    let inputs_meta: Vec<InputPortMeta<'_>> = settable_ports
        .iter()
        .map(
            |(name, width, is_reset, active_low, hw_type)| InputPortMeta {
                name: name.as_str(),
                width: *width,
                is_reset: *is_reset,
                active_low: *active_low,
                hw_type,
            },
        )
        .collect();
    let inputs_json = serde_json::to_string(&inputs_meta)
        .map_err(|e| SimError::new(format!("failed to serialize inputs metadata: {e}")))?;

    let mut out = String::with_capacity(16 * 1024);
    if let Some(hdr) = include_header {
        let _ = writeln!(out, "#include \"{hdr}\"");
    }
    out.push_str("\n// === neo-sim interactive & batch driver ===\n");
    out.push_str("#include <cstdlib>\n");
    out.push_str("#include <iostream>\n");
    out.push_str("#include <optional>\n");
    out.push_str("#include <string>\n");
    out.push_str("#include <vector>\n\n");

    // JSON helpers
    out.push_str(
        r#"namespace {

std::string json_escape(const std::string& s) {
  std::string o;
  o.reserve(s.size() + 4);
  for (char c : s) {
    switch (c) {
      case '"': o += "\\\""; break;
      case '\\': o += "\\\\"; break;
      case '\n': o += "\\n"; break;
      case '\r': o += "\\r"; break;
      case '\t': o += "\\t"; break;
      default: o.push_back(c); break;
    }
  }
  return o;
}

size_t find_json_key_colon(const std::string& line, const std::string& key) {
  std::string pat = "\"" + key + "\"";
  size_t pos = 0;
  while ((pos = line.find(pat, pos)) != std::string::npos) {
    size_t after = pos + pat.size();
    while (after < line.size() && (line[after] == ' ' || line[after] == '\t')) ++after;
    if (after < line.size() && line[after] == ':') return after + 1;
    pos = after;
  }
  return std::string::npos;
}

std::optional<std::string> json_get_string(const std::string& line, const std::string& key) {
  size_t p = find_json_key_colon(line, key);
  if (p == std::string::npos) return std::nullopt;
  while (p < line.size() && (line[p] == ' ' || line[p] == '\t')) ++p;
  if (p >= line.size() || line[p] != '"') return std::nullopt;
  ++p;
  std::string val;
  while (p < line.size()) {
    char c = line[p++];
    if (c == '\\' && p < line.size()) {
      char e = line[p++];
      if (e == 'n') val.push_back('\n');
      else if (e == 't') val.push_back('\t');
      else if (e == 'r') val.push_back('\r');
      else val.push_back(e);
    } else if (c == '"') {
      return val;
    } else {
      val.push_back(c);
    }
  }
  return std::nullopt;
}

std::optional<uint64_t> json_get_u64(const std::string& line, const std::string& key) {
  size_t p = find_json_key_colon(line, key);
  if (p == std::string::npos) return std::nullopt;
  while (p < line.size() && (line[p] == ' ' || line[p] == '\t')) ++p;
  if (p >= line.size() || line[p] < '0' || line[p] > '9') return std::nullopt;
  uint64_t v = 0;
  while (p < line.size() && line[p] >= '0' && line[p] <= '9') {
    v = v * 10 + static_cast<uint64_t>(line[p++] - '0');
  }
  return v;
}

} // namespace

"#,
    );

    // Input setter dispatch
    let _ = writeln!(
        out,
        "static bool set_input_port({class_name}& sim, const std::string& port, const std::string& hex) {{"
    );
    for (name, width, _, _, _) in &settable_ports {
        let ident = cpp_ident(name);
        let _ = writeln!(
            out,
            "  if (port == \"{name}\") {{ sim.{ident} = neo_sim::from_hex<{width}>(hex.c_str()); return true; }}"
        );
    }
    out.push_str("  (void)sim; (void)port; (void)hex;\n  return false;\n}\n\n");

    // Clock step dispatch (checked + reset)
    let _ = writeln!(
        out,
        "static bool step_clock({class_name}& sim, const std::string& clk, bool force_reset, bool& rst_was_active) {{"
    );
    if flat.clocks.is_empty() {
        out.push_str(
            "  (void)sim; (void)clk; (void)force_reset; rst_was_active = false;\n  return true;\n}\n\n",
        );
    } else {
        for (idx, clk) in flat.clocks.iter().enumerate() {
            let cname = cpp_ident(&clk.name);
            let cond = if idx == 0 {
                format!("clk.empty() || clk == \"{}\"", clk.name)
            } else {
                format!("clk == \"{}\"", clk.name)
            };
            let _ = writeln!(out, "  if ({cond}) {{");
            if let Some(ref rname) = clk.reset_port_name {
                let rident = cpp_ident(rname);
                let active_expr = if clk.reset_active_low {
                    format!("(sim.{rident} == 0)")
                } else {
                    format!("(sim.{rident} != 0)")
                };
                let _ = writeln!(out, "    if (force_reset || {active_expr}) {{");
                let _ = writeln!(out, "      rst_was_active = true;");
                let _ = writeln!(out, "      sim.step_{cname}_reset();");
                let _ = writeln!(out, "    }} else {{");
                let _ = writeln!(out, "      rst_was_active = false;");
                let _ = writeln!(out, "      sim.step_{cname}();");
                let _ = writeln!(out, "    }}");
            } else {
                let _ = writeln!(out, "    rst_was_active = force_reset;");
                let _ = writeln!(out, "    sim.step_{cname}();");
            }
            out.push_str("    return true;\n  }\n");
        }
        out.push_str("  return false;\n}\n\n");
    }

    out.push_str("static bool is_valid_clock(const std::string& clk) {\n");
    if flat.clocks.is_empty() {
        out.push_str("  (void)clk;\n  return true;\n}\n\n");
    } else {
        out.push_str("  if (clk.empty()) return true;\n");
        for clk in &flat.clocks {
            let _ = writeln!(out, "  if (clk == \"{}\") return true;", clk.name);
        }
        out.push_str("  return false;\n}\n\n");
    }

    let default_clk = flat
        .clocks
        .first()
        .map(|c| c.name.as_str())
        .unwrap_or("clk");

    // Emit HistoryEntry & interactive loop + batch runner
    let _ = writeln!(out, "struct HistoryEntry {{");
    let _ = writeln!(out, "  {class_name}::StateSnapshot snap;");
    out.push_str("  std::vector<std::string> hex;\n");
    out.push_str("  std::string clk;\n");
    out.push_str("  bool rst = false;\n");
    out.push_str("};\n\n");

    let _ = writeln!(
        out,
        "static const char* kInputsJson = R\"NEOWAVE({inputs_json})NEOWAVE\";"
    );
    let _ = writeln!(out, "static const char* kDefaultClk = \"{default_clk}\";\n");

    out.push_str(&format!(
        r#"static std::string format_frame_json(uint64_t cycle, const std::string& clk, bool rst,
                                     const std::vector<std::string>& cur,
                                     const std::vector<std::string>* prev) {{
  std::string s = "{{\"c\":" + std::to_string(cycle);
  if (!clk.empty()) s += ",\"clk\":\"" + json_escape(clk) + "\"";
  if (rst) s += ",\"rst\":true";
  s += ",\"d\":[";
  bool first = true;
  for (size_t i = 0; i < cur.size(); ++i) {{
    if (!prev || i >= prev->size() || cur[i] != (*prev)[i]) {{
      if (!first) s.push_back(',');
      first = false;
      s += "[" + std::to_string(i) + ",\"" + cur[i] + "\"]";
    }}
  }}
  s += "]}}";
  return s;
}}

static std::string format_values_array(const std::vector<std::string>& cur) {{
  std::string s = "[";
  for (size_t i = 0; i < cur.size(); ++i) {{
    if (i > 0) s.push_back(',');
    s += "\"" + cur[i] + "\"";
  }}
  s += "]";
  return s;
}}

static bool export_history_neowave(const std::string& path, const std::vector<HistoryEntry>& hist) {{
  std::FILE* fp = std::fopen(path.c_str(), "w");
  if (!fp) return false;
  std::fputs({class_name}::neowave_header_json(), fp);
  std::fputc('\n', fp);
  for (size_t i = 0; i < hist.size(); ++i) {{
    const std::vector<std::string>* prev = (i == 0) ? nullptr : &hist[i - 1].hex;
    std::string line = format_frame_json(static_cast<uint64_t>(i), hist[i].clk, hist[i].rst, hist[i].hex, prev);
    std::fputs(line.c_str(), fp);
    std::fputc('\n', fp);
  }}
  std::fclose(fp);
  return true;
}}

static bool export_history_vcd({class_name}& sim, const std::string& path, const std::vector<HistoryEntry>& hist) {{
  auto saved = sim.snapshot_state();
  sim.trace_enabled = false;
  if (hist.empty()) return false;
  sim.restore_state(hist[0].snap);
  sim.trace_cycle = 0;
  if (!sim.open_vcd(path.c_str())) {{
    sim.restore_state(saved);
    return false;
  }}
  for (size_t i = 1; i < hist.size(); ++i) {{
    sim.restore_state(hist[i].snap);
    sim.trace_cycle = static_cast<uint64_t>(i - 1);
    sim.trace_record(hist[i].clk.empty() ? kDefaultClk : hist[i].clk.c_str(), hist[i].rst);
  }}
  sim.close_vcd();
  sim.restore_state(saved);
  return true;
}}

static int run_interactive() {{
  {class_name} sim;
  sim.trace_enabled = false;
  sim.neo_capture_assertions = true;
  std::vector<HistoryEntry> hist;
  {{
    HistoryEntry init;
    init.snap = sim.snapshot_state();
    sim.read_traced_hex(init.hex);
    hist.push_back(std::move(init));
  }}
  size_t cur = 0;

  std::string line;
  while (std::getline(std::cin, line)) {{
    if (line.empty()) continue;
    auto cmd = json_get_string(line, "cmd");
    if (!cmd) {{
      std::cout << "{{\"ok\":false,\"error\":\"missing cmd\"}}\n" << std::flush;
      continue;
    }}
    if (*cmd == "info") {{
      std::string f = format_frame_json(static_cast<uint64_t>(cur), hist[cur].clk, hist[cur].rst, hist[cur].hex, nullptr);
      std::cout << "{{\"ok\":true,\"cycle\":" << cur
                << ",\"total_cycles\":" << hist.size()
                << ",\"header\":" << {class_name}::neowave_header_json()
                << ",\"inputs\":" << kInputsJson
                << ",\"frame\":" << f << "}}\n" << std::flush;
    }} else if (*cmd == "set") {{
      auto port = json_get_string(line, "port");
      auto hex = json_get_string(line, "hex");
      if (!port || !hex) {{
        std::cout << "{{\"ok\":false,\"error\":\"set requires port and hex\"}}\n" << std::flush;
        continue;
      }}
      if (!set_input_port(sim, *port, *hex)) {{
        std::cout << "{{\"ok\":false,\"error\":\"unknown input port: " << json_escape(*port) << "\"}}\n" << std::flush;
        continue;
      }}
      sim.eval_comb();
      if (cur + 1 < hist.size()) hist.resize(cur + 1);
      hist[cur].snap = sim.snapshot_state();
      sim.read_traced_hex(hist[cur].hex);
      std::string f = format_frame_json(static_cast<uint64_t>(cur), hist[cur].clk, hist[cur].rst, hist[cur].hex, nullptr);
      std::cout << "{{\"ok\":true,\"cycle\":" << cur
                << ",\"total_cycles\":" << hist.size()
                << ",\"frame\":" << f
                << ",\"values\":" << format_values_array(hist[cur].hex) << "}}\n" << std::flush;
    }} else if (*cmd == "step" || *cmd == "reset") {{
      bool force_reset = (*cmd == "reset");
      std::string clk = json_get_string(line, "clock").value_or(kDefaultClk);
      uint64_t cycles = json_get_u64(line, "cycles").value_or(1);
      if (cycles == 0) cycles = 1;
      if (cycles > 100000) cycles = 100000;
      if (cur + 1 < hist.size()) hist.resize(cur + 1);
      std::string frames_json = "[";
      bool ok = true;
      for (uint64_t i = 0; i < cycles; ++i) {{
        bool rst_active = false;
        if (!step_clock(sim, clk, force_reset, rst_active)) {{
          ok = false;
          break;
        }}
        if (sim.neo_assertion_failure) break;
        HistoryEntry entry;
        entry.snap = sim.snapshot_state();
        sim.read_traced_hex(entry.hex);
        entry.clk = clk;
        entry.rst = rst_active;
        const auto& prev_hex = hist.back().hex;
        uint64_t new_cycle = static_cast<uint64_t>(hist.size());
        if (i > 0) frames_json.push_back(',');
        frames_json += format_frame_json(new_cycle, entry.clk, entry.rst, entry.hex, &prev_hex);
        hist.push_back(std::move(entry));
        cur = hist.size() - 1;
      }}
      frames_json.push_back(']');
      if (sim.neo_assertion_failure) {{
        std::cout << "{{\"ok\":false,\"cycle\":" << cur << ",\"error\":\""
                  << json_escape(sim.neo_assertion_failure) << "\"}}\n" << std::flush;
        sim.neo_assertion_failure = nullptr;
      }} else if (!ok) {{
        std::cout << "{{\"ok\":false,\"error\":\"unknown clock: " << json_escape(clk) << "\"}}\n" << std::flush;
      }} else {{
        std::cout << "{{\"ok\":true,\"cycle\":" << cur
                  << ",\"total_cycles\":" << hist.size()
                  << ",\"frames\":" << frames_json
                  << ",\"values\":" << format_values_array(hist[cur].hex) << "}}\n" << std::flush;
      }}
    }} else if (*cmd == "goto") {{
      auto cyc = json_get_u64(line, "cycle");
      if (!cyc || *cyc >= hist.size()) {{
        std::cout << "{{\"ok\":false,\"error\":\"cycle out of range\"}}\n" << std::flush;
        continue;
      }}
      cur = static_cast<size_t>(*cyc);
      sim.restore_state(hist[cur].snap);
      std::cout << "{{\"ok\":true,\"cycle\":" << cur
                << ",\"total_cycles\":" << hist.size()
                << ",\"values\":" << format_values_array(hist[cur].hex) << "}}\n" << std::flush;
    }} else if (*cmd == "export") {{
      std::string fmt = json_get_string(line, "format").value_or("neowave");
      auto path = json_get_string(line, "path");
      if (!path) {{
        std::cout << "{{\"ok\":false,\"error\":\"export requires path\"}}\n" << std::flush;
        continue;
      }}
      bool ok = false;
      if (fmt == "neowave") ok = export_history_neowave(*path, hist);
      else if (fmt == "vcd") ok = export_history_vcd(sim, *path, hist);
      if (ok) {{
        std::cout << "{{\"ok\":true,\"path\":\"" << json_escape(*path)
                  << "\",\"cycles\":" << hist.size() << "}}\n" << std::flush;
      }} else {{
        std::cout << "{{\"ok\":false,\"error\":\"export failed\"}}\n" << std::flush;
      }}
    }} else if (*cmd == "quit") {{
      std::cout << "{{\"ok\":true}}\n" << std::flush;
      return 0;
    }} else {{
      std::cout << "{{\"ok\":false,\"error\":\"unknown cmd: " << json_escape(*cmd) << "\"}}\n" << std::flush;
    }}
  }}
  return 0;
}}

int main(int argc, char** argv) {{
  bool interactive = false;
  uint64_t cycles = 16;
  uint64_t reset_cycles = 0;
  std::string wave_path;
  std::string vcd_path;
  std::string clk_name = kDefaultClk;
  for (int i = 1; i < argc; ++i) {{
    std::string a = argv[i];
    if (a == "--interactive") interactive = true;
    else if (a == "--cycles" && i + 1 < argc) cycles = std::strtoull(argv[++i], nullptr, 10);
    else if (a == "--reset-cycles" && i + 1 < argc) reset_cycles = std::strtoull(argv[++i], nullptr, 10);
    else if (a == "--wave" && i + 1 < argc) wave_path = argv[++i];
    else if (a == "--vcd" && i + 1 < argc) vcd_path = argv[++i];
    else if (a == "--clock" && i + 1 < argc) clk_name = argv[++i];
  }}
  if (interactive) return run_interactive();
  if (!is_valid_clock(clk_name)) {{
    std::fprintf(stderr, "error: unknown clock: %s\n", clk_name.c_str());
    return 1;
  }}

  {class_name} sim;
  if (!wave_path.empty() && !sim.open_neowave(wave_path.c_str())) {{
    std::fprintf(stderr, "error: failed to open %s\n", wave_path.c_str());
    return 1;
  }}
  if (!vcd_path.empty() && !sim.open_vcd(vcd_path.c_str())) {{
    std::fprintf(stderr, "error: failed to open %s\n", vcd_path.c_str());
    return 1;
  }}
  bool rst_active = false;
  for (uint64_t i = 0; i < reset_cycles; ++i) {{
    if (!step_clock(sim, clk_name, true, rst_active)) {{
      std::fprintf(stderr, "error: unknown clock: %s\n", clk_name.c_str());
      sim.close_neowave();
      sim.close_vcd();
      return 1;
    }}
  }}
  for (uint64_t i = 0; i < cycles; ++i) {{
    if (!step_clock(sim, clk_name, false, rst_active)) {{
      std::fprintf(stderr, "error: unknown clock: %s\n", clk_name.c_str());
      sim.close_neowave();
      sim.close_vcd();
      return 1;
    }}
  }}
  sim.close_neowave();
  sim.close_vcd();
  return 0;
}}
"#
    ));

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use neo_ir::{
        BitConst, ClockEdge, Expr, HwType, IR_SCHEMA_VERSION, IrAssign, IrModule, IrPort,
        IrSeqBlock, IrSignal, LValue, ModuleId, PortDir, SignalId, SignalKind, Stmt,
    };
    use std::collections::BTreeMap;

    fn make_clocked_design(clock_names: &[&str]) -> IrDesign {
        let mut ports = Vec::new();
        let mut signals = Vec::new();
        let mut seq_blocks = Vec::new();
        for (idx, &cname) in clock_names.iter().enumerate() {
            let clk_id = SignalId(idx as u32 * 2);
            let reg_id = SignalId(idx as u32 * 2 + 1);
            ports.push(IrPort {
                signal: clk_id,
                name: cname.to_string(),
                dir: PortDir::Input,
            });
            signals.push(IrSignal {
                id: clk_id,
                name: cname.to_string(),
                kind: SignalKind::PortInput,
                width: 1,
                hw_type: HwType::Clock,
            });
            signals.push(IrSignal {
                id: reg_id,
                name: format!("r_{cname}"),
                kind: SignalKind::Reg,
                width: 1,
                hw_type: HwType::Bits { width: 1 },
            });
            seq_blocks.push(IrSeqBlock {
                name: None,
                clock: clk_id,
                edge: ClockEdge::Posedge,
                reset: None,
                stmts: vec![Stmt::Assign {
                    lhs: LValue::Whole { signal: reg_id },
                    rhs: Expr::Const(BitConst::from_u64(1, 1)),
                }],
            });
        }
        let out_id = SignalId((clock_names.len() * 2) as u32);
        ports.push(IrPort {
            signal: out_id,
            name: "q".to_string(),
            dir: PortDir::Output,
        });
        signals.push(IrSignal {
            id: out_id,
            name: "q".to_string(),
            kind: SignalKind::PortOutput,
            width: 1,
            hw_type: HwType::Bits { width: 1 },
        });
        let assigns = vec![IrAssign {
            lhs: LValue::Whole { signal: out_id },
            rhs: if clock_names.is_empty() {
                Expr::Const(BitConst::from_u64(0, 1))
            } else {
                Expr::Signal {
                    id: SignalId(1),
                    width: 1,
                }
            },
        }];

        IrDesign {
            schema_version: IR_SCHEMA_VERSION,
            modules: vec![IrModule {
                id: ModuleId(0),
                name: "Top".to_string(),
                source_name: "Top".to_string(),
                is_top: true,
                ports,
                interfaces: vec![],
                signals,
                instances: vec![],
                assigns,
                comb_blocks: vec![],
                seq_blocks,
                properties: vec![],
                implementation: Default::default(),
            }],
            top_modules: vec![ModuleId(0)],
            module_locs: BTreeMap::new(),
            module_timing: BTreeMap::new(),
            module_debug: BTreeMap::new(),
        }
    }

    #[test]
    fn emitted_batch_driver_validates_clock_names() {
        let clocked = make_clocked_design(&["clk_a", "clk_b"]);
        let cpp = emit_interactive_cpp(&clocked).expect("emit_interactive_cpp");
        assert!(cpp.contains("static bool is_valid_clock(const std::string& clk)"));
        assert!(cpp.contains("if (clk == \"clk_a\") return true;"));
        assert!(cpp.contains("if (clk == \"clk_b\") return true;"));
        assert!(cpp.contains("if (!is_valid_clock(clk_name))"));
        assert!(cpp.contains("if (!step_clock(sim, clk_name, true, rst_active))"));
        assert!(cpp.contains("if (!step_clock(sim, clk_name, false, rst_active))"));

        let clockless = make_clocked_design(&[]);
        let cpp_comb = emit_interactive_cpp(&clockless).expect("emit_interactive_cpp clockless");
        assert!(cpp_comb.contains("static bool is_valid_clock(const std::string& clk) {\n  (void)clk;\n  return true;\n}"));
    }
}
