use serde::{Deserialize, Serialize};

/// A complete LQL query represented as a pipeline of statements.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Pipeline {
    pub statements: Vec<Statement>,
}

/// A parsed query with source-relative token and statement spans.
///
/// This legacy result remains constructible with its original fields. Use
/// [`SpannedParsedPipeline`] when structural semantic spans are also needed.
#[derive(Debug, Clone, PartialEq)]
pub struct ParsedPipeline {
    pub pipeline: Pipeline,
    pub token_spans: Vec<crate::error::Span>,
    pub statement_spans: Vec<crate::error::Span>,
}

/// A parsed query with source-relative spans for tokens, statements and nodes.
///
/// `node_spans` mirrors the pipeline structurally and is deliberately not
/// serialized with the AST.
#[derive(Debug, Clone, PartialEq)]
pub struct SpannedParsedPipeline {
    pub pipeline: Pipeline,
    pub token_spans: Vec<crate::error::Span>,
    pub statement_spans: Vec<crate::error::Span>,
    pub node_spans: NodeSpans,
}

/// Exact parser-retained locations for statements and their semantic nodes.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct NodeSpans {
    pub statements: Vec<StatementNodeSpans>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct StatementNodeSpans {
    pub span: crate::error::Span,
    pub source: Option<crate::error::Span>,
    pub expressions: Vec<ExprNodeSpans>,
    pub aggregations: Vec<AggregateNodeSpans>,
}

impl Default for StatementNodeSpans {
    fn default() -> Self {
        Self {
            span: crate::error::Span::empty(0),
            source: None,
            expressions: Vec::new(),
            aggregations: Vec::new(),
        }
    }
}

/// An expression location tree in AST child traversal order.
#[derive(Debug, Clone, PartialEq)]
pub struct ExprNodeSpans {
    pub span: crate::error::Span,
    pub name: Option<crate::error::Span>,
    pub alias: Option<crate::error::Span>,
    pub children: Vec<ExprNodeSpans>,
}

impl Default for ExprNodeSpans {
    fn default() -> Self {
        Self {
            span: crate::error::Span::empty(0),
            name: None,
            alias: None,
            children: Vec::new(),
        }
    }
}

