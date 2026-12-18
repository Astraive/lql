use crate::ast::*;
use crate::error::{LqlError, Span};
use crate::lexer::{SpannedToken, Token};
use crate::limits::CompileBudget;

/// Default maximum nesting depth for expressions (parentheses, function calls,
/// and chained binary operators).
///
/// Each nested expression descends through roughly nine parser frames, so a
/// conservative limit keeps the parser well within the thread stack while still
/// allowing realistic queries. Use [`Parser::with_max_depth`] to override it.
pub const DEFAULT_MAX_DEPTH: usize = 128;

/// Default maximum number of stages (including the initial `from` stage) in a
/// single pipeline.
pub const DEFAULT_MAX_STAGES: usize = 64;

pub struct Parser {
    tokens: Vec<Token>,
    token_spans: Option<Vec<Span>>,
    statement_spans: Vec<Span>,
    node_spans: Vec<StatementNodeSpans>,
    expression_spans: Vec<ExprNodeSpans>,
    aggregate_spans: Vec<AggregateNodeSpans>,
    pos: usize,
    /// Current expression nesting depth.
    depth: usize,
    /// Maximum allowed expression nesting depth.
    max_depth: usize,
    /// Cooperative compilation timeout budget.
    budget: CompileBudget,
    /// Maximum allowed pipeline stages.
    max_stages: usize,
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
            node_spans: Vec::new(),
            expression_spans: Vec::new(),
            aggregate_spans: Vec::new(),
            statement_spans: Vec::new(),
            pos: 0,
            depth: 0,
            max_depth,
            budget: CompileBudget::unlimited(),
            max_stages: DEFAULT_MAX_STAGES,
        }
    }

    pub(crate) fn with_max_depth_and_budget(
        tokens: Vec<Token>,
        max_depth: usize,
        budget: CompileBudget,
    ) -> Self {
        let mut parser = Self::with_max_depth(tokens, max_depth);
        parser.budget = budget;
        parser
    }

    /// Override the maximum number of pipeline stages allowed by this parser.
    pub fn with_max_stages(mut self, max_stages: usize) -> Self {
        self.max_stages = max_stages;
        self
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
        Self::from_spanned_tokens_with_budget(tokens, max_depth, CompileBudget::unlimited())
    }

    pub(crate) fn from_spanned_tokens_with_budget(
        tokens: Vec<SpannedToken>,
        max_depth: usize,
        budget: CompileBudget,
    ) -> Self {
        let (tokens, spans): (Vec<_>, Vec<_>) = tokens
            .into_iter()
            .map(|token| (token.token, token.span))
            .unzip();
        let mut parser = Self::with_max_depth_and_budget(tokens, max_depth, budget);
        parser.token_spans = Some(spans);
        parser
    }

    pub(crate) fn into_budget(self) -> CompileBudget {
        self.budget
    }

    /// Parse and retain the original token byte ranges alongside the AST.
    pub fn parse_spanned(&mut self) -> Result<SpannedParsedPipeline, LqlError> {
        let pipeline = self.parse()?;
        Ok(SpannedParsedPipeline {
            pipeline,
            token_spans: self.token_spans.take().unwrap_or_default(),
            statement_spans: std::mem::take(&mut self.statement_spans),
            node_spans: NodeSpans {
                statements: std::mem::take(&mut self.node_spans),
            },
        })
    }

    pub fn parse(&mut self) -> Result<Pipeline, LqlError> {
        self.statement_spans.clear();
        self.node_spans.clear();
        self.expression_spans.clear();
        self.aggregate_spans.clear();
        let mut statements = Vec::new();

        // First statement must be 'from'
        if self.max_stages == 0 {
            return Err(LqlError::RecursionLimitExceeded {
                max_depth: self.max_stages,
            });
        }
        // Optional leading `let` bindings before `from`
        while self.check(&Token::Let) {
            if statements.len() >= self.max_stages {
                return Err(LqlError::RecursionLimitExceeded {
                    max_depth: self.max_stages,
                });
            }
            let start = self.pos;
            let expr_start = self.expression_spans.len();
            let agg_start = self.aggregate_spans.len();
            let statement = self.parse_let()?;
            self.push_statement_span(start, self.pos, &statement, expr_start, agg_start);
            statements.push(statement);
            if self.check(&Token::Semicolon) || self.check(&Token::Pipe) {
                self.advance();
            }
        }

        if statements.len() >= self.max_stages {
            return Err(LqlError::RecursionLimitExceeded {
                max_depth: self.max_stages,
            });
        }

        // First relational stage must be 'from'
        let start = self.pos;
        let expr_start = self.expression_spans.len();
        let agg_start = self.aggregate_spans.len();
        let statement = self.parse_from()?;
        self.push_statement_span(start, self.pos, &statement, expr_start, agg_start);
        statements.push(statement);

        while self.pos < self.tokens.len() {
            self.budget.check()?;
            self.expect_token(&Token::Pipe)?;
            if statements.len() >= self.max_stages {
                return Err(LqlError::RecursionLimitExceeded {
                    max_depth: self.max_stages,
                });
            }
            let start = self.pos;
            let expr_start = self.expression_spans.len();
            let agg_start = self.aggregate_spans.len();
            let statement = if self.check(&Token::Sort) {
                self.parse_sort()?
            } else {
                self.parse_statement()?
            };
            self.push_statement_span(start, self.pos, &statement, expr_start, agg_start);
            statements.push(statement);
        }

        Ok(Pipeline { statements })
    }

    fn token_span(&self, index: usize) -> Span {
        self.token_spans
            .as_ref()
            .and_then(|spans| spans.get(index).copied())
            .unwrap_or_else(|| Span::empty(0))
    }

    fn range_span(&self, start: usize, end: usize) -> Span {
        if start >= end {
            return Span::empty(0);
        }
        Span::new(self.token_span(start).start, self.token_span(end - 1).end)
    }

    fn push_leaf(&mut self, span: Span, name: Option<Span>) {
        self.expression_spans.push(ExprNodeSpans {
            span,
            name,
            alias: None,
            children: Vec::new(),
        });
    }

    fn compose_expr(&mut self, span: Span, name: Option<Span>, child_count: usize) {
        let children = self
            .expression_spans
            .split_off(self.expression_spans.len().saturating_sub(child_count));
        self.expression_spans.push(ExprNodeSpans {
            span,
            name,
            children,
            alias: None,
        });
    }
    fn compose_children(&mut self, name: Option<Span>, child_count: usize) {
        let start = self.expression_spans[self.expression_spans.len() - child_count..]
            .first()
            .map_or(0, |span| span.span.start);
        let end = self
            .expression_spans
            .last()
            .map_or(start, |span| span.span.end);
        self.compose_expr(Span::new(start, end), name, child_count);
    }

    fn push_statement_span(
        &mut self,
        start: usize,
        end: usize,
        statement: &Statement,
        expr_start: usize,
        agg_start: usize,
    ) {
        let span = self.range_span(start, end);
        self.statement_spans.push(span);
        let source = if matches!(statement, Statement::From(_)) {
            Some(self.token_span(start + 1))
        } else {
            None
        };
        let expressions = self.expression_spans.split_off(expr_start);
        let aggregations = self.aggregate_spans.split_off(agg_start);
        self.node_spans.push(StatementNodeSpans {
            span,
            source,
            expressions,
            aggregations,
        });
    }

    fn parse_optional_nulls_order(&mut self) -> Result<Option<NullsOrder>, LqlError> {
        if !self.check(&Token::Nulls) {
            return Ok(None);
        }
        self.advance();
        match self.current() {
            Token::Ident(word) if word.eq_ignore_ascii_case("first") => {
                self.advance();
                Ok(Some(NullsOrder::First))
            }
            Token::Ident(word) if word.eq_ignore_ascii_case("last") => {
                self.advance();
                Ok(Some(NullsOrder::Last))
            }
            _ => Err(self.unexpected("'first' or 'last' after 'nulls'")),
        }
    }

    fn parse_nulls_order(&mut self) -> Result<NullsOrder, LqlError> {
        Ok(self.parse_optional_nulls_order()?.unwrap_or_default())
    }

    fn parse_sort(&mut self) -> Result<Statement, LqlError> {
        self.expect_keyword(&Token::Sort)?;
        if self.check(&Token::By) {
            self.advance();
        }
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
            let nulls = self.parse_nulls_order()?;
            keys.push((field, order, nulls));
            if !self.check(&Token::Comma) {
                break;
            }
            self.advance();
        }
        if keys.len() == 1 {
            let (field, order, nulls) = keys.pop().expect("one sort key");
            Ok(Statement::Sort {
                field,
                order,
                nulls,
            })
        } else {
            Ok(Statement::SortBy { keys })
        }
    }

    fn parse_let(&mut self) -> Result<Statement, LqlError> {
        self.expect_keyword(&Token::Let)?;
        let alias_pos = self.pos;
        let name = self.expect_ident()?;
        self.expect_token(&Token::Eq)?;
        let expr = self.parse_expr()?;
        let alias_span = self.token_span(alias_pos);
        if let Some(span) = self.expression_spans.last_mut() {
            span.alias = Some(alias_span);
        }
        Ok(Statement::Let { name, expr })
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
                if self.check(&Token::Minus) {
                    if let Some(Token::Ident(sub)) = self.tokens.get(self.pos + 1).cloned() {
                        if sub.eq_ignore_ascii_case("away") {
                            self.advance();
                            self.advance();
                            return Ok(Statement::ProjectAway(self.parse_project_away_list()?));
                        }
                        if sub.eq_ignore_ascii_case("rename") {
                            self.advance();
                            self.advance();
                            return Ok(Statement::ProjectRename(
                                self.parse_project_rename_list()?,
                            ));
                        }
                    }
                }
                let fields = self.parse_project_list()?;
                Ok(Statement::Project(fields))
            }
            Token::Extend => {
                self.advance();
                let mut assignments = Vec::new();
                loop {
                    let alias_pos = self.pos;
                    let name = self.expect_ident()?;
                    self.expect_token(&Token::Eq)?;
                    let expr = self.parse_expr()?;
                    let alias_span = self.token_span(alias_pos);
                    if let Some(span) = self.expression_spans.last_mut() {
                        span.alias = Some(alias_span);
                    }
                    assignments.push(ExtendAssignment { name, expr });
                    if !self.check(&Token::Comma) {
                        break;
                    }
                    self.advance();
                }
                Ok(Statement::Extend { assignments })
            }
            Token::Let => self.parse_let(),
            Token::Top => {
                self.advance();
                let n = self.expect_integer()?;
                let count = Self::checked_count(n, "top count")?;
                let mut has_leading_order = false;
                let mut order = if self.check(&Token::Asc) {
                    self.advance();
                    has_leading_order = true;
                    Order::Asc
                } else if self.check(&Token::Desc) {
                    self.advance();
                    has_leading_order = true;
                    Order::Desc
                } else {
                    Order::Desc
                };
                let leading_nulls = self.parse_optional_nulls_order()?;
                self.expect_keyword(&Token::By)?;
                let by = self.parse_expr_list()?;
                if !has_leading_order && leading_nulls.is_none() {
                    if self.check(&Token::Asc) {
                        self.advance();
                        order = Order::Asc;
                    } else if self.check(&Token::Desc) {
                        self.advance();
                        order = Order::Desc;
                    }
                }
                let nulls = match leading_nulls {
                    Some(nulls) => nulls,
                    None => self.parse_nulls_order()?,
                };
                Ok(Statement::Top {
                    count,
                    by,
                    order,
                    nulls,
                })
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
            self.budget.check()?;
            self.advance();
            aggs.push(self.parse_agg()?);
        }
        Ok(aggs)
    }

    fn parse_agg(&mut self) -> Result<AggExpr, LqlError> {
        // Support both `count() as cnt` and `cnt = count()` syntax
        let leading_alias_start = if matches!(self.current(), Token::Ident(_))
            && self.tokens.get(self.pos + 1) == Some(&Token::Eq)
        {
            Some(self.pos)
        } else {
            None
        };
        let leading_alias = if leading_alias_start.is_some() {
            let name = match self.current().clone() {
                Token::Ident(name) => name,
                _ => unreachable!(),
            };
            self.advance();
            self.advance();
            Some(name)
        } else {
            None
        };
        let function_start = self.pos;
        let expr_start = self.expression_spans.len();

        let name = match self.current().clone() {
            Token::Ident(name) => {
                self.advance();
                name
            }
            _ => return Err(self.unexpected("aggregation function")),
        };
        self.expect_token(&Token::LParen)?;
        let args = if !self.check(&Token::RParen) {
            self.parse_expr_list()?
        } else {
            Vec::new()
        };
        self.expect_token(&Token::RParen)?;

        let function = match crate::functions::aggregate_signature(&name) {
            Some(signature) => match signature.kind {
                crate::functions::AggregateKind::Count => AggFunction::Count,
                crate::functions::AggregateKind::CountIf => AggFunction::CountIf,
                crate::functions::AggregateKind::Sum => AggFunction::Sum,
                crate::functions::AggregateKind::SumIf => AggFunction::SumIf,
                crate::functions::AggregateKind::Avg => AggFunction::Avg,
                crate::functions::AggregateKind::Min => AggFunction::Min,
                crate::functions::AggregateKind::Max => AggFunction::Max,
                crate::functions::AggregateKind::DCount => AggFunction::DCount,
                crate::functions::AggregateKind::P50 => AggFunction::P50,
                crate::functions::AggregateKind::P95 => AggFunction::P95,
                crate::functions::AggregateKind::P99 => AggFunction::P99,
                crate::functions::AggregateKind::Percentile => {
                    let percentile = match args.get(1) {
                        Some(Expr::Literal(Literal::Float(value))) => *value,
                        Some(Expr::Literal(Literal::Integer(value))) => *value as f64,
                        _ => f64::NAN,
                    };
                    AggFunction::Percentile(percentile)
                }
                crate::functions::AggregateKind::ArgMin => AggFunction::ArgMin,
                crate::functions::AggregateKind::ArgMax => AggFunction::ArgMax,
                crate::functions::AggregateKind::First => AggFunction::First,
                crate::functions::AggregateKind::Last => AggFunction::Last,
                crate::functions::AggregateKind::Histogram => AggFunction::Histogram,
            },
            None => AggFunction::Unknown(name),
        };

        // Optional trailing alias: "as name"
        let mut trailing_alias_span = None;
        let trailing_alias = if self.check(&Token::As) {
            self.advance();
            let alias_pos = self.pos;
            let name = self.expect_ident()?;
            trailing_alias_span = Some(self.token_span(alias_pos));
            Some(name)
        } else {
            None
        };

        let alias = leading_alias.or(trailing_alias);
        let alias_span = leading_alias_start
            .map(|index| self.token_span(index))
            .or(trailing_alias_span);
        let arguments = self.expression_spans.split_off(expr_start);
        let span_start = leading_alias_start.unwrap_or(function_start);
        let span = self.range_span(span_start, self.pos);
        self.aggregate_spans.push(AggregateNodeSpans {
            span,
            function: self.token_span(function_start),
            arguments,
            alias: alias_span,
        });

        Ok(AggExpr {
            function,
            args,
            alias,
        })
    }

    fn parse_dotted_name(&mut self) -> Result<(String, Span), LqlError> {
        let start = self.pos;
        let mut full_name = self.expect_ident()?;
        while self.check(&Token::Dot) {
            self.advance();
            let part = self.expect_ident()?;
            full_name.push('.');
            full_name.push_str(&part);
        }
        Ok((full_name, self.range_span(start, self.pos)))
    }

    fn parse_project_away_list(&mut self) -> Result<Vec<String>, LqlError> {
        let mut cols = Vec::new();
        loop {
            let (name, span) = self.parse_dotted_name()?;
            self.push_leaf(span, Some(span));
            cols.push(name);
            if !self.check(&Token::Comma) {
                break;
            }
            self.advance();
        }
        Ok(cols)
    }

    fn parse_project_rename_list(&mut self) -> Result<Vec<RenameAssignment>, LqlError> {
        let mut renames = Vec::new();
        loop {
            let start = self.pos;
            let new_pos = self.pos;
            let new_name = self.expect_ident()?;
            let new_span = self.token_span(new_pos);
            self.expect_token(&Token::Eq)?;
            let (old_name, old_span) = self.parse_dotted_name()?;
            let full_span = self.range_span(start, self.pos);
            self.expression_spans.push(ExprNodeSpans {
                span: full_span,
                name: Some(old_span),
                alias: Some(new_span),
                children: Vec::new(),
            });
            renames.push(RenameAssignment { new_name, old_name });
            if !self.check(&Token::Comma) {
                break;
            }
            self.advance();
        }
        Ok(renames)
    }

    fn parse_expr_list(&mut self) -> Result<Vec<Expr>, LqlError> {
        let mut exprs = Vec::new();
        exprs.push(self.parse_expr()?);
        while self.check(&Token::Comma) {
            self.budget.check()?;
            self.advance();
            exprs.push(self.parse_expr()?);
        }
        Ok(exprs)
    }

    fn parse_project_list(&mut self) -> Result<Vec<Expr>, LqlError> {
        let mut exprs = Vec::new();
        loop {
            self.budget.check()?;
            let alias = match (self.current().clone(), self.tokens.get(self.pos + 1)) {
                (Token::Ident(name), Some(Token::Eq)) => Some((name, self.pos)),
                _ => None,
            };
            if let Some((name, alias_pos)) = alias {
                self.advance();
                self.advance();
                let expr = self.parse_expr()?;
                let span = self.range_span(alias_pos, self.pos);
                let child = self.expression_spans.pop().unwrap_or_default();
                self.expression_spans.push(ExprNodeSpans {
                    span,
                    name: None,
                    alias: Some(self.token_span(alias_pos)),
                    children: vec![child],
                });
                exprs.push(Expr::Alias {
                    name,
                    expr: Box::new(expr),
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

    fn with_depth<T>(
        &mut self,
        f: impl FnOnce(&mut Self) -> Result<T, LqlError>,
    ) -> Result<T, LqlError> {
        self.depth += 1;
        if self.depth > self.max_depth {
            self.depth -= 1;
            return Err(LqlError::RecursionLimitExceeded {
                max_depth: self.max_depth,
            });
        }
        let result = f(self);
        self.depth -= 1;
        result
    }

    // Expression parsing with precedence climbing
    fn parse_expr(&mut self) -> Result<Expr, LqlError> {
        self.parse_or_expr()
    }

    fn parse_or_expr(&mut self) -> Result<Expr, LqlError> {
        let mut left = self.parse_and_expr()?;
        let saved_depth = self.depth;
        let result = (|| {
            while self.check(&Token::Or) {
                self.depth += 1;
                if self.depth > self.max_depth {
                    return Err(LqlError::RecursionLimitExceeded {
                        max_depth: self.max_depth,
                    });
                }
                self.advance();
                let right = self.parse_and_expr()?;
                self.compose_children(None, 2);
                left = Expr::BinaryOp {
                    left: Box::new(left),
                    op: BinOp::Or,
                    right: Box::new(right),
                };
            }
            Ok(left)
        })();
        self.depth = saved_depth;
        result
    }

    fn parse_and_expr(&mut self) -> Result<Expr, LqlError> {
        let mut left = self.parse_not_expr()?;
        let saved_depth = self.depth;
        let result = (|| {
            while self.check(&Token::And) {
                self.depth += 1;
                if self.depth > self.max_depth {
                    return Err(LqlError::RecursionLimitExceeded {
                        max_depth: self.max_depth,
                    });
                }
                self.advance();
                let right = self.parse_not_expr()?;
                self.compose_children(None, 2);
                left = Expr::BinaryOp {
                    left: Box::new(left),
                    op: BinOp::And,
                    right: Box::new(right),
                };
            }
            Ok(left)
        })();
        self.depth = saved_depth;
        result
    }

    fn parse_not_expr(&mut self) -> Result<Expr, LqlError> {
        if self.check(&Token::Not) {
            let start = self.pos;
            self.advance();
            let expr = self.parse_comparison()?;
            self.compose_expr(self.range_span(start, self.pos), None, 1);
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
                    self.compose_children(None, 2);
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
        self.compose_children(None, 2);
        Ok(Expr::BinaryOp {
            left: Box::new(left),
            op,
            right: Box::new(right),
        })
    }

    fn parse_in_list(&mut self, left: Expr, negated: bool) -> Result<Expr, LqlError> {
        self.with_depth(|parser| {
            parser.expect_token(&Token::LParen)?;
            let values = parser.parse_expr_list()?;
            parser.expect_token(&Token::RParen)?;
            parser.compose_children(None, values.len() + 1);
            Ok(Expr::InList {
                expr: Box::new(left),
                values,
                negated,
            })
        })
    }

    fn parse_between(&mut self, left: Expr, negated: bool) -> Result<Expr, LqlError> {
        self.with_depth(|parser| {
            let low = parser.parse_additive()?;
            parser.expect_token(&Token::And)?;
            let high = parser.parse_additive()?;
            parser.compose_children(None, 3);
            Ok(Expr::Between {
                expr: Box::new(left),
                low: Box::new(low),
                high: Box::new(high),
                negated,
            })
        })
    }

    fn parse_additive(&mut self) -> Result<Expr, LqlError> {
        let mut left = self.parse_multiplicative()?;
        let saved_depth = self.depth;
        let result = (|| {
            loop {
                let op = match self.current() {
                    Token::Plus => BinOp::Add,
                    Token::Minus => BinOp::Sub,
                    _ => break,
                };
                self.depth += 1;
                if self.depth > self.max_depth {
                    return Err(LqlError::RecursionLimitExceeded {
                        max_depth: self.max_depth,
                    });
                }
                self.advance();
                let right = self.parse_multiplicative()?;
                self.compose_children(None, 2);
                left = Expr::BinaryOp {
                    left: Box::new(left),
                    op,
                    right: Box::new(right),
                };
            }
            Ok(left)
        })();
        self.depth = saved_depth;
        result
    }

    fn parse_multiplicative(&mut self) -> Result<Expr, LqlError> {
        let mut left = self.parse_unary()?;
        let saved_depth = self.depth;
        let result = (|| {
            loop {
                let op = match self.current() {
                    Token::Star => BinOp::Mul,
                    Token::Slash => BinOp::Div,
                    Token::Percent => BinOp::Mod,
                    _ => break,
                };
                self.depth += 1;
                if self.depth > self.max_depth {
                    return Err(LqlError::RecursionLimitExceeded {
                        max_depth: self.max_depth,
                    });
                }
                self.advance();
                let right = self.parse_unary()?;
                self.compose_children(None, 2);
                left = Expr::BinaryOp {
                    left: Box::new(left),
                    op,
                    right: Box::new(right),
                };
            }
            Ok(left)
        })();
        self.depth = saved_depth;
        result
    }

    fn parse_unary(&mut self) -> Result<Expr, LqlError> {
        match self.current() {
            Token::Minus => {
                let start = self.pos;
                self.advance();
                let expr = self.parse_primary()?;
                if matches!(expr, Expr::Literal(Literal::Integer(i64::MIN))) {
                    return Err(LqlError::Compile {
                        message: "integer literal negation overflows 64-bit signed integer"
                            .to_string(),
                        span: Some(self.range_span(start, self.pos)),
                    });
                }
                self.compose_expr(self.range_span(start, self.pos), None, 1);
                Ok(Expr::UnaryOp {
                    op: UnaryOp::Neg,
                    expr: Box::new(expr),
                })
            }
            _ => self.parse_primary(),
        }
    }

    /// Every primary expression funnels through `parse_primary`, where nesting
    /// is budgeted alongside `parse_in_list`, `parse_between`, and chained
    /// binary operator loops. Exceeding the budget returns a diagnostic instead
    /// of recursing or building unbounded `Box<Expr>` spines.
    fn parse_primary(&mut self) -> Result<Expr, LqlError> {
        self.budget.check()?;
        self.with_depth(Self::parse_primary_inner)
    }

    fn parse_primary_inner(&mut self) -> Result<Expr, LqlError> {
        if self.pos >= self.tokens.len() {
            return Err(self.unexpected("expression"));
        }
        let start = self.pos;
        let expr_start = self.expression_spans.len();
        let expr = match self.current().clone() {
            Token::StringLit(s) => {
                self.advance();
                Expr::Literal(Literal::String(s))
            }
            Token::IntegerLit(n) => {
                self.advance();
                Expr::Literal(Literal::Integer(n))
            }
            Token::FloatLit(n) => {
                self.advance();
                Expr::Literal(Literal::Float(n))
            }
            Token::BoolLit(b) => {
                self.advance();
                Expr::Literal(Literal::Bool(b))
            }
            Token::NullLit => {
                self.advance();
                Expr::Literal(Literal::Null)
            }
            Token::DurationLit(d) => {
                self.advance();
                Expr::Literal(Literal::Duration(d))
            }
            Token::Parameter(name) => {
                self.advance();
                Expr::Parameter(name)
            }
            Token::Star => {
                self.advance();
                Expr::Wildcard
            }
            Token::LParen => {
                self.advance();
                let expr = self.parse_expr()?;
                self.expect_token(&Token::RParen)?;
                let grouped_span = self.range_span(start, self.pos);
                if let Some(root) = self.expression_spans.last_mut() {
                    root.span = grouped_span;
                }
                return Ok(expr);
            }
            Token::Ident(name) => {
                self.advance();
                let mut full_name = name;
                while self.check(&Token::Dot) {
                    self.advance();
                    let part = self.expect_ident()?;
                    full_name.push('.');
                    full_name.push_str(&part);
                }
                let name_end = self.pos;
                if self.check(&Token::LParen) {
                    self.advance();
                    let mut args = Vec::new();
                    if !self.check(&Token::RParen) {
                        args = self.parse_expr_list()?;
                    }
                    self.expect_token(&Token::RParen)?;
                    let expr = Expr::Function {
                        name: full_name,
                        args,
                    };
                    let name_span = self.range_span(start, name_end);
                    self.compose_expr(
                        self.range_span(start, self.pos),
                        Some(name_span),
                        match &expr {
                            Expr::Function { args, .. } => args.len(),
                            _ => 0,
                        },
                    );
                    return Ok(expr);
                }
                let expr = Expr::Column(full_name);
                self.push_leaf(
                    self.range_span(start, self.pos),
                    Some(self.range_span(start, name_end)),
                );
                return Ok(expr);
            }
            Token::Ago => {
                self.advance();
                self.expect_token(&Token::LParen)?;
                let arg_start = self.pos;
                let dur = self.expect_duration()?;
                self.push_leaf(self.range_span(arg_start, self.pos), None);
                self.expect_token(&Token::RParen)?;
                let name_span = self.token_span(start);
                let expr = Expr::Function {
                    name: "ago".to_string(),
                    args: vec![Expr::Literal(Literal::Duration(dur))],
                };
                self.compose_expr(self.range_span(start, self.pos), Some(name_span), 1);
                return Ok(expr);
            }
            _ => return Err(self.unexpected("expression")),
        };
        self.push_leaf(self.range_span(start, self.pos), None);
        let _ = expr_start;
        Ok(expr)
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

    fn eof_span(&self) -> Option<Span> {
        self.token_spans.as_ref().map(|spans| {
            spans
                .last()
                .map(|span| Span::empty(span.end))
                .unwrap_or_else(|| Span::empty(0))
        })
    }

    fn unexpected(&self, expected: &str) -> LqlError {
        if self.pos >= self.tokens.len() {
            return LqlError::UnexpectedEof {
                span: self.eof_span(),
            };
        }
        let token = self.current().clone();
        let raw_span = self.token_span(self.pos);
        let (token_display, span) = if token == Token::Eq
            && self.pos > 0
            && self.tokens.get(self.pos - 1) == Some(&Token::Eq)
        {
            if let Some(prev_span) = self
                .token_spans
                .as_ref()
                .and_then(|spans| spans.get(self.pos - 1).copied())
                .filter(|prev| prev.end == raw_span.start)
            {
                ("==".to_string(), Span::new(prev_span.start, raw_span.end))
            } else {
                (format!("{}", token), raw_span)
            }
        } else {
            (format!("{}", token), raw_span)
        };

        LqlError::UnexpectedToken {
            token: token_display,
            expected: expected.to_string(),
            span,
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
    fn parse_spanned(input: &str) -> SpannedParsedPipeline {
        let tokens = Lexer::new(input).tokenize_spanned().unwrap();
        Parser::from_spanned_tokens(tokens).parse_spanned().unwrap()
    }

    fn source_span(input: &str, needle: &str) -> Span {
        let start = input.find(needle).unwrap();
        Span::new(start, start + needle.len())
    }

    #[test]
    fn expression_sidecar_captures_nested_names_and_utf8_byte_ranges() {
        let input = "from events | where \"é\" = f(x + g(x))";
        let parsed = parse_spanned(input);
        assert_eq!(
            parsed.node_spans.statements.len(),
            parsed.pipeline.statements.len()
        );
        let root = &parsed.node_spans.statements[1].expressions[0];
        assert_eq!(root.span, source_span(input, "\"é\" = f(x + g(x))"));
        let call = &root.children[1];
        assert_eq!(call.span, source_span(input, "f(x + g(x))"));
        let f_pos = input.find("f(").unwrap();
        assert_eq!(call.name, Some(Span::new(f_pos, f_pos + 1)));
        let add = &call.children[0];
        assert_eq!(add.span, source_span(input, "x + g(x)"));
        assert_eq!(add.children[0].name, Some(source_span(input, "x")));
        let nested_call = &add.children[1];
        let g_pos = input.find("g(").unwrap();
        assert_eq!(nested_call.name, Some(Span::new(g_pos, g_pos + 1)));
        let first_x = input.find("x +").unwrap();
        let last_x = input.rfind("x)").unwrap();
        assert_eq!(add.children[0].span, Span::new(first_x, first_x + 1));
        assert_eq!(nested_call.children[0].span, Span::new(last_x, last_x + 1));
    }

    #[test]
    fn aggregate_sidecar_captures_calls_arguments_aliases_and_empty_args() {
        let input = "from events | summarize total = sum(f(value)) , count() as n";
        let parsed = parse_spanned(input);
        let statement = &parsed.node_spans.statements[1];
        assert_eq!(statement.aggregations.len(), 2);
        let sum = &statement.aggregations[0];
        assert_eq!(sum.span, source_span(input, "total = sum(f(value))"));
        let sum_pos = input.find("sum(").unwrap();
        assert_eq!(sum.function, Span::new(sum_pos, sum_pos + 3));
        assert_eq!(sum.alias, Some(source_span(input, "total")));
        let arg = sum.arguments.first().unwrap();
        assert_eq!(arg.span, source_span(input, "f(value)"));
        let f_pos = input.find("f(").unwrap();
        assert_eq!(arg.name, Some(Span::new(f_pos, f_pos + 1)));

        let count = &statement.aggregations[1];
        assert_eq!(count.span, source_span(input, "count() as n"));
        assert_eq!(count.function, source_span(input, "count"));
        let alias_pos = input.find("as n").unwrap() + 3;
        assert_eq!(count.alias, Some(Span::new(alias_pos, alias_pos + 1)));
        assert!(count.arguments.is_empty());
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
        if let Statement::Sort { order, nulls, .. } = &p.statements[1] {
            assert_eq!(*order, Order::Desc);
            assert_eq!(*nulls, NullsOrder::Last);
        } else {
            panic!("expected Sort");
        }
    }

    #[test]
    fn sort_nulls_first_and_last() {
        let p = parse("from events | sort duration_ms desc nulls first");
        assert!(matches!(
            &p.statements[1],
            Statement::Sort {
                order: Order::Desc,
                nulls: NullsOrder::First,
                ..
            }
        ));

        let p = parse("from events | sort duration_ms asc nulls last");
        assert!(matches!(
            &p.statements[1],
            Statement::Sort {
                order: Order::Asc,
                nulls: NullsOrder::Last,
                ..
            }
        ));

        let p = parse("from events | sort duration_ms nulls first");
        assert!(matches!(
            &p.statements[1],
            Statement::Sort {
                order: Order::Desc,
                nulls: NullsOrder::First,
                ..
            }
        ));

        let tokens = Lexer::new("from events | sort duration_ms desc nulls")
            .tokenize()
            .unwrap();
        assert!(Parser::new(tokens).parse().is_err());
    }

    #[test]
    fn top_with_optional_nulls_order() {
        let p = parse("from events | top 3 by duration_ms");
        assert!(matches!(
            &p.statements[1],
            Statement::Top {
                count: 3,
                order: Order::Desc,
                nulls: NullsOrder::Last,
                ..
            }
        ));

        let p = parse("from events | top 3 asc nulls first by duration_ms");
        assert!(matches!(
            &p.statements[1],
            Statement::Top {
                count: 3,
                order: Order::Asc,
                nulls: NullsOrder::First,
                ..
            }
        ));

        let p = parse("from events | top 3 by duration_ms desc nulls first");
        assert!(matches!(
            &p.statements[1],
            Statement::Top {
                count: 3,
                order: Order::Desc,
                nulls: NullsOrder::First,
                ..
            }
        ));
    }

    #[test]
    fn sort_multiple_keys() {
        let p = parse("from events | sort timestamp asc, event_id asc");
        assert_eq!(p.statements.len(), 2);
        assert!(matches!(
            &p.statements[1],
            Statement::SortBy { keys }
                if keys == &vec![
                    (Expr::Column("timestamp".to_string()), Order::Asc, NullsOrder::Last),
                    (Expr::Column("event_id".to_string()), Order::Asc, NullsOrder::Last),
                ]
        ));

        let p = parse("from events | sort duration_ms desc nulls first, event_id asc nulls last");
        assert!(matches!(
            &p.statements[1],
            Statement::SortBy { keys }
                if keys == &vec![
                    (Expr::Column("duration_ms".to_string()), Order::Desc, NullsOrder::First),
                    (Expr::Column("event_id".to_string()), Order::Asc, NullsOrder::Last),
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
        let project_items = (0..100)
            .map(|n| format!("f({n})"))
            .collect::<Vec<_>>()
            .join(", ");
        let project_input = format!("from events | project {project_items}");
        let mut project_parser =
            Parser::with_max_depth(Lexer::new(&project_input).tokenize().unwrap(), 2);
        assert!(project_parser.parse().is_ok());
        assert_eq!(project_parser.depth, 0);

        let in_input = format!("from events | where x in ({project_items})");
        let mut in_parser = Parser::with_max_depth(Lexer::new(&in_input).tokenize().unwrap(), 3);
        assert!(in_parser.parse().is_ok());
        assert_eq!(in_parser.depth, 0);
    }

    #[test]
    fn chained_binary_operators_respect_max_depth() {
        for (op, term) in [
            (" and ", "a = 1"),
            (" or ", "a = 1"),
            (" + ", "1"),
            (" * ", "1"),
        ] {
            let chain = std::iter::repeat_n(term, DEFAULT_MAX_DEPTH + 10)
                .collect::<Vec<_>>()
                .join(op);
            let input = format!("from events | where {chain}");
            let mut parser = Parser::new(Lexer::new(&input).tokenize().unwrap());
            let result = parser.parse();
            assert!(
                matches!(
                    result,
                    Err(LqlError::RecursionLimitExceeded {
                        max_depth: DEFAULT_MAX_DEPTH
                    })
                ),
                "expected recursion limit error for chained '{op}', got {result:?}"
            );
            assert_eq!(
                parser.depth, 0,
                "parser depth must be restored after error for '{op}'"
            );
        }
    }

    #[test]
    fn parser_depth_is_restored_after_syntax_errors_in_chained_operators() {
        for input in [
            "from events | where a = 1 and b = 2 and",
            "from events | where a = 1 or b = 2 or",
            "from events | where 1 + 2 +",
            "from events | where 1 * 2 *",
        ] {
            let mut parser = Parser::new(Lexer::new(input).tokenize().unwrap());
            assert!(parser.parse().is_err());
            assert_eq!(
                parser.depth, 0,
                "parser depth leaked after syntax error in '{input}'"
            );
        }
    }

    #[test]
    fn pipeline_stages_respect_max_stages_limit() {
        let at_limit = format!(
            "from events{}",
            " | limit 10".repeat(DEFAULT_MAX_STAGES - 1)
        );
        let parsed = Parser::new(Lexer::new(&at_limit).tokenize().unwrap())
            .parse()
            .expect("pipeline at DEFAULT_MAX_STAGES should parse");
        assert_eq!(parsed.statements.len(), DEFAULT_MAX_STAGES);

        let over_limit = format!("from events{}", " | limit 10".repeat(DEFAULT_MAX_STAGES));
        let err = Parser::new(Lexer::new(&over_limit).tokenize().unwrap())
            .parse()
            .expect_err("pipeline exceeding DEFAULT_MAX_STAGES must be rejected");
        assert!(matches!(
            err,
            LqlError::RecursionLimitExceeded {
                max_depth: DEFAULT_MAX_STAGES
            }
        ));

        let custom_err = Parser::new(
            Lexer::new("from events | limit 1 | limit 2")
                .tokenize()
                .unwrap(),
        )
        .with_max_stages(2)
        .parse()
        .expect_err("custom max_stages must reject excess stages");
        assert!(matches!(
            custom_err,
            LqlError::RecursionLimitExceeded { max_depth: 2 }
        ));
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

    #[test]
    fn unexpected_token_emits_full_utf8_byte_span_for_double_equals() {
        let input = r#"from events | where service == "api""#;
        let tokens = Lexer::new(input).tokenize_spanned().unwrap();
        let err = Parser::from_spanned_tokens(tokens)
            .parse_spanned()
            .unwrap_err();
        let expected = source_span(input, "==");
        assert_eq!(err.code(), "LQL003");
        assert_eq!(err.span(), Some(expected));
        assert_eq!(&input[expected.start..expected.end], "==");
        assert!(err.to_string().contains("'=='"));
    }

    #[test]
    fn unexpected_token_emits_utf8_byte_span_after_multibyte_chars() {
        let input = r#"from events | where message = "héllo 🚀" and service != != "api""#;
        let tokens = Lexer::new(input).tokenize_spanned().unwrap();
        let err = Parser::from_spanned_tokens(tokens)
            .parse_spanned()
            .unwrap_err();
        let second_neq = input.rfind("!=").unwrap();
        let expected = Span::new(second_neq, second_neq + 2);
        assert_eq!(err.code(), "LQL003");
        assert_eq!(err.span(), Some(expected));
        assert_eq!(&input[expected.start..expected.end], "!=");
    }

    #[test]
    fn unexpected_token_emits_multi_char_identifier_span() {
        let input = "from events | where service bogus";
        let tokens = Lexer::new(input).tokenize_spanned().unwrap();
        let err = Parser::from_spanned_tokens(tokens)
            .parse_spanned()
            .unwrap_err();
        let expected = source_span(input, "bogus");
        assert_eq!(err.code(), "LQL003");
        assert_eq!(err.span(), Some(expected));
        assert_eq!(&input[expected.start..expected.end], "bogus");
    }

    #[test]
    fn unexpected_token_records_exact_utf8_byte_span() {
        let input = "from events | where service = \"checkout\" | invalid_stage";
        let tokens = Lexer::new(input).tokenize_spanned().unwrap();
        let err = Parser::from_spanned_tokens(tokens)
            .parse_spanned()
            .unwrap_err();
        let expected = source_span(input, "invalid_stage");
        assert_eq!(err.span(), Some(expected));
        assert_eq!(&input[expected.start..expected.end], "invalid_stage");

        let diagnostic = err.diagnostic();
        assert_eq!(diagnostic.code, "LQL003");
        assert_eq!(diagnostic.primary_span, Some(expected));
        assert_eq!(
            crate::error::line_column(input, expected.start),
            (1, input[..expected.start].chars().count() + 1)
        );
    }

    #[test]
    fn unexpected_token_span_is_accurate_after_multibyte_utf8() {
        let input = "# café 💡\nfrom events | where message = \"日本語\" | bad_keyword";
        let tokens = Lexer::new(input).tokenize_spanned().unwrap();
        let err = Parser::from_spanned_tokens(tokens)
            .parse_spanned()
            .unwrap_err();
        let expected = source_span(input, "bad_keyword");
        assert_eq!(err.span(), Some(expected));
        assert_eq!(&input[expected.start..expected.end], "bad_keyword");

        let line2_prefix = "from events | where message = \"日本語\" | ";
        let expected_col = line2_prefix.chars().count() + 1;
        assert_eq!(
            crate::error::line_column(input, expected.start),
            (2, expected_col)
        );
        let rendered = err.diagnostic().render(input);
        assert!(
            rendered.contains(&format!("at 2:{expected_col}:")),
            "rendered: {rendered}"
        );
        assert!(rendered.contains("\"bad_keyword\""), "rendered: {rendered}");
    }

    #[test]
    fn nested_in_lists_beyond_max_depth_return_recursion_limit() {
        let depth = 3_000;
        let input = format!(
            "from events | where {}1{}",
            "x in (".repeat(depth),
            ")".repeat(depth)
        );
        let tokens = Lexer::new(&input).tokenize().unwrap();
        match Parser::new(tokens).parse() {
            Err(LqlError::RecursionLimitExceeded { max_depth }) => {
                assert_eq!(max_depth, DEFAULT_MAX_DEPTH);
            }
            Ok(_) => panic!("deeply nested IN list unexpectedly parsed"),
            Err(other) => panic!("unexpected error: {other}"),
        }

        let shallow = "from events | where a in (b in (c in (1)))";
        let tokens = || Lexer::new(shallow).tokenize().unwrap();
        assert!(matches!(
            Parser::with_max_depth(tokens(), 3).parse(),
            Err(LqlError::RecursionLimitExceeded { max_depth: 3 })
        ));
        assert!(Parser::with_max_depth(tokens(), 4).parse().is_ok());
    }

    #[test]
    fn binary_chains_beyond_max_depth_return_recursion_limit() {
        for op in ["or", "and", "+", "-", "*", "/", "%"] {
            let chain = (0..500)
                .map(|_| "1")
                .collect::<Vec<_>>()
                .join(&format!(" {op} "));
            let input = format!("from events | where {chain}");
            let tokens = Lexer::new(&input).tokenize().unwrap();
            match Parser::new(tokens).parse() {
                Err(LqlError::RecursionLimitExceeded { max_depth }) => {
                    assert_eq!(max_depth, DEFAULT_MAX_DEPTH, "operator '{op}'");
                }
                Ok(_) => panic!("long '{op}' chain unexpectedly parsed"),
                Err(other) => panic!("unexpected error for '{op}': {other}"),
            }

            let small_chain = (0..5)
                .map(|_| "1")
                .collect::<Vec<_>>()
                .join(&format!(" {op} "));
            let small_input = format!("from events | where {small_chain}");
            let small_tokens = || Lexer::new(&small_input).tokenize().unwrap();
            assert!(matches!(
                Parser::with_max_depth(small_tokens(), 4).parse(),
                Err(LqlError::RecursionLimitExceeded { max_depth: 4 })
            ));
            assert!(Parser::with_max_depth(small_tokens(), 5).parse().is_ok());
        }
    }

    #[test]
    fn pipeline_stage_limit_rejects_excess_stages() {
        let mut input = String::from("from events");
        for _ in 0..DEFAULT_MAX_STAGES {
            input.push_str(" | limit 1");
        }
        let tokens = Lexer::new(&input).tokenize().unwrap();
        let err = Parser::new(tokens).parse().unwrap_err();
        assert!(
            matches!(
                err,
                LqlError::RecursionLimitExceeded {
                    max_depth: DEFAULT_MAX_STAGES
                }
            ),
            "unexpected error: {err}"
        );

        let exact_input = format!("from events{}", " | limit 1".repeat(DEFAULT_MAX_STAGES - 1));
        let exact_tokens = Lexer::new(&exact_input).tokenize().unwrap();
        assert_eq!(
            Parser::new(exact_tokens).parse().unwrap().statements.len(),
            DEFAULT_MAX_STAGES
        );

        let custom_tokens = Lexer::new("from events | limit 1 | limit 1")
            .tokenize()
            .unwrap();
        assert!(Parser::new(custom_tokens)
            .with_max_stages(2)
            .parse()
            .is_err());
    }

    #[test]
    fn unexpected_token_reports_exact_utf8_byte_span() {
        let input = "from events | where message = \"café\"\n| limit nope";
        let tokens = Lexer::new(input).tokenize_spanned().unwrap();
        let err = Parser::from_spanned_tokens(tokens).parse().unwrap_err();
        let expected_span = source_span(input, "nope");
        match &err {
            LqlError::UnexpectedToken { token, span, .. } => {
                assert_eq!(token, "nope");
                assert_eq!(*span, expected_span);
            }
            other => panic!("expected UnexpectedToken, got {other:?}"),
        }
        assert_eq!(err.span(), Some(expected_span));
        assert_eq!(&input[expected_span.start..expected_span.end], "nope");
    }

    #[test]
    fn unexpected_token_uses_utf8_byte_offset_when_spanned() {
        let input = "from events | where message = \"café💡\" | limit \"bad\"";
        let expected_byte_pos = input.find("\"bad\"").unwrap();
        let expected_span = Span::new(expected_byte_pos, expected_byte_pos + "\"bad\"".len());
        let tokens = Lexer::new(input).tokenize_spanned().unwrap();
        let err = Parser::from_spanned_tokens(tokens).parse().unwrap_err();
        match &err {
            LqlError::UnexpectedToken { span, .. } => {
                assert_eq!(*span, expected_span);
            }
            other => panic!("expected UnexpectedToken, got {other:?}"),
        }
        let span = err.span().unwrap();
        assert!(input.is_char_boundary(span.start));
        assert!(input.is_char_boundary(span.end));
        assert_eq!(&input[span.start..span.end], "\"bad\"");
    }

    #[test]
    fn unexpected_token_falls_back_to_empty_span_without_spans() {
        let input = "from events | limit \"bad\"";
        let tokens = Lexer::new(input).tokenize().unwrap();
        let err = Parser::new(tokens).parse().unwrap_err();
        match err {
            LqlError::UnexpectedToken { span, .. } => {
                assert_eq!(span, Span::empty(0));
            }
            other => panic!("expected UnexpectedToken, got {other:?}"),
        }
    }
}
