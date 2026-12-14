use crate::ast::*;
use crate::compiler::Target;
use crate::error::{Diagnostic, DiagnosticBundle, Span};
use crate::schema::{field_paths_overlap, FieldType, Schema};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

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
pub struct TypedAssignment {
    pub name: String,
    pub expr: TypedExpr,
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
        assignments: Vec<TypedAssignment>,
        columns: Vec<TypedColumn>,
    },
    Project {
        input: Box<RelationNode>,
        expressions: Vec<TypedExpr>,
        columns: Vec<TypedColumn>,
    },
    ProjectAway {
        input: Box<RelationNode>,
        excluded: Vec<String>,
        columns: Vec<TypedColumn>,
    },
    ProjectRename {
        input: Box<RelationNode>,
        renames: Vec<(String, String)>,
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
    Let {
        input: Box<RelationNode>,
        name: String,
        expr: TypedExpr,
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
            | Self::ProjectAway { columns, .. }
            | Self::ProjectRename { columns, .. }
            | Self::Aggregate { columns, .. }
            | Self::Distinct { columns, .. }
            | Self::Sort { columns, .. }
            | Self::Let { columns, .. }
            | Self::Limit { columns, .. }
            | Self::Offset { columns, .. }
            | Self::TimeSeries { columns, .. } => columns,
        }
    }
    pub(crate) fn preserves_wildcard_output(&self) -> bool {
        match self {
            Self::Project { expressions, .. } | Self::Distinct { expressions, .. } => expressions
                .iter()
                .any(|expression| expression.expr.is_wildcard()),
            Self::Filter { input, .. }
            | Self::Sort { input, .. }
            | Self::Let { input, .. }
            | Self::Limit { input, .. }
            | Self::Offset { input, .. } => input.preserves_wildcard_output(),
            Self::Extend {
                input, assignments, ..
            } => {
                assignments
                    .iter()
                    .all(|assignment| !input.columns().iter().any(|c| c.name == assignment.name))
                    && input.preserves_wildcard_output()
            }
            _ => false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TypedAggregation {
    pub function: AggFunction,
    pub args: Vec<TypedExpr>,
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
}

impl AnalysisOptions {
    pub fn duckdb() -> Self {
        Self {
            schema: Schema::default_for(Target::DuckDB),
            target: Target::DuckDB,
            policy: QueryPolicy::default(),
            language_version: "0.1".to_string(),
        }
    }
    pub fn clickhouse() -> Self {
        Self {
            schema: Schema::default_for(Target::ClickHouse),
            target: Target::ClickHouse,
            policy: QueryPolicy::default(),
            language_version: "0.1".to_string(),
        }
    }
    pub fn postgres() -> Self {
        Self {
            schema: Schema::default_for(Target::PostgreSQL),
            target: Target::PostgreSQL,
            policy: QueryPolicy::default(),
            language_version: "0.1".to_string(),
        }
    }
}

struct SourceSpanCursor<'a> {
    source: &'a str,
    token_spans: &'a [Span],
    next_token: usize,
    expression_nodes: Option<Vec<&'a ExprNodeSpans>>,
    next_expression: usize,
}

impl<'a> SourceSpanCursor<'a> {
    fn new(source: &'a str, token_spans: &'a [Span]) -> Self {
        Self {
            source,
            token_spans,
            next_token: 0,
            expression_nodes: None,
            next_expression: 0,
        }
    }

    fn from_node_spans(
        source: &'a str,
        token_spans: &'a [Span],
        statements: &'a [StatementNodeSpans],
    ) -> Self {
        fn flatten<'a>(node: &'a ExprNodeSpans, output: &mut Vec<&'a ExprNodeSpans>) {
            output.push(node);
            for child in &node.children {
                flatten(child, output);
            }
        }

        let mut expression_nodes = Vec::new();
        for statement in statements {
            for aggregation in &statement.aggregations {
                for argument in &aggregation.arguments {
                    flatten(argument, &mut expression_nodes);
                }
            }
            for root in &statement.expressions {
                flatten(root, &mut expression_nodes);
            }
        }
        Self {
            source,
            token_spans,
            next_token: 0,
            expression_nodes: Some(expression_nodes),
            next_expression: 0,
        }
    }

    fn expression(&mut self) -> Option<&'a ExprNodeSpans> {
        let nodes = self.expression_nodes.as_ref()?;
        let node = nodes.get(self.next_expression).copied();
        self.next_expression += usize::from(node.is_some());
        node
    }

    fn structural(&self) -> bool {
        self.expression_nodes.is_some()
    }
    fn peek_expression_alias(&self) -> Option<Span> {
        self.expression_nodes
            .as_ref()?
            .get(self.next_expression)
            .and_then(|node| node.alias)
    }
    fn peek_expression_span(&self) -> Option<Span> {
        self.expression_nodes
            .as_ref()?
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
}

