pub mod clickhouse;
pub mod duckdb;

use crate::ast::{AggFunction, BinOp, Expr, Literal, UnaryOp};
use crate::error::{Diagnostic, DiagnosticBundle, LqlError, Span};
use crate::escape::{quote_identifier, quote_string_literal};
use crate::functions::function_signature;
use crate::ir::{
    PhysicalColumn, RelationNode, TypedAggregation, TypedColumn, TypedExpr, TypedPipeline,
    ValueType,
};
use crate::limits::CompileBudget;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;

/// Defensive ceiling on the length of a `RelationNode` chain rendered to SQL.
const MAX_RENDER_RELATION_DEPTH: usize = 512;

/// Defensive ceiling on expression nesting depth during SQL rendering.
const MAX_RENDER_EXPR_DEPTH: usize = crate::parser::DEFAULT_MAX_DEPTH + 32;

/// Target database dialect.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Target {
    DuckDB,
    ClickHouse,
    #[serde(alias = "postgres")]
    PostgreSQL,
}
impl Target {
    pub const ALL: [Self; 3] = [Self::DuckDB, Self::ClickHouse, Self::PostgreSQL];

    pub const fn canonical_name(self) -> &'static str {
        match self {
            Self::DuckDB => "duckdb",
            Self::ClickHouse => "clickhouse",
            Self::PostgreSQL => "postgresql",
        }
    }

    /// Parse a target dialect name (`duckdb`, `clickhouse`, `postgres`, `postgresql`).
    pub fn parse(value: &str) -> Result<Self, String> {
        match value.to_ascii_lowercase().as_str() {
            "duckdb" => Ok(Self::DuckDB),
            "clickhouse" => Ok(Self::ClickHouse),
            "postgres" | "postgresql" => Ok(Self::PostgreSQL),
            _ => Err(format!("unsupported target '{value}'")),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BoundValue {
    pub logical_type: ValueType,
    pub value: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompiledQuery {
    pub target: Target,
    pub sql: String,
    pub parameters: Vec<BoundValue>,
    pub output_schema: Vec<TypedColumn>,
    pub language_version: String,
}

/// Default maximum rendered SQL size in bytes (1 MiB).
pub const DEFAULT_MAX_SQL_BYTES: usize = 1024 * 1024;

/// Default maximum rendered bind parameters.
pub const DEFAULT_MAX_PARAMETERS: usize = 10_000;

/// Output budgets enforced during SQL rendering.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RenderLimits {
    pub max_sql_bytes: usize,
    pub max_parameters: usize,
}

impl Default for RenderLimits {
    fn default() -> Self {
        Self {
            max_sql_bytes: DEFAULT_MAX_SQL_BYTES,
            max_parameters: DEFAULT_MAX_PARAMETERS,
        }
    }
}

impl RenderLimits {
    /// Build render output budgets from `policy`.
    ///
    /// [`crate::ir::QueryPolicy::max_parameters`] caps supplied parameter keys
    /// independently of rendered SQL bind parameters, so `max_parameters` keeps
    /// [`DEFAULT_MAX_PARAMETERS`] as the hard renderer ceiling.
    pub fn from_policy(policy: &crate::ir::QueryPolicy) -> Self {
        Self {
            max_sql_bytes: policy.max_sql_bytes.unwrap_or(DEFAULT_MAX_SQL_BYTES),
            max_parameters: DEFAULT_MAX_PARAMETERS,
        }
    }
}

/// Render a typed pipeline using default output budgets. All source literals
/// become ordered bind parameters.
pub fn render(pipeline: &TypedPipeline, target: Target) -> Result<CompiledQuery, DiagnosticBundle> {
    render_with_limits(pipeline, target, RenderLimits::default())
}

/// Render a typed pipeline with explicit SQL byte and bind-parameter budgets.
pub fn render_with_limits(
    pipeline: &TypedPipeline,
    target: Target,
    limits: RenderLimits,
) -> Result<CompiledQuery, DiagnosticBundle> {
    let mut unlimited = CompileBudget::unlimited();
    render_with_limits_and_budget(pipeline, target, limits, &mut unlimited)
}

/// Render a typed pipeline with explicit output budgets while cooperatively
/// checking a shared [`CompileBudget`].
pub(crate) fn render_with_limits_and_budget(
    pipeline: &TypedPipeline,
    target: Target,
    limits: RenderLimits,
    budget: &mut CompileBudget,
) -> Result<CompiledQuery, DiagnosticBundle> {
    render_with_structural_limits_and_budget(
        pipeline,
        target,
        limits,
        MAX_RENDER_RELATION_DEPTH,
        MAX_RENDER_EXPR_DEPTH,
        budget,
    )
}

/// Render a typed pipeline with explicit output budgets and defensive structural depth ceilings.
pub fn render_with_structural_limits(
    pipeline: &TypedPipeline,
    target: Target,
    limits: RenderLimits,
    max_relation_depth: usize,
    max_expr_depth: usize,
) -> Result<CompiledQuery, DiagnosticBundle> {
    let mut unlimited = CompileBudget::unlimited();
    render_with_structural_limits_and_budget(
        pipeline,
        target,
        limits,
        max_relation_depth,
        max_expr_depth,
        &mut unlimited,
    )
}

fn render_with_structural_limits_and_budget(
    pipeline: &TypedPipeline,
    target: Target,
    limits: RenderLimits,
    max_relation_depth: usize,
    max_expr_depth: usize,
    budget: &mut CompileBudget,
) -> Result<CompiledQuery, DiagnosticBundle> {
    let mut ctx = RenderContext {
        target,
        bindings: Vec::new(),
        sql: String::new(),
        max_sql_bytes: limits.max_sql_bytes,
        max_parameters: limits.max_parameters,
        max_relation_depth,
        max_expr_depth,
        budget,
    };
    render_relation_into(&pipeline.root, &mut ctx)?;
    Ok(CompiledQuery {
        target,
        sql: ctx.sql,
        parameters: ctx.bindings,
        output_schema: pipeline.output_schema.clone(),
        language_version: pipeline.language_version.clone(),
    })
}

struct RenderContext<'a> {
    target: Target,
    bindings: Vec<BoundValue>,
    sql: String,
    max_sql_bytes: usize,
    max_parameters: usize,
    max_relation_depth: usize,
    max_expr_depth: usize,
    budget: &'a mut CompileBudget,
}

impl RenderContext<'_> {
    fn check_sql_budget(&self, additional_bytes: usize) -> Result<(), DiagnosticBundle> {
        if self.sql.len().saturating_add(additional_bytes) > self.max_sql_bytes {
            return Err(DiagnosticBundle::one(Diagnostic::error(
                "LQL124",
                format!(
                    "rendered SQL exceeds maximum size of {} bytes",
                    self.max_sql_bytes
                ),
                Some(Span::empty(0)),
            )));
        }
        Ok(())
    }

    fn push_str(&mut self, s: &str) -> Result<(), DiagnosticBundle> {
        self.check_sql_budget(s.len())?;
        self.sql.push_str(s);
        Ok(())
    }

    fn push_char(&mut self, ch: char) -> Result<(), DiagnosticBundle> {
        self.check_sql_budget(ch.len_utf8())?;
        self.sql.push(ch);
        Ok(())
    }

    fn push_quoted_ident(&mut self, ident: &str) -> Result<(), DiagnosticBundle> {
        let quoted = quote_identifier(ident, self.target);
        self.push_str(&quoted)
    }

    fn push_bind(&mut self, ty: ValueType, value: Value) -> Result<(), DiagnosticBundle> {
        if self.bindings.len() >= self.max_parameters {
            return Err(DiagnosticBundle::one(Diagnostic::error(
                "LQL122",
                format!(
                    "rendered parameter count exceeds limit of {}",
                    self.max_parameters
                ),
                Some(Span::empty(0)),
            )));
        }
        let index = self.bindings.len();
        match self.target {
            Target::DuckDB => self.push_char('?')?,
            Target::ClickHouse => {
                let placeholder = format!("{{p{}:{}}}", index, clickhouse_type(&ty));
                self.push_str(&placeholder)?;
            }
            Target::PostgreSQL => {
                let placeholder = format!("${}", index + 1);
                self.push_str(&placeholder)?;
            }
        }
        self.bindings.push(BoundValue {
            logical_type: ty,
            value,
        });
        Ok(())
    }
}

fn render_relation_into(
    root: &RelationNode,
    ctx: &mut RenderContext<'_>,
) -> Result<(), DiagnosticBundle> {
    let mut stages = Vec::new();
    let mut current = root;
    loop {
        ctx.budget.check().map_err(|error| error.bundle())?;
        if stages.len() >= ctx.max_relation_depth {
            return Err(LqlError::RecursionLimitExceeded {
                max_depth: ctx.max_relation_depth,
            }
            .bundle());
        }
        stages.push(current);
        match current {
            RelationNode::Scan { .. } => break,
            RelationNode::Filter { input, .. }
            | RelationNode::Extend { input, .. }
            | RelationNode::Project { input, .. }
            | RelationNode::Distinct { input, .. }
            | RelationNode::Aggregate { input, .. }
            | RelationNode::Sort { input, .. }
            | RelationNode::Limit { input, .. }
            | RelationNode::Offset { input, .. }
            | RelationNode::TimeSeries { input, .. } => {
                current = input.as_ref();
            }
        }
    }

    // Emit prefixes from outermost stage down to Scan.
    let mut agg_states: Vec<AggregateStageState> = Vec::new();
    for node in &stages {
        ctx.budget.check().map_err(|error| error.bundle())?;
        match node {
            RelationNode::Scan {
                source,
                columns,
                physical_columns,
                filtered: _,
            } => {
                let table = quote_identifier(source, ctx.target);
                if columns.is_empty() {
                    ctx.push_str("SELECT 1 FROM ")?;
                    ctx.push_str(&table)?;
                } else {
                    let mut physical_by_logical: HashMap<&str, &PhysicalColumn> =
                        HashMap::with_capacity(physical_columns.len());
                    for mapping in physical_columns {
                        physical_by_logical
                            .entry(mapping.logical.as_str())
                            .or_insert(mapping);
                    }
                    ctx.push_str("SELECT ")?;
                    for (index, column) in columns.iter().enumerate() {
                        if index > 0 {
                            ctx.push_str(", ")?;
                        }
                        let mapping = physical_by_logical.get(column.name.as_str()).copied();
                        match mapping {
                            Some(mapping) if mapping.storage == "raw" => {
                                let expr = mapping.expression.as_deref().ok_or_else(|| {
                                    DiagnosticBundle::one(Diagnostic::error(
                                        "LQL202",
                                        format!(
                                            "raw mapping for column '{}' is missing a schema expression",
                                            column.name
                                        ),
                                        Some(Span::empty(0)),
                                    ))
                                })?;
                                if ctx.target == Target::DuckDB {
                                    ctx.push_str("CASE WHEN json_valid(")?;
                                    ctx.push_str(&table)?;
                                    ctx.push_char('.')?;
                                    ctx.push_quoted_ident(&mapping.physical)?;
                                    ctx.push_str(") THEN ")?;
                                    ctx.push_str(expr)?;
                                    ctx.push_str(" END")?;
                                } else {
                                    ctx.push_str(expr)?;
                                }
                            }
                            Some(mapping) => {
                                ctx.push_str(&table)?;
                                ctx.push_char('.')?;
                                ctx.push_quoted_ident(&mapping.physical)?;
                            }
                            None => {
                                ctx.push_str(&table)?;
                                ctx.push_char('.')?;
                                ctx.push_quoted_ident(&column.name)?;
                            }
                        }
                        ctx.push_str(" AS ")?;
                        ctx.push_quoted_ident(&column.name)?;
                    }
                    ctx.push_str(" FROM ")?;
                    ctx.push_str(&table)?;
                }
            }
            RelationNode::Filter {
                input, predicate, ..
            } => {
                let raw_collector_only = match input.as_ref() {
                    RelationNode::Scan {
                        columns: scan_columns,
                        physical_columns,
                        ..
                    } => matches!(
                        extract_raw_collector_scope_predicate(
                            predicate,
                            scan_columns,
                            physical_columns,
                        ),
                        Some((_, None))
                    ),
                    _ => false,
                };
                if !raw_collector_only {
                    ctx.push_str("SELECT * FROM (")?;
                }
            }
            RelationNode::Sort { .. }
            | RelationNode::Limit { .. }
            | RelationNode::Offset { .. } => {
                ctx.push_str("SELECT * FROM (")?;
            }
            RelationNode::Extend {
                input,
                name,
                expr,
                columns,
            } => {
                let input_columns = input.columns();
                if !input_columns.is_empty()
                    && !input_columns.iter().any(|column| column.name == *name)
                {
                    ctx.push_str("SELECT q.*, ")?;
                    render_typed_expr_into(expr, ctx, "q", input_columns)?;
                    ctx.push_str(" AS ")?;
                    ctx.push_quoted_ident(name)?;
                    ctx.push_str(" FROM (")?;
                } else {
                    ctx.push_str("SELECT ")?;
                    for (index, column) in columns.iter().enumerate() {
                        if index > 0 {
                            ctx.push_str(", ")?;
                        }
                        if column.name == *name {
                            render_typed_expr_into(expr, ctx, "q", input_columns)?;
                        } else {
                            ctx.push_str("q.")?;
                            ctx.push_quoted_ident(&column.name)?;
                        }
                        ctx.push_str(" AS ")?;
                        ctx.push_quoted_ident(&column.name)?;
                    }
                    ctx.push_str(" FROM (")?;
                }
            }
            RelationNode::Project {
                input,
                expressions,
                columns,
            } => {
                ctx.push_str("SELECT ")?;
                render_projection_values_into(expressions, input.columns(), columns, ctx)?;
                ctx.push_str(" FROM (")?;
            }
            RelationNode::Distinct {
                input,
                expressions,
                columns,
            } => {
                ctx.push_str("SELECT DISTINCT ")?;
                render_projection_values_into(expressions, input.columns(), columns, ctx)?;
                ctx.push_str(" FROM (")?;
            }
            RelationNode::Aggregate {
                input,
                aggregations,
                groups,
                columns,
            } => {
                let agg_plan = plan_aggregations(aggregations, ctx.target)?;
                let ch_derived_group_aliases = if ctx.target == Target::ClickHouse
                    && !groups.is_empty()
                    && !groups
                        .iter()
                        .all(|expr| is_direct_input_column(expr, input.columns()))
                {
                    Some(
                        (0..groups.len())
                            .map(|index| fresh_group_alias(index, input.columns(), columns))
                            .collect::<Vec<_>>(),
                    )
                } else {
                    None
                };
                render_aggregate_prefix_into(
                    &agg_plan,
                    input.columns(),
                    aggregations,
                    groups,
                    columns,
                    ch_derived_group_aliases.as_deref(),
                    ctx,
                )?;
                agg_states.push(AggregateStageState {
                    needs_outer: agg_plan.needs_outer,
                    ch_derived_group_aliases,
                });
            }
            RelationNode::TimeSeries { interval, .. } => {
                let ts_col = quote_identifier("timestamp", ctx.target);
                let count_col = quote_identifier("count", ctx.target);
                match ctx.target {
                    Target::DuckDB => {
                        ctx.push_str("SELECT time_bucket(")?;
                        render_duration_into(interval, ctx)?;
                        ctx.push_str(", q.")?;
                        ctx.push_str(&ts_col)?;
                        ctx.push_str(") AS ")?;
                        ctx.push_str(&ts_col)?;
                        ctx.push_str(", COUNT(*) AS ")?;
                        ctx.push_str(&count_col)?;
                        ctx.push_str(" FROM (")?;
                    }
                    Target::ClickHouse => {
                        ctx.push_str("SELECT b.")?;
                        ctx.push_str(&ts_col)?;
                        ctx.push_str(" AS ")?;
                        ctx.push_str(&ts_col)?;
                        ctx.push_str(", COUNT(*) AS ")?;
                        ctx.push_str(&count_col)?;
                        ctx.push_str(" FROM (SELECT toStartOfInterval(q.")?;
                        ctx.push_str(&ts_col)?;
                        ctx.push_str(", ")?;
                        render_duration_into(interval, ctx)?;
                        ctx.push_str(") AS ")?;
                        ctx.push_str(&ts_col)?;
                        ctx.push_str(" FROM (")?;
                    }
                    Target::PostgreSQL => {
                        ctx.push_str("SELECT date_bin(")?;
                        render_duration_into(interval, ctx)?;
                        ctx.push_str(", q.")?;
                        ctx.push_str(&ts_col)?;
                        ctx.push_str(", TIMESTAMP 'epoch') AS ")?;
                        ctx.push_str(&ts_col)?;
                        ctx.push_str(", COUNT(*) AS ")?;
                        ctx.push_str(&count_col)?;
                        ctx.push_str(" FROM (")?;
                    }
                }
            }
        }
    }

    // Emit suffixes from innermost stage back out to root.
    for node in stages.into_iter().rev() {
        match node {
            RelationNode::Scan { .. } => {}
            RelationNode::Filter {
                input, predicate, ..
            } => {
                if let RelationNode::Scan {
                    source,
                    columns: scan_columns,
                    physical_columns,
                    ..
                } = input.as_ref()
                {
                    if let Some((collector_value, remaining_predicate)) =
                        extract_raw_collector_scope_predicate(
                            predicate,
                            scan_columns,
                            physical_columns,
                        )
                    {
                        let collector_mapping = physical_columns
                            .iter()
                            .find(|mapping| {
                                mapping.logical == "collector" && mapping.storage == "raw"
                            })
                            .expect("raw collector mapping verified");
                        let scope_expr =
                            raw_collector_scope_expr(source, collector_mapping, ctx.target);
                        ctx.push_str(" WHERE (")?;
                        ctx.push_str(&scope_expr)?;
                        ctx.push_str(" = ")?;
                        ctx.push_bind(ValueType::String, json!(collector_value))?;
                        ctx.push_char(')')?;
                        if let Some(remaining) = remaining_predicate {
                            ctx.push_str(") AS q WHERE ")?;
                            render_expr_into(
                                remaining,
                                Some(&ValueType::Bool),
                                predicate.span,
                                ctx,
                                "q",
                                input.columns(),
                            )?;
                        }
                        continue;
                    }
                }
                ctx.push_str(") AS q WHERE ")?;
                render_typed_expr_into(predicate, ctx, "q", input.columns())?;
            }
            RelationNode::Extend { .. }
            | RelationNode::Project { .. }
            | RelationNode::Distinct { .. } => {
                ctx.push_str(") AS q")?;
            }
            RelationNode::Aggregate { input, groups, .. } => {
                let state = agg_states.pop().unwrap_or(AggregateStageState {
                    needs_outer: false,
                    ch_derived_group_aliases: None,
                });
                if let Some(derived_aliases) = state.ch_derived_group_aliases {
                    ctx.push_str(") AS q) AS b")?;
                    if !derived_aliases.is_empty() {
                        ctx.push_str(" GROUP BY ")?;
                        for (index, alias) in derived_aliases.iter().enumerate() {
                            if index > 0 {
                                ctx.push_str(", ")?;
                            }
                            ctx.push_str("b.")?;
                            ctx.push_quoted_ident(alias)?;
                        }
                    }
                } else {
                    ctx.push_str(") AS q")?;
                    if !groups.is_empty() {
                        ctx.push_str(" GROUP BY ")?;
                        match ctx.target {
                            Target::ClickHouse => {
                                let input_columns = input.columns();
                                for (index, expr) in groups.iter().enumerate() {
                                    if index > 0 {
                                        ctx.push_str(", ")?;
                                    }
                                    render_typed_expr_into(expr, ctx, "q", input_columns)?;
                                }
                            }
                            Target::DuckDB | Target::PostgreSQL => {
                                for ordinal in 1..=groups.len() {
                                    if ordinal > 1 {
                                        ctx.push_str(", ")?;
                                    }
                                    ctx.push_str(&ordinal.to_string())?;
                                }
                            }
                        }
                    }
                }
                if state.needs_outer {
                    ctx.push_str(") AS a")?;
                }
            }
            RelationNode::Sort { input, keys, .. } => {
                let input_columns = input.columns();
                ctx.push_str(") AS q ORDER BY ")?;
                for (index, (expr, order, nulls)) in keys.iter().enumerate() {
                    if index > 0 {
                        ctx.push_str(", ")?;
                    }
                    render_typed_expr_into(expr, ctx, "q", input_columns)?;
                    ctx.push_char(' ')?;
                    ctx.push_str(&order.to_string())?;
                    ctx.push_char(' ')?;
                    ctx.push_str(&nulls.to_string())?;
                }
            }
            RelationNode::Limit { count, .. } => {
                ctx.push_str(") AS q LIMIT ")?;
                ctx.push_bind(ValueType::Int, json!(*count))?;
            }
            RelationNode::Offset { count, .. } => {
                ctx.push_str(") AS q OFFSET ")?;
                ctx.push_bind(ValueType::Int, json!(*count))?;
                if ctx.target == Target::ClickHouse {
                    ctx.push_str(" ROWS")?;
                }
            }
            RelationNode::TimeSeries { .. } => match ctx.target {
                Target::ClickHouse => {
                    ctx.push_str(") AS q) AS b GROUP BY b.")?;
                    ctx.push_quoted_ident("timestamp")?;
                    ctx.push_str(" ORDER BY b.")?;
                    ctx.push_quoted_ident("timestamp")?;
                    ctx.push_str(" ASC")?;
                }
                Target::DuckDB | Target::PostgreSQL => {
                    ctx.push_str(") AS q GROUP BY 1 ORDER BY ")?;
                    ctx.push_quoted_ident("timestamp")?;
                    ctx.push_str(" ASC")?;
                }
            },
        }
    }

    Ok(())
}

