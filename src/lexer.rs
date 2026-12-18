use crate::ast::{Duration, DurationUnit};
use crate::error::{Diagnostic, DiagnosticCode, LqlError, Span};
use crate::limits::{CompileBudget, CompileLimits};

#[derive(Debug, Clone, PartialEq)]
pub enum Token {
    // Literals
    StringLit(String),
    IntegerLit(i64),
    FloatLit(f64),
    BoolLit(bool),
    NullLit,
    DurationLit(Duration),

    // Named parameter, written as `$name`
    Parameter(String),

    // Keywords
    Ident(String),
    // Keywords
    From,
    Where,
    Summarize,
    By,
    Sort,
    Limit,
    Offset,
    Distinct,
    Project,
    Extend,
    Top,
    Timeseries,
    As,
    Asc,
    Desc,
    Nulls,
    And,
    Or,
    Not,
    In,
    Between,
    Like,
    NotLike,
    Contains,
    Has,
    StartsWith,
    EndsWith,
    Matches,
    Ago,
    // Aggregation functions
    Count,
    Sum,
    Avg,
    Min,
    Max,
    P50,
    P95,
    P99,
    Percentile,
    DCount,
    First,
    Last,

    // Operators
    Eq,      // =
    Neq,     // !=
    Gt,      // >
    Lt,      // <
    Gte,     // >=
    Lte,     // <=
    Plus,    // +
    Minus,   // -
    Star,    // *
    Slash,   // /
    Percent, // %
    LParen,  // (
    RParen,  // )
    Comma,   // ,
    Dot,     // .

    // Pipe
    Pipe, // |
}

/// A token paired with its half-open UTF-8 byte range in the source.
#[derive(Debug, Clone, PartialEq)]
pub struct SpannedToken {
    pub token: Token,
    pub span: Span,
}

/// Output of error-collecting tokenization.
#[derive(Debug, Clone, PartialEq)]
pub struct LexResult {
    pub tokens: Vec<SpannedToken>,
    pub diagnostics: Vec<Diagnostic>,
}

impl std::fmt::Display for Token {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Token::StringLit(s) => write!(f, "\"{}\"", s),
            Token::IntegerLit(n) => write!(f, "{}", n),
            Token::FloatLit(n) => write!(f, "{}", n),
            Token::BoolLit(b) => write!(f, "{}", b),
            Token::NullLit => f.write_str("null"),
            Token::DurationLit(d) => write!(f, "{}{}", d.value, d.unit),
            Token::Parameter(name) => write!(f, "${}", name),
            Token::Ident(s) => f.write_str(s),
            Token::From => f.write_str("from"),
            Token::Where => f.write_str("where"),
            Token::Summarize => f.write_str("summarize"),
            Token::By => f.write_str("by"),
            Token::Sort => f.write_str("sort"),
            Token::Limit => f.write_str("limit"),
            Token::Offset => f.write_str("offset"),
            Token::Distinct => f.write_str("distinct"),
            Token::Project => f.write_str("project"),
            Token::Extend => f.write_str("extend"),
            Token::Top => f.write_str("top"),
            Token::Timeseries => f.write_str("timeseries"),
            Token::As => f.write_str("as"),
            Token::Asc => f.write_str("asc"),
            Token::Desc => f.write_str("desc"),
            Token::Nulls => f.write_str("nulls"),
            Token::And => f.write_str("and"),
            Token::Or => f.write_str("or"),
            Token::Not => f.write_str("not"),
            Token::In => f.write_str("in"),
            Token::Between => f.write_str("between"),
            Token::Like => f.write_str("=~"),
            Token::NotLike => f.write_str("!~"),
            Token::Contains => f.write_str("contains"),
            Token::Has => f.write_str("has"),
            Token::StartsWith => f.write_str("startswith"),
            Token::EndsWith => f.write_str("endswith"),
            Token::Matches => f.write_str("matches"),
            Token::Ago => f.write_str("ago"),
            Token::Count => f.write_str("count"),
            Token::Sum => f.write_str("sum"),
            Token::Avg => f.write_str("avg"),
            Token::Min => f.write_str("min"),
            Token::Max => f.write_str("max"),
            Token::P50 => f.write_str("p50"),
            Token::P95 => f.write_str("p95"),
            Token::P99 => f.write_str("p99"),
            Token::Percentile => f.write_str("percentile"),
            Token::DCount => f.write_str("dcount"),
            Token::First => f.write_str("first"),
            Token::Last => f.write_str("last"),
            Token::Eq => f.write_str("="),
            Token::Neq => f.write_str("!="),
            Token::Gt => f.write_str(">"),
            Token::Lt => f.write_str("<"),
            Token::Gte => f.write_str(">="),
            Token::Lte => f.write_str("<="),
            Token::Plus => f.write_str("+"),
            Token::Minus => f.write_str("-"),
            Token::Star => f.write_str("*"),
            Token::Slash => f.write_str("/"),
            Token::Percent => f.write_str("%"),
            Token::LParen => f.write_str("("),
            Token::RParen => f.write_str(")"),
            Token::Comma => f.write_str(","),
            Token::Dot => f.write_str("."),
            Token::Pipe => f.write_str("|"),
        }
    }
}

/// Line comment prefix supported by the LQL lexer (`#` only; block comments are not supported).
pub const LINE_COMMENT_PREFIX: &str = "#";

/// Named parameter prefix supported by the LQL lexer (`$name`).
pub const PARAMETER_PREFIX: &str = "$";

/// Category for a symbolic operator in the LQL lexer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SymbolicOperatorCategory {
    Comparison,
    Logical,
    Arithmetic,
    Pipe,
}

/// Single source of truth for a symbolic operator, its category, and token constructor.
#[derive(Debug, Clone, Copy)]
pub struct SymbolicOperatorSpec {
    pub symbol: &'static str,
    pub category: SymbolicOperatorCategory,
    pub token: fn() -> Token,
}

/// All symbolic comparison, logical, arithmetic, and pipe operators recognized by the LQL lexer.
pub const SYMBOLIC_OPERATOR_SPECS: &[SymbolicOperatorSpec] = &[
    SymbolicOperatorSpec {
        symbol: "=",
        category: SymbolicOperatorCategory::Comparison,
        token: || Token::Eq,
    },
    SymbolicOperatorSpec {
        symbol: "!=",
        category: SymbolicOperatorCategory::Comparison,
        token: || Token::Neq,
    },
    SymbolicOperatorSpec {
        symbol: "=~",
        category: SymbolicOperatorCategory::Comparison,
        token: || Token::Like,
    },
    SymbolicOperatorSpec {
        symbol: "!~",
        category: SymbolicOperatorCategory::Comparison,
        token: || Token::NotLike,
    },
    SymbolicOperatorSpec {
        symbol: "<",
        category: SymbolicOperatorCategory::Comparison,
        token: || Token::Lt,
    },
    SymbolicOperatorSpec {
        symbol: "<=",
        category: SymbolicOperatorCategory::Comparison,
        token: || Token::Lte,
    },
    SymbolicOperatorSpec {
        symbol: ">",
        category: SymbolicOperatorCategory::Comparison,
        token: || Token::Gt,
    },
    SymbolicOperatorSpec {
        symbol: ">=",
        category: SymbolicOperatorCategory::Comparison,
        token: || Token::Gte,
    },
    SymbolicOperatorSpec {
        symbol: "&&",
        category: SymbolicOperatorCategory::Logical,
        token: || Token::And,
    },
    SymbolicOperatorSpec {
        symbol: "||",
        category: SymbolicOperatorCategory::Logical,
        token: || Token::Or,
    },
    SymbolicOperatorSpec {
        symbol: "+",
        category: SymbolicOperatorCategory::Arithmetic,
        token: || Token::Plus,
    },
    SymbolicOperatorSpec {
        symbol: "-",
        category: SymbolicOperatorCategory::Arithmetic,
        token: || Token::Minus,
    },
    SymbolicOperatorSpec {
        symbol: "*",
        category: SymbolicOperatorCategory::Arithmetic,
        token: || Token::Star,
    },
    SymbolicOperatorSpec {
        symbol: "/",
        category: SymbolicOperatorCategory::Arithmetic,
        token: || Token::Slash,
    },
    SymbolicOperatorSpec {
        symbol: "%",
        category: SymbolicOperatorCategory::Arithmetic,
        token: || Token::Percent,
    },
    SymbolicOperatorSpec {
        symbol: "|",
        category: SymbolicOperatorCategory::Pipe,
        token: || Token::Pipe,
    },
];

