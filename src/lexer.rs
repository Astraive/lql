use crate::ast::{Duration, DurationUnit};
use crate::error::{LqlError, Span};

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

pub struct Lexer<'a> {
    input: &'a str,
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Lexer<'a> {
    pub fn new(input: &'a str) -> Self {
        Self {
            input,
            bytes: input.as_bytes(),
            pos: 0,
        }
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
        while self.pos < self.bytes.len() {
            self.skip_whitespace();
            if self.pos >= self.bytes.len() {
                break;
            }
            let token_start = self.pos;
            let token_count = tokens.len();
            let b = self.bytes[self.pos];
            match b {
                b'$' => {
                    self.pos += 1;
                    let start = self.pos;
                    while self.pos < self.bytes.len()
                        && (self.bytes[self.pos].is_ascii_alphanumeric()
                            || self.bytes[self.pos] == b'_')
                    {
                        self.pos += 1;
                    }
                    if start == self.pos {
                        return Err(LqlError::UnexpectedChar {
                            char: '$',
                            pos: token_start,
                        });
                    }
                    tokens.push(Token::Parameter(self.input[start..self.pos].to_string()));
                }
                b'|' => {
                    if self.peek_byte(1) == Some(b'|') {
                        tokens.push(Token::Or);
                        self.pos += 2;
                    } else {
                        tokens.push(Token::Pipe);
                        self.pos += 1;
                    }
                }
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
                b'+' => {
                    tokens.push(Token::Plus);
                    self.pos += 1;
                }
                b'-' => {
                    // Could be minus or start of negative number
                    tokens.push(Token::Minus);
                    self.pos += 1;
                }
                b'*' => {
                    tokens.push(Token::Star);
                    self.pos += 1;
                }
                b'/' => {
                    tokens.push(Token::Slash);
                    self.pos += 1;
                }
                b'%' => {
                    tokens.push(Token::Percent);
                    self.pos += 1;
                }
                b'=' => {
                    if self.peek_byte(1) == Some(b'~') {
                        tokens.push(Token::Like);
                        self.pos += 2;
                    } else {
                        tokens.push(Token::Eq);
                        self.pos += 1;
                    }
                }
                b'!' => {
                    if self.peek_byte(1) == Some(b'=') {
                        tokens.push(Token::Neq);
                        self.pos += 2;
                    } else if self.peek_byte(1) == Some(b'~') {
                        // !~ not-like operator
                        tokens.push(Token::NotLike);
                        self.pos += 2;
                    } else {
                        return Err(LqlError::UnexpectedChar {
                            char: '!',
                            pos: self.pos,
                        });
                    }
                }
                b'>' => {
                    if self.peek_byte(1) == Some(b'=') {
                        tokens.push(Token::Gte);
                        self.pos += 2;
                    } else {
                        tokens.push(Token::Gt);
                        self.pos += 1;
                    }
                }
                b'<' => {
                    if self.peek_byte(1) == Some(b'=') {
                        tokens.push(Token::Lte);
                        self.pos += 2;
                    } else {
                        tokens.push(Token::Lt);
                        self.pos += 1;
                    }
                }
                b'"' | b'\'' => {
                    tokens.push(Token::StringLit(self.read_string()?));
                }
                b'&' if self.peek_byte(1) == Some(b'&') => {
                    tokens.push(Token::And);
                    self.pos += 2;
                }
                b'#' => {
                    // Line comment — skip to end
                    while self.pos < self.bytes.len() && self.bytes[self.pos] != b'\n' {
                        self.pos += 1;
                    }
                }
                b'0'..=b'9' => {
                    tokens.push(self.read_number()?);
                }
                b'a'..=b'z' | b'A'..=b'Z' | b'_' => {
                    tokens.push(self.read_ident_or_keyword());
                }
                _ => {
                    let ch = self.input[self.pos..].chars().next().unwrap();
                    return Err(LqlError::UnexpectedChar {
                        char: ch,
                        pos: self.pos,
                    });
                }
            }
            if tokens.len() != token_count {
                if let Some(spans) = token_spans.as_mut() {
                    spans.push(Span::new(token_start, self.pos));
                }
            }
        }
        Ok((tokens, token_spans))
    }

    fn skip_whitespace(&mut self) {
        while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_whitespace() {
            self.pos += 1;
        }
    }

    fn peek_byte(&self, offset: usize) -> Option<u8> {
        self.bytes.get(self.pos + offset).copied()
    }

    fn read_string(&mut self) -> Result<String, LqlError> {
        let quote = self.bytes[self.pos];
        self.pos += 1; // skip opening quote
        let start = self.pos;
        let mut result: Option<String> = None;
        let mut segment_start = start;
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            if b == quote {
                let out = match result {
                    Some(mut buf) => {
                        buf.push_str(&self.input[segment_start..self.pos]);
                        buf
                    }
                    None => self.input[start..self.pos].to_string(),
                };
                self.pos += 1; // skip closing quote
                return Ok(out);
            }
            if b == b'\\' && self.pos + 1 < self.bytes.len() {
                let buf = result.get_or_insert_with(String::new);
                buf.push_str(&self.input[segment_start..self.pos]);
                self.pos += 1;
                let escaped = self.input[self.pos..].chars().next().unwrap();
                match escaped {
                    'n' => buf.push('\n'),
                    't' => buf.push('\t'),
                    '\\' => buf.push('\\'),
                    c if c == quote as char => buf.push(c),
                    c => {
                        buf.push('\\');
                        buf.push(c);
                    }
                }
                self.pos += escaped.len_utf8();
                segment_start = self.pos;
            } else {
                self.pos += 1;
            }
        }
        Err(LqlError::UnexpectedEof)
    }

    fn read_number(&mut self) -> Result<Token, LqlError> {
        let start = self.pos;
        while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_digit() {
            self.pos += 1;
        }
        // Check for duration suffix (1h, 30m, 7d, etc.)
        if self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_alphabetic() {
            let unit_start = self.pos;
            while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_alphabetic() {
                self.pos += 1;
            }
            let num_text = &self.input[start..unit_start];
            let unit = &self.input[unit_start..self.pos];
            if let Ok(value) = num_text.parse::<u64>() {
                if let Some(duration_unit) = parse_duration_unit(unit) {
                    return Ok(Token::DurationLit(Duration {
                        value,
                        unit: duration_unit,
                    }));
                }
                // Not a valid duration — treat as number + identifier
                self.pos = unit_start;
                return num_text.parse::<i64>().map(Token::IntegerLit).map_err(|_| {
                    LqlError::UnexpectedChar {
                        char: '0',
                        pos: start,
                    }
                });
            }
        }
        // Check for float
        if self.pos < self.bytes.len() && self.bytes[self.pos] == b'.' {
            self.pos += 1;
            while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_digit() {
                self.pos += 1;
            }
            let text = &self.input[start..self.pos];
            return text.parse::<f64>().map(Token::FloatLit).map_err(|_| {
                LqlError::UnexpectedChar {
                    char: '.',
                    pos: start,
                }
            });
        }
        let text = &self.input[start..self.pos];
        text.parse::<i64>()
            .map(Token::IntegerLit)
            .map_err(|_| LqlError::UnexpectedChar {
                char: '0',
                pos: start,
            })
    }

    fn read_ident_or_keyword(&mut self) -> Token {
        let start = self.pos;
        while self.pos < self.bytes.len()
            && (self.bytes[self.pos].is_ascii_alphanumeric() || self.bytes[self.pos] == b'_')
        {
            self.pos += 1;
        }
        let word = &self.input[start..self.pos];
        match_keyword(word).unwrap_or_else(|| Token::Ident(word.to_string()))
    }
}

