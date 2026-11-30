#!/usr/bin/env bash
set -euo pipefail

# Build Z3 as a single-threaded static library (libz3.a) for wasm32-unknown-emscripten.
#
# Environment variables:
#   Z3_VERSION     Z3 release tag version to build (default: 5.4.1, matching z3-sys 0.14.2)
#   OUT_DIR        Output directory for libz3.a (default: <repo>/target/wasm-z3)
#   EMSDK          Path to emsdk installation (checked if emcmake is not in PATH)
#   JOBS           Parallel build jobs (default: nproc / sysctl hw.ncpu / 4)
#   KEEP_Z3_BUILD  Set to 1 to retain intermediate src/build directories after build

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"

Z3_VERSION="${Z3_VERSION:-5.4.1}"
OUT_DIR="${OUT_DIR:-${REPO_ROOT}/target/wasm-z3}"
KEEP_Z3_BUILD="${KEEP_Z3_BUILD:-0}"

if [[ -z "${JOBS:-}" ]]; then
    if command -v nproc >/dev/null 2>&1; then
        JOBS="$(nproc)"
    elif command -v sysctl >/dev/null 2>&1; then
        JOBS="$(sysctl -n hw.ncpu 2>/dev/null || echo 4)"
    else
        JOBS=4
    fi
fi

# Fast cache hit: exit immediately if matching libz3.a already exists.
if [[ -f "${OUT_DIR}/libz3.a" && -f "${OUT_DIR}/.version" ]]; then
    INSTALLED_VERSION="$(tr -d '[:space:]' < "${OUT_DIR}/.version")"
    if [[ "${INSTALLED_VERSION}" == "${Z3_VERSION}" ]]; then
        echo "Using cached Z3 ${Z3_VERSION} at ${OUT_DIR}/libz3.a"
        exit 0
    fi
fi

# Locate and activate Emscripten if emcmake is not already in PATH.
if ! command -v emcmake >/dev/null 2>&1; then
    EMSDK_CANDIDATES=()
    if [[ -n "${EMSDK:-}" ]]; then
        EMSDK_CANDIDATES+=("${EMSDK}")
    fi
    EMSDK_CANDIDATES+=("/home/vscode/.emsdk" "${HOME}/.emsdk")

    FOUND_EMSDK=""
    for candidate in "${EMSDK_CANDIDATES[@]}"; do
        if [[ -f "${candidate}/emsdk_env.sh" ]]; then
            FOUND_EMSDK="${candidate}"
            break
        fi
    done

    if [[ -z "${FOUND_EMSDK}" ]]; then
        echo "error: emcmake not found in PATH and emsdk_env.sh not found in EMSDK or ~/.emsdk" >&2
        exit 1
    fi

    echo "Activating Emscripten from ${FOUND_EMSDK}..."
    EMSDK_QUIET=1 source "${FOUND_EMSDK}/emsdk_env.sh"
fi

if ! command -v emcmake >/dev/null 2>&1; then
    echo "error: emcmake is still not available after sourcing emsdk_env.sh" >&2
    exit 1
fi

echo "Building Z3 ${Z3_VERSION} for wasm32-unknown-emscripten..."
echo "  emcc:    $(emcc --version | head -n 1)"
echo "  cmake:   $(cmake --version | head -n 1)"
echo "  out_dir: ${OUT_DIR}"
echo "  jobs:    ${JOBS}"

mkdir -p "${OUT_DIR}"
SRC_DIR="${OUT_DIR}/src"
BUILD_DIR="${OUT_DIR}/build"
TARBALL="${OUT_DIR}/z3-${Z3_VERSION}.tar.gz"
TARBALL_URL="https://github.com/Z3Prover/z3/archive/refs/tags/z3-${Z3_VERSION}.tar.gz"

# Start from a clean source/build directory to avoid stale CMake cache across versions.
rm -rf "${SRC_DIR}" "${BUILD_DIR}" "${TARBALL}"
mkdir -p "${SRC_DIR}" "${BUILD_DIR}"

echo "Downloading ${TARBALL_URL}..."
curl -fsSL --retry 3 --retry-delay 2 "${TARBALL_URL}" -o "${TARBALL}"

echo "Extracting Z3 ${Z3_VERSION} source..."
tar -xzf "${TARBALL}" -C "${SRC_DIR}" --strip-components=1
rm -f "${TARBALL}"

CMAKE_GENERATOR_ARGS=()
if command -v ninja >/dev/null 2>&1; then
    CMAKE_GENERATOR_ARGS+=(-G Ninja)
fi

echo "Configuring Z3 with emcmake cmake..."
emcmake cmake -S "${SRC_DIR}" -B "${BUILD_DIR}" \
    "${CMAKE_GENERATOR_ARGS[@]}" \
    -DCMAKE_BUILD_TYPE=Release \
    -DZ3_SINGLE_THREADED=ON \
    -DZ3_POLLING_TIMER=ON \
    -DZ3_BUILD_LIBZ3_SHARED=OFF \
    -DZ3_BUILD_EXECUTABLE=OFF \
    -DZ3_BUILD_TEST_EXECUTABLES=OFF \
    -DZ3_BUILD_PYTHON_BINDINGS=OFF \
    -DZ3_BUILD_DOTNET_BINDINGS=OFF \
    -DZ3_BUILD_JAVA_BINDINGS=OFF \
    -DZ3_INCLUDE_GIT_HASH=OFF \
    -DZ3_INCLUDE_GIT_DESCRIBE=OFF \
    -DCMAKE_CXX_FLAGS_RELEASE="-Os -DNDEBUG -fwasm-exceptions" \
    -DCMAKE_C_FLAGS_RELEASE="-Os -DNDEBUG"

echo "Compiling libz3 (target libz3, ${JOBS} parallel jobs)..."
cmake --build "${BUILD_DIR}" --target libz3 --parallel "${JOBS}"

BUILT_LIB="${BUILD_DIR}/libz3.a"
if [[ ! -f "${BUILT_LIB}" ]]; then
    echo "error: expected static library not found at ${BUILT_LIB}" >&2
    exit 1
fi

cp "${BUILT_LIB}" "${OUT_DIR}/libz3.a.tmp"
mv "${OUT_DIR}/libz3.a.tmp" "${OUT_DIR}/libz3.a"
printf '%s\n' "${Z3_VERSION}" > "${OUT_DIR}/.version"

if [[ "${KEEP_Z3_BUILD}" != "1" ]]; then
    echo "Cleaning up intermediate build directories..."
    rm -rf "${SRC_DIR}" "${BUILD_DIR}"
fi

echo "Successfully built Z3 ${Z3_VERSION} at ${OUT_DIR}/libz3.a ($(du -h "${OUT_DIR}/libz3.a" | cut -f1))"