/// Category for a reserved word in the LQL lexer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WordCategory {
    Keyword,
    Operator,
    Aggregate,
}

/// Single source of truth for a reserved word, its aliases, category, and token constructor.
#[derive(Debug, Clone, Copy)]
pub struct WordSpec {
    pub canonical: &'static str,
    pub aliases: &'static [&'static str],
    pub category: WordCategory,
    pub token: fn() -> Token,
}

/// All reserved keywords, infix word operators, canonical aggregates, and their aliases.
pub const WORD_SPECS: &[WordSpec] = &[
    WordSpec {
        canonical: "from",
        aliases: &[],
        category: WordCategory::Keyword,
        token: || Token::From,
    },
    WordSpec {
        canonical: "where",
        aliases: &[],
        category: WordCategory::Keyword,
        token: || Token::Where,
    },
    WordSpec {
        canonical: "summarize",
        aliases: &[],
        category: WordCategory::Keyword,
        token: || Token::Summarize,
    },
    WordSpec {
        canonical: "by",
        aliases: &[],
        category: WordCategory::Keyword,
        token: || Token::By,
    },
    WordSpec {
        canonical: "sort",
        aliases: &["order"],
        category: WordCategory::Keyword,
        token: || Token::Sort,
    },
    WordSpec {
        canonical: "limit",
        aliases: &["take"],
        category: WordCategory::Keyword,
        token: || Token::Limit,
    },
    WordSpec {
        canonical: "offset",
        aliases: &["skip"],
        category: WordCategory::Keyword,
        token: || Token::Offset,
    },
    WordSpec {
        canonical: "distinct",
        aliases: &[],
        category: WordCategory::Keyword,
        token: || Token::Distinct,
    },
    WordSpec {
        canonical: "project",
        aliases: &["select"],
        category: WordCategory::Keyword,
        token: || Token::Project,
    },
    WordSpec {
        canonical: "extend",
        aliases: &[],
        category: WordCategory::Keyword,
        token: || Token::Extend,
    },
    WordSpec {
        canonical: "top",
        aliases: &[],
        category: WordCategory::Keyword,
        token: || Token::Top,
    },
    WordSpec {
        canonical: "timeseries",
        aliases: &["time_series"],
        category: WordCategory::Keyword,
        token: || Token::Timeseries,
    },
    WordSpec {
        canonical: "as",
        aliases: &[],
        category: WordCategory::Keyword,
        token: || Token::As,
    },
    WordSpec {
        canonical: "asc",
        aliases: &["ascending"],
        category: WordCategory::Keyword,
        token: || Token::Asc,
    },
    WordSpec {
        canonical: "desc",
        aliases: &["descending"],
        category: WordCategory::Keyword,
        token: || Token::Desc,
    },
    WordSpec {
        canonical: "nulls",
        aliases: &[],
        category: WordCategory::Keyword,
        token: || Token::Nulls,
    },
    WordSpec {
        canonical: "and",
        aliases: &[],
        category: WordCategory::Keyword,
        token: || Token::And,
    },
    WordSpec {
        canonical: "or",
        aliases: &[],
        category: WordCategory::Keyword,
        token: || Token::Or,
    },
    WordSpec {
        canonical: "not",
        aliases: &[],
        category: WordCategory::Keyword,
        token: || Token::Not,
    },
    WordSpec {
        canonical: "in",
        aliases: &[],
        category: WordCategory::Keyword,
        token: || Token::In,
    },
    WordSpec {
        canonical: "between",
        aliases: &[],
        category: WordCategory::Keyword,
        token: || Token::Between,
    },
    WordSpec {
        canonical: "ago",
        aliases: &[],
        category: WordCategory::Keyword,
        token: || Token::Ago,
    },
    WordSpec {
        canonical: "matches",
        aliases: &["match"],
        category: WordCategory::Operator,
        token: || Token::Matches,
    },
    WordSpec {
        canonical: "contains",
        aliases: &["contain"],
        category: WordCategory::Operator,
        token: || Token::Contains,
    },
    WordSpec {
        canonical: "has",
        aliases: &[],
        category: WordCategory::Operator,
        token: || Token::Has,
    },
    WordSpec {
        canonical: "startswith",
        aliases: &["starts_with"],
        category: WordCategory::Operator,
        token: || Token::StartsWith,
    },
    WordSpec {
        canonical: "endswith",
        aliases: &["ends_with"],
        category: WordCategory::Operator,
        token: || Token::EndsWith,
    },
    WordSpec {
        canonical: "count",
        aliases: &[],
        category: WordCategory::Aggregate,
        token: || Token::Count,
    },
    WordSpec {
        canonical: "sum",
        aliases: &[],
        category: WordCategory::Aggregate,
        token: || Token::Sum,
    },
    WordSpec {
        canonical: "avg",
        aliases: &["average"],
        category: WordCategory::Aggregate,
        token: || Token::Avg,
    },
    WordSpec {
        canonical: "min",
        aliases: &[],
        category: WordCategory::Aggregate,
        token: || Token::Min,
    },
    WordSpec {
        canonical: "max",
        aliases: &[],
        category: WordCategory::Aggregate,
        token: || Token::Max,
    },
    WordSpec {
        canonical: "p50",
        aliases: &["median"],
        category: WordCategory::Aggregate,
        token: || Token::P50,
    },
    WordSpec {
        canonical: "p95",
        aliases: &[],
        category: WordCategory::Aggregate,
        token: || Token::P95,
    },
    WordSpec {
        canonical: "p99",
        aliases: &[],
        category: WordCategory::Aggregate,
        token: || Token::P99,
    },
    WordSpec {
        canonical: "percentile",
        aliases: &["quantile"],
        category: WordCategory::Aggregate,
        token: || Token::Percentile,
    },
    WordSpec {
        canonical: "dcount",
        aliases: &["dcountif"],
        category: WordCategory::Aggregate,
        token: || Token::DCount,
    },
    WordSpec {
        canonical: "first",
        aliases: &[],
        category: WordCategory::Aggregate,
        token: || Token::First,
    },
    WordSpec {
        canonical: "last",
        aliases: &[],
        category: WordCategory::Aggregate,
        token: || Token::Last,
    },
    WordSpec {
        canonical: "true",
        aliases: &[],
        category: WordCategory::Keyword,
        token: || Token::BoolLit(true),
    },
    WordSpec {
        canonical: "false",
        aliases: &[],
        category: WordCategory::Keyword,
        token: || Token::BoolLit(false),
    },
    WordSpec {
        canonical: "null",
        aliases: &["none"],
        category: WordCategory::Keyword,
        token: || Token::NullLit,
    },
];

