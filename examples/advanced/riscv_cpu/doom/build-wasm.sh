#!/usr/bin/env bash
# Builds both neo-sim and Verilator WebAssembly bundles of the RV32IM Out-of-Order CPU Doom harness,
# plus copies doom.bin and freedoom_demo.wad into docs/public/doom/.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
CPU_DIR="$(cd "${SCRIPT_DIR}/.." && pwd)"
REPO_ROOT="$(cd "${CPU_DIR}/../../.." && pwd)"

NEO_BIN="${NEO_BIN:-${REPO_ROOT}/target/release/neo}"
OUT_DIR="${OUT_DIR:-${REPO_ROOT}/docs/public/doom}"
BUILD_DIR="${BUILD_DIR:-${SCRIPT_DIR}/build/wasm}"
HARNESS_CPP="${SCRIPT_DIR}/harness/doom_harness.cpp"

# Source Emscripten environment if em++ is not already in PATH.
if ! command -v em++ >/dev/null 2>&1; then
  for candidate in "${EMSDK:-}" "${HOME}/.emsdk" "/home/vscode/.emsdk" "/opt/emsdk"; do
    if [[ -n "${candidate}" && -f "${candidate}/emsdk_env.sh" ]]; then
      # shellcheck disable=SC1091
      source "${candidate}/emsdk_env.sh" >/dev/null
      break
    fi
  done
fi

if ! command -v em++ >/dev/null 2>&1; then
  echo "error: em++ not found in PATH. Install emsdk or set EMSDK." >&2
  exit 1
fi
if ! command -v verilator >/dev/null 2>&1; then
  echo "error: verilator not found in PATH." >&2
  exit 1
fi
if [[ ! -x "${NEO_BIN}" ]]; then
  echo "Building neo CLI (release)..."
  cargo build --release --manifest-path "${REPO_ROOT}/Cargo.toml" --bin neo
fi

# Ensure doom.bin and freedoom_demo.wad exist.
if [[ ! -f "${SCRIPT_DIR}/build/doom.bin" ]]; then
  echo "Building RV32IM doom.bin..."
  "${SCRIPT_DIR}/build-doom.sh"
fi
if [[ ! -f "${SCRIPT_DIR}/freedoom_demo.wad" ]]; then
  FREEDOOM_SRC="${FREEDOOM1_WAD:-}"
  if [[ -z "${FREEDOOM_SRC}" ]]; then
    for candidate in \
      "${HOME}/.cache/freedoom/freedoom-0.13.0/freedoom1.wad" \
      "/usr/share/games/doom/freedoom1.wad" \
      "/usr/share/doom/freedoom1.wad"; do
      if [[ -f "${candidate}" ]]; then
        FREEDOOM_SRC="${candidate}"
        break
      fi
    done
  fi
  if [[ -z "${FREEDOOM_SRC}" ]]; then
    echo "Downloading Freedoom 0.13.0 WAD..."
    mkdir -p "${HOME}/.cache/freedoom"
    curl -fsSL -o "${HOME}/.cache/freedoom/freedoom-0.13.0.zip" \
      "https://github.com/freedoom/freedoom/releases/download/v0.13.0/freedoom-0.13.0.zip"
    python3 -c '
import zipfile, os
base = os.path.expanduser("~/.cache/freedoom")
with zipfile.ZipFile(os.path.join(base, "freedoom-0.13.0.zip")) as z:
    z.extract("freedoom-0.13.0/freedoom1.wad", base)
'
    FREEDOOM_SRC="${HOME}/.cache/freedoom/freedoom-0.13.0/freedoom1.wad"
  fi
  echo "Generating compact freedoom_demo.wad from ${FREEDOOM_SRC}..."
  python3 "${SCRIPT_DIR}/shrink_wad.py" --src "${FREEDOOM_SRC}" --dst "${SCRIPT_DIR}/freedoom_demo.wad"
fi

rm -rf "${BUILD_DIR}"
mkdir -p "${BUILD_DIR}/neo" "${BUILD_DIR}/verilator" "${OUT_DIR}"

