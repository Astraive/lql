use crate::ast::*;
use crate::error::{LqlError, Span};
use crate::lexer::{SpannedToken, Token};

/// Default maximum nesting depth for expressions (parentheses and function calls).
///
/// Each nested expression descends through roughly nine parser frames, so a
/// conservative limit keeps the parser well within the thread stack while still
/// allowing realistic queries. Use [`Parser::with_max_depth`] to override it.
pub const DEFAULT_MAX_DEPTH: usize = 128;

pub struct Parser {
    tokens: Vec<Token>,
    token_spans: Option<Vec<Span>>,
    statement_spans: Vec<Span>,
    pos: usize,
    /// Current expression nesting depth.
    depth: usize,
    /// Maximum allowed expression nesting depth.
    max_depth: usize,
}

impl Parser {
    pub fn new(tokens: Vec<Token>) -> Self {
        Self::with_max_depth(tokens, DEFAULT_MAX_DEPTH)
    }

    /// Create a parser with an explicit expression nesting budget.
    ///
    /// A value of `128` ([`DEFAULT_MAX_DEPTH`]) is used by [`Parser::new`].
    /// Lower values reject deeply nested expressions earlier; higher values
    /// allow more nesting at the cost of additional stack usage.
    pub fn with_max_depth(tokens: Vec<Token>, max_depth: usize) -> Self {
        Self {
            tokens,
            token_spans: None,
            statement_spans: Vec::new(),
            pos: 0,
            depth: 0,
            max_depth,
        }
    }

    /// Create a parser that retains the original UTF-8 token ranges.
    pub fn from_spanned_tokens(tokens: Vec<SpannedToken>) -> Self {
        let (tokens, spans): (Vec<_>, Vec<_>) = tokens
            .into_iter()
            .map(|token| (token.token, token.span))
            .unzip();
        let mut parser = Self::with_max_depth(tokens, DEFAULT_MAX_DEPTH);
        parser.token_spans = Some(spans);
        parser
    }

    /// Create a spanned-token parser with a configurable nesting budget.
    pub fn from_spanned_tokens_with_max_depth(tokens: Vec<SpannedToken>, max_depth: usize) -> Self {
        let (tokens, spans): (Vec<_>, Vec<_>) = tokens
            .into_iter()
            .map(|token| (token.token, token.span))
            .unzip();
        let mut parser = Self::with_max_depth(tokens, max_depth);
        parser.token_spans = Some(spans);
        parser
    }

    /// Parse and retain the original token byte ranges alongside the AST.
    pub fn parse_spanned(&mut self) -> Result<ParsedPipeline, LqlError> {
        let pipeline = self.parse()?;
        Ok(ParsedPipeline {
            pipeline,
            token_spans: self.token_spans.take().unwrap_or_default(),
            statement_spans: std::mem::take(&mut self.statement_spans),
        })
    }

    pub fn parse(&mut self) -> Result<Pipeline, LqlError> {
        self.statement_spans.clear();
        let mut statements = Vec::new();

        // First statement must be 'from'
        let start = self.pos;
        statements.push(self.parse_from()?);
        self.push_statement_span(start, self.pos);

        while self.pos < self.tokens.len() {
            self.expect_token(&Token::Pipe)?;
            let start = self.pos;
            let statement = if self.check(&Token::Sort) {
                self.parse_sort()?
            } else {
                self.parse_statement()?
            };
            statements.push(statement);
            self.push_statement_span(start, self.pos);
        }

        Ok(Pipeline { statements })
    }

    fn push_statement_span(&mut self, start: usize, end: usize) {
        let span = self
            .token_spans
            .as_ref()
            .and_then(|spans| {
                Some(Span::new(
                    spans.get(start)?.start,
                    spans.get(end.checked_sub(1)?)?.end,
                ))
            })
            .unwrap_or_else(|| Span::empty(0));
        self.statement_spans.push(span);
    }