impl Drop for ExprNodeSpans {
    fn drop(&mut self) {
        if self.children.is_empty() {
            return;
        }
        let mut stack = std::mem::take(&mut self.children);
        while let Some(mut node) = stack.pop() {
            stack.append(&mut node.children);
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct AggregateNodeSpans {
    pub span: crate::error::Span,
    pub function: crate::error::Span,
    pub arguments: Vec<ExprNodeSpans>,
    pub alias: Option<crate::error::Span>,
}

impl AggregateNodeSpans {
    /// Returns the first aggregate argument span, preserving a migration accessor
    /// for callers previously reading the single-argument `argument` field.
    #[inline]
    pub fn argument(&self) -> Option<&ExprNodeSpans> {
        self.arguments.first()
    }
}

impl Default for AggregateNodeSpans {
    fn default() -> Self {
        Self {
            span: crate::error::Span::empty(0),
            function: crate::error::Span::empty(0),
            arguments: Vec::new(),
            alias: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExtendAssignment {
    pub name: String,
    pub expr: Expr,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RenameAssignment {
    pub new_name: String,
    pub old_name: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Statement {
    From(Source),
    Where(Expr),
    Summarize {
        aggregations: Vec<AggExpr>,
        by: Vec<Expr>,
    },
    Sort {
        field: Expr,
        order: Order,
        #[serde(default)]
        nulls: NullsOrder,
    },
    SortBy {
        #[serde(deserialize_with = "deserialize_sort_keys")]
        keys: Vec<(Expr, Order, NullsOrder)>,
    },
    Limit(usize),
    Offset(usize),
    Distinct(Vec<Expr>),
    Project(Vec<Expr>),
    ProjectAway(Vec<String>),
    ProjectRename(Vec<RenameAssignment>),
    Extend {
        assignments: Vec<ExtendAssignment>,
    },
    Let {
        name: String,
        expr: Expr,
    },
    Top {
        count: usize,
        by: Vec<Expr>,
        order: Order,
        #[serde(default)]
        nulls: NullsOrder,
    },
    Timeseries {
        interval: Duration,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Source {
    Events,
    Traces,
    Incidents,
    Table(String),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Expr {
    Column(String),
    Parameter(String),
    Literal(Literal),
    BinaryOp {
        left: Box<Expr>,
        op: BinOp,
        right: Box<Expr>,
    },
    UnaryOp {
        op: UnaryOp,
        expr: Box<Expr>,
    },
    Function {
        name: String,
        args: Vec<Expr>,
    },
    InList {
        expr: Box<Expr>,
        values: Vec<Expr>,
        negated: bool,
    },
    Between {
        expr: Box<Expr>,
        low: Box<Expr>,
        high: Box<Expr>,
        negated: bool,
    },
    Alias {
        name: String,
        expr: Box<Expr>,
    },
    Wildcard,
}

impl Expr {
    pub(crate) fn is_wildcard(&self) -> bool {
        matches!(self, Expr::Wildcard) || matches!(self, Expr::Column(name) if name == "*")
    }
}

impl Drop for Expr {
    fn drop(&mut self) {
        fn push_children(expr: &mut Expr, stack: &mut Vec<Expr>) {
            match expr {
                Expr::BinaryOp { left, right, .. } => {
                    let l = std::mem::replace(left.as_mut(), Expr::Wildcard);
                    let r = std::mem::replace(right.as_mut(), Expr::Wildcard);
                    if !matches!(l, Expr::Wildcard) {
                        stack.push(l);
                    }
                    if !matches!(r, Expr::Wildcard) {
                        stack.push(r);
                    }
                }
                Expr::UnaryOp { expr: inner, .. } | Expr::Alias { expr: inner, .. } => {
                    let child = std::mem::replace(inner.as_mut(), Expr::Wildcard);
                    if !matches!(child, Expr::Wildcard) {
                        stack.push(child);
                    }
                }
                Expr::Function { args, .. } => {
                    stack.append(args);
                }
                Expr::InList {
                    expr: inner,
                    values,
                    ..
                } => {
                    let child = std::mem::replace(inner.as_mut(), Expr::Wildcard);
                    if !matches!(child, Expr::Wildcard) {
                        stack.push(child);
                    }
                    stack.append(values);
                }
                Expr::Between {
                    expr: inner,
                    low,
                    high,
                    ..
                } => {
                    let child = std::mem::replace(inner.as_mut(), Expr::Wildcard);
                    let lo = std::mem::replace(low.as_mut(), Expr::Wildcard);
                    let hi = std::mem::replace(high.as_mut(), Expr::Wildcard);
                    if !matches!(child, Expr::Wildcard) {
                        stack.push(child);
                    }
                    if !matches!(lo, Expr::Wildcard) {
                        stack.push(lo);
                    }
                    if !matches!(hi, Expr::Wildcard) {
                        stack.push(hi);
                    }
                }
                Expr::Column(_) | Expr::Parameter(_) | Expr::Literal(_) | Expr::Wildcard => {}
            }
        }

        if matches!(
            self,
            Expr::Column(_) | Expr::Parameter(_) | Expr::Literal(_) | Expr::Wildcard
        ) {
            return;
        }

        let mut stack = Vec::new();
        push_children(self, &mut stack);
        while let Some(mut node) = stack.pop() {
            push_children(&mut node, &mut stack);
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Literal {
    String(String),
    Timestamp(String),
    Dynamic(serde_json::Value),
    Integer(i64),
    Float(f64),
    Bool(bool),
    Null,
    Duration(Duration),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Duration {
    pub value: u64,
    pub unit: DurationUnit,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum DurationUnit {
    Milliseconds,
    Seconds,
    Minutes,
    Hours,
    Days,
    Weeks,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum BinOp {
    // Comparison
    Eq,
    Neq,
    Gt,
    Lt,
    Gte,
    Lte,
    // String
    Like,
    NotLike,
    Contains,
    Has,
    StartsWith,
    EndsWith,
    Matches,
    NotMatches,
    // Logical
    And,
    Or,
    // Arithmetic
    Add,
    Sub,
    Mul,
    Div,
    Mod,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum UnaryOp {
    Not,
    Neg,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Order {
    Asc,
    Desc,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum NullsOrder {
    First,
    #[default]
    Last,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum SortKeyCompat<E> {
    WithNulls(E, Order, NullsOrder),
    Legacy(E, Order),
}

pub(crate) fn deserialize_sort_keys<'de, D, E>(
    deserializer: D,
) -> Result<Vec<(E, Order, NullsOrder)>, D::Error>
where
    D: serde::Deserializer<'de>,
    E: Deserialize<'de>,
{
    let items = Vec::<SortKeyCompat<E>>::deserialize(deserializer)?;
    Ok(items
        .into_iter()
        .map(|item| match item {
            SortKeyCompat::WithNulls(expr, order, nulls) => (expr, order, nulls),
            SortKeyCompat::Legacy(expr, order) => (expr, order, NullsOrder::default()),
        })
        .collect())
}
#[derive(Deserialize)]
#[serde(untagged)]
enum AggArgsCompat<E> {
    Many(Vec<E>),
    Single(Option<E>),
}

pub(crate) fn deserialize_agg_args<'de, D, E>(deserializer: D) -> Result<Vec<E>, D::Error>
where
    D: serde::Deserializer<'de>,
    E: Deserialize<'de>,
{
    match AggArgsCompat::<E>::deserialize(deserializer)? {
        AggArgsCompat::Many(items) => Ok(items),
        AggArgsCompat::Single(Some(item)) => Ok(vec![item]),
        AggArgsCompat::Single(None) => Ok(Vec::new()),
    }
}

/// An aggregation expression used in `summarize`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AggExpr {
    pub function: AggFunction,
    #[serde(alias = "arg", default, deserialize_with = "deserialize_agg_args")]
    pub args: Vec<Expr>,
    pub alias: Option<String>,
}

impl AggExpr {
    /// Returns the first aggregate argument, preserving a migration accessor
    /// for callers previously reading the single-argument `arg` field.
    #[inline]
    pub fn arg(&self) -> Option<&Expr> {
        self.args.first()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum AggFunction {
    Count,
    CountIf,
    Sum,
    SumIf,
    Avg,
    Min,
    Max,
    P50,
    P95,
    P99,
    Percentile(f64),
    DCount,
    ArgMin,
    ArgMax,
    First,
    Last,
    Histogram,
    Unknown(String),
}

impl Duration {
    pub fn to_millis(&self) -> u64 {
        match self.unit {
            DurationUnit::Milliseconds => self.value,
            DurationUnit::Seconds => self.value.saturating_mul(1000),
            DurationUnit::Minutes => self.value.saturating_mul(60).saturating_mul(1000),
            DurationUnit::Hours => self.value.saturating_mul(3600).saturating_mul(1000),
            DurationUnit::Days => self.value.saturating_mul(86400).saturating_mul(1000),
            DurationUnit::Weeks => self.value.saturating_mul(604800).saturating_mul(1000),
        }
    }
}

impl std::fmt::Display for DurationUnit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            DurationUnit::Milliseconds => "ms",
            DurationUnit::Seconds => "s",
            DurationUnit::Minutes => "m",
            DurationUnit::Hours => "h",
            DurationUnit::Days => "d",
            DurationUnit::Weeks => "w",
        })
    }
}

impl Source {
    /// Returns the default table name for this source.
    pub fn table_name(&self) -> &str {
        match self {
            Source::Events => "events",
            Source::Traces => "traces",
            Source::Incidents => "incidents",
            Source::Table(name) => name,
        }
    }
}

impl std::fmt::Display for Order {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Order::Asc => write!(f, "ASC"),
            Order::Desc => write!(f, "DESC"),
        }
    }
}

impl std::fmt::Display for NullsOrder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            NullsOrder::First => write!(f, "NULLS FIRST"),
            NullsOrder::Last => write!(f, "NULLS LAST"),
        }
    }
}

impl std::fmt::Display for BinOp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BinOp::Eq => write!(f, "="),
            BinOp::Neq => write!(f, "!="),
            BinOp::Gt => write!(f, ">"),
            BinOp::Lt => write!(f, "<"),
            BinOp::Gte => write!(f, ">="),
            BinOp::Lte => write!(f, "<="),
            BinOp::Like => write!(f, "like"),
            BinOp::NotLike => write!(f, "not like"),
            BinOp::Contains => write!(f, "contains"),
            BinOp::Has => write!(f, "has"),
            BinOp::StartsWith => write!(f, "startswith"),
            BinOp::EndsWith => write!(f, "endswith"),
            BinOp::Matches => write!(f, "matches"),
            BinOp::NotMatches => write!(f, "not matches"),
            BinOp::And => write!(f, "AND"),
            BinOp::Or => write!(f, "OR"),
            BinOp::Add => write!(f, "+"),
            BinOp::Sub => write!(f, "-"),
            BinOp::Mul => write!(f, "*"),
            BinOp::Div => write!(f, "/"),
            BinOp::Mod => write!(f, "%"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::Span;
    use crate::ir::{TypedAggregation, TypedExpr, ValueType};

    #[test]
    fn agg_expr_deserializes_legacy_single_arg_and_new_args_vec() {
        let legacy_none: AggExpr =
            serde_json::from_str(r#"{"function":"Count","arg":null,"alias":null}"#).unwrap();
        assert!(legacy_none.args.is_empty());
        assert_eq!(legacy_none.arg(), None);

        let legacy_some: AggExpr = serde_json::from_str(
            r#"{"function":"Sum","arg":{"Column":"duration_ms"},"alias":"total"}"#,
        )
        .unwrap();
        assert_eq!(legacy_some.args, vec![Expr::Column("duration_ms".into())]);
        assert_eq!(legacy_some.arg(), Some(&Expr::Column("duration_ms".into())));
        assert_eq!(legacy_some.alias.as_deref(), Some("total"));

        let multi = AggExpr {
            function: AggFunction::SumIf,
            args: vec![
                Expr::Column("duration_ms".into()),
                Expr::Literal(Literal::Bool(true)),
            ],
            alias: Some("err_ms".into()),
        };
        let json = serde_json::to_string(&multi).unwrap();
        assert!(json.contains("\"args\":["), "{json}");
        let roundtrip: AggExpr = serde_json::from_str(&json).unwrap();
        assert_eq!(roundtrip, multi);
        assert_eq!(roundtrip.arg(), Some(&Expr::Column("duration_ms".into())));
    }

    #[test]
    fn typed_aggregation_deserializes_legacy_single_arg() {
        let legacy_none: TypedAggregation = serde_json::from_str(
            r#"{"function":"Count","arg":null,"alias":"count","field_type":"int","nullable":false,"span":{"start":0,"end":7}}"#,
        )
        .unwrap();
        assert!(legacy_none.args.is_empty());
        assert_eq!(legacy_none.arg(), None);

        let legacy_some: TypedAggregation = serde_json::from_str(
            r#"{"function":"Sum","arg":{"expr":{"Column":"duration_ms"},"field_type":"int","nullable":false,"symbol":"duration_ms","span":{"start":4,"end":15}},"alias":"sum","field_type":"int","nullable":true,"span":{"start":0,"end":16}}"#,
        )
        .unwrap();
        assert_eq!(legacy_some.args.len(), 1);
        assert_eq!(
            legacy_some.arg(),
            Some(&TypedExpr {
                expr: Expr::Column("duration_ms".into()),
                field_type: ValueType::Int,
                nullable: false,
                symbol: Some("duration_ms".into()),
                span: Span::new(4, 15),
            })
        );
    }

    #[test]
    fn aggregate_node_spans_argument_accessor_returns_first_span() {
        let empty = AggregateNodeSpans::default();
        assert_eq!(empty.argument(), None);

        let first = ExprNodeSpans {
            span: Span::new(4, 15),
            name: None,
            alias: None,
            children: Vec::new(),
        };
        let spans = AggregateNodeSpans {
            span: Span::new(0, 16),
            function: Span::new(0, 3),
            arguments: vec![first.clone()],
            alias: None,
        };
        assert_eq!(spans.argument(), Some(&first));
    }
}