/// Single source of truth for supported duration literal suffixes.
#[derive(Debug, Clone)]
pub struct DurationUnitSpec {
    pub canonical: &'static str,
    pub aliases: &'static [&'static str],
    pub unit: DurationUnit,
}

/// All supported duration literal units and suffix aliases.
pub const DURATION_UNIT_SPECS: &[DurationUnitSpec] = &[
    DurationUnitSpec {
        canonical: "ms",
        aliases: &[],
        unit: DurationUnit::Milliseconds,
    },
    DurationUnitSpec {
        canonical: "s",
        aliases: &["sec", "secs", "second", "seconds"],
        unit: DurationUnit::Seconds,
    },
    DurationUnitSpec {
        canonical: "m",
        aliases: &["min", "mins", "minute", "minutes"],
        unit: DurationUnit::Minutes,
    },
    DurationUnitSpec {
        canonical: "h",
        aliases: &["hr", "hrs", "hour", "hours"],
        unit: DurationUnit::Hours,
    },
    DurationUnitSpec {
        canonical: "d",
        aliases: &["day", "days"],
        unit: DurationUnit::Days,
    },
    DurationUnitSpec {
        canonical: "w",
        aliases: &["week", "weeks"],
        unit: DurationUnit::Weeks,
    },
];

/// Resolve a case-insensitive duration unit suffix to its [`DurationUnit`].
pub fn parse_duration_unit(unit: &str) -> Option<DurationUnit> {
    DURATION_UNIT_SPECS.iter().find_map(|spec| {
        if spec.canonical.eq_ignore_ascii_case(unit)
            || spec
                .aliases
                .iter()
                .any(|alias| alias.eq_ignore_ascii_case(unit))
        {
            Some(spec.unit.clone())
        } else {
            None
        }
    })
}

fn lookup_word_token(lower: &str) -> Option<Token> {
    WORD_SPECS.iter().find_map(|spec| {
        if spec.canonical == lower || spec.aliases.contains(&lower) {
            Some((spec.token)())
        } else {
            None
        }
    })
}

pub struct Lexer<'a> {
    input: &'a str,
    pos: usize,
    limits: CompileLimits,
    budget: CompileBudget,
}

impl<'a> Lexer<'a> {
    pub fn new(input: &'a str) -> Self {
        Self::with_limits(input, CompileLimits::default())
    }

    pub fn with_limits(input: &'a str, limits: CompileLimits) -> Self {
        let budget = limits.budget();
        Self::with_limits_and_budget(input, limits, budget)
    }

    pub(crate) fn with_limits_and_budget(
        input: &'a str,
        limits: CompileLimits,
        budget: CompileBudget,
    ) -> Self {
        Self {
            input,
            pos: 0,
            limits,
            budget,
        }
    }

    pub(crate) fn into_budget(self) -> CompileBudget {
        self.budget
    }