fn parse_duration_unit(unit: &str) -> Option<DurationUnit> {
    let bytes = unit.as_bytes();
    if bytes.len() > 7 {
        return None;
    }
    let mut lower = [0u8; 7];
    for (dst, &src) in lower.iter_mut().zip(bytes) {
        *dst = src.to_ascii_lowercase();
    }
    match &lower[..bytes.len()] {
        b"ms" => Some(DurationUnit::Milliseconds),
        b"s" | b"sec" | b"secs" | b"second" | b"seconds" => Some(DurationUnit::Seconds),
        b"m" | b"min" | b"mins" | b"minute" | b"minutes" => Some(DurationUnit::Minutes),
        b"h" | b"hr" | b"hrs" | b"hour" | b"hours" => Some(DurationUnit::Hours),
        b"d" | b"day" | b"days" => Some(DurationUnit::Days),
        b"w" | b"week" | b"weeks" => Some(DurationUnit::Weeks),
        _ => None,
    }
}

fn match_keyword(word: &str) -> Option<Token> {
    let bytes = word.as_bytes();
    if bytes.len() > 11 {
        return None;
    }
    let mut lower = [0u8; 11];
    for (dst, &src) in lower.iter_mut().zip(bytes) {
        *dst = src.to_ascii_lowercase();
    }
    Some(match &lower[..bytes.len()] {
        b"from" => Token::From,
        b"where" => Token::Where,
        b"summarize" => Token::Summarize,
        b"by" => Token::By,
        b"sort" | b"order" => Token::Sort,
        b"limit" | b"take" => Token::Limit,
        b"offset" | b"skip" => Token::Offset,
        b"distinct" => Token::Distinct,
        b"project" | b"select" => Token::Project,
        b"extend" => Token::Extend,
        b"top" => Token::Top,
        b"timeseries" | b"time_series" => Token::Timeseries,
        b"as" => Token::As,
        b"asc" | b"ascending" => Token::Asc,
        b"desc" | b"descending" => Token::Desc,
        b"and" => Token::And,
        b"or" => Token::Or,
        b"not" => Token::Not,
        b"in" => Token::In,
        b"between" => Token::Between,
        b"matches" | b"match" => Token::Matches,
        b"contains" | b"contain" => Token::Contains,
        b"has" => Token::Has,
        b"startswith" | b"starts_with" => Token::StartsWith,
        b"endswith" | b"ends_with" => Token::EndsWith,
        b"ago" => Token::Ago,
        b"count" => Token::Count,
        b"sum" => Token::Sum,
        b"avg" | b"average" => Token::Avg,
        b"min" => Token::Min,
        b"max" => Token::Max,
        b"p50" | b"median" => Token::P50,
        b"p95" => Token::P95,
        b"p99" => Token::P99,
        b"percentile" | b"quantile" => Token::Percentile,
        b"dcount" | b"dcountif" => Token::DCount,
        b"first" => Token::First,
        b"last" => Token::Last,
        b"true" => Token::BoolLit(true),
        b"false" => Token::BoolLit(false),
        b"null" | b"none" => Token::NullLit,
        _ => return None,
    })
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
}
