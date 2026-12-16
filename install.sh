#!/bin/sh
set -eu

# Installer for the Neo HDL compiler and LSP CLI (`neo`).
# Downloads a prebuilt release binary, verifies its SHA-256 checksum,
# installs it to $HOME/.neo/bin (or --install-dir), and configures auto-update.

usage() {
    cat <<'EOF'
Install the Neo HDL compiler and language server (`neo`).

Usage:
  install.sh [OPTIONS]

Options:
  --version <TAG>       Install a specific release version/tag (default: latest)
  --install-dir <DIR>   Installation directory for `neo` (default: ~/.neo/bin)
  --state-dir <DIR>     State directory for update config (default: ~/.neo)
  --no-modify-path      Do not modify shell profile files to add `neo` to PATH
  --no-auto-update      Disable automatic background updates after install
  -h, --help            Print this help message

Environment variables:
  NEO_VERSION           Same as --version
  NEO_INSTALL_DIR       Same as --install-dir
  NEO_STATE_DIR         Same as --state-dir
  NEO_NO_MODIFY_PATH    Set to 1 to skip updating shell profiles
  NEO_NO_AUTO_UPDATE    Set to 1 to disable automatic updates
  NEO_REPO              Override GitHub repository (default: nklayman/neo)
  NEO_RELEASE_BASE_URL  Override base URL for release assets and checksums.txt
EOF
}

say() {
    printf '%s\n' "$*"
}

warn() {
    printf 'warning: %s\n' "$*" >&2
}

die() {
    printf 'error: %s\n' "$*" >&2
    exit 1
}

to_lower() {
    printf '%s' "$1" | tr '[:upper:]' '[:lower:]'
}

is_truthy() {
    case "$(to_lower "${1:-}")" in
        1|true|yes|on) return 0 ;;
        *) return 1 ;;
    esac
}

normalize_tag() {
    case "$1" in
        v*) printf '%s' "$1" ;;
        V*) printf 'v%s' "${1#?}" ;;
        *) printf 'v%s' "$1" ;;
    esac
}

download_file() {
    src_url="$1"
    dest_path="$2"

    case "$src_url" in
        file://localhost/*)
            local_src="/${src_url#file://localhost/}"
            cp "$local_src" "$dest_path" || die "failed to copy local file: $local_src"
            return 0
            ;;
        file://*)
            local_src="${src_url#file://}"
            cp "$local_src" "$dest_path" || die "failed to copy local file: $local_src"
            return 0
            ;;
    esac

    if command -v curl >/dev/null 2>&1; then
        curl -fsSL --retry 3 --retry-delay 2 "$src_url" -o "$dest_path" \
            || die "failed to download $src_url"
    elif command -v wget >/dev/null 2>&1; then
        wget -qO "$dest_path" "$src_url" \
            || die "failed to download $src_url"
    else
        die "curl or wget is required to download Neo"
    fi
}

compute_sha256() {
    target_file="$1"
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$target_file" | awk '{print $1}'
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 256 "$target_file" | awk '{print $1}'
    elif command -v openssl >/dev/null 2>&1; then
        openssl dgst -sha256 "$target_file" | awk '{print $NF}'
    else
        die "sha256sum, shasum, or openssl is required to verify download checksums"
    fi
}

