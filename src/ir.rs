use crate::ast::*;
use crate::compiler::Target;
use crate::error::{Diagnostic, DiagnosticBundle, LqlError, Span};
use crate::limits::CompileBudget;
use crate::schema::{field_paths_overlap, FieldType, Schema};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

/// Internal defensive ceiling on pipeline stages analyzed even when
/// `QueryPolicy::max_complexity` is `None` (e.g. programmatic ASTs).
const MAX_ANALYSIS_STAGES: usize = 256;

/// Internal defensive ceiling on expression nesting depth during semantic
/// analysis, leaving headroom above [`crate::parser::DEFAULT_MAX_DEPTH`] for
/// outer unary/comparison/alias wrappers while keeping 2 MiB stacks safe.
const MAX_ANALYSIS_DEPTH: usize = crate::parser::DEFAULT_MAX_DEPTH + 32;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ValueType {
    Bool,
    Int,
    Float,
    Decimal,
    String,
    Timestamp,
    Duration,
    Json,
    Array,
    Object,
    Dynamic,
    Unknown,
}

impl ValueType {
    pub fn is_numeric(&self) -> bool {
        matches!(self, Self::Int | Self::Float | Self::Decimal)
    }

    pub fn is_ordered(&self) -> bool {
        matches!(
            self,
            Self::Bool
                | Self::Int
                | Self::Float
                | Self::Decimal
                | Self::String
                | Self::Timestamp
                | Self::Duration
        )
    }