    fn parse_sort(&mut self) -> Result<Statement, LqlError> {
        self.expect_keyword(&Token::Sort)?;
        let mut keys = Vec::new();
        loop {
            let field = self.parse_expr()?;
            let order = if self.check(&Token::Asc) {
                self.advance();
                Order::Asc
            } else if self.check(&Token::Desc) {
                self.advance();
                Order::Desc
            } else {
                Order::Desc
            };
            keys.push((field, order));
            if !self.check(&Token::Comma) {
                break;
            }
            self.advance();
        }
        if keys.len() == 1 {
            let (field, order) = keys.pop().expect("one sort key");
            Ok(Statement::Sort { field, order })
        } else {
            Ok(Statement::SortBy { keys })
        }
    }

    fn parse_from(&mut self) -> Result<Statement, LqlError> {
        self.expect_keyword(&Token::From)?;
        let source = match self.current() {
            Token::Ident(name) => {
                let name = name.clone();
                self.advance();
                match name.to_lowercase().as_str() {
                    "events" => Source::Events,
                    "traces" => Source::Traces,
                    "incidents" => Source::Incidents,
                    _ => Source::Table(name),
                }
            }
            _ => return Err(self.unexpected("table name")),
        };
        Ok(Statement::From(source))
    }

    fn parse_statement(&mut self) -> Result<Statement, LqlError> {
        match self.current().clone() {
            Token::Where => {
                self.advance();
                let expr = self.parse_or_expr()?;
                Ok(Statement::Where(expr))
            }
            Token::Summarize => {
                self.advance();
                let aggregations = self.parse_agg_list()?;
                let mut by = Vec::new();
                if self.check(&Token::By) {
                    self.advance();
                    by = self.parse_expr_list()?;
                }
                Ok(Statement::Summarize { aggregations, by })
            }
            Token::Limit => {
                self.advance();
                let n = self.expect_integer()?;
                Ok(Statement::Limit(Self::checked_count(n, "limit")?))
            }
            Token::Offset => {
                self.advance();
                let n = self.expect_integer()?;
                Ok(Statement::Offset(Self::checked_count(n, "offset")?))
            }
            Token::Distinct => {
                self.advance();
                Ok(Statement::Distinct(self.parse_expr_list()?))
            }
            Token::Project => {
                self.advance();
                let fields = self.parse_project_list()?;
                Ok(Statement::Project(fields))
            }
            Token::Extend => {
                self.advance();
                let name = self.expect_ident()?;
                self.expect_token(&Token::Eq)?;
                let expr = self.parse_expr()?;
                Ok(Statement::Extend { name, expr })
            }
            Token::Top => {
                self.advance();
                let n = self.expect_integer()?;
                let count = Self::checked_count(n, "top count")?;
                let order = if self.check(&Token::Asc) {
                    self.advance();
                    Order::Asc
                } else if self.check(&Token::Desc) {
                    self.advance();
                    Order::Desc
                } else {
                    Order::Desc
                };
                self.expect_keyword(&Token::By)?;
                let by = self.parse_expr_list()?;
                Ok(Statement::Top { count, by, order })
            }
            Token::Timeseries => {
                self.advance();
                let interval = self.expect_duration()?;
                Ok(Statement::Timeseries { interval })
            }
            _ => Err(self.unexpected(
                "statement keyword (where, summarize, sort, limit, distinct, project, extend, top, timeseries)",
            )),
        }
    }

    fn parse_agg_list(&mut self) -> Result<Vec<AggExpr>, LqlError> {
        let mut aggs = Vec::new();
        aggs.push(self.parse_agg()?);
        while self.check(&Token::Comma) {
            self.advance();
            aggs.push(self.parse_agg()?);
        }
        Ok(aggs)
    }