    #[inline]
    fn bytes(&self) -> &'a [u8] {
        self.input.as_bytes()
    }

    #[inline]
    fn peek_byte(&self) -> Option<u8> {
        self.bytes().get(self.pos).copied()
    }

    #[inline]
    fn peek_char(&self) -> Option<char> {
        self.input.get(self.pos..)?.chars().next()
    }

    #[inline]
    fn next_char(&mut self) -> Option<char> {
        let ch = self.peek_char()?;
        self.pos += ch.len_utf8();
        Some(ch)
    }

    pub fn tokenize(&mut self) -> Result<Vec<Token>, LqlError> {
        self.tokenize_internal(false).map(|(tokens, _)| tokens)
    }

    /// Tokenize input and return tokens with half-open UTF-8 byte spans.
    pub fn tokenize_spanned(&mut self) -> Result<Vec<SpannedToken>, LqlError> {
        let (tokens, spans) = self.tokenize_internal(true)?;
        Ok(tokens
            .into_iter()
            .zip(spans.unwrap_or_default())
            .map(|(token, span)| SpannedToken { token, span })
            .collect())
    }

    /// Tokenize input to the end, recording diagnostics for invalid characters,
    /// invalid numbers, and unterminated strings instead of aborting early.
    pub fn tokenize_recovering(&mut self) -> LexResult {
        let mut tokens = Vec::new();
        let mut diagnostics = Vec::new();
        if let Err(err) = self.limits.check_query_bytes(self.input) {
            diagnostics.push(err.diagnostic());
            return LexResult {
                tokens,
                diagnostics,
            };
        }
        let len = self.input.len();
        while self.pos < len {
            if let Err(err) = self.budget.check() {
                diagnostics.push(err.diagnostic());
                break;
            }
            self.skip_whitespace();
            if self.pos >= len {
                break;
            }
            let token_start = self.pos;
            let token_count = tokens.len();
            let byte = self.bytes()[self.pos];
            if self.matches_str(LINE_COMMENT_PREFIX) {
                let mut timed_out = false;
                while self.pos < len && self.bytes()[self.pos] != b'\n' {
                    self.pos += 1;
                    if (self.pos - token_start).is_multiple_of(1024) {
                        if let Err(err) = self.budget.check() {
                            diagnostics.push(err.diagnostic());
                            timed_out = true;
                            break;
                        }
                    }
                }
                if timed_out {
                    break;
                }
            } else if self.matches_str(PARAMETER_PREFIX) {
                self.pos += PARAMETER_PREFIX.len();
                let start = self.pos;
                while self.pos < len {
                    let b = self.bytes()[self.pos];
                    if b.is_ascii_alphanumeric() || b == b'_' {
                        self.pos += 1;
                    } else {
                        break;
                    }
                }
                if start == self.pos {
                    let ch = self.input[token_start..].chars().next().unwrap_or('$');
                    diagnostics.push(
                        Diagnostic::error(
                            DiagnosticCode::UnexpectedChar,
                            format!("unexpected character '{ch}'"),
                            Some(Span::new(token_start, self.pos)),
                        )
                        .with_note("named parameters must start with '$' followed by a name"),
                    );
                } else {
                    let name = self.input[start..self.pos].to_string();
                    tokens.push(SpannedToken {
                        token: Token::Parameter(name),
                        span: Span::new(token_start, self.pos),
                    });
                }
            } else if byte == b'-' && Self::can_start_unary_minus(tokens.last().map(|t| &t.token)) {
                match self.try_read_unary_min_or_overflow(token_start) {
                    Ok(Some(neg_int)) => {
                        tokens.push(SpannedToken {
                            token: neg_int,
                            span: Span::new(token_start, self.pos),
                        });
                    }
                    Ok(None) => {
                        if let Some(spec) = self.match_symbolic_operator() {
                            self.pos += spec.symbol.len();
                            tokens.push(SpannedToken {
                                token: (spec.token)(),
                                span: Span::new(token_start, self.pos),
                            });
                        }
                    }
                    Err(err) => {
                        diagnostics.push(Diagnostic::error(
                            err.code(),
                            err.to_string(),
                            err.span()
                                .or_else(|| Some(Span::new(token_start, self.pos))),
                        ));
                    }
                }
            } else if let Some(spec) = self.match_symbolic_operator() {
                self.pos += spec.symbol.len();
                tokens.push(SpannedToken {
                    token: (spec.token)(),
                    span: Span::new(token_start, self.pos),
                });
            } else {
                match byte {
                    b'(' => {
                        self.pos += 1;
                        tokens.push(SpannedToken {
                            token: Token::LParen,
                            span: Span::new(token_start, self.pos),
                        });
                    }
                    b')' => {
                        self.pos += 1;
                        tokens.push(SpannedToken {
                            token: Token::RParen,
                            span: Span::new(token_start, self.pos),
                        });
                    }
                    b',' => {
                        self.pos += 1;
                        tokens.push(SpannedToken {
                            token: Token::Comma,
                            span: Span::new(token_start, self.pos),
                        });
                    }
                    b'.' => {
                        self.pos += 1;
                        tokens.push(SpannedToken {
                            token: Token::Dot,
                            span: Span::new(token_start, self.pos),
                        });
                    }
                    b'"' | b'\'' => match self.read_string() {
                        Ok(value) => tokens.push(SpannedToken {
                            token: Token::StringLit(value),
                            span: Span::new(token_start, self.pos),
                        }),
                        Err(err) => {
                            let opening_end = token_start.saturating_add(1).min(len);
                            diagnostics.push(
                                Diagnostic::error(
                                    DiagnosticCode::UnterminatedString,
                                    err.to_string(),
                                    Some(Span::new(token_start, opening_end)),
                                )
                                .with_note("string literal was not closed before end of input"),
                            );
                        }
                    },
                    _ if byte.is_ascii_digit() => match self.read_number() {
                        Ok(token) => tokens.push(SpannedToken {
                            token,
                            span: Span::new(token_start, self.pos),
                        }),
                        Err(err) => {
                            diagnostics.push(Diagnostic::error(
                                err.code(),
                                err.to_string(),
                                err.span()
                                    .or_else(|| Some(Span::new(token_start, self.pos))),
                            ));
                        }
                    },
                    _ if byte.is_ascii_alphabetic() || byte == b'_' => {
                        match self.read_ident_or_keyword() {
                            Ok(token) => tokens.push(SpannedToken {
                                token,
                                span: Span::new(token_start, self.pos),
                            }),
                            Err(err) => {
                                diagnostics.push(Diagnostic::error(
                                    err.code(),
                                    err.to_string(),
                                    Some(Span::new(token_start, self.pos)),
                                ));
                            }
                        }
                    }
                    _ => {
                        let ch = self.next_char().unwrap_or('\u{FFFD}');
                        diagnostics.push(Diagnostic::error(
                            DiagnosticCode::UnexpectedChar,
                            format!("unexpected character '{ch}'"),
                            Some(Span::new(token_start, self.pos)),
                        ));
                    }
                }
            }
            if tokens.len() != token_count && tokens.len() > self.limits.max_tokens {
                tokens.pop();
                diagnostics.push(
                    LqlError::TokenLimitExceeded {
                        max_tokens: self.limits.max_tokens,
                    }
                    .diagnostic(),
                );
                break;
            }
            debug_assert!(
                self.pos > token_start,
                "lexer must make forward progress on every iteration"
            );
        }
        LexResult {
            tokens,
            diagnostics,
        }
    }

    /// Compatibility API returning tokens and a parallel span vector.
    pub fn tokenize_with_spans(&mut self) -> Result<(Vec<Token>, Vec<Span>), LqlError> {
        self.tokenize_internal(true)
            .map(|(tokens, spans)| (tokens, spans.unwrap_or_default()))
    }

    fn tokenize_internal(
        &mut self,
        with_spans: bool,
    ) -> Result<(Vec<Token>, Option<Vec<Span>>), LqlError> {
        self.limits.check_query_bytes(self.input)?;
        let mut tokens = Vec::new();
        let mut token_spans = with_spans.then(Vec::new);
        let len = self.input.len();
        while self.pos < len {
            self.budget.check()?;
            self.skip_whitespace();
            if self.pos >= len {
                break;
            }
            let token_start = self.pos;
            let token_count = tokens.len();
            let byte = self.bytes()[self.pos];
            if self.matches_str(LINE_COMMENT_PREFIX) {
                // Line comment — skip to end of line.
                // `b'\n'` cannot appear inside a multi-byte UTF-8 sequence, so
                // stopping at `b'\n'` or `len` always lands on a char boundary.
                while self.pos < len && self.bytes()[self.pos] != b'\n' {
                    self.pos += 1;
                    if (self.pos - token_start).is_multiple_of(1024) {
                        self.budget.check()?;
                    }
                }
            } else if self.matches_str(PARAMETER_PREFIX) {
                self.pos += PARAMETER_PREFIX.len();
                let start = self.pos;
                while self.pos < len {
                    let b = self.bytes()[self.pos];
                    if b.is_ascii_alphanumeric() || b == b'_' {
                        self.pos += 1;
                    } else {
                        break;
                    }
                }
                if start == self.pos {
                    let ch = self.input[token_start..].chars().next().unwrap_or('$');
                    return Err(LqlError::UnexpectedChar {
                        char: ch,
                        pos: token_start,
                    });
                }
                let name = self.input[start..self.pos].to_string();
                tokens.push(Token::Parameter(name));
            } else if byte == b'-' && Self::can_start_unary_minus(tokens.last()) {
                if let Some(neg_int) = self.try_read_unary_min_or_overflow(token_start)? {
                    tokens.push(neg_int);
                } else if let Some(spec) = self.match_symbolic_operator() {
                    tokens.push((spec.token)());
                    self.pos += spec.symbol.len();
                }
            } else if let Some(spec) = self.match_symbolic_operator() {
                tokens.push((spec.token)());
                self.pos += spec.symbol.len();
            } else {
                match byte {
                    b'(' => {
                        tokens.push(Token::LParen);
                        self.pos += 1;
                    }
                    b')' => {
                        tokens.push(Token::RParen);
                        self.pos += 1;
                    }
                    b',' => {
                        tokens.push(Token::Comma);
                        self.pos += 1;
                    }
                    b'.' => {
                        tokens.push(Token::Dot);
                        self.pos += 1;
                    }
                    b'"' | b'\'' => {
                        tokens.push(Token::StringLit(self.read_string()?));
                    }
                    _ if byte.is_ascii_digit() => {
                        tokens.push(self.read_number()?);
                    }
                    _ if byte.is_ascii_alphabetic() || byte == b'_' => {
                        tokens.push(self.read_ident_or_keyword()?);
                    }
                    _ => {
                        let ch = self.peek_char().unwrap_or('\u{FFFD}');
                        return Err(LqlError::UnexpectedChar {
                            char: ch,
                            pos: token_start,
                        });
                    }
                }
            }
            if tokens.len() != token_count {
                if tokens.len() > self.limits.max_tokens {
                    return Err(LqlError::TokenLimitExceeded {
                        max_tokens: self.limits.max_tokens,
                    });
                }
                if let Some(spans) = token_spans.as_mut() {
                    spans.push(Span::new(token_start, self.pos));
                }
            }
        }
        Ok((tokens, token_spans))
    }

    fn skip_whitespace(&mut self) {
        let bytes = self.bytes();
        while self.pos < bytes.len() && bytes[self.pos].is_ascii_whitespace() {
            self.pos += 1;
        }
    }

    #[inline]
    fn matches_str(&self, expected: &str) -> bool {
        self.input[self.pos..].starts_with(expected)
    }

    fn match_symbolic_operator(&self) -> Option<&'static SymbolicOperatorSpec> {
        SYMBOLIC_OPERATOR_SPECS
            .iter()
            .filter(|spec| self.matches_str(spec.symbol))
            .max_by_key(|spec| spec.symbol.len())
    }
    fn read_string(&mut self) -> Result<String, LqlError> {
        let quote_start = self.pos;
        let quote = self.bytes()[self.pos];
        let quote_char = quote as char;
        self.pos += 1; // skip opening quote
        let mut result = String::new();
        let mut chunk_start = self.pos;
        let len = self.input.len();
        while self.pos < len {
            let b = self.bytes()[self.pos];
            if b == quote {
                result.push_str(&self.input[chunk_start..self.pos]);
                self.pos += 1; // skip closing quote
                return Ok(result);
            }
            if b == b'\\' && self.pos + 1 < len {
                result.push_str(&self.input[chunk_start..self.pos]);
                self.pos += 1; // skip backslash
                if let Some(escaped) = self.next_char() {
                    match escaped {
                        'n' => result.push('\n'),
                        't' => result.push('\t'),
                        '\\' => result.push('\\'),
                        c if c == quote_char => result.push(c),
                        c => {
                            result.push('\\');
                            result.push(c);
                        }
                    }
                }
                chunk_start = self.pos;
            } else {
                // Advance past the current byte (or multi-byte UTF-8 sequence).
                // Neither `quote` nor `b'\\'` can occur as a UTF-8 continuation byte.
                self.pos += 1;
                if (self.pos - chunk_start).is_multiple_of(1024) {
                    self.budget.check()?;
                }
            }
        }
        Err(LqlError::UnclosedString {
            span: Span::new(quote_start, quote_start + quote_char.len_utf8()),
        })
    }

    fn can_start_unary_minus(prev: Option<&Token>) -> bool {
        !matches!(
            prev,
            Some(
                Token::Ident(_)
                    | Token::IntegerLit(_)
                    | Token::FloatLit(_)
                    | Token::StringLit(_)
                    | Token::BoolLit(_)
                    | Token::NullLit
                    | Token::DurationLit(_)
                    | Token::Parameter(_)
                    | Token::RParen
            )
        )
    }

    /// When `-` is in unary position and followed by an integer literal, fold
    /// `-9223372036854775808` (`i64::MIN`) directly into `Token::IntegerLit(i64::MIN)`
    /// and reject literals below `i64::MIN`. Smaller negative integers, floats,
    /// and durations leave `-` as `Token::Minus` to preserve existing tokenization.
    fn try_read_unary_min_or_overflow(
        &mut self,
        minus_start_byte: usize,
    ) -> Result<Option<Token>, LqlError> {
        let bytes = self.bytes();
        let len = bytes.len();
        let mut peek = self.pos + 1;
        while peek < len && bytes[peek].is_ascii_whitespace() {
            peek += 1;
        }
        if peek >= len || !bytes[peek].is_ascii_digit() {
            return Ok(None);
        }
        let digits_start = peek;
        while peek < len && bytes[peek].is_ascii_digit() {
            peek += 1;
        }
        let digits_end = peek;
        // Let float literals and valid duration literals tokenize normally.
        if digits_end < len && bytes[digits_end] == b'.' {
            return Ok(None);
        }
        if digits_end < len && bytes[digits_end].is_ascii_alphabetic() {
            let mut unit_end = digits_end;
            while unit_end < len && bytes[unit_end].is_ascii_alphabetic() {
                unit_end += 1;
            }
            let unit = &self.input[digits_end..unit_end];
            if parse_duration_unit(unit).is_some() {
                return Ok(None);
            }
        }
        let digits = &self.input[digits_start..digits_end];
        let neg_text = format!("-{digits}");
        match neg_text.parse::<i64>() {
            Ok(i64::MIN) => {
                self.pos = digits_end;
                Ok(Some(Token::IntegerLit(i64::MIN)))
            }
            Ok(_) => Ok(None),
            Err(_) => {
                self.pos = digits_end;
                Err(LqlError::InvalidNumber {
                    literal: neg_text,
                    span: Span::new(minus_start_byte, self.pos),
                })
            }
        }
    }

    fn read_number(&mut self) -> Result<Token, LqlError> {
        let start = self.pos;
        let len = self.input.len();
        while self.pos < len && self.bytes()[self.pos].is_ascii_digit() {
            self.pos += 1;
        }
        // Check for duration suffix (1h, 30m, 7d, etc.)
        if self.pos < len && self.bytes()[self.pos].is_ascii_alphabetic() {
            let unit_start = self.pos;
            while self.pos < len && self.bytes()[self.pos].is_ascii_alphabetic() {
                self.pos += 1;
            }
            let num_text = &self.input[start..unit_start];
            let unit = &self.input[unit_start..self.pos];
            if let Some(duration_unit) = parse_duration_unit(unit) {
                let end = self.pos;
                let value = num_text
                    .parse::<u64>()
                    .map_err(|_| LqlError::InvalidDuration {
                        input: self.input[start..end].to_string(),
                        span: Span::new(start, end),
                    })?;
                return Ok(Token::DurationLit(Duration {
                    value,
                    unit: duration_unit,
                }));
            }
            // Not a valid duration — rewind before the suffix so float parsing
            // never consumes trailing letters, and treat as number + identifier.
            self.pos = unit_start;
            let text = &self.input[start..self.pos];
            return text.parse::<i64>().map(Token::IntegerLit).map_err(|_| {
                LqlError::InvalidNumber {
                    literal: text.to_string(),
                    span: Span::new(start, self.pos),
                }
            });
        }
        // Check for float
        if self.peek_byte() == Some(b'.') {
            self.pos += 1;
            while self.pos < len && self.bytes()[self.pos].is_ascii_digit() {
                self.pos += 1;
            }
            let end = self.pos;
            let text = &self.input[start..end];
            let value = text.parse::<f64>().map_err(|_| LqlError::InvalidNumber {
                literal: text.to_string(),
                span: Span::new(start, end),
            })?;
            if !value.is_finite() {
                return Err(LqlError::Compile {
                    message: format!("float literal '{text}' is out of range (non-finite)"),
                    span: Some(Span::new(start, end)),
                });
            }
            return Ok(Token::FloatLit(value));
        }
        let text = &self.input[start..self.pos];
        text.parse::<i64>()
            .map(Token::IntegerLit)
            .map_err(|_| LqlError::InvalidNumber {
                literal: text.to_string(),
                span: Span::new(start, self.pos),
            })
    }

    fn read_ident_or_keyword(&mut self) -> Result<Token, LqlError> {
        let start = self.pos;
        let len = self.input.len();
        while self.pos < len {
            let b = self.bytes()[self.pos];
            if b.is_ascii_alphanumeric() || b == b'_' {
                self.pos += 1;
            } else {
                break;
            }
        }
        let word = &self.input[start..self.pos];
        if let Some(keyword) = match_keyword(word) {
            return Ok(keyword);
        }
        Ok(Token::Ident(word.to_string()))
    }
}