fn percentile_fraction(func: &AggFunction) -> Result<Option<f64>, DiagnosticBundle> {
    match func {
        AggFunction::P50 => Ok(Some(0.5)),
        AggFunction::P95 => Ok(Some(0.95)),
        AggFunction::P99 => Ok(Some(0.99)),
        AggFunction::Percentile(p) => {
            if !p.is_finite() || !(0.0..=100.0).contains(p) {
                return Err(DiagnosticBundle::one(Diagnostic::error(
                    "LQL201",
                    "percentile() must be a finite number between 0 and 100",
                    Some(Span::empty(0)),
                )));
            }
            Ok(Some(*p / 100.0))
        }
        _ => Ok(None),
    }
}

struct PercentileBatch<'a> {
    arg: &'a TypedExpr,
    members: Vec<(usize, f64)>,
}

enum AggPlan {
    Direct,
    BatchedPercentile { batch_index: usize, position: usize },
    PostgresLast { last_index: usize },
}

struct AggregateStageState {
    needs_outer: bool,
    ch_derived_group_aliases: Option<Vec<String>>,
}

struct AggregateRenderPlan<'a> {
    plans: Vec<AggPlan>,
    percentile_batches: Vec<PercentileBatch<'a>>,
    pg_last_args: Vec<&'a TypedExpr>,
    needs_outer: bool,
}

fn plan_aggregations<'a>(
    aggregations: &'a [TypedAggregation],
    target: Target,
) -> Result<AggregateRenderPlan<'a>, DiagnosticBundle> {
    let mut percentile_batches: Vec<PercentileBatch<'a>> = Vec::new();
    let mut pg_last_args: Vec<&'a TypedExpr> = Vec::new();
    let mut plans = Vec::with_capacity(aggregations.len());

    for (idx, agg) in aggregations.iter().enumerate() {
        if let Some(pct) = percentile_fraction(&agg.function)? {
            if let Some(arg) = &agg.arg {
                if let Some((batch_index, batch)) = percentile_batches
                    .iter_mut()
                    .enumerate()
                    .find(|(_, b)| b.arg.expr == arg.expr)
                {
                    batch.members.push((idx, pct));
                    plans.push(AggPlan::BatchedPercentile {
                        batch_index,
                        position: batch.members.len(),
                    });
                } else {
                    let batch_index = percentile_batches.len();
                    percentile_batches.push(PercentileBatch {
                        arg,
                        members: vec![(idx, pct)],
                    });
                    plans.push(AggPlan::BatchedPercentile {
                        batch_index,
                        position: 1,
                    });
                }
                continue;
            }
        }
        if target == Target::PostgreSQL && matches!(agg.function, AggFunction::Last) {
            if let Some(arg) = &agg.arg {
                let last_index = if let Some(existing) = pg_last_args
                    .iter()
                    .position(|existing| existing.expr == arg.expr)
                {
                    existing
                } else {
                    let next = pg_last_args.len();
                    pg_last_args.push(arg);
                    next
                };
                plans.push(AggPlan::PostgresLast { last_index });
                continue;
            }
        }
        plans.push(AggPlan::Direct);
    }

    // Demote single-member percentile batches back to direct rendering so
    // single-percentile queries keep their flat SQL shape unchanged.
    for plan in &mut plans {
        if let AggPlan::BatchedPercentile { batch_index, .. } = plan {
            if percentile_batches[*batch_index].members.len() < 2 {
                *plan = AggPlan::Direct;
            }
        }
    }

    let has_batched_percentiles = percentile_batches.iter().any(|b| b.members.len() >= 2);
    let has_pg_last = !pg_last_args.is_empty();
    let needs_outer = has_batched_percentiles || has_pg_last;

    Ok(AggregateRenderPlan {
        plans,
        percentile_batches,
        pg_last_args,
        needs_outer,
    })
}

fn render_clickhouse_derived_groups_prefix_into(
    input_columns: &[TypedColumn],
    groups: &[TypedExpr],
    derived_aliases: &[String],
    ctx: &mut RenderContext<'_>,
) -> Result<(), DiagnosticBundle> {
    ctx.push_str(" FROM (SELECT ")?;
    let mut first = true;
    if !input_columns.is_empty() {
        ctx.push_str("q.*")?;
        first = false;
    }
    for (expr, internal_name) in groups.iter().zip(derived_aliases.iter()) {
        if !first {
            ctx.push_str(", ")?;
        }
        first = false;
        render_typed_expr_into(expr, ctx, "q", input_columns)?;
        ctx.push_str(" AS ")?;
        ctx.push_quoted_ident(internal_name)?;
    }
    ctx.push_str(" FROM (")
}

fn render_aggregate_prefix_into(
    agg_plan: &AggregateRenderPlan<'_>,
    input_columns: &[TypedColumn],
    aggregations: &[TypedAggregation],
    groups: &[TypedExpr],
    columns: &[TypedColumn],
    ch_derived_group_aliases: Option<&[String]>,
    ctx: &mut RenderContext<'_>,
) -> Result<(), DiagnosticBundle> {
    let source_alias = if ch_derived_group_aliases.is_some() {
        "b"
    } else {
        "q"
    };

    if !agg_plan.needs_outer {
        ctx.push_str("SELECT ")?;
        let mut first = true;
        for (index, expr) in groups.iter().enumerate() {
            if !first {
                ctx.push_str(", ")?;
            }
            first = false;
            if let Some(derived_aliases) = ch_derived_group_aliases {
                ctx.push_str("b.")?;
                ctx.push_quoted_ident(&derived_aliases[index])?;
            } else {
                render_typed_expr_into(expr, ctx, "q", input_columns)?;
            }
            let alias_name = columns
                .get(index)
                .map(|column| column.name.as_str())
                .or_else(|| groups.get(index).and_then(|g| g.symbol.as_deref()))
                .unwrap_or("group");
            ctx.push_str(" AS ")?;
            ctx.push_quoted_ident(alias_name)?;
        }
        for agg in aggregations {
            if !first {
                ctx.push_str(", ")?;
            }
            first = false;
            render_aggregate_into(agg, ctx, source_alias, input_columns)?;
        }
        if let Some(derived_aliases) = ch_derived_group_aliases {
            return render_clickhouse_derived_groups_prefix_into(
                input_columns,
                groups,
                derived_aliases,
                ctx,
            );
        }
        return ctx.push_str(" FROM (");
    }

    // Emit outer SELECT list referencing aliased inner columns.
    ctx.push_str("SELECT ")?;
    let mut first = true;
    for i in 0..groups.len() {
        if !first {
            ctx.push_str(", ")?;
        }
        first = false;
        let inner_alias = quote_identifier(&format!("__lql_g_{i}"), ctx.target);
        ctx.push_str("a.")?;
        ctx.push_str(&inner_alias)?;
        if let Some(column) = columns.get(i) {
            ctx.push_str(" AS ")?;
            ctx.push_quoted_ident(&column.name)?;
        }
    }
    for (idx, (agg, plan)) in aggregations.iter().zip(agg_plan.plans.iter()).enumerate() {
        if !first {
            ctx.push_str(", ")?;
        }
        first = false;
        match plan {
            AggPlan::Direct => {
                let inner_alias = quote_identifier(&format!("__lql_agg_{idx}"), ctx.target);
                ctx.push_str("a.")?;
                ctx.push_str(&inner_alias)?;
                ctx.push_str(" AS ")?;
                ctx.push_quoted_ident(&agg.alias)?;
            }
            AggPlan::BatchedPercentile {
                batch_index,
                position,
            } => {
                let inner_alias = quote_identifier(&format!("__lql_pct_{batch_index}"), ctx.target);
                ctx.push_str("a.")?;
                ctx.push_str(&inner_alias)?;
                ctx.push_char('[')?;
                ctx.push_str(&position.to_string())?;
                ctx.push_str("] AS ")?;
                ctx.push_quoted_ident(&agg.alias)?;
            }
            AggPlan::PostgresLast { last_index } => {
                let inner_alias = quote_identifier(&format!("__lql_last_{last_index}"), ctx.target);
                ctx.push_str("a.")?;
                ctx.push_str(&inner_alias)?;
                ctx.push_str("[array_length(a.")?;
                ctx.push_str(&inner_alias)?;
                ctx.push_str(", 1)] AS ")?;
                ctx.push_quoted_ident(&agg.alias)?;
            }
        }
    }

    // Emit inner SELECT list computing deduplicated aggregates.
    ctx.push_str(" FROM (SELECT ")?;
    let mut inner_first = true;
    for (i, expr) in groups.iter().enumerate() {
        if !inner_first {
            ctx.push_str(", ")?;
        }
        inner_first = false;
        if let Some(derived_aliases) = ch_derived_group_aliases {
            ctx.push_str("b.")?;
            ctx.push_quoted_ident(&derived_aliases[i])?;
        } else {
            render_typed_expr_into(expr, ctx, "q", input_columns)?;
        }
        ctx.push_str(" AS ")?;
        ctx.push_quoted_ident(&format!("__lql_g_{i}"))?;
    }

    let mut emitted_batches = vec![false; agg_plan.percentile_batches.len()];
    let mut emitted_lasts = vec![false; agg_plan.pg_last_args.len()];

    for (idx, (agg, plan)) in aggregations.iter().zip(agg_plan.plans.iter()).enumerate() {
        match plan {
            AggPlan::Direct => {
                if !inner_first {
                    ctx.push_str(", ")?;
                }
                inner_first = false;
                render_aggregate_expr_into(agg, ctx, source_alias, input_columns)?;
                ctx.push_str(" AS ")?;
                ctx.push_quoted_ident(&format!("__lql_agg_{idx}"))?;
            }
            AggPlan::BatchedPercentile { batch_index, .. } => {
                if !emitted_batches[*batch_index] {
                    emitted_batches[*batch_index] = true;
                    if !inner_first {
                        ctx.push_str(", ")?;
                    }
                    inner_first = false;
                    let batch = &agg_plan.percentile_batches[*batch_index];
                    match ctx.target {
                        Target::DuckDB => {
                            ctx.push_str("quantile_cont(")?;
                            render_typed_expr_into(batch.arg, ctx, source_alias, input_columns)?;
                            ctx.push_str(", [")?;
                            for (j, (_, pct)) in batch.members.iter().enumerate() {
                                if j > 0 {
                                    ctx.push_str(", ")?;
                                }
                                ctx.push_bind(ValueType::Float, json!(pct))?;
                            }
                            ctx.push_str("])")?;
                        }
                        Target::ClickHouse => {
                            ctx.push_str("quantiles(")?;
                            for (j, (_, pct)) in batch.members.iter().enumerate() {
                                if j > 0 {
                                    ctx.push_str(", ")?;
                                }
                                ctx.push_bind(ValueType::Float, json!(pct))?;
                            }
                            ctx.push_str(")(")?;
                            render_typed_expr_into(batch.arg, ctx, source_alias, input_columns)?;
                            ctx.push_char(')')?;
                        }
                        Target::PostgreSQL => {
                            ctx.push_str("percentile_cont(ARRAY[")?;
                            for (j, (_, pct)) in batch.members.iter().enumerate() {
                                if j > 0 {
                                    ctx.push_str(", ")?;
                                }
                                ctx.push_bind(ValueType::Float, json!(pct))?;
                            }
                            ctx.push_str("]::double precision[]) WITHIN GROUP (ORDER BY ")?;
                            render_typed_expr_into(batch.arg, ctx, source_alias, input_columns)?;
                            ctx.push_char(')')?;
                        }
                    }
                    ctx.push_str(" AS ")?;
                    ctx.push_quoted_ident(&format!("__lql_pct_{batch_index}"))?;
                }
            }
            AggPlan::PostgresLast { last_index } => {
                if !emitted_lasts[*last_index] {
                    emitted_lasts[*last_index] = true;
                    if !inner_first {
                        ctx.push_str(", ")?;
                    }
                    inner_first = false;
                    ctx.push_str("array_agg(")?;
                    render_typed_expr_into(
                        agg_plan.pg_last_args[*last_index],
                        ctx,
                        source_alias,
                        input_columns,
                    )?;
                    ctx.push_str(") AS ")?;
                    ctx.push_quoted_ident(&format!("__lql_last_{last_index}"))?;
                }
            }
        }
    }

    if let Some(derived_aliases) = ch_derived_group_aliases {
        return render_clickhouse_derived_groups_prefix_into(
            input_columns,
            groups,
            derived_aliases,
            ctx,
        );
    }
    ctx.push_str(" FROM (")
}