    fn parse_agg(&mut self) -> Result<AggExpr, LqlError> {
        // Support both `count() as cnt` and `cnt = count()` syntax
        let leading_alias = if let Token::Ident(name) = self.current().clone() {
            if self.pos + 1 < self.tokens.len() && self.tokens[self.pos + 1] == Token::Eq {
                self.advance(); // consume ident
                self.advance(); // consume =
                Some(name)
            } else {
                None
            }
        } else {
            None
        };

        let (function, arg) = match self.current().clone() {
            Token::Count => {
                self.advance();
                self.expect_token(&Token::LParen)?;
                let arg = if !self.check(&Token::RParen) {
                    Some(self.parse_expr()?)
                } else {
                    None
                };
                self.expect_token(&Token::RParen)?;
                (AggFunction::Count, arg)
            }
            Token::Sum => {
                self.advance();
                self.expect_token(&Token::LParen)?;
                let arg = self.parse_expr()?;
                self.expect_token(&Token::RParen)?;
                (AggFunction::Sum, Some(arg))
            }
            Token::Avg => {
                self.advance();
                self.expect_token(&Token::LParen)?;
                let arg = self.parse_expr()?;
                self.expect_token(&Token::RParen)?;
                (AggFunction::Avg, Some(arg))
            }
            Token::Min => {
                self.advance();
                self.expect_token(&Token::LParen)?;
                let arg = self.parse_expr()?;
                self.expect_token(&Token::RParen)?;
                (AggFunction::Min, Some(arg))
            }
            Token::Max => {
                self.advance();
                self.expect_token(&Token::LParen)?;
                let arg = self.parse_expr()?;
                self.expect_token(&Token::RParen)?;
                (AggFunction::Max, Some(arg))
            }
            Token::P50 => {
                self.advance();
                self.expect_token(&Token::LParen)?;
                let arg = self.parse_expr()?;
                self.expect_token(&Token::RParen)?;
                (AggFunction::P50, Some(arg))
            }
            Token::P95 => {
                self.advance();
                self.expect_token(&Token::LParen)?;
                let arg = self.parse_expr()?;
                self.expect_token(&Token::RParen)?;
                (AggFunction::P95, Some(arg))
            }
            Token::P99 => {
                self.advance();
                self.expect_token(&Token::LParen)?;
                let arg = self.parse_expr()?;
                self.expect_token(&Token::RParen)?;
                (AggFunction::P99, Some(arg))
            }
            Token::Percentile => {
                self.advance();
                self.expect_token(&Token::LParen)?;
                let arg = self.parse_expr()?;
                self.expect_token(&Token::Comma)?;
                let percentile = match self.parse_expr()? {
                    Expr::Literal(Literal::Float(value)) => value,
                    Expr::Literal(Literal::Integer(value)) => value as f64,
                    _ => {
                        return Err(LqlError::Compile {
                            message: "percentile() requires a numeric percentile".to_string(),
                            span: None,
                        })
                    }
                };
                if !(0.0..=100.0).contains(&percentile) {
                    return Err(LqlError::Compile {
                        message: "percentile() must be between 0 and 100".to_string(),
                        span: None,
                    });
                }
                self.expect_token(&Token::RParen)?;
                (AggFunction::Percentile(percentile), Some(arg))
            }
            Token::DCount => {
                self.advance();
                self.expect_token(&Token::LParen)?;
                let arg = self.parse_expr()?;
                self.expect_token(&Token::RParen)?;
                (AggFunction::DCount, Some(arg))
            }
            Token::First => {
                self.advance();
                self.expect_token(&Token::LParen)?;
                let arg = self.parse_expr()?;
                self.expect_token(&Token::RParen)?;
                (AggFunction::First, Some(arg))
            }
            Token::Last => {
                self.advance();
                self.expect_token(&Token::LParen)?;
                let arg = self.parse_expr()?;
                self.expect_token(&Token::RParen)?;
                (AggFunction::Last, Some(arg))
            }
            _ => return Err(self.unexpected("aggregation function")),
        };

        // Optional trailing alias: "as name"
        let trailing_alias = if self.check(&Token::As) {
            self.advance();
            Some(self.expect_ident()?)
        } else {
            None
        };

        let alias = leading_alias.or(trailing_alias);

        Ok(AggExpr {
            function,
            arg,
            alias,
        })
    }

    fn parse_expr_list(&mut self) -> Result<Vec<Expr>, LqlError> {
        let mut exprs = Vec::new();
        exprs.push(self.parse_expr()?);
        while self.check(&Token::Comma) {
            self.advance();
            exprs.push(self.parse_expr()?);
        }
        Ok(exprs)
    }

