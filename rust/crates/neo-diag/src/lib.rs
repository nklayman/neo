use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};

/// Opaque identifier for a source file in a [`SourceDb`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct FileId(pub u32);

/// Half-open UTF-8 byte span `[start, end)` within a single [`FileId`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Span {
    pub file: FileId,
    pub start: usize,
    pub end: usize,
}

impl Span {
    pub const fn new(file: FileId, start: usize, end: usize) -> Self {
        Self { file, start, end }
    }

    pub const fn point(file: FileId, offset: usize) -> Self {
        Self {
            file,
            start: offset,
            end: offset,
        }
    }

    /// Merge two spans in the same file into the minimal enclosing span.
    pub fn merge(self, other: Span) -> Span {
        debug_assert_eq!(self.file, other.file, "cannot merge spans from different files");
        Span {
            file: self.file,
            start: self.start.min(other.start),
            end: self.end.max(other.end),
        }
    }

    pub const fn len(self) -> usize {
        self.end.saturating_sub(self.start)
    }

    pub const fn is_empty(self) -> bool {
        self.start >= self.end
    }
}

/// 0-based line and UTF-8 byte column (plus UTF-16 column helper for LSP).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LineCol {
    pub line: usize,
    pub col: usize,
    pub utf16_col: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Severity {
    Error,
    Warning,
    Info,
    Hint,
}

impl Severity {
    pub const fn is_error(self) -> bool {
        matches!(self, Severity::Error)
    }

