use serde::{Deserialize, Serialize};
use std::str::FromStr;
use thiserror::Error;

/// Default maximum byte length of a rendered source snippet in [`Diagnostic::render`].
pub const DEFAULT_MAX_DIAGNOSTIC_SNIPPET_BYTES: usize = 160;

/// A UTF-8 byte-offset span into the original query source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Span {
    pub start: usize,
    pub end: usize,
}

impl Span {
    pub const fn new(start: usize, end: usize) -> Self {
        Self { start, end }
    }
    pub const fn empty(at: usize) -> Self {
        Self { start: at, end: at }
    }

    pub fn clamp_to(&self, source: &str) -> Self {
        let mut start = self.start.min(source.len());
        let mut end = self.end.min(source.len());
        while start > 0 && !source.is_char_boundary(start) {
            start -= 1;
        }
        while end > 0 && !source.is_char_boundary(end) {
            end -= 1;
        }
        if end < start {
            end = start;
        }
        Self { start, end }
    }
}

/// Precomputed index of line-start byte offsets for logarithmic line/column lookup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineIndex {
    source: String,
    line_starts: Vec<usize>,
}

impl LineIndex {
    /// Build a `LineIndex` for `source` in linear time.
    pub fn new(source: &str) -> Self {
        let mut line_starts = vec![0];
        for (idx, byte) in source.bytes().enumerate() {
            if byte == b'\n' {
                line_starts.push(idx + 1);
            }
        }
        Self {
            source: source.to_string(),
            line_starts,
        }
    }

    /// Returns the precomputed byte offsets where each 1-based line begins.
    pub fn line_starts(&self) -> &[usize] {
        &self.line_starts
    }

    /// Returns the total number of lines indexed (always at least 1).
    pub fn line_count(&self) -> usize {
        self.line_starts.len()
    }

    /// Clamp a byte offset to a valid UTF-8 character boundary within the source.
    fn clamp_offset(&self, byte_offset: usize) -> usize {
        let mut offset = byte_offset.min(self.source.len());
        while offset > 0 && !self.source.is_char_boundary(offset) {
            offset -= 1;
        }
        offset
    }

    /// Resolve a UTF-8 byte offset to a 1-based `(line, column)` pair in O(log lines) time.
    pub fn line_column(&self, byte_offset: usize) -> (usize, usize) {
        let offset = self.clamp_offset(byte_offset);
        let line_idx = self
            .line_starts
            .partition_point(|&start| start <= offset)
            .saturating_sub(1);
        let line_start = self.line_starts[line_idx];
        let column = self.source[line_start..offset].chars().count() + 1;
        (line_idx + 1, column)
    }

    /// Return the byte range (excluding trailing `\n` and `\r`) for a 1-based line number.
    pub fn line_span(&self, line: usize) -> Option<Span> {
        if line == 0 || line > self.line_starts.len() {
            return None;
        }
        let start = self.line_starts[line - 1];
        let mut end = self
            .line_starts
            .get(line)
            .copied()
            .unwrap_or(self.source.len());
        if end > start && self.source.as_bytes().get(end - 1) == Some(&b'\n') {
            end -= 1;
        }
        if end > start && self.source.as_bytes().get(end - 1) == Some(&b'\r') {
            end -= 1;
        }
        Some(Span::new(start, end))
    }

    /// Return the text of a 1-based line (without trailing newline).
    pub fn line_text(&self, line: usize) -> Option<&str> {
        let span = self.line_span(line)?;
        self.source.get(span.start..span.end)
    }
}

/// Wire format version for serialized diagnostic codes across CLI, JSON-RPC,
/// and WebAssembly boundaries.
///
/// - [`DiagnosticCodeVersion::V1`] preserves legacy 3-digit `LQLxxx` codes in
///   `code` for backward compatibility, while emitting the 4-digit code in
///   `canonical_code`.
/// - [`DiagnosticCodeVersion::V2`] emits canonical 4-digit `LQLxxxx` codes in
///   `code`, while retaining the 3-digit code in `legacy_code`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DiagnosticCodeVersion {
    /// Legacy 3-digit `LQLxxx` wire codes (`LQL001`, `LQL102`, ...).
    #[default]
    V1,
    /// Canonical 4-digit `LQLxxxx` wire codes (`LQL0001`, `LQL1002`, ...).
    V2,
}

impl DiagnosticCodeVersion {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::V1 => "v1",
            Self::V2 => "v2",
        }
    }
}

impl std::fmt::Display for DiagnosticCodeVersion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for DiagnosticCodeVersion {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "v1" | "1" | "legacy" => Ok(Self::V1),
            "v2" | "2" | "canonical" => Ok(Self::V2),
            _ => Err(format!(
                "unsupported diagnostic code version '{s}'; expected 'v1' or 'v2'"
            )),
        }
    }
}