    pub const fn label(&self) -> &'static str {
        match self {
            Self::Bool => "bool",
            Self::Int => "int",
            Self::Float => "float",
            Self::Decimal => "decimal",
            Self::String => "string",
            Self::Timestamp => "timestamp",
            Self::Duration => "duration",
            Self::Json => "json",
            Self::Array => "array",
            Self::Object => "object",
            Self::Dynamic => "dynamic",
            Self::Unknown => "null",
        }
    }

    fn from_field(t: &FieldType) -> Self {
        match t {
            FieldType::String => Self::String,
            FieldType::Integer => Self::Int,
            FieldType::Float => Self::Float,
            FieldType::Decimal => Self::Decimal,
            FieldType::Boolean => Self::Bool,
            FieldType::Timestamp => Self::Timestamp,
            FieldType::Duration => Self::Duration,
            FieldType::Array => Self::Array,
            FieldType::Object => Self::Object,
            FieldType::Any => Self::Dynamic,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PhysicalColumn {
    pub logical: String,
    pub physical: String,
    pub storage: String,
    pub expression: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TypedColumn {
    pub name: String,
    pub field_type: ValueType,
    pub nullable: bool,
    pub origin: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TypedExpr {
    pub expr: Expr,
    pub field_type: ValueType,
    pub nullable: bool,
    pub symbol: Option<String>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum RelationNode {
    Scan {
        source: String,
        columns: Vec<TypedColumn>,
        physical_columns: Vec<PhysicalColumn>,
        #[serde(default)]
        filtered: bool,
    },
    Filter {
        input: Box<RelationNode>,
        predicate: TypedExpr,
        columns: Vec<TypedColumn>,
    },
    Extend {
        input: Box<RelationNode>,
        name: String,
        expr: TypedExpr,
        columns: Vec<TypedColumn>,
    },
    Project {
        input: Box<RelationNode>,
        expressions: Vec<TypedExpr>,
        columns: Vec<TypedColumn>,
    },
    Aggregate {
        input: Box<RelationNode>,
        aggregations: Vec<TypedAggregation>,
        groups: Vec<TypedExpr>,
        columns: Vec<TypedColumn>,
    },
    Distinct {
        input: Box<RelationNode>,
        expressions: Vec<TypedExpr>,
        columns: Vec<TypedColumn>,
    },
    Sort {
        input: Box<RelationNode>,
        #[serde(deserialize_with = "crate::ast::deserialize_sort_keys")]
        keys: Vec<(TypedExpr, Order, NullsOrder)>,
        columns: Vec<TypedColumn>,
    },
    Limit {
        input: Box<RelationNode>,
        count: usize,
        columns: Vec<TypedColumn>,
    },
    Offset {
        input: Box<RelationNode>,
        count: usize,
        columns: Vec<TypedColumn>,
    },
    TimeSeries {
        input: Box<RelationNode>,
        interval: Duration,
        columns: Vec<TypedColumn>,
    },
}

impl RelationNode {
    pub fn columns(&self) -> &[TypedColumn] {
        match self {
            Self::Scan { columns, .. }
            | Self::Filter { columns, .. }
            | Self::Extend { columns, .. }
            | Self::Project { columns, .. }
            | Self::Aggregate { columns, .. }
            | Self::Distinct { columns, .. }
            | Self::Sort { columns, .. }
            | Self::Limit { columns, .. }
            | Self::Offset { columns, .. }
            | Self::TimeSeries { columns, .. } => columns,
        }
    }
    pub(crate) fn preserves_wildcard_output(&self) -> bool {
        let mut current = self;
        loop {
            match current {
                Self::Project { expressions, .. } | Self::Distinct { expressions, .. } => {
                    return expressions
                        .iter()
                        .any(|expression| expression.expr.is_wildcard());
                }
                Self::Filter { input, .. }
                | Self::Sort { input, .. }
                | Self::Limit { input, .. }
                | Self::Offset { input, .. } => {
                    current = input;
                }
                Self::Extend { input, name, .. } => {
                    if input.columns().iter().any(|column| column.name == *name) {
                        return false;
                    }
                    current = input;
                }
                _ => return false,
            }
        }
    }
}

impl Drop for RelationNode {
    fn drop(&mut self) {
        fn empty_scan() -> RelationNode {
            RelationNode::Scan {
                source: String::new(),
                columns: Vec::new(),
                physical_columns: Vec::new(),
                filtered: false,
            }
        }

        fn take_input(node: &mut RelationNode) -> Option<RelationNode> {
            let input = match node {
                RelationNode::Scan { .. } => return None,
                RelationNode::Filter { input, .. }
                | RelationNode::Extend { input, .. }
                | RelationNode::Project { input, .. }
                | RelationNode::Aggregate { input, .. }
                | RelationNode::Distinct { input, .. }
                | RelationNode::Sort { input, .. }
                | RelationNode::Limit { input, .. }
                | RelationNode::Offset { input, .. }
                | RelationNode::TimeSeries { input, .. } => input,
            };
            if matches!(
                input.as_ref(),
                RelationNode::Scan {
                    source,
                    columns,
                    physical_columns,
                    ..
                } if source.is_empty() && columns.is_empty() && physical_columns.is_empty()
            ) {
                return None;
            }
            Some(std::mem::replace(input.as_mut(), empty_scan()))
        }

        let Some(first) = take_input(self) else {
            return;
        };
        let mut stack = vec![first];
        while let Some(mut node) = stack.pop() {
            if let Some(child) = take_input(&mut node) {
                stack.push(child);
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TypedAggregation {
    pub function: AggFunction,
    pub arg: Option<TypedExpr>,
    pub alias: String,
    pub field_type: ValueType,
    pub nullable: bool,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TypedPipeline {
    pub root: RelationNode,
    pub output_schema: Vec<TypedColumn>,
    pub language_version: String,
    pub target: Target,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QueryPolicy {
    #[serde(default = "default_sources")]
    pub allowed_sources: Vec<String>,
    #[serde(default)]
    pub allowed_fields: Vec<String>,
    #[serde(default)]
    pub sensitive_fields: Vec<String>,
    #[serde(default)]
    pub max_result_rows: Option<usize>,
    #[serde(default)]
    pub max_complexity: Option<usize>,
    #[serde(default)]
    pub max_time_ms: Option<u64>,
    #[serde(default)]
    pub max_parameters: Option<usize>,
}
fn default_sources() -> Vec<String> {
    vec!["events".to_string()]
}
impl Default for QueryPolicy {
    fn default() -> Self {
        Self {
            allowed_sources: default_sources(),
            allowed_fields: Vec::new(),
            sensitive_fields: Vec::new(),
            max_result_rows: None,
            max_complexity: None,
            max_time_ms: None,
            max_parameters: None,
        }
    }
}

impl QueryPolicy {
    pub fn from_value(value: &serde_json::Value) -> Result<Self, String> {
        if value.is_null() {
            return Ok(Self::default());
        }
        let policy: Self = serde_json::from_value(value.clone())
            .map_err(|error| format!("invalid policy: {error}"))?;
        if policy
            .allowed_sources
            .iter()
            .any(|source| source.trim().is_empty())
        {
            return Err("invalid policy: allowed_sources cannot contain empty values".to_string());
        }
        for (name, value) in [
            ("max_result_rows", policy.max_result_rows.map(|v| v as u64)),
            ("max_complexity", policy.max_complexity.map(|v| v as u64)),
            ("max_time_ms", policy.max_time_ms),
            ("max_parameters", policy.max_parameters.map(|v| v as u64)),
        ] {
            if value == Some(0) {
                return Err(format!("invalid policy: {name} must be greater than zero"));
            }
        }
        Ok(policy)
    }
}

#[derive(Debug, Clone)]
pub struct AnalysisOptions {
    pub schema: Schema,
    pub target: Target,
    pub policy: QueryPolicy,
    pub language_version: String,
    pub offset: Option<usize>,
}

impl AnalysisOptions {
    pub fn duckdb() -> Self {
        Self {
            schema: Schema::default_for(Target::DuckDB),
            target: Target::DuckDB,
            policy: QueryPolicy::default(),
            language_version: "0.1".to_string(),
            offset: None,
        }
    }
    pub fn clickhouse() -> Self {
        Self {
            schema: Schema::default_for(Target::ClickHouse),
            target: Target::ClickHouse,
            policy: QueryPolicy::default(),
            language_version: "0.1".to_string(),
            offset: None,
        }
    }
    pub fn postgres() -> Self {
        Self {
            schema: Schema::default_for(Target::PostgreSQL),
            target: Target::PostgreSQL,
            policy: QueryPolicy::default(),
            language_version: "0.1".to_string(),
            offset: None,
        }
    }
}

struct SourceSpanCursor<'a, 'b> {
    source: &'a str,
    token_spans: &'a [Span],
    next_token: usize,
    expression_nodes: Option<&'b [&'a ExprNodeSpans]>,
    next_expression: usize,
}

fn flatten_node_spans(statements: &[StatementNodeSpans]) -> Vec<&ExprNodeSpans> {
    fn flatten<'a>(root: &'a ExprNodeSpans, output: &mut Vec<&'a ExprNodeSpans>) {
        let mut stack = vec![root];
        while let Some(node) = stack.pop() {
            output.push(node);
            for child in node.children.iter().rev() {
                stack.push(child);
            }
        }
    }

    let mut expression_nodes = Vec::new();
    for statement in statements {
        for aggregation in &statement.aggregations {
            if let Some(argument) = &aggregation.argument {
                flatten(argument, &mut expression_nodes);
            }
        }
        for root in &statement.expressions {
            flatten(root, &mut expression_nodes);
        }
    }
    expression_nodes
}

impl<'a, 'b> SourceSpanCursor<'a, 'b> {
    fn new(source: &'a str, token_spans: &'a [Span]) -> Self {
        Self {
            source,
            token_spans,
            next_token: 0,
            expression_nodes: None,
            next_expression: 0,
        }
    }

    fn from_flattened(
        source: &'a str,
        token_spans: &'a [Span],
        expression_nodes: &'b [&'a ExprNodeSpans],
    ) -> Self {
        Self {
            source,
            token_spans,
            next_token: 0,
            expression_nodes: Some(expression_nodes),
            next_expression: 0,
        }
    }

    fn expression(&mut self) -> Option<&'a ExprNodeSpans> {
        let nodes = self.expression_nodes?;
        let node = nodes.get(self.next_expression).copied();
        self.next_expression += usize::from(node.is_some());
        node
    }

    fn structural(&self) -> bool {
        self.expression_nodes.is_some()
    }
    fn peek_expression_alias(&self) -> Option<Span> {
        self.expression_nodes?
            .get(self.next_expression)
            .and_then(|node| node.alias)
    }
    fn peek_expression_span(&self) -> Option<Span> {
        self.expression_nodes?
            .get(self.next_expression)
            .map(|node| node.span)
    }

    fn identifier(&mut self, name: &str) -> Span {
        if self.structural() {
            return self.expression().map_or(Span::empty(0), |node| {
                node.name.or(node.alias).unwrap_or(node.span)
            });
        }
        while let Some(span) = self.token_spans.get(self.next_token).copied() {
            self.next_token += 1;
            if self.source.get(span.start..span.end) == Some(name) {
                return span;
            }
        }
        Span::empty(0)
    }

    fn literal(&mut self) -> Span {
        if self.structural() {
            return self.expression().map_or(Span::empty(0), |node| node.span);
        }
        while let Some(span) = self.token_spans.get(self.next_token).copied() {
            self.next_token += 1;
            let Some(token) = self.source.get(span.start..span.end) else {
                continue;
            };
            let first = token.chars().next();
            if matches!(first, Some('\'' | '"' | '$' | '{' | '['))
                || first.is_some_and(|ch| ch.is_ascii_digit())
                || matches!(token, "true" | "false" | "null")
            {
                return span;
            }
        }
        Span::empty(0)
    }

    fn closing_paren(&mut self) -> Option<Span> {
        while let Some(span) = self.token_spans.get(self.next_token).copied() {
            self.next_token += 1;
            if self.source.get(span.start..span.end) == Some(")") {
                return Some(span);
            }
        }
        None
    }

    fn preceding_operator(&self, before: usize, operator: &str) -> Span {
        self.token_spans
            .iter()
            .rev()
            .skip_while(|span| span.end > before)
            .find(|span| {
                self.source
                    .get(span.start..span.end)
                    .is_some_and(|text| text.eq_ignore_ascii_case(operator))
                    && self
                        .source
                        .get(span.end..before)
                        .is_some_and(|gap| gap.chars().all(char::is_whitespace))
            })
            .copied()
            .unwrap_or_else(|| Span::empty(before))
    }
}

pub fn analyze(
    pipeline: &Pipeline,
    options: &AnalysisOptions,
) -> Result<TypedPipeline, DiagnosticBundle> {
    analyze_with_spans(pipeline, options, "", &[], None)
}

struct AnalysisContext<'a> {
    schema: &'a Schema,
    target: Target,
    policy: &'a QueryPolicy,
    language_version: &'a str,
    offset: Option<usize>,
}

impl<'a> From<&'a AnalysisOptions> for AnalysisContext<'a> {
    fn from(options: &'a AnalysisOptions) -> Self {
        Self {
            schema: &options.schema,
            target: options.target,
            policy: &options.policy,
            language_version: options.language_version.as_str(),
            offset: options.offset,
        }
    }
}

/// Analyze a pipeline while resolving diagnostics against its original tokens.
pub fn analyze_with_spans(
    pipeline: &Pipeline,
    options: &AnalysisOptions,
    source: &str,
    token_spans: &[Span],
    synthetic_statement_index: Option<usize>,
) -> Result<TypedPipeline, DiagnosticBundle> {
    let mut budget = CompileBudget::from_timeout_ms(options.policy.max_time_ms);
    analyze_internal(
        pipeline,
        AnalysisContext::from(options),
        source,
        token_spans,
        None,
        synthetic_statement_index,
        &mut budget,
    )
}

pub(crate) fn analyze_with_node_spans_and_budget(
    pipeline: &Pipeline,
    options: &AnalysisOptions,
    source: &str,
    token_spans: &[Span],
    node_spans: &NodeSpans,
    synthetic_statement_index: Option<usize>,
    budget: &mut CompileBudget,
) -> Result<TypedPipeline, DiagnosticBundle> {
    analyze_internal(
        pipeline,
        AnalysisContext::from(options),
        source,
        token_spans,
        Some(node_spans),
        synthetic_statement_index,
        budget,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn analyze_with_node_spans_and_schema(
    pipeline: &Pipeline,
    schema: &Schema,
    target: Target,
    policy: &QueryPolicy,
    language_version: &str,
    offset: Option<usize>,
    source: &str,
    token_spans: &[Span],
    node_spans: &NodeSpans,
    synthetic_statement_index: Option<usize>,
    budget: &mut CompileBudget,
) -> Result<TypedPipeline, DiagnosticBundle> {
    analyze_internal(
        pipeline,
        AnalysisContext {
            schema,
            target,
            policy,
            language_version,
            offset,
        },
        source,
        token_spans,
        Some(node_spans),
        synthetic_statement_index,
        budget,
    )
}

fn analyze_internal(
    pipeline: &Pipeline,
    options: AnalysisContext<'_>,
    source: &str,
    token_spans: &[Span],
    node_spans: Option<&NodeSpans>,
    synthetic_statement_index: Option<usize>,
    budget: &mut CompileBudget,
) -> Result<TypedPipeline, DiagnosticBundle> {
    analyze_borrowed(
        pipeline,
        options.schema,
        options.target,
        options.policy,
        options.language_version,
        options.offset,
        source,
        token_spans,
        node_spans,
        synthetic_statement_index,
        budget,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn analyze_borrowed(
    pipeline: &Pipeline,
    schema: &Schema,
    target: Target,
    policy: &QueryPolicy,
    language_version: &str,
    offset: Option<usize>,
    source: &str,
    token_spans: &[Span],
    node_spans: Option<&NodeSpans>,
    synthetic_statement_index: Option<usize>,
    budget: &mut CompileBudget,
) -> Result<TypedPipeline, DiagnosticBundle> {
    budget.check().map_err(|error| error.bundle())?;
    let first_statement_span = node_spans
        .and_then(|nodes| nodes.statements.first())
        .map_or_else(|| Span::empty(0), |statement| statement.span);
    let Some(Statement::From(source_kind)) = pipeline.statements.first() else {
        return Err(DiagnosticBundle::one(Diagnostic::error(
            "LQL100",
            "query must start with a source",
            Some(first_statement_span),
        )));
    };
    let source_name = match source_kind {
        Source::Events => "events",
        Source::Traces => "traces",
        Source::Incidents => "incidents",
        Source::Table(name) => name.as_str(),
    };
    let source_span = node_spans
        .and_then(|nodes| nodes.statements.first())
        .and_then(|statement| statement.source)
        .unwrap_or(first_statement_span);
    if !policy
        .allowed_sources
        .iter()
        .any(|allowed| allowed == source_name)
        || schema.source != source_name
    {
        return Err(DiagnosticBundle::one(Diagnostic::error(
            "LQL110",
            format!("source '{source_name}' is not declared or allowed"),
            Some(source_span),
        )));
    }
    if let Some(max_complexity) = policy.max_complexity {
        if pipeline.statements.len() > max_complexity {
            return Err(type_error_at(
                "query complexity exceeds policy limit",
                node_spans
                    .and_then(|nodes| nodes.statements.get(max_complexity))
                    .map_or_else(|| Span::empty(0), |statement| statement.span),
            ));
        }
    }
    if pipeline.statements.len() > MAX_ANALYSIS_STAGES {
        let span = node_spans
            .and_then(|nodes| nodes.statements.get(MAX_ANALYSIS_STAGES))
            .map_or_else(|| Span::empty(0), |statement| statement.span);
        return Err(DiagnosticBundle::one(Diagnostic::error(
            "LQL004",
            format!("pipeline stage count exceeds the maximum limit of {MAX_ANALYSIS_STAGES}"),
            Some(span),
        )));
    }
    let flattened_nodes = node_spans.map(|nodes| flatten_node_spans(&nodes.statements));
    let mut source_spans = flattened_nodes.as_deref().map_or_else(
        || SourceSpanCursor::new(source, token_spans),
        |nodes| SourceSpanCursor::from_flattened(source, token_spans, nodes),
    );
    let mut source_policy_spans = flattened_nodes.as_deref().map_or_else(
        || SourceSpanCursor::new(source, token_spans),
        |nodes| SourceSpanCursor::from_flattened(source, token_spans, nodes),
    );
    let all_columns = schema_columns(schema);
    let restricted = has_field_restriction(policy, schema);
    let permitted_columns = if restricted {
        all_columns
            .iter()
            .filter(|column| is_scan_column_allowed(&column.name, policy, schema))
            .cloned()
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    let synthetic_columns = if restricted {
        synthetic_statement_index
            .and_then(|index| pipeline.statements.get(index))
            .map(collect_statement_columns)
            .unwrap_or_default()
    } else {
        HashSet::new()
    };
    let mut columns = if restricted {
        all_columns
            .into_iter()
            .filter(|column| {
                is_scan_column_allowed(&column.name, policy, schema)
                    || synthetic_columns.contains(&column.name)
            })
            .collect::<Vec<_>>()
    } else {
        all_columns
    };
    let mut column_index = ColumnIndex::from_columns(&columns);
    let physical_columns = columns
        .iter()
        .filter_map(|column| {
            let physical = schema.physical_column(&column.name)?;
            let storage = schema.physical_storage(&column.name)?;
            Some(PhysicalColumn {
                logical: column.name.clone(),
                physical: physical.to_string(),
                storage: storage.to_string(),
                expression: (storage == "raw")
                    .then(|| schema.qualified_column_expr(&column.name, target)),
            })
        })
        .collect();
    let mut root = RelationNode::Scan {
        source: schema.table.clone(),
        columns: columns.clone(),
        physical_columns,
        filtered: restricted,
    };
    let mut derived_fields = HashSet::new();
    for (statement_index, statement) in pipeline.statements.iter().enumerate().skip(1) {
        budget.check().map_err(|error| error.bundle())?;
        let mut synthetic_spans = if node_spans.is_some() {
            SourceSpanCursor::from_flattened("", &[], &[])
        } else {
            SourceSpanCursor::new("", &[])
        };
        let mut synthetic_policy_spans = if node_spans.is_some() {
            SourceSpanCursor::from_flattened("", &[], &[])
        } else {
            SourceSpanCursor::new("", &[])
        };
        let is_synthetic = Some(statement_index) == synthetic_statement_index;
        let (spans, policy_spans) = if is_synthetic {
            (&mut synthetic_spans, &mut synthetic_policy_spans)
        } else {
            (&mut source_spans, &mut source_policy_spans)
        };
        let statement_span = node_spans
            .and_then(|nodes| nodes.statements.get(statement_index))
            .map_or_else(|| Span::empty(0), |statement| statement.span);
        if !is_synthetic {
            validate_policy_fields(
                statement,
                statement_span,
                &derived_fields,
                policy,
                schema,
                policy_spans,
                budget,
            )?;
        }
        root = match statement {
            Statement::Where(expr) => {
                let typed = if is_synthetic {
                    let scope_columns: Vec<TypedColumn> = columns
                        .iter()
                        .cloned()
                        .map(|mut column| {
                            if column.name == "collector" && column.field_type == ValueType::Object
                            {
                                column.field_type = ValueType::String;
                            }
                            column
                        })
                        .collect();
                    let scope_index = ColumnIndex::from_columns(&scope_columns);
                    type_expr(expr, &scope_index, target, spans, budget)?
                } else {
                    type_expr(expr, &column_index, target, spans, budget)?
                };
                if typed.field_type != ValueType::Bool {
                    return Err(type_error_at("where predicate must be bool", typed.span));
                }
                RelationNode::Filter {
                    input: Box::new(root),
                    predicate: typed,
                    columns: columns.clone(),
                }
            }
            Statement::Extend { name, expr } => {
                let name_span = if spans.structural() {
                    spans
                        .peek_expression_alias()
                        .or_else(|| spans.peek_expression_span())
                        .unwrap_or_else(|| Span::empty(0))
                } else {
                    spans.identifier(name)
                };
                let can_pass_wildcard =
                    !column_index.contains_key(name.as_str()) && root.preserves_wildcard_output();
                if let Some(duplicate) = duplicate_column_name(&columns) {
                    if !can_pass_wildcard {
                        return Err(type_error_at(
                            &format!(
                                "EXTEND cannot safely reproject duplicate output column '{duplicate}'; disambiguate the projection first"
                            ),
                            name_span,
                        ));
                    }
                }
                let typed = type_expr(expr, &column_index, target, spans, budget)?;
                columns.retain(|c| c.name != *name);
                columns.push(TypedColumn {
                    name: name.clone(),
                    field_type: typed.field_type.clone(),
                    nullable: typed.nullable,
                    origin: "extend".to_string(),
                });
                column_index.set_unique(name.clone(), typed.field_type.clone(), typed.nullable);
                RelationNode::Extend {
                    input: Box::new(root),
                    name: name.clone(),
                    expr: typed,
                    columns: columns.clone(),
                }
            }
            Statement::Project(exprs) => {
                let typed = exprs
                    .iter()
                    .map(|expr| type_expr(expr, &column_index, target, spans, budget))
                    .collect::<Result<Vec<_>, _>>()?;
                let projected = projection_columns(&typed, &columns, "project");
                columns = projected.clone();
                column_index = ColumnIndex::from_columns(&columns);
                RelationNode::Project {
                    input: Box::new(root),
                    expressions: typed,
                    columns: projected,
                }
            }
            Statement::Distinct(exprs) => {
                let typed = exprs
                    .iter()
                    .map(|e| type_expr(e, &column_index, target, spans, budget))
                    .collect::<Result<Vec<_>, _>>()?;
                let output = projection_columns(&typed, &columns, "distinct");
                columns = output.clone();
                column_index = ColumnIndex::from_columns(&columns);
                RelationNode::Distinct {
                    input: Box::new(root),
                    expressions: typed,
                    columns: output,
                }
            }
            Statement::Summarize { aggregations, by } => {
                let typed_args = aggregations
                    .iter()
                    .map(|aggregation| {
                        aggregation
                            .arg
                            .as_ref()
                            .map(|expr| type_expr(expr, &column_index, target, spans, budget))
                            .transpose()
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                let groups = by
                    .iter()
                    .map(|e| type_expr(e, &column_index, target, spans, budget))
                    .collect::<Result<Vec<_>, _>>()?;
                let mut output = groups
                    .iter()
                    .map(|e| TypedColumn {
                        name: e.symbol.clone().unwrap_or_else(|| expression_name(&e.expr)),
                        field_type: e.field_type.clone(),
                        nullable: e.nullable,
                        origin: "group".to_string(),
                    })
                    .collect::<Vec<_>>();
                let mut typed_aggs = Vec::new();
                let mut seen = output
                    .iter()
                    .map(|column| (column.name.clone(), ()))
                    .collect::<HashMap<_, _>>();
                for (aggregate_index, (agg, arg)) in aggregations.iter().zip(typed_args).enumerate()
                {
                    let aggregate_spans = node_spans
                        .and_then(|nodes| nodes.statements.get(statement_index))
                        .and_then(|statement| statement.aggregations.get(aggregate_index));
                    let diagnostic_span = aggregate_spans.map_or_else(
                        || Span::empty(0),
                        |spans| arg.as_ref().map_or(spans.function, |arg| arg.span),
                    );
                    let (ty, nullable) = aggregate_type(&agg.function, arg.as_ref(), target)
                        .map_err(|mut error| {
                            for diagnostic in &mut error.diagnostics {
                                diagnostic.primary_span = Some(diagnostic_span);
                            }
                            error
                        })?;
                    let alias = agg
                        .alias
                        .clone()
                        .unwrap_or_else(|| aggregate_name(&agg.function, arg.as_ref()));
                    if seen.insert(alias.clone(), ()).is_some() {
                        let span = aggregate_spans
                            .and_then(|spans| spans.alias)
                            .unwrap_or_else(|| {
                                aggregate_spans.map_or(Span::empty(0), |spans| spans.span)
                            });
                        return Err(type_error_at("duplicate aggregate output name", span));
                    }
                    output.push(TypedColumn {
                        name: alias.clone(),
                        field_type: ty.clone(),
                        nullable,
                        origin: "aggregate".to_string(),
                    });
                    typed_aggs.push(TypedAggregation {
                        function: agg.function.clone(),
                        arg,
                        alias,
                        field_type: ty,
                        nullable,
                        span: aggregate_spans.map_or_else(|| Span::empty(0), |spans| spans.span),
                    });
                }
                columns = output.clone();
                column_index = ColumnIndex::from_columns(&columns);
                RelationNode::Aggregate {
                    input: Box::new(root),
                    aggregations: typed_aggs,
                    groups,
                    columns: output,
                }
            }
            Statement::Sort {
                field,
                order,
                nulls,
            } => {
                let typed = type_expr(field, &column_index, target, spans, budget)?;
                RelationNode::Sort {
                    input: Box::new(root),
                    keys: vec![(typed, *order, *nulls)],
                    columns: columns.clone(),
                }
            }
            Statement::SortBy { keys } => {
                let typed = keys
                    .iter()
                    .map(|(field, order, nulls)| {
                        type_expr(field, &column_index, target, spans, budget)
                            .map(|typed| (typed, *order, *nulls))
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                RelationNode::Sort {
                    input: Box::new(root),
                    keys: typed,
                    columns: columns.clone(),
                }
            }
            Statement::Top {
                count,
                by,
                order,
                nulls,
            } => {
                let keys = by
                    .iter()
                    .map(|e| {
                        type_expr(e, &column_index, target, spans, budget)
                            .map(|t| (t, *order, *nulls))
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                let sorted = RelationNode::Sort {
                    input: Box::new(root),
                    keys,
                    columns: columns.clone(),
                };
                RelationNode::Limit {
                    input: Box::new(sorted),
                    count: *count,
                    columns: columns.clone(),
                }
            }
            Statement::Limit(count) => RelationNode::Limit {
                input: Box::new(root),
                count: *count,
                columns: columns.clone(),
            },
            Statement::Offset(count) => RelationNode::Offset {
                input: Box::new(root),
                count: *count,
                columns: columns.clone(),
            },
            Statement::Timeseries { interval } => {
                if interval.value == 0 {
                    return Err(type_error_at(
                        "timeseries interval must be positive",
                        statement_span,
                    ));
                }
                if interval.value > i64::MAX as u64 {
                    return Err(DiagnosticBundle::one(Diagnostic::error(
                        "LQL104",
                        format!(
                            "duration value {} exceeds maximum supported 64-bit signed integer",
                            interval.value
                        ),
                        Some(statement_span),
                    )));
                }
                let mut ts_matches = columns.iter().filter(|column| column.name == "timestamp");
                match (ts_matches.next(), ts_matches.next()) {
                    (None, _) => {
                        return Err(type_error_at(
                            "timeseries requires an upstream 'timestamp' column of type timestamp",
                            statement_span,
                        ));
                    }
                    (Some(_), Some(_)) => {
                        return Err(type_error_at(
                            "ambiguous field 'timestamp' appears more than once before timeseries",
                            statement_span,
                        ));
                    }
                    (Some(ts_column), None) if ts_column.field_type != ValueType::Timestamp => {
                        return Err(type_error_at(
                            &format!(
                                "timeseries requires 'timestamp' column of type timestamp, found {:?}",
                                ts_column.field_type
                            ),
                            statement_span,
                        ));
                    }
                    (Some(_), None) => {}
                }
                let output = vec![
                    TypedColumn {
                        name: "timestamp".to_string(),
                        field_type: ValueType::Timestamp,
                        nullable: false,
                        origin: "timeseries".to_string(),
                    },
                    TypedColumn {
                        name: "count".to_string(),
                        field_type: ValueType::Int,
                        nullable: false,
                        origin: "timeseries".to_string(),
                    },
                ];
                columns = output.clone();
                column_index = ColumnIndex::from_columns(&columns);
                RelationNode::TimeSeries {
                    input: Box::new(root),
                    interval: interval.clone(),
                    columns: output,
                }
            }
            Statement::From(_) => {
                let span = node_spans
                    .and_then(|nodes| nodes.statements.get(statement_index))
                    .map_or_else(|| Span::empty(0), |statement| statement.span);
                return Err(type_error_at("source must be the first stage", span));
            }
        };
        if is_synthetic && restricted && columns.len() != permitted_columns.len() {
            let expressions = permitted_columns
                .iter()
                .map(|column| TypedExpr {
                    expr: Expr::Column(column.name.clone()),
                    field_type: column.field_type.clone(),
                    nullable: column.nullable,
                    symbol: Some(column.name.clone()),
                    span: Span::empty(0),
                })
                .collect();
            columns = permitted_columns.clone();
            column_index = ColumnIndex::from_columns(&columns);
            root = RelationNode::Project {
                input: Box::new(root),
                expressions,
                columns: columns.clone(),
            };
        }
        match statement {
            Statement::Extend { name, .. } => {
                derived_fields.insert(name.clone());
            }
            Statement::Project(_)
            | Statement::Distinct(_)
            | Statement::Summarize { .. }
            | Statement::Timeseries { .. } => {
                derived_fields = columns.iter().map(|column| column.name.clone()).collect();
            }
            Statement::Where(_)
            | Statement::Sort { .. }
            | Statement::SortBy { .. }
            | Statement::Top { .. }
            | Statement::Limit(_)
            | Statement::Offset(_)
            | Statement::From(_) => {}
        }
    }
    if restricted && columns.is_empty() {
        return Err(DiagnosticBundle::one(Diagnostic::error(
            "LQL121",
            "no columns are allowed by policy for this source",
            Some(source_span),
        )));
    }
    if let Some(offset) = offset {
        if offset > 0 {
            root = RelationNode::Offset {
                input: Box::new(root),
                count: offset,
                columns: columns.clone(),
            };
        }
    }
    if let Some(max_rows) = policy.max_result_rows {
        root = RelationNode::Limit {
            input: Box::new(root),
            count: max_rows,
            columns: columns.clone(),
        };
    }
    Ok(TypedPipeline {
        output_schema: columns,
        root,
        language_version: language_version.to_string(),
        target,
    })
}
fn has_field_restriction(policy: &QueryPolicy, schema: &Schema) -> bool {
    !policy.allowed_fields.is_empty()
        || !policy.sensitive_fields.is_empty()
        || schema.has_sensitive_fields()
}

fn is_field_sensitive(name: &str, policy: &QueryPolicy, schema: &Schema) -> bool {
    schema.is_sensitive(name)
        || policy
            .sensitive_fields
            .iter()
            .any(|field| field_paths_overlap(name, field))
}

fn is_raw_column(name: &str, schema: &Schema) -> bool {
    !schema.raw_column.is_empty() && field_paths_overlap(name, &schema.raw_column)
}

fn is_field_allowlisted(name: &str, allowed_fields: &[String]) -> bool {
    allowed_fields.iter().any(|field| {
        name == field
            || name
                .strip_prefix(field.as_str())
                .is_some_and(|rest| rest.starts_with('.'))
    })
}

fn is_scan_column_allowed(name: &str, policy: &QueryPolicy, schema: &Schema) -> bool {
    if !has_field_restriction(policy, schema) {
        return true;
    }
    if is_raw_column(name, schema) {
        return false;
    }
    if is_field_sensitive(name, policy, schema) {
        return false;
    }
    if !policy.allowed_fields.is_empty() && !is_field_allowlisted(name, &policy.allowed_fields) {
        return false;
    }
    true
}

fn collect_statement_columns(statement: &Statement) -> HashSet<String> {
    fn collect_expr(expr: &Expr, columns: &mut HashSet<String>) {
        match expr {
            Expr::Column(name) => {
                columns.insert(name.clone());
            }
            Expr::Alias { expr, .. } | Expr::UnaryOp { expr, .. } => collect_expr(expr, columns),
            Expr::BinaryOp { left, right, .. } => {
                collect_expr(left, columns);
                collect_expr(right, columns);
            }
            Expr::Function { args, .. } => {
                for arg in args {
                    collect_expr(arg, columns);
                }
            }
            Expr::InList { expr, values, .. } => {
                collect_expr(expr, columns);
                for value in values {
                    collect_expr(value, columns);
                }
            }
            Expr::Between {
                expr, low, high, ..
            } => {
                collect_expr(expr, columns);
                collect_expr(low, columns);
                collect_expr(high, columns);
            }
            Expr::Parameter(_) | Expr::Literal(_) | Expr::Wildcard => {}
        }
    }

    let mut columns = HashSet::new();
    if let Statement::Where(expr) = statement {
        collect_expr(expr, &mut columns);
    }
    columns
}

fn validate_policy_fields(
    statement: &Statement,
    statement_span: Span,
    derived_fields: &HashSet<String>,
    policy: &QueryPolicy,
    schema: &Schema,
    spans: &mut SourceSpanCursor<'_, '_>,
    budget: &mut CompileBudget,
) -> Result<(), DiagnosticBundle> {
    if matches!(statement, Statement::Timeseries { .. }) {
        if !derived_fields.contains("timestamp") {
            if is_field_sensitive("timestamp", policy, schema) {
                return Err(DiagnosticBundle::one(Diagnostic::error(
                    "LQL120",
                    "field 'timestamp' is sensitive and unavailable",
                    Some(statement_span),
                )));
            }
            if !policy.allowed_fields.is_empty()
                && !is_field_allowlisted("timestamp", &policy.allowed_fields)
            {
                return Err(DiagnosticBundle::one(Diagnostic::error(
                    "LQL121",
                    "field 'timestamp' is not allowed by policy",
                    Some(statement_span),
                )));
            }
        }
        return Ok(());
    }
    let expressions: Vec<&Expr> = match statement {
        Statement::Where(expr) | Statement::Sort { field: expr, .. } => vec![expr],
        Statement::SortBy { keys } => keys.iter().map(|(expr, _, _)| expr).collect(),
        Statement::Summarize { aggregations, by } => aggregations
            .iter()
            .filter_map(|aggregation| aggregation.arg.as_ref())
            .chain(by.iter())
            .collect(),
        Statement::Distinct(exprs) | Statement::Project(exprs) => exprs.iter().collect(),
        Statement::Extend { expr, .. } => vec![expr],
        Statement::Top { by, .. } => by.iter().collect(),
        Statement::From(_)
        | Statement::Limit(_)
        | Statement::Offset(_)
        | Statement::Timeseries { .. } => Vec::new(),
    };
    for expression in expressions {
        validate_policy_expr(expression, policy, schema, derived_fields, spans, budget, 0)?;
    }
    Ok(())
}

fn validate_policy_expr(
    expression: &Expr,
    policy: &QueryPolicy,
    schema: &Schema,
    derived_fields: &HashSet<String>,
    spans: &mut SourceSpanCursor<'_, '_>,
    budget: &mut CompileBudget,
    depth: usize,
) -> Result<(), DiagnosticBundle> {
    budget.check().map_err(|error| error.bundle())?;
    if depth > MAX_ANALYSIS_DEPTH {
        return Err(LqlError::RecursionLimitExceeded {
            max_depth: MAX_ANALYSIS_DEPTH,
        }
        .bundle());
    }
    let node = spans.expression();
    if let Expr::Column(name) = expression {
        let span = node.map_or_else(
            || spans.identifier(name),
            |node| node.name.unwrap_or(node.span),
        );
        if name == "*" {
            if has_field_restriction(policy, schema) {
                return Err(DiagnosticBundle::one(Diagnostic::error(
                    "LQL123",
                    "wildcard projection is not allowed when a field policy is configured",
                    Some(span),
                )));
            }
            return Ok(());
        }
        if derived_fields.contains(name) {
            return Ok(());
        }
        let has_sensitivity_restriction =
            !policy.sensitive_fields.is_empty() || schema.has_sensitive_fields();
        if is_field_sensitive(name, policy, schema)
            || (has_sensitivity_restriction && is_raw_column(name, schema))
        {
            return Err(DiagnosticBundle::one(Diagnostic::error(
                "LQL120",
                format!("field '{name}' is sensitive and unavailable"),
                Some(span),
            )));
        }
        if !policy.allowed_fields.is_empty()
            && (is_raw_column(name, schema) || !is_field_allowlisted(name, &policy.allowed_fields))
        {
            return Err(DiagnosticBundle::one(Diagnostic::error(
                "LQL121",
                format!("field '{name}' is not allowed by policy"),
                Some(span),
            )));
        }
        return Ok(());
    }
    let next_depth = depth + 1;
    match expression {
        Expr::Alias { name, expr } => {
            if node.is_none() {
                let _ = spans.identifier(name);
            }
            validate_policy_expr(
                expr,
                policy,
                schema,
                derived_fields,
                spans,
                budget,
                next_depth,
            )?
        }
        Expr::UnaryOp { expr, .. } => validate_policy_expr(
            expr,
            policy,
            schema,
            derived_fields,
            spans,
            budget,
            next_depth,
        )?,
        Expr::BinaryOp { left, right, .. } => {
            validate_policy_expr(
                left,
                policy,
                schema,
                derived_fields,
                spans,
                budget,
                next_depth,
            )?;
            validate_policy_expr(
                right,
                policy,
                schema,
                derived_fields,
                spans,
                budget,
                next_depth,
            )?;
        }
        Expr::Function { name, args } => {
            if node.is_none() {
                let _ = spans.identifier(name);
            }
            for argument in args {
                validate_policy_expr(
                    argument,
                    policy,
                    schema,
                    derived_fields,
                    spans,
                    budget,
                    next_depth,
                )?;
            }
        }
        Expr::InList { expr, values, .. } => {
            validate_policy_expr(
                expr,
                policy,
                schema,
                derived_fields,
                spans,
                budget,
                next_depth,
            )?;
            for value in values {
                validate_policy_expr(
                    value,
                    policy,
                    schema,
                    derived_fields,
                    spans,
                    budget,
                    next_depth,
                )?;
            }
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            validate_policy_expr(
                expr,
                policy,
                schema,
                derived_fields,
                spans,
                budget,
                next_depth,
            )?;
            validate_policy_expr(
                low,
                policy,
                schema,
                derived_fields,
                spans,
                budget,
                next_depth,
            )?;
            validate_policy_expr(
                high,
                policy,
                schema,
                derived_fields,
                spans,
                budget,
                next_depth,
            )?;
        }
        Expr::Wildcard => {
            if has_field_restriction(policy, schema) {
                let span = node.map_or_else(|| spans.identifier("*"), |node| node.span);
                return Err(DiagnosticBundle::one(Diagnostic::error(
                    "LQL123",
                    "wildcard projection is not allowed when a field policy is configured",
                    Some(span),
                )));
            }
        }
        Expr::Column(_) | Expr::Parameter(_) | Expr::Literal(_) => {}
    }
    Ok(())
}

fn schema_columns(schema: &Schema) -> Vec<TypedColumn> {
    let mut result = schema
        .columns
        .values()
        .map(|f| TypedColumn {
            name: f.name.clone(),
            field_type: ValueType::from_field(&f.field_type),
            nullable: schema.nullable(&f.name),
            origin: schema.source.clone(),
        })
        .collect::<Vec<_>>();
    if schema.inject_synthetic_columns() {
        for (name, ty) in [
            (schema.ts_column.as_str(), ValueType::Timestamp),
            (schema.raw_column.as_str(), ValueType::Json),
        ] {
            if !name.is_empty()
                && !result
                    .iter()
                    .any(|c| c.name == name || schema.physical_column(&c.name) == Some(name))
            {
                result.push(TypedColumn {
                    name: name.to_string(),
                    field_type: ty,
                    nullable: true,
                    origin: schema.source.clone(),
                });
            }
        }
    }
    result.sort_by(|a, b| a.name.cmp(&b.name));
    result
}
pub(crate) fn numeric_binary_type(
    op: &BinOp,
    left: &ValueType,
    right: &ValueType,
    _target: Target,
) -> ValueType {
    if matches!(op, BinOp::Div) || left == &ValueType::Float || right == &ValueType::Float {
        ValueType::Float
    } else if left == &ValueType::Decimal || right == &ValueType::Decimal {
        ValueType::Decimal
    } else {
        ValueType::Int
    }
}

enum ColumnEntry {
    Unique {
        field_type: ValueType,
        nullable: bool,
    },
    Ambiguous,
}

struct ColumnIndex {
    entries: HashMap<String, ColumnEntry>,
}

impl ColumnIndex {
    fn from_columns(columns: &[TypedColumn]) -> Self {
        let mut entries = HashMap::with_capacity(columns.len());
        for column in columns {
            entries
                .entry(column.name.clone())
                .and_modify(|entry| *entry = ColumnEntry::Ambiguous)
                .or_insert_with(|| ColumnEntry::Unique {
                    field_type: column.field_type.clone(),
                    nullable: column.nullable,
                });
        }
        Self { entries }
    }

    fn get(&self, name: &str) -> Option<&ColumnEntry> {
        self.entries.get(name)
    }

    fn contains_key(&self, name: &str) -> bool {
        self.entries.contains_key(name)
    }

    fn set_unique(&mut self, name: String, field_type: ValueType, nullable: bool) {
        self.entries.insert(
            name,
            ColumnEntry::Unique {
                field_type,
                nullable,
            },
        );
    }
}

struct ExprMeta<'a> {
    expr: Cow<'a, Expr>,
    field_type: ValueType,
    nullable: bool,
    symbol: Option<&'a str>,
    span: Span,
}

fn is_unbound_parameter(expr: &ExprMeta<'_>) -> bool {
    matches!(expr.expr.as_ref(), Expr::Parameter(_))
}

pub(crate) fn common_value_type(left: &ValueType, right: &ValueType) -> Option<ValueType> {
    if left == &ValueType::Unknown || left == &ValueType::Dynamic {
        return Some(right.clone());
    }
    if right == &ValueType::Unknown || right == &ValueType::Dynamic {
        return Some(left.clone());
    }
    if left == right {
        return Some(left.clone());
    }
    if matches!(
        (left, right),
        (ValueType::Timestamp, ValueType::String) | (ValueType::String, ValueType::Timestamp)
    ) {
        return Some(ValueType::Timestamp);
    }
    if left.is_numeric() && right.is_numeric() {
        return Some(if left == &ValueType::Float || right == &ValueType::Float {
            ValueType::Float
        } else if left == &ValueType::Decimal || right == &ValueType::Decimal {
            ValueType::Decimal
        } else {
            ValueType::Int
        });
    }
    None
}

fn are_equality_compatible(left: &ExprMeta<'_>, right: &ExprMeta<'_>) -> bool {
    is_unbound_parameter(left)
        || is_unbound_parameter(right)
        || common_value_type(&left.field_type, &right.field_type).is_some()
}

fn are_order_compatible(left: &ExprMeta<'_>, right: &ExprMeta<'_>) -> bool {
    let left_dynamic = is_unbound_parameter(left) || left.field_type == ValueType::Dynamic;
    let right_dynamic = is_unbound_parameter(right) || right.field_type == ValueType::Dynamic;
    match (left_dynamic, right_dynamic) {
        (true, true) => true,
        (true, false) => right.field_type.is_ordered(),
        (false, true) => left.field_type.is_ordered(),
        (false, false) => {
            left.field_type.is_ordered()
                && right.field_type.is_ordered()
                && common_value_type(&left.field_type, &right.field_type).is_some()
        }
    }
}

fn is_string_operand(expr: &ExprMeta<'_>) -> bool {
    is_unbound_parameter(expr) || matches!(expr.field_type, ValueType::String | ValueType::Dynamic)
}

fn matches_param_type(arg: &ExprMeta<'_>, expected: crate::functions::ParamType) -> bool {
    if is_unbound_parameter(arg)
        || matches!(arg.field_type, ValueType::Dynamic | ValueType::Unknown)
    {
        return true;
    }
    match expected {
        crate::functions::ParamType::Any => true,
        crate::functions::ParamType::Bool => arg.field_type == ValueType::Bool,
        crate::functions::ParamType::Int => arg.field_type == ValueType::Int,
        crate::functions::ParamType::Numeric => arg.field_type.is_numeric(),
        crate::functions::ParamType::String => arg.field_type == ValueType::String,
        crate::functions::ParamType::Timestamp => {
            matches!(arg.field_type, ValueType::Timestamp | ValueType::String)
        }
        crate::functions::ParamType::Duration => arg.field_type == ValueType::Duration,
        crate::functions::ParamType::Array => arg.field_type == ValueType::Array,
    }
}

fn resolve_common_expr_type(args: &[ExprMeta<'_>]) -> Option<ValueType> {
    let first = args.first()?;
    let mut acc_type = first.field_type.clone();
    for arg in &args[1..] {
        acc_type = common_value_type(&acc_type, &arg.field_type)?;
    }
    Some(acc_type)
}

fn type_expr(
    expr: &Expr,
    columns: &ColumnIndex,
    target: Target,
    spans: &mut SourceSpanCursor<'_, '_>,
    budget: &mut CompileBudget,
) -> Result<TypedExpr, DiagnosticBundle> {
    let meta = infer_expr_meta(expr, columns, target, spans, budget, 0)?;
    Ok(TypedExpr {
        expr: meta.expr.into_owned(),
        field_type: meta.field_type,
        nullable: meta.nullable,
        symbol: meta.symbol.map(str::to_string),
        span: meta.span,
    })
}

fn infer_expr_meta<'a>(
    expr: &'a Expr,
    columns: &ColumnIndex,
    target: Target,
    spans: &mut SourceSpanCursor<'_, '_>,
    budget: &mut CompileBudget,
    depth: usize,
) -> Result<ExprMeta<'a>, DiagnosticBundle> {
    budget.check().map_err(|error| error.bundle())?;
    if depth > MAX_ANALYSIS_DEPTH {
        return Err(LqlError::RecursionLimitExceeded {
            max_depth: MAX_ANALYSIS_DEPTH,
        }
        .bundle());
    }
    let next_depth = depth + 1;
    let structural = spans.structural();
    let node = spans.expression();
    let mut span = if structural {
        node.map_or(Span::empty(0), |node| node.span)
    } else {
        match expr {
            Expr::Column(name) | Expr::Function { name, .. } | Expr::Alias { name, .. } => {
                spans.identifier(name)
            }
            Expr::Literal(_) | Expr::Parameter(_) => spans.literal(),
            Expr::Wildcard => spans.identifier("*"),
            _ => Span::empty(0),
        }
    };
    let fail = |message: String| {
        Err(DiagnosticBundle::one(Diagnostic::error(
            "LQL102",
            message,
            Some(span),
        )))
    };
    match expr {
        Expr::Alias { name, expr } => {
            let mut meta = infer_expr_meta(expr, columns, target, spans, budget, next_depth)?;
            meta.span = span;
            meta.symbol = Some(name.as_str());
            Ok(meta)
        }
        Expr::Column(name) => {
            if let Some(entry) = columns.get(name.as_str()) {
                return match entry {
                    ColumnEntry::Ambiguous => fail(format!(
                        "ambiguous field '{name}' appears more than once in the current projection"
                    )),
                    ColumnEntry::Unique {
                        field_type,
                        nullable,
                    } => Ok(ExprMeta {
                        expr: Cow::Borrowed(expr),
                        field_type: field_type.clone(),
                        nullable: *nullable,
                        symbol: Some(name.as_str()),
                        span,
                    }),
                };
            }
            if let Some(path) = name.strip_prefix("attrs.") {
                let valid_path = !path.is_empty()
                    && crate::escape::is_safe_schema_name(path)
                    && path.split('.').all(|segment| {
                        !segment.is_empty() && crate::escape::is_safe_schema_name(segment)
                    });
                if valid_path && columns.get("attrs").is_some() {
                    return Ok(ExprMeta {
                        expr: Cow::Borrowed(expr),
                        field_type: ValueType::Dynamic,
                        nullable: true,
                        symbol: Some(name.as_str()),
                        span,
                    });
                }
            }
            fail(format!(
                "unknown field '{}'; fields are resolved only from the current stage",
                name
            ))
        }
        Expr::Parameter(_) => Ok(ExprMeta {
            expr: Cow::Borrowed(expr),
            field_type: ValueType::Dynamic,
            nullable: true,
            symbol: None,
            span,
        }),
        Expr::Literal(lit) => {
            match lit {
                Literal::Float(n) if !n.is_finite() => {
                    return Err(type_error_at("float literal must be finite", span));
                }
                Literal::Duration(d) if d.value > i64::MAX as u64 => {
                    return Err(DiagnosticBundle::one(Diagnostic::error(
                        "LQL104",
                        format!(
                            "duration value {} exceeds maximum supported 64-bit signed integer",
                            d.value
                        ),
                        Some(span),
                    )));
                }
                _ => {}
            }
            let ty = match lit {
                Literal::String(_) => ValueType::String,
                Literal::Timestamp(_) => ValueType::Timestamp,
                Literal::Dynamic(_) => ValueType::Dynamic,
                Literal::Integer(_) => ValueType::Int,
                Literal::Float(_) => ValueType::Float,
                Literal::Bool(_) => ValueType::Bool,
                Literal::Null => ValueType::Unknown,
                Literal::Duration(_) => ValueType::Duration,
            };
            Ok(ExprMeta {
                expr: Cow::Borrowed(expr),
                field_type: ty,
                nullable: matches!(lit, Literal::Null),
                symbol: None,
                span,
            })
        }
        Expr::Wildcard => Ok(ExprMeta {
            expr: Cow::Borrowed(expr),
            field_type: ValueType::Unknown,
            nullable: true,
            symbol: Some("*"),
            span,
        }),
        Expr::UnaryOp {
            op,
            expr: inner_expr,
        } => {
            let inner = infer_expr_meta(inner_expr, columns, target, spans, budget, next_depth)?;
            if !spans.structural() {
                let operator = spans.preceding_operator(
                    inner.span.start,
                    if matches!(op, UnaryOp::Neg) {
                        "-"
                    } else {
                        "not"
                    },
                );
                span = Span::new(operator.start, inner.span.end);
            }
            if matches!(op, UnaryOp::Neg) && !inner.field_type.is_numeric() {
                return Err(type_error_at(
                    "unary minus requires a numeric operand",
                    span,
                ));
            }
            if matches!(op, UnaryOp::Not) && inner.field_type != ValueType::Bool {
                return Err(type_error_at("not requires a bool operand", span));
            }
            let rebuilt = if matches!(inner.expr, Cow::Borrowed(_)) {
                Cow::Borrowed(expr)
            } else {
                Cow::Owned(Expr::UnaryOp {
                    op: *op,
                    expr: Box::new(inner.expr.into_owned()),
                })
            };
            Ok(ExprMeta {
                expr: rebuilt,
                field_type: if matches!(op, UnaryOp::Not) {
                    ValueType::Bool
                } else {
                    inner.field_type
                },
                nullable: inner.nullable,
                symbol: None,
                span,
            })
        }
        Expr::BinaryOp { left, op, right } => {
            let mut l = infer_expr_meta(left, columns, target, spans, budget, next_depth)?;
            let mut r = infer_expr_meta(right, columns, target, spans, budget, next_depth)?;
            if !spans.structural() {
                span = Span::new(l.span.start, r.span.end);
            }
            if matches!(
                op,
                BinOp::Eq | BinOp::Neq | BinOp::Gt | BinOp::Lt | BinOp::Gte | BinOp::Lte
            ) {
                if l.field_type == ValueType::Timestamp {
                    r = coerce_timestamp_literal(r)?;
                } else if r.field_type == ValueType::Timestamp {
                    l = coerce_timestamp_literal(l)?;
                }
            }
            let result_type = match op {
                BinOp::Add
                    if (l.field_type == ValueType::Timestamp
                        && r.field_type == ValueType::Duration)
                        || (l.field_type == ValueType::Duration
                            && r.field_type == ValueType::Timestamp) =>
                {
                    ValueType::Timestamp
                }
                BinOp::Sub
                    if l.field_type == ValueType::Timestamp
                        && r.field_type == ValueType::Duration =>
                {
                    ValueType::Timestamp
                }
                BinOp::Sub
                    if l.field_type == ValueType::Timestamp
                        && r.field_type == ValueType::Timestamp =>
                {
                    ValueType::Duration
                }
                BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Mod
                    if l.field_type.is_numeric() && r.field_type.is_numeric() =>
                {
                    numeric_binary_type(op, &l.field_type, &r.field_type, target)
                }
                BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Mod => {
                    return Err(type_error_at(
                        "arithmetic requires numeric operands or timestamp-duration operands",
                        span,
                    ));
                }
                BinOp::And | BinOp::Or
                    if l.field_type != ValueType::Bool || r.field_type != ValueType::Bool =>
                {
                    return Err(type_error_at(
                        "logical operators require bool operands",
                        span,
                    ));
                }
                BinOp::And | BinOp::Or => ValueType::Bool,
                BinOp::Eq | BinOp::Neq => {
                    if !are_equality_compatible(&l, &r) {
                        return Err(type_error_at(
                            &format!(
                                "cannot compare {} and {} for equality",
                                l.field_type.label(),
                                r.field_type.label()
                            ),
                            span,
                        ));
                    }
                    ValueType::Bool
                }
                BinOp::Gt | BinOp::Lt | BinOp::Gte | BinOp::Lte => {
                    if !are_order_compatible(&l, &r) {
                        return Err(type_error_at(
                            &format!(
                                "ordered comparison requires compatible ordered operands, found {} and {}",
                                l.field_type.label(),
                                r.field_type.label()
                            ),
                            span,
                        ));
                    }
                    ValueType::Bool
                }
                BinOp::Like
                | BinOp::NotLike
                | BinOp::Contains
                | BinOp::Has
                | BinOp::StartsWith
                | BinOp::EndsWith
                | BinOp::Matches
                | BinOp::NotMatches => {
                    if !is_string_operand(&l) || !is_string_operand(&r) {
                        return Err(type_error_at(
                            &format!(
                                "string matching requires string operands, found {} and {}",
                                l.field_type.label(),
                                r.field_type.label()
                            ),
                            span,
                        ));
                    }
                    ValueType::Bool
                }
            };
            let rebuilt = if matches!((&l.expr, &r.expr), (Cow::Borrowed(_), Cow::Borrowed(_))) {
                Cow::Borrowed(expr)
            } else {
                Cow::Owned(Expr::BinaryOp {
                    left: Box::new(l.expr.into_owned()),
                    op: *op,
                    right: Box::new(r.expr.into_owned()),
                })
            };
            Ok(ExprMeta {
                expr: rebuilt,
                field_type: result_type,
                nullable: l.nullable || r.nullable,
                symbol: None,
                span,
            })
        }
        Expr::InList {
            expr: value,
            values,
            negated,
        } => {
            let left = infer_expr_meta(value, columns, target, spans, budget, next_depth)?;
            let mut end = left.span.end;
            let mut any_item_nullable = false;
            let mut typed_items = Vec::with_capacity(values.len());
            for item in values {
                let mut typed_item =
                    infer_expr_meta(item, columns, target, spans, budget, next_depth)?;
                end = typed_item.span.end;
                if left.field_type == ValueType::Timestamp {
                    typed_item = coerce_timestamp_literal(typed_item)?;
                }
                any_item_nullable |= typed_item.nullable;
                typed_items.push(typed_item);
            }
            if !spans.structural() {
                span = Span::new(left.span.start, end);
            }
            for typed_item in &typed_items {
                if !are_equality_compatible(&left, typed_item) {
                    return Err(type_error_at(
                        &format!(
                            "in list element of type {} is not compatible with {}",
                            typed_item.field_type.label(),
                            left.field_type.label()
                        ),
                        span,
                    ));
                }
            }
            let rebuilt = if matches!(left.expr, Cow::Borrowed(_))
                && typed_items
                    .iter()
                    .all(|item| matches!(item.expr, Cow::Borrowed(_)))
            {
                Cow::Borrowed(expr)
            } else {
                let typed_values = typed_items
                    .into_iter()
                    .map(|item| item.expr.into_owned())
                    .collect();
                Cow::Owned(Expr::InList {
                    expr: Box::new(left.expr.into_owned()),
                    values: typed_values,
                    negated: *negated,
                })
            };
            Ok(ExprMeta {
                expr: rebuilt,
                field_type: ValueType::Bool,
                nullable: left.nullable || any_item_nullable,
                symbol: None,
                span,
            })
        }
        Expr::Between {
            expr: value,
            low,
            high,
            negated,
        } => {
            let left = infer_expr_meta(value, columns, target, spans, budget, next_depth)?;
            let mut typed_low = infer_expr_meta(low, columns, target, spans, budget, next_depth)?;
            let mut typed_high = infer_expr_meta(high, columns, target, spans, budget, next_depth)?;
            if !spans.structural() {
                span = Span::new(left.span.start, typed_high.span.end);
            }
            if left.field_type == ValueType::Timestamp {
                typed_low = coerce_timestamp_literal(typed_low)?;
                typed_high = coerce_timestamp_literal(typed_high)?;
            }
            if !are_order_compatible(&left, &typed_low)
                || !are_order_compatible(&left, &typed_high)
                || !are_order_compatible(&typed_low, &typed_high)
            {
                return Err(type_error_at(
                    &format!(
                        "between requires compatible ordered operands, found {}, {}, and {}",
                        left.field_type.label(),
                        typed_low.field_type.label(),
                        typed_high.field_type.label()
                    ),
                    span,
                ));
            }
            let rebuilt = if matches!(
                (&left.expr, &typed_low.expr, &typed_high.expr),
                (Cow::Borrowed(_), Cow::Borrowed(_), Cow::Borrowed(_))
            ) {
                Cow::Borrowed(expr)
            } else {
                Cow::Owned(Expr::Between {
                    expr: Box::new(left.expr.into_owned()),
                    low: Box::new(typed_low.expr.into_owned()),
                    high: Box::new(typed_high.expr.into_owned()),
                    negated: *negated,
                })
            };
            Ok(ExprMeta {
                expr: rebuilt,
                field_type: ValueType::Bool,
                nullable: left.nullable || typed_low.nullable || typed_high.nullable,
                symbol: None,
                span,
            })
        }
        Expr::Function { name, args } => {
            let Some(signature) = crate::functions::function_signature(name) else {
                return Err(DiagnosticBundle::one(Diagnostic::error(
                    "LQL101",
                    format!("unknown function '{}'", name),
                    Some(node.and_then(|node| node.name).unwrap_or(span)),
                )));
            };
            if !signature.arity.accepts(args.len()) {
                return Err(DiagnosticBundle::one(Diagnostic::error(
                    "LQL104",
                    format!("invalid argument count for {}()", name),
                    Some(node.and_then(|node| node.name).unwrap_or(span)),
                )));
            }
            let typed_args = args
                .iter()
                .map(|a| infer_expr_meta(a, columns, target, spans, budget, next_depth))
                .collect::<Result<Vec<_>, _>>()?;
            if !spans.structural() {
                if let Some(last) = typed_args.last() {
                    span.end = last.span.end;
                }
                if let Some(close_paren) = spans.closing_paren() {
                    span.end = close_paren.end;
                }
            }
            let ty = if signature.name == "bin" {
                validate_bin_call(&typed_args, span)?
            } else {
                for (index, arg) in typed_args.iter().enumerate() {
                    let expected = signature.params.expected_at(index);
                    if !matches_param_type(arg, expected) {
                        return Err(type_error_at(
                            &format!(
                                "{}() argument {} requires {}, found {}",
                                signature.name,
                                index + 1,
                                expected.label(),
                                arg.field_type.label()
                            ),
                            arg.span,
                        ));
                    }
                }
                match &signature.returns {
                    crate::functions::ReturnType::Fixed(value_type) => value_type.clone(),
                    crate::functions::ReturnType::Arg(index) => typed_args
                        .get(*index)
                        .map(|a| a.field_type.clone())
                        .unwrap_or(ValueType::Unknown),
                    crate::functions::ReturnType::CommonFrom(start) => {
                        let branch_args = typed_args.get(*start..).unwrap_or(&[]);
                        resolve_common_expr_type(branch_args).ok_or_else(|| {
                            type_error_at(
                                &format!("{}() requires compatible argument types", signature.name),
                                span,
                            )
                        })?
                    }
                }
            };
            let nullable = match signature.nullability {
                crate::functions::NullabilityRule::NonNull => false,
                crate::functions::NullabilityRule::AnyArg => typed_args.iter().any(|a| a.nullable),
                crate::functions::NullabilityRule::AllArgs => typed_args.iter().all(|a| a.nullable),
                crate::functions::NullabilityRule::AnyArgFrom(start) => typed_args
                    .get(start..)
                    .is_some_and(|slice| slice.iter().any(|a| a.nullable)),
            };
            let rebuilt = if typed_args
                .iter()
                .all(|arg| matches!(arg.expr, Cow::Borrowed(_)))
            {
                Cow::Borrowed(expr)
            } else {
                let rebuilt_args = typed_args
                    .into_iter()
                    .map(|a| a.expr.into_owned())
                    .collect();
                Cow::Owned(Expr::Function {
                    name: name.clone(),
                    args: rebuilt_args,
                })
            };
            Ok(ExprMeta {
                expr: rebuilt,
                field_type: ty,
                nullable,
                symbol: None,
                span,
            })
        }
    }
}

fn type_error(message: &str) -> DiagnosticBundle {
    type_error_at(message, Span::empty(0))
}

fn type_error_at(message: &str, span: Span) -> DiagnosticBundle {
    DiagnosticBundle::one(Diagnostic::error("LQL103", message, Some(span)))
}

fn validate_bin_call(
    typed_args: &[ExprMeta<'_>],
    span: Span,
) -> Result<ValueType, DiagnosticBundle> {
    let value = &typed_args[0];
    let size = &typed_args[1];

    // Timestamp overload: (Timestamp | Dynamic, Duration) -> Timestamp
    if size.field_type == ValueType::Duration
        && matches!(value.field_type, ValueType::Timestamp | ValueType::Dynamic)
    {
        if let Expr::Literal(Literal::Duration(duration)) = size.expr.as_ref() {
            if duration.value == 0 {
                return Err(type_error_at("bin() duration must be positive", size.span));
            }
        }
        return Ok(ValueType::Timestamp);
    }

    // Numeric overload: (Numeric | Dynamic, Numeric | Dynamic) -> Numeric
    let value_is_num_or_dyn =
        value.field_type.is_numeric() || value.field_type == ValueType::Dynamic;
    let size_is_num_or_dyn = size.field_type.is_numeric() || size.field_type == ValueType::Dynamic;
    if value_is_num_or_dyn
        && size_is_num_or_dyn
        && (value.field_type.is_numeric() || size.field_type.is_numeric())
    {
        if let Some(numeric_size) = literal_numeric_value(size.expr.as_ref()) {
            if !numeric_size.is_finite() || numeric_size <= 0.0 {
                return Err(type_error_at(
                    "bin() bucket size must be positive",
                    size.span,
                ));
            }
        }
        if value.field_type == ValueType::Float || size.field_type == ValueType::Float {
            return Ok(ValueType::Float);
        }
        if value.field_type == ValueType::Decimal || size.field_type == ValueType::Decimal {
            return Ok(ValueType::Decimal);
        }
        return Ok(ValueType::Int);
    }

    Err(type_error_at(
        "bin() requires (timestamp, duration) or (numeric, numeric) arguments",
        span,
    ))
}

fn literal_numeric_value(expr: &Expr) -> Option<f64> {
    match expr {
        Expr::Literal(Literal::Integer(n)) => Some(*n as f64),
        Expr::Literal(Literal::Float(f)) => Some(*f),
        Expr::UnaryOp {
            op: UnaryOp::Neg,
            expr,
        } => literal_numeric_value(expr).map(|v| -v),
        Expr::Alias { expr, .. } => literal_numeric_value(expr),
        _ => None,
    }
}

fn coerce_timestamp_literal<'a>(mut typed: ExprMeta<'a>) -> Result<ExprMeta<'a>, DiagnosticBundle> {
    if let Expr::Literal(Literal::String(raw)) = typed.expr.as_ref() {
        let normalized = parse_and_normalize_iso8601_utc(raw).ok_or_else(|| {
            type_error_at(
                &format!("invalid ISO-8601 timestamp literal '{raw}'"),
                typed.span,
            )
        })?;
        typed.expr = Cow::Owned(Expr::Literal(Literal::Timestamp(normalized)));
        typed.field_type = ValueType::Timestamp;
    }
    Ok(typed)
}

/// Validate an ISO-8601 / RFC 3339 timestamp string and normalize it to canonical
/// UTC RFC 3339 (`YYYY-MM-DDTHH:MM:SS[.frac]Z`).
fn parse_and_normalize_iso8601_utc(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    // Minimum valid format: YYYY-MM-DDTHH:MM:SS (19 bytes)
    if bytes.len() < 19 {
        return None;
    }
    if bytes[4] != b'-'
        || bytes[7] != b'-'
        || !matches!(bytes[10], b'T' | b't' | b' ')
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return None;
    }

    let year = parse_ascii_digits(&input[0..4])? as i64;
    let month = parse_ascii_digits(&input[5..7])?;
    let day = parse_ascii_digits(&input[8..10])?;
    let hour = parse_ascii_digits(&input[11..13])?;
    let minute = parse_ascii_digits(&input[14..16])?;
    let second = parse_ascii_digits(&input[17..19])?;

    if !(1..=12).contains(&month) || !(1..=days_in_month(year, month)).contains(&day) {
        return None;
    }
    if hour > 23 || minute > 59 || second > 59 {
        return None;
    }

    let mut rest = &input[19..];
    let mut frac = String::new();
    if let Some(after_dot) = rest.strip_prefix('.') {
        let frac_len = after_dot.bytes().take_while(|b| b.is_ascii_digit()).count();
        if frac_len == 0 || frac_len > 9 {
            return None;
        }
        frac.push_str(&after_dot[..frac_len]);
        rest = &after_dot[frac_len..];
    }

    let offset_seconds: i64 = if rest.is_empty() || rest == "Z" || rest == "z" {
        0
    } else {
        let rb = rest.as_bytes();
        if rb.len() != 6 || !matches!(rb[0], b'+' | b'-') || rb[3] != b':' {
            return None;
        }
        let off_h = parse_ascii_digits(&rest[1..3])? as i64;
        let off_m = parse_ascii_digits(&rest[4..6])? as i64;
        if off_h > 23 || off_m > 59 {
            return None;
        }
        let total = off_h * 3600 + off_m * 60;
        if rb[0] == b'+' {
            total
        } else {
            -total
        }
    };

    let days = days_from_civil(year, month, day);
    let total_secs = days
        .checked_mul(86_400)?
        .checked_add((hour as i64) * 3600 + (minute as i64) * 60 + (second as i64))?
        .checked_sub(offset_seconds)?;

    let utc_days = total_secs.div_euclid(86_400);
    let secs_of_day = total_secs.rem_euclid(86_400) as u32;
    let (uy, um, ud) = civil_from_days(utc_days);
    if !(0..=9999).contains(&uy) {
        return None;
    }
    let uh = secs_of_day / 3600;
    let umin = (secs_of_day % 3600) / 60;
    let usec = secs_of_day % 60;

    if frac.is_empty() {
        Some(format!(
            "{uy:04}-{um:02}-{ud:02}T{uh:02}:{umin:02}:{usec:02}Z"
        ))
    } else {
        Some(format!(
            "{uy:04}-{um:02}-{ud:02}T{uh:02}:{umin:02}:{usec:02}.{frac}Z"
        ))
    }
}

fn parse_ascii_digits(s: &str) -> Option<u32> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse::<u32>().ok()
}

fn is_leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = (y - era * 400) as u64;
    let m_adj = if month > 2 { month - 3 } else { month + 9 } as u64;
    let doy = (153 * m_adj + 2) / 5 + (day as u64) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe as i64 - 719_468
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = y + i64::from(m <= 2);
    (y, m as u32, d as u32)
}

fn duplicate_column_name(columns: &[TypedColumn]) -> Option<&str> {
    let mut names = HashSet::with_capacity(columns.len());
    columns.iter().find_map(|column| {
        if names.insert(column.name.as_str()) {
            None
        } else {
            Some(column.name.as_str())
        }
    })
}

fn projection_columns(
    expressions: &[TypedExpr],
    input_columns: &[TypedColumn],
    origin: &str,
) -> Vec<TypedColumn> {
    let mut columns = Vec::new();
    for expr in expressions {
        if expr.expr.is_wildcard() {
            columns.extend(input_columns.iter().cloned());
        } else {
            columns.push(TypedColumn {
                name: expr
                    .symbol
                    .clone()
                    .unwrap_or_else(|| expression_name(&expr.expr)),
                field_type: expr.field_type.clone(),
                nullable: expr.nullable,
                origin: origin.to_string(),
            });
        }
    }
    columns
}
fn expression_name(expr: &Expr) -> String {
    match expr {
        Expr::Alias { name, .. } => name.clone(),
        Expr::Column(name) => name.clone(),
        Expr::Function { name, .. } => name.clone(),
        _ => "expression".to_string(),
    }
}
fn aggregate_name(func: &AggFunction, arg: Option<&TypedExpr>) -> String {
    let argument = arg
        .map(|a| expression_name(&a.expr))
        .unwrap_or_else(|| "aggregate".to_string());
    match func {
        AggFunction::Count => "count".to_string(),
        AggFunction::Sum => "sum".to_string(),
        AggFunction::Avg => "avg".to_string(),
        AggFunction::Min => "min".to_string(),
        AggFunction::Max => "max".to_string(),
        AggFunction::Percentile(percentile) => {
            let percentile = if percentile.fract() == 0.0 {
                format!("{percentile:.0}")
            } else {
                percentile.to_string().replace('.', "p")
            };
            format!("percentile_{percentile}_{argument}")
        }
        AggFunction::P50 => format!("p50_{argument}"),
        AggFunction::P95 => format!("p95_{argument}"),
        AggFunction::P99 => format!("p99_{argument}"),
        AggFunction::DCount => format!("dcount_{argument}"),
        AggFunction::First => format!("first_{argument}"),
        AggFunction::Last => format!("last_{argument}"),
    }
}
fn aggregate_type(
    func: &AggFunction,
    arg: Option<&TypedExpr>,
    target: Target,
) -> Result<(ValueType, bool), DiagnosticBundle> {
    match func {
        AggFunction::Count | AggFunction::DCount => Ok((ValueType::Int, false)),
        AggFunction::Avg => {
            let Some(arg) = arg else {
                return Err(type_error("aggregate requires an argument"));
            };
            if !arg.field_type.is_numeric() {
                return Err(type_error("numeric aggregate requires a numeric argument"));
            }
            let ty = if target == Target::PostgreSQL
                && matches!(arg.field_type, ValueType::Int | ValueType::Decimal)
            {
                ValueType::Decimal
            } else {
                ValueType::Float
            };
            Ok((ty, true))
        }
        AggFunction::Sum => {
            let Some(arg) = arg else {
                return Err(type_error("aggregate requires an argument"));
            };
            if !arg.field_type.is_numeric() {
                return Err(type_error("numeric aggregate requires a numeric argument"));
            }
            Ok((arg.field_type.clone(), true))
        }
        AggFunction::Min | AggFunction::Max => {
            let Some(arg) = arg else {
                return Err(type_error("aggregate requires an argument"));
            };
            if !arg.field_type.is_ordered() {
                return Err(type_error("min/max aggregate requires an ordered argument"));
            }
            Ok((arg.field_type.clone(), true))
        }
        AggFunction::First | AggFunction::Last => {
            let Some(arg) = arg else {
                return Err(type_error("aggregate requires an argument"));
            };
            Ok((arg.field_type.clone(), true))
        }
        AggFunction::P50 | AggFunction::P95 | AggFunction::P99 => {
            let Some(arg) = arg else {
                return Err(type_error("aggregate requires an argument"));
            };
            if !arg.field_type.is_numeric() {
                return Err(type_error(
                    "percentile aggregate requires a numeric argument",
                ));
            }
            Ok((ValueType::Float, true))
        }
        AggFunction::Percentile(p) => {
            if !p.is_finite() || !(0.0..=100.0).contains(p) {
                return Err(type_error(
                    "percentile() must be a finite number between 0 and 100",
                ));
            }
            let Some(arg) = arg else {
                return Err(type_error("aggregate requires an argument"));
            };
            if !arg.field_type.is_numeric() {
                return Err(type_error(
                    "percentile aggregate requires a numeric argument",
                ));
            }
            Ok((ValueType::Float, true))
        }
    }
}

#[cfg(test)]
mod policy_tests {
    use super::*;

    #[test]
    fn policy_rejects_sensitive_projection_and_result_limit() {
        let policy = QueryPolicy::from_value(&serde_json::json!({
            "allowed_sources": ["events"],
            "sensitive_fields": ["message"],
            "max_result_rows": 1
        }))
        .expect("policy");
        let mut options = AnalysisOptions::duckdb();
        options.policy = policy;
        let error = crate::analyze_source("from events | project message", &options)
            .expect_err("sensitive projection must be rejected");
        assert!(error.to_string().contains("sensitive"));
    }

    #[test]
    fn project_alias_preserves_source_and_derived_field_policy() {
        let mut options = AnalysisOptions::duckdb();
        options.policy = QueryPolicy::from_value(&serde_json::json!({
            "allowed_sources": ["events"],
            "allowed_fields": ["duration_ms"]
        }))
        .expect("allowed-fields policy");
        crate::analyze_source(
            "from events | project magnitude = abs(duration_ms) | extend adjusted = magnitude + 1 | project magnitude, adjusted",
            &options,
        )
        .expect("a derived projection alias remains visible to extend");

        options.policy = QueryPolicy::from_value(&serde_json::json!({
            "allowed_sources": ["events"],
            "sensitive_fields": ["duration_ms"]
        }))
        .expect("sensitive-fields policy");
        let error = crate::analyze_source(
            "from events | project magnitude = abs(duration_ms)",
            &options,
        )
        .expect_err("an alias must not bypass sensitive source-field checks");
        assert!(error.to_string().contains("sensitive"));
    }

    #[test]
    fn policy_rejects_unknown_fields() {
        let error = QueryPolicy::from_value(&serde_json::json!({
            "allowed_sources": ["events"],
            "not_a_policy_field": true
        }))
        .expect_err("unknown policy field must be rejected");
        assert!(error.contains("unknown field"));
    }

    #[test]
    fn policy_rejects_wildcard_projection_with_sensitive_fields() {
        let policy = QueryPolicy::from_value(&serde_json::json!({
            "allowed_sources": ["events"],
            "sensitive_fields": ["message"]
        }))
        .expect("policy");
        let mut options = AnalysisOptions::duckdb();
        options.policy = policy;
        let error = crate::analyze_source("from events | project *", &options)
            .expect_err("wildcard projection must not bypass a sensitive-field policy");
        assert!(error.to_string().contains("wildcard"));
    }

    #[test]
    fn policy_rejects_wildcard_projection_with_allowed_fields() {
        let policy = QueryPolicy::from_value(&serde_json::json!({
            "allowed_sources": ["events"],
            "allowed_fields": ["severity"]
        }))
        .expect("policy");
        let mut options = AnalysisOptions::duckdb();
        options.policy = policy;
        let error = crate::analyze_source("from events | project *", &options)
            .expect_err("wildcard projection must not bypass an allowed-fields policy");
        assert!(error.to_string().contains("wildcard"));
    }

    #[test]
    fn wildcard_projection_allowed_without_field_policy() {
        let options = AnalysisOptions::duckdb();
        crate::analyze_source("from events | project *", &options)
            .expect("wildcard projection is allowed when no field policy is configured");
    }

    fn schema_with_private_fields(private_fields: &[&str]) -> Schema {
        let mut document: serde_json::Value =
            serde_json::from_str(include_str!("../schemas/loza-v1.json")).expect("bundled schema");
        let fields = document["sources"]["events"]["fields"]
            .as_array_mut()
            .expect("events fields array");
        for field in fields {
            if let Some(name) = field.get("name").and_then(serde_json::Value::as_str) {
                if private_fields.contains(&name) {
                    field["sensitivity"] = serde_json::json!("private");
                }
            }
        }
        Schema::from_document(&document, "events").expect("modified schema")
    }

    #[test]
    fn schema_sensitivity_blocks_explicit_fields_raw_and_wildcards() {
        let mut options = AnalysisOptions::duckdb();
        options.schema = schema_with_private_fields(&["message"]);

        let message_err = crate::analyze_source("from events | project message", &options)
            .expect_err("schema-private field must be rejected");
        assert_eq!(message_err.diagnostics[0].code, "LQL120");

        let raw_err = crate::analyze_source("from events | project raw", &options)
            .expect_err("raw must be rejected when schema marks any field sensitive");
        assert_eq!(raw_err.diagnostics[0].code, "LQL120");

        let wildcard_err = crate::analyze_source("from events | project *", &options)
            .expect_err("wildcard must be rejected when schema marks any field sensitive");
        assert_eq!(wildcard_err.diagnostics[0].code, "LQL123");
    }

    #[test]
    fn nested_sensitivity_matches_both_parent_and_child_paths() {
        let mut child_policy = AnalysisOptions::duckdb();
        child_policy.policy.sensitive_fields = vec!["user.email".to_string()];

        for query in [
            "from events | project user.email",
            "from events | project user",
            "from events | project raw",
        ] {
            let err = crate::analyze_source(query, &child_policy)
                .expect_err(&format!("{query} must fail with LQL120"));
            assert_eq!(err.diagnostics[0].code, "LQL120", "{query}: {err}");
        }
        crate::analyze_source("from events | project user.id, user.plan", &child_policy)
            .expect("sibling fields under user remain allowed");

        let mut parent_policy = AnalysisOptions::duckdb();
        parent_policy.policy.sensitive_fields = vec!["user".to_string()];

        for query in [
            "from events | project user",
            "from events | project user.email",
            "from events | where user.email = \"a@b.com\"",
        ] {
            let err = crate::analyze_source(query, &parent_policy)
                .expect_err(&format!("{query} must fail with LQL120"));
            assert_eq!(err.diagnostics[0].code, "LQL120", "{query}: {err}");
        }

        let mut attrs_policy = AnalysisOptions::duckdb();
        attrs_policy.policy.sensitive_fields = vec!["attrs.secret".to_string()];
        let err = crate::analyze_source("from events | project attrs", &attrs_policy)
            .expect_err("parent attrs must be blocked when attrs.secret is sensitive");
        assert_eq!(err.diagnostics[0].code, "LQL120");
        let err = crate::analyze_source("from events | project attrs.secret", &attrs_policy)
            .expect_err("attrs.secret must be blocked");
        assert_eq!(err.diagnostics[0].code, "LQL120");
        let err = crate::analyze_source("from events | project attrs.public_id", &attrs_policy)
            .expect_err("dynamic attrs.public_id cannot resolve after attrs is pruned from scan");
        assert_eq!(err.diagnostics[0].code, "LQL102");
    }

    #[test]
    fn scan_prunes_restricted_columns_and_raw() {
        let mut sensitive_opts = AnalysisOptions::duckdb();
        sensitive_opts.policy.sensitive_fields =
            vec!["message".to_string(), "user.email".to_string()];
        let typed = crate::analyze_source("from events | limit 5", &sensitive_opts)
            .expect("unprojected query should succeed with pruned scan");
        let names: Vec<&str> = typed
            .output_schema
            .iter()
            .map(|c| c.name.as_str())
            .collect();
        assert!(!names.contains(&"message"));
        assert!(!names.contains(&"user"));
        assert!(!names.contains(&"user.email"));
        assert!(!names.contains(&"raw"));
        assert!(names.contains(&"service"));
        assert!(names.contains(&"user.id"));

        let mut allow_opts = AnalysisOptions::duckdb();
        allow_opts.policy.allowed_fields = vec!["service".to_string()];
        let typed = crate::analyze_source("from events | limit 5", &allow_opts)
            .expect("allowlisted unprojected query should succeed");
        let names: Vec<&str> = typed
            .output_schema
            .iter()
            .map(|c| c.name.as_str())
            .collect();
        assert_eq!(names, vec!["service", "service.name", "service.version"]);

        let mut allow_raw_opts = AnalysisOptions::duckdb();
        allow_raw_opts.policy.allowed_fields = vec!["service".to_string(), "raw".to_string()];
        let raw_err = crate::analyze_source("from events | project raw", &allow_raw_opts)
            .expect_err("raw remains restricted even if listed in allowed_fields");
        assert_eq!(raw_err.diagnostics[0].code, "LQL121");
    }

    #[test]
    fn max_complexity_rejects_pipeline_before_lowering_stages() {
        let mut statements = Vec::with_capacity(5001);
        statements.push(Statement::From(Source::Events));
        // Include an invalid stage that would fail type-checking if IR lowering ran.
        statements.push(Statement::Where(Expr::Column(
            "nonexistent_column_should_not_be_checked".to_string(),
        )));
        for _ in 0..4999 {
            statements.push(Statement::Limit(10));
        }
        let pipeline = Pipeline { statements };
        let mut options = AnalysisOptions::duckdb();
        options.policy.max_complexity = Some(64);
        let error = analyze(&pipeline, &options)
            .expect_err("over-limit pipeline must be rejected before IR lowering");
        assert!(
            error
                .to_string()
                .contains("query complexity exceeds policy limit"),
            "unexpected diagnostic: {error}"
        );
    }

    #[test]
    fn numeric_division_result_type_follows_target_semantics() {
        for query in [
            "from events | extend calculated = 1 + 0.5 | project calculated",
            "from events | extend calculated = 0.5 + 1 | project calculated",
        ] {
            let typed = crate::analyze_source(query, &AnalysisOptions::duckdb())
                .expect("mixed numeric arithmetic should analyze");
            assert_eq!(typed.output_schema[0].field_type, ValueType::Float);
        }
        for target in [Target::DuckDB, Target::ClickHouse, Target::PostgreSQL] {
            assert_eq!(
                numeric_binary_type(&BinOp::Div, &ValueType::Int, &ValueType::Int, target),
                ValueType::Float
            );
            assert_eq!(
                numeric_binary_type(&BinOp::Div, &ValueType::Decimal, &ValueType::Int, target),
                ValueType::Float
            );
        }
    }

    #[test]
    fn percentile_aggregates_require_numeric_arg_and_valid_bounds() {
        let options = AnalysisOptions::duckdb();
        for query in [
            "from events | summarize p50(service)",
            "from events | summarize p95(service)",
            "from events | summarize p99(service)",
            "from events | summarize percentile(service, 50)",
        ] {
            let err = crate::analyze_source(query, &options)
                .expect_err("non-numeric percentile argument must be rejected");
            assert!(err.to_string().contains("numeric"), "{query}: {err}");
        }

        // Programmatic AST bypassing parser with invalid percentile values.
        for bad_pct in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -0.1, 100.1] {
            let pipeline = Pipeline {
                statements: vec![
                    Statement::From(crate::ast::Source::Table("events".to_string())),
                    Statement::Summarize {
                        aggregations: vec![crate::ast::AggExpr {
                            function: AggFunction::Percentile(bad_pct),
                            arg: Some(Expr::Column("duration_ms".to_string())),
                            alias: Some("bad_pct".to_string()),
                        }],
                        by: Vec::new(),
                    },
                ],
            };
            let err = analyze(&pipeline, &options)
                .expect_err("out-of-range or non-finite percentile must be rejected");
            assert!(err.to_string().contains("percentile"), "{bad_pct}: {err}");
        }
    }

    #[test]
    fn scalar_function_return_types_and_nullability_follow_catalog() {
        let options = AnalysisOptions::duckdb();

        let split = crate::analyze_source("from events | project split(message, \",\")", &options)
            .expect("split on string");
        assert_eq!(split.output_schema[0].field_type, ValueType::Array);
        assert!(split.output_schema[0].nullable);

        let arr_len = crate::analyze_source(
            "from events | project array_length(split(message, \",\"))",
            &options,
        )
        .expect("array_length on split result");
        assert_eq!(arr_len.output_schema[0].field_type, ValueType::Int);
        assert!(arr_len.output_schema[0].nullable);

        let log_res =
            crate::analyze_source("from events | project log(duration_ms)", &options).expect("log");
        assert_eq!(log_res.output_schema[0].field_type, ValueType::Float);

        let sqrt_res = crate::analyze_source("from events | project sqrt(duration_ms)", &options)
            .expect("sqrt");
        assert_eq!(sqrt_res.output_schema[0].field_type, ValueType::Float);

        for query in [
            "from events | project now()",
            "from events | project isempty(message)",
            "from events | project isnotempty(message)",
            "from events | project typeof(message)",
        ] {
            let typed = crate::analyze_source(query, &options)
                .unwrap_or_else(|err| panic!("{query} should succeed: {err}"));
            assert!(
                !typed.output_schema[0].nullable,
                "{query} should be non-nullable"
            );
        }

        let coalesce_non_null = crate::analyze_source(
            "from events | project coalesce(null, \"fallback\")",
            &options,
        )
        .expect("coalesce(null, string)");
        assert_eq!(
            coalesce_non_null.output_schema[0].field_type,
            ValueType::String
        );
        assert!(!coalesce_non_null.output_schema[0].nullable);

        let coalesce_nullable = crate::analyze_source(
            "from events | project coalesce(message, environment)",
            &options,
        )
        .expect("coalesce of two nullable strings");
        assert_eq!(
            coalesce_nullable.output_schema[0].field_type,
            ValueType::String
        );
        assert!(coalesce_nullable.output_schema[0].nullable);

        let coalesce_numeric =
            crate::analyze_source("from events | project coalesce(1, 2.5)", &options)
                .expect("coalesce numeric promotion");
        assert_eq!(
            coalesce_numeric.output_schema[0].field_type,
            ValueType::Float
        );
        assert!(!coalesce_numeric.output_schema[0].nullable);

        let if_non_null_branches = crate::analyze_source(
            "from events | project if(level = \"error\", \"yes\", \"no\")",
            &options,
        )
        .expect("if with nullable condition and non-null branches");
        assert_eq!(
            if_non_null_branches.output_schema[0].field_type,
            ValueType::String
        );
        assert!(!if_non_null_branches.output_schema[0].nullable);

        let if_nullable_branch =
            crate::analyze_source("from events | project if(true, message, \"no\")", &options)
                .expect("if with nullable branch");
        assert_eq!(
            if_nullable_branch.output_schema[0].field_type,
            ValueType::String
        );
        assert!(if_nullable_branch.output_schema[0].nullable);

        let if_null_literal =
            crate::analyze_source("from events | project if(true, null, 42)", &options)
                .expect("if with null literal and int");
        assert_eq!(if_null_literal.output_schema[0].field_type, ValueType::Int);
        assert!(if_null_literal.output_schema[0].nullable);
    }

    #[test]
    fn scalar_function_rejects_mismatched_argument_types_with_lql103() {
        let options = AnalysisOptions::duckdb();
        for query in [
            "from events | project isempty(1)",
            "from events | project isnotempty(duration_ms)",
            "from events | project strlen(duration_ms)",
            "from events | project split(duration_ms, \",\")",
            "from events | project array_length(attrs)",
            "from events | project array_length(1)",
            "from events | project abs(message)",
            "from events | project round(duration_ms, 1.5)",
            "from events | project log(message)",
            "from events | project sqrt(message)",
            "from events | project substring(message, \"1\", 2)",
            "from events | project bin(duration_ms, 1h)",
            "from events | project bin(timestamp, 1)",
            "from events | project if(message, 1, 2)",
            "from events | project coalesce(message, 1)",
            "from events | project if(true, message, 1)",
        ] {
            let err = crate::analyze_source(query, &options)
                .expect_err(&format!("{query} must fail type checking"));
            assert_eq!(
                err.diagnostics[0].code, "LQL103",
                "{query} produced unexpected diagnostic: {err}"
            );
        }
    }

    #[test]
    fn programmatic_ast_rejects_non_finite_float_and_overlong_duration() {
        let options = AnalysisOptions::duckdb();
        for bad_float in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let pipeline = Pipeline {
                statements: vec![
                    Statement::From(crate::ast::Source::Table("events".to_string())),
                    Statement::Where(Expr::BinaryOp {
                        left: Box::new(Expr::Column("duration_ms".to_string())),
                        op: BinOp::Gt,
                        right: Box::new(Expr::Literal(Literal::Float(bad_float))),
                    }),
                ],
            };
            let err = analyze(&pipeline, &options)
                .expect_err("non-finite programmatic float literal must be rejected");
            assert!(err.to_string().contains("finite"), "{bad_float}: {err}");
        }

        let over_i64_max = (i64::MAX as u64) + 1;
        let pipeline = Pipeline {
            statements: vec![
                Statement::From(crate::ast::Source::Table("events".to_string())),
                Statement::Timeseries {
                    interval: crate::ast::Duration {
                        value: over_i64_max,
                        unit: crate::ast::DurationUnit::Seconds,
                    },
                },
            ],
        };
        let err = analyze(&pipeline, &options)
            .expect_err("timeseries duration above i64::MAX must be rejected");
        assert_eq!(err.diagnostics[0].code, "LQL104");
    }

    #[test]
    fn comparison_in_list_and_between_enforce_operand_compatibility() {
        let options = AnalysisOptions::duckdb();

        for valid in [
            "from events | where level = \"error\"",
            "from events | where level = null",
            "from events | where null = level",
            "from events | where duration_ms = 100.5",
            "from events | where duration_ms > 100",
            "from events | where level in (\"warn\", \"error\", null)",
            "from events | where duration_ms in (1, 2.5)",
            "from events | where duration_ms between 100 and 200.5",
            "from events | where level between \"a\" and \"z\"",
            "from events | where timestamp between ago(2h) and ago(1h)",
        ] {
            crate::analyze_source(valid, &options)
                .unwrap_or_else(|err| panic!("{valid} should succeed: {err}"));
        }

        for valid_unbound_param in [
            "from events | where level = $lvl",
            "from events | where duration_ms > $min_ms",
            "from events | where message contains $needle",
            "from events | project strlen($s)",
        ] {
            let pipeline = crate::parse(valid_unbound_param)
                .unwrap_or_else(|err| panic!("{valid_unbound_param} should parse: {err}"));
            crate::analyze_pipeline(&pipeline, &options)
                .unwrap_or_else(|err| panic!("{valid_unbound_param} should succeed: {err}"));
        }

        for invalid in [
            "from events | where level = 1",
            "from events | where duration_ms = true",
            "from events | where attrs = \"x\"",
            "from events | where level > 1",
            "from events | where attrs > attrs",
            "from events | where duration_ms contains \"10\"",
            "from events | where message matches 123",
            "from events | where level in (\"error\", 1)",
            "from events | where duration_ms between \"a\" and \"z\"",
            "from events | where duration_ms between 100 and \"200\"",
            "from events | where attrs between attrs and attrs",
        ] {
            let err = crate::analyze_source(invalid, &options)
                .expect_err(&format!("{invalid} must fail type checking"));
            assert_eq!(
                err.diagnostics[0].code, "LQL103",
                "{invalid} produced unexpected diagnostic: {err}"
            );
        }
    }

    #[test]
    fn aggregates_allow_ordered_min_max_and_require_numeric_percentiles() {
        let min_ts = crate::analyze_source(
            "from events | summarize first_ts = min(timestamp), last_ts = max(timestamp)",
            &AnalysisOptions::duckdb(),
        )
        .expect("min/max on timestamp must succeed");
        assert_eq!(min_ts.output_schema[0].field_type, ValueType::Timestamp);
        assert_eq!(min_ts.output_schema[1].field_type, ValueType::Timestamp);

        let min_str = crate::analyze_source(
            "from events | summarize min(message), max(level)",
            &AnalysisOptions::duckdb(),
        )
        .expect("min/max on string must succeed");
        assert_eq!(min_str.output_schema[0].field_type, ValueType::String);
        assert_eq!(min_str.output_schema[1].field_type, ValueType::String);

        let min_bool_dur = crate::analyze_source(
            "from events | summarize min(isempty(message)), max(timestamp - timestamp)",
            &AnalysisOptions::duckdb(),
        )
        .expect("min/max on bool and duration must succeed");
        assert_eq!(min_bool_dur.output_schema[0].field_type, ValueType::Bool);
        assert_eq!(
            min_bool_dur.output_schema[1].field_type,
            ValueType::Duration
        );

        let p95_num = crate::analyze_source(
            "from events | summarize p95(duration_ms)",
            &AnalysisOptions::duckdb(),
        )
        .expect("p95 on numeric must succeed");
        assert_eq!(p95_num.output_schema[0].field_type, ValueType::Float);

        for invalid in [
            "from events | summarize min(attrs)",
            "from events | summarize max(attrs)",
            "from events | summarize p50(message)",
            "from events | summarize p95(message)",
            "from events | summarize p99(message)",
            "from events | summarize percentile(message, 90)",
        ] {
            let err = crate::analyze_source(invalid, &AnalysisOptions::duckdb())
                .expect_err(&format!("{invalid} must fail type checking"));
            assert_eq!(
                err.diagnostics[0].code, "LQL103",
                "{invalid} produced unexpected diagnostic: {err}"
            );
        }
    }

    #[test]
    fn max_complexity_rejects_twenty_thousand_stage_pipeline_before_building_chain() {
        let mut statements = Vec::with_capacity(20_001);
        statements.push(Statement::From(Source::Events));
        for _ in 0..20_000 {
            statements.push(Statement::Limit(1));
        }
        let pipeline = Pipeline { statements };
        let mut node_spans = NodeSpans {
            statements: (0..20_001)
                .map(|i| StatementNodeSpans {
                    span: Span::new(i, i + 1),
                    ..Default::default()
                })
                .collect(),
        };
        let mut options = AnalysisOptions::duckdb();
        options.policy.max_complexity = Some(10);

        let handle = std::thread::Builder::new()
            .stack_size(2 * 1024 * 1024)
            .spawn(move || {
                let mut budget = CompileBudget::unlimited();
                let err = analyze_with_node_spans_and_budget(
                    &pipeline,
                    &options,
                    "",
                    &[],
                    &node_spans,
                    None,
                    &mut budget,
                )
                .expect_err("20,000-stage pipeline must fail max_complexity");
                assert_eq!(err.diagnostics[0].code, "LQL103");
                assert!(err.diagnostics[0].message.contains("complexity"));
                assert_eq!(err.diagnostics[0].primary_span, Some(Span::new(10, 11)));
                // Also ensure node_spans drops cleanly on 2 MiB stack.
                node_spans.statements.clear();
            })
            .expect("spawn 2 MiB worker thread");
        handle.join().expect("2 MiB worker thread panicked");
    }

    #[test]
    fn analyzer_enforces_defensive_stage_and_expr_depth_ceilings() {
        let mut statements = Vec::with_capacity(501);
        statements.push(Statement::From(Source::Events));
        for _ in 0..500 {
            statements.push(Statement::Limit(1));
        }
        let wide_pipeline = Pipeline { statements };
        let options = AnalysisOptions::duckdb();
        let stage_err = analyze(&wide_pipeline, &options)
            .expect_err("programmatic 500-stage pipeline must hit defensive stage ceiling");
        assert_eq!(stage_err.diagnostics[0].code, "LQL004");

        let mut deep_expr = Expr::Literal(Literal::Bool(true));
        for _ in 0..500 {
            deep_expr = Expr::BinaryOp {
                left: Box::new(deep_expr),
                op: BinOp::Or,
                right: Box::new(Expr::Literal(Literal::Bool(false))),
            };
        }
        let deep_pipeline = Pipeline {
            statements: vec![Statement::From(Source::Events), Statement::Where(deep_expr)],
        };
        let expr_err = analyze(&deep_pipeline, &options)
            .expect_err("programmatic 500-deep Expr must hit defensive depth ceiling");
        assert_eq!(expr_err.diagnostics[0].code, "LQL004");
    }

    #[test]
    fn document_schema_columns_do_not_inject_synthetic_ts_or_raw() {
        let document = serde_json::json!({
            "schema_version": "v1",
            "sources": {
                "events": {
                    "physical": "events",
                    "fields": [
                        {"name": "timestamp", "field_type": "timestamp", "physical": {"column": "timestamp", "storage": "projection"}},
                        {"name": "level", "field_type": "string", "physical": {"column": "level", "storage": "projection"}},
                        {"name": "collector", "field_type": "string", "physical": {"column": "collector", "storage": "projection"}},
                        {"name": "environment", "field_type": "string", "physical": {"column": "environment", "storage": "projection"}}
                    ]
                }
            }
        });
        let schema = Schema::from_document(&document, "events").unwrap();
        let cols = schema_columns(&schema);
        let names: Vec<&str> = cols.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(
            names,
            vec!["collector", "environment", "level", "timestamp"]
        );
    }

    #[test]
    fn preceding_operator_matches_unary_not_uppercase_and_minus_before_trailing_tokens() {
        let cases = [
            (
                "# café\nfrom events | where not service | limit 10",
                "not",
                "not service",
            ),
            (
                "# café\nfrom events | where NOT service | limit 10",
                "not",
                "NOT service",
            ),
            (
                "# café\nfrom events | where -service = 1 | limit 10",
                "-",
                "-service",
            ),
        ];

        for (input, op, expected_slice) in cases {
            let parsed = crate::parse_spanned(input).expect("query should parse");
            let cursor = SourceSpanCursor::new(input, &parsed.token_spans);
            let service_start = input.find("service").unwrap();
            let op_span = cursor.preceding_operator(service_start, op);
            assert!(input.is_char_boundary(op_span.start));
            assert!(input.is_char_boundary(op_span.end));
            assert_eq!(
                &input[op_span.start..service_start + "service".len()],
                expected_slice
            );

            let err = analyze_with_spans(
                &parsed.pipeline,
                &AnalysisOptions::duckdb(),
                input,
                &parsed.token_spans,
                None,
            )
            .expect_err("unary operator on string column should fail type check");
            let span = err.diagnostics[0]
                .primary_span
                .expect("diagnostic should have primary span");
            assert!(input.is_char_boundary(span.start));
            assert!(input.is_char_boundary(span.end));
            assert_eq!(&input[span.start..span.end], expected_slice);
        }
    }

    #[test]
    fn preceding_operator_returns_empty_span_when_absent() {
        let input = "from events | where service = \"x\" | limit 10";
        let parsed = crate::parse_spanned(input).expect("query should parse");
        let cursor = SourceSpanCursor::new(input, &parsed.token_spans);
        let service_start = input.find("service").unwrap();
        assert_eq!(
            cursor.preceding_operator(service_start, "not"),
            Span::empty(service_start)
        );
        assert_eq!(
            cursor.preceding_operator(service_start, "-"),
            Span::empty(service_start)
        );
    }

    #[test]
    fn scan_projections_are_pruned_to_query_and_scope_columns() {
        let mut options = AnalysisOptions::duckdb();
        options.schema = Schema::loza_v1(Target::DuckDB);
        let source = "from events | where collector = \"acme\" and environment = \"prod\" | where level = \"error\" | project event_id, level";
        let parsed = crate::parse_with_node_spans(source).unwrap();
        let mut budget = CompileBudget::unlimited();
        let typed = analyze_with_node_spans_and_budget(
            &parsed.pipeline,
            &options,
            source,
            &parsed.token_spans,
            &parsed.node_spans,
            Some(1),
            &mut budget,
        )
        .unwrap();

        fn find_scan(node: &RelationNode) -> &RelationNode {
            match node {
                RelationNode::Scan { .. } => node,
                RelationNode::Filter { input, .. }
                | RelationNode::Extend { input, .. }
                | RelationNode::Project { input, .. }
                | RelationNode::Aggregate { input, .. }
                | RelationNode::Distinct { input, .. }
                | RelationNode::Sort { input, .. }
                | RelationNode::Limit { input, .. }
                | RelationNode::Offset { input, .. }
                | RelationNode::TimeSeries { input, .. } => find_scan(input),
            }
        }

        let expected_schema_cols = schema_columns(&options.schema).len();
        let RelationNode::Scan {
            columns: unopt_columns,
            physical_columns: unopt_physical,
            ..
        } = find_scan(&typed.root)
        else {
            unreachable!();
        };
        assert_eq!(unopt_columns.len(), expected_schema_cols);
        assert_eq!(unopt_physical.len(), expected_schema_cols);

        let optimized = crate::optimize::optimize(&typed);
        let RelationNode::Scan {
            columns,
            physical_columns,
            ..
        } = find_scan(&optimized.root)
        else {
            unreachable!();
        };
        let names: Vec<&str> = columns.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["collector", "environment", "event_id", "level"]);
        assert_eq!(physical_columns.len(), 4);
    }
}