    fn parse_project_list(&mut self) -> Result<Vec<Expr>, LqlError> {
        let mut exprs = Vec::new();
        loop {
            let alias = match (self.current().clone(), self.tokens.get(self.pos + 1)) {
                (Token::Ident(name), Some(Token::Eq)) => Some(name),
                _ => None,
            };
            if let Some(name) = alias {
                self.advance();
                self.advance();
                exprs.push(Expr::Alias {
                    name,
                    expr: Box::new(self.parse_expr()?),
                });
            } else {
                exprs.push(self.parse_expr()?);
            }
            if !self.check(&Token::Comma) {
                break;
            }
            self.advance();
        }
        Ok(exprs)
    }

    // Expression parsing with precedence climbing
    fn parse_expr(&mut self) -> Result<Expr, LqlError> {
        self.parse_or_expr()
    }

    fn parse_or_expr(&mut self) -> Result<Expr, LqlError> {
        let mut left = self.parse_and_expr()?;
        while self.check(&Token::Or) {
            self.advance();
            let right = self.parse_and_expr()?;
            left = Expr::BinaryOp {
                left: Box::new(left),
                op: BinOp::Or,
                right: Box::new(right),
            };
        }
        Ok(left)
    }

    fn parse_and_expr(&mut self) -> Result<Expr, LqlError> {
        let mut left = self.parse_not_expr()?;
        while self.check(&Token::And) {
            self.advance();
            let right = self.parse_not_expr()?;
            left = Expr::BinaryOp {
                left: Box::new(left),
                op: BinOp::And,
                right: Box::new(right),
            };
        }
        Ok(left)
    }

    fn parse_not_expr(&mut self) -> Result<Expr, LqlError> {
        if self.check(&Token::Not) {
            self.advance();
            let expr = self.parse_comparison()?;
            Ok(Expr::UnaryOp {
                op: UnaryOp::Not,
                expr: Box::new(expr),
            })
        } else {
            self.parse_comparison()
        }
    }

    fn parse_comparison(&mut self) -> Result<Expr, LqlError> {
        let left = self.parse_additive()?;

        if self.check(&Token::Not) {
            self.advance();
            return match self.current() {
                Token::In => {
                    self.advance();
                    self.parse_in_list(left, true)
                }
                Token::Between => {
                    self.advance();
                    self.parse_between(left, true)
                }
                Token::Matches => {
                    self.advance();
                    let right = self.parse_additive()?;
                    Ok(Expr::BinaryOp {
                        left: Box::new(left),
                        op: BinOp::NotMatches,
                        right: Box::new(right),
                    })
                }
                _ => Err(self.unexpected("in, between, or matches after not")),
            };
        }

        match self.current() {
            Token::Eq => self.parse_binary_comparison(left, BinOp::Eq),
            Token::Neq => self.parse_binary_comparison(left, BinOp::Neq),
            Token::Gt => self.parse_binary_comparison(left, BinOp::Gt),
            Token::Lt => self.parse_binary_comparison(left, BinOp::Lt),
            Token::Gte => self.parse_binary_comparison(left, BinOp::Gte),
            Token::Lte => self.parse_binary_comparison(left, BinOp::Lte),
            Token::Like => self.parse_binary_comparison(left, BinOp::Like),
            Token::NotLike => self.parse_binary_comparison(left, BinOp::NotLike),
            Token::Contains => self.parse_binary_comparison(left, BinOp::Contains),
            Token::Has => self.parse_binary_comparison(left, BinOp::Has),
            Token::StartsWith => self.parse_binary_comparison(left, BinOp::StartsWith),
            Token::EndsWith => self.parse_binary_comparison(left, BinOp::EndsWith),
            Token::Matches => self.parse_binary_comparison(left, BinOp::Matches),
            Token::Between => {
                self.advance();
                self.parse_between(left, false)
            }
            Token::In => {
                self.advance();
                self.parse_in_list(left, false)
            }
            _ => Ok(left),
        }
    }