/// Stable 4-digit diagnostic codes serialized as `LQLxxxx`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum DiagnosticCode {
    #[serde(rename = "LQL0001", alias = "LQL001")]
    UnexpectedChar,
    #[serde(rename = "LQL0002", alias = "LQL002")]
    UnexpectedEof,
    #[serde(rename = "LQL0003", alias = "LQL003")]
    UnexpectedToken,
    #[serde(rename = "LQL0004", alias = "LQL004")]
    RecursionLimitExceeded,
    #[serde(rename = "LQL0005")]
    UnterminatedString,
    #[serde(rename = "LQL0006")]
    InvalidNumber,
    #[serde(rename = "LQL0007", alias = "LQL005")]
    InputTooLarge,
    #[serde(rename = "LQL0008", alias = "LQL006")]
    TokenLimitExceeded,
    #[serde(rename = "LQL1000", alias = "LQL100")]
    MissingSource,
    #[serde(rename = "LQL1001", alias = "LQL101")]
    UnknownFunction,
    #[serde(rename = "LQL1002", alias = "LQL102")]
    UnknownField,
    #[serde(rename = "LQL1003", alias = "LQL103")]
    TypeMismatch,
    #[serde(rename = "LQL1004", alias = "LQL104")]
    InvalidDuration,
    #[serde(rename = "LQL1005", alias = "LQL105")]
    InvalidAggregation,
    #[serde(rename = "LQL1006")]
    InvalidArity,
    #[serde(rename = "LQL1007")]
    AmbiguousField,
    #[serde(rename = "LQL1008")]
    DuplicateOutputColumn,
    #[serde(rename = "LQL1009")]
    MissingParameter,
    #[serde(rename = "LQL1010")]
    UnknownParameter,
    #[serde(rename = "LQL1011")]
    InvalidParameterValue,
    #[serde(rename = "LQL1100", alias = "LQL110")]
    DisallowedSource,
    #[serde(rename = "LQL1200", alias = "LQL120")]
    SensitiveField,
    #[serde(rename = "LQL1201", alias = "LQL121")]
    DisallowedField,
    #[serde(rename = "LQL1202", alias = "LQL122")]
    ParameterLimitExceeded,
    #[serde(rename = "LQL1203", alias = "LQL123")]
    WildcardDisallowed,
    #[serde(rename = "LQL1204")]
    ComplexityLimitExceeded,
    #[serde(rename = "LQL1205", alias = "LQL124")]
    CompileTimeout,
    #[serde(rename = "LQL2000", alias = "LQL200")]
    CompileError,
    #[serde(rename = "LQL2001", alias = "LQL201")]
    MissingAggregateArgument,
    #[serde(rename = "LQL2002")]
    UnsupportedFunction,
    #[serde(rename = "LQL2003")]
    MissingRawSchemaExpression,
    #[serde(rename = "LQL2004")]
    InvalidBindIndex,
    #[serde(rename = "LQL9000", alias = "LQL900")]
    InternalError,
}

impl DiagnosticCode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::UnexpectedChar => "LQL0001",
            Self::UnexpectedEof => "LQL0002",
            Self::UnexpectedToken => "LQL0003",
            Self::RecursionLimitExceeded => "LQL0004",
            Self::UnterminatedString => "LQL0005",
            Self::InvalidNumber => "LQL0006",
            Self::InputTooLarge => "LQL0007",
            Self::TokenLimitExceeded => "LQL0008",
            Self::MissingSource => "LQL1000",
            Self::UnknownFunction => "LQL1001",
            Self::UnknownField => "LQL1002",
            Self::TypeMismatch => "LQL1003",
            Self::InvalidDuration => "LQL1004",
            Self::InvalidAggregation => "LQL1005",
            Self::InvalidArity => "LQL1006",
            Self::AmbiguousField => "LQL1007",
            Self::DuplicateOutputColumn => "LQL1008",
            Self::MissingParameter => "LQL1009",
            Self::UnknownParameter => "LQL1010",
            Self::InvalidParameterValue => "LQL1011",
            Self::DisallowedSource => "LQL1100",
            Self::SensitiveField => "LQL1200",
            Self::DisallowedField => "LQL1201",
            Self::ParameterLimitExceeded => "LQL1202",
            Self::WildcardDisallowed => "LQL1203",
            Self::ComplexityLimitExceeded => "LQL1204",
            Self::CompileTimeout => "LQL1205",
            Self::CompileError => "LQL2000",
            Self::MissingAggregateArgument => "LQL2001",
            Self::UnsupportedFunction => "LQL2002",
            Self::MissingRawSchemaExpression => "LQL2003",
            Self::InvalidBindIndex => "LQL2004",
            Self::InternalError => "LQL9000",
        }
    }

    /// Return the legacy v1 3-digit `LQLxxx` compatibility code corresponding to
    /// this canonical diagnostic code.
    pub const fn legacy_code(self) -> &'static str {
        match self {
            Self::UnexpectedChar => "LQL001",
            Self::UnexpectedEof => "LQL002",
            Self::UnexpectedToken => "LQL003",
            Self::RecursionLimitExceeded => "LQL004",
            Self::UnterminatedString => "LQL002",
            Self::InvalidNumber => "LQL001",
            Self::InputTooLarge => "LQL005",
            Self::TokenLimitExceeded => "LQL006",
            Self::MissingSource => "LQL100",
            Self::UnknownFunction => "LQL101",
            Self::UnknownField => "LQL102",
            Self::TypeMismatch => "LQL103",
            Self::InvalidDuration => "LQL104",
            Self::InvalidAggregation => "LQL105",
            Self::InvalidArity => "LQL104",
            Self::AmbiguousField => "LQL102",
            Self::DuplicateOutputColumn => "LQL103",
            Self::MissingParameter => "LQL103",
            Self::UnknownParameter => "LQL104",
            Self::InvalidParameterValue => "LQL103",
            Self::DisallowedSource => "LQL110",
            Self::SensitiveField => "LQL120",
            Self::DisallowedField => "LQL121",
            Self::ParameterLimitExceeded => "LQL122",
            Self::WildcardDisallowed => "LQL123",
            Self::ComplexityLimitExceeded => "LQL103",
            Self::CompileTimeout => "LQL124",
            Self::CompileError => "LQL200",
            Self::MissingAggregateArgument => "LQL201",
            Self::UnsupportedFunction => "LQL101",
            Self::MissingRawSchemaExpression => "LQL200",
            Self::InvalidBindIndex => "LQL200",
            Self::InternalError => "LQL900",
        }
    }

    /// Return the code string formatted for the requested wire version.
    pub const fn code_for_version(self, version: DiagnosticCodeVersion) -> &'static str {
        match version {
            DiagnosticCodeVersion::V1 => self.legacy_code(),
            DiagnosticCodeVersion::V2 => self.as_str(),
        }
    }
}