    pub const fn label(self) -> &'static str {
        match self {
            Severity::Error => "error",
            Severity::Warning => "warning",
            Severity::Info => "info",
            Severity::Hint => "hint",
        }
    }

    /// LSP DiagnosticSeverity integer value (1 = Error, 2 = Warning, 3 = Info, 4 = Hint).
    pub const fn lsp_code(self) -> u32 {
        match self {
            Severity::Error => 1,
            Severity::Warning => 2,
            Severity::Info => 3,
            Severity::Hint => 4,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RelatedLocation {
    pub span: Span,
    pub message: String,
}

impl RelatedLocation {
    pub fn new(span: Span, message: impl Into<String>) -> Self {
        Self {
            span,
            message: message.into(),
        }
    }
}

/// Unified diagnostic across lexing, parsing, imports, symbolic checking, and elaboration.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Diagnostic {
    pub code: &'static str,
    pub severity: Severity,
    pub message: String,
    pub span: Span,
    pub related: Vec<RelatedLocation>,
}

impl Diagnostic {
    pub fn error(code: &'static str, span: Span, message: impl Into<String>) -> Self {
        Self {
            code,
            severity: Severity::Error,
            message: message.into(),
            span,
            related: Vec::new(),
        }
    }

    pub fn warning(code: &'static str, span: Span, message: impl Into<String>) -> Self {
        Self {
            code,
            severity: Severity::Warning,
            message: message.into(),
            span,
            related: Vec::new(),
        }
    }

    pub fn info(code: &'static str, span: Span, message: impl Into<String>) -> Self {
        Self {
            code,
            severity: Severity::Info,
            message: message.into(),
            span,
            related: Vec::new(),
        }
    }

    pub fn with_related(mut self, span: Span, message: impl Into<String>) -> Self {
        self.related.push(RelatedLocation::new(span, message));
        self
    }

    pub fn has_errors(diagnostics: &[Diagnostic]) -> bool {
        diagnostics.iter().any(|d| d.severity.is_error())
    }
}

/// Stored source text with precomputed line-start offsets.
#[derive(Debug, Clone)]
pub struct SourceFile {
    pub id: FileId,
    pub name: String,
    pub path: Option<PathBuf>,
    pub text: String,
    line_starts: Vec<usize>,
}

impl SourceFile {
    pub fn new(id: FileId, name: impl Into<String>, path: Option<PathBuf>, text: String) -> Self {
        let mut line_starts = vec![0];
        for (idx, b) in text.bytes().enumerate() {
            if b == b'\n' {
                line_starts.push(idx + 1);
            }
        }
        Self {
            id,
            name: name.into(),
            path,
            text,
            line_starts,
        }
    }

    pub fn line_count(&self) -> usize {
        self.line_starts.len()
    }

    pub fn line_col(&self, offset: usize) -> LineCol {
        let clamped = offset.min(self.text.len());
        let line = match self.line_starts.binary_search(&clamped) {
            Ok(i) => i,
            Err(i) => i.saturating_sub(1),
        };
        let line_start = self.line_starts[line];
        // Snap safely to a char boundary if needed.
        let mut safe_end = clamped;
        while safe_end > line_start && !self.text.is_char_boundary(safe_end) {
            safe_end -= 1;
        }
        let prefix = &self.text[line_start..safe_end];
        let col = prefix.chars().count();
        let utf16_col = prefix.encode_utf16().count();
        LineCol {
            line,
            col,
            utf16_col,
        }
    }

    /// Convert a 0-based (line, utf16_col) LSP position back into a UTF-8 byte offset.
    pub fn offset_from_utf16(&self, line: usize, utf16_col: usize) -> usize {
        let Some(&line_start) = self.line_starts.get(line) else {
            return self.text.len();
        };
        let line_end = self
            .line_starts
            .get(line + 1)
            .copied()
            .unwrap_or(self.text.len());
        let slice = &self.text[line_start..line_end];
        let mut units = 0usize;
        for (byte_idx, ch) in slice.char_indices() {
            if units >= utf16_col {
                return line_start + byte_idx;
            }
            units += ch.len_utf16();
        }
        line_end
    }

    /// Returns the line text without trailing `\r` or `\n`.
    pub fn line_text(&self, line: usize) -> &str {
        let Some(&start) = self.line_starts.get(line) else {
            return "";
        };
        let end = self
            .line_starts
            .get(line + 1)
            .copied()
            .unwrap_or(self.text.len());
        self.text[start..end].trim_end_matches(['\r', '\n'])
    }
}

/// Collection of source files indexed by [`FileId`].
#[derive(Debug, Default, Clone)]
pub struct SourceDb {
    files: Vec<SourceFile>,
    by_path: HashMap<PathBuf, FileId>,
}

impl SourceDb {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add_file(
        &mut self,
        name: impl Into<String>,
        path: Option<PathBuf>,
        text: impl Into<String>,
    ) -> FileId {
        if let Some(ref p) = path
            && let Some(&existing) = self.by_path.get(p)
        {
            self.files[existing.0 as usize] =
                SourceFile::new(existing, name, Some(p.clone()), text.into());
            return existing;
        }
        let id = FileId(self.files.len() as u32);
        let file = SourceFile::new(id, name, path.clone(), text.into());
        self.files.push(file);
        if let Some(p) = path {
            self.by_path.insert(p, id);
        }
        id
    }

    pub fn get(&self, id: FileId) -> Option<&SourceFile> {
        self.files.get(id.0 as usize)
    }

    pub fn file_id_for_path(&self, path: &Path) -> Option<FileId> {
        self.by_path.get(path).copied()
    }

    pub fn files(&self) -> &[SourceFile] {
        &self.files
    }
}

/// Rustc-style CLI diagnostic renderer.
pub struct DiagnosticFormatter {
    pub use_color: bool,
}

impl DiagnosticFormatter {
    pub fn new(use_color: bool) -> Self {
        Self { use_color }
    }

    pub fn format(&self, diag: &Diagnostic, db: &SourceDb) -> String {
        let mut out = String::new();
        self.write_diagnostic(&mut out, diag, db);
        out
    }

    pub fn format_all(&self, diags: &[Diagnostic], db: &SourceDb) -> String {
        let mut out = String::new();
        for (i, d) in diags.iter().enumerate() {
            if i > 0 {
                out.push('\n');
            }
            self.write_diagnostic(&mut out, d, db);
        }
        out
    }

    fn write_diagnostic(&self, out: &mut String, diag: &Diagnostic, db: &SourceDb) {
        let (sev_start, bold, reset) = if self.use_color {
            let sev = match diag.severity {
                Severity::Error => "\x1b[1;31m",
                Severity::Warning => "\x1b[1;33m",
                Severity::Info => "\x1b[1;36m",
                Severity::Hint => "\x1b[1;32m",
            };
            (sev, "\x1b[1m", "\x1b[0m")
        } else {
            ("", "", "")
        };

        out.push_str(&format!(
            "{sev_start}{}[{}]{reset}{bold}: {}{reset}\n",
            diag.severity.label(),
            diag.code,
            diag.message
        ));
        self.write_snippet(out, diag.span, '^', None, db);
        for rel in &diag.related {
            self.write_snippet(out, rel.span, '-', Some(&rel.message), db);
        }
    }

    fn write_snippet(
        &self,
        out: &mut String,
        span: Span,
        marker: char,
        note: Option<&str>,
        db: &SourceDb,
    ) {
        let Some(file) = db.get(span.file) else {
            if let Some(msg) = note {
                out.push_str(&format!("  note: {msg}\n"));
            }
            return;
        };
        let start = file.line_col(span.start);
        let end = file.line_col(span.end.max(span.start));
        let line_num = start.line + 1;
        let gutter_width = line_num.to_string().len();

        if let Some(msg) = note {
            out.push_str(&format!(
                "note: {msg}\n{:>w$}--> {}:{}:{}\n",
                "",
                file.name,
                line_num,
                start.col + 1,
                w = gutter_width
            ));
        } else {
            out.push_str(&format!(
                "{:>w$}--> {}:{}:{}\n",
                "",
                file.name,
                line_num,
                start.col + 1,
                w = gutter_width
            ));
        }

        let line_text = file.line_text(start.line);
        out.push_str(&format!("{:>w$} |\n", "", w = gutter_width));
        out.push_str(&format!("{line_num} | {line_text}\n"));

        let caret_len = if start.line == end.line {
            end.col.saturating_sub(start.col).max(1)
        } else {
            line_text.chars().count().saturating_sub(start.col).max(1)
        };
        let carets: String = std::iter::repeat_n(marker, caret_len).collect();
        out.push_str(&format!(
            "{:>w$} | {:>pad$}{carets}\n",
            "",
            "",
            w = gutter_width,
            pad = start.col
        ));
    }
}

impl fmt::Display for FileId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "file#{}", self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_col_and_formatting_work_with_related_locations() {
        let mut db = SourceDb::new();
        let f1 = db.add_file("a.neo", None, "module Top {\n  input x: Int(8),\n  output x: Int(8),\n}\n");
        let first_x = Span::new(f1, 21, 22);
        let dup_x = Span::new(f1, 41, 42);

        let diag = Diagnostic::error("duplicate_io", dup_x, "Duplicate port `x`")
            .with_related(first_x, "first declared here");

        let formatted = DiagnosticFormatter::new(false).format(&diag, &db);
        assert!(formatted.contains("error[duplicate_io]: Duplicate port `x`"));
        assert!(formatted.contains("a.neo:3:10"));
        assert!(formatted.contains("note: first declared here"));
        assert!(formatted.contains("a.neo:2:9"));
    }

    #[test]
    fn utf16_roundtrip_handles_multibyte_chars() {
        let mut db = SourceDb::new();
        let f = db.add_file("u.neo", None, "// café 🚀\nlet a = 1;\n");
        let file = db.get(f).unwrap();
        let pos = file.line_col(file.text.find("let").unwrap());
        assert_eq!(pos.line, 1);
        assert_eq!(pos.col, 0);
        assert_eq!(file.offset_from_utf16(0, 7), "// café".len());
    }
}