    fn parse_binary_comparison(&mut self, left: Expr, op: BinOp) -> Result<Expr, LqlError> {
        self.advance();
        let right = self.parse_additive()?;
        Ok(Expr::BinaryOp {
            left: Box::new(left),
            op,
            right: Box::new(right),
        })
    }

    fn parse_in_list(&mut self, left: Expr, negated: bool) -> Result<Expr, LqlError> {
        self.expect_token(&Token::LParen)?;
        let values = self.parse_expr_list()?;
        self.expect_token(&Token::RParen)?;
        Ok(Expr::InList {
            expr: Box::new(left),
            values,
            negated,
        })
    }

    fn parse_between(&mut self, left: Expr, negated: bool) -> Result<Expr, LqlError> {
        let low = self.parse_additive()?;
        self.expect_token(&Token::And)?;
        let high = self.parse_additive()?;
        Ok(Expr::Between {
            expr: Box::new(left),
            low: Box::new(low),
            high: Box::new(high),
            negated,
        })
    }

    fn parse_additive(&mut self) -> Result<Expr, LqlError> {
        let mut left = self.parse_multiplicative()?;
        loop {
            let op = match self.current() {
                Token::Plus => BinOp::Add,
                Token::Minus => BinOp::Sub,
                _ => break,
            };
            self.advance();
            let right = self.parse_multiplicative()?;
            left = Expr::BinaryOp {
                left: Box::new(left),
                op,
                right: Box::new(right),
            };
        }
        Ok(left)
    }

    fn parse_multiplicative(&mut self) -> Result<Expr, LqlError> {
        let mut left = self.parse_unary()?;
        loop {
            let op = match self.current() {
                Token::Star => BinOp::Mul,
                Token::Slash => BinOp::Div,
                Token::Percent => BinOp::Mod,
                _ => break,
            };
            self.advance();
            let right = self.parse_unary()?;
            left = Expr::BinaryOp {
                left: Box::new(left),
                op,
                right: Box::new(right),
            };
        }
        Ok(left)
    }

    fn parse_unary(&mut self) -> Result<Expr, LqlError> {
        match self.current() {
            Token::Minus => {
                self.advance();
                let expr = self.parse_primary()?;
                Ok(Expr::UnaryOp {
                    op: UnaryOp::Neg,
                    expr: Box::new(expr),
                })
            }
            _ => self.parse_primary(),
        }
    }

    /// Every expression ultimately funnels through `parse_primary`, so this is
    /// the single choke point where nesting is counted. Each parenthesized
    /// expression or function call adds one level before descending back into
    /// `parse_expr`; exceeding the budget returns a diagnostic instead of
    /// recursing until the stack is exhausted.
    fn parse_primary(&mut self) -> Result<Expr, LqlError> {
        self.depth += 1;
        if self.depth > self.max_depth {
            self.depth -= 1;
            return Err(LqlError::RecursionLimitExceeded {
                max_depth: self.max_depth,
            });
        }
        let result = self.parse_primary_inner();
        self.depth -= 1;
        result
    }