impl AsRef<str> for DiagnosticCode {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl std::fmt::Display for DiagnosticCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for DiagnosticCode {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "LQL0001" | "LQL001" => Ok(Self::UnexpectedChar),
            "LQL0002" | "LQL002" => Ok(Self::UnexpectedEof),
            "LQL0003" | "LQL003" => Ok(Self::UnexpectedToken),
            "LQL0004" | "LQL004" => Ok(Self::RecursionLimitExceeded),
            "LQL0005" => Ok(Self::UnterminatedString),
            "LQL0006" => Ok(Self::InvalidNumber),
            "LQL0007" | "LQL005" => Ok(Self::InputTooLarge),
            "LQL0008" | "LQL006" => Ok(Self::TokenLimitExceeded),
            "LQL1000" | "LQL100" => Ok(Self::MissingSource),
            "LQL1001" | "LQL101" => Ok(Self::UnknownFunction),
            "LQL1002" | "LQL102" => Ok(Self::UnknownField),
            "LQL1003" | "LQL103" => Ok(Self::TypeMismatch),
            "LQL1004" | "LQL104" => Ok(Self::InvalidDuration),
            "LQL1005" | "LQL105" => Ok(Self::InvalidAggregation),
            "LQL1006" => Ok(Self::InvalidArity),
            "LQL1007" => Ok(Self::AmbiguousField),
            "LQL1008" => Ok(Self::DuplicateOutputColumn),
            "LQL1009" => Ok(Self::MissingParameter),
            "LQL1010" => Ok(Self::UnknownParameter),
            "LQL1011" => Ok(Self::InvalidParameterValue),
            "LQL1100" | "LQL110" => Ok(Self::DisallowedSource),
            "LQL1200" | "LQL120" => Ok(Self::SensitiveField),
            "LQL1201" | "LQL121" => Ok(Self::DisallowedField),
            "LQL1202" | "LQL122" => Ok(Self::ParameterLimitExceeded),
            "LQL1203" | "LQL123" => Ok(Self::WildcardDisallowed),
            "LQL1204" => Ok(Self::ComplexityLimitExceeded),
            "LQL1205" | "LQL124" => Ok(Self::CompileTimeout),
            "LQL2000" | "LQL200" => Ok(Self::CompileError),
            "LQL2001" | "LQL201" => Ok(Self::MissingAggregateArgument),
            "LQL2002" => Ok(Self::UnsupportedFunction),
            "LQL2003" => Ok(Self::MissingRawSchemaExpression),
            "LQL2004" => Ok(Self::InvalidBindIndex),
            "LQL9000" | "LQL900" => Ok(Self::InternalError),
            _ => Err(format!("unknown diagnostic code '{s}'")),
        }
    }
}

impl PartialEq<&str> for DiagnosticCode {
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    Error,
    Warning,
    Info,
}

impl std::fmt::Display for Severity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}",
            match self {
                Self::Error => "error",
                Self::Warning => "warning",
                Self::Info => "info",
            }
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiagnosticLabel {
    pub span: Span,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Diagnostic {
    pub code: DiagnosticCode,
    pub severity: Severity,
    pub message: String,
    pub primary_span: Option<Span>,
    #[serde(default)]
    pub line: Option<usize>,
    #[serde(default)]
    pub column: Option<usize>,
    #[serde(default)]
    pub labels: Vec<DiagnosticLabel>,
    #[serde(default)]
    pub note: Option<String>,
    #[serde(default)]
    pub fix: Option<String>,
}

/// Versioned wire representation of a [`Diagnostic`] emitted by CLI, JSON-RPC,
/// and WebAssembly boundaries.
///
/// `code` reflects the negotiated [`DiagnosticCodeVersion`] (`LQLxxx` for `v1`,
/// `LQLxxxx` for `v2`), while `canonical_code` and `legacy_code` always expose
/// both representations for incremental migration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireDiagnostic {
    pub code: String,
    pub canonical_code: DiagnosticCode,
    pub legacy_code: String,
    pub severity: Severity,
    pub message: String,
    pub primary_span: Option<Span>,
    #[serde(default)]
    pub line: Option<usize>,
    #[serde(default)]
    pub column: Option<usize>,
    #[serde(default)]
    pub labels: Vec<DiagnosticLabel>,
    #[serde(default)]
    pub note: Option<String>,
    #[serde(default)]
    pub fix: Option<String>,
}

impl WireDiagnostic {
    /// Convert back to the canonical Rust [`Diagnostic`] preserving `canonical_code`.
    pub fn into_diagnostic(self) -> Diagnostic {
        Diagnostic {
            code: self.canonical_code,
            severity: self.severity,
            message: self.message,
            primary_span: self.primary_span,
            line: self.line,
            column: self.column,
            labels: self.labels,
            note: self.note,
            fix: self.fix,
        }
    }
}