fn is_direct_input_column(expr: &TypedExpr, input_columns: &[TypedColumn]) -> bool {
    let mut current = &expr.expr;
    while let Expr::Alias { expr: inner, .. } = current {
        current = inner;
    }
    matches!(current, Expr::Column(name) if input_columns.iter().any(|column| column.name == *name))
}

fn fresh_group_alias(
    index: usize,
    input_columns: &[TypedColumn],
    output_columns: &[TypedColumn],
) -> String {
    let mut candidate = format!("__lql_g_{index}");
    while input_columns.iter().any(|column| column.name == candidate)
        || output_columns.iter().any(|column| column.name == candidate)
    {
        candidate.push('_');
    }
    candidate
}

fn match_collector_eq_string(expr: &Expr) -> Option<&str> {
    if let Expr::BinaryOp {
        left,
        op: BinOp::Eq,
        right,
    } = expr
    {
        if let (Expr::Column(col), Expr::Literal(Literal::String(value))) =
            (left.as_ref(), right.as_ref())
        {
            if col == "collector" {
                return Some(value.as_str());
            }
        }
    }
    None
}

fn extract_raw_collector_scope_predicate<'a>(
    predicate: &'a TypedExpr,
    scan_columns: &[TypedColumn],
    physical_columns: &[PhysicalColumn],
) -> Option<(&'a str, Option<&'a Expr>)> {
    let has_object_collector = scan_columns
        .iter()
        .any(|column| column.name == "collector" && column.field_type == ValueType::Object);
    if !has_object_collector {
        return None;
    }
    let has_raw_collector = physical_columns
        .iter()
        .any(|mapping| mapping.logical == "collector" && mapping.storage == "raw");
    if !has_raw_collector {
        return None;
    }
    if let Some(value) = match_collector_eq_string(&predicate.expr) {
        return Some((value, None));
    }
    if let Expr::BinaryOp {
        left,
        op: BinOp::And,
        right,
    } = &predicate.expr
    {
        if let Some(value) = match_collector_eq_string(left) {
            return Some((value, Some(right.as_ref())));
        }
    }
    None
}

fn raw_collector_scope_expr(source: &str, mapping: &PhysicalColumn, target: Target) -> String {
    let table = quote_identifier(source, target);
    let raw_col = quote_identifier(&mapping.physical, target);
    let default_raw_expr = format!("{table}.{raw_col}");
    let raw_expr = match target {
        Target::DuckDB => mapping
            .expression
            .as_deref()
            .and_then(|expr| expr.split_once("json_extract("))
            .and_then(|(_, rest)| rest.split_once(", '$.collector')"))
            .map(|(inner, _)| inner)
            .unwrap_or(default_raw_expr.as_str()),
        Target::ClickHouse | Target::PostgreSQL => default_raw_expr.as_str(),
    };
    match target {
        Target::DuckDB => format!(
            "CASE WHEN json_valid({raw_expr}) THEN CASE WHEN json_type(json_extract({raw_expr}, '$.collector')) = 'VARCHAR' THEN json_extract_string({raw_expr}, '$.collector') WHEN json_type(json_extract({raw_expr}, '$.collector')) = 'OBJECT' THEN COALESCE(CASE WHEN json_type(json_extract({raw_expr}, '$.collector.slug')) = 'VARCHAR' THEN json_extract_string({raw_expr}, '$.collector.slug') END, CASE WHEN json_type(json_extract({raw_expr}, '$.collector.id')) = 'VARCHAR' THEN json_extract_string({raw_expr}, '$.collector.id') END, CASE WHEN json_type(json_extract({raw_expr}, '$.collector.name')) = 'VARCHAR' THEN json_extract_string({raw_expr}, '$.collector.name') END) END END"
        ),
        Target::ClickHouse => format!(
            "multiIf(JSONType({raw_expr}, 'collector') = 'String', JSONExtract({raw_expr}, 'collector', 'Nullable(String)'), JSONType({raw_expr}, 'collector') = 'Object', coalesce(if(JSONType({raw_expr}, 'collector', 'slug') = 'String', JSONExtract({raw_expr}, 'collector', 'slug', 'Nullable(String)'), NULL), if(JSONType({raw_expr}, 'collector', 'id') = 'String', JSONExtract({raw_expr}, 'collector', 'id', 'Nullable(String)'), NULL), if(JSONType({raw_expr}, 'collector', 'name') = 'String', JSONExtract({raw_expr}, 'collector', 'name', 'Nullable(String)'), NULL)), NULL)"
        ),
        Target::PostgreSQL => format!(
            "CASE WHEN jsonb_typeof({raw_expr}::jsonb -> 'collector') = 'string' THEN ({raw_expr}::jsonb ->> 'collector') WHEN jsonb_typeof({raw_expr}::jsonb -> 'collector') = 'object' THEN COALESCE(CASE WHEN jsonb_typeof({raw_expr}::jsonb -> 'collector' -> 'slug') = 'string' THEN ({raw_expr}::jsonb -> 'collector' ->> 'slug') END, CASE WHEN jsonb_typeof({raw_expr}::jsonb -> 'collector' -> 'id') = 'string' THEN ({raw_expr}::jsonb -> 'collector' ->> 'id') END, CASE WHEN jsonb_typeof({raw_expr}::jsonb -> 'collector' -> 'name') = 'string' THEN ({raw_expr}::jsonb -> 'collector' ->> 'name') END) END"
        ),
    }
}

fn render_aggregate_expr_into(
    agg: &TypedAggregation,
    ctx: &mut RenderContext<'_>,
    alias: &str,
    input_columns: &[TypedColumn],
) -> Result<(), DiagnosticBundle> {
    match (&agg.function, agg.arg.as_ref()) {
        (AggFunction::Count, None) => ctx.push_str("COUNT(*)")?,
        (AggFunction::Count, Some(value)) => {
            ctx.push_str("COUNT(")?;
            render_typed_expr_into(value, ctx, alias, input_columns)?;
            ctx.push_char(')')?;
        }
        (AggFunction::DCount, Some(value)) => {
            ctx.push_str("COUNT(DISTINCT ")?;
            render_typed_expr_into(value, ctx, alias, input_columns)?;
            ctx.push_char(')')?;
        }
        (AggFunction::Sum, Some(value)) => {
            ctx.push_str("SUM(")?;
            render_typed_expr_into(value, ctx, alias, input_columns)?;
            ctx.push_char(')')?;
        }
        (AggFunction::Avg, Some(value)) => {
            ctx.push_str("AVG(")?;
            render_typed_expr_into(value, ctx, alias, input_columns)?;
            ctx.push_char(')')?;
        }
        (AggFunction::Min, Some(value)) => {
            ctx.push_str("MIN(")?;
            render_typed_expr_into(value, ctx, alias, input_columns)?;
            ctx.push_char(')')?;
        }
        (AggFunction::Max, Some(value)) => {
            ctx.push_str("MAX(")?;
            render_typed_expr_into(value, ctx, alias, input_columns)?;
            ctx.push_char(')')?;
        }
        // FIRST_VALUE/LAST_VALUE are window functions that require an OVER()
        // clause and are invalid in an aggregate (GROUP BY) context. Emit
        // dialect-appropriate aggregate functions instead.
        (AggFunction::First, Some(value)) => match ctx.target {
            Target::DuckDB => {
                ctx.push_str("FIRST(")?;
                render_typed_expr_into(value, ctx, alias, input_columns)?;
                ctx.push_char(')')?;
            }
            Target::ClickHouse => {
                ctx.push_str("any_respect_nulls(")?;
                render_typed_expr_into(value, ctx, alias, input_columns)?;
                ctx.push_char(')')?;
            }
            Target::PostgreSQL => {
                ctx.push_str("(array_agg(")?;
                render_typed_expr_into(value, ctx, alias, input_columns)?;
                ctx.push_str("))[1]")?;
            }
        },
        (AggFunction::Last, Some(value)) => match ctx.target {
            Target::DuckDB => {
                ctx.push_str("LAST(")?;
                render_typed_expr_into(value, ctx, alias, input_columns)?;
                ctx.push_char(')')?;
            }
            Target::ClickHouse => {
                ctx.push_str("anyLast_respect_nulls(")?;
                render_typed_expr_into(value, ctx, alias, input_columns)?;
                ctx.push_char(')')?;
            }
            Target::PostgreSQL => {
                ctx.push_str("(array_agg(")?;
                render_typed_expr_into(value, ctx, alias, input_columns)?;
                ctx.push_str("))[array_length(array_agg(")?;
                render_typed_expr_into(value, ctx, alias, input_columns)?;
                ctx.push_str("), 1)]")?;
            }
        },
        (func, Some(value)) => {
            let pct = percentile_fraction(func)?.unwrap_or(0.5);
            match ctx.target {
                Target::DuckDB => {
                    ctx.push_str("quantile_cont(")?;
                    render_typed_expr_into(value, ctx, alias, input_columns)?;
                    ctx.push_str(", ")?;
                    ctx.push_bind(ValueType::Float, json!(pct))?;
                    ctx.push_char(')')?;
                }
                Target::ClickHouse => {
                    ctx.push_str("quantile(")?;
                    ctx.push_bind(ValueType::Float, json!(pct))?;
                    ctx.push_str(")(")?;
                    render_typed_expr_into(value, ctx, alias, input_columns)?;
                    ctx.push_char(')')?;
                }
                Target::PostgreSQL => {
                    ctx.push_str("percentile_cont(")?;
                    ctx.push_bind(ValueType::Float, json!(pct))?;
                    ctx.push_str(") WITHIN GROUP (ORDER BY ")?;
                    render_typed_expr_into(value, ctx, alias, input_columns)?;
                    ctx.push_char(')')?;
                }
            }
        }
        (_, None) => {
            return Err(DiagnosticBundle::one(Diagnostic::error(
                "LQL201",
                "aggregate requires an argument",
                Some(Span::empty(0)),
            )))
        }
    }
    Ok(())
}

fn render_aggregate_into(
    agg: &TypedAggregation,
    ctx: &mut RenderContext<'_>,
    alias: &str,
    input_columns: &[TypedColumn],
) -> Result<(), DiagnosticBundle> {
    render_aggregate_expr_into(agg, ctx, alias, input_columns)?;
    ctx.push_str(" AS ")?;
    ctx.push_quoted_ident(&agg.alias)
}

fn render_attrs_column_into(
    name: &str,
    alias: &str,
    span: Span,
    ctx: &mut RenderContext<'_>,
) -> Result<(), DiagnosticBundle> {
    let path = name.strip_prefix("attrs.").unwrap_or("");
    let segments: Vec<&str> = path.split('.').collect();
    if path.is_empty()
        || !crate::escape::is_safe_schema_name(path)
        || segments
            .iter()
            .any(|segment| segment.is_empty() || !crate::escape::is_safe_schema_name(segment))
    {
        return Err(DiagnosticBundle::one(Diagnostic::error(
            "LQL102",
            format!("invalid attrs field path '{name}'"),
            Some(span),
        )));
    }
    let target = ctx.target;
    match target {
        Target::DuckDB => {
            ctx.push_str("json_extract_string(")?;
            ctx.push_str(alias)?;
            ctx.push_char('.')?;
            ctx.push_quoted_ident("attrs")?;
            ctx.push_str(", '$.")?;
            for (index, segment) in segments.iter().enumerate() {
                if index > 0 {
                    ctx.push_char('.')?;
                }
                let escaped = crate::escape::escape_string_literal(segment, target);
                ctx.push_str(&escaped)?;
            }
            ctx.push_str("')")
        }
        Target::ClickHouse => {
            ctx.push_str("JSONExtract(")?;
            ctx.push_str(alias)?;
            ctx.push_char('.')?;
            ctx.push_quoted_ident("attrs")?;
            ctx.push_str(", ")?;
            for (index, segment) in segments.iter().enumerate() {
                if index > 0 {
                    ctx.push_str(", ")?;
                }
                ctx.push_char('\'')?;
                let escaped = crate::escape::escape_string_literal(segment, target);
                ctx.push_str(&escaped)?;
                ctx.push_char('\'')?;
            }
            ctx.push_str(", 'Nullable(String)')")
        }
        Target::PostgreSQL => {
            ctx.push_char('(')?;
            ctx.push_str(alias)?;
            ctx.push_char('.')?;
            ctx.push_quoted_ident("attrs")?;
            ctx.push_str("::jsonb #>> ARRAY[")?;
            for (index, segment) in segments.iter().enumerate() {
                if index > 0 {
                    ctx.push_str(", ")?;
                }
                ctx.push_char('\'')?;
                let escaped = crate::escape::escape_string_literal(segment, target);
                ctx.push_str(&escaped)?;
                ctx.push_char('\'')?;
            }
            ctx.push_str("])")
        }
    }
}

fn render_typed_expr_into(
    expr: &TypedExpr,
    ctx: &mut RenderContext<'_>,
    alias: &str,
    input_columns: &[TypedColumn],
) -> Result<(), DiagnosticBundle> {
    render_expr_into_with_depth(
        &expr.expr,
        Some(&expr.field_type),
        expr.span,
        ctx,
        alias,
        input_columns,
        0,
    )
}

fn render_expr_into(
    expr: &Expr,
    root_field_type: Option<&ValueType>,
    span: Span,
    ctx: &mut RenderContext<'_>,
    alias: &str,
    input_columns: &[TypedColumn],
) -> Result<(), DiagnosticBundle> {
    render_expr_into_with_depth(expr, root_field_type, span, ctx, alias, input_columns, 0)
}