    fn parse_primary_inner(&mut self) -> Result<Expr, LqlError> {
        if self.pos >= self.tokens.len() {
            return Err(LqlError::UnexpectedEof);
        }
        match self.current().clone() {
            Token::StringLit(s) => {
                self.advance();
                Ok(Expr::Literal(Literal::String(s)))
            }
            Token::IntegerLit(n) => {
                self.advance();
                Ok(Expr::Literal(Literal::Integer(n)))
            }
            Token::FloatLit(n) => {
                self.advance();
                Ok(Expr::Literal(Literal::Float(n)))
            }
            Token::BoolLit(b) => {
                self.advance();
                Ok(Expr::Literal(Literal::Bool(b)))
            }
            Token::NullLit => {
                self.advance();
                Ok(Expr::Literal(Literal::Null))
            }
            Token::DurationLit(d) => {
                self.advance();
                Ok(Expr::Literal(Literal::Duration(d)))
            }
            Token::Parameter(name) => {
                self.advance();
                Ok(Expr::Parameter(name))
            }
            Token::Star => {
                self.advance();
                Ok(Expr::Wildcard)
            }
            Token::LParen => {
                self.advance();
                let expr = self.parse_expr()?;
                self.expect_token(&Token::RParen)?;
                Ok(expr)
            }
            Token::Ident(name) => {
                let name = name.clone();
                self.advance();

                // Handle dotted column names like user.id
                let mut full_name = name;
                while self.check(&Token::Dot) {
                    self.advance();
                    let part = self.expect_ident()?;
                    full_name.push('.');
                    full_name.push_str(&part);
                }

                // Check if it's a function call
                if self.check(&Token::LParen) {
                    self.advance();
                    let mut args = Vec::new();
                    if !self.check(&Token::RParen) {
                        args = self.parse_expr_list()?;
                    }
                    self.expect_token(&Token::RParen)?;
                    Ok(Expr::Function {
                        name: full_name,
                        args,
                    })
                } else {
                    Ok(Expr::Column(full_name))
                }
            }
            Token::Ago => {
                self.advance();
                self.expect_token(&Token::LParen)?;
                let dur = self.expect_duration()?;
                self.expect_token(&Token::RParen)?;
                Ok(Expr::Function {
                    name: "ago".to_string(),
                    args: vec![Expr::Literal(Literal::Duration(dur))],
                })
            }
            // Allow aggregation keywords to be used as column names (e.g., `sort count desc`)
            Token::Count | Token::Sum | Token::Avg | Token::Min | Token::Max => {
                let name = format!("{:?}", self.current()).to_lowercase();
                self.advance();
                // If followed by `(`, treat as function call
                if self.check(&Token::LParen) {
                    self.advance();
                    let mut args = Vec::new();
                    if !self.check(&Token::RParen) {
                        args = self.parse_expr_list()?;
                    }
                    self.expect_token(&Token::RParen)?;
                    Ok(Expr::Function { name, args })
                } else {
                    Ok(Expr::Column(name))
                }
            }
            _ => Err(self.unexpected("expression")),
        }
    }

    // Helpers
    fn current(&self) -> &Token {
        self.tokens.get(self.pos).unwrap_or(&Token::NullLit)
    }

    fn advance(&mut self) {
        if self.pos < self.tokens.len() {
            self.pos += 1;
        }
    }

    fn check(&self, token: &Token) -> bool {
        self.current() == token
    }

    fn expect_token(&mut self, expected: &Token) -> Result<(), LqlError> {
        if self.current() == expected {
            self.advance();
            Ok(())
        } else {
            Err(self.unexpected(&format!("{}", expected)))
        }
    }

    fn expect_keyword(&mut self, keyword: &Token) -> Result<(), LqlError> {
        self.expect_token(keyword)
    }

    fn expect_ident(&mut self) -> Result<String, LqlError> {
        match self.current().clone() {
            Token::Ident(name) => {
                self.advance();
                Ok(name)
            }
            // Aggregate names are valid output aliases (notably `as count`).
            Token::Count => {
                self.advance();
                Ok("count".to_string())
            }
            Token::Sum => {
                self.advance();
                Ok("sum".to_string())
            }
            Token::Avg => {
                self.advance();
                Ok("avg".to_string())
            }
            Token::Min => {
                self.advance();
                Ok("min".to_string())
            }
            Token::Max => {
                self.advance();
                Ok("max".to_string())
            }
            _ => Err(self.unexpected("identifier")),
        }
    }

    fn expect_integer(&mut self) -> Result<i64, LqlError> {
        match self.current() {
            Token::IntegerLit(n) => {
                let n = *n;
                self.advance();
                Ok(n)
            }
            _ => Err(self.unexpected("integer")),
        }
    }

    /// Convert a parsed `i64` count to `usize` without truncating on 32-bit
    /// targets. The old `as usize` cast silently wrapped large values there.
    fn checked_count(value: i64, label: &str) -> Result<usize, LqlError> {
        if value < 0 {
            return Err(LqlError::Compile {
                message: format!("{label} must be non-negative"),
                span: None,
            });
        }
        usize::try_from(value).map_err(|_| LqlError::Compile {
            message: format!("{label} is out of range for this platform"),
            span: None,
        })
    }