detect_target() {
    os_name="$(uname -s)"
    arch_name="$(uname -m)"

    case "$os_name" in
        Linux)
            if ldd --version 2>&1 | grep -qi 'musl'; then
                warn "musl libc detected; prebuilt Linux binaries target glibc and may require glibc compatibility (gcompat)"
            fi
            case "$arch_name" in
                x86_64|amd64)
                    TARGET="x86_64-unknown-linux-gnu"
                    EXT="tar.gz"
                    BIN_NAME="neo"
                    ;;
                aarch64|arm64)
                    TARGET="aarch64-unknown-linux-gnu"
                    EXT="tar.gz"
                    BIN_NAME="neo"
                    ;;
                *)
                    die "unsupported Linux architecture: $arch_name"
                    ;;
            esac
            ;;
        Darwin)
            case "$arch_name" in
                arm64|aarch64)
                    TARGET="aarch64-apple-darwin"
                    ;;
                x86_64)
                    # Prefer native arm64 binary when running under Rosetta on Apple Silicon.
                    if [ "$(sysctl -n hw.optional.arm64 2>/dev/null || echo 0)" = "1" ]; then
                        TARGET="aarch64-apple-darwin"
                    else
                        TARGET="x86_64-apple-darwin"
                    fi
                    ;;
                *)
                    die "unsupported macOS architecture: $arch_name"
                    ;;
            esac
            EXT="tar.gz"
            BIN_NAME="neo"
            ;;
        MINGW*|MSYS*|CYGWIN*)
            case "$arch_name" in
                aarch64|arm64)
                    TARGET="aarch64-pc-windows-msvc"
                    ;;
                x86_64|amd64)
                    win_arch="$(to_lower "${PROCESSOR_ARCHITEW6432:-${PROCESSOR_ARCHITECTURE:-}}")"
                    if [ "$win_arch" = "arm64" ]; then
                        TARGET="aarch64-pc-windows-msvc"
                    else
                        TARGET="x86_64-pc-windows-msvc"
                    fi
                    ;;
                *)
                    die "unsupported Windows architecture: $arch_name"
                    ;;
            esac
            EXT="zip"
            BIN_NAME="neo.exe"
            ;;
        *)
            die "unsupported operating system: $os_name (build from source with Cargo)"
            ;;
    esac
}

add_to_path_if_needed() {
    install_dir="$1"
    no_modify="$2"
    PATH_UPDATED_PROFILE=""

    case ":$PATH:" in
        *":$install_dir:"*) return 0 ;;
    esac

    if [ "$no_modify" = "1" ]; then
        return 0
    fi

    if [ -z "${HOME:-}" ]; then
        return 0
    fi

    # Keep $HOME symbolic in profile lines when installing under ~/.neo/bin.
    default_install_dir="${HOME}/.neo/bin"
    if [ "$install_dir" = "$default_install_dir" ]; then
        posix_entry='$HOME/.neo/bin'
    else
        posix_entry="$install_dir"
    fi

    shell_name="$(basename "${SHELL:-sh}")"
    case "$shell_name" in
        fish)
            profile_file="${HOME}/.config/fish/config.fish"
            profile_dir="$(dirname "$profile_file")"
            mkdir -p "$profile_dir"
            if [ ! -f "$profile_file" ] || ! grep -Fq "$posix_entry" "$profile_file"; then
                printf '\n# Added by neo installer\nfish_add_path -m "%s"\n' "$posix_entry" >> "$profile_file"
                PATH_UPDATED_PROFILE="$profile_file"
            fi
            return 0
            ;;
        zsh)
            profile_file="${HOME}/.zshrc"
            ;;
        bash)
            if [ "$(uname -s)" = "Darwin" ] && [ ! -f "${HOME}/.bashrc" ]; then
                profile_file="${HOME}/.bash_profile"
            else
                profile_file="${HOME}/.bashrc"
            fi
            ;;
        *)
            if [ -f "${HOME}/.profile" ]; then
                profile_file="${HOME}/.profile"
            elif [ -f "${HOME}/.bashrc" ]; then
                profile_file="${HOME}/.bashrc"
            elif [ -f "${HOME}/.zshrc" ]; then
                profile_file="${HOME}/.zshrc"
            else
                profile_file="${HOME}/.profile"
            fi
            ;;
    esac

    profile_dir="$(dirname "$profile_file")"
    mkdir -p "$profile_dir"
    if [ ! -f "$profile_file" ] || ! grep -Fq "$posix_entry" "$profile_file"; then
        printf '\n# Added by neo installer\nexport PATH="%s:$PATH"\n' "$posix_entry" >> "$profile_file"
        PATH_UPDATED_PROFILE="$profile_file"
    fi
}