fn infer_expr_value_type(
    expr: &Expr,
    root_field_type: Option<&ValueType>,
    input_columns: &[TypedColumn],
    target: Target,
    depth: usize,
    max_depth: usize,
) -> ValueType {
    if depth > max_depth {
        return ValueType::Unknown;
    }
    let next_depth = depth + 1;
    match expr {
        Expr::Alias { expr, .. } => infer_expr_value_type(
            expr,
            root_field_type,
            input_columns,
            target,
            next_depth,
            max_depth,
        ),
        Expr::Column(name) => {
            if name == "*" {
                ValueType::Unknown
            } else if name.starts_with("attrs.")
                && !input_columns.iter().any(|column| column.name == *name)
            {
                ValueType::Dynamic
            } else {
                input_columns
                    .iter()
                    .find(|column| column.name == *name)
                    .map(|column| column.field_type.clone())
                    .unwrap_or_else(|| match root_field_type {
                        Some(ty) if *ty != ValueType::Unknown => ty.clone(),
                        _ => ValueType::Dynamic,
                    })
            }
        }
        Expr::Parameter(_) | Expr::Wildcard => ValueType::Unknown,
        Expr::Literal(lit) => match lit {
            Literal::Duration(_) => ValueType::Duration,
            Literal::Null => ValueType::Unknown,
            Literal::String(_) => root_field_type
                .filter(|ty| **ty != ValueType::Unknown)
                .cloned()
                .unwrap_or(ValueType::String),
            Literal::Timestamp(_) => root_field_type
                .filter(|ty| **ty != ValueType::Unknown)
                .cloned()
                .unwrap_or(ValueType::Timestamp),
            Literal::Dynamic(_) => root_field_type
                .filter(|ty| **ty != ValueType::Unknown)
                .cloned()
                .unwrap_or(ValueType::Dynamic),
            Literal::Integer(_) => root_field_type
                .filter(|ty| **ty != ValueType::Unknown)
                .cloned()
                .unwrap_or(ValueType::Int),
            Literal::Float(_) => root_field_type
                .filter(|ty| **ty != ValueType::Unknown)
                .cloned()
                .unwrap_or(ValueType::Float),
            Literal::Bool(_) => root_field_type
                .filter(|ty| **ty != ValueType::Unknown)
                .cloned()
                .unwrap_or(ValueType::Bool),
        },
        Expr::UnaryOp { op, expr: inner } => match op {
            UnaryOp::Not => ValueType::Bool,
            UnaryOp::Neg => {
                infer_expr_value_type(inner, None, input_columns, target, next_depth, max_depth)
            }
        },
        Expr::BinaryOp { left, op, right } => {
            if matches!(op, BinOp::Eq | BinOp::Neq) && (is_null_expr(left) || is_null_expr(right)) {
                return ValueType::Bool;
            }
            match op {
                BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Mod => {
                    let left_ty = infer_expr_value_type(
                        left,
                        None,
                        input_columns,
                        target,
                        next_depth,
                        max_depth,
                    );
                    let right_ty = infer_expr_value_type(
                        right,
                        None,
                        input_columns,
                        target,
                        next_depth,
                        max_depth,
                    );
                    match op {
                        BinOp::Add
                            if (left_ty == ValueType::Timestamp
                                && right_ty == ValueType::Duration)
                                || (left_ty == ValueType::Duration
                                    && right_ty == ValueType::Timestamp) =>
                        {
                            ValueType::Timestamp
                        }
                        BinOp::Sub
                            if left_ty == ValueType::Timestamp
                                && right_ty == ValueType::Duration =>
                        {
                            ValueType::Timestamp
                        }
                        BinOp::Sub
                            if left_ty == ValueType::Timestamp
                                && right_ty == ValueType::Timestamp =>
                        {
                            ValueType::Duration
                        }
                        _ => {
                            if left_ty.is_numeric() && right_ty.is_numeric() {
                                crate::ir::numeric_binary_type(op, &left_ty, &right_ty, target)
                            } else if let Some(ty) = root_field_type.filter(|ty| ty.is_numeric()) {
                                ty.clone()
                            } else {
                                ValueType::Unknown
                            }
                        }
                    }
                }
                _ => ValueType::Bool,
            }
        }
        Expr::InList { .. } | Expr::Between { .. } => ValueType::Bool,
        Expr::Function { name, args } => {
            let Some(signature) = function_signature(name) else {
                return ValueType::Unknown;
            };
            match &signature.returns {
                crate::functions::ReturnType::Fixed(value_type) => value_type.clone(),
                crate::functions::ReturnType::Arg(index) => args
                    .get(*index)
                    .map(|arg| {
                        infer_expr_value_type(
                            arg,
                            None,
                            input_columns,
                            target,
                            next_depth,
                            max_depth,
                        )
                    })
                    .unwrap_or(ValueType::Unknown),
                crate::functions::ReturnType::CommonFrom(start) => args
                    .get(*start..)
                    .and_then(|slice| {
                        let first = slice.first()?;
                        let mut acc = infer_expr_value_type(
                            first,
                            None,
                            input_columns,
                            target,
                            next_depth,
                            max_depth,
                        );
                        for arg in &slice[1..] {
                            let ty = infer_expr_value_type(
                                arg,
                                None,
                                input_columns,
                                target,
                                next_depth,
                                max_depth,
                            );
                            acc = crate::ir::common_value_type(&acc, &ty)?;
                        }
                        Some(acc)
                    })
                    .unwrap_or(ValueType::Unknown),
            }
        }
    }
}