impl Diagnostic {
    pub fn legacy_code(&self) -> &'static str {
        self.code.legacy_code()
    }

    pub fn to_wire(&self, version: DiagnosticCodeVersion) -> WireDiagnostic {
        WireDiagnostic {
            code: self.code.code_for_version(version).to_string(),
            canonical_code: self.code,
            legacy_code: self.code.legacy_code().to_string(),
            severity: self.severity,
            message: self.message.clone(),
            primary_span: self.primary_span,
            line: self.line,
            column: self.column,
            labels: self.labels.clone(),
            note: self.note.clone(),
            fix: self.fix.clone(),
        }
    }

    pub fn error(code: DiagnosticCode, message: impl Into<String>, span: Option<Span>) -> Self {
        Self {
            code,
            severity: Severity::Error,
            message: message.into(),
            primary_span: span,
            line: None,
            column: None,
            labels: Vec::new(),
            note: None,
            fix: None,
        }
    }

    pub fn warning(code: DiagnosticCode, message: impl Into<String>, span: Option<Span>) -> Self {
        Self {
            code,
            severity: Severity::Warning,
            message: message.into(),
            primary_span: span,
            line: None,
            column: None,
            labels: Vec::new(),
            note: None,
            fix: None,
        }
    }

    pub fn with_label(mut self, span: Span, message: impl Into<String>) -> Self {
        self.labels.push(DiagnosticLabel {
            span,
            message: message.into(),
        });
        self
    }

    pub fn with_note(mut self, note: impl Into<String>) -> Self {
        self.note = Some(note.into());
        self
    }

    pub fn with_fix(mut self, fix: impl Into<String>) -> Self {
        self.fix = Some(fix.into());
        self
    }

    pub fn populate_location(&mut self, index: &LineIndex) {
        if let Some(span) = self.primary_span {
            let (line, column) = index.line_column(span.start);
            self.line = Some(line);
            self.column = Some(column);
        }
    }

    pub fn with_location(mut self, index: &LineIndex) -> Self {
        self.populate_location(index);
        self
    }

    pub fn render(&self, source: &str) -> String {
        self.render_with_code_version_and_max_snippet(
            source,
            DiagnosticCodeVersion::V2,
            DEFAULT_MAX_DIAGNOSTIC_SNIPPET_BYTES,
        )
    }

    pub fn render_with_code_version(&self, source: &str, version: DiagnosticCodeVersion) -> String {
        self.render_with_code_version_and_max_snippet(
            source,
            version,
            DEFAULT_MAX_DIAGNOSTIC_SNIPPET_BYTES,
        )
    }

    /// Render this diagnostic using the snippet length cap from [`crate::limits::CompileLimits`].
    pub fn render_with_limits(
        &self,
        source: &str,
        limits: &crate::limits::CompileLimits,
    ) -> String {
        self.render_with_code_version_and_max_snippet(
            source,
            DiagnosticCodeVersion::V2,
            limits.max_diagnostic_snippet_bytes,
        )
    }

    pub fn render_with_code_version_and_limits(
        &self,
        source: &str,
        version: DiagnosticCodeVersion,
        limits: &crate::limits::CompileLimits,
    ) -> String {
        self.render_with_code_version_and_max_snippet(
            source,
            version,
            limits.max_diagnostic_snippet_bytes,
        )
    }

    pub fn render_with_max_snippet(&self, source: &str, max_snippet_bytes: usize) -> String {
        self.render_with_code_version_and_max_snippet(
            source,
            DiagnosticCodeVersion::V2,
            max_snippet_bytes,
        )
    }

    pub fn render_with_code_version_and_max_snippet(
        &self,
        source: &str,
        version: DiagnosticCodeVersion,
        max_snippet_bytes: usize,
    ) -> String {
        let index = LineIndex::new(source);
        let mut out = format!(
            "{}[{}]: {}",
            self.severity,
            self.code.code_for_version(version),
            self.message
        );

        let primary = self.primary_span.map(|s| s.clamp_to(source));
        let location = primary
            .map(|span| index.line_column(span.start))
            .or_else(|| self.line.zip(self.column));

        let mut max_line = location.map_or(1, |(line, _)| line);
        if let Some(span) = primary {
            let (end_line, _) = index.line_column(span.end);
            max_line = max_line.max(end_line);
        }
        for label in &self.labels {
            let clamped = label.span.clamp_to(source);
            let (start_line, _) = index.line_column(clamped.start);
            let (end_line, _) = index.line_column(clamped.end);
            max_line = max_line.max(start_line).max(end_line);
        }
        let gutter = max_line.to_string().len();

        if let Some((line, column)) = location {
            out.push_str(&format!("\n{:>gutter$}--> {}:{}", "", line, column));
        }

        if primary.is_some() || !self.labels.is_empty() {
            out.push_str(&format!("\n{:>gutter$} |", ""));
            if let Some(span) = primary {
                render_span_lines(&mut out, &index, span, None, gutter, max_snippet_bytes);
            }
            for label in &self.labels {
                let clamped = label.span.clamp_to(source);
                let msg = (!label.message.is_empty()).then_some(label.message.as_str());
                render_span_lines(&mut out, &index, clamped, msg, gutter, max_snippet_bytes);
            }
        }

        if let Some(note) = &self.note {
            out.push_str(&format!("\n{:>gutter$} = note: {}", "", note));
        }
        if let Some(fix) = &self.fix {
            out.push_str(&format!("\n{:>gutter$} = fix: {}", "", fix));
        }

        out
    }
}