fn match_keyword(word: &str) -> Option<Token> {
    let mut lower_buf = [0u8; 16];
    if word.len() > lower_buf.len() {
        return None;
    }
    for (dst, &src) in lower_buf.iter_mut().zip(word.as_bytes()) {
        *dst = src.to_ascii_lowercase();
    }
    let lower = std::str::from_utf8(&lower_buf[..word.len()]).ok()?;
    lookup_word_token(lower)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tokenize(input: &str) -> Vec<Token> {
        Lexer::new(input).tokenize().unwrap()
    }

    #[test]
    fn basic_pipeline() {
        let tokens = tokenize(r#"from events | where level = "error" | limit 10"#);
        assert_eq!(tokens[0], Token::From);
        assert_eq!(tokens[1], Token::Ident("events".into()));
        assert_eq!(tokens[2], Token::Pipe);
        assert_eq!(tokens[3], Token::Where);
        assert_eq!(tokens[4], Token::Ident("level".into()));
        assert_eq!(tokens[5], Token::Eq);
        assert_eq!(tokens[6], Token::StringLit("error".into()));
        assert_eq!(tokens[7], Token::Pipe);
        assert_eq!(tokens[8], Token::Limit);
        assert_eq!(tokens[9], Token::IntegerLit(10));
    }

    #[test]
    fn duration_literal() {
        let tokens = tokenize("1h");
        assert_eq!(
            tokens[0],
            Token::DurationLit(Duration {
                value: 1,
                unit: DurationUnit::Hours
            })
        );
    }

    #[test]
    fn comparison_operators() {
        let tokens = tokenize("a >= 1 and b != 2 or c < 3");
        assert_eq!(tokens[1], Token::Gte);
        assert_eq!(tokens[3], Token::And);
        assert_eq!(tokens[5], Token::Neq);
        assert_eq!(tokens[7], Token::Or);
        assert_eq!(tokens[9], Token::Lt);
    }

    #[test]
    fn string_with_escape() {
        let tokens = tokenize(r#""hello\nworld""#);
        assert_eq!(tokens[0], Token::StringLit("hello\nworld".into()));
    }

    #[test]
    fn nested_field() {
        let tokens = tokenize("user.name");
        assert_eq!(tokens[0], Token::Ident("user".into()));
        assert_eq!(tokens[1], Token::Dot);
        assert_eq!(tokens[2], Token::Ident("name".into()));
    }

    #[test]
    fn token_spans_are_utf8_byte_offsets() {
        let input = "from events # café\n | where message = \"é\"";
        let spanned = Lexer::new(input).tokenize_spanned().unwrap();
        let message = spanned
            .iter()
            .find(|token| token.token == Token::Ident("message".into()))
            .unwrap();
        assert_eq!(&input[message.span.start..message.span.end], "message");
        let literal = spanned
            .iter()
            .find(|token| token.token == Token::StringLit("é".into()))
            .unwrap();
        assert_eq!(&input[literal.span.start..literal.span.end], "\"é\"");
        assert_eq!(literal.span.end - literal.span.start, 4);
        assert!(spanned
            .iter()
            .all(|token| input.is_char_boundary(token.span.start)
                && input.is_char_boundary(token.span.end)));

        let (tokens, spans) = Lexer::new(input).tokenize_with_spans().unwrap();
        assert_eq!(
            tokens,
            spanned
                .iter()
                .map(|token| token.token.clone())
                .collect::<Vec<_>>()
        );
        assert_eq!(
            spans,
            spanned.iter().map(|token| token.span).collect::<Vec<_>>()
        );
    }

    #[test]
    fn read_number_errors_report_utf8_byte_offsets_after_multibyte_chars() {
        let overflow = "99999999999999999999999999999";
        let input = format!("from events # café 日 💡\n| take {overflow}");
        let expected_start = input.find(overflow).unwrap();
        let expected_end = expected_start + overflow.len();

        // Fail-fast tokenize() must report the exact UTF-8 byte span, not char index.
        let err = Lexer::new(&input).tokenize().unwrap_err();
        match err {
            LqlError::InvalidNumber { span, .. } => {
                assert_eq!(span, Span::new(expected_start, expected_end));
                assert!(input.is_char_boundary(span.start));
                assert_eq!(&input[span.start..span.end], overflow);
            }
            other => panic!("expected InvalidNumber, got {other:?}"),
        }

        // Recovering mode must report the full offending number span.
        let lexed = Lexer::new(&input).tokenize_recovering();
        assert_eq!(lexed.diagnostics.len(), 1);
        let span = lexed.diagnostics[0].primary_span.unwrap();
        assert_eq!(span, Span::new(expected_start, expected_end));
        assert_eq!(&input[span.start..span.end], overflow);
    }

    #[test]
    fn tokenize_recovering_collects_multiple_errors_and_continues_to_eof() {
        let input =
            "from events | @ where service = \"ok\" | ~ take 5 | where msg = \"unterminated";
        let lexed = Lexer::new(input).tokenize_recovering();
        assert_eq!(lexed.diagnostics.len(), 3);

        // 1. Invalid '@'
        let at_pos = input.find('@').unwrap();
        assert_eq!(lexed.diagnostics[0].code, DiagnosticCode::UnexpectedChar);
        assert_eq!(
            lexed.diagnostics[0].primary_span,
            Some(Span::new(at_pos, at_pos + 1))
        );

        // 2. Invalid '~'
        let tilde_pos = input.find('~').unwrap();
        assert_eq!(lexed.diagnostics[1].code, DiagnosticCode::UnexpectedChar);
        assert_eq!(
            lexed.diagnostics[1].primary_span,
            Some(Span::new(tilde_pos, tilde_pos + 1))
        );

        // 3. Unterminated string with opening quote span
        let quote_pos = input.rfind('"').unwrap();
        assert_eq!(
            lexed.diagnostics[2].code,
            DiagnosticCode::UnterminatedString
        );
        assert_eq!(
            lexed.diagnostics[2].primary_span,
            Some(Span::new(quote_pos, quote_pos + 1))
        );

        // Valid tokens between and after errors are still produced.
        assert!(lexed.tokens.iter().any(|t| t.token == Token::Limit));
        assert!(lexed.tokens.iter().any(|t| t.token == Token::IntegerLit(5)));
    }

    #[test]
    fn streaming_lexer_handles_multibyte_escapes_and_error_offsets() {
        let input = "from events | where message = \"hé\\n💡\" # こんにちは\n| where @";
        let err = Lexer::new(input).tokenize_spanned().unwrap_err();
        let expected_pos = input.rfind('@').unwrap();
        match err {
            LqlError::UnexpectedChar { char: '@', pos } => assert_eq!(pos, expected_pos),
            other => panic!("expected UnexpectedChar('@', {expected_pos}), got {other:?}"),
        }

        let valid = "from events | where message = \"hé\\n💡\" and duration_ms >= 15ms";
        let spanned = Lexer::new(valid).tokenize_spanned().unwrap();
        let lit = spanned
            .iter()
            .find(|t| matches!(t.token, Token::StringLit(_)))
            .unwrap();
        assert_eq!(lit.token, Token::StringLit("hé\n💡".into()));
        assert_eq!(&valid[lit.span.start..lit.span.end], "\"hé\\n💡\"");
    }

    #[test]
    fn lexer_enforces_query_bytes_token_count_and_timeout_limits() {
        let byte_limits = CompileLimits {
            max_query_bytes: 10,
            ..CompileLimits::default()
        };
        let err = Lexer::with_limits("from events | limit 10", byte_limits)
            .tokenize()
            .unwrap_err();
        assert!(matches!(err, LqlError::InputTooLarge { max_bytes: 10, .. }));
        assert_eq!(err.code(), DiagnosticCode::InputTooLarge);
        assert_eq!(err.code().legacy_code(), "LQL005");

        let token_limits = CompileLimits {
            max_tokens: 3,
            ..CompileLimits::default()
        };
        let err = Lexer::with_limits("from events | limit 10", token_limits)
            .tokenize()
            .unwrap_err();
        assert!(matches!(
            err,
            LqlError::TokenLimitExceeded { max_tokens: 3 }
        ));
        assert_eq!(err.code(), DiagnosticCode::TokenLimitExceeded);
        assert_eq!(err.code().legacy_code(), "LQL006");

        let budget = CompileBudget::with_step_budget(5, 2);
        let err = Lexer::with_limits_and_budget(
            "from events | where level = \"error\" | limit 10",
            CompileLimits::default(),
            budget,
        )
        .tokenize()
        .unwrap_err();
        assert!(matches!(err, LqlError::CompileTimeout { max_time_ms: 5 }));
        assert_eq!(err.code(), DiagnosticCode::CompileTimeout);
        assert_eq!(err.code().legacy_code(), "LQL124");
    }

    #[test]
    fn rejects_non_finite_float_literals() {
        let huge_float = format!("{}.0", "9".repeat(400));
        let err = Lexer::new(&huge_float)
            .tokenize()
            .expect_err("overflowing float must be rejected");
        assert!(matches!(err, LqlError::Compile { .. }), "{err:?}");
        assert!(err.to_string().contains("non-finite"), "{err}");
    }

    #[test]
    fn handles_i64_min_and_rejects_integer_overflow() {
        assert_eq!(
            tokenize("-9223372036854775808"),
            vec![Token::IntegerLit(i64::MIN)]
        );
        assert_eq!(
            tokenize("where duration_ms = -9223372036854775808"),
            vec![
                Token::Where,
                Token::Ident("duration_ms".into()),
                Token::Eq,
                Token::IntegerLit(i64::MIN),
            ]
        );
        assert_eq!(
            tokenize("where duration_ms = - 9223372036854775808"),
            vec![
                Token::Where,
                Token::Ident("duration_ms".into()),
                Token::Eq,
                Token::IntegerLit(i64::MIN),
            ]
        );
        assert_eq!(
            tokenize("a - -9223372036854775808"),
            vec![
                Token::Ident("a".into()),
                Token::Minus,
                Token::IntegerLit(i64::MIN),
            ]
        );
        // Binary subtraction must remain intact.
        assert_eq!(
            tokenize("a - 1"),
            vec![Token::Ident("a".into()), Token::Minus, Token::IntegerLit(1)]
        );
        assert_eq!(
            tokenize("a-1"),
            vec![Token::Ident("a".into()), Token::Minus, Token::IntegerLit(1)]
        );
        assert_eq!(
            tokenize("1-1"),
            vec![Token::IntegerLit(1), Token::Minus, Token::IntegerLit(1)]
        );
        // i64::MAX succeeds; i64::MAX + 1 and i64::MIN - 1 fail cleanly.
        assert_eq!(
            tokenize("9223372036854775807"),
            vec![Token::IntegerLit(i64::MAX)]
        );
        assert!(matches!(
            Lexer::new("9223372036854775808").tokenize(),
            Err(LqlError::InvalidNumber { .. })
        ));
        assert!(matches!(
            Lexer::new("-9223372036854775809").tokenize(),
            Err(LqlError::InvalidNumber { .. })
        ));
        // Binary subtraction followed by i64::MAX + 1 must fail.
        assert!(matches!(
            Lexer::new("0 - 9223372036854775808").tokenize(),
            Err(LqlError::InvalidNumber { .. })
        ));
    }

    #[test]
    fn duration_overflow_returns_invalid_duration_and_non_duration_suffix_rewinds() {
        let err = Lexer::new("999999999999999999999999h")
            .tokenize()
            .expect_err("u64 duration overflow must return InvalidDuration");
        assert!(matches!(err, LqlError::InvalidDuration { .. }), "{err:?}");

        // Overflowing integer followed by non-duration letters and a dot must
        // rewind before the letters instead of letting float parsing consume them.
        let err = Lexer::new("999999999999999999999999foo.5")
            .tokenize()
            .expect_err("overflowing integer with non-duration suffix must fail");
        assert!(matches!(err, LqlError::InvalidNumber { .. }), "{err:?}");
        assert!(err.to_string().contains("invalid numeric literal"), "{err}");
    }

    #[test]
    fn sort_nulls_keywords() {
        let tokens =
            tokenize("from events | sort duration_ms desc nulls first, event_id asc nulls last");
        assert!(tokens.contains(&Token::Nulls));
        assert!(tokens.contains(&Token::First));
        assert!(tokens.contains(&Token::Last));
    }

    #[test]
    fn read_number_overflow_with_unknown_suffix_reports_utf8_byte_offset() {
        // 9223372036854775808 is i64::MAX + 1 (valid u64, overflows i64), hitting
        // the unknown-duration-suffix fallback branch in Lexer::read_number.
        let num = "9223372036854775808";
        let input = format!("from events | where message = \"café💡\" and duration_ms = {num}xyz");
        let expected_byte_pos = input.find(num).unwrap();
        let err = Lexer::new(&input).tokenize_spanned().unwrap_err();
        match &err {
            LqlError::InvalidNumber { literal, span } => {
                assert_eq!(literal, num);
                assert_eq!(
                    *span,
                    Span::new(expected_byte_pos, expected_byte_pos + num.len())
                );
            }
            other => panic!("expected InvalidNumber for suffix overflow, got {other:?}"),
        }
        let span = err.span().unwrap();
        assert!(input.is_char_boundary(span.start));
        assert!(input.is_char_boundary(span.end));
        assert_eq!(&input[span.start..span.end], num);
    }

    #[test]
    fn multibyte_unexpected_char_span_matches_char_boundaries() {
        let input = "from events | where message = \"é\" and 💡";
        let expected_byte_pos = input.find('💡').unwrap();
        let err = Lexer::new(input).tokenize_spanned().unwrap_err();
        match &err {
            LqlError::UnexpectedChar { char: '💡', pos } => {
                assert_eq!(*pos, expected_byte_pos);
            }
            other => panic!("expected UnexpectedChar for emoji, got {other:?}"),
        }
        let span = err.span().unwrap();
        assert!(input.is_char_boundary(span.start));
        assert!(input.is_char_boundary(span.end));
        assert_eq!(&input[span.start..span.end], "💡");
    }

    #[test]
    fn token_display_formats_every_variant_as_lql_without_debug_names() {
        let cases: Vec<(Token, &str)> = vec![
            (Token::StringLit("hello".into()), "\"hello\""),
            (Token::IntegerLit(42), "42"),
            (Token::FloatLit(3.5), "3.5"),
            (Token::BoolLit(true), "true"),
            (Token::BoolLit(false), "false"),
            (Token::NullLit, "null"),
            (
                Token::DurationLit(Duration {
                    value: 500,
                    unit: DurationUnit::Milliseconds,
                }),
                "500ms",
            ),
            (
                Token::DurationLit(Duration {
                    value: 10,
                    unit: DurationUnit::Seconds,
                }),
                "10s",
            ),
            (
                Token::DurationLit(Duration {
                    value: 5,
                    unit: DurationUnit::Minutes,
                }),
                "5m",
            ),
            (
                Token::DurationLit(Duration {
                    value: 1,
                    unit: DurationUnit::Hours,
                }),
                "1h",
            ),
            (
                Token::DurationLit(Duration {
                    value: 7,
                    unit: DurationUnit::Days,
                }),
                "7d",
            ),
            (
                Token::DurationLit(Duration {
                    value: 2,
                    unit: DurationUnit::Weeks,
                }),
                "2w",
            ),
            (Token::Parameter("service".into()), "$service"),
            (Token::Ident("events".into()), "events"),
            (Token::From, "from"),
            (Token::Where, "where"),
            (Token::Summarize, "summarize"),
            (Token::By, "by"),
            (Token::Sort, "sort"),
            (Token::Limit, "limit"),
            (Token::Offset, "offset"),
            (Token::Distinct, "distinct"),
            (Token::Project, "project"),
            (Token::Extend, "extend"),
            (Token::Top, "top"),
            (Token::Timeseries, "timeseries"),
            (Token::As, "as"),
            (Token::Asc, "asc"),
            (Token::Desc, "desc"),
            (Token::Nulls, "nulls"),
            (Token::And, "and"),
            (Token::Or, "or"),
            (Token::Not, "not"),
            (Token::In, "in"),
            (Token::Between, "between"),
            (Token::Like, "=~"),
            (Token::NotLike, "!~"),
            (Token::Contains, "contains"),
            (Token::Has, "has"),
            (Token::StartsWith, "startswith"),
            (Token::EndsWith, "endswith"),
            (Token::Matches, "matches"),
            (Token::Ago, "ago"),
            (Token::Count, "count"),
            (Token::Sum, "sum"),
            (Token::Avg, "avg"),
            (Token::Min, "min"),
            (Token::Max, "max"),
            (Token::P50, "p50"),
            (Token::P95, "p95"),
            (Token::P99, "p99"),
            (Token::Percentile, "percentile"),
            (Token::DCount, "dcount"),
            (Token::First, "first"),
            (Token::Last, "last"),
            (Token::Eq, "="),
            (Token::Neq, "!="),
            (Token::Gt, ">"),
            (Token::Lt, "<"),
            (Token::Gte, ">="),
            (Token::Lte, "<="),
            (Token::Plus, "+"),
            (Token::Minus, "-"),
            (Token::Star, "*"),
            (Token::Slash, "/"),
            (Token::Percent, "%"),
            (Token::LParen, "("),
            (Token::RParen, ")"),
            (Token::Comma, ","),
            (Token::Dot, "."),
            (Token::Pipe, "|"),
        ];

        let forbidden_variant_names = [
            "Pipe",
            "RParen",
            "LParen",
            "Eq",
            "Neq",
            "Gt",
            "Lt",
            "Gte",
            "Lte",
            "Where",
            "From",
            "Hours",
            "Minutes",
            "Seconds",
            "Milliseconds",
            "Days",
            "Weeks",
            "StringLit",
            "IntegerLit",
            "FloatLit",
            "BoolLit",
            "NullLit",
            "DurationLit",
            "NotLike",
            "StartsWith",
            "EndsWith",
            "DCount",
        ];

        for (token, expected) in &cases {
            let formatted = token.to_string();
            assert_eq!(formatted, *expected, "unexpected Display for {token:?}");
            for forbidden in forbidden_variant_names {
                assert!(
                    !formatted.contains(forbidden),
                    "Display for {token:?} leaked Rust variant name {forbidden}: {formatted}"
                );
            }
        }
    }

    #[test]
    fn unclosed_string_reports_opening_quote_utf8_span() {
        for (quote, input) in [
            ('"', "from events # café\n| where message = \"unterminated"),
            ('\'', "from events # café\n| where message = 'unterminated"),
        ] {
            let err = Lexer::new(input).tokenize_spanned().unwrap_err();
            let diag = err.diagnostic();
            assert_eq!(diag.code, DiagnosticCode::UnterminatedString);
            assert!(
                diag.message.contains("unclosed string"),
                "expected unclosed string message, got: {}",
                diag.message
            );
            let span = diag.primary_span.expect("unclosed string must have a span");
            let expected_start = input.find(quote).unwrap();
            assert_eq!(span, Span::new(expected_start, expected_start + 1));
            assert_eq!(&input[span.start..span.end], quote.to_string());
        }
    }

    #[test]
    fn overflowing_number_after_multibyte_utf8_reports_exact_span() {
        let huge = "999999999999999999999999999999";
        let input = format!("from events # café\n| where status = {huge}");
        let err = Lexer::new(&input).tokenize_spanned().unwrap_err();
        let diag = err.diagnostic();
        assert_eq!(diag.code, DiagnosticCode::InvalidNumber);
        assert!(
            diag.message.contains("invalid numeric literal"),
            "unexpected message: {}",
            diag.message
        );
        assert!(!diag.message.contains("'0'"));
        assert!(!diag.message.contains("'.'"));
        let span = diag.primary_span.expect("invalid number must have a span");
        let expected_start = input.find(huge).unwrap();
        assert_eq!(span, Span::new(expected_start, expected_start + huge.len()));
        assert_eq!(&input[span.start..span.end], huge);
    }

    #[test]
    fn unexpected_multibyte_char_spans_full_utf8_sequence() {
        let input = "from events # café\n| where status = €";
        let err = Lexer::new(input).tokenize_spanned().unwrap_err();
        let diag = err.diagnostic();
        assert_eq!(diag.code, DiagnosticCode::UnexpectedChar);
        let span = diag.primary_span.expect("unexpected char must have a span");
        let expected_start = input.find('€').unwrap();
        assert_eq!(
            span,
            Span::new(expected_start, expected_start + '€'.len_utf8())
        );
        assert_eq!(&input[span.start..span.end], "€");
        let rendered = diag.render(input);
        assert!(rendered.contains("error[LQL0001]: unexpected character '€'"));
        assert!(rendered.contains("--> 2:18"));
        assert!(rendered.contains("| where status = €"));
    }
}