fn render_expr_into_with_depth(
    expr: &Expr,
    root_field_type: Option<&ValueType>,
    span: Span,
    ctx: &mut RenderContext<'_>,
    alias: &str,
    input_columns: &[TypedColumn],
    depth: usize,
) -> Result<(), DiagnosticBundle> {
    ctx.budget.check().map_err(|error| error.bundle())?;
    if depth > ctx.max_expr_depth {
        return Err(LqlError::RecursionLimitExceeded {
            max_depth: ctx.max_expr_depth,
        }
        .bundle());
    }
    let next_depth = depth + 1;
    match expr {
        Expr::Alias { expr, .. } => render_expr_into_with_depth(
            expr,
            root_field_type,
            span,
            ctx,
            alias,
            input_columns,
            next_depth,
        ),
        Expr::Column(name) => {
            if name == "*" {
                ctx.push_char('*')
            } else if name.starts_with("attrs.")
                && !input_columns.iter().any(|column| column.name == *name)
            {
                render_attrs_column_into(name, alias, span, ctx)
            } else {
                ctx.push_str(alias)?;
                ctx.push_char('.')?;
                ctx.push_quoted_ident(name)
            }
        }
        Expr::Parameter(name) => Err(DiagnosticBundle::one(Diagnostic::error(
            "LQL103",
            format!("missing parameter '${name}'"),
            Some(span),
        ))),
        Expr::Literal(lit) => render_literal_into(lit, root_field_type, ctx),
        Expr::Wildcard => ctx.push_char('*'),
        Expr::UnaryOp { op, expr: inner } => {
            match op {
                UnaryOp::Not => ctx.push_str("NOT (")?,
                UnaryOp::Neg => ctx.push_str("-(")?,
            }
            render_expr_into_with_depth(
                inner,
                None,
                Span::empty(0),
                ctx,
                alias,
                input_columns,
                next_depth,
            )?;
            ctx.push_char(')')
        }
        Expr::BinaryOp { left, op, right } => {
            if matches!(op, BinOp::Eq | BinOp::Neq) && (is_null_expr(left) || is_null_expr(right)) {
                let value = if is_null_expr(left) { right } else { left };
                ctx.push_char('(')?;
                render_expr_into_with_depth(
                    value,
                    None,
                    Span::empty(0),
                    ctx,
                    alias,
                    input_columns,
                    next_depth,
                )?;
                ctx.push_str(if matches!(op, BinOp::Neq) {
                    " IS NOT NULL)"
                } else {
                    " IS NULL)"
                })?;
                return Ok(());
            }
            if is_simple_infix_binary(expr, ctx.target) {
                let mut spine: Vec<(BinOp, &Expr)> = vec![(*op, right.as_ref())];
                let mut cur_left: &Expr = left.as_ref();
                while is_simple_infix_binary(cur_left, ctx.target) {
                    if let Expr::BinaryOp {
                        left: next_left,
                        op: next_op,
                        right: next_right,
                    } = cur_left
                    {
                        if depth + spine.len() > ctx.max_expr_depth {
                            return Err(LqlError::RecursionLimitExceeded {
                                max_depth: ctx.max_expr_depth,
                            }
                            .bundle());
                        }
                        spine.push((*next_op, next_right.as_ref()));
                        cur_left = next_left.as_ref();
                    }
                }
                let leaf_depth = depth + spine.len();
                if leaf_depth > ctx.max_expr_depth {
                    return Err(LqlError::RecursionLimitExceeded {
                        max_depth: ctx.max_expr_depth,
                    }
                    .bundle());
                }
                for (bin_op, _) in &spine {
                    ctx.push_char('(')?;
                    if ctx.target == Target::PostgreSQL && *bin_op == BinOp::Div {
                        ctx.push_str("CAST(")?;
                    }
                }
                render_expr_into_with_depth(
                    cur_left,
                    None,
                    Span::empty(0),
                    ctx,
                    alias,
                    input_columns,
                    next_depth,
                )?;
                for (bin_op, rhs) in spine.into_iter().rev() {
                    if ctx.target == Target::PostgreSQL && bin_op == BinOp::Div {
                        ctx.push_str(" AS DOUBLE PRECISION) / ")?;
                    } else {
                        ctx.push_char(' ')?;
                        ctx.push_str(&bin_op.to_string())?;
                        ctx.push_char(' ')?;
                    }
                    render_expr_into_with_depth(
                        rhs,
                        None,
                        Span::empty(0),
                        ctx,
                        alias,
                        input_columns,
                        next_depth,
                    )?;
                    ctx.push_char(')')?;
                }
                return Ok(());
            }
            ctx.push_char('(')?;
            match op {
                BinOp::Contains | BinOp::Has => match ctx.target {
                    Target::DuckDB => {
                        ctx.push_str("contains(")?;
                        render_expr_into(left, None, Span::empty(0), ctx, alias, input_columns)?;
                        ctx.push_str(", ")?;
                        render_expr_into(right, None, Span::empty(0), ctx, alias, input_columns)?;
                        ctx.push_char(')')?;
                    }
                    Target::ClickHouse => {
                        ctx.push_str("position(")?;
                        render_expr_into(left, None, Span::empty(0), ctx, alias, input_columns)?;
                        ctx.push_str(", ")?;
                        render_expr_into(right, None, Span::empty(0), ctx, alias, input_columns)?;
                        ctx.push_str(") > 0")?;
                    }
                    Target::PostgreSQL => {
                        ctx.push_str("POSITION(")?;
                        render_expr_into(right, None, Span::empty(0), ctx, alias, input_columns)?;
                        ctx.push_str(" IN ")?;
                        render_expr_into(left, None, Span::empty(0), ctx, alias, input_columns)?;
                        ctx.push_str(") > 0")?;
                    }
                },
                BinOp::StartsWith => match ctx.target {
                    Target::DuckDB | Target::PostgreSQL => {
                        ctx.push_str("starts_with(")?;
                        render_expr_into(left, None, Span::empty(0), ctx, alias, input_columns)?;
                        ctx.push_str(", ")?;
                        render_expr_into(right, None, Span::empty(0), ctx, alias, input_columns)?;
                        ctx.push_char(')')?;
                    }
                    Target::ClickHouse => {
                        ctx.push_str("startsWith(")?;
                        render_expr_into(left, None, Span::empty(0), ctx, alias, input_columns)?;
                        ctx.push_str(", ")?;
                        render_expr_into(right, None, Span::empty(0), ctx, alias, input_columns)?;
                        ctx.push_char(')')?;
                    }
                },
                BinOp::EndsWith => match ctx.target {
                    Target::DuckDB => {
                        ctx.push_str("ends_with(")?;
                        render_expr_into(left, None, Span::empty(0), ctx, alias, input_columns)?;
                        ctx.push_str(", ")?;
                        render_expr_into(right, None, Span::empty(0), ctx, alias, input_columns)?;
                        ctx.push_char(')')?;
                    }
                    Target::ClickHouse => {
                        ctx.push_str("endsWith(")?;
                        render_expr_into(left, None, Span::empty(0), ctx, alias, input_columns)?;
                        ctx.push_str(", ")?;
                        render_expr_into(right, None, Span::empty(0), ctx, alias, input_columns)?;
                        ctx.push_char(')')?;
                    }
                    Target::PostgreSQL => {
                        ctx.push_str("starts_with(reverse(")?;
                        render_expr_into(left, None, Span::empty(0), ctx, alias, input_columns)?;
                        ctx.push_str("), reverse(")?;
                        render_expr_into(right, None, Span::empty(0), ctx, alias, input_columns)?;
                        ctx.push_str("))")?;
                    }
                },
                BinOp::Matches | BinOp::NotMatches => match ctx.target {
                    Target::DuckDB => {
                        if matches!(op, BinOp::NotMatches) {
                            ctx.push_str("NOT ")?;
                        }
                        ctx.push_str("regexp_matches(")?;
                        render_expr_into(left, None, Span::empty(0), ctx, alias, input_columns)?;
                        ctx.push_str(", ")?;
                        render_expr_into(right, None, Span::empty(0), ctx, alias, input_columns)?;
                        ctx.push_char(')')?;
                    }
                    Target::ClickHouse => {
                        if matches!(op, BinOp::NotMatches) {
                            ctx.push_str("NOT ")?;
                        }
                        ctx.push_str("match(")?;
                        render_expr_into(left, None, Span::empty(0), ctx, alias, input_columns)?;
                        ctx.push_str(", ")?;
                        render_expr_into(right, None, Span::empty(0), ctx, alias, input_columns)?;
                        ctx.push_char(')')?;
                    }
                    Target::PostgreSQL => {
                        render_expr_into(left, None, Span::empty(0), ctx, alias, input_columns)?;
                        ctx.push_str(if matches!(op, BinOp::NotMatches) {
                            " !~ "
                        } else {
                            " ~ "
                        })?;
                        render_expr_into(right, None, Span::empty(0), ctx, alias, input_columns)?;
                    }
                },
                BinOp::Div if ctx.target == Target::PostgreSQL => {
                    ctx.push_str("CAST(")?;
                    render_expr_into(left, None, Span::empty(0), ctx, alias, input_columns)?;
                    ctx.push_str(" AS DOUBLE PRECISION) / ")?;
                    render_expr_into(right, None, Span::empty(0), ctx, alias, input_columns)?;
                }
                BinOp::Mod if ctx.target == Target::PostgreSQL => {
                    let result_type = infer_expr_value_type(
                        expr,
                        root_field_type,
                        input_columns,
                        ctx.target,
                        depth,
                        ctx.max_expr_depth,
                    );
                    match result_type {
                        ValueType::Int => {
                            ctx.push_str("MOD(CAST(")?;
                            render_expr_into_with_depth(
                                left,
                                None,
                                Span::empty(0),
                                ctx,
                                alias,
                                input_columns,
                                next_depth,
                            )?;
                            ctx.push_str(" AS BIGINT), CAST(")?;
                            render_expr_into_with_depth(
                                right,
                                None,
                                Span::empty(0),
                                ctx,
                                alias,
                                input_columns,
                                next_depth,
                            )?;
                            ctx.push_str(" AS BIGINT))")?;
                        }
                        ValueType::Float => {
                            ctx.push_str("SELECT CASE WHEN v.x IS NULL OR v.y IS NULL THEN NULL::double precision WHEN v.y = 0.0::double precision THEN v.x / v.y WHEN v.x = 'NaN'::double precision OR v.y = 'NaN'::double precision OR ABS(v.x) = 'Infinity'::double precision THEN 'NaN'::double precision WHEN ABS(v.y) = 'Infinity'::double precision OR ABS(v.x) < ABS(v.y) THEN v.x WHEN ABS(v.y) < 1e299::double precision AND ABS(v.x) < ABS(v.y) * 67108864.0::double precision THEN CASE WHEN v.x < 0.0::double precision THEN -1.0::double precision ELSE 1.0::double precision END * CASE WHEN ABS(v.x) - ABS(v.y) < ABS(v.y) THEN ABS(v.x) - ABS(v.y) ELSE CASE WHEN (ABS(v.x) - TRUNC(ABS(v.x) / ABS(v.y)) * ((ABS(v.y) * 134217729.0::double precision) - ((ABS(v.y) * 134217729.0::double precision) - ABS(v.y)))) - TRUNC(ABS(v.x) / ABS(v.y)) * (ABS(v.y) - ((ABS(v.y) * 134217729.0::double precision) - ((ABS(v.y) * 134217729.0::double precision) - ABS(v.y)))) < 0.0::double precision THEN ((ABS(v.x) - TRUNC(ABS(v.x) / ABS(v.y)) * ((ABS(v.y) * 134217729.0::double precision) - ((ABS(v.y) * 134217729.0::double precision) - ABS(v.y)))) - TRUNC(ABS(v.x) / ABS(v.y)) * (ABS(v.y) - ((ABS(v.y) * 134217729.0::double precision) - ((ABS(v.y) * 134217729.0::double precision) - ABS(v.y))))) + ABS(v.y) ELSE (ABS(v.x) - TRUNC(ABS(v.x) / ABS(v.y)) * ((ABS(v.y) * 134217729.0::double precision) - ((ABS(v.y) * 134217729.0::double precision) - ABS(v.y)))) - TRUNC(ABS(v.x) / ABS(v.y)) * (ABS(v.y) - ((ABS(v.y) * 134217729.0::double precision) - ((ABS(v.y) * 134217729.0::double precision) - ABS(v.y)))) END END ELSE (WITH RECURSIVE __lql_m(r, y, yh, yl, ly, sc, it) AS (SELECT b.r0, b.y0, b.t - (b.t - b.y0), b.y0 - (b.t - (b.t - b.y0)), FLOOR(LN(b.y0) / LN(2.0::double precision)), b.sc, 0 FROM (SELECT ABS(v.x) * s.sc AS r0, ABS(v.y) * s.sc AS y0, ABS(v.y) * s.sc * 134217729.0::double precision AS t, s.sc FROM (SELECT CASE WHEN ABS(v.y) >= 1e299::double precision THEN POWER(2.0::double precision, -54.0::double precision) ELSE 1.0::double precision END AS sc) AS s) AS b UNION ALL SELECT CASE WHEN nr.r0 < 0.0::double precision THEN nr.r0 + ys.ys WHEN nr.r0 >= ys.ys THEN nr.r0 - ys.ys ELSE nr.r0 END, m.y, m.yh, m.yl, m.ly, m.sc, m.it + 1 FROM __lql_m AS m CROSS JOIN LATERAL (SELECT GREATEST(FLOOR(LN(m.r) / LN(2.0::double precision)) - m.ly - 23.0::double precision, 0.0::double precision) AS k) AS dk CROSS JOIN LATERAL (SELECT POWER(2.0::double precision, LEAST(dk.k, 1023.0::double precision)) AS p1, POWER(2.0::double precision, LEAST(GREATEST(dk.k - 1023.0::double precision, 0.0::double precision), 1023.0::double precision)) AS p2, POWER(2.0::double precision, GREATEST(dk.k - 2046.0::double precision, 0.0::double precision)) AS p3) AS pk CROSS JOIN LATERAL (SELECT m.y * pk.p1 * pk.p2 * pk.p3 AS ys, m.yh * pk.p1 * pk.p2 * pk.p3 AS yhs, m.yl * pk.p1 * pk.p2 * pk.p3 AS yls) AS ys CROSS JOIN LATERAL (SELECT TRUNC(m.r / ys.ys) AS q) AS qv CROSS JOIN LATERAL (SELECT CASE WHEN qv.q = 1.0::double precision THEN m.r - ys.ys ELSE (m.r - qv.q * ys.yhs) - qv.q * ys.yls END AS r0) AS nr WHERE m.r >= m.y AND m.it < 128) SELECT CASE WHEN v.x < 0.0::double precision THEN -(r / sc) ELSE r / sc END FROM __lql_m WHERE r < y OR it >= 128 LIMIT 1) END FROM (VALUES (CAST(")?;
                            render_expr_into_with_depth(
                                left,
                                None,
                                Span::empty(0),
                                ctx,
                                alias,
                                input_columns,
                                next_depth,
                            )?;
                            ctx.push_str(" AS DOUBLE PRECISION), CAST(")?;
                            render_expr_into_with_depth(
                                right,
                                None,
                                Span::empty(0),
                                ctx,
                                alias,
                                input_columns,
                                next_depth,
                            )?;
                            ctx.push_str(" AS DOUBLE PRECISION))) AS v(x, y)")?;
                        }
                        _ => {
                            ctx.push_str("MOD(CAST(")?;
                            render_expr_into_with_depth(
                                left,
                                None,
                                Span::empty(0),
                                ctx,
                                alias,
                                input_columns,
                                next_depth,
                            )?;
                            ctx.push_str(" AS NUMERIC), CAST(")?;
                            render_expr_into_with_depth(
                                right,
                                None,
                                Span::empty(0),
                                ctx,
                                alias,
                                input_columns,
                                next_depth,
                            )?;
                            ctx.push_str(" AS NUMERIC))")?;
                        }
                    }
                }
                _ => {
                    render_expr_into(left, None, Span::empty(0), ctx, alias, input_columns)?;
                    ctx.push_char(' ')?;
                    ctx.push_str(&op.to_string())?;
                    ctx.push_char(' ')?;
                    render_expr_into(right, None, Span::empty(0), ctx, alias, input_columns)?;
                }
            }
            ctx.push_char(')')
        }
        Expr::InList {
            expr: value,
            values,
            negated,
        } => {
            // ClickHouse's default `transform_null_in = 0` treats NULL in an IN/NOT IN
            // tuple as non-matching instead of applying SQL three-valued logic.
            let wrap_ch_null = ctx.target == Target::ClickHouse && values.iter().any(is_null_expr);
            if wrap_ch_null {
                ctx.push_char('(')?;
            }
            render_expr_into_with_depth(
                value,
                None,
                Span::empty(0),
                ctx,
                alias,
                input_columns,
                next_depth,
            )?;
            ctx.push_str(if *negated { " NOT IN (" } else { " IN (" })?;
            for (index, item) in values.iter().enumerate() {
                if index > 0 {
                    ctx.push_str(", ")?;
                }
                render_expr_into_with_depth(
                    item,
                    None,
                    Span::empty(0),
                    ctx,
                    alias,
                    input_columns,
                    next_depth,
                )?;
            }
            ctx.push_char(')')?;
            if wrap_ch_null {
                ctx.push_str(if *negated { " AND NULL)" } else { " OR NULL)" })?;
            }
            Ok(())
        }
        Expr::Between {
            expr: value,
            low,
            high,
            negated,
        } => {
            ctx.push_char('(')?;
            render_expr_into_with_depth(
                value,
                None,
                Span::empty(0),
                ctx,
                alias,
                input_columns,
                next_depth,
            )?;
            ctx.push_str(if *negated {
                " NOT BETWEEN "
            } else {
                " BETWEEN "
            })?;
            render_expr_into_with_depth(
                low,
                None,
                Span::empty(0),
                ctx,
                alias,
                input_columns,
                next_depth,
            )?;
            ctx.push_str(" AND ")?;
            render_expr_into_with_depth(
                high,
                None,
                Span::empty(0),
                ctx,
                alias,
                input_columns,
                next_depth,
            )?;
            ctx.push_char(')')
        }
        Expr::Function { name, args } => {
            let Some(signature) = function_signature(name) else {
                return Err(DiagnosticBundle::one(Diagnostic::error(
                    "LQL101",
                    format!("unknown function '{}'", name),
                    Some(span),
                )));
            };
            if !signature.arity.accepts(args.len()) {
                let error = crate::error::LqlError::Compile {
                    message: format!(
                        "{}() requires a valid argument count; received {}",
                        signature.name,
                        args.len()
                    ),
                    span: None,
                };
                return Err(DiagnosticBundle::one(Diagnostic::error(
                    "LQL104",
                    error.to_string(),
                    Some(span),
                )));
            }
            match signature.name {
                "if" => {
                    ctx.push_str("CASE WHEN ")?;
                    render_expr_into(&args[0], None, Span::empty(0), ctx, alias, input_columns)?;
                    ctx.push_str(" THEN ")?;
                    render_expr_into(&args[1], None, Span::empty(0), ctx, alias, input_columns)?;
                    ctx.push_str(" ELSE ")?;
                    render_expr_into(&args[2], None, Span::empty(0), ctx, alias, input_columns)?;
                    ctx.push_str(" END")
                }
                "ago" => {
                    match ctx.target {
                        Target::DuckDB => ctx.push_str("CAST(NOW() AS TIMESTAMP) - ")?,
                        Target::ClickHouse | Target::PostgreSQL => ctx.push_str("NOW() - ")?,
                    }
                    render_expr_into(&args[0], None, Span::empty(0), ctx, alias, input_columns)
                }
                "tolower" => {
                    render_unary_fn_into("LOWER(", &args[0], ")", ctx, alias, input_columns)
                }
                "toupper" => {
                    render_unary_fn_into("UPPER(", &args[0], ")", ctx, alias, input_columns)
                }
                "strlen" => {
                    let prefix = match ctx.target {
                        Target::ClickHouse => "lengthUTF8(",
                        Target::DuckDB | Target::PostgreSQL => "LENGTH(",
                    };
                    render_unary_fn_into(prefix, &args[0], ")", ctx, alias, input_columns)
                }
                "trim" => render_unary_fn_into("TRIM(", &args[0], ")", ctx, alias, input_columns),
                "substring" => {
                    let prefix = match ctx.target {
                        Target::DuckDB => "SUBSTRING(",
                        Target::ClickHouse => "substringUTF8(",
                        Target::PostgreSQL => "SUBSTR(",
                    };
                    render_args_fn_into(prefix, args, ctx, alias, input_columns)
                }
                "typeof" => render_typeof_into(&args[0], ctx, alias, input_columns),
                "replace" => {
                    let prefix = match ctx.target {
                        Target::DuckDB | Target::PostgreSQL => "REPLACE(",
                        Target::ClickHouse => "replaceAll(",
                    };
                    render_args_fn_into(prefix, args, ctx, alias, input_columns)
                }
                "to_string" => match ctx.target {
                    Target::DuckDB => render_unary_fn_into(
                        "CAST(",
                        &args[0],
                        " AS VARCHAR)",
                        ctx,
                        alias,
                        input_columns,
                    ),
                    Target::ClickHouse => {
                        render_unary_fn_into("toString(", &args[0], ")", ctx, alias, input_columns)
                    }
                    Target::PostgreSQL => render_unary_fn_into(
                        "CAST(",
                        &args[0],
                        " AS TEXT)",
                        ctx,
                        alias,
                        input_columns,
                    ),
                },
                "to_int" => match ctx.target {
                    Target::DuckDB | Target::PostgreSQL => render_unary_fn_into(
                        "CAST(",
                        &args[0],
                        " AS BIGINT)",
                        ctx,
                        alias,
                        input_columns,
                    ),
                    Target::ClickHouse => {
                        render_unary_fn_into("toInt64(", &args[0], ")", ctx, alias, input_columns)
                    }
                },
                "to_float" => match ctx.target {
                    Target::DuckDB => render_unary_fn_into(
                        "CAST(",
                        &args[0],
                        " AS DOUBLE)",
                        ctx,
                        alias,
                        input_columns,
                    ),
                    Target::ClickHouse => {
                        render_unary_fn_into("toFloat64(", &args[0], ")", ctx, alias, input_columns)
                    }
                    Target::PostgreSQL => render_unary_fn_into(
                        "CAST(",
                        &args[0],
                        " AS DOUBLE PRECISION)",
                        ctx,
                        alias,
                        input_columns,
                    ),
                },
                "abs" => render_unary_fn_into("ABS(", &args[0], ")", ctx, alias, input_columns),
                "round" => {
                    if ctx.target == Target::PostgreSQL && args.len() == 2 {
                        ctx.push_str("CAST(ROUND(CAST(")?;
                        render_expr_into(
                            &args[0],
                            None,
                            Span::empty(0),
                            ctx,
                            alias,
                            input_columns,
                        )?;
                        ctx.push_str(" AS NUMERIC), CAST(")?;
                        render_expr_into(
                            &args[1],
                            None,
                            Span::empty(0),
                            ctx,
                            alias,
                            input_columns,
                        )?;
                        ctx.push_str(" AS INTEGER)) AS DOUBLE PRECISION)")
                    } else {
                        render_args_fn_into("ROUND(", args, ctx, alias, input_columns)
                    }
                }
                "floor" => render_unary_fn_into("FLOOR(", &args[0], ")", ctx, alias, input_columns),
                "ceil" => render_unary_fn_into("CEIL(", &args[0], ")", ctx, alias, input_columns),
                "sqrt" => render_unary_fn_into("SQRT(", &args[0], ")", ctx, alias, input_columns),
                "log" => {
                    let prefix = match ctx.target {
                        Target::DuckDB | Target::PostgreSQL => "LN(",
                        Target::ClickHouse => "log(",
                    };
                    render_unary_fn_into(prefix, &args[0], ")", ctx, alias, input_columns)
                }
                "coalesce" => render_args_fn_into("COALESCE(", args, ctx, alias, input_columns),
                "now" => match ctx.target {
                    Target::DuckDB => ctx.push_str("CAST(NOW() AS TIMESTAMP)"),
                    _ => ctx.push_str("NOW()"),
                },
                "isempty" => {
                    ctx.push_str("(COALESCE(")?;
                    render_expr_into(&args[0], None, Span::empty(0), ctx, alias, input_columns)?;
                    ctx.push_str(", '') = '')")
                }
                "isnotempty" => {
                    ctx.push_str("(COALESCE(")?;
                    render_expr_into(&args[0], None, Span::empty(0), ctx, alias, input_columns)?;
                    ctx.push_str(", '') != '')")
                }
                "array_length" => {
                    let prefix = match ctx.target {
                        Target::DuckDB => "ARRAY_LENGTH(",
                        Target::ClickHouse => "length(",
                        Target::PostgreSQL => "CARDINALITY(",
                    };
                    render_unary_fn_into(prefix, &args[0], ")", ctx, alias, input_columns)
                }
                "split" => match ctx.target {
                    Target::DuckDB => {
                        ctx.push_str("STRING_SPLIT(")?;
                        render_expr_into(
                            &args[0],
                            None,
                            Span::empty(0),
                            ctx,
                            alias,
                            input_columns,
                        )?;
                        ctx.push_str(", ")?;
                        render_expr_into(
                            &args[1],
                            None,
                            Span::empty(0),
                            ctx,
                            alias,
                            input_columns,
                        )?;
                        ctx.push_char(')')
                    }
                    Target::ClickHouse => {
                        ctx.push_str("if(isNull(")?;
                        render_expr_into(
                            &args[0],
                            None,
                            Span::empty(0),
                            ctx,
                            alias,
                            input_columns,
                        )?;
                        ctx.push_str(") OR isNull(")?;
                        render_expr_into(
                            &args[1],
                            None,
                            Span::empty(0),
                            ctx,
                            alias,
                            input_columns,
                        )?;
                        ctx.push_str("), emptyArrayString(), splitByString(ifNull(")?;
                        render_expr_into(
                            &args[1],
                            None,
                            Span::empty(0),
                            ctx,
                            alias,
                            input_columns,
                        )?;
                        ctx.push_str(", ''), ifNull(")?;
                        render_expr_into(
                            &args[0],
                            None,
                            Span::empty(0),
                            ctx,
                            alias,
                            input_columns,
                        )?;
                        ctx.push_str(", '')))")
                    }
                    Target::PostgreSQL => {
                        ctx.push_str("string_to_array(")?;
                        render_expr_into(
                            &args[0],
                            None,
                            Span::empty(0),
                            ctx,
                            alias,
                            input_columns,
                        )?;
                        ctx.push_str(", ")?;
                        render_expr_into(
                            &args[1],
                            None,
                            Span::empty(0),
                            ctx,
                            alias,
                            input_columns,
                        )?;
                        ctx.push_char(')')
                    }
                },
                "bin" => match ctx.target {
                    Target::DuckDB => {
                        ctx.push_str("time_bucket(")?;
                        render_expr_into(
                            &args[1],
                            None,
                            Span::empty(0),
                            ctx,
                            alias,
                            input_columns,
                        )?;
                        ctx.push_str(", ")?;
                        render_expr_into(
                            &args[0],
                            None,
                            Span::empty(0),
                            ctx,
                            alias,
                            input_columns,
                        )?;
                        ctx.push_char(')')
                    }
                    Target::ClickHouse => {
                        ctx.push_str("toStartOfInterval(")?;
                        render_expr_into(
                            &args[0],
                            None,
                            Span::empty(0),
                            ctx,
                            alias,
                            input_columns,
                        )?;
                        ctx.push_str(", ")?;
                        render_expr_into(
                            &args[1],
                            None,
                            Span::empty(0),
                            ctx,
                            alias,
                            input_columns,
                        )?;
                        ctx.push_char(')')
                    }
                    Target::PostgreSQL => {
                        ctx.push_str("date_bin(")?;
                        render_expr_into(
                            &args[1],
                            None,
                            Span::empty(0),
                            ctx,
                            alias,
                            input_columns,
                        )?;
                        ctx.push_str(", ")?;
                        render_expr_into(
                            &args[0],
                            None,
                            Span::empty(0),
                            ctx,
                            alias,
                            input_columns,
                        )?;
                        ctx.push_str(", TIMESTAMP 'epoch')")
                    }
                },
                _ => Err(DiagnosticBundle::one(Diagnostic::error(
                    "LQL101",
                    format!("function '{}' cannot be rendered for this target", name),
                    Some(span),
                ))),
            }
        }
    }
}

