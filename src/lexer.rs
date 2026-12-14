use crate::ast::{Duration, DurationUnit};
use crate::error::{Diagnostic, DiagnosticCode, LqlError, Span};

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

pub struct Lexer {
    input: Vec<char>,
    byte_offsets: Vec<usize>,
    input_byte_len: usize,
    pos: usize,
}

impl Lexer {
    pub fn new(input: &str) -> Self {
        Self {
            input: input.chars().collect(),
            byte_offsets: input.char_indices().map(|(offset, _)| offset).collect(),
            input_byte_len: input.len(),
            pos: 0,
        }
    }

    fn byte_offset_at(&self, char_index: usize) -> usize {
        self.byte_offsets
            .get(char_index)
            .copied()
            .unwrap_or(self.input_byte_len)
    }

    fn byte_pos(&self) -> usize {
        self.byte_offset_at(self.pos)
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
        while self.pos < self.input.len() {
            self.skip_whitespace();
            if self.pos >= self.input.len() {
                break;
            }
            let start_char = self.pos;
            let token_start = self.byte_offset_at(start_char);
            let ch = self.input[self.pos];
            match ch {
                '$' => {
                    self.pos += 1;
                    let start = self.pos;
                    while self.pos < self.input.len()
                        && (self.input[self.pos].is_ascii_alphanumeric()
                            || self.input[self.pos] == '_')
                    {
                        self.pos += 1;
                    }
                    if start == self.pos {
                        diagnostics.push(
                            Diagnostic::error(
                                DiagnosticCode::UnexpectedChar,
                                "unexpected character '$'",
                                Some(Span::new(token_start, self.byte_pos())),
                            )
                            .with_note("named parameters must start with '$' followed by a name"),
                        );
                    } else {
                        let name: String = self.input[start..self.pos].iter().collect();
                        tokens.push(SpannedToken {
                            token: Token::Parameter(name),
                            span: Span::new(token_start, self.byte_pos()),
                        });
                    }
                }
                '|' => {
                    let token = if self.peek_ahead(1) == Some('|') {
                        self.pos += 2;
                        Token::Or
                    } else {
                        self.pos += 1;
                        Token::Pipe
                    };
                    tokens.push(SpannedToken {
                        token,
                        span: Span::new(token_start, self.byte_pos()),
                    });
                }
                '(' => {
                    self.pos += 1;
                    tokens.push(SpannedToken {
                        token: Token::LParen,
                        span: Span::new(token_start, self.byte_pos()),
                    });
                }
                ')' => {
                    self.pos += 1;
                    tokens.push(SpannedToken {
                        token: Token::RParen,
                        span: Span::new(token_start, self.byte_pos()),
                    });
                }
                ',' => {
                    self.pos += 1;
                    tokens.push(SpannedToken {
                        token: Token::Comma,
                        span: Span::new(token_start, self.byte_pos()),
                    });
                }
                '.' => {
                    self.pos += 1;
                    tokens.push(SpannedToken {
                        token: Token::Dot,
                        span: Span::new(token_start, self.byte_pos()),
                    });
                }
                '+' => {
                    self.pos += 1;
                    tokens.push(SpannedToken {
                        token: Token::Plus,
                        span: Span::new(token_start, self.byte_pos()),
                    });
                }
                '-' => {
                    self.pos += 1;
                    tokens.push(SpannedToken {
                        token: Token::Minus,
                        span: Span::new(token_start, self.byte_pos()),
                    });
                }
                '*' => {
                    self.pos += 1;
                    tokens.push(SpannedToken {
                        token: Token::Star,
                        span: Span::new(token_start, self.byte_pos()),
                    });
                }
                '/' => {
                    self.pos += 1;
                    tokens.push(SpannedToken {
                        token: Token::Slash,
                        span: Span::new(token_start, self.byte_pos()),
                    });
                }
                '%' => {
                    self.pos += 1;
                    tokens.push(SpannedToken {
                        token: Token::Percent,
                        span: Span::new(token_start, self.byte_pos()),
                    });
                }
                '=' => {
                    let token = if self.peek_ahead(1) == Some('~') {
                        self.pos += 2;
                        Token::Like
                    } else {
                        self.pos += 1;
                        Token::Eq
                    };
                    tokens.push(SpannedToken {
                        token,
                        span: Span::new(token_start, self.byte_pos()),
                    });
                }
                '!' => {
                    if self.peek_ahead(1) == Some('=') {
                        self.pos += 2;
                        tokens.push(SpannedToken {
                            token: Token::Neq,
                            span: Span::new(token_start, self.byte_pos()),
                        });
                    } else if self.peek_ahead(1) == Some('~') {
                        self.pos += 2;
                        tokens.push(SpannedToken {
                            token: Token::NotLike,
                            span: Span::new(token_start, self.byte_pos()),
                        });
                    } else {
                        self.pos += 1;
                        diagnostics.push(Diagnostic::error(
                            DiagnosticCode::UnexpectedChar,
                            "unexpected character '!'",
                            Some(Span::new(token_start, self.byte_pos())),
                        ));
                    }
                }
                '>' => {
                    let token = if self.peek_ahead(1) == Some('=') {
                        self.pos += 2;
                        Token::Gte
                    } else {
                        self.pos += 1;
                        Token::Gt
                    };
                    tokens.push(SpannedToken {
                        token,
                        span: Span::new(token_start, self.byte_pos()),
                    });
                }
                '<' => {
                    let token = if self.peek_ahead(1) == Some('=') {
                        self.pos += 2;
                        Token::Lte
                    } else {
                        self.pos += 1;
                        Token::Lt
                    };
                    tokens.push(SpannedToken {
                        token,
                        span: Span::new(token_start, self.byte_pos()),
                    });
                }
                '"' | '\'' => match self.read_string() {
                    Ok(value) => tokens.push(SpannedToken {
                        token: Token::StringLit(value),
                        span: Span::new(token_start, self.byte_pos()),
                    }),
                    Err(err) => {
                        let opening_end = self.byte_offset_at(start_char + 1);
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
                '&' if self.peek_ahead(1) == Some('&') => {
                    self.pos += 2;
                    tokens.push(SpannedToken {
                        token: Token::And,
                        span: Span::new(token_start, self.byte_pos()),
                    });
                }
                '#' => {
                    while self.pos < self.input.len() && self.input[self.pos] != '\n' {
                        self.pos += 1;
                    }
                }
                _ if ch.is_ascii_digit() => match self.read_number() {
                    Ok(token) => tokens.push(SpannedToken {
                        token,
                        span: Span::new(token_start, self.byte_pos()),
                    }),
                    Err(err) => {
                        diagnostics.push(Diagnostic::error(
                            DiagnosticCode::InvalidNumber,
                            err.to_string(),
                            Some(Span::new(token_start, self.byte_pos())),
                        ));
                    }
                },
                _ if ch.is_ascii_alphabetic() || ch == '_' => match self.read_ident_or_keyword() {
                    Ok(token) => tokens.push(SpannedToken {
                        token,
                        span: Span::new(token_start, self.byte_pos()),
                    }),
                    Err(err) => {
                        diagnostics.push(Diagnostic::error(
                            err.code(),
                            err.to_string(),
                            Some(Span::new(token_start, self.byte_pos())),
                        ));
                    }
                },
                _ => {
                    self.pos += 1;
                    diagnostics.push(Diagnostic::error(
                        DiagnosticCode::UnexpectedChar,
                        format!("unexpected character '{ch}'"),
                        Some(Span::new(token_start, self.byte_pos())),
                    ));
                }
            }
            debug_assert!(
                self.pos > start_char,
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
        let mut tokens = Vec::new();
        let mut token_spans = with_spans.then(Vec::new);
        while self.pos < self.input.len() {
            self.skip_whitespace();
            if self.pos >= self.input.len() {
                break;
            }
            let token_start = self.byte_pos();
            let token_count = tokens.len();
            let ch = self.input[self.pos];
            match ch {
                '$' => {
                    self.pos += 1;
                    let start = self.pos;
                    while self.pos < self.input.len()
                        && (self.input[self.pos].is_ascii_alphanumeric()
                            || self.input[self.pos] == '_')
                    {
                        self.pos += 1;
                    }
                    if start == self.pos {
                        return Err(LqlError::UnexpectedChar {
                            char: '$',
                            pos: token_start,
                        });
                    }
                    let name: String = self.input[start..self.pos].iter().collect();
                    tokens.push(Token::Parameter(name));
                }
                '|' => {
                    if self.peek_ahead(1) == Some('|') {
                        tokens.push(Token::Or);
                        self.pos += 2;
                    } else {
                        tokens.push(Token::Pipe);
                        self.pos += 1;
                    }
                }
                '(' => {
                    tokens.push(Token::LParen);
                    self.pos += 1;
                }
                ')' => {
                    tokens.push(Token::RParen);
                    self.pos += 1;
                }
                ',' => {
                    tokens.push(Token::Comma);
                    self.pos += 1;
                }
                '.' => {
                    tokens.push(Token::Dot);
                    self.pos += 1;
                }
                '+' => {
                    tokens.push(Token::Plus);
                    self.pos += 1;
                }
                '-' => {
                    // Could be minus or start of negative number
                    tokens.push(Token::Minus);
                    self.pos += 1;
                }
                '*' => {
                    tokens.push(Token::Star);
                    self.pos += 1;
                }
                '/' => {
                    tokens.push(Token::Slash);
                    self.pos += 1;
                }
                '%' => {
                    tokens.push(Token::Percent);
                    self.pos += 1;
                }
                '=' => {
                    if self.peek_ahead(1) == Some('~') {
                        tokens.push(Token::Like);
                        self.pos += 2;
                    } else {
                        tokens.push(Token::Eq);
                        self.pos += 1;
                    }
                }
                '!' => {
                    if self.peek_ahead(1) == Some('=') {
                        tokens.push(Token::Neq);
                        self.pos += 2;
                    } else if self.peek_ahead(1) == Some('~') {
                        // !~ not-like operator
                        tokens.push(Token::NotLike);
                        self.pos += 2;
                    } else {
                        return Err(LqlError::UnexpectedChar {
                            char: ch,
                            pos: self.byte_pos(),
                        });
                    }
                }
                '>' => {
                    if self.peek_ahead(1) == Some('=') {
                        tokens.push(Token::Gte);
                        self.pos += 2;
                    } else {
                        tokens.push(Token::Gt);
                        self.pos += 1;
                    }
                }
                '<' => {
                    if self.peek_ahead(1) == Some('=') {
                        tokens.push(Token::Lte);
                        self.pos += 2;
                    } else {
                        tokens.push(Token::Lt);
                        self.pos += 1;
                    }
                }
                '"' | '\'' => {
                    tokens.push(Token::StringLit(self.read_string()?));
                }
                '&' if self.peek_ahead(1) == Some('&') => {
                    tokens.push(Token::And);
                    self.pos += 2;
                }
                '#' => {
                    // Line comment — skip to end
                    while self.pos < self.input.len() && self.input[self.pos] != '\n' {
                        self.pos += 1;
                    }
                }
                _ if ch.is_ascii_digit() => {
                    tokens.push(self.read_number()?);
                }
                _ if ch.is_ascii_alphabetic() || ch == '_' => {
                    tokens.push(self.read_ident_or_keyword()?);
                }
                _ => {
                    return Err(LqlError::UnexpectedChar {
                        char: ch,
                        pos: self.byte_pos(),
                    });
                }
            }
            if tokens.len() != token_count {
                if let Some(spans) = token_spans.as_mut() {
                    spans.push(Span::new(token_start, self.byte_pos()));
                }
            }
        }
        Ok((tokens, token_spans))
    }

    fn skip_whitespace(&mut self) {
        while self.pos < self.input.len() && self.input[self.pos].is_ascii_whitespace() {
            self.pos += 1;
        }
    }

    fn peek_ahead(&self, offset: usize) -> Option<char> {
        self.input.get(self.pos + offset).copied()
    }

    fn read_string(&mut self) -> Result<String, LqlError> {
        let quote_start = self.byte_pos();
        let quote = self.input[self.pos];
        self.pos += 1; // skip opening quote
        let mut result = String::new();
        while self.pos < self.input.len() {
            let ch = self.input[self.pos];
            if ch == quote {
                self.pos += 1; // skip closing quote
                return Ok(result);
            }
            if ch == '\\' && self.pos + 1 < self.input.len() {
                self.pos += 1;
                match self.input[self.pos] {
                    'n' => result.push('\n'),
                    't' => result.push('\t'),
                    '\\' => result.push('\\'),
                    c if c == quote => result.push(c),
                    c => {
                        result.push('\\');
                        result.push(c);
                    }
                }
            } else {
                result.push(ch);
            }
            self.pos += 1;
        }
        Err(LqlError::UnclosedString {
            span: Span::new(quote_start, quote_start + quote.len_utf8()),
        })
    }

    fn read_number(&mut self) -> Result<Token, LqlError> {
        let start = self.pos;
        let start_byte = self.byte_pos();
        while self.pos < self.input.len() && self.input[self.pos].is_ascii_digit() {
            self.pos += 1;
        }
        // Check for duration suffix (1h, 30m, 7d, etc.)
        if self.pos < self.input.len() && self.input[self.pos].is_ascii_alphabetic() {
            let unit_start = self.pos;
            while self.pos < self.input.len() && self.input[self.pos].is_ascii_alphabetic() {
                self.pos += 1;
            }
            let num_text: String = self.input[start..unit_start].iter().collect();
            let unit: String = self.input[unit_start..self.pos].iter().collect();
            let duration_unit = match unit.to_lowercase().as_str() {
                "ms" => Some(DurationUnit::Milliseconds),
                "s" | "sec" | "secs" | "second" | "seconds" => Some(DurationUnit::Seconds),
                "m" | "min" | "mins" | "minute" | "minutes" => Some(DurationUnit::Minutes),
                "h" | "hr" | "hrs" | "hour" | "hours" => Some(DurationUnit::Hours),
                "d" | "day" | "days" => Some(DurationUnit::Days),
                "w" | "week" | "weeks" => Some(DurationUnit::Weeks),
                _ => None,
            };
            if let Some(duration_unit) = duration_unit {
                let end_byte = self.byte_pos();
                return num_text
                    .parse::<u64>()
                    .map(|value| {
                        Token::DurationLit(Duration {
                            value,
                            unit: duration_unit,
                        })
                    })
                    .map_err(|_| LqlError::InvalidNumber {
                        literal: self.input[start..self.pos].iter().collect(),
                        span: Span::new(start_byte, end_byte),
                    });
            }
            // Not a valid duration — treat as number + identifier
            self.pos = unit_start;
            let end_byte = self.byte_pos();
            let text: String = self.input[start..self.pos].iter().collect();
            return text.parse::<i64>().map(Token::IntegerLit).map_err(|_| {
                LqlError::InvalidNumber {
                    literal: text,
                    span: Span::new(start_byte, end_byte),
                }
            });
        }
        // Check for float
        if self.pos < self.input.len() && self.input[self.pos] == '.' {
            self.pos += 1;
            while self.pos < self.input.len() && self.input[self.pos].is_ascii_digit() {
                self.pos += 1;
            }
            let end_byte = self.byte_pos();
            let text: String = self.input[start..self.pos].iter().collect();
            return text
                .parse::<f64>()
                .map(Token::FloatLit)
                .map_err(|_| LqlError::InvalidNumber {
                    literal: text,
                    span: Span::new(start_byte, end_byte),
                });
        }
        let end_byte = self.byte_pos();
        let text: String = self.input[start..self.pos].iter().collect();
        text.parse::<i64>()
            .map(Token::IntegerLit)
            .map_err(|_| LqlError::InvalidNumber {
                literal: text,
                span: Span::new(start_byte, end_byte),
            })
    }

    fn read_ident_or_keyword(&mut self) -> Result<Token, LqlError> {
        let start = self.pos;
        while self.pos < self.input.len()
            && (self.input[self.pos].is_ascii_alphanumeric() || self.input[self.pos] == '_')
        {
            self.pos += 1;
        }
        let word: String = self.input[start..self.pos].iter().collect();
        let lower = word.to_lowercase();

        // Check for duration literals like 1h, 30m, 7d
        if self.pos < self.input.len() && self.input[self.pos].is_ascii_alphabetic() {
            let unit_start = self.pos;
            while self.pos < self.input.len() && self.input[self.pos].is_ascii_alphabetic() {
                self.pos += 1;
            }
            let unit: String = self.input[unit_start..self.pos].iter().collect();
            if let Ok(value) = word.parse::<u64>() {
                let duration_unit = match unit.to_lowercase().as_str() {
                    "ms" => DurationUnit::Milliseconds,
                    "s" | "sec" | "secs" | "second" | "seconds" => DurationUnit::Seconds,
                    "m" | "min" | "mins" | "minute" | "minutes" => DurationUnit::Minutes,
                    "h" | "hr" | "hrs" | "hour" | "hours" => DurationUnit::Hours,
                    "d" | "day" | "days" => DurationUnit::Days,
                    "w" | "week" | "weeks" => DurationUnit::Weeks,
                    _ => {
                        // Not a duration, put unit back as ident
                        self.pos = unit_start;
                        return Ok(self.keyword_or_ident(word));
                    }
                };
                return Ok(Token::DurationLit(Duration {
                    value,
                    unit: duration_unit,
                }));
            }
            // Not a number followed by unit, reset
            self.pos = unit_start;
        }

        match lower.as_str() {
            "from" => Ok(Token::From),
            "where" => Ok(Token::Where),
            "summarize" => Ok(Token::Summarize),
            "by" => Ok(Token::By),
            "sort" | "order" => Ok(Token::Sort),
            "limit" | "take" => Ok(Token::Limit),
            "offset" | "skip" => Ok(Token::Offset),
            "distinct" => Ok(Token::Distinct),
            "project" | "select" => Ok(Token::Project),
            "extend" => Ok(Token::Extend),
            "top" => Ok(Token::Top),
            "timeseries" | "time_series" => Ok(Token::Timeseries),
            "as" => Ok(Token::As),
            "asc" | "ascending" => Ok(Token::Asc),
            "desc" | "descending" => Ok(Token::Desc),
            "nulls" => Ok(Token::Nulls),
            "and" => Ok(Token::And),
            "or" => Ok(Token::Or),
            "not" => Ok(Token::Not),
            "in" => Ok(Token::In),
            "between" => Ok(Token::Between),
            "matches" | "match" => Ok(Token::Matches),
            "contains" | "contain" => Ok(Token::Contains),
            "has" => Ok(Token::Has),
            "startswith" | "starts_with" => Ok(Token::StartsWith),
            "endswith" | "ends_with" => Ok(Token::EndsWith),
            "ago" => Ok(Token::Ago),
            "count" => Ok(Token::Count),
            "sum" => Ok(Token::Sum),
            "avg" | "average" => Ok(Token::Avg),
            "min" => Ok(Token::Min),
            "max" => Ok(Token::Max),
            "p50" | "median" => Ok(Token::P50),
            "p95" => Ok(Token::P95),
            "p99" => Ok(Token::P99),
            "percentile" | "quantile" => Ok(Token::Percentile),
            "dcount" | "dcountif" => Ok(Token::DCount),
            "first" => Ok(Token::First),
            "last" => Ok(Token::Last),
            "true" => Ok(Token::BoolLit(true)),
            "false" => Ok(Token::BoolLit(false)),
            "null" | "none" => Ok(Token::NullLit),
            _ => Ok(Token::Ident(word)),
        }
    }

    fn keyword_or_ident(&self, word: String) -> Token {
        // This is a fallback when duration parsing fails
        Token::Ident(word)
    }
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
