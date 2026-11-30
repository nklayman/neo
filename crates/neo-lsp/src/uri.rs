use std::path::{Path, PathBuf};

use neo_workspace::normalize_lexical_path;

/// Converts a `file://` URI into a local [`PathBuf`], safely percent-decoding UTF-8 bytes
/// and handling POSIX, Windows drive (`file:///C:/...`), and UNC (`file://server/share/...`) forms.
pub fn uri_to_path(uri: &str) -> Option<PathBuf> {
    let bytes = uri.as_bytes();
    if bytes.len() < 7 || !bytes[..7].eq_ignore_ascii_case(b"file://") {
        return None;
    }
    let rest = &bytes[7..];

    // Strip optional query/fragment per RFC 8089.
    let path_end = rest
        .iter()
        .position(|&b| b == b'?' || b == b'#')
        .unwrap_or(rest.len());
    let path_bytes = &rest[..path_end];
    if path_bytes.is_empty() {
        return None;
    }

    // Handle `file:///path`, `file://localhost/path`, and UNC `file://server/share/path`.
    let (is_unc, raw_path_bytes) = if path_bytes.starts_with(b"/") {
        (false, path_bytes)
    } else if path_bytes.len() >= 10
        && path_bytes[..9].eq_ignore_ascii_case(b"localhost")
        && path_bytes[9] == b'/'
    {
        (false, &path_bytes[9..])
    } else {
        (true, path_bytes)
    };

    let decoded_bytes = percent_decode_bytes(raw_path_bytes);
    let mut decoded = String::from_utf8(decoded_bytes).ok()?;

    if is_unc {
        decoded.insert_str(0, "//");
        return Some(PathBuf::from(decoded));
    }

    // Strip leading `/` before a Windows drive letter (`/C:/foo` or `/c:/foo` -> `C:/foo`).
    if has_leading_slash_windows_drive(decoded.as_bytes()) {
        decoded.remove(0);
    }

    Some(PathBuf::from(decoded))
}

/// Maps an LSP document URI (`file://...` or `untitled:...`) to a workspace path.
/// Virtual `untitled:` URIs map deterministically under `/__neo_untitled__/` so overlays
/// and checking work seamlessly for unsaved editor buffers.
pub(crate) fn lsp_uri_to_path(uri: &str) -> Option<PathBuf> {
    if let Some(p) = uri_to_path(uri) {
        return Some(p);
    }
    let bytes = uri.as_bytes();
    if bytes.len() >= 9 && bytes[..9].eq_ignore_ascii_case(b"untitled:") {
        let rest = &uri[9..];
        let name = rest.trim_start_matches('/');
        let safe = if name.is_empty() { "Untitled" } else { name };
        return Some(PathBuf::from(format!("/__neo_untitled__/{safe}")));
    }
    None
}

/// Converts a filesystem [`Path`] into a percent-encoded `file://` URI.
pub fn path_to_uri(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let normalized_raw = raw.replace('\\', "/");

    if is_windows_drive_path(normalized_raw.as_bytes()) {
        let bytes = normalized_raw.as_bytes();
        let mut out = String::from("file:///");
        out.push(bytes[0] as char);
        out.push(':');
        append_percent_encoded_path(&mut out, &bytes[2..]);
        return out;
    }

    if let Some(unc_rest) = normalized_raw.strip_prefix("//") {
        let mut out = String::from("file://");
        append_percent_encoded_path(&mut out, unc_rest.as_bytes());
        return out;
    }

    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else if let Ok(cwd) = std::env::current_dir() {
        normalize_lexical_path(&cwd.join(path))
    } else {
        normalize_lexical_path(path)
    };

    let abs_str = abs.to_string_lossy().replace('\\', "/");
    let bytes = abs_str.as_bytes();

    if is_windows_drive_path(bytes) {
        let mut out = String::from("file:///");
        out.push(bytes[0] as char);
        out.push(':');
        append_percent_encoded_path(&mut out, &bytes[2..]);
        return out;
    }

    let mut out = String::from("file://");
    if !bytes.starts_with(b"/") {
        out.push('/');
    }
    append_percent_encoded_path(&mut out, bytes);
    out
}

fn has_leading_slash_windows_drive(bytes: &[u8]) -> bool {
    bytes.len() >= 3
        && bytes[0] == b'/'
        && bytes[1].is_ascii_alphabetic()
        && bytes[2] == b':'
        && (bytes.len() == 3 || bytes[3] == b'/' || bytes[3] == b'\\')
}

fn is_windows_drive_path(bytes: &[u8]) -> bool {
    bytes.len() >= 2
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes.len() == 2 || bytes[2] == b'/' || bytes[2] == b'\\')
}

fn append_percent_encoded_path(out: &mut String, bytes: &[u8]) {
    for &b in bytes {
        if is_uri_path_unreserved(b) {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(hex_upper(b >> 4));
            out.push(hex_upper(b & 0x0f));
        }
    }
}

fn is_uri_path_unreserved(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~' | b'/')
}

fn hex_upper(nibble: u8) -> char {
    match nibble {
        0..=9 => (b'0' + nibble) as char,
        10..=15 => (b'A' + (nibble - 10)) as char,
        _ => '0',
    }
}

fn from_hex(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn percent_decode_bytes(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (from_hex(bytes[i + 1]), from_hex(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}