fn render_unary_fn_into(
    prefix: &str,
    arg: &Expr,
    suffix: &str,
    ctx: &mut RenderContext<'_>,
    alias: &str,
    input_columns: &[TypedColumn],
) -> Result<(), DiagnosticBundle> {
    ctx.push_str(prefix)?;
    render_expr_into(arg, None, Span::empty(0), ctx, alias, input_columns)?;
    ctx.push_str(suffix)
}

fn render_args_fn_into(
    prefix: &str,
    args: &[Expr],
    ctx: &mut RenderContext<'_>,
    alias: &str,
    input_columns: &[TypedColumn],
) -> Result<(), DiagnosticBundle> {
    ctx.push_str(prefix)?;
    for (index, arg) in args.iter().enumerate() {
        if index > 0 {
            ctx.push_str(", ")?;
        }
        render_expr_into(arg, None, Span::empty(0), ctx, alias, input_columns)?;
    }
    ctx.push_char(')')
}

fn render_typeof_into(
    arg: &Expr,
    ctx: &mut RenderContext<'_>,
    alias: &str,
    input_columns: &[TypedColumn],
) -> Result<(), DiagnosticBundle> {
    let push_type_expr = |ctx: &mut RenderContext<'_>| -> Result<(), DiagnosticBundle> {
        match ctx.target {
            Target::DuckDB => {
                render_unary_fn_into("LOWER(TYPEOF(", arg, "))", ctx, alias, input_columns)
            }
            Target::ClickHouse => render_unary_fn_into(
                "lower(replaceRegexpOne(replaceRegexpOne(toTypeName(",
                arg,
                "), '^LowCardinality\\\\((.*)\\\\)$', '\\\\1'), '^Nullable\\\\((.*)\\\\)$', '\\\\1'))",
                ctx,
                alias,
                input_columns,
            ),
            Target::PostgreSQL => render_unary_fn_into(
                "LOWER(CAST(pg_typeof(",
                arg,
                ") AS TEXT))",
                ctx,
                alias,
                input_columns,
            ),
        }
    };

    match ctx.target {
        Target::DuckDB => {
            ctx.push_str("CASE WHEN ")?;
            push_type_expr(ctx)?;
            ctx.push_str(" LIKE '%[]' OR ")?;
            push_type_expr(ctx)?;
            ctx.push_str(" LIKE 'array%' OR ")?;
            push_type_expr(ctx)?;
            ctx.push_str(" LIKE 'list%' THEN 'array' WHEN ")?;
            push_type_expr(ctx)?;
            ctx.push_str(" = 'boolean' THEN 'bool' WHEN ")?;
            push_type_expr(ctx)?;
            ctx.push_str(" IN ('tinyint', 'smallint', 'integer', 'bigint', 'hugeint', 'utinyint', 'usmallint', 'uinteger', 'ubigint', 'uhugeint') THEN 'int' WHEN ")?;
            push_type_expr(ctx)?;
            ctx.push_str(" IN ('float', 'double') THEN 'float' WHEN ")?;
            push_type_expr(ctx)?;
            ctx.push_str(" LIKE 'decimal%' THEN 'decimal' WHEN ")?;
            push_type_expr(ctx)?;
            ctx.push_str(" = 'varchar' THEN 'string' WHEN ")?;
            push_type_expr(ctx)?;
            ctx.push_str(" LIKE 'timestamp%' OR ")?;
            push_type_expr(ctx)?;
            ctx.push_str(" = 'date' THEN 'timestamp' WHEN ")?;
            push_type_expr(ctx)?;
            ctx.push_str(" = 'interval' THEN 'duration' WHEN ")?;
            push_type_expr(ctx)?;
            ctx.push_str(" = 'json' THEN 'json' WHEN ")?;
            push_type_expr(ctx)?;
            ctx.push_str(" LIKE 'struct%' OR ")?;
            push_type_expr(ctx)?;
            ctx.push_str(" LIKE 'map%' THEN 'object' WHEN ")?;
            push_type_expr(ctx)?;
            ctx.push_str(" IN ('sqlnull', '\"null\"', 'null') THEN 'unknown' ELSE ")?;
            push_type_expr(ctx)?;
            ctx.push_str(" END")
        }
        Target::ClickHouse => {
            ctx.push_str("CASE WHEN ")?;
            push_type_expr(ctx)?;
            ctx.push_str(" LIKE 'array(%' THEN 'array' WHEN ")?;
            push_type_expr(ctx)?;
            ctx.push_str(" = 'bool' THEN 'bool' WHEN ")?;
            push_type_expr(ctx)?;
            ctx.push_str(" IN ('int8', 'int16', 'int32', 'int64', 'int128', 'int256', 'uint8', 'uint16', 'uint32', 'uint64', 'uint128', 'uint256') THEN 'int' WHEN ")?;
            push_type_expr(ctx)?;
            ctx.push_str(" IN ('float32', 'float64') THEN 'float' WHEN ")?;
            push_type_expr(ctx)?;
            ctx.push_str(" LIKE 'decimal%' THEN 'decimal' WHEN ")?;
            push_type_expr(ctx)?;
            ctx.push_str(" IN ('string', 'uuid') OR ")?;
            push_type_expr(ctx)?;
            ctx.push_str(" LIKE 'fixedstring%' THEN 'string' WHEN ")?;
            push_type_expr(ctx)?;
            ctx.push_str(" LIKE 'datetime%' OR ")?;
            push_type_expr(ctx)?;
            ctx.push_str(" IN ('date', 'date32') THEN 'timestamp' WHEN ")?;
            push_type_expr(ctx)?;
            ctx.push_str(" LIKE 'interval%' THEN 'duration' WHEN ")?;
            push_type_expr(ctx)?;
            ctx.push_str(" = 'json' OR ")?;
            push_type_expr(ctx)?;
            ctx.push_str(" LIKE 'object%' THEN 'json' WHEN ")?;
            push_type_expr(ctx)?;
            ctx.push_str(" LIKE 'map(%' OR ")?;
            push_type_expr(ctx)?;
            ctx.push_str(" LIKE 'tuple(%' THEN 'object' WHEN ")?;
            push_type_expr(ctx)?;
            ctx.push_str(" = 'nothing' THEN 'unknown' ELSE ")?;
            push_type_expr(ctx)?;
            ctx.push_str(" END")
        }
        Target::PostgreSQL => {
            ctx.push_str("CASE WHEN ")?;
            push_type_expr(ctx)?;
            ctx.push_str(" LIKE '%[]' THEN 'array' WHEN ")?;
            push_type_expr(ctx)?;
            ctx.push_str(" = 'boolean' THEN 'bool' WHEN ")?;
            push_type_expr(ctx)?;
            ctx.push_str(" IN ('smallint', 'integer', 'bigint') THEN 'int' WHEN ")?;
            push_type_expr(ctx)?;
            ctx.push_str(" IN ('real', 'double precision') THEN 'float' WHEN ")?;
            push_type_expr(ctx)?;
            ctx.push_str(" LIKE 'numeric%' THEN 'decimal' WHEN ")?;
            push_type_expr(ctx)?;
            ctx.push_str(" IN ('text', 'bpchar', 'name', 'uuid') OR ")?;
            push_type_expr(ctx)?;
            ctx.push_str(" LIKE 'character%' THEN 'string' WHEN ")?;
            push_type_expr(ctx)?;
            ctx.push_str(" LIKE 'timestamp%' OR ")?;
            push_type_expr(ctx)?;
            ctx.push_str(" = 'date' THEN 'timestamp' WHEN ")?;
            push_type_expr(ctx)?;
            ctx.push_str(" = 'interval' THEN 'duration' WHEN ")?;
            push_type_expr(ctx)?;
            ctx.push_str(" IN ('json', 'jsonb') THEN 'json' WHEN ")?;
            push_type_expr(ctx)?;
            ctx.push_str(" IN ('record', 'hstore') THEN 'object' ELSE ")?;
            push_type_expr(ctx)?;
            ctx.push_str(" END")
        }
    }
}

fn render_projection_values_into(
    expressions: &[TypedExpr],
    input_columns: &[TypedColumn],
    columns: &[TypedColumn],
    ctx: &mut RenderContext<'_>,
) -> Result<(), DiagnosticBundle> {
    let input_column_count = input_columns.len();
    let mut column_index = 0usize;
    for (index, expression) in expressions.iter().enumerate() {
        if index > 0 {
            ctx.push_str(", ")?;
        }
        render_typed_expr_into(expression, ctx, "q", input_columns)?;
        if expression.expr.is_wildcard() {
            column_index = column_index.saturating_add(input_column_count);
        } else {
            if let Some(column) = columns.get(column_index) {
                ctx.push_str(" AS ")?;
                ctx.push_quoted_ident(&column.name)?;
            }
            column_index = column_index.saturating_add(1);
        }
    }
    Ok(())
}

fn render_literal_into(
    lit: &Literal,
    ty: Option<&ValueType>,
    ctx: &mut RenderContext<'_>,
) -> Result<(), DiagnosticBundle> {
    if let Literal::Duration(duration) = lit {
        return render_duration_into(duration, ctx);
    }
    if matches!(lit, Literal::Null) {
        return ctx.push_str("NULL");
    }
    let (value, inferred) = match lit {
        Literal::String(s) => (json!(s), ValueType::String),
        Literal::Timestamp(s) => (json!(s), ValueType::Timestamp),
        Literal::Dynamic(value) => (value.clone(), ValueType::Dynamic),
        Literal::Integer(n) => (json!(n), ValueType::Int),
        Literal::Float(n) => {
            if !n.is_finite() {
                return Err(DiagnosticBundle::one(Diagnostic::error(
                    "LQL200",
                    format!("float literal '{n}' must be finite"),
                    Some(Span::empty(0)),
                )));
            }
            (json!(n), ValueType::Float)
        }
        Literal::Bool(b) => (json!(b), ValueType::Bool),
        Literal::Null | Literal::Duration(_) => unreachable!("null and duration handled above"),
    };
    let bound_type = match ty {
        Some(explicit) if *explicit != ValueType::Unknown => explicit.clone(),
        _ => inferred,
    };
    ctx.push_bind(bound_type, value)
}

fn render_duration_into(
    duration: &crate::ast::Duration,
    ctx: &mut RenderContext<'_>,
) -> Result<(), DiagnosticBundle> {
    if duration.value > i64::MAX as u64 {
        return Err(DiagnosticBundle::one(Diagnostic::error(
            "LQL104",
            format!(
                "duration value {} exceeds maximum supported 64-bit signed integer",
                duration.value
            ),
            Some(Span::empty(0)),
        )));
    }
    match ctx.target {
        Target::DuckDB | Target::PostgreSQL => {
            let unit = match duration.unit {
                crate::ast::DurationUnit::Milliseconds => "millisecond",
                crate::ast::DurationUnit::Seconds => "second",
                crate::ast::DurationUnit::Minutes => "minute",
                crate::ast::DurationUnit::Hours => "hour",
                crate::ast::DurationUnit::Days => "day",
                crate::ast::DurationUnit::Weeks => "week",
            };
            ctx.push_char('(')?;
            ctx.push_bind(ValueType::Duration, json!(duration.value))?;
            ctx.push_str(" * INTERVAL '1 ")?;
            ctx.push_str(unit)?;
            ctx.push_str("')")
        }
        Target::ClickHouse => {
            let function = match duration.unit {
                crate::ast::DurationUnit::Milliseconds => "toIntervalMillisecond",
                crate::ast::DurationUnit::Seconds => "toIntervalSecond",
                crate::ast::DurationUnit::Minutes => "toIntervalMinute",
                crate::ast::DurationUnit::Hours => "toIntervalHour",
                crate::ast::DurationUnit::Days => "toIntervalDay",
                crate::ast::DurationUnit::Weeks => "toIntervalWeek",
            };
            ctx.push_str(function)?;
            ctx.push_char('(')?;
            ctx.push_bind(ValueType::Duration, json!(duration.value))?;
            ctx.push_char(')')
        }
    }
}
fn clickhouse_type(ty: &ValueType) -> &'static str {
    match ty {
        ValueType::Bool => "Bool",
        ValueType::Int | ValueType::Duration => "Int64",
        ValueType::Float | ValueType::Decimal => "Float64",
        ValueType::Timestamp => "DateTime64(3)",
        _ => "String",
    }
}

/// Compatibility wrapper. New callers should use parse -> analyze -> render.
pub fn compile(
    pipeline: &crate::ast::Pipeline,
    target: Target,
    schema: &crate::schema::Schema,
) -> Result<String, crate::error::LqlError> {
    compile_with_policy(pipeline, target, schema, crate::ir::QueryPolicy::default())
}