    fn expect_duration(&mut self) -> Result<Duration, LqlError> {
        match self.current().clone() {
            Token::DurationLit(d) => {
                self.advance();
                Ok(d)
            }
            _ => Err(self.unexpected("duration (e.g. 1h, 30m, 7d)")),
        }
    }

    fn unexpected(&self, expected: &str) -> LqlError {
        if self.pos >= self.tokens.len() {
            return LqlError::UnexpectedEof;
        }
        let token = self.current().clone();
        let pos = self.pos;
        LqlError::UnexpectedToken {
            token: format!("{}", token),
            expected: expected.to_string(),
            pos,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lexer::Lexer;

    fn parse(input: &str) -> Pipeline {
        let tokens = Lexer::new(input).tokenize().unwrap();
        Parser::new(tokens).parse().unwrap()
    }

    #[test]
    fn simple_from_where_limit() {
        let p = parse(r#"from events | where level = "error" | limit 10"#);
        assert_eq!(p.statements.len(), 3);
        assert!(matches!(&p.statements[0], Statement::From(Source::Events)));
        assert!(matches!(&p.statements[1], Statement::Where(_)));
        assert!(matches!(&p.statements[2], Statement::Limit(10)));
    }

    #[test]
    fn summarize_with_by() {
        let p = parse(r#"from events | summarize count(), avg(duration_ms) by service"#);
        assert_eq!(p.statements.len(), 2);
        if let Statement::Summarize { aggregations, by } = &p.statements[1] {
            assert_eq!(aggregations.len(), 2);
            assert_eq!(by.len(), 1);
        } else {
            panic!("expected Summarize");
        }
    }

    #[test]
    fn where_with_and() {
        let p = parse(r#"from events | where level = "error" and service = "checkout""#);
        if let Statement::Where(Expr::BinaryOp { op, .. }) = &p.statements[1] {
            assert_eq!(*op, BinOp::And);
        } else {
            panic!("expected BinaryOp AND");
        }
    }

    #[test]
    fn sort_desc() {
        let p = parse("from events | sort duration_ms desc | limit 5");
        if let Statement::Sort { order, .. } = &p.statements[1] {
            assert_eq!(*order, Order::Desc);
        } else {
            panic!("expected Sort");
        }
    }
    #[test]
    fn sort_multiple_keys() {
        let p = parse("from events | sort timestamp asc, event_id asc");
        assert_eq!(p.statements.len(), 2);
        assert!(matches!(
            &p.statements[1],
            Statement::SortBy { keys }
                if keys == &vec![
                    (Expr::Column("timestamp".to_string()), Order::Asc),
                    (Expr::Column("event_id".to_string()), Order::Asc),
                ]
        ));
    }

    #[test]
    fn separately_piped_sorts_remain_separate() {
        let p = parse("from events | sort timestamp asc | sort event_id asc");
        assert_eq!(p.statements.len(), 3);
        assert!(matches!(&p.statements[1], Statement::Sort { .. }));
        assert!(matches!(&p.statements[2], Statement::Sort { .. }));
    }

    #[test]
    fn project_extend() {
        let p =
            parse("from events | project service, event | extend is_error = (level = \"error\")");
        assert_eq!(p.statements.len(), 3);
        assert!(matches!(&p.statements[1], Statement::Project(_)));
        assert!(matches!(&p.statements[2], Statement::Extend { .. }));
    }

    #[test]
    fn project_computed_alias_assignment() {
        let pipeline = parse("from events | project magnitude = abs(duration_ms)");
        assert!(matches!(
            &pipeline.statements[1],
            Statement::Project(exprs)
                if matches!(
                    exprs.as_slice(),
                    [Expr::Alias { name, expr }]
                        if name == "magnitude"
                            && matches!(expr.as_ref(), Expr::Function { name, .. } if name == "abs")
                )
        ));
    }

    #[test]
    fn timeseries() {
        let p = parse("from events | timeseries 5m");
        assert!(matches!(&p.statements[1], Statement::Timeseries { .. }));
    }

    #[test]
    fn nested_column_in_where() {
        let p = parse(r#"from events | where user.id = "u123""#);
        if let Statement::Where(Expr::BinaryOp { .. }) = &p.statements[1] {
            // user.id is parsed as Column("user") Dot Column("id") — need dotted column support
            // For now, just verify it parses
        }
    }

    #[test]
    fn named_parameter_parses_as_expression() {
        let pipeline = parse("from events | where event_id = $id");
        if let Statement::Where(Expr::BinaryOp { right, .. }) = &pipeline.statements[1] {
            assert_eq!(**right, Expr::Parameter("id".to_string()));
        } else {
            panic!("expected parameter comparison");
        }
    }
    #[test]
    fn percentile_aggregate_accepts_named_percentile() {
        let pipeline =
            parse("from events | summarize percentile(duration_ms, 99.0) as pctl by service");
        if let Statement::Summarize { aggregations, .. } = &pipeline.statements[1] {
            assert_eq!(aggregations[0].function, AggFunction::Percentile(99.0));
            assert_eq!(aggregations[0].alias.as_deref(), Some("pctl"));
        } else {
            panic!("expected Summarize");
        }
    }
    #[test]
    fn offset_stage_parses() {
        let pipeline = parse("from events | offset 10 | limit 5");
        assert!(matches!(&pipeline.statements[1], Statement::Offset(10)));
    }

    #[test]
    fn ten_thousand_nested_parens_return_diagnostic() {
        let input = format!(
            "from events | where {}1{}",
            "(".repeat(10_000),
            ")".repeat(10_000)
        );
        let result = Parser::new(Lexer::new(&input).tokenize().unwrap()).parse();
        match result {
            Err(LqlError::RecursionLimitExceeded { max_depth }) => {
                assert_eq!(max_depth, DEFAULT_MAX_DEPTH)
            }
            Ok(_) => panic!("deeply nested parentheses unexpectedly parsed"),
            Err(other) => panic!("unexpected error: {other}"),
        }
    }

    #[test]
    fn ten_thousand_nested_function_calls_return_diagnostic() {
        let input = format!(
            "from events | where {}x{}",
            "f(".repeat(10_000),
            ")".repeat(10_000)
        );
        let result = Parser::new(Lexer::new(&input).tokenize().unwrap()).parse();
        match result {
            Err(LqlError::RecursionLimitExceeded { max_depth }) => {
                assert_eq!(max_depth, DEFAULT_MAX_DEPTH)
            }
            Ok(_) => panic!("deeply nested function calls unexpectedly parsed"),
            Err(other) => panic!("unexpected error: {other}"),
        }
    }

    #[test]
    fn max_depth_is_configurable() {
        let input = "from events | where (((((1)))))";
        let tokens = || Lexer::new(input).tokenize().unwrap();

        assert!(matches!(
            Parser::with_max_depth(tokens(), 3).parse(),
            Err(LqlError::RecursionLimitExceeded { max_depth: 3 })
        ));
        assert!(Parser::with_max_depth(tokens(), 10).parse().is_ok());
    }

    #[test]
    fn depth_is_released_between_sibling_expressions() {
        let terms = (0..100)
            .map(|n| format!("f({n}) = {n}"))
            .collect::<Vec<_>>()
            .join(" and ");
        let input = format!("from events | where {terms}");
        assert!(
            Parser::with_max_depth(Lexer::new(&input).tokenize().unwrap(), 2)
                .parse()
                .is_ok()
        );
    }

    #[test]
    fn checked_count_rejects_negative_and_overflow() {
        assert_eq!(Parser::checked_count(0, "limit").unwrap(), 0);
        assert!(Parser::checked_count(-1, "limit")
            .unwrap_err()
            .to_string()
            .contains("non-negative"));

        let largest = Parser::checked_count(i64::MAX, "limit");
        if cfg!(target_pointer_width = "64") {
            assert_eq!(largest.unwrap(), i64::MAX as usize);
        } else {
            assert!(largest.is_err());
        }
    }
}
