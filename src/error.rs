use serde::{Deserialize, Serialize};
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
    pub code: String,
    pub severity: Severity,
    pub message: String,
    pub primary_span: Option<Span>,
    #[serde(default)]
    pub labels: Vec<DiagnosticLabel>,
}

impl Diagnostic {
    pub fn error(code: impl Into<String>, message: impl Into<String>, span: Option<Span>) -> Self {
        Self {
            code: code.into(),
            severity: Severity::Error,
            message: message.into(),
            primary_span: span,
            labels: Vec::new(),
        }
    }
    pub fn render(&self, source: &str) -> String {
        self.render_with_max_snippet(source, DEFAULT_MAX_DIAGNOSTIC_SNIPPET_BYTES)
    }

    /// Render this diagnostic using the snippet length cap from [`crate::limits::CompileLimits`].
    pub fn render_with_limits(
        &self,
        source: &str,
        limits: &crate::limits::CompileLimits,
    ) -> String {
        self.render_with_max_snippet(source, limits.max_diagnostic_snippet_bytes)
    }

    pub fn render_with_max_snippet(&self, source: &str, max_snippet_bytes: usize) -> String {
        let Some(span) = self.primary_span.map(|s| s.clamp_to(source)) else {
            return format!("{}[{}]: {}", self.severity, self.code, self.message);
        };
        let (line, column) = line_column(source, span.start);
        let snippet = source.get(span.start..span.end).unwrap_or("");
        if snippet.is_empty() {
            format!(
                "{}[{}] at {}:{}: {}",
                self.severity, self.code, line, column, self.message
            )
        } else if snippet.len() > max_snippet_bytes {
            let mut end = max_snippet_bytes.min(snippet.len());
            while end > 0 && !snippet.is_char_boundary(end) {
                end -= 1;
            }
            let truncated = format!("{}...", &snippet[..end]);
            format!(
                "{}[{}] at {}:{}: {} ({:?})",
                self.severity, self.code, line, column, self.message, truncated
            )
        } else {
            format!(
                "{}[{}] at {}:{}: {} ({:?})",
                self.severity, self.code, line, column, self.message, snippet
            )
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
    pub fn render(&self, source: &str) -> String {
        self.render_with_max_snippet(source, DEFAULT_MAX_DIAGNOSTIC_SNIPPET_BYTES)
    }

    /// Render all diagnostics in this bundle using the snippet length cap from
    /// [`crate::limits::CompileLimits`].
    pub fn render_with_limits(
        &self,
        source: &str,
        limits: &crate::limits::CompileLimits,
    ) -> String {
        self.render_with_max_snippet(source, limits.max_diagnostic_snippet_bytes)
    }

    pub fn render_with_max_snippet(&self, source: &str, max_snippet_bytes: usize) -> String {
        self.diagnostics
            .iter()
            .map(|d| d.render_with_max_snippet(source, max_snippet_bytes))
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
    pub fn code(&self) -> &'static str {
        match self {
            Self::UnexpectedChar { .. } | Self::InvalidNumber { .. } => "LQL001",
            Self::UnexpectedEof { .. } | Self::UnclosedString { .. } => "LQL002",
            Self::UnexpectedToken { .. } => "LQL003",
            Self::RecursionLimitExceeded { .. } => "LQL004",
            Self::InputTooLarge { .. } => "LQL005",
            Self::TokenLimitExceeded { .. } => "LQL006",
            Self::CompileTimeout { .. } => "LQL124",
            Self::UnknownFunction { .. } => "LQL101",
            Self::UnknownField { .. } => "LQL102",
            Self::TypeMismatch { .. } => "LQL103",
            Self::InvalidDuration { .. } => "LQL104",
            Self::InvalidAggregation { .. } => "LQL105",
            Self::Compile { .. } => "LQL200",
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
    // Clamp to a valid UTF-8 char boundary before slicing: a caller-supplied
    // offset may land in the middle of a multi-byte character, which would
    // otherwise panic on `&source[..offset]`.
    let offset = Span::empty(byte_offset).clamp_to(source).start;
    let before = &source[..offset];
    let line = before.bytes().filter(|b| *b == b'\n').count() + 1;
    let column = before
        .rsplit('\n')
        .next()
        .map_or(1, |line| line.chars().count() + 1);
    (line, column)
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
    fn diagnostic_render_truncates_oversized_snippets_safely() {
        let long_ascii = "a".repeat(DEFAULT_MAX_DIAGNOSTIC_SNIPPET_BYTES + 100);
        let diag = Diagnostic::error(
            "LQL102",
            "oversized token",
            Some(Span::new(0, long_ascii.len())),
        );
        let rendered = diag.render(&long_ascii);
        assert!(rendered.contains("..."));
        assert!(rendered.len() < long_ascii.len());

        // Multi-byte UTF-8 snippet truncation must never panic and must stay on a char boundary.
        let multibyte = "é日💡".repeat(40);
        let diag = Diagnostic::error(
            "LQL102",
            "multibyte token",
            Some(Span::new(0, multibyte.len())),
        );
        for cap in [0, 1, 2, 3, 4, 5, 10, 17] {
            let rendered = diag.render_with_max_snippet(&multibyte, cap);
            assert!(rendered.contains("..."));
        }

        // Short snippets are rendered verbatim without ellipsis.
        let short = "from events";
        let diag = Diagnostic::error("LQL102", "short", Some(Span::new(5, 11)));
        let rendered = diag.render(short);
        assert!(rendered.contains("\"events\""));
        assert!(!rendered.contains("..."));

        // CompileLimits::max_diagnostic_snippet_bytes governs render_with_limits.
        let tight_limits = crate::limits::CompileLimits {
            max_diagnostic_snippet_bytes: 3,
            ..crate::limits::CompileLimits::default()
        };
        let rendered_diag = diag.render_with_limits(short, &tight_limits);
        assert!(rendered_diag.contains("\"eve...\""));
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
        assert!(rendered.contains("at 2:3:"), "rendered: {rendered}");
        assert!(rendered.contains("\"bogus_stage\""), "rendered: {rendered}");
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
        assert_eq!(diagnostic.code, "LQL003");
        assert_eq!(diagnostic.primary_span, Some(span));
        let rendered = diagnostic.render(source);
        assert!(rendered.contains("at 2:26:"), "rendered was: {rendered}");
        assert!(
            rendered.contains("\"bogus_stage\""),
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
                rendered.contains(&format!("({:?})", ch.to_string())),
                "rendered diagnostic should include full character snippet: {rendered}"
            );
        }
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
}