/// Policy-aware compatibility compiler: analyze with an explicit policy, render,
/// then inline bind parameters into a SQL string.
pub fn compile_with_policy(
    pipeline: &crate::ast::Pipeline,
    target: Target,
    schema: &crate::schema::Schema,
    policy: crate::ir::QueryPolicy,
) -> Result<String, crate::error::LqlError> {
    let mut budget = CompileBudget::from_timeout_ms(policy.max_time_ms);
    let limits = RenderLimits::from_policy(&policy);
    let typed = crate::ir::analyze_borrowed(
        pipeline,
        schema,
        target,
        &policy,
        "0.1",
        None,
        "",
        &[],
        None,
        None,
        &mut budget,
    )
    .map_err(|d| crate::error::LqlError::Compile {
        message: d.to_string(),
        span: d.diagnostics.first().and_then(|d| d.primary_span),
    })?;
    let optimized = crate::optimize::optimize_with_budget(&typed, &mut budget).map_err(|d| {
        crate::error::LqlError::Compile {
            message: d.to_string(),
            span: d.diagnostics.first().and_then(|d| d.primary_span),
        }
    })?;
    let plan =
        render_with_limits_and_budget(&optimized, target, limits, &mut budget).map_err(|d| {
            crate::error::LqlError::Compile {
                message: d.to_string(),
                span: d.diagnostics.first().and_then(|d| d.primary_span),
            }
        })?;
    Ok(inline_parameters(&plan))
}

/// Locate the first occurrence of `marker` outside single-quoted, double-quoted,
/// and backtick-quoted SQL regions. Doubled quotes (`''`, `""`, `` `` ``) are
/// respected in all dialects, and backslash escapes (`\'`, `\\`, etc.) are
/// respected inside single-quoted literals for ClickHouse.
fn find_unquoted_marker(sql: &str, marker: &str, target: Target) -> Option<usize> {
    if marker.is_empty() {
        return None;
    }
    let bytes = sql.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\'' => {
                i += 1;
                while i < bytes.len() {
                    if target == Target::ClickHouse && bytes[i] == b'\\' {
                        i += 1;
                        if i < bytes.len() {
                            let ch_len = sql[i..].chars().next().map_or(1, char::len_utf8);
                            i += ch_len;
                        }
                        continue;
                    }
                    if bytes[i] == b'\'' {
                        if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                            i += 2;
                            continue;
                        }
                        i += 1;
                        break;
                    }
                    i += 1;
                }
            }
            b'"' | b'`' => {
                let quote = bytes[i];
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == quote {
                        if i + 1 < bytes.len() && bytes[i + 1] == quote {
                            i += 2;
                            continue;
                        }
                        i += 1;
                        break;
                    }
                    i += 1;
                }
            }
            _ => {
                if sql[i..].starts_with(marker) {
                    let boundary_ok = target != Target::PostgreSQL
                        || bytes
                            .get(i + marker.len())
                            .is_none_or(|b| !b.is_ascii_digit());
                    if boundary_ok {
                        return Some(i);
                    }
                }
                let ch_len = sql[i..].chars().next().map_or(1, char::len_utf8);
                i += ch_len;
            }
        }
    }
    None
}

/// Substitute bind placeholders with their inlined, dialect-escaped values in
/// a single left-to-right pass. Values are appended to a fresh buffer and are
/// therefore never re-scanned, so an inlined value that itself contains a
/// placeholder token (e.g. `?` or `$1`) cannot corrupt later substitutions.
pub fn inline_parameters(plan: &CompiledQuery) -> String {
    fn inline_value(target: Target, parameter: &BoundValue) -> String {
        match &parameter.value {
            Value::String(s) => {
                // Use the shared, dialect-aware escaping helper so ClickHouse
                // backslash/control-character escaping cannot drift from the
                // renderer's own string-literal rules.
                quote_string_literal(s, target)
            }
            Value::Object(_) | Value::Array(_) => {
                let serialized = parameter.value.to_string();
                quote_string_literal(&serialized, target)
            }
            Value::Null => "NULL".to_string(),
            other => other.to_string(),
        }
    }

    let mut sql = String::with_capacity(plan.sql.len());
    let mut rest = plan.sql.as_str();

    for (index, parameter) in plan.parameters.iter().enumerate() {
        // Each marker is located exactly once, outside quoted SQL regions, in
        // the original SQL. The inlined value is appended to `sql` and never
        // becomes search input again, so a value containing a later marker
        // token cannot consume that binding.
        let marker = match plan.target {
            Target::DuckDB => "?".to_string(),
            Target::ClickHouse => format!(
                "{{p{}:{}}}",
                index,
                clickhouse_type(&parameter.logical_type)
            ),
            Target::PostgreSQL => format!("${}", index + 1),
        };
        let Some(start) = find_unquoted_marker(rest, &marker, plan.target) else {
            // No matching placeholder remains; keep the rest of the SQL verbatim.
            break;
        };
        sql.push_str(&rest[..start]);
        sql.push_str(&inline_value(plan.target, parameter));
        rest = &rest[start + marker.len()..];
    }
    sql.push_str(rest);
    sql
}

fn is_null_expr(expr: &Expr) -> bool {
    matches!(expr, Expr::Literal(Literal::Null))
}