impl<'a> From<&'a AnalysisOptions> for AnalysisContext<'a> {
    fn from(options: &'a AnalysisOptions) -> Self {
        Self {
            schema: &options.schema,
            target: options.target,
            policy: &options.policy,
            language_version: options.language_version.as_str(),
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
    analyze_internal(
        pipeline,
        AnalysisContext::from(options),
        source,
        token_spans,
        None,
        synthetic_statement_index,
    )
}

pub(crate) fn analyze_with_node_spans(
    pipeline: &Pipeline,
    options: &AnalysisOptions,
    source: &str,
    token_spans: &[Span],
    node_spans: &NodeSpans,
    synthetic_statement_index: Option<usize>,
) -> Result<TypedPipeline, DiagnosticBundle> {
    analyze_internal(
        pipeline,
        AnalysisContext::from(options),
        source,
        token_spans,
        Some(node_spans),
        synthetic_statement_index,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn analyze_with_node_spans_and_schema(
    pipeline: &Pipeline,
    schema: &Schema,
    target: Target,
    policy: &QueryPolicy,
    language_version: &str,
    source: &str,
    token_spans: &[Span],
    node_spans: &NodeSpans,
    synthetic_statement_index: Option<usize>,
) -> Result<TypedPipeline, DiagnosticBundle> {
    analyze_internal(
        pipeline,
        AnalysisContext {
            schema,
            target,
            policy,
            language_version,
        },
        source,
        token_spans,
        Some(node_spans),
        synthetic_statement_index,
    )
}

#[derive(Debug, Clone)]
struct LetBinding {
    expr: Expr,
    field_type: ValueType,
    nullable: bool,
    referenced_columns: Vec<String>,
}

fn collect_expr_columns(expr: &Expr, out: &mut Vec<String>) {
    match expr {
        Expr::Column(name) => {
            if !out.contains(name) {
                out.push(name.clone());
            }
        }
        Expr::Alias { expr, .. } | Expr::UnaryOp { expr, .. } => collect_expr_columns(expr, out),
        Expr::BinaryOp { left, right, .. } => {
            collect_expr_columns(left, out);
            collect_expr_columns(right, out);
        }
        Expr::Function { args, .. } => {
            for arg in args {
                collect_expr_columns(arg, out);
            }
        }
        Expr::InList { expr, values, .. } => {
            collect_expr_columns(expr, out);
            for value in values {
                collect_expr_columns(value, out);
            }
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            collect_expr_columns(expr, out);
            collect_expr_columns(low, out);
            collect_expr_columns(high, out);
        }
        Expr::Parameter(_) | Expr::Literal(_) | Expr::Wildcard => {}
    }
}

fn expr_references_ident(expr: &Expr, target: &str) -> bool {
    match expr {
        Expr::Column(name) => name == target,
        Expr::Alias { expr, .. } | Expr::UnaryOp { expr, .. } => {
            expr_references_ident(expr, target)
        }
        Expr::BinaryOp { left, right, .. } => {
            expr_references_ident(left, target) || expr_references_ident(right, target)
        }
        Expr::Function { args, .. } => args.iter().any(|arg| expr_references_ident(arg, target)),
        Expr::InList { expr, values, .. } => {
            expr_references_ident(expr, target)
                || values.iter().any(|v| expr_references_ident(v, target))
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            expr_references_ident(expr, target)
                || expr_references_ident(low, target)
                || expr_references_ident(high, target)
        }
        Expr::Parameter(_) | Expr::Literal(_) | Expr::Wildcard => false,
    }
}

fn analyze_internal(
    pipeline: &Pipeline,
    options: AnalysisContext<'_>,
    source: &str,
    token_spans: &[Span],
    node_spans: Option<&NodeSpans>,
    synthetic_statement_index: Option<usize>,
) -> Result<TypedPipeline, DiagnosticBundle> {
    let mut source_spans = node_spans.map_or_else(
        || SourceSpanCursor::new(source, token_spans),
        |nodes| SourceSpanCursor::from_node_spans(source, token_spans, &nodes.statements),
    );
    let mut source_policy_spans = node_spans.map_or_else(
        || SourceSpanCursor::new(source, token_spans),
        |nodes| SourceSpanCursor::from_node_spans(source, token_spans, &nodes.statements),
    );
    let mut let_bindings: HashMap<String, LetBinding> = HashMap::new();
    let mut derived_fields = HashSet::new();
    let mut leading_lets: Vec<(String, TypedExpr)> = Vec::new();
    let mut from_index = 0usize;
    while let Some(Statement::Let { name, expr }) = pipeline.statements.get(from_index) {
        validate_policy_fields(
            &pipeline.statements[from_index],
            &derived_fields,
            &let_bindings,
            options.policy,
            options.schema,
            &mut source_policy_spans,
        )?;
        let name_span = if source_spans.structural() {
            source_spans
                .peek_expression_alias()
                .or_else(|| source_spans.peek_expression_span())
                .unwrap_or_else(|| Span::empty(0))
        } else {
            source_spans.identifier(name)
        };
        if let_bindings.contains_key(name) {
            return Err(type_error_at(
                &format!("duplicate let binding '{name}'"),
                name_span,
            ));
        }
        if expr_references_ident(expr, name) {
            return Err(type_error_at(
                &format!("cyclic reference in let binding '{name}'"),
                name_span,
            ));
        }
        let typed = type_expr(expr, &[], &let_bindings, options.target, &mut source_spans)?;
        let mut referenced_columns = Vec::new();
        collect_expr_columns(&typed.expr, &mut referenced_columns);
        let_bindings.insert(
            name.clone(),
            LetBinding {
                expr: typed.expr.clone(),
                field_type: typed.field_type.clone(),
                nullable: typed.nullable,
                referenced_columns,
            },
        );
        leading_lets.push((name.clone(), typed));
        from_index += 1;
    }

    let from_statement_span = node_spans
        .and_then(|nodes| nodes.statements.get(from_index))
        .map_or_else(|| Span::empty(0), |statement| statement.span);
    let Some(Statement::From(source_kind)) = pipeline.statements.get(from_index) else {
        return Err(DiagnosticBundle::one(Diagnostic::error(
            "LQL100",
            "query must start with a source",
            Some(from_statement_span),
        )));
    };
    let source_name = match source_kind {
        Source::Events => "events",
        Source::Traces => "traces",
        Source::Incidents => "incidents",
        Source::Table(name) => name.as_str(),
    };
    let source_span = node_spans
        .and_then(|nodes| nodes.statements.get(from_index))
        .and_then(|statement| statement.source)
        .unwrap_or(from_statement_span);
    if !options
        .policy
        .allowed_sources
        .iter()
        .any(|allowed| allowed == source_name)
        || options.schema.source != source_name
    {
        return Err(DiagnosticBundle::one(Diagnostic::error(
            "LQL110",
            format!("source '{source_name}' is not declared or allowed"),
            Some(source_span),
        )));
    }
    if let Some(max_complexity) = options.policy.max_complexity {
        if pipeline.statements.len() > max_complexity {
            return Err(type_error_at(
                "query complexity exceeds policy limit",
                node_spans
                    .and_then(|nodes| nodes.statements.get(max_complexity))
                    .map_or_else(|| Span::empty(0), |statement| statement.span),
            ));
        }
    }
    let mut source_spans = node_spans.map_or_else(
        || SourceSpanCursor::new(source, token_spans),
        |nodes| SourceSpanCursor::from_node_spans(source, token_spans, &nodes.statements),
    );
    let mut source_policy_spans = node_spans.map_or_else(
        || SourceSpanCursor::new(source, token_spans),
        |nodes| SourceSpanCursor::from_node_spans(source, token_spans, &nodes.statements),
    );
    let all_columns = schema_columns(options.schema);
    let restricted = has_field_restriction(options.policy, options.schema);
    let permitted_columns = if restricted {
        all_columns
            .iter()
            .filter(|column| is_scan_column_allowed(&column.name, options.policy, options.schema))
            .cloned()
            .collect::<Vec<_>>()
    } else {
        all_columns.clone()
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
                is_scan_column_allowed(&column.name, options.policy, options.schema)
                    || synthetic_columns.contains(&column.name)
            })
            .collect::<Vec<_>>()
    } else {
        all_columns
    };
    let physical_columns = columns
        .iter()
        .filter_map(|column| {
            let physical = options.schema.physical_column(&column.name)?;
            let storage = options.schema.physical_storage(&column.name)?;
            Some(PhysicalColumn {
                logical: column.name.clone(),
                physical: physical.to_string(),
                storage: storage.to_string(),
                expression: (storage == "raw").then(|| {
                    options
                        .schema
                        .qualified_column_expr(&column.name, options.target)
                }),
            })
        })
        .collect();
    let mut root = RelationNode::Scan {
        source: options.schema.table.clone(),
        columns: columns.clone(),
        physical_columns,
        filtered: restricted,
    };
    for (name, expr) in leading_lets {
        root = RelationNode::Let {
            input: Box::new(root),
            name,
            expr,
            columns: columns.clone(),
        };
    }
    for (statement_index, statement) in pipeline.statements.iter().enumerate().skip(from_index + 1)
    {
        let mut synthetic_spans = if node_spans.is_some() {
            SourceSpanCursor::from_node_spans("", &[], &[])
        } else {
            SourceSpanCursor::new("", &[])
        };
        let mut synthetic_policy_spans = if node_spans.is_some() {
            SourceSpanCursor::from_node_spans("", &[], &[])
        } else {
            SourceSpanCursor::new("", &[])
        };
        let is_synthetic = Some(statement_index) == synthetic_statement_index;
        let (spans, policy_spans) = if is_synthetic {
            (&mut synthetic_spans, &mut synthetic_policy_spans)
        } else {
            (&mut source_spans, &mut source_policy_spans)
        };
        if !is_synthetic {
            validate_policy_fields(
                statement,
                &derived_fields,
                &let_bindings,
                options.policy,
                options.schema,
                policy_spans,
            )?;
        }
        root = match statement {
            Statement::Where(expr) => {
                let typed = type_expr(expr, &columns, &let_bindings, options.target, spans)?;
                if typed.field_type != ValueType::Bool {
                    return Err(type_error_at("where predicate must be bool", typed.span));
                }
                RelationNode::Filter {
                    input: Box::new(root),
                    predicate: typed,
                    columns: columns.clone(),
                }
            }
            Statement::Let { name, expr } => {
                let name_span = if spans.structural() {
                    spans
                        .peek_expression_alias()
                        .or_else(|| spans.peek_expression_span())
                        .unwrap_or_else(|| Span::empty(0))
                } else {
                    spans.identifier(name)
                };
                if let_bindings.contains_key(name) {
                    return Err(type_error_at(
                        &format!("duplicate let binding '{name}'"),
                        name_span,
                    ));
                }
                if expr_references_ident(expr, name) {
                    return Err(type_error_at(
                        &format!("cyclic reference in let binding '{name}'"),
                        name_span,
                    ));
                }
                let typed = type_expr(expr, &columns, &let_bindings, options.target, spans)?;
                let mut referenced_columns = Vec::new();
                collect_expr_columns(&typed.expr, &mut referenced_columns);
                let_bindings.insert(
                    name.clone(),
                    LetBinding {
                        expr: typed.expr.clone(),
                        field_type: typed.field_type.clone(),
                        nullable: typed.nullable,
                        referenced_columns,
                    },
                );
                RelationNode::Let {
                    input: Box::new(root),
                    name: name.clone(),
                    expr: typed,
                    columns: columns.clone(),
                }
            }
            Statement::Extend { assignments } => {
                let is_multi = assignments.len() > 1;
                let mut seen_aliases = HashSet::new();
                let mut typed_assignments = Vec::with_capacity(assignments.len());
                let input_columns = columns.clone();
                for assignment in assignments {
                    let name_span = if spans.structural() {
                        spans
                            .peek_expression_alias()
                            .or_else(|| spans.peek_expression_span())
                            .unwrap_or_else(|| Span::empty(0))
                    } else {
                        spans.identifier(&assignment.name)
                    };
                    if !seen_aliases.insert(assignment.name.clone()) {
                        return Err(type_error_at(
                            &format!("duplicate alias '{}' in extend", assignment.name),
                            name_span,
                        ));
                    }
                    if is_multi
                        && input_columns
                            .iter()
                            .any(|column| column.name == assignment.name)
                    {
                        return Err(type_error_at(
                            &format!(
                                "alias '{}' shadows an existing column in multi-assignment extend",
                                assignment.name
                            ),
                            name_span,
                        ));
                    }
                    let can_pass_wildcard = !input_columns
                        .iter()
                        .any(|column| column.name == assignment.name)
                        && root.preserves_wildcard_output();
                    if let Some(duplicate) = duplicate_column_name(&input_columns) {
                        if !can_pass_wildcard {
                            return Err(type_error_at(
                                &format!(
                                    "EXTEND cannot safely reproject duplicate output column '{duplicate}'; disambiguate the projection first"
                                ),
                                name_span,
                            ));
                        }
                    }
                    let typed = type_expr(
                        &assignment.expr,
                        &input_columns,
                        &let_bindings,
                        options.target,
                        spans,
                    )?;
                    typed_assignments.push(TypedAssignment {
                        name: assignment.name.clone(),
                        expr: typed,
                    });
                }
                for assignment in &typed_assignments {
                    columns.retain(|c| c.name != assignment.name);
                    columns.push(TypedColumn {
                        name: assignment.name.clone(),
                        field_type: assignment.expr.field_type.clone(),
                        nullable: assignment.expr.nullable,
                        origin: "extend".to_string(),
                    });
                }
                RelationNode::Extend {
                    input: Box::new(root),
                    assignments: typed_assignments,
                    columns: columns.clone(),
                }
            }
            Statement::Project(exprs) => {
                let typed = exprs
                    .iter()
                    .map(|expr| type_expr(expr, &columns, &let_bindings, options.target, spans))
                    .collect::<Result<Vec<_>, _>>()?;
                let projected = projection_columns(&typed, &columns, "project");
                columns = projected.clone();
                RelationNode::Project {
                    input: Box::new(root),
                    expressions: typed,
                    columns: projected,
                }
            }
            Statement::ProjectAway(excluded) => {
                let mut seen = HashSet::new();
                for name in excluded {
                    let span = if spans.structural() {
                        spans
                            .expression()
                            .map_or_else(|| Span::empty(0), |node| node.name.unwrap_or(node.span))
                    } else {
                        spans.identifier(name)
                    };
                    if !seen.insert(name.as_str()) {
                        return Err(type_error_at(
                            &format!("duplicate column '{name}' in project-away"),
                            span,
                        ));
                    }
                    if !columns.iter().any(|column| column.name == *name) {
                        return Err(DiagnosticBundle::one(Diagnostic::error(
                            "LQL102",
                            format!("unknown field '{name}' in project-away"),
                            Some(span),
                        )));
                    }
                }
                let remaining: Vec<TypedColumn> = columns
                    .iter()
                    .filter(|column| !seen.contains(column.name.as_str()))
                    .cloned()
                    .collect();
                let statement_span = node_spans
                    .and_then(|nodes| nodes.statements.get(statement_index))
                    .map_or_else(|| Span::empty(0), |statement| statement.span);
                if remaining.is_empty() {
                    return Err(type_error_at(
                        "project-away cannot remove all columns",
                        statement_span,
                    ));
                }
                if !options.policy.sensitive_fields.is_empty()
                    || !options.policy.allowed_fields.is_empty()
                {
                    for column in &remaining {
                        if derived_fields.contains(&column.name) {
                            continue;
                        }
                        if options
                            .policy
                            .sensitive_fields
                            .iter()
                            .any(|field| field == &column.name)
                        {
                            return Err(DiagnosticBundle::one(Diagnostic::error(
                                "LQL120",
                                format!(
                                    "field '{}' is sensitive and unavailable after project-away",
                                    column.name
                                ),
                                Some(statement_span),
                            )));
                        }
                        if !options.policy.allowed_fields.is_empty()
                            && !options.policy.allowed_fields.iter().any(|field| {
                                column.name == *field
                                    || column.name.starts_with(&format!("{field}."))
                            })
                        {
                            return Err(DiagnosticBundle::one(Diagnostic::error(
                                "LQL121",
                                format!(
                                    "field '{}' is not allowed by policy after project-away",
                                    column.name
                                ),
                                Some(statement_span),
                            )));
                        }
                    }
                }
                columns = remaining.clone();
                RelationNode::ProjectAway {
                    input: Box::new(root),
                    excluded: excluded.clone(),
                    columns: remaining,
                }
            }
            Statement::ProjectRename(renames) => {
                let mut seen_sources = HashSet::new();
                let mut seen_targets = HashSet::new();
                let mut rename_pairs = Vec::with_capacity(renames.len());
                for rename in renames {
                    let (new_span, old_span) = if spans.structural() {
                        let node = spans.expression();
                        (
                            node.and_then(|n| n.alias)
                                .unwrap_or_else(|| node.map_or(Span::empty(0), |n| n.span)),
                            node.and_then(|n| n.name)
                                .unwrap_or_else(|| node.map_or(Span::empty(0), |n| n.span)),
                        )
                    } else {
                        let new_span = spans.identifier(&rename.new_name);
                        let old_span = spans.identifier(&rename.old_name);
                        (new_span, old_span)
                    };
                    if !columns.iter().any(|column| column.name == rename.old_name) {
                        return Err(DiagnosticBundle::one(Diagnostic::error(
                            "LQL102",
                            format!("unknown field '{}' in project-rename", rename.old_name),
                            Some(old_span),
                        )));
                    }
                    if !seen_sources.insert(rename.old_name.as_str()) {
                        return Err(type_error_at(
                            &format!(
                                "duplicate source column '{}' in project-rename",
                                rename.old_name
                            ),
                            old_span,
                        ));
                    }
                    if !seen_targets.insert(rename.new_name.as_str()) {
                        return Err(type_error_at(
                            &format!("duplicate column '{}' in project-rename", rename.new_name),
                            new_span,
                        ));
                    }
                    rename_pairs.push((rename.new_name.clone(), rename.old_name.clone()));
                }
                // Check collision between new names and untouched existing columns
                for (new_name, old_name) in &rename_pairs {
                    if new_name != old_name
                        && columns.iter().any(|column| {
                            column.name == *new_name && !seen_sources.contains(column.name.as_str())
                        })
                    {
                        let statement_span = node_spans
                            .and_then(|nodes| nodes.statements.get(statement_index))
                            .map_or_else(|| Span::empty(0), |statement| statement.span);
                        return Err(type_error_at(
                            &format!("column '{}' already exists in project-rename", new_name),
                            statement_span,
                        ));
                    }
                }
                let rename_map: HashMap<&str, &str> = rename_pairs
                    .iter()
                    .map(|(new_name, old_name)| (old_name.as_str(), new_name.as_str()))
                    .collect();
                let updated: Vec<TypedColumn> = columns
                    .iter()
                    .map(|column| {
                        if let Some(new_name) = rename_map.get(column.name.as_str()) {
                            TypedColumn {
                                name: (*new_name).to_string(),
                                field_type: column.field_type.clone(),
                                nullable: column.nullable,
                                origin: "project-rename".to_string(),
                            }
                        } else {
                            column.clone()
                        }
                    })
                    .collect();
                columns = updated.clone();
                RelationNode::ProjectRename {
                    input: Box::new(root),
                    renames: rename_pairs,
                    columns: updated,
                }
            }
            Statement::Distinct(exprs) => {
                let typed = exprs
                    .iter()
                    .map(|e| type_expr(e, &columns, &let_bindings, options.target, spans))
                    .collect::<Result<Vec<_>, _>>()?;
                let output = projection_columns(&typed, &columns, "distinct");
                columns = output.clone();
                RelationNode::Distinct {
                    input: Box::new(root),
                    expressions: typed,
                    columns: output,
                }
            }
            Statement::Summarize { aggregations, by } => {
                let typed_args_list = aggregations
                    .iter()
                    .map(|aggregation| {
                        aggregation
                            .args
                            .iter()
                            .map(|expr| {
                                type_expr(expr, &columns, &let_bindings, options.target, spans)
                            })
                            .collect::<Result<Vec<_>, _>>()
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                let groups = by
                    .iter()
                    .map(|e| type_expr(e, &columns, &let_bindings, options.target, spans))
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
                for (aggregate_index, (agg, typed_args)) in
                    aggregations.iter().zip(typed_args_list).enumerate()
                {
                    let aggregate_spans = node_spans
                        .and_then(|nodes| nodes.statements.get(statement_index))
                        .and_then(|statement| statement.aggregations.get(aggregate_index));
                    let fn_span =
                        aggregate_spans.map_or_else(|| Span::empty(0), |spans| spans.function);
                    let (resolved_function, ty, nullable) = validate_and_type_aggregate(
                        &agg.function,
                        &typed_args,
                        options.target,
                        fn_span,
                    )?;
                    let alias = agg
                        .alias
                        .clone()
                        .unwrap_or_else(|| aggregate_name(&resolved_function, &typed_args));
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
                        function: resolved_function,
                        args: typed_args,
                        alias,
                        field_type: ty,
                        nullable,
                        span: aggregate_spans.map_or_else(|| Span::empty(0), |spans| spans.span),
                    });
                }
                columns = output.clone();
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
                let typed = type_expr(field, &columns, &let_bindings, options.target, spans)?;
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
                        type_expr(field, &columns, &let_bindings, options.target, spans)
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
                        type_expr(e, &columns, &let_bindings, options.target, spans)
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
            root = RelationNode::Project {
                input: Box::new(root),
                expressions,
                columns: columns.clone(),
            };
        }
        match statement {
            Statement::Extend { assignments } => {
                for assignment in assignments {
                    derived_fields.insert(assignment.name.clone());
                }
            }
            Statement::ProjectRename(renames) => {
                for rename in renames {
                    derived_fields.insert(rename.new_name.clone());
                }
            }
            Statement::Project(_)
            | Statement::Distinct(_)
            | Statement::Summarize { .. }
            | Statement::Timeseries { .. } => {
                derived_fields = columns.iter().map(|column| column.name.clone()).collect();
            }
            Statement::Where(_)
            | Statement::ProjectAway(_)
            | Statement::Let { .. }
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
    if let Some(max_rows) = options.policy.max_result_rows {
        root = RelationNode::Limit {
            input: Box::new(root),
            count: max_rows,
            columns: columns.clone(),
        };
    }
    Ok(TypedPipeline {
        output_schema: columns,
        root,
        language_version: options.language_version.to_string(),
        target: options.target,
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
    derived_fields: &HashSet<String>,
    let_bindings: &HashMap<String, LetBinding>,
    policy: &QueryPolicy,
    schema: &Schema,
    spans: &mut SourceSpanCursor<'_>,
) -> Result<(), DiagnosticBundle> {
    match statement {
        Statement::ProjectAway(excluded) => {
            // Advance policy span cursor in lockstep with parsed column spans.
            for name in excluded {
                let _ = spans.expression().or_else(|| {
                    let _ = spans.identifier(name);
                    None
                });
            }
            return Ok(());
        }
        Statement::ProjectRename(renames) => {
            for rename in renames {
                let node = spans.expression();
                let span = node.map_or_else(
                    || spans.identifier(&rename.old_name),
                    |node| node.name.unwrap_or(node.span),
                );
                if derived_fields.contains(&rename.old_name) {
                    continue;
                }
                let has_sensitivity_restriction =
                    !policy.sensitive_fields.is_empty() || schema.has_sensitive_fields();
                if is_field_sensitive(&rename.old_name, policy, schema)
                    || (has_sensitivity_restriction && is_raw_column(&rename.old_name, schema))
                {
                    return Err(DiagnosticBundle::one(Diagnostic::error(
                        "LQL120",
                        format!("field '{}' is sensitive and unavailable", rename.old_name),
                        Some(span),
                    )));
                }
                if !policy.allowed_fields.is_empty()
                    && (is_raw_column(&rename.old_name, schema)
                        || !is_field_allowlisted(&rename.old_name, &policy.allowed_fields))
                {
                    return Err(DiagnosticBundle::one(Diagnostic::error(
                        "LQL121",
                        format!("field '{}' is not allowed by policy", rename.old_name),
                        Some(span),
                    )));
                }
            }
            return Ok(());
        }
        _ => {}
    }
    let expressions: Vec<&Expr> = match statement {
        Statement::Where(expr) | Statement::Sort { field: expr, .. } => vec![expr],
        Statement::SortBy { keys } => keys.iter().map(|(expr, _, _)| expr).collect(),
        Statement::Summarize { aggregations, by } => aggregations
            .iter()
            .flat_map(|aggregation| aggregation.args.iter())
            .chain(by.iter())
            .collect(),
        Statement::Distinct(exprs) | Statement::Project(exprs) => exprs.iter().collect(),
        Statement::Extend { assignments } => assignments.iter().map(|a| &a.expr).collect(),
        Statement::Let { expr, .. } => vec![expr],
        Statement::Top { by, .. } => by.iter().collect(),
        Statement::From(_)
        | Statement::ProjectAway(_)
        | Statement::ProjectRename(_)
        | Statement::Limit(_)
        | Statement::Offset(_)
        | Statement::Timeseries { .. } => Vec::new(),
    };
    for expression in expressions {
        validate_policy_expr(
            expression,
            policy,
            schema,
            derived_fields,
            let_bindings,
            spans,
        )?;
    }
    Ok(())
}

fn validate_policy_expr(
    expression: &Expr,
    policy: &QueryPolicy,
    schema: &Schema,
    derived_fields: &HashSet<String>,
    let_bindings: &HashMap<String, LetBinding>,
    spans: &mut SourceSpanCursor<'_>,
) -> Result<(), DiagnosticBundle> {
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
        if derived_fields.contains(name) || let_bindings.contains_key(name) {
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
    match expression {
        Expr::Alias { name, expr } => {
            if node.is_none() {
                let _ = spans.identifier(name);
            }
            validate_policy_expr(expr, policy, schema, derived_fields, let_bindings, spans)?
        }
        Expr::UnaryOp { expr, .. } => {
            validate_policy_expr(expr, policy, schema, derived_fields, let_bindings, spans)?
        }
        Expr::BinaryOp { left, right, .. } => {
            validate_policy_expr(left, policy, schema, derived_fields, let_bindings, spans)?;
            validate_policy_expr(right, policy, schema, derived_fields, let_bindings, spans)?;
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
                    let_bindings,
                    spans,
                )?;
            }
        }
        Expr::InList { expr, values, .. } => {
            validate_policy_expr(expr, policy, schema, derived_fields, let_bindings, spans)?;
            for value in values {
                validate_policy_expr(value, policy, schema, derived_fields, let_bindings, spans)?;
            }
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            validate_policy_expr(expr, policy, schema, derived_fields, let_bindings, spans)?;
            validate_policy_expr(low, policy, schema, derived_fields, let_bindings, spans)?;
            validate_policy_expr(high, policy, schema, derived_fields, let_bindings, spans)?;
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
fn numeric_binary_type(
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

fn type_expr(
    expr: &Expr,
    columns: &[TypedColumn],
    let_bindings: &HashMap<String, LetBinding>,
    target: Target,
    spans: &mut SourceSpanCursor<'_>,
) -> Result<TypedExpr, DiagnosticBundle> {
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
            let mut typed = type_expr(expr, columns, let_bindings, target, spans)?;
            typed.expr = Expr::Alias {
                name: name.clone(),
                expr: Box::new(typed.expr),
            };
            typed.span = span;
            typed.symbol = Some(name.clone());
            Ok(typed)
        }
        Expr::Column(name) => {
            let mut matching_columns = columns.iter().filter(|column| column.name == *name);
            if let Some(column) = matching_columns.next() {
                if matching_columns.next().is_some() {
                    return fail(format!(
                        "ambiguous field '{name}' appears more than once in the current projection"
                    ));
                }
                return Ok(TypedExpr {
                    expr: expr.clone(),
                    field_type: column.field_type.clone(),
                    nullable: column.nullable,
                    symbol: Some(column.name.clone()),
                    span,
                });
            }
            if let Some(binding) = let_bindings.get(name) {
                for referenced in &binding.referenced_columns {
                    let is_attrs = referenced.split('.').next() == Some("attrs");
                    if !is_attrs && !columns.iter().any(|column| column.name == *referenced) {
                        return fail(format!(
                            "let binding '{name}' references field '{referenced}' which is not available in the current stage"
                        ));
                    }
                }
                return Ok(TypedExpr {
                    expr: binding.expr.clone(),
                    field_type: binding.field_type.clone(),
                    nullable: binding.nullable,
                    symbol: Some(name.clone()),
                    span,
                });
            }
            if let Some(root) = name.split('.').next() {
                if root == "attrs" && columns.iter().any(|column| column.name == "attrs") {
                    return Ok(TypedExpr {
                        expr: expr.clone(),
                        field_type: ValueType::Dynamic,
                        nullable: true,
                        symbol: Some(name.clone()),
                        span,
                    });
                }
            }
            fail(format!(
                "unknown field '{}'; fields are resolved only from the current stage",
                name
            ))
        }
        Expr::Parameter(_) => Ok(TypedExpr {
            expr: expr.clone(),
            field_type: ValueType::Dynamic,
            nullable: true,
            symbol: None,
            span,
        }),
        Expr::Literal(lit) => {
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
            Ok(TypedExpr {
                expr: expr.clone(),
                field_type: ty,
                nullable: matches!(lit, Literal::Null),
                symbol: None,
                span,
            })
        }
        Expr::Wildcard => Ok(TypedExpr {
            expr: expr.clone(),
            field_type: ValueType::Unknown,
            nullable: true,
            symbol: Some("*".to_string()),
            span,
        }),
        Expr::UnaryOp {
            op,
            expr: inner_expr,
        } => {
            let inner = type_expr(inner_expr, columns, let_bindings, target, spans)?;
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
            Ok(TypedExpr {
                expr: Expr::UnaryOp {
                    op: *op,
                    expr: Box::new(inner.expr),
                },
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
            let l = type_expr(left, columns, let_bindings, target, spans)?;
            let r = type_expr(right, columns, let_bindings, target, spans)?;
            if !spans.structural() {
                span = Span::new(l.span.start, r.span.end);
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
                BinOp::Gt | BinOp::Lt | BinOp::Gte | BinOp::Lte
                    if l.field_type == ValueType::Dynamic || r.field_type == ValueType::Dynamic =>
                {
                    return Err(type_error_at(
                        "dynamic values must be explicitly cast before ordering comparison",
                        span,
                    ));
                }
                BinOp::And
                | BinOp::Or
                | BinOp::Eq
                | BinOp::Neq
                | BinOp::Gt
                | BinOp::Lt
                | BinOp::Gte
                | BinOp::Lte
                | BinOp::Like
                | BinOp::NotLike
                | BinOp::Contains
                | BinOp::Has
                | BinOp::StartsWith
                | BinOp::EndsWith
                | BinOp::Matches
                | BinOp::NotMatches => ValueType::Bool,
            };
            Ok(TypedExpr {
                expr: Expr::BinaryOp {
                    left: Box::new(l.expr),
                    op: *op,
                    right: Box::new(r.expr),
                },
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
            let left = type_expr(value, columns, let_bindings, target, spans)?;
            let mut end = left.span.end;
            let mut typed_values = Vec::with_capacity(values.len());
            for item in values {
                let typed_item = type_expr(item, columns, let_bindings, target, spans)?;
                end = typed_item.span.end;
                typed_values.push(typed_item.expr);
            }
            if !spans.structural() {
                span = Span::new(left.span.start, end);
            }
            Ok(TypedExpr {
                expr: Expr::InList {
                    expr: Box::new(left.expr),
                    values: typed_values,
                    negated: *negated,
                },
                field_type: ValueType::Bool,
                nullable: left.nullable,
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
            let left = type_expr(value, columns, let_bindings, target, spans)?;
            let low = type_expr(low, columns, let_bindings, target, spans)?;
            let high = type_expr(high, columns, let_bindings, target, spans)?;
            if !spans.structural() {
                span = Span::new(left.span.start, high.span.end);
            }
            if left.field_type == ValueType::Dynamic
                || low.field_type == ValueType::Dynamic
                || high.field_type == ValueType::Dynamic
            {
                return Err(type_error_at(
                    "dynamic values must be explicitly cast before between comparison",
                    span,
                ));
            }
            Ok(TypedExpr {
                expr: Expr::Between {
                    expr: Box::new(left.expr),
                    low: Box::new(low.expr),
                    high: Box::new(high.expr),
                    negated: *negated,
                },
                field_type: ValueType::Bool,
                nullable: left.nullable,
                symbol: None,
                span,
            })
        }
        Expr::Function { name, args } => {
            let lower = name.to_ascii_lowercase();
            let fn_span = node.and_then(|node| node.name).unwrap_or(span);
            let Some(signature) = crate::functions::function_signature(&lower) else {
                return Err(DiagnosticBundle::one(Diagnostic::error(
                    "LQL101",
                    format!("unknown function '{}'", name),
                    Some(fn_span),
                )));
            };
            if !signature.targets.supports(target) {
                return Err(DiagnosticBundle::one(Diagnostic::error(
                    "LQL202",
                    format!(
                        "function '{}' is not supported on target '{}'",
                        signature.name,
                        target.canonical_name()
                    ),
                    Some(fn_span),
                )));
            }
            if !signature.arity.accepts(args.len()) {
                return Err(DiagnosticBundle::one(Diagnostic::error(
                    "LQL104",
                    format!("invalid argument count for {}()", name),
                    Some(fn_span),
                )));
            }
            let typed_args = args
                .iter()
                .map(|a| type_expr(a, columns, let_bindings, target, spans))
                .collect::<Result<Vec<_>, _>>()?;
            if !spans.structural() {
                if let Some(last_argument) = typed_args.last() {
                    span.end = last_argument.span.end;
                }
                if let Some(close_paren) = spans.closing_paren() {
                    span.end = close_paren.end;
                }
            }
            for (index, typed_arg) in typed_args.iter().enumerate() {
                if let Some(&expected) = signature.args.get(index) {
                    validate_arg_type(signature.name, index, expected, typed_arg)?;
                }
            }
            let ty = match &signature.returns {
                crate::functions::ReturnType::Fixed(value_type) => value_type.clone(),
                crate::functions::ReturnType::Arg(index) => typed_args
                    .get(*index)
                    .map(|a| a.field_type.clone())
                    .unwrap_or(ValueType::Unknown),
            };
            let nullable = match signature.nullability {
                crate::functions::Nullability::Never => false,
                crate::functions::Nullability::Always => true,
                crate::functions::Nullability::IfAnyArgNullable => {
                    typed_args.iter().any(|a| a.nullable)
                }
            };
            Ok(TypedExpr {
                expr: Expr::Function {
                    name: name.clone(),
                    args: typed_args.into_iter().map(|a| a.expr).collect(),
                },
                field_type: ty,
                nullable,
                symbol: None,
                span,
            })
        }
    }
}

fn validate_arg_type(
    func_name: &str,
    index: usize,
    expected: crate::functions::ArgType,
    arg: &TypedExpr,
) -> Result<(), DiagnosticBundle> {
    use crate::functions::ArgType;
    match expected {
        ArgType::DatePartLiteral => match &arg.expr {
            Expr::Literal(Literal::String(part)) if crate::functions::is_valid_date_part(part) => {
                Ok(())
            }
            _ => Err(type_error_at(
                &format!(
                    "{func_name}() argument {} requires {}",
                    index + 1,
                    expected.description()
                ),
                arg.span,
            )),
        },
        ArgType::PercentileLiteral => {
            let value = match &arg.expr {
                Expr::Literal(Literal::Float(v)) => Some(*v),
                Expr::Literal(Literal::Integer(v)) => Some(*v as f64),
                _ => None,
            };
            match value {
                Some(v) if v.is_finite() && (0.0..=100.0).contains(&v) => Ok(()),
                _ => Err(type_error_at(
                    "percentile() requires a numeric percentile between 0 and 100",
                    arg.span,
                )),
            }
        }
        ArgType::PositiveIntLiteral => match &arg.expr {
            Expr::Literal(Literal::Integer(n)) if *n > 0 => Ok(()),
            _ => Err(type_error_at(
                &format!(
                    "{func_name}() argument {} requires {}",
                    index + 1,
                    expected.description()
                ),
                arg.span,
            )),
        },
        _ => {
            if expected.accepts_value_type(&arg.field_type) {
                Ok(())
            } else {
                Err(type_error_at(
                    &format!(
                        "{func_name}() argument {} requires {}",
                        index + 1,
                        expected.description()
                    ),
                    arg.span,
                ))
            }
        }
    }
}

fn type_error_at(message: &str, span: Span) -> DiagnosticBundle {
    DiagnosticBundle::one(Diagnostic::error("LQL103", message, Some(span)))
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
fn aggregate_name(func: &AggFunction, args: &[TypedExpr]) -> String {
    let argument = args
        .first()
        .map(|a| expression_name(&a.expr))
        .unwrap_or_else(|| "aggregate".to_string());
    match func {
        AggFunction::Count => "count".to_string(),
        AggFunction::CountIf => "countif".to_string(),
        AggFunction::Sum => "sum".to_string(),
        AggFunction::SumIf => format!("sumif_{argument}"),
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
        AggFunction::ArgMin => format!("arg_min_{argument}"),
        AggFunction::ArgMax => format!("arg_max_{argument}"),
        AggFunction::First => format!("first_{argument}"),
        AggFunction::Last => format!("last_{argument}"),
        AggFunction::Histogram => format!("histogram_{argument}"),
        AggFunction::Unknown(name) => name.clone(),
    }
}

fn validate_and_type_aggregate(
    func: &AggFunction,
    args: &[TypedExpr],
    target: Target,
    fn_span: Span,
) -> Result<(AggFunction, ValueType, bool), DiagnosticBundle> {
    if let AggFunction::Unknown(name) = func {
        return Err(DiagnosticBundle::one(Diagnostic::error(
            "LQL101",
            format!("unknown aggregate function '{name}'"),
            Some(fn_span),
        )));
    }
    let signature = crate::functions::aggregate_signature_by_function(func)
        .expect("known aggregate function must exist in AGGREGATE_CATALOG");
    if !signature.targets.supports(target) {
        return Err(DiagnosticBundle::one(Diagnostic::error(
            "LQL202",
            format!(
                "aggregate '{}' is not supported on target '{}'",
                signature.name,
                target.canonical_name()
            ),
            Some(fn_span),
        )));
    }
    if !signature.arity.accepts(args.len()) {
        return Err(DiagnosticBundle::one(Diagnostic::error(
            "LQL104",
            format!(
                "invalid argument count for {}(): received {}",
                signature.name,
                args.len()
            ),
            Some(fn_span),
        )));
    }
    for (index, typed_arg) in args.iter().enumerate() {
        if let Some(&expected) = signature.args.get(index) {
            validate_arg_type(signature.name, index, expected, typed_arg)?;
        }
    }
    let resolved_func = match func {
        AggFunction::Percentile(_) => {
            let pct = match args.get(1).map(|arg| &arg.expr) {
                Some(Expr::Literal(Literal::Float(v))) => *v,
                Some(Expr::Literal(Literal::Integer(v))) => *v as f64,
                _ => f64::NAN,
            };
            AggFunction::Percentile(pct)
        }
        other => other.clone(),
    };
    let ty = match &signature.returns {
        crate::functions::AggregateReturnType::Fixed(value_type) => value_type.clone(),
        crate::functions::AggregateReturnType::Arg(index) => args
            .get(*index)
            .map(|arg| arg.field_type.clone())
            .unwrap_or(ValueType::Unknown),
        crate::functions::AggregateReturnType::AvgNumeric => {
            let input_ty = args
                .first()
                .map(|arg| &arg.field_type)
                .unwrap_or(&ValueType::Float);
            if target == Target::PostgreSQL
                && matches!(input_ty, ValueType::Int | ValueType::Decimal)
            {
                ValueType::Decimal
            } else {
                ValueType::Float
            }
        }
    };
    let nullable = match signature.nullability {
        crate::functions::Nullability::Never => false,
        crate::functions::Nullability::Always => true,
        crate::functions::Nullability::IfAnyArgNullable => args.iter().any(|a| a.nullable),
    };
    Ok((resolved_func, ty, nullable))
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
        let typed = crate::analyze_source(
            "from events | where collector = \"acme\" and environment = \"prod\" | where level = \"error\" | project event_id, level",
            &options,
        )
        .unwrap();

        fn find_scan(node: &RelationNode) -> &RelationNode {
            match node {
                RelationNode::Scan { .. } => node,
                RelationNode::Filter { input, .. }
                | RelationNode::Extend { input, .. }
                | RelationNode::Project { input, .. }
                | RelationNode::ProjectAway { input, .. }
                | RelationNode::ProjectRename { input, .. }
                | RelationNode::Aggregate { input, .. }
                | RelationNode::Distinct { input, .. }
                | RelationNode::Sort { input, .. }
                | RelationNode::Let { input, .. }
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