main() {
    VERSION="${NEO_VERSION:-latest}"
    DEFAULT_INSTALL_DIR=""
    DEFAULT_STATE_DIR=""
    if [ -n "${HOME:-}" ]; then
        DEFAULT_INSTALL_DIR="${HOME}/.neo/bin"
        DEFAULT_STATE_DIR="${HOME}/.neo"
    fi
    INSTALL_DIR="${NEO_INSTALL_DIR:-$DEFAULT_INSTALL_DIR}"
    STATE_DIR="${NEO_STATE_DIR:-$DEFAULT_STATE_DIR}"
    NO_MODIFY_PATH=0
    NO_AUTO_UPDATE=0
    REPO="${NEO_REPO:-nklayman/neo}"
    RELEASE_BASE_URL="${NEO_RELEASE_BASE_URL:-}"

    if is_truthy "${NEO_NO_MODIFY_PATH:-}"; then
        NO_MODIFY_PATH=1
    fi
    if is_truthy "${NEO_NO_AUTO_UPDATE:-}"; then
        NO_AUTO_UPDATE=1
    fi

    while [ "$#" -gt 0 ]; do
        case "$1" in
            --version)
                [ "$#" -ge 2 ] || die "--version requires a value"
                VERSION="$2"
                shift 2
                ;;
            --version=*)
                VERSION="${1#*=}"
                shift
                ;;
            --install-dir)
                [ "$#" -ge 2 ] || die "--install-dir requires a value"
                INSTALL_DIR="$2"
                shift 2
                ;;
            --install-dir=*)
                INSTALL_DIR="${1#*=}"
                shift
                ;;
            --state-dir)
                [ "$#" -ge 2 ] || die "--state-dir requires a value"
                STATE_DIR="$2"
                shift 2
                ;;
            --state-dir=*)
                STATE_DIR="${1#*=}"
                shift
                ;;
            --no-modify-path)
                NO_MODIFY_PATH=1
                shift
                ;;
            --no-auto-update)
                NO_AUTO_UPDATE=1
                shift
                ;;
            -h|--help)
                usage
                exit 0
                ;;
            *)
                die "unknown option: $1 (run with --help for usage)"
                ;;
        esac
    done

    [ -n "$INSTALL_DIR" ] || die "cannot determine install directory (set HOME or --install-dir)"
    [ -n "$STATE_DIR" ] || die "cannot determine state directory (set HOME or --state-dir)"
    if [ "$INSTALL_DIR" != "/" ]; then
        INSTALL_DIR="${INSTALL_DIR%/}"
    fi
    if [ "$STATE_DIR" != "/" ]; then
        STATE_DIR="${STATE_DIR%/}"
    fi

    detect_target

    TMP_DIR="$(mktemp -d 2>/dev/null || mktemp -d -t 'neo-install')"
    cleanup() {
        rm -rf "$TMP_DIR"
    }
    trap cleanup EXIT INT TERM

    RELEASE_BASE_URL="${RELEASE_BASE_URL%/}"
    if [ -n "$RELEASE_BASE_URL" ]; then
        CHECKSUMS_URL="${RELEASE_BASE_URL}/checksums.txt"
    elif [ "$VERSION" = "latest" ]; then
        CHECKSUMS_URL="https://github.com/${REPO}/releases/latest/download/checksums.txt"
    else
        TAG="$(normalize_tag "$VERSION")"
        CHECKSUMS_URL="https://github.com/${REPO}/releases/download/${TAG}/checksums.txt"
    fi

    CHECKSUMS_FILE="${TMP_DIR}/checksums.txt"
    say "Downloading Neo release metadata for ${TARGET}..."
    download_file "$CHECKSUMS_URL" "$CHECKSUMS_FILE"

    MATCH_LINE="$(awk -v suffix="-${TARGET}.${EXT}" '
        { sub(/\r$/, "") }
        NF >= 2 {
            f = $2
            sub(/^\*/, "", f)
            sub(/^.*\//, "", f)
            n = length(f)
            m = length(suffix)
            if (n > m && substr(f, n - m + 1) == suffix) {
                print $1 " " f
                exit
            }
        }
    ' "$CHECKSUMS_FILE")"

    [ -n "$MATCH_LINE" ] || die "no release artifact found for target ${TARGET} in checksums.txt"

    EXPECTED_SHA="$(printf '%s' "$MATCH_LINE" | awk '{print $1}')"
    ASSET_NAME="$(printf '%s' "$MATCH_LINE" | awk '{print $2}')"
    [ -n "$EXPECTED_SHA" ] && [ -n "$ASSET_NAME" ] || die "malformed checksums.txt entry"

    if [ -n "$RELEASE_BASE_URL" ]; then
        ASSET_URL="${RELEASE_BASE_URL}/${ASSET_NAME}"
    elif [ "$VERSION" = "latest" ]; then
        ASSET_URL="https://github.com/${REPO}/releases/latest/download/${ASSET_NAME}"
    else
        TAG="$(normalize_tag "$VERSION")"
        ASSET_URL="https://github.com/${REPO}/releases/download/${TAG}/${ASSET_NAME}"
    fi

    ARCHIVE_PATH="${TMP_DIR}/${ASSET_NAME}"
    say "Downloading ${ASSET_NAME}..."
    download_file "$ASSET_URL" "$ARCHIVE_PATH"

    ACTUAL_SHA="$(compute_sha256 "$ARCHIVE_PATH")"
    if [ "$(to_lower "$ACTUAL_SHA")" != "$(to_lower "$EXPECTED_SHA")" ]; then
        die "SHA-256 checksum mismatch for ${ASSET_NAME} (expected ${EXPECTED_SHA}, got ${ACTUAL_SHA})"
    fi

    EXTRACT_DIR="${TMP_DIR}/extract"
    mkdir -p "$EXTRACT_DIR"
    if [ "$EXT" = "zip" ]; then
        if command -v unzip >/dev/null 2>&1; then
            unzip -q -o "$ARCHIVE_PATH" -d "$EXTRACT_DIR" || die "failed to extract ${ASSET_NAME}"
        else
            tar -xf "$ARCHIVE_PATH" -C "$EXTRACT_DIR" || die "failed to extract ${ASSET_NAME}"
        fi
    else
        tar -xzf "$ARCHIVE_PATH" -C "$EXTRACT_DIR" || die "failed to extract ${ASSET_NAME}"
    fi

    STAGED_BIN=""
    if [ -f "${EXTRACT_DIR}/${BIN_NAME}" ]; then
        STAGED_BIN="${EXTRACT_DIR}/${BIN_NAME}"
    else
        for candidate in "${EXTRACT_DIR}"/*/"${BIN_NAME}"; do
            if [ -f "$candidate" ]; then
                STAGED_BIN="$candidate"
                break
            fi
        done
    fi
    [ -n "$STAGED_BIN" ] || die "archive ${ASSET_NAME} did not contain ${BIN_NAME}"

    mkdir -p "$INSTALL_DIR"
    TMP_INSTALL="${INSTALL_DIR}/.${BIN_NAME}.tmp.$$"
    DEST_BIN="${INSTALL_DIR}/${BIN_NAME}"
    cp "$STAGED_BIN" "$TMP_INSTALL"
    chmod 755 "$TMP_INSTALL"
    mv -f "$TMP_INSTALL" "$DEST_BIN"

    mkdir -p "$STATE_DIR"
    NOW_EPOCH="$(date +%s 2>/dev/null || echo 0)"
    if [ "$NO_AUTO_UPDATE" = "1" ]; then
        AUTO_UPDATE_JSON="false"
    else
        AUTO_UPDATE_JSON="true"
    fi
    TMP_STATE="${STATE_DIR}/.update-state.tmp.$$"
    printf '{\n  "auto_update": %s,\n  "last_check_epoch": %s\n}\n' \
        "$AUTO_UPDATE_JSON" "$NOW_EPOCH" > "$TMP_STATE"
    mv -f "$TMP_STATE" "${STATE_DIR}/update-state.json"

    add_to_path_if_needed "$INSTALL_DIR" "$NO_MODIFY_PATH"

    INSTALLED_VER="$("$DEST_BIN" --version 2>/dev/null || true)"
    say ""
    say "Installed ${INSTALLED_VER:-neo} to ${DEST_BIN}"
    if [ "$NO_AUTO_UPDATE" = "1" ]; then
        say "Automatic updates: disabled (enable later with 'neo update --auto on')"
    else
        say "Automatic updates: enabled (manage with 'neo update --auto on|off' or 'neo update')"
    fi

    case ":$PATH:" in
        *":$INSTALL_DIR:"*) ;;
        *)
            if [ -n "$PATH_UPDATED_PROFILE" ]; then
                say "Added ${INSTALL_DIR} to PATH in ${PATH_UPDATED_PROFILE}."
                say "Restart your shell or run: export PATH=\"${INSTALL_DIR}:\$PATH\""
            else
                say "Add ${INSTALL_DIR} to your PATH to run 'neo' directly:"
                say "  export PATH=\"${INSTALL_DIR}:\$PATH\""
            fi
            ;;
    esac
}

main "$@"