fn is_simple_infix_binary(expr: &Expr, target: Target) -> bool {
    matches!(
        expr,
        Expr::BinaryOp { left, op, right }
            if !matches!(
                op,
                BinOp::Contains
                    | BinOp::Has
                    | BinOp::StartsWith
                    | BinOp::EndsWith
                    | BinOp::Matches
                    | BinOp::NotMatches
            ) && !(target == Target::PostgreSQL && *op == BinOp::Mod)
                && !(matches!(op, BinOp::Eq | BinOp::Neq)
                    && (is_null_expr(left) || is_null_expr(right)))
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn string_literal_escaping_is_dialect_aware() {
        let inline_single = |target: Target, sql: &str, value: &str| {
            let plan = CompiledQuery {
                target,
                sql: sql.to_string(),
                parameters: vec![BoundValue {
                    logical_type: ValueType::String,
                    value: json!(value),
                }],
                output_schema: Vec::new(),
                language_version: "0.1".to_string(),
            };
            inline_parameters(&plan)
        };

        assert_eq!(
            inline_single(Target::DuckDB, "SELECT ?", "it's"),
            "SELECT 'it''s'"
        );
        assert_eq!(
            inline_single(Target::PostgreSQL, "SELECT $1", "it's"),
            "SELECT 'it''s'"
        );
        assert_eq!(
            inline_single(Target::ClickHouse, "SELECT {p0:String}", "it's"),
            "SELECT 'it\\'s'"
        );
        assert_eq!(
            inline_single(Target::ClickHouse, "SELECT {p0:String}", "\\'"),
            "SELECT '\\\\\\''"
        );
        assert_eq!(
            inline_single(Target::ClickHouse, "SELECT {p0:String}", "a\\nb"),
            "SELECT 'a\\\\nb'"
        );
        assert_eq!(
            inline_single(Target::ClickHouse, "SELECT {p0:String}", "a\nb"),
            "SELECT 'a\\nb'"
        );
    }

    #[test]
    fn inline_parameters_is_single_pass() {
        let bound = |value: Value| BoundValue {
            logical_type: ValueType::String,
            value,
        };
        let plan = CompiledQuery {
            target: Target::DuckDB,
            sql: "SELECT ? , ? , ?".to_string(),
            parameters: vec![
                bound(json!("?")),
                bound(json!("$1")),
                bound(json!("SENTINEL")),
            ],
            output_schema: Vec::new(),
            language_version: "0.1".to_string(),
        };
        assert_eq!(inline_parameters(&plan), "SELECT '?' , '$1' , 'SENTINEL'");
    }

    #[test]
    fn bundled_raw_message_mapping_extracts_json_field() {
        let pipeline = crate::parse("from events | project message").unwrap();
        let mut options = crate::ir::AnalysisOptions::duckdb();
        options.schema = crate::schema::Schema::loza_v1(Target::DuckDB);
        let typed = crate::ir::analyze(&pipeline, &options).unwrap();
        let optimized = crate::optimize::optimize(&typed);
        let sql = render(&optimized, Target::DuckDB).unwrap().sql;

        assert!(sql.contains(
            "CASE WHEN json_valid(\"events\".\"raw\") THEN json_extract_string(\"events\".\"raw\", '$.message') END AS \"message\""
        ));
        assert!(!sql.contains("\"events\".\"ts\""));
        assert!(!sql.contains("'$.attrs'"));
    }

    #[test]
    fn equal_name_raw_mapping_still_uses_schema_column_expression() {
        let document = serde_json::json!({
            "schema_version": "v1",
            "sources": {
                "events": {
                    "physical": "events",
                    "fields": [{
                        "name": "raw",
                        "field_type": "string",
                        "physical": {
                            "column": "raw",
                            "storage": "raw"
                        }
                    }]
                }
            }
        });
        let mut options = crate::ir::AnalysisOptions::duckdb();
        options.schema = crate::schema::Schema::from_document(&document, "events").unwrap();
        let pipeline = crate::parse("from events | project raw").unwrap();
        let typed = crate::ir::analyze(&pipeline, &options).unwrap();
        let sql = render(&typed, Target::DuckDB).unwrap().sql;

        assert!(sql.contains(
            "CASE WHEN json_valid(\"events\".\"raw\") THEN json_extract_string(\"events\".\"raw\", '$.raw') END AS \"raw\""
        ));
    }

    #[test]
    fn projection_only_collector_schema_emits_no_ts_or_raw_extractions() {
        let document = serde_json::json!({
            "schema_version": "v1",
            "sources": {
                "events": {
                    "physical": "events",
                    "fields": [
                        {"name": "timestamp", "field_type": "timestamp", "physical": {"column": "timestamp", "storage": "projection"}},
                        {"name": "level", "field_type": "string", "physical": {"column": "level", "storage": "projection"}},
                        {"name": "event", "field_type": "string", "physical": {"column": "event_name", "storage": "projection"}},
                        {"name": "collector", "field_type": "string", "physical": {"column": "collector", "storage": "projection"}},
                        {"name": "environment", "field_type": "string", "physical": {"column": "environment", "storage": "projection"}}
                    ]
                }
            }
        });
        let schema = crate::schema::Schema::from_document(&document, "events").unwrap();
        let plan = crate::render_query_with_options(
            "from events | where level = \"error\" | project timestamp, level",
            Target::DuckDB,
            &serde_json::Value::Null,
            &serde_json::json!({"collector": "acme", "environment": "prod"}),
            schema,
            crate::ir::QueryPolicy::default(),
        )
        .unwrap();

        assert!(!plan.sql.contains("\"events\".\"ts\""));
        assert!(!plan.sql.contains("json_extract_string"));
        assert!(!plan.sql.contains("event_name"));
    }

    #[test]
    fn inline_parameters_skips_quoted_identifiers_and_literals() {
        // DuckDB: double-quoted `?` identifier and single-quoted `'?'` literal.
        let duckdb_plan = CompiledQuery {
            target: Target::DuckDB,
            sql: r#"SELECT q."?", 'it''s ?', q."a""?""b" FROM events WHERE q."?" = ?"#.to_string(),
            parameters: vec![BoundValue {
                logical_type: ValueType::String,
                value: json!("value"),
            }],
            output_schema: Vec::new(),
            language_version: "0.1".to_string(),
        };
        assert_eq!(
            inline_parameters(&duckdb_plan),
            r#"SELECT q."?", 'it''s ?', q."a""?""b" FROM events WHERE q."?" = 'value'"#
        );

        // PostgreSQL: double-quoted `$1` identifier and `$10` boundary check.
        let pg_plan = CompiledQuery {
            target: Target::PostgreSQL,
            sql: r#"SELECT q."$1", 'literal $1', $10 FROM events WHERE q."$1" = $1"#.to_string(),
            parameters: vec![BoundValue {
                logical_type: ValueType::String,
                value: json!("val1"),
            }],
            output_schema: Vec::new(),
            language_version: "0.1".to_string(),
        };
        assert_eq!(
            inline_parameters(&pg_plan),
            r#"SELECT q."$1", 'literal $1', $10 FROM events WHERE q."$1" = 'val1'"#
        );

        // ClickHouse: backtick-quoted `{p0:String}`, doubled backticks, and
        // backslash-escaped single quotes / trailing escaped backslashes.
        let ch_plan = CompiledQuery {
            target: Target::ClickHouse,
            sql: concat!(
                "SELECT q.`{p0:String}`, q.`a``{p0:String}``b`, ",
                r"'it\'s {p0:String}', 'ends with \\', {p0:String}"
            )
            .to_string(),
            parameters: vec![BoundValue {
                logical_type: ValueType::String,
                value: json!("resolved"),
            }],
            output_schema: Vec::new(),
            language_version: "0.1".to_string(),
        };
        assert_eq!(
            inline_parameters(&ch_plan),
            concat!(
                "SELECT q.`{p0:String}`, q.`a``{p0:String}``b`, ",
                r"'it\'s {p0:String}', 'ends with \\', 'resolved'"
            )
        );
    }

    #[test]
    fn inline_parameters_quotes_dynamic_json_objects_and_arrays() {
        for (target, placeholder, expected_obj, expected_arr) in [
            (
                Target::DuckDB,
                "?, ?",
                r#"'{"k":"it''s"}'"#,
                r#"'[1,"a\\b"]'"#,
            ),
            (
                Target::PostgreSQL,
                "$1, $2",
                r#"'{"k":"it''s"}'"#,
                r#"'[1,"a\\b"]'"#,
            ),
            (
                Target::ClickHouse,
                "{p0:String}, {p1:String}",
                r#"'{"k":"it\'s"}'"#,
                r#"'[1,"a\\\\b"]'"#,
            ),
        ] {
            let plan = CompiledQuery {
                target,
                sql: format!("SELECT {placeholder}"),
                parameters: vec![
                    BoundValue {
                        logical_type: ValueType::Dynamic,
                        value: json!({"k": "it's"}),
                    },
                    BoundValue {
                        logical_type: ValueType::Dynamic,
                        value: json!([1, "a\\b"]),
                    },
                ],
                output_schema: Vec::new(),
                language_version: "0.1".to_string(),
            };
            assert_eq!(
                inline_parameters(&plan),
                format!("SELECT {expected_obj}, {expected_arr}")
            );
        }
    }

    #[test]
    fn render_rejects_programmatic_non_finite_float_and_overlong_duration() {
        let base_scan = crate::ir::RelationNode::Scan {
            source: "events".to_string(),
            columns: vec![crate::ir::TypedColumn {
                name: "duration_ms".to_string(),
                field_type: ValueType::Float,
                nullable: false,
                origin: "events".to_string(),
            }],
            physical_columns: Vec::new(),
            filtered: false,
        };

        for bad_float in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            for target in [Target::DuckDB, Target::ClickHouse, Target::PostgreSQL] {
                let typed = crate::ir::TypedPipeline {
                    root: crate::ir::RelationNode::Filter {
                        input: Box::new(base_scan.clone()),
                        predicate: crate::ir::TypedExpr {
                            expr: Expr::BinaryOp {
                                left: Box::new(Expr::Column("duration_ms".to_string())),
                                op: BinOp::Gt,
                                right: Box::new(Expr::Literal(Literal::Float(bad_float))),
                            },
                            field_type: ValueType::Bool,
                            nullable: true,
                            symbol: None,
                            span: Span::empty(0),
                        },
                        columns: base_scan.columns().to_vec(),
                    },
                    output_schema: base_scan.columns().to_vec(),
                    target,
                    language_version: "0.1".to_string(),
                };
                let err =
                    render(&typed, target).expect_err("non-finite float must fail during render");
                assert!(err.to_string().contains("finite"), "{target:?}: {err}");
            }
        }

        for target in [Target::DuckDB, Target::ClickHouse, Target::PostgreSQL] {
            let typed_ts = crate::ir::TypedPipeline {
                root: crate::ir::RelationNode::TimeSeries {
                    input: Box::new(base_scan.clone()),
                    interval: crate::ast::Duration {
                        value: (i64::MAX as u64) + 1,
                        unit: crate::ast::DurationUnit::Seconds,
                    },
                    columns: Vec::new(),
                },
                output_schema: Vec::new(),
                target,
                language_version: "0.1".to_string(),
            };
            let err =
                render(&typed_ts, target).expect_err("duration > i64::MAX must fail during render");
            assert_eq!(err.diagnostics[0].code, "LQL104");
        }
    }

    #[test]
    fn renderer_enforces_defensive_relation_and_expr_depth_ceilings() {
        let mut root = RelationNode::Scan {
            source: "events".to_string(),
            columns: Vec::new(),
            physical_columns: Vec::new(),
            filtered: false,
        };
        for _ in 0..600 {
            root = RelationNode::Limit {
                input: Box::new(root),
                count: 1,
                columns: Vec::new(),
            };
        }
        let deep_rel_pipeline = TypedPipeline {
            root,
            output_schema: Vec::new(),
            language_version: "0.1".to_string(),
            target: Target::DuckDB,
        };
        let err = render(&deep_rel_pipeline, Target::DuckDB)
            .expect_err("600-stage programmatic RelationNode must hit defensive ceiling");
        assert_eq!(err.diagnostics[0].code, "LQL004");

        let mut deep_expr = Expr::Literal(Literal::Bool(true));
        for _ in 0..500 {
            deep_expr = Expr::BinaryOp {
                left: Box::new(deep_expr),
                op: BinOp::Or,
                right: Box::new(Expr::Literal(Literal::Bool(false))),
            };
        }
        let deep_expr_pipeline = TypedPipeline {
            root: RelationNode::Filter {
                input: Box::new(RelationNode::Scan {
                    source: "events".to_string(),
                    columns: Vec::new(),
                    physical_columns: Vec::new(),
                    filtered: false,
                }),
                predicate: TypedExpr {
                    expr: deep_expr,
                    field_type: ValueType::Bool,
                    nullable: false,
                    symbol: None,
                    span: Span::empty(0),
                },
                columns: Vec::new(),
            },
            output_schema: Vec::new(),
            language_version: "0.1".to_string(),
            target: Target::DuckDB,
        };
        let err = render(&deep_expr_pipeline, Target::DuckDB)
            .expect_err("500-deep programmatic Expr must hit renderer defensive ceiling");
        assert_eq!(err.diagnostics[0].code, "LQL004");
    }

    #[test]
    fn extend_names_with_control_bytes_render_verbatim_without_panicking() {
        use crate::ir::PhysicalColumn;

        for alias in ["col\u{1e}bad", "col\u{1e}999\u{1f}", "col\u{1e}0\u{1f}"] {
            let scan_columns = vec![TypedColumn {
                name: "service".to_string(),
                field_type: ValueType::String,
                nullable: false,
                origin: "events".to_string(),
            }];
            let extend_columns = vec![
                scan_columns[0].clone(),
                TypedColumn {
                    name: alias.to_string(),
                    field_type: ValueType::String,
                    nullable: false,
                    origin: "extend".to_string(),
                },
            ];
            let pipeline = TypedPipeline {
                root: RelationNode::Extend {
                    input: Box::new(RelationNode::Scan {
                        source: "events".to_string(),
                        columns: scan_columns,
                        physical_columns: vec![PhysicalColumn {
                            logical: "service".to_string(),
                            physical: "service".to_string(),
                            storage: "column".to_string(),
                            expression: None,
                        }],
                        filtered: false,
                    }),
                    name: alias.to_string(),
                    expr: TypedExpr {
                        expr: Expr::Literal(Literal::String("ok".to_string())),
                        field_type: ValueType::String,
                        nullable: false,
                        symbol: None,
                        span: Span::empty(0),
                    },
                    columns: extend_columns.clone(),
                },
                output_schema: extend_columns,
                language_version: "0.1".to_string(),
                target: Target::DuckDB,
            };

            let compiled = render(&pipeline, Target::DuckDB).expect("render should succeed");
            assert!(
                compiled.sql.contains(&format!("AS \"{alias}\"")),
                "expected verbatim quoted alias in SQL: {}",
                compiled.sql
            );
            assert_eq!(compiled.parameters.len(), 1);
            assert_eq!(compiled.parameters[0].value, json!("ok"));
        }
    }

    #[test]
    fn raw_scan_mapping_without_expression_returns_lql202_diagnostic() {
        use crate::ir::PhysicalColumn;

        let columns = vec![TypedColumn {
            name: "message".to_string(),
            field_type: ValueType::String,
            nullable: true,
            origin: "events".to_string(),
        }];
        let pipeline = TypedPipeline {
            root: RelationNode::Scan {
                source: "events".to_string(),
                columns: columns.clone(),
                physical_columns: vec![PhysicalColumn {
                    logical: "message".to_string(),
                    physical: "raw".to_string(),
                    storage: "raw".to_string(),
                    expression: None,
                }],
                filtered: false,
            },
            output_schema: columns,
            language_version: "0.1".to_string(),
            target: Target::DuckDB,
        };

        let bundle = render(&pipeline, Target::DuckDB)
            .expect_err("missing raw schema expression should return a diagnostic bundle");
        assert_eq!(bundle.diagnostics.len(), 1);
        assert_eq!(bundle.diagnostics[0].code, "LQL202");
    }

    #[test]
    fn loza_v1_scan_and_extend_do_not_inject_synthetic_ts_column() {
        for target in Target::ALL {
            let mut options = match target {
                Target::DuckDB => crate::ir::AnalysisOptions::duckdb(),
                Target::ClickHouse => crate::ir::AnalysisOptions::clickhouse(),
                Target::PostgreSQL => crate::ir::AnalysisOptions::postgres(),
            };
            options.schema = crate::schema::Schema::loza_v1(target);

            let scan_pipeline = crate::parse("from events | limit 5").unwrap();
            let scan_typed = crate::ir::analyze(&scan_pipeline, &options).unwrap();
            let scan_sql = render(&scan_typed, target).unwrap().sql;
            let quoted_ts = quote_identifier("ts", target);
            let quoted_timestamp = quote_identifier("timestamp", target);
            let quoted_raw = quote_identifier("raw", target);

            assert!(
                !scan_typed.output_schema.iter().any(|c| c.name == "ts"),
                "{target:?}: unexpected ts in output_schema"
            );
            assert!(
                !scan_sql.contains(&format!("AS {quoted_ts}")),
                "{target:?}: unexpected synthetic ts in scan SQL: {scan_sql}"
            );
            assert!(
                scan_sql.contains(&format!("AS {quoted_timestamp}")),
                "{target:?}: expected timestamp in scan SQL: {scan_sql}"
            );
            assert!(
                !scan_sql.contains(&format!("AS {quoted_raw}")),
                "{target:?}: unexpected synthetic raw in scan SQL: {scan_sql}"
            );

            let extend_pipeline =
                crate::parse("from events | extend slow = duration_ms > 100 | where slow = true")
                    .unwrap();
            let extend_typed = crate::ir::analyze(&extend_pipeline, &options).unwrap();
            let extend_sql = render(&extend_typed, target).unwrap().sql;

            assert!(
                !extend_typed.output_schema.iter().any(|c| c.name == "ts"),
                "{target:?}: unexpected ts in extend output_schema"
            );
            assert!(
                !extend_sql.contains(&format!("q.{quoted_ts}")),
                "{target:?}: unexpected q.ts in extend SQL: {extend_sql}"
            );
            assert!(
                !extend_sql.contains(&format!("AS {quoted_ts}")),
                "{target:?}: unexpected AS ts in extend SQL: {extend_sql}"
            );
        }
    }

    #[test]
    fn projection_only_document_omits_ts_and_raw_columns() {
        let document = serde_json::json!({
            "schema_version": "v1",
            "sources": {
                "events": {
                    "physical": "events_rows",
                    "fields": [
                        {
                            "name": "service",
                            "field_type": "string",
                            "physical": { "column": "svc_name", "storage": "projection" }
                        },
                        {
                            "name": "duration_ms",
                            "field_type": "float",
                            "physical": { "column": "duration_ms", "storage": "projection" }
                        }
                    ]
                }
            }
        });
        let mut options = crate::ir::AnalysisOptions::duckdb();
        options.schema = crate::schema::Schema::from_document(&document, "events").unwrap();

        let pipeline =
            crate::parse("from events | extend slow = duration_ms > 100 | where slow = true")
                .unwrap();
        let typed = crate::ir::analyze(&pipeline, &options).unwrap();
        let sql = render(&typed, Target::DuckDB).unwrap().sql;

        assert!(!typed
            .output_schema
            .iter()
            .any(|c| c.name == "ts" || c.name == "raw"));
        assert!(!sql.contains("\"ts\""), "unexpected ts in SQL: {sql}");
        assert!(!sql.contains("\"raw\""), "unexpected raw in SQL: {sql}");
        assert!(
            sql.contains("\"events_rows\".\"svc_name\" AS \"service\""),
            "expected renamed projection in SQL: {sql}"
        );
    }

    #[test]
    fn custom_document_declaring_ts_preserves_ts_as_normal_column() {
        let document = serde_json::json!({
            "schema_version": "v1",
            "sources": {
                "events": {
                    "physical": "custom_events",
                    "fields": [
                        {
                            "name": "ts",
                            "field_type": "timestamp",
                            "physical": { "column": "event_ts", "storage": "projection" }
                        },
                        {
                            "name": "service",
                            "field_type": "string",
                            "physical": { "column": "service", "storage": "projection" }
                        }
                    ]
                }
            }
        });
        let mut options = crate::ir::AnalysisOptions::duckdb();
        options.schema = crate::schema::Schema::from_document(&document, "events").unwrap();

        let pipeline =
            crate::parse("from events | extend tag = service | project ts, tag").unwrap();
        let typed = crate::ir::analyze(&pipeline, &options).unwrap();
        let sql = render(&typed, Target::DuckDB).unwrap().sql;

        assert!(typed.output_schema.iter().any(|c| c.name == "ts"));
        assert!(
            sql.contains("\"custom_events\".\"event_ts\" AS \"ts\""),
            "expected explicit ts mapping in SQL: {sql}"
        );
        assert!(
            !sql.contains("\"raw\""),
            "projection-only custom schema should not inject raw: {sql}"
        );
    }

    #[test]
    fn duckdb_ago_uses_timestamp_arithmetic_without_icu() {
        let duckdb = crate::render_query("from events | where timestamp > ago(5m)", Target::DuckDB)
            .expect("duckdb ago query");
        assert!(
            duckdb
                .sql
                .contains("CAST(NOW() AS TIMESTAMP) - (? * INTERVAL '1 minute')"),
            "unexpected DuckDB ago() SQL: {}",
            duckdb.sql
        );
        assert!(
            !duckdb.sql.contains("NOW() -"),
            "DuckDB ago() must not subtract an interval from TIMESTAMPTZ NOW(): {}",
            duckdb.sql
        );

        let postgres = crate::render_query(
            "from events | where timestamp > ago(5m)",
            Target::PostgreSQL,
        )
        .expect("postgres ago query");
        assert!(
            postgres.sql.contains("NOW() - ($1 * INTERVAL '1 minute')"),
            "unexpected PostgreSQL ago() SQL: {}",
            postgres.sql
        );

        let clickhouse = crate::render_query(
            "from events | where timestamp > ago(5m)",
            Target::ClickHouse,
        )
        .expect("clickhouse ago query");
        assert!(
            clickhouse
                .sql
                .contains("NOW() - toIntervalMinute({p0:Int64})"),
            "unexpected ClickHouse ago() SQL: {}",
            clickhouse.sql
        );
    }

    #[test]
    fn attrs_paths_compile_to_dialect_json_extraction() {
        let query = r#"from events | where attrs.region = "us-east" and attrs.http.host = "api.loza.dev" | summarize count() by attrs.http.host | sort attrs.http.host asc"#;
        let pipeline = crate::parse(query).unwrap();

        // DuckDB
        let mut duckdb_opts = crate::ir::AnalysisOptions::duckdb();
        duckdb_opts.schema = crate::schema::Schema::loza_v1(Target::DuckDB);
        let duckdb_typed = crate::ir::analyze(&pipeline, &duckdb_opts).unwrap();
        let duckdb_sql = render(&duckdb_typed, Target::DuckDB).unwrap().sql;
        assert!(
            duckdb_sql.contains("json_extract_string(q.\"attrs\", '$.region')"),
            "unexpected DuckDB SQL: {duckdb_sql}"
        );
        assert!(
            duckdb_sql.contains("json_extract_string(q.\"attrs\", '$.http.host')"),
            "unexpected DuckDB SQL: {duckdb_sql}"
        );
        assert!(
            duckdb_sql
                .contains("json_extract_string(q.\"attrs\", '$.http.host') AS \"attrs.http.host\""),
            "expected aliased attrs group in DuckDB SQL: {duckdb_sql}"
        );
        assert!(
            duckdb_sql.contains("ORDER BY q.\"attrs.http.host\" ASC"),
            "expected post-aggregate sort to reference materialized alias in DuckDB SQL: {duckdb_sql}"
        );

        // ClickHouse
        let mut ch_opts = crate::ir::AnalysisOptions::clickhouse();
        ch_opts.schema = crate::schema::Schema::loza_v1(Target::ClickHouse);
        let ch_typed = crate::ir::analyze(&pipeline, &ch_opts).unwrap();
        let ch_sql = render(&ch_typed, Target::ClickHouse).unwrap().sql;
        assert!(
            ch_sql.contains("JSONExtract(q.`attrs`, 'region', 'Nullable(String)')"),
            "unexpected ClickHouse SQL: {ch_sql}"
        );
        assert!(
            ch_sql.contains("JSONExtract(q.`attrs`, 'http', 'host', 'Nullable(String)')"),
            "unexpected ClickHouse SQL: {ch_sql}"
        );
        assert!(
            ch_sql.contains(
                "JSONExtract(q.`attrs`, 'http', 'host', 'Nullable(String)') AS `__lql_g_0`"
            ),
            "expected pre-projected attrs group in ClickHouse SQL: {ch_sql}"
        );
        assert!(
            ch_sql.contains("b.`__lql_g_0` AS `attrs.http.host`"),
            "expected aliased attrs group in ClickHouse SQL: {ch_sql}"
        );
        assert!(
            ch_sql.contains("GROUP BY b.`__lql_g_0`"),
            "expected qualified derived-table GROUP BY reference in ClickHouse SQL: {ch_sql}"
        );

        // PostgreSQL
        let mut pg_opts = crate::ir::AnalysisOptions::postgres();
        pg_opts.schema = crate::schema::Schema::loza_v1(Target::PostgreSQL);
        let pg_typed = crate::ir::analyze(&pipeline, &pg_opts).unwrap();
        let pg_sql = render(&pg_typed, Target::PostgreSQL).unwrap().sql;
        assert!(
            pg_sql.contains("(q.\"attrs\"::jsonb #>> ARRAY['region'])"),
            "unexpected PostgreSQL SQL: {pg_sql}"
        );
        assert!(
            pg_sql.contains("(q.\"attrs\"::jsonb #>> ARRAY['http', 'host'])"),
            "unexpected PostgreSQL SQL: {pg_sql}"
        );
        assert!(
            pg_sql
                .contains("(q.\"attrs\"::jsonb #>> ARRAY['http', 'host']) AS \"attrs.http.host\""),
            "expected aliased attrs group in PostgreSQL SQL: {pg_sql}"
        );
    }

    #[test]
    fn attrs_reference_returns_lql102_after_summarize_or_project_drops_attrs() {
        let mut options = crate::ir::AnalysisOptions::duckdb();
        options.schema = crate::schema::Schema::loza_v1(Target::DuckDB);

        let after_summarize = crate::parse(
            r#"from events | summarize count() by service | where attrs.region = "us-east""#,
        )
        .unwrap();
        let err = crate::ir::analyze(&after_summarize, &options).unwrap_err();
        assert_eq!(err.diagnostics[0].code, "LQL102");

        let after_project =
            crate::parse(r#"from events | project service, level | where attrs.http.host = "api""#)
                .unwrap();
        let err = crate::ir::analyze(&after_project, &options).unwrap_err();
        assert_eq!(err.diagnostics[0].code, "LQL102");
    }
}
