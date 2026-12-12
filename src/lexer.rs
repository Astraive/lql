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
            Token::NullLit => write!(f, "null"),
            Token::DurationLit(d) => write!(f, "{}{:?}", d.value, d.unit),
            Token::Parameter(name) => write!(f, "${}", name),
            Token::Ident(s) => write!(f, "{}", s),
            _ => write!(f, "{:?}", self),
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
                    Err(_) => {
                        let opening_end = self.byte_offset_at(start_char + 1);
                        diagnostics.push(
                            Diagnostic::error(
                                DiagnosticCode::UnterminatedString,
                                "unterminated string literal",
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
                    Err(_) => {
                        diagnostics.push(Diagnostic::error(
                            DiagnosticCode::InvalidNumber,
                            "invalid numeric literal",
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
        let quote = self.input[self.pos];
        self.pos += 1; // skip opening quote
        let _start = self.pos;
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
        Err(LqlError::UnexpectedEof)
    }

    fn read_number(&mut self) -> Result<Token, LqlError> {
        let start = self.pos;
        let start_byte = self.byte_offset_at(start);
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
            if let Ok(value) = num_text.parse::<u64>() {
                let duration_unit = match unit.to_lowercase().as_str() {
                    "ms" => DurationUnit::Milliseconds,
                    "s" | "sec" | "secs" | "second" | "seconds" => DurationUnit::Seconds,
                    "m" | "min" | "mins" | "minute" | "minutes" => DurationUnit::Minutes,
                    "h" | "hr" | "hrs" | "hour" | "hours" => DurationUnit::Hours,
                    "d" | "day" | "days" => DurationUnit::Days,
                    "w" | "week" | "weeks" => DurationUnit::Weeks,
                    _ => {
                        // Not a valid duration — treat as number + identifier
                        self.pos = unit_start;
                        let text: String = self.input[start..self.pos].iter().collect();
                        return text.parse::<i64>().map(Token::IntegerLit).map_err(|_| {
                            LqlError::UnexpectedChar {
                                char: '0',
                                pos: start_byte,
                            }
                        });
                    }
                };
                return Ok(Token::DurationLit(Duration {
                    value,
                    unit: duration_unit,
                }));
            }
        }
        // Check for float
        if self.pos < self.input.len() && self.input[self.pos] == '.' {
            self.pos += 1;
            while self.pos < self.input.len() && self.input[self.pos].is_ascii_digit() {
                self.pos += 1;
            }
            let text: String = self.input[start..self.pos].iter().collect();
            return text.parse::<f64>().map(Token::FloatLit).map_err(|_| {
                LqlError::UnexpectedChar {
                    char: '.',
                    pos: start_byte,
                }
            });
        }
        let text: String = self.input[start..self.pos].iter().collect();
        text.parse::<i64>()
            .map(Token::IntegerLit)
            .map_err(|_| LqlError::UnexpectedChar {
                char: '0',
                pos: start_byte,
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

        // Fail-fast tokenize() must report the exact UTF-8 byte offset, not char index.
        let err = Lexer::new(&input).tokenize().unwrap_err();
        match err {
            LqlError::UnexpectedChar { pos, .. } => {
                assert_eq!(pos, expected_start);
                assert!(input.is_char_boundary(pos));
            }
            other => panic!("expected UnexpectedChar, got {other:?}"),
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
}
