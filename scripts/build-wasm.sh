#!/usr/bin/env bash
# Builds the Neo compiler + LSP + real Z3 WebAssembly bundle (`neo_wasm.mjs` + `neo_wasm.wasm`)
# using `wasm32-unknown-emscripten` and copies it into `docs/public/wasm/`.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"

Z3_VERSION="${Z3_VERSION:-5.4.1}"
Z3_OUT_DIR="${Z3_OUT_DIR:-${REPO_ROOT}/target/wasm-z3}"
WASM_OUT_DIR="${WASM_OUT_DIR:-${REPO_ROOT}/docs/public/wasm}"

# Source Emscripten environment if emcc is not already in PATH.
if ! command -v emcc >/dev/null 2>&1; then
  for candidate in "${EMSDK:-}" "/home/vscode/.emsdk" "${HOME}/.emsdk" "/opt/emsdk"; do
    if [[ -n "${candidate}" && -f "${candidate}/emsdk_env.sh" ]]; then
      # shellcheck disable=SC1091
      source "${candidate}/emsdk_env.sh" >/dev/null
      break
    fi
  done
fi

if ! command -v emcc >/dev/null 2>&1; then
  echo "error: emcc not found in PATH. Install emsdk or set EMSDK." >&2
  exit 1
fi

# 1. Ensure single-threaded static libz3.a is built and cached.
Z3_VERSION="${Z3_VERSION}" OUT_DIR="${Z3_OUT_DIR}" "${SCRIPT_DIR}/build-wasm-z3.sh"

# 2. Build neo-wasm targeting wasm32-unknown-emscripten.
EXPORTED_FUNCS='["_malloc","_free","_neo_playground_create","_neo_playground_destroy","_neo_playground_lsp_message","_neo_playground_compile","_neo_playground_doc_catalog","_neo_playground_annotate_hovers","_neo_playground_free_string"]'
EXPORTED_RUNTIME='["UTF8ToString","stringToUTF8","lengthBytesUTF8"]'

# Note: Rust links `wasm32-unknown-emscripten` via `emcc`; `-sDEFAULT_TO_CXX` ensures
# Emscripten links libc++/libc++abi and C++ Wasm exception runtime needed by libz3.a.
EM_RUSTFLAGS=(
  "-C" "opt-level=s"
  "-C" "link-arg=-sDEFAULT_TO_CXX"
  "-C" "link-arg=-fwasm-exceptions"
  "-C" "link-arg=-sMODULARIZE=1"
  "-C" "link-arg=-sEXPORT_ES6=1"
  "-C" "link-arg=-sENVIRONMENT=web,worker,node"
  "-C" "link-arg=-sALLOW_MEMORY_GROWTH=1"
  "-C" "link-arg=-sINITIAL_MEMORY=33554432"
  "-C" "link-arg=-sSTACK_SIZE=8388608"
  "-C" "link-arg=-sINVOKE_RUN=0"
  "-C" "link-arg=-sEXIT_RUNTIME=0"
  "-C" "link-arg=-sEXPORTED_FUNCTIONS=${EXPORTED_FUNCS}"
  "-C" "link-arg=-sEXPORTED_RUNTIME_METHODS=${EXPORTED_RUNTIME}"
  "-C" "link-arg=-O2"
)

# Join EM_RUSTFLAGS with spaces for CARGO_TARGET_WASM32_UNKNOWN_EMSCRIPTEN_RUSTFLAGS
RUSTFLAGS_STR="${EM_RUSTFLAGS[*]}"

echo "Building neo-wasm for wasm32-unknown-emscripten..."
(
  cd "${REPO_ROOT}"
  Z3_LIBRARY_PATH_OVERRIDE="${Z3_OUT_DIR}" \
  Z3_SYS_Z3_VERSION="${Z3_VERSION}" \
  CXXSTDLIB="" \
  PKG_CONFIG_ALLOW_CROSS=1 \
  PKG_CONFIG_LIBDIR="" \
  PKG_CONFIG_PATH="" \
  CARGO_TARGET_WASM32_UNKNOWN_EMSCRIPTEN_RUSTFLAGS="${RUSTFLAGS_STR}" \
  cargo build \
    --target wasm32-unknown-emscripten \
    --release \
    -p neo-wasm \
    --features dyno \
    --bin neo_wasm
)

TARGET_DIR="${REPO_ROOT}/target/wasm32-unknown-emscripten/release"
JS_SRC="${TARGET_DIR}/neo_wasm.js"
WASM_SRC="${TARGET_DIR}/neo_wasm.wasm"

if [[ ! -f "${JS_SRC}" || ! -f "${WASM_SRC}" ]]; then
  echo "error: expected Emscripten outputs ${JS_SRC} and ${WASM_SRC} not found" >&2
  exit 1
fi

mkdir -p "${WASM_OUT_DIR}"
cp "${JS_SRC}" "${WASM_OUT_DIR}/neo_wasm.mjs"
cp "${WASM_SRC}" "${WASM_OUT_DIR}/neo_wasm.wasm"

# Patch Emscripten's self-reference inside neo_wasm.mjs if it references neo_wasm.wasm cleanly
WASM_BYTES=$(wc -c < "${WASM_OUT_DIR}/neo_wasm.wasm")
GZIP_BYTES=$(gzip -c "${WASM_OUT_DIR}/neo_wasm.wasm" | wc -c)
echo "Built Neo WASM bundle in ${WASM_OUT_DIR}:"
echo "  neo_wasm.mjs : $(wc -c < "${WASM_OUT_DIR}/neo_wasm.mjs") bytes"
echo "  neo_wasm.wasm: ${WASM_BYTES} bytes ($(awk "BEGIN {printf \"%.2f\", ${WASM_BYTES}/1048576}") MiB)"
echo "  gzipped wasm : ${GZIP_BYTES} bytes ($(awk "BEGIN {printf \"%.2f\", ${GZIP_BYTES}/1048576}") MiB)"