EXPORTED_FUNCS='["_malloc","_free","_doom_get_rom_buf","_doom_get_wad_buf","_doom_init","_doom_step","_doom_get_fb_ptr","_doom_push_key","_doom_get_cycles","_doom_get_retired","_doom_get_frames","_doom_get_redirects","_doom_get_dual_issues","_doom_get_ooo_issues","_doom_get_pc","_doom_read_uart","_doom_set_cycles_per_ms"]'

EM_COMMON_FLAGS=(
  -O3
  -std=c++20
  -DNDEBUG
  -DDOOM_WASM
  -fno-exceptions
  -sMODULARIZE=1
  -sEXPORT_ES6=1
  -sENVIRONMENT=web,worker,node
  -sALLOW_MEMORY_GROWTH=1
  -sINITIAL_MEMORY=134217728
  -sMAXIMUM_MEMORY=536870912
  -sSTACK_SIZE=2097152
  -sINVOKE_RUN=0
  -sEXIT_RUNTIME=0
  -sEXPORTED_FUNCTIONS="${EXPORTED_FUNCS}"
  -sEXPORTED_RUNTIME_METHODS='["HEAPU8"]'
)

echo "1/4 Generating neo-sim C++20 model (Top.sim.hpp)..."
"${NEO_BIN}" build "${CPU_DIR}" --deny-warnings --format sim --out "${BUILD_DIR}/neo/Top.sim.hpp"

echo "2/4 Compiling doom_neo_sim.wasm with Emscripten..."
em++ "${EM_COMMON_FLAGS[@]}" \
  -I"${BUILD_DIR}/neo" \
  "${HARNESS_CPP}" \
  -o "${OUT_DIR}/doom_neo_sim.mjs"

echo "3/4 Generating SystemVerilog & Verilating Top.sv..."
"${NEO_BIN}" build "${CPU_DIR}" --deny-warnings --format sv --out "${BUILD_DIR}/verilator/Top.sv"
verilator --cc -O3 --x-initial 0 --x-assign 0 --threads 1 \
  -Wno-DECLFILENAME --top-module Top \
  --Mdir "${BUILD_DIR}/verilator/obj_dir" \
  "${BUILD_DIR}/verilator/Top.sv"

VERILATOR_ROOT="$(verilator --getenv VERILATOR_ROOT)"
VOBJ="${BUILD_DIR}/verilator/obj_dir"

# Collect all Verilated C++ sources (VTop__ALL.cpp includes all split units) + verilated runtime.
VSRCS=("${VERILATOR_ROOT}/include/verilated.cpp" "${VERILATOR_ROOT}/include/verilated_threads.cpp")
if [[ -f "${VOBJ}/VTop__ALL.cpp" ]]; then
  VSRCS+=("${VOBJ}/VTop__ALL.cpp")
else
  # Fallback: compile every generated VTop*.cpp
  while IFS= read -r f; do
    VSRCS+=("$f")
  done < <(find "${VOBJ}" -maxdepth 1 -name 'VTop*.cpp' | sort)
fi

echo "4/4 Compiling doom_verilator.wasm with Emscripten..."
em++ "${EM_COMMON_FLAGS[@]}" \
  -DSIM_VERILATOR \
  -DVL_NO_LEGACY \
  -DVL_IGNORE_UNKNOWN_ARCH \
  -include type_traits \
  -I"${VOBJ}" \
  -I"${VERILATOR_ROOT}/include" \
  -I"${VERILATOR_ROOT}/include/vltstd" \
  "${VSRCS[@]}" \
  "${HARNESS_CPP}" \
  -o "${OUT_DIR}/doom_verilator.mjs"

cp "${SCRIPT_DIR}/build/doom.bin" "${OUT_DIR}/doom.bin"
cp "${SCRIPT_DIR}/freedoom_demo.wad" "${OUT_DIR}/freedoom_demo.wad"

echo ""
echo "Built RV32IM Doom WASM demo bundle in ${OUT_DIR}:"
ls -lh "${OUT_DIR}/doom_neo_sim.mjs" "${OUT_DIR}/doom_neo_sim.wasm" \
       "${OUT_DIR}/doom_verilator.mjs" "${OUT_DIR}/doom_verilator.wasm" \
       "${OUT_DIR}/doom.bin" "${OUT_DIR}/freedoom_demo.wad"