fn render_span_lines(
    out: &mut String,
    index: &LineIndex,
    span: Span,
    label_message: Option<&str>,
    gutter: usize,
    max_snippet_bytes: usize,
) {
    let (start_line, start_col) = index.line_column(span.start);
    let (end_line, end_col) = index.line_column(span.end);

    for line_num in start_line..=end_line {
        let line_text = index.line_text(line_num).unwrap_or("");
        let line_char_len = line_text.chars().count();

        let (raw_caret_start_col, raw_caret_len) = if start_line == end_line {
            let len = end_col.saturating_sub(start_col).max(1);
            (start_col, len)
        } else if line_num == start_line {
            let len = line_char_len
                .saturating_sub(start_col.saturating_sub(1))
                .max(1);
            (start_col, len)
        } else if line_num == end_line {
            let len = end_col.saturating_sub(1).max(1);
            (1, len)
        } else {
            (1, line_char_len.max(1))
        };

        let (displayed_line, caret_start_col, caret_len) = if line_text.len() > max_snippet_bytes {
            let line_start_byte = index.line_span(line_num).map_or(0, |s| s.start);
            let mut window_start = if line_num == start_line {
                span.start
                    .saturating_sub(line_start_byte)
                    .min(line_text.len())
            } else {
                0
            };
            while window_start > 0 && !line_text.is_char_boundary(window_start) {
                window_start -= 1;
            }
            let tail = &line_text[window_start..];
            let mut end = max_snippet_bytes.min(tail.len());
            while end > 0 && !tail.is_char_boundary(end) {
                end -= 1;
            }
            let snippet = &tail[..end];
            let prefix = if window_start > 0 { "..." } else { "" };
            let suffix = if window_start + end < line_text.len() {
                "..."
            } else {
                ""
            };
            let displayed = format!("{prefix}{snippet}{suffix}");
            let shown_chars = snippet.chars().count().max(1);
            let start = prefix.len() + 1;
            let len = raw_caret_len.min(shown_chars).max(1);
            (displayed, start, len)
        } else {
            (line_text.to_string(), raw_caret_start_col, raw_caret_len)
        };

        out.push_str(&format!("\n{:>gutter$} | {}", line_num, displayed_line));

        let padding = " ".repeat(caret_start_col.saturating_sub(1));
        let carets = "^".repeat(caret_len);
        out.push_str(&format!("\n{:>gutter$} | {}{}", "", padding, carets));
        if line_num == end_line {
            if let Some(message) = label_message {
                out.push(' ');
                out.push_str(message);
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiagnosticBundle {
    pub diagnostics: Vec<Diagnostic>,
}

impl DiagnosticBundle {
    pub fn new(diagnostics: Vec<Diagnostic>) -> Self {
        Self { diagnostics }
    }
    pub fn one(diagnostic: Diagnostic) -> Self {
        Self {
            diagnostics: vec![diagnostic],
        }
    }
    pub fn is_empty(&self) -> bool {
        self.diagnostics.is_empty()
    }
    pub fn has_errors(&self) -> bool {
        self.diagnostics
            .iter()
            .any(|d| d.severity == Severity::Error)
    }
    pub fn populate_locations(&mut self, source: &str) {
        let index = LineIndex::new(source);
        for diagnostic in &mut self.diagnostics {
            diagnostic.populate_location(&index);
        }
    }
    pub fn with_locations(mut self, source: &str) -> Self {
        self.populate_locations(source);
        self
    }
    pub fn to_wire(&self, version: DiagnosticCodeVersion) -> Vec<WireDiagnostic> {
        self.diagnostics
            .iter()
            .map(|d| d.to_wire(version))
            .collect()
    }
    pub fn render(&self, source: &str) -> String {
        self.render_with_code_version_and_max_snippet(
            source,
            DiagnosticCodeVersion::V2,
            DEFAULT_MAX_DIAGNOSTIC_SNIPPET_BYTES,
        )
    }
    pub fn render_with_code_version(&self, source: &str, version: DiagnosticCodeVersion) -> String {
        self.render_with_code_version_and_max_snippet(
            source,
            version,
            DEFAULT_MAX_DIAGNOSTIC_SNIPPET_BYTES,
        )
    }
    /// Render all diagnostics in this bundle using the snippet length cap from
    /// [`crate::limits::CompileLimits`].
    pub fn render_with_limits(
        &self,
        source: &str,
        limits: &crate::limits::CompileLimits,
    ) -> String {
        self.render_with_code_version_and_max_snippet(
            source,
            DiagnosticCodeVersion::V2,
            limits.max_diagnostic_snippet_bytes,
        )
    }
    pub fn render_with_code_version_and_limits(
        &self,
        source: &str,
        version: DiagnosticCodeVersion,
        limits: &crate::limits::CompileLimits,
    ) -> String {
        self.render_with_code_version_and_max_snippet(
            source,
            version,
            limits.max_diagnostic_snippet_bytes,
        )
    }
    pub fn render_with_max_snippet(&self, source: &str, max_snippet_bytes: usize) -> String {
        self.render_with_code_version_and_max_snippet(
            source,
            DiagnosticCodeVersion::V2,
            max_snippet_bytes,
        )
    }
    pub fn render_with_code_version_and_max_snippet(
        &self,
        source: &str,
        version: DiagnosticCodeVersion,
        max_snippet_bytes: usize,
    ) -> String {
        self.diagnostics
            .iter()
            .map(|d| d.render_with_code_version_and_max_snippet(source, version, max_snippet_bytes))
            .collect::<Vec<_>>()
            .join("\n")
    }
}

impl std::fmt::Display for DiagnosticBundle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for (i, diagnostic) in self.diagnostics.iter().enumerate() {
            if i > 0 {
                writeln!(f)?;
            }
            write!(
                f,
                "{}[{}]: {}",
                diagnostic.severity, diagnostic.code, diagnostic.message
            )?;
        }
        Ok(())
    }
}
impl std::error::Error for DiagnosticBundle {}
/// Legacy error type retained for source compatibility. New parse/analyze/render APIs
/// convert it to a serializable DiagnosticBundle.
#[derive(Debug, Clone, Error)]
pub enum LqlError {
    #[error("unexpected character '{char}'")]
    UnexpectedChar { char: char, pos: usize },
    #[error("invalid numeric literal '{literal}'")]
    InvalidNumber { literal: String, span: Span },
    #[error("unexpected end of input")]
    UnexpectedEof { span: Option<Span> },
    #[error("unclosed string literal")]
    UnclosedString { span: Span },
    #[error("unexpected token '{token}', expected {expected}")]
    UnexpectedToken {
        token: String,
        expected: String,
        span: Span,
    },
    #[error("expression nesting depth exceeds the configured limit of {max_depth}")]
    RecursionLimitExceeded { max_depth: usize },
    #[error("query size of {bytes} bytes exceeds the configured limit of {max_bytes} bytes")]
    InputTooLarge { bytes: usize, max_bytes: usize },
    #[error("token count exceeds the configured limit of {max_tokens}")]
    TokenLimitExceeded { max_tokens: usize },
    #[error("query compilation exceeded time limit of {max_time_ms}ms")]
    CompileTimeout { max_time_ms: u64 },
    #[error("unknown function '{name}'")]
    UnknownFunction { name: String, span: Span },
    #[error("unknown field '{name}'")]
    UnknownField { name: String, span: Span },
    #[error("type mismatch: {message}")]
    TypeMismatch { message: String, span: Span },
    #[error("invalid duration: {input}")]
    InvalidDuration { input: String, span: Span },
    #[error("invalid aggregation: {message}")]
    InvalidAggregation { message: String, span: Span },
    #[error("{message}")]
    Compile { message: String, span: Option<Span> },
}

impl LqlError {
    pub fn code(&self) -> DiagnosticCode {
        match self {
            Self::UnexpectedChar { .. } => DiagnosticCode::UnexpectedChar,
            Self::InvalidNumber { .. } => DiagnosticCode::InvalidNumber,
            Self::UnexpectedEof { .. } => DiagnosticCode::UnexpectedEof,
            Self::UnclosedString { .. } => DiagnosticCode::UnterminatedString,
            Self::UnexpectedToken { .. } => DiagnosticCode::UnexpectedToken,
            Self::RecursionLimitExceeded { .. } => DiagnosticCode::RecursionLimitExceeded,
            Self::InputTooLarge { .. } => DiagnosticCode::InputTooLarge,
            Self::TokenLimitExceeded { .. } => DiagnosticCode::TokenLimitExceeded,
            Self::CompileTimeout { .. } => DiagnosticCode::CompileTimeout,
            Self::UnknownFunction { .. } => DiagnosticCode::UnknownFunction,
            Self::UnknownField { .. } => DiagnosticCode::UnknownField,
            Self::TypeMismatch { .. } => DiagnosticCode::TypeMismatch,
            Self::InvalidDuration { .. } => DiagnosticCode::InvalidDuration,
            Self::InvalidAggregation { .. } => DiagnosticCode::InvalidAggregation,
            Self::Compile { .. } => DiagnosticCode::CompileError,
        }
    }

    pub fn span(&self) -> Option<Span> {
        match self {
            Self::UnexpectedChar { char, pos } => {
                Some(Span::new(*pos, pos.saturating_add(char.len_utf8())))
            }
            Self::UnexpectedEof { span } | Self::Compile { span, .. } => *span,
            Self::RecursionLimitExceeded { .. }
            | Self::InputTooLarge { .. }
            | Self::TokenLimitExceeded { .. }
            | Self::CompileTimeout { .. } => None,
            Self::InvalidNumber { span, .. }
            | Self::UnclosedString { span }
            | Self::UnexpectedToken { span, .. }
            | Self::UnknownFunction { span, .. }
            | Self::UnknownField { span, .. }
            | Self::TypeMismatch { span, .. }
            | Self::InvalidDuration { span, .. }
            | Self::InvalidAggregation { span, .. } => Some(*span),
        }
    }

    pub fn diagnostic(&self) -> Diagnostic {
        Diagnostic::error(self.code(), self.to_string(), self.span())
    }

    pub fn bundle(&self) -> DiagnosticBundle {
        DiagnosticBundle::one(self.diagnostic())
    }
}

pub fn line_column(source: &str, byte_offset: usize) -> (usize, usize) {
    LineIndex::new(source).line_column(byte_offset)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_column_handles_non_char_boundary_offset() {
        // 'é' is two bytes (offsets 1..=2); offset 1 is its start, offset 2 is
        // inside it and must be clamped back to 1 rather than panicking.
        let source = "aé\nb";
        assert_eq!(line_column(source, 1), (1, 2));
        assert_eq!(line_column(source, 2), (1, 2));
        assert_eq!(line_column(source, 3), (1, 3));
        assert_eq!(line_column(source, 4), (2, 1));
        assert_eq!(line_column(source, 5), (2, 2));
    }

    #[test]
    fn line_column_clamps_out_of_range_and_zero_offsets() {
        let source = "aé\nb";
        assert_eq!(line_column(source, usize::MAX), (2, 2));
        assert_eq!(line_column(source, 0), (1, 1));
    }

    #[test]
    fn span_clamp_to_still_agrees_with_line_column_on_non_boundary_offsets() {
        let source = "aé\nb";
        let span = Span::empty(1).clamp_to(source);
        assert_eq!(line_column(source, 1), line_column(source, span.start));
    }

    fn floor_char_boundary(source: &str, offset: usize) -> usize {
        let mut offset = offset.min(source.len());
        while !source.is_char_boundary(offset) {
            offset -= 1;
        }
        offset
    }

    #[test]
    fn line_column_never_panics_at_any_byte_offset() {
        let sources = [
            "",
            "ascii only",
            "é",
            "€",
            "日",
            "💡",
            "aé\n日本💡z",
            "é中😀\n🎉e\u{0301}",
        ];
        for source in sources {
            for offset in 0..=source.len() {
                // Must not panic even for offsets inside a multi-byte char.
                let _ = line_column(source, offset);
            }
        }
    }

    #[test]
    fn line_column_snaps_offsets_to_char_boundaries() {
        let source = "aé\n日本💡z";
        for offset in 0..=source.len() {
            let boundary = floor_char_boundary(source, offset);
            assert_eq!(
                line_column(source, offset),
                line_column(source, boundary),
                "offset {offset} should behave like char boundary {boundary}"
            );
        }
    }

    #[test]
    fn line_column_reports_expected_line_and_column_for_multibyte_input() {
        // Boundaries: 0 'a', 1 'é', 3 '\n', 4 '日', 7 '本', 10 '💡', 14 'z', 15 end.
        let source = "aé\n日本💡z";
        assert_eq!(line_column(source, 0), (1, 1));
        assert_eq!(line_column(source, 1), (1, 2));
        assert_eq!(line_column(source, 3), (1, 3));
        assert_eq!(line_column(source, 4), (2, 1));
        assert_eq!(line_column(source, 7), (2, 2));
        assert_eq!(line_column(source, 10), (2, 3));
        assert_eq!(line_column(source, 14), (2, 4));
        assert_eq!(line_column(source, 15), (2, 5));
        // Mid-character offsets fall back to the start of that character.
        assert_eq!(line_column(source, 2), line_column(source, 1));
        assert_eq!(line_column(source, 5), line_column(source, 4));
        assert_eq!(line_column(source, 6), line_column(source, 4));
        assert_eq!(line_column(source, 8), line_column(source, 7));
        assert_eq!(line_column(source, 9), line_column(source, 7));
        assert_eq!(line_column(source, 11), line_column(source, 10));
        assert_eq!(line_column(source, 12), line_column(source, 10));
        assert_eq!(line_column(source, 13), line_column(source, 10));
    }

    #[test]
    fn line_column_clamps_offsets_past_end() {
        let source = "é日💡";
        assert_eq!(
            line_column(source, usize::MAX),
            line_column(source, source.len())
        );
    }

    #[test]
    fn line_index_resolves_multibyte_utf8_offsets() {
        let source = "from events # café\n| where msg = \"日💡\"\n| take 5";
        let index = LineIndex::new(source);
        assert_eq!(index.line_count(), 3);
        let where_pos = source.find("where").unwrap();
        assert_eq!(index.line_column(where_pos), (2, 3));
        let emoji_pos = source.find('💡').unwrap();
        assert_eq!(index.line_column(emoji_pos), (2, 17));
        let take_pos = source.find("take").unwrap();
        assert_eq!(index.line_column(take_pos), (3, 3));
    }

    #[test]
    fn diagnostic_code_serializes_to_four_digit_lql_codes() {
        let codes = [
            (DiagnosticCode::UnexpectedChar, "LQL0001"),
            (DiagnosticCode::UnexpectedEof, "LQL0002"),
            (DiagnosticCode::UnexpectedToken, "LQL0003"),
            (DiagnosticCode::RecursionLimitExceeded, "LQL0004"),
            (DiagnosticCode::UnterminatedString, "LQL0005"),
            (DiagnosticCode::InvalidNumber, "LQL0006"),
            (DiagnosticCode::InputTooLarge, "LQL0007"),
            (DiagnosticCode::TokenLimitExceeded, "LQL0008"),
            (DiagnosticCode::MissingSource, "LQL1000"),
            (DiagnosticCode::UnknownFunction, "LQL1001"),
            (DiagnosticCode::UnknownField, "LQL1002"),
            (DiagnosticCode::TypeMismatch, "LQL1003"),
            (DiagnosticCode::InvalidDuration, "LQL1004"),
            (DiagnosticCode::InvalidAggregation, "LQL1005"),
            (DiagnosticCode::DisallowedSource, "LQL1100"),
            (DiagnosticCode::SensitiveField, "LQL1200"),
            (DiagnosticCode::ComplexityLimitExceeded, "LQL1204"),
            (DiagnosticCode::CompileTimeout, "LQL1205"),
            (DiagnosticCode::CompileError, "LQL2000"),
            (DiagnosticCode::MissingAggregateArgument, "LQL2001"),
            (DiagnosticCode::InternalError, "LQL9000"),
        ];
        for (code, expected) in codes {
            assert_eq!(code.as_str(), expected);
            assert_eq!(code.to_string(), expected);
            assert_eq!(code, expected);
            let json = serde_json::to_string(&code).unwrap();
            assert_eq!(json, format!("\"{expected}\""));
            let round_trip: DiagnosticCode = serde_json::from_str(&json).unwrap();
            assert_eq!(round_trip, code);
            assert_eq!(expected.parse::<DiagnosticCode>().unwrap(), code);
        }
    }

    #[test]
    fn diagnostic_render_truncates_oversized_snippets_safely() {
        let long_ascii = "a".repeat(DEFAULT_MAX_DIAGNOSTIC_SNIPPET_BYTES * 3);
        let diag = Diagnostic::error(
            DiagnosticCode::UnknownField,
            "oversized token",
            Some(Span::new(0, long_ascii.len())),
        );
        let rendered = diag.render(&long_ascii);
        assert!(rendered.contains("..."));
        assert!(rendered.len() < long_ascii.len());

        // Multi-byte UTF-8 snippet truncation must never panic and must stay on a char boundary.
        let multibyte = "é日💡".repeat(40);
        let diag = Diagnostic::error(
            DiagnosticCode::UnknownField,
            "multibyte token",
            Some(Span::new(0, multibyte.len())),
        );
        for cap in [0, 1, 2, 3, 4, 5, 10, 17] {
            let rendered = diag.render_with_max_snippet(&multibyte, cap);
            assert!(rendered.contains("..."));
        }

        // Short snippets are rendered verbatim without ellipsis.
        let short = "from events";
        let diag = Diagnostic::error(
            DiagnosticCode::UnknownField,
            "short",
            Some(Span::new(5, 11)),
        );
        let rendered = diag.render(short);
        assert!(rendered.contains("events"));
        assert!(!rendered.contains("..."));

        // CompileLimits::max_diagnostic_snippet_bytes governs render_with_limits.
        let tight_limits = crate::limits::CompileLimits {
            max_diagnostic_snippet_bytes: 3,
            ..crate::limits::CompileLimits::default()
        };
        let rendered_diag = diag.render_with_limits(short, &tight_limits);
        assert!(rendered_diag.contains("eve..."));
        let bundle = DiagnosticBundle::one(diag);
        let rendered_bundle = bundle.render_with_limits(short, &tight_limits);
        assert_eq!(rendered_bundle, rendered_diag);
    }

    #[test]
    fn unexpected_token_span_uses_recorded_utf8_byte_range() {
        let source = "from events | where message = \"café 💡\"\n| bogus_stage";
        let start = source.find("bogus_stage").unwrap();
        let end = start + "bogus_stage".len();
        let err = LqlError::UnexpectedToken {
            token: "bogus_stage".to_string(),
            expected: "statement".to_string(),
            span: Span::new(start, end),
        };

        assert_eq!(err.span(), Some(Span::new(start, end)));
        let rendered = err.diagnostic().render(source);
        assert!(rendered.contains("--> 2:3"), "rendered: {rendered}");
        assert!(
            rendered.contains("'bogus_stage'") && rendered.contains("^^^^^^^^^^^"),
            "rendered: {rendered}"
        );
    }

    #[test]
    fn unexpected_token_uses_exact_byte_span_in_diagnostic() {
        let source = "from events\n| where level = \"café\" | bogus_stage";
        let start = source.find("bogus_stage").unwrap();
        let span = Span::new(start, start + "bogus_stage".len());
        let err = LqlError::UnexpectedToken {
            token: "bogus_stage".to_string(),
            expected: "statement".to_string(),
            span,
        };
        assert_eq!(err.span(), Some(span));
        let diagnostic = err.diagnostic();
        assert_eq!(diagnostic.code, DiagnosticCode::UnexpectedToken);
        assert_eq!(diagnostic.primary_span, Some(span));
        let rendered = diagnostic.render(source);
        assert!(rendered.contains("--> 2:26"), "rendered was: {rendered}");
        assert!(
            rendered.contains("'bogus_stage'") && rendered.contains("^^^^^^^^^^^"),
            "rendered was: {rendered}"
        );
    }

    #[test]
    fn unexpected_char_span_uses_utf8_byte_width() {
        let source = "aé日💡z";
        for (pos, ch) in source.char_indices() {
            let err = LqlError::UnexpectedChar { char: ch, pos };
            let span = err.span().expect("UnexpectedChar should have a span");
            assert_eq!(span, Span::new(pos, pos + ch.len_utf8()));
            assert!(source.is_char_boundary(span.start));
            assert!(source.is_char_boundary(span.end));
            assert_eq!(&source[span.start..span.end], ch.to_string());
            let rendered = err.diagnostic().render(source);
            assert!(
                rendered.contains(&ch.to_string()),
                "rendered diagnostic should include full character snippet: {rendered}"
            );
        }
    }

    #[test]
    fn diagnostic_json_schema_contains_all_contract_fields() {
        let source = "from events\n| where missing = 1";
        let start = source.find("missing").unwrap();
        let span = Span::new(start, start + "missing".len());
        let mut diag = Diagnostic::error(
            DiagnosticCode::UnknownField,
            "unknown field 'missing'",
            Some(span),
        )
        .with_label(span, "not found in schema")
        .with_note("available fields include service, message")
        .with_fix("replace 'missing' with a known field");
        diag.populate_location(&LineIndex::new(source));

        let value = serde_json::to_value(&diag).unwrap();
        let obj = value.as_object().unwrap();
        for key in [
            "code",
            "severity",
            "message",
            "primary_span",
            "line",
            "column",
            "labels",
            "note",
            "fix",
        ] {
            assert!(obj.contains_key(key), "missing key '{key}' in {value}");
        }
        assert_eq!(value["code"], "LQL1002");
        assert_eq!(value["severity"], "error");
        assert_eq!(value["line"], 2);
        assert_eq!(value["column"], 9);
        assert_eq!(value["note"], "available fields include service, message");
        assert_eq!(value["fix"], "replace 'missing' with a known field");
    }

    #[test]
    fn diagnostic_render_formats_multiline_primary_labels_note_and_fix() {
        let source = "from events\n| summarize count() as total,\n  sum(duration_ms) as total";
        let first_total = source.find("total").unwrap();
        let second_total = source.rfind("total").unwrap();
        let diag = Diagnostic::error(
            DiagnosticCode::InvalidAggregation,
            "duplicate aggregate alias 'total'",
            Some(Span::new(second_total, second_total + 5)),
        )
        .with_label(
            Span::new(first_total, first_total + 5),
            "previous definition here",
        )
        .with_note("aggregate aliases must be unique within a summarize stage")
        .with_fix("rename one of the aliases");

        let rendered = diag.render(source);
        assert!(rendered.contains("error[LQL1005]: duplicate aggregate alias 'total'"));
        assert!(rendered.contains("--> 3:23"));
        assert!(rendered.contains("^^^^^"));
        assert!(rendered.contains("previous definition here"));
        assert!(
            rendered.contains("note: aggregate aliases must be unique within a summarize stage")
        );
        assert!(rendered.contains("fix: rename one of the aliases"));
    }

    #[test]
    fn unexpected_token_span_returns_full_token_span() {
        let err = LqlError::UnexpectedToken {
            token: "limit".to_string(),
            expected: "from".to_string(),
            span: Span::new(12, 17),
        };
        assert_eq!(err.span(), Some(Span::new(12, 17)));
    }

    #[test]
    fn diagnostic_code_version_and_wire_compatibility_round_trip() {
        let source = "from events | where missing = 1";
        let start = source.find("missing").unwrap();
        let diag = Diagnostic::error(
            DiagnosticCode::UnknownField,
            "unknown field 'missing'",
            Some(Span::new(start, start + "missing".len())),
        )
        .with_location(&LineIndex::new(source));

        let v1 = diag.to_wire(DiagnosticCodeVersion::V1);
        assert_eq!(v1.code, "LQL102");
        assert_eq!(v1.canonical_code, DiagnosticCode::UnknownField);
        assert_eq!(v1.legacy_code, "LQL102");
        assert_eq!(v1.clone().into_diagnostic(), diag);

        let v2 = diag.to_wire(DiagnosticCodeVersion::V2);
        assert_eq!(v2.code, "LQL1002");
        assert_eq!(v2.canonical_code, DiagnosticCode::UnknownField);
        assert_eq!(v2.legacy_code, "LQL102");
        assert_eq!(v2.clone().into_diagnostic(), diag);

        // Deserializing both legacy 3-digit and canonical 4-digit codes works.
        assert_eq!(
            serde_json::from_str::<DiagnosticCode>("\"LQL102\"").unwrap(),
            DiagnosticCode::UnknownField
        );
        assert_eq!(
            serde_json::from_str::<DiagnosticCode>("\"LQL1002\"").unwrap(),
            DiagnosticCode::UnknownField
        );
        assert_eq!(
            "LQL004".parse::<DiagnosticCode>().unwrap(),
            DiagnosticCode::RecursionLimitExceeded
        );

        // Rendering respects requested code version.
        assert!(diag
            .render_with_code_version(source, DiagnosticCodeVersion::V1)
            .contains("error[LQL102]:"));
        assert!(diag
            .render_with_code_version(source, DiagnosticCodeVersion::V2)
            .contains("error[LQL1002]:"));
    }
}
