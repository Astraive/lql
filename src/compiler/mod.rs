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
use std::collections::{HashMap, HashSet};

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

/// Render a typed pipeline. All source literals become ordered bind parameters.
pub fn render(pipeline: &TypedPipeline, target: Target) -> Result<CompiledQuery, DiagnosticBundle> {
    let mut unlimited = CompileBudget::unlimited();
    render_with_budget(pipeline, target, &mut unlimited)
}

/// Render a typed pipeline while cooperatively checking a shared [`CompileBudget`].
pub(crate) fn render_with_budget(
    pipeline: &TypedPipeline,
    target: Target,
    budget: &mut CompileBudget,
) -> Result<CompiledQuery, DiagnosticBundle> {
    let mut ctx = RenderContext {
        target,
        bindings: Vec::new(),
        budget,
    };
    let fragment = render_relation(&pipeline.root, &mut ctx)?;
    let (sql, parameters) = finalize_parameters(&fragment, &mut ctx)?;
    Ok(CompiledQuery {
        target,
        sql,
        parameters,
        output_schema: pipeline.output_schema.clone(),
        language_version: pipeline.language_version.clone(),
    })
}

struct RenderContext<'a> {
    target: Target,
    bindings: Vec<BoundValue>,
    budget: &'a mut CompileBudget,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum SqlPart {
    Literal(String),
    Bind(usize),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct SqlFragment {
    parts: Vec<SqlPart>,
}

impl SqlFragment {
    fn new() -> Self {
        Self { parts: Vec::new() }
    }

    fn literal(text: impl Into<String>) -> Self {
        let text = text.into();
        if text.is_empty() {
            Self::new()
        } else {
            Self {
                parts: vec![SqlPart::Literal(text)],
            }
        }
    }

    fn bind(index: usize) -> Self {
        Self {
            parts: vec![SqlPart::Bind(index)],
        }
    }

    fn push_str(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        if let Some(SqlPart::Literal(last)) = self.parts.last_mut() {
            last.push_str(text);
        } else {
            self.parts.push(SqlPart::Literal(text.to_string()));
        }
    }

    fn push_fragment(&mut self, fragment: SqlFragment) {
        for part in fragment.parts {
            match part {
                SqlPart::Literal(text) => self.push_str(&text),
                SqlPart::Bind(index) => self.parts.push(SqlPart::Bind(index)),
            }
        }
    }

    fn push_fragment_ref(&mut self, fragment: &SqlFragment) {
        for part in &fragment.parts {
            match part {
                SqlPart::Literal(text) => self.push_str(text),
                SqlPart::Bind(index) => self.parts.push(SqlPart::Bind(*index)),
            }
        }
    }

    fn push_joined(&mut self, fragments: &[SqlFragment], separator: &str) {
        for (index, fragment) in fragments.iter().enumerate() {
            if index > 0 {
                self.push_str(separator);
            }
            self.push_fragment_ref(fragment);
        }
    }

    fn wrap(prefix: &str, inner: SqlFragment, suffix: &str) -> Self {
        let mut out = Self::literal(prefix);
        out.push_fragment(inner);
        out.push_str(suffix);
        out
    }
}

fn render_relation(
    root: &RelationNode,
    ctx: &mut RenderContext<'_>,
) -> Result<SqlFragment, DiagnosticBundle> {
    let mut chain = Vec::new();
    let mut current = root;
    loop {
        ctx.budget.check().map_err(|error| error.bundle())?;
        if chain.len() >= MAX_RENDER_RELATION_DEPTH {
            return Err(LqlError::RecursionLimitExceeded {
                max_depth: MAX_RENDER_RELATION_DEPTH,
            }
            .bundle());
        }
        chain.push(current);
        match current {
            RelationNode::Scan { .. } => break,
            RelationNode::Filter { input, .. }
            | RelationNode::Extend { input, .. }
            | RelationNode::Project { input, .. }
            | RelationNode::Aggregate { input, .. }
            | RelationNode::Distinct { input, .. }
            | RelationNode::Sort { input, .. }
            | RelationNode::Limit { input, .. }
            | RelationNode::Offset { input, .. }
            | RelationNode::TimeSeries { input, .. } => {
                current = input;
            }
        }
    }

    let mut inner = SqlFragment::new();
    for node in chain.into_iter().rev() {
        ctx.budget.check().map_err(|error| error.bundle())?;
        inner = match node {
            RelationNode::Scan {
                source,
                columns,
                physical_columns,
                filtered: _,
                raw_decrypt_function,
            } => render_scan(
                source,
                columns,
                physical_columns,
                raw_decrypt_function.as_deref(),
                ctx.target,
            )?,
            RelationNode::Filter {
                input, predicate, ..
            } => {
                if let RelationNode::Scan {
                    source: _,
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
                        let raw_plan = build_scan_raw_plan(scan_columns, physical_columns)
                            .expect("raw collector mapping implies non-empty raw scan plan");
                        let parsed_alias =
                            &raw_plan.raw_alias_by_physical[collector_mapping.physical.as_str()];
                        let parsed_ref = format!(
                            "{SCAN_RAW_ALIAS}.{}",
                            quote_identifier(parsed_alias, ctx.target)
                        );
                        let scope_expr = raw_collector_scope_expr(&parsed_ref, ctx.target);
                        let placeholder = bind(ctx, ValueType::String, json!(collector_value));
                        let mut filtered_scan = inner;
                        filtered_scan.push_str(" WHERE (");
                        filtered_scan.push_str(&scope_expr);
                        filtered_scan.push_str(" = ");
                        filtered_scan.push_fragment(placeholder);
                        filtered_scan.push_str(")");
                        if let Some(remaining) = remaining_predicate {
                            let remaining_typed = TypedExpr {
                                expr: remaining.clone(),
                                field_type: ValueType::Bool,
                                nullable: true,
                                symbol: None,
                                span: predicate.span,
                            };
                            let predicate_sql =
                                render_expr(&remaining_typed, ctx, "q", input.columns())?;
                            let mut sql = SqlFragment::literal("SELECT * FROM (");
                            sql.push_fragment(filtered_scan);
                            sql.push_str(") AS q WHERE ");
                            sql.push_fragment(predicate_sql);
                            sql
                        } else {
                            filtered_scan
                        }
                    } else {
                        let predicate_sql = render_expr(predicate, ctx, "q", input.columns())?;
                        let mut sql = SqlFragment::literal("SELECT * FROM (");
                        sql.push_fragment(inner);
                        sql.push_str(") AS q WHERE ");
                        sql.push_fragment(predicate_sql);
                        sql
                    }
                } else {
                    let predicate_sql = render_expr(predicate, ctx, "q", input.columns())?;
                    let mut sql = SqlFragment::literal("SELECT * FROM (");
                    sql.push_fragment(inner);
                    sql.push_str(") AS q WHERE ");
                    sql.push_fragment(predicate_sql);
                    sql
                }
            }
            RelationNode::Extend {
                input,
                name,
                expr,
                columns,
            } => {
                let input_columns = input.columns();
                let is_wildcard_projection = input.preserves_wildcard_output();
                if is_wildcard_projection
                    && !input_columns.iter().any(|column| column.name == *name)
                {
                    let expr_sql = render_expr(expr, ctx, "q", input_columns)?;
                    let mut sql = SqlFragment::literal("SELECT q.*, ");
                    sql.push_fragment(expr_sql);
                    sql.push_str(" AS ");
                    sql.push_str(&quote_identifier(name, ctx.target));
                    sql.push_str(" FROM (");
                    sql.push_fragment(inner);
                    sql.push_str(") AS q");
                    sql
                } else {
                    let values = columns
                        .iter()
                        .map(|column| {
                            let mut item = if column.name == *name {
                                render_expr(expr, ctx, "q", input_columns)?
                            } else {
                                SqlFragment::literal(format!(
                                    "q.{}",
                                    quote_identifier(&column.name, ctx.target)
                                ))
                            };
                            item.push_str(" AS ");
                            item.push_str(&quote_identifier(&column.name, ctx.target));
                            Ok(item)
                        })
                        .collect::<Result<Vec<_>, DiagnosticBundle>>()?;
                    let mut sql = SqlFragment::literal("SELECT ");
                    sql.push_joined(&values, ", ");
                    sql.push_str(" FROM (");
                    sql.push_fragment(inner);
                    sql.push_str(") AS q");
                    sql
                }
            }
            RelationNode::Project {
                input,
                expressions,
                columns,
            } => {
                let values = render_projection_values(expressions, input.columns(), columns, ctx)?;
                let mut sql = SqlFragment::literal("SELECT ");
                sql.push_joined(&values, ", ");
                sql.push_str(" FROM (");
                sql.push_fragment(inner);
                sql.push_str(") AS q");
                sql
            }
            RelationNode::Distinct {
                input,
                expressions,
                columns,
            } => {
                let values = render_projection_values(expressions, input.columns(), columns, ctx)?;
                let mut sql = SqlFragment::literal("SELECT DISTINCT ");
                sql.push_joined(&values, ", ");
                sql.push_str(" FROM (");
                sql.push_fragment(inner);
                sql.push_str(") AS q");
                sql
            }
            RelationNode::Aggregate {
                input,
                aggregations,
                groups,
                columns,
            } => render_aggregate_relation(
                inner,
                input.columns(),
                aggregations,
                groups,
                columns,
                ctx,
            )?,
            RelationNode::Sort { input, keys, .. } => {
                let input_columns = input.columns();
                let values = keys
                    .iter()
                    .map(|(expr, order, nulls)| {
                        let mut item = render_expr(expr, ctx, "q", input_columns)?;
                        item.push_str(&format!(" {} {}", order, nulls));
                        Ok(item)
                    })
                    .collect::<Result<Vec<_>, DiagnosticBundle>>()?;
                let mut sql = SqlFragment::literal("SELECT * FROM (");
                sql.push_fragment(inner);
                sql.push_str(") AS q ORDER BY ");
                sql.push_joined(&values, ", ");
                sql
            }
            RelationNode::Limit { count, .. } => {
                let placeholder = bind(ctx, ValueType::Int, json!(*count));
                let mut sql = SqlFragment::literal("SELECT * FROM (");
                sql.push_fragment(inner);
                sql.push_str(") AS q LIMIT ");
                sql.push_fragment(placeholder);
                sql
            }
            RelationNode::Offset { count, .. } => {
                let placeholder = bind(ctx, ValueType::Int, json!(*count));
                let mut sql = SqlFragment::literal("SELECT * FROM (");
                sql.push_fragment(inner);
                sql.push_str(") AS q OFFSET ");
                sql.push_fragment(placeholder);
                if ctx.target == Target::ClickHouse {
                    sql.push_str(" ROWS");
                }
                sql
            }
            RelationNode::TimeSeries { interval, .. } => {
                let duration = render_duration(interval, ctx)?;
                let ts_col = quote_identifier("timestamp", ctx.target);
                let count_col = quote_identifier("count", ctx.target);
                match ctx.target {
                    Target::DuckDB => {
                        let mut sql = SqlFragment::literal("SELECT time_bucket(");
                        sql.push_fragment(duration);
                        sql.push_str(&format!(
                            ", q.{ts_col}) AS {ts_col}, COUNT(*) AS {count_col} FROM ("
                        ));
                        sql.push_fragment(inner);
                        sql.push_str(&format!(") AS q GROUP BY 1 ORDER BY {ts_col} ASC"));
                        sql
                    }
                    Target::ClickHouse => {
                        let mut sql = SqlFragment::literal(format!(
                            "SELECT b.{ts_col} AS {ts_col}, COUNT(*) AS {count_col} FROM (SELECT toStartOfInterval(q.{ts_col}, "
                        ));
                        sql.push_fragment(duration);
                        sql.push_str(&format!(") AS {ts_col} FROM ("));
                        sql.push_fragment(inner);
                        sql.push_str(&format!(
                            ") AS q) AS b GROUP BY b.{ts_col} ORDER BY b.{ts_col} ASC"
                        ));
                        sql
                    }
                    Target::PostgreSQL => {
                        let mut sql = SqlFragment::literal("SELECT date_bin(");
                        sql.push_fragment(duration);
                        sql.push_str(&format!(
                            ", q.{ts_col}, TIMESTAMP 'epoch') AS {ts_col}, COUNT(*) AS {count_col} FROM ("
                        ));
                        sql.push_fragment(inner);
                        sql.push_str(&format!(") AS q GROUP BY 1 ORDER BY {ts_col} ASC"));
                        sql
                    }
                }
            }
        };
    }
    Ok(inner)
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

fn render_aggregate_relation(
    inner: SqlFragment,
    input_columns: &[TypedColumn],
    aggregations: &[TypedAggregation],
    groups: &[TypedExpr],
    columns: &[TypedColumn],
    ctx: &mut RenderContext<'_>,
) -> Result<SqlFragment, DiagnosticBundle> {
    let mut percentile_batches: Vec<PercentileBatch<'_>> = Vec::new();
    let mut pg_last_args: Vec<&TypedExpr> = Vec::new();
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
        if ctx.target == Target::PostgreSQL && matches!(agg.function, AggFunction::Last) {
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

    let mut source_alias = "q";
    let mut inner_source = inner;
    let group_exprs = if ctx.target == Target::ClickHouse && !groups.is_empty() {
        let all_direct_columns = groups
            .iter()
            .all(|expr| is_direct_input_column(expr, input_columns));
        let rendered_groups = groups
            .iter()
            .map(|expr| render_expr(expr, ctx, "q", input_columns))
            .collect::<Result<Vec<_>, _>>()?;
        if all_direct_columns {
            rendered_groups
        } else {
            let mut derived_selects = Vec::with_capacity(groups.len() + 1);
            if !input_columns.is_empty() {
                derived_selects.push(SqlFragment::literal("q.*"));
            }
            let mut refs = Vec::with_capacity(groups.len());
            for (index, expr) in rendered_groups.into_iter().enumerate() {
                let internal_name = fresh_group_alias(index, input_columns, columns);
                let quoted_internal = quote_identifier(&internal_name, ctx.target);
                let mut item = expr;
                item.push_str(" AS ");
                item.push_str(&quoted_internal);
                derived_selects.push(item);
                refs.push(SqlFragment::literal(format!("b.{quoted_internal}")));
            }
            let mut derived = SqlFragment::literal("SELECT ");
            derived.push_joined(&derived_selects, ", ");
            derived.push_str(" FROM (");
            derived.push_fragment(inner_source);
            derived.push_str(") AS q");
            inner_source = derived;
            source_alias = "b";
            refs
        }
    } else {
        groups
            .iter()
            .map(|expr| render_expr(expr, ctx, "q", input_columns))
            .collect::<Result<Vec<_>, _>>()?
    };

    if !needs_outer {
        let mut values = Vec::with_capacity(groups.len() + aggregations.len());
        for (index, expr) in group_exprs.iter().enumerate() {
            let alias_name = columns
                .get(index)
                .map(|column| column.name.as_str())
                .or_else(|| groups.get(index).and_then(|g| g.symbol.as_deref()))
                .unwrap_or("group");
            let quoted_alias = quote_identifier(alias_name, ctx.target);
            let mut item = expr.clone();
            item.push_str(" AS ");
            item.push_str(&quoted_alias);
            values.push(item);
        }
        values.extend(
            aggregations
                .iter()
                .map(|agg| render_aggregate(agg, ctx, source_alias, input_columns))
                .collect::<Result<Vec<_>, _>>()?,
        );
        let mut sql = SqlFragment::literal("SELECT ");
        sql.push_joined(&values, ", ");
        sql.push_str(" FROM (");
        sql.push_fragment(inner_source);
        sql.push_str(&format!(") AS {source_alias}"));
        if !groups.is_empty() {
            sql.push_str(" GROUP BY ");
            match ctx.target {
                Target::ClickHouse => {
                    sql.push_joined(&group_exprs, ", ");
                }
                Target::DuckDB | Target::PostgreSQL => {
                    let ordinals = (1..=groups.len())
                        .map(|ordinal| ordinal.to_string())
                        .collect::<Vec<_>>()
                        .join(", ");
                    sql.push_str(&ordinals);
                }
            }
        }
        return Ok(sql);
    }

    let mut inner_selects: Vec<SqlFragment> = Vec::new();
    let mut outer_selects: Vec<SqlFragment> = Vec::with_capacity(groups.len() + aggregations.len());

    for (i, group_expr) in group_exprs.iter().enumerate() {
        let inner_alias = quote_identifier(&format!("__lql_g_{i}"), ctx.target);
        let mut inner_item = group_expr.clone();
        inner_item.push_str(" AS ");
        inner_item.push_str(&inner_alias);
        inner_selects.push(inner_item);
        if let Some(column) = columns.get(i) {
            outer_selects.push(SqlFragment::literal(format!(
                "a.{inner_alias} AS {}",
                quote_identifier(&column.name, ctx.target)
            )));
        } else {
            outer_selects.push(SqlFragment::literal(format!("a.{inner_alias}")));
        }
    }

    let mut batch_aliases: Vec<Option<String>> = vec![None; percentile_batches.len()];
    let mut last_aliases: Vec<Option<String>> = vec![None; pg_last_args.len()];

    for (idx, (agg, plan)) in aggregations.iter().zip(plans.iter()).enumerate() {
        let out_alias = quote_identifier(&agg.alias, ctx.target);
        match plan {
            AggPlan::Direct => {
                let mut expr_sql = render_aggregate_expr(agg, ctx, source_alias, input_columns)?;
                let inner_alias = quote_identifier(&format!("__lql_agg_{idx}"), ctx.target);
                expr_sql.push_str(" AS ");
                expr_sql.push_str(&inner_alias);
                inner_selects.push(expr_sql);
                outer_selects.push(SqlFragment::literal(format!(
                    "a.{inner_alias} AS {out_alias}"
                )));
            }
            AggPlan::BatchedPercentile {
                batch_index,
                position,
            } => {
                let inner_alias = if let Some(existing) = &batch_aliases[*batch_index] {
                    existing.clone()
                } else {
                    let batch = &percentile_batches[*batch_index];
                    let target_expr = render_expr(batch.arg, ctx, source_alias, input_columns)?;
                    let placeholders = batch
                        .members
                        .iter()
                        .map(|(_, pct)| bind(ctx, ValueType::Float, json!(pct)))
                        .collect::<Vec<_>>();
                    let mut batch_sql = match ctx.target {
                        Target::DuckDB => {
                            let mut out = SqlFragment::literal("quantile_cont(");
                            out.push_fragment(target_expr);
                            out.push_str(", [");
                            out.push_joined(&placeholders, ", ");
                            out.push_str("])");
                            out
                        }
                        Target::ClickHouse => {
                            let mut out = SqlFragment::literal("quantiles(");
                            out.push_joined(&placeholders, ", ");
                            out.push_str(")(");
                            out.push_fragment(target_expr);
                            out.push_str(")");
                            out
                        }
                        Target::PostgreSQL => {
                            let mut out = SqlFragment::literal("percentile_cont(ARRAY[");
                            out.push_joined(&placeholders, ", ");
                            out.push_str("]::double precision[]) WITHIN GROUP (ORDER BY ");
                            out.push_fragment(target_expr);
                            out.push_str(")");
                            out
                        }
                    };
                    let alias = quote_identifier(&format!("__lql_pct_{batch_index}"), ctx.target);
                    batch_sql.push_str(" AS ");
                    batch_sql.push_str(&alias);
                    inner_selects.push(batch_sql);
                    batch_aliases[*batch_index] = Some(alias.clone());
                    alias
                };
                outer_selects.push(SqlFragment::literal(format!(
                    "a.{inner_alias}[{position}] AS {out_alias}"
                )));
            }
            AggPlan::PostgresLast { last_index } => {
                let inner_alias = if let Some(existing) = &last_aliases[*last_index] {
                    existing.clone()
                } else {
                    let target_expr =
                        render_expr(pg_last_args[*last_index], ctx, source_alias, input_columns)?;
                    let alias = quote_identifier(&format!("__lql_last_{last_index}"), ctx.target);
                    let mut last_sql = SqlFragment::wrap("array_agg(", target_expr, ")");
                    last_sql.push_str(" AS ");
                    last_sql.push_str(&alias);
                    inner_selects.push(last_sql);
                    last_aliases[*last_index] = Some(alias.clone());
                    alias
                };
                outer_selects.push(SqlFragment::literal(format!(
                    "a.{inner_alias}[array_length(a.{inner_alias}, 1)] AS {out_alias}"
                )));
            }
        }
    }

    let mut inner_sql = SqlFragment::literal("SELECT ");
    inner_sql.push_joined(&inner_selects, ", ");
    inner_sql.push_str(" FROM (");
    inner_sql.push_fragment(inner_source);
    inner_sql.push_str(&format!(") AS {source_alias}"));
    if !groups.is_empty() {
        inner_sql.push_str(" GROUP BY ");
        match ctx.target {
            Target::ClickHouse => {
                inner_sql.push_joined(&group_exprs, ", ");
            }
            Target::DuckDB | Target::PostgreSQL => {
                let ordinals = (1..=groups.len())
                    .map(|ordinal| ordinal.to_string())
                    .collect::<Vec<_>>()
                    .join(", ");
                inner_sql.push_str(&ordinals);
            }
        }
    }

    let mut out = SqlFragment::literal("SELECT ");
    out.push_joined(&outer_selects, ", ");
    out.push_str(" FROM (");
    out.push_fragment(inner_sql);
    out.push_str(") AS a");
    Ok(out)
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

const SCAN_RAW_ALIAS: &str = "__lql_raw_scan";
const SCAN_DECRYPT_ALIAS: &str = "__lql_raw_dec";

struct ScanRawPlan<'a> {
    raw_columns: Vec<(&'a str, String, String)>,
    raw_alias_by_physical: HashMap<&'a str, String>,
    projected_physical: Vec<&'a str>,
}

fn fresh_scan_alias(base: &str, index: usize, reserved: &mut HashSet<String>) -> String {
    let mut candidate = format!("{base}_{index}");
    while reserved.contains(&candidate) {
        candidate.push('_');
    }
    reserved.insert(candidate.clone());
    candidate
}

fn build_scan_raw_plan<'a>(
    columns: &'a [TypedColumn],
    physical_columns: &'a [PhysicalColumn],
) -> Option<ScanRawPlan<'a>> {
    let mut physical_by_logical: HashMap<&str, &PhysicalColumn> =
        HashMap::with_capacity(physical_columns.len());
    for mapping in physical_columns {
        physical_by_logical
            .entry(mapping.logical.as_str())
            .or_insert(mapping);
    }

    let mut reserved: HashSet<String> = HashSet::with_capacity(columns.len() * 2);
    for column in columns {
        reserved.insert(column.name.clone());
        if let Some(mapping) = physical_by_logical.get(column.name.as_str()).copied() {
            reserved.insert(mapping.physical.clone());
        }
    }

    let mut raw_columns: Vec<(&'a str, String, String)> = Vec::new();
    let mut raw_alias_by_physical: HashMap<&'a str, String> = HashMap::new();
    let mut projected_physical: Vec<&'a str> = Vec::new();
    let mut seen_projected: HashSet<&'a str> = HashSet::new();

    for column in columns {
        match physical_by_logical.get(column.name.as_str()).copied() {
            Some(mapping) if mapping.storage == "raw" => {
                let phys = mapping.physical.as_str();
                if !raw_alias_by_physical.contains_key(phys) {
                    let index = raw_columns.len();
                    let parsed_alias = fresh_scan_alias("__lql_raw", index, &mut reserved);
                    let decrypt_alias = fresh_scan_alias("__lql_raw_text", index, &mut reserved);
                    raw_alias_by_physical.insert(phys, parsed_alias.clone());
                    raw_columns.push((phys, parsed_alias, decrypt_alias));
                }
            }
            Some(mapping) => {
                let phys = mapping.physical.as_str();
                if seen_projected.insert(phys) {
                    projected_physical.push(phys);
                }
            }
            None => {
                let phys = column.name.as_str();
                if seen_projected.insert(phys) {
                    projected_physical.push(phys);
                }
            }
        }
    }

    if raw_columns.is_empty() {
        return None;
    }

    Some(ScanRawPlan {
        raw_columns,
        raw_alias_by_physical,
        projected_physical,
    })
}

fn render_scan(
    source: &str,
    columns: &[TypedColumn],
    physical_columns: &[PhysicalColumn],
    raw_decrypt_function: Option<&str>,
    target: Target,
) -> Result<SqlFragment, DiagnosticBundle> {
    let table = quote_identifier(source, target);
    if columns.is_empty() {
        return Ok(SqlFragment::literal(format!("SELECT 1 FROM {table}")));
    }

    let mut physical_by_logical: HashMap<&str, &PhysicalColumn> =
        HashMap::with_capacity(physical_columns.len());
    for mapping in physical_columns {
        physical_by_logical
            .entry(mapping.logical.as_str())
            .or_insert(mapping);
    }

    let Some(raw_plan) = build_scan_raw_plan(columns, physical_columns) else {
        // Projection-only scan: omit raw-parsing subquery and read directly from the base table.
        let values = columns
            .iter()
            .map(|column| {
                let phys = physical_by_logical
                    .get(column.name.as_str())
                    .map(|mapping| mapping.physical.as_str())
                    .unwrap_or(column.name.as_str());
                SqlFragment::literal(format!(
                    "{table}.{} AS {}",
                    quote_identifier(phys, target),
                    quote_identifier(&column.name, target)
                ))
            })
            .collect::<Vec<_>>();
        let mut sql = SqlFragment::literal("SELECT ");
        sql.push_joined(&values, ", ");
        sql.push_str(" FROM ");
        sql.push_str(&table);
        return Ok(sql);
    };

    // Preserve LQL202 validation when a raw mapping lacks a schema expression.
    for column in columns {
        if let Some(mapping) = physical_by_logical.get(column.name.as_str()).copied() {
            if mapping.storage == "raw" && mapping.expression.is_none() {
                return Err(DiagnosticBundle::one(Diagnostic::error(
                    "LQL202",
                    format!(
                        "raw mapping for column '{}' is missing a schema expression",
                        column.name
                    ),
                    Some(Span::empty(0)),
                )));
            }
        }
    }

    let prep_subquery = if target == Target::DuckDB {
        if let Some(decrypt_fn) = raw_decrypt_function {
            let mut dec_selects: Vec<String> =
                Vec::with_capacity(raw_plan.projected_physical.len() + raw_plan.raw_columns.len());
            for phys in &raw_plan.projected_physical {
                dec_selects.push(format!("{table}.{}", quote_identifier(phys, target)));
            }
            for (raw_phys, _, decrypt_alias) in &raw_plan.raw_columns {
                dec_selects.push(format!(
                    "{decrypt_fn}({table}.{}) AS {}",
                    quote_identifier(raw_phys, target),
                    quote_identifier(decrypt_alias, target)
                ));
            }
            let dec_subquery = format!("SELECT {} FROM {table}", dec_selects.join(", "));

            let mut parse_selects: Vec<String> =
                Vec::with_capacity(raw_plan.projected_physical.len() + raw_plan.raw_columns.len());
            for phys in &raw_plan.projected_physical {
                parse_selects.push(format!(
                    "{SCAN_DECRYPT_ALIAS}.{}",
                    quote_identifier(phys, target)
                ));
            }
            for (_, parsed_alias, decrypt_alias) in &raw_plan.raw_columns {
                let dec_col = format!(
                    "{SCAN_DECRYPT_ALIAS}.{}",
                    quote_identifier(decrypt_alias, target)
                );
                parse_selects.push(format!(
                    "CASE WHEN json_valid({dec_col}) THEN CAST({dec_col} AS JSON) END AS {}",
                    quote_identifier(parsed_alias, target)
                ));
            }
            format!(
                "SELECT {} FROM ({dec_subquery}) AS {SCAN_DECRYPT_ALIAS}",
                parse_selects.join(", ")
            )
        } else {
            let mut parse_selects: Vec<String> =
                Vec::with_capacity(raw_plan.projected_physical.len() + raw_plan.raw_columns.len());
            for phys in &raw_plan.projected_physical {
                parse_selects.push(format!("{table}.{}", quote_identifier(phys, target)));
            }
            for (raw_phys, parsed_alias, _) in &raw_plan.raw_columns {
                let raw_col = format!("{table}.{}", quote_identifier(raw_phys, target));
                parse_selects.push(format!(
                    "CASE WHEN json_valid({raw_col}) THEN CAST({raw_col} AS JSON) END AS {}",
                    quote_identifier(parsed_alias, target)
                ));
            }
            format!("SELECT {} FROM {table}", parse_selects.join(", "))
        }
    } else {
        let mut parse_selects: Vec<String> =
            Vec::with_capacity(raw_plan.projected_physical.len() + raw_plan.raw_columns.len());
        for phys in &raw_plan.projected_physical {
            parse_selects.push(format!("{table}.{}", quote_identifier(phys, target)));
        }
        for (raw_phys, parsed_alias, _) in &raw_plan.raw_columns {
            let raw_col = format!("{table}.{}", quote_identifier(raw_phys, target));
            let prep_expr = match target {
                Target::PostgreSQL => format!("{raw_col}::jsonb"),
                Target::ClickHouse => format!(
                    "CAST(JSONExtractKeysAndValuesRaw(coalesce({raw_col}, '')) AS Map(String, String))"
                ),
                Target::DuckDB => unreachable!("handled above"),
            };
            parse_selects.push(format!(
                "{prep_expr} AS {}",
                quote_identifier(parsed_alias, target)
            ));
        }
        format!("SELECT {} FROM {table}", parse_selects.join(", "))
    };

    let values = columns
        .iter()
        .map(|column| {
            let mapping = physical_by_logical.get(column.name.as_str()).copied();
            let expr = match mapping {
                Some(mapping) if mapping.storage == "raw" => {
                    let parsed_alias = &raw_plan.raw_alias_by_physical[mapping.physical.as_str()];
                    let parsed_ref = format!(
                        "{SCAN_RAW_ALIAS}.{}",
                        quote_identifier(parsed_alias, target)
                    );
                    crate::schema::hoisted_raw_expr(
                        &parsed_ref,
                        &column.name,
                        &column.field_type.to_field_type(),
                        target,
                    )
                }
                Some(mapping) => format!(
                    "{SCAN_RAW_ALIAS}.{}",
                    quote_identifier(&mapping.physical, target)
                ),
                None => format!(
                    "{SCAN_RAW_ALIAS}.{}",
                    quote_identifier(&column.name, target)
                ),
            };
            SqlFragment::literal(format!(
                "{expr} AS {}",
                quote_identifier(&column.name, target)
            ))
        })
        .collect::<Vec<_>>();

    let mut sql = SqlFragment::literal("SELECT ");
    sql.push_joined(&values, ", ");
    sql.push_str(&format!(" FROM ({prep_subquery}) AS {SCAN_RAW_ALIAS}"));
    Ok(sql)
}

fn raw_collector_scope_expr(parsed_ref: &str, target: Target) -> String {
    match target {
        Target::DuckDB => format!(
            "CASE WHEN json_type({parsed_ref}, '$.collector') = 'VARCHAR' THEN json_extract_string({parsed_ref}, '$.collector') WHEN json_type({parsed_ref}, '$.collector') = 'OBJECT' THEN COALESCE(CASE WHEN json_type({parsed_ref}, '$.collector.slug') = 'VARCHAR' THEN json_extract_string({parsed_ref}, '$.collector.slug') END, CASE WHEN json_type({parsed_ref}, '$.collector.id') = 'VARCHAR' THEN json_extract_string({parsed_ref}, '$.collector.id') END, CASE WHEN json_type({parsed_ref}, '$.collector.name') = 'VARCHAR' THEN json_extract_string({parsed_ref}, '$.collector.name') END) END"
        ),
        Target::ClickHouse => {
            let top = format!("{parsed_ref}['collector']");
            format!(
                "multiIf(JSONType({top}) = 'String', JSONExtract({top}, 'Nullable(String)'), JSONType({top}) = 'Object', coalesce(if(JSONType({top}, 'slug') = 'String', JSONExtract({top}, 'slug', 'Nullable(String)'), NULL), if(JSONType({top}, 'id') = 'String', JSONExtract({top}, 'id', 'Nullable(String)'), NULL), if(JSONType({top}, 'name') = 'String', JSONExtract({top}, 'name', 'Nullable(String)'), NULL)), NULL)"
            )
        }
        Target::PostgreSQL => format!(
            "CASE WHEN jsonb_typeof({parsed_ref} -> 'collector') = 'string' THEN ({parsed_ref} ->> 'collector') WHEN jsonb_typeof({parsed_ref} -> 'collector') = 'object' THEN COALESCE(CASE WHEN jsonb_typeof({parsed_ref} -> 'collector' -> 'slug') = 'string' THEN ({parsed_ref} -> 'collector' ->> 'slug') END, CASE WHEN jsonb_typeof({parsed_ref} -> 'collector' -> 'id') = 'string' THEN ({parsed_ref} -> 'collector' ->> 'id') END, CASE WHEN jsonb_typeof({parsed_ref} -> 'collector' -> 'name') = 'string' THEN ({parsed_ref} -> 'collector' ->> 'name') END) END"
        ),
    }
}

fn render_aggregate_expr(
    agg: &TypedAggregation,
    ctx: &mut RenderContext<'_>,
    alias: &str,
    input_columns: &[TypedColumn],
) -> Result<SqlFragment, DiagnosticBundle> {
    let arg = agg
        .arg
        .as_ref()
        .map(|e| render_expr(e, ctx, alias, input_columns))
        .transpose()?;
    let function = match (&agg.function, arg) {
        (AggFunction::Count, None) => SqlFragment::literal("COUNT(*)"),
        (AggFunction::Count, Some(value)) => SqlFragment::wrap("COUNT(", value, ")"),
        (AggFunction::DCount, Some(value)) => SqlFragment::wrap("COUNT(DISTINCT ", value, ")"),
        (AggFunction::Sum, Some(value)) => SqlFragment::wrap("SUM(", value, ")"),
        (AggFunction::Avg, Some(value)) => SqlFragment::wrap("AVG(", value, ")"),
        (AggFunction::Min, Some(value)) => SqlFragment::wrap("MIN(", value, ")"),
        (AggFunction::Max, Some(value)) => SqlFragment::wrap("MAX(", value, ")"),
        // FIRST_VALUE/LAST_VALUE are window functions that require an OVER()
        // clause and are invalid in an aggregate (GROUP BY) context. Emit
        // dialect-appropriate aggregate functions instead.
        (AggFunction::First, Some(value)) => match ctx.target {
            Target::DuckDB => SqlFragment::wrap("FIRST(", value, ")"),
            Target::ClickHouse => SqlFragment::wrap("any_respect_nulls(", value, ")"),
            Target::PostgreSQL => SqlFragment::wrap("(array_agg(", value, "))[1]"),
        },
        (AggFunction::Last, Some(value)) => match ctx.target {
            Target::DuckDB => SqlFragment::wrap("LAST(", value, ")"),
            Target::ClickHouse => SqlFragment::wrap("anyLast_respect_nulls(", value, ")"),
            Target::PostgreSQL => {
                let mut out = SqlFragment::literal("(array_agg(");
                out.push_fragment_ref(&value);
                out.push_str("))[array_length(array_agg(");
                out.push_fragment_ref(&value);
                out.push_str("), 1)]");
                out
            }
        },
        (func, Some(value)) => {
            let pct = percentile_fraction(func)?.unwrap_or(0.5);
            let placeholder = bind(ctx, ValueType::Float, json!(pct));
            match ctx.target {
                Target::DuckDB => {
                    let mut out = SqlFragment::literal("quantile_cont(");
                    out.push_fragment(value);
                    out.push_str(", ");
                    out.push_fragment(placeholder);
                    out.push_str(")");
                    out
                }
                Target::ClickHouse => {
                    let mut out = SqlFragment::literal("quantile(");
                    out.push_fragment(placeholder);
                    out.push_str(")(");
                    out.push_fragment(value);
                    out.push_str(")");
                    out
                }
                Target::PostgreSQL => {
                    let mut out = SqlFragment::literal("percentile_cont(");
                    out.push_fragment(placeholder);
                    out.push_str(") WITHIN GROUP (ORDER BY ");
                    out.push_fragment(value);
                    out.push_str(")");
                    out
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
    };
    Ok(function)
}

fn render_aggregate(
    agg: &TypedAggregation,
    ctx: &mut RenderContext<'_>,
    alias: &str,
    input_columns: &[TypedColumn],
) -> Result<SqlFragment, DiagnosticBundle> {
    let mut function = render_aggregate_expr(agg, ctx, alias, input_columns)?;
    function.push_str(" AS ");
    function.push_str(&quote_identifier(&agg.alias, ctx.target));
    Ok(function)
}

fn render_attrs_column(
    name: &str,
    alias: &str,
    target: Target,
    span: Span,
) -> Result<String, DiagnosticBundle> {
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
    let attrs_col = format!("{}.{}", alias, quote_identifier("attrs", target));
    Ok(match target {
        Target::DuckDB => {
            let escaped_path = segments
                .iter()
                .map(|segment| crate::escape::escape_string_literal(segment, target))
                .collect::<Vec<_>>()
                .join(".");
            format!("json_extract_string({attrs_col}, '$.{escaped_path}')")
        }
        Target::ClickHouse => {
            let keys = segments
                .iter()
                .map(|segment| {
                    format!(
                        "'{}'",
                        crate::escape::escape_string_literal(segment, target)
                    )
                })
                .collect::<Vec<_>>()
                .join(", ");
            format!("JSONExtract({attrs_col}, {keys}, 'Nullable(String)')")
        }
        Target::PostgreSQL => {
            let keys = segments
                .iter()
                .map(|segment| {
                    format!(
                        "'{}'",
                        crate::escape::escape_string_literal(segment, target)
                    )
                })
                .collect::<Vec<_>>()
                .join(", ");
            format!("({attrs_col}::jsonb #>> ARRAY[{keys}])")
        }
    })
}

fn render_expr(
    expr: &TypedExpr,
    ctx: &mut RenderContext<'_>,
    alias: &str,
    input_columns: &[TypedColumn],
) -> Result<SqlFragment, DiagnosticBundle> {
    render_expr_with_depth(
        &expr.expr,
        &expr.field_type,
        expr.span,
        ctx,
        alias,
        input_columns,
        0,
    )
    .map(|(fragment, _)| fragment)
}

fn render_expr_with_depth(
    expr: &Expr,
    field_type: &ValueType,
    span: Span,
    ctx: &mut RenderContext<'_>,
    alias: &str,
    input_columns: &[TypedColumn],
    depth: usize,
) -> Result<(SqlFragment, ValueType), DiagnosticBundle> {
    ctx.budget.check().map_err(|error| error.bundle())?;
    if depth > MAX_RENDER_EXPR_DEPTH {
        return Err(LqlError::RecursionLimitExceeded {
            max_depth: MAX_RENDER_EXPR_DEPTH,
        }
        .bundle());
    }
    let next_depth = depth + 1;
    let unknown = ValueType::Unknown;
    let empty_span = Span::empty(0);
    match expr {
        Expr::Alias { expr, .. } => render_expr_with_depth(
            expr,
            field_type,
            span,
            ctx,
            alias,
            input_columns,
            next_depth,
        ),
        Expr::Column(name) => {
            if name == "*" {
                Ok((SqlFragment::literal("*"), ValueType::Unknown))
            } else if name.starts_with("attrs.")
                && !input_columns.iter().any(|column| column.name == *name)
            {
                let rendered = render_attrs_column(name, alias, ctx.target, span)?;
                Ok((SqlFragment::literal(rendered), ValueType::Dynamic))
            } else {
                let col_type = input_columns
                    .iter()
                    .find(|column| column.name == *name)
                    .map(|column| column.field_type.clone())
                    .unwrap_or_else(|| {
                        if *field_type != ValueType::Unknown {
                            field_type.clone()
                        } else {
                            ValueType::Dynamic
                        }
                    });
                Ok((
                    SqlFragment::literal(format!(
                        "{}.{}",
                        alias,
                        quote_identifier(name, ctx.target)
                    )),
                    col_type,
                ))
            }
        }
        Expr::Parameter(name) => Err(DiagnosticBundle::one(Diagnostic::error(
            "LQL103",
            format!("missing parameter '${name}'"),
            Some(span),
        ))),
        Expr::Literal(lit) => render_literal(lit, field_type, ctx),
        Expr::Wildcard => Ok((SqlFragment::literal("*"), ValueType::Unknown)),
        Expr::UnaryOp { op, expr: inner } => {
            let (value, inner_ty) = render_expr_with_depth(
                inner,
                &unknown,
                empty_span,
                ctx,
                alias,
                input_columns,
                next_depth,
            )?;
            Ok(match op {
                UnaryOp::Not => (SqlFragment::wrap("NOT (", value, ")"), ValueType::Bool),
                UnaryOp::Neg => (SqlFragment::wrap("-(", value, ")"), inner_ty),
            })
        }
        Expr::BinaryOp { left, op, right } => {
            if matches!(op, BinOp::Eq | BinOp::Neq) && (is_null_expr(left) || is_null_expr(right)) {
                let value = if is_null_expr(left) { right } else { left };
                let (rendered, _) = render_expr_with_depth(
                    value,
                    &unknown,
                    empty_span,
                    ctx,
                    alias,
                    input_columns,
                    next_depth,
                )?;
                let suffix = if matches!(op, BinOp::Neq) {
                    " IS NOT NULL)"
                } else {
                    " IS NULL)"
                };
                return Ok((SqlFragment::wrap("(", rendered, suffix), ValueType::Bool));
            }
            let (left_value, left_ty) = render_expr_with_depth(
                left,
                &unknown,
                empty_span,
                ctx,
                alias,
                input_columns,
                next_depth,
            )?;
            let (right_value, right_ty) = render_expr_with_depth(
                right,
                &unknown,
                empty_span,
                ctx,
                alias,
                input_columns,
                next_depth,
            )?;
            let result_type = match op {
                BinOp::Add
                    if (left_ty == ValueType::Timestamp && right_ty == ValueType::Duration)
                        || (left_ty == ValueType::Duration && right_ty == ValueType::Timestamp) =>
                {
                    ValueType::Timestamp
                }
                BinOp::Sub
                    if left_ty == ValueType::Timestamp && right_ty == ValueType::Duration =>
                {
                    ValueType::Timestamp
                }
                BinOp::Sub
                    if left_ty == ValueType::Timestamp && right_ty == ValueType::Timestamp =>
                {
                    ValueType::Duration
                }
                BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Mod => {
                    if left_ty.is_numeric() && right_ty.is_numeric() {
                        crate::ir::numeric_binary_type(op, &left_ty, &right_ty, ctx.target)
                    } else if field_type.is_numeric() {
                        field_type.clone()
                    } else {
                        ValueType::Unknown
                    }
                }
                _ => ValueType::Bool,
            };
            let rendered = match op {
                BinOp::Contains | BinOp::Has => match ctx.target {
                    Target::DuckDB => {
                        let mut out = SqlFragment::literal("contains(");
                        out.push_fragment(left_value);
                        out.push_str(", ");
                        out.push_fragment(right_value);
                        out.push_str(")");
                        out
                    }
                    Target::ClickHouse => {
                        let mut out = SqlFragment::literal("position(");
                        out.push_fragment(left_value);
                        out.push_str(", ");
                        out.push_fragment(right_value);
                        out.push_str(") > 0");
                        out
                    }
                    Target::PostgreSQL => {
                        let mut out = SqlFragment::literal("POSITION(");
                        out.push_fragment(right_value);
                        out.push_str(" IN ");
                        out.push_fragment(left_value);
                        out.push_str(") > 0");
                        out
                    }
                },
                BinOp::StartsWith => match ctx.target {
                    Target::DuckDB | Target::PostgreSQL => {
                        let mut out = SqlFragment::literal("starts_with(");
                        out.push_fragment(left_value);
                        out.push_str(", ");
                        out.push_fragment(right_value);
                        out.push_str(")");
                        out
                    }
                    Target::ClickHouse => {
                        let mut out = SqlFragment::literal("startsWith(");
                        out.push_fragment(left_value);
                        out.push_str(", ");
                        out.push_fragment(right_value);
                        out.push_str(")");
                        out
                    }
                },
                BinOp::EndsWith => match ctx.target {
                    Target::DuckDB => {
                        let mut out = SqlFragment::literal("ends_with(");
                        out.push_fragment(left_value);
                        out.push_str(", ");
                        out.push_fragment(right_value);
                        out.push_str(")");
                        out
                    }
                    Target::ClickHouse => {
                        let mut out = SqlFragment::literal("endsWith(");
                        out.push_fragment(left_value);
                        out.push_str(", ");
                        out.push_fragment(right_value);
                        out.push_str(")");
                        out
                    }
                    Target::PostgreSQL => {
                        let mut out = SqlFragment::literal("starts_with(reverse(");
                        out.push_fragment(left_value);
                        out.push_str("), reverse(");
                        out.push_fragment(right_value);
                        out.push_str("))");
                        out
                    }
                },
                BinOp::Matches | BinOp::NotMatches => match ctx.target {
                    Target::DuckDB => {
                        let mut out = SqlFragment::literal(if matches!(op, BinOp::NotMatches) {
                            "NOT regexp_matches("
                        } else {
                            "regexp_matches("
                        });
                        out.push_fragment(left_value);
                        out.push_str(", ");
                        out.push_fragment(right_value);
                        out.push_str(")");
                        out
                    }
                    Target::ClickHouse => {
                        let mut out = SqlFragment::literal(if matches!(op, BinOp::NotMatches) {
                            "NOT match("
                        } else {
                            "match("
                        });
                        out.push_fragment(left_value);
                        out.push_str(", ");
                        out.push_fragment(right_value);
                        out.push_str(")");
                        out
                    }
                    Target::PostgreSQL => {
                        let mut out = left_value;
                        out.push_str(if matches!(op, BinOp::NotMatches) {
                            " !~ "
                        } else {
                            " ~ "
                        });
                        out.push_fragment(right_value);
                        out
                    }
                },
                BinOp::Div if ctx.target == Target::PostgreSQL => {
                    let mut out = SqlFragment::literal("CAST(");
                    out.push_fragment(left_value);
                    out.push_str(" AS DOUBLE PRECISION) / ");
                    out.push_fragment(right_value);
                    out
                }
                BinOp::Mod if ctx.target == Target::PostgreSQL => match result_type {
                    ValueType::Int => {
                        let mut out = SqlFragment::literal("MOD(CAST(");
                        out.push_fragment(left_value);
                        out.push_str(" AS BIGINT), CAST(");
                        out.push_fragment(right_value);
                        out.push_str(" AS BIGINT))");
                        out
                    }
                    ValueType::Float => {
                        let mut out = SqlFragment::literal(
                            "SELECT CASE WHEN v.x IS NULL OR v.y IS NULL THEN NULL::double precision WHEN v.y = 0.0::double precision THEN v.x / v.y WHEN v.x = 'NaN'::double precision OR v.y = 'NaN'::double precision OR ABS(v.x) = 'Infinity'::double precision THEN 'NaN'::double precision WHEN ABS(v.y) = 'Infinity'::double precision OR ABS(v.x) < ABS(v.y) THEN v.x WHEN ABS(v.y) < 1e299::double precision AND ABS(v.x) < ABS(v.y) * 67108864.0::double precision THEN CASE WHEN v.x < 0.0::double precision THEN -1.0::double precision ELSE 1.0::double precision END * CASE WHEN ABS(v.x) - ABS(v.y) < ABS(v.y) THEN ABS(v.x) - ABS(v.y) ELSE CASE WHEN (ABS(v.x) - TRUNC(ABS(v.x) / ABS(v.y)) * ((ABS(v.y) * 134217729.0::double precision) - ((ABS(v.y) * 134217729.0::double precision) - ABS(v.y)))) - TRUNC(ABS(v.x) / ABS(v.y)) * (ABS(v.y) - ((ABS(v.y) * 134217729.0::double precision) - ((ABS(v.y) * 134217729.0::double precision) - ABS(v.y)))) < 0.0::double precision THEN ((ABS(v.x) - TRUNC(ABS(v.x) / ABS(v.y)) * ((ABS(v.y) * 134217729.0::double precision) - ((ABS(v.y) * 134217729.0::double precision) - ABS(v.y)))) - TRUNC(ABS(v.x) / ABS(v.y)) * (ABS(v.y) - ((ABS(v.y) * 134217729.0::double precision) - ((ABS(v.y) * 134217729.0::double precision) - ABS(v.y))))) + ABS(v.y) ELSE (ABS(v.x) - TRUNC(ABS(v.x) / ABS(v.y)) * ((ABS(v.y) * 134217729.0::double precision) - ((ABS(v.y) * 134217729.0::double precision) - ABS(v.y)))) - TRUNC(ABS(v.x) / ABS(v.y)) * (ABS(v.y) - ((ABS(v.y) * 134217729.0::double precision) - ((ABS(v.y) * 134217729.0::double precision) - ABS(v.y)))) END END ELSE (WITH RECURSIVE __lql_m(r, y, yh, yl, ly, sc, it) AS (SELECT b.r0, b.y0, b.t - (b.t - b.y0), b.y0 - (b.t - (b.t - b.y0)), FLOOR(LN(b.y0) / LN(2.0::double precision)), b.sc, 0 FROM (SELECT ABS(v.x) * s.sc AS r0, ABS(v.y) * s.sc AS y0, ABS(v.y) * s.sc * 134217729.0::double precision AS t, s.sc FROM (SELECT CASE WHEN ABS(v.y) >= 1e299::double precision THEN POWER(2.0::double precision, -54.0::double precision) ELSE 1.0::double precision END AS sc) AS s) AS b UNION ALL SELECT CASE WHEN nr.r0 < 0.0::double precision THEN nr.r0 + ys.ys WHEN nr.r0 >= ys.ys THEN nr.r0 - ys.ys ELSE nr.r0 END, m.y, m.yh, m.yl, m.ly, m.sc, m.it + 1 FROM __lql_m AS m CROSS JOIN LATERAL (SELECT GREATEST(FLOOR(LN(m.r) / LN(2.0::double precision)) - m.ly - 23.0::double precision, 0.0::double precision) AS k) AS dk CROSS JOIN LATERAL (SELECT POWER(2.0::double precision, LEAST(dk.k, 1023.0::double precision)) AS p1, POWER(2.0::double precision, LEAST(GREATEST(dk.k - 1023.0::double precision, 0.0::double precision), 1023.0::double precision)) AS p2, POWER(2.0::double precision, GREATEST(dk.k - 2046.0::double precision, 0.0::double precision)) AS p3) AS pk CROSS JOIN LATERAL (SELECT m.y * pk.p1 * pk.p2 * pk.p3 AS ys, m.yh * pk.p1 * pk.p2 * pk.p3 AS yhs, m.yl * pk.p1 * pk.p2 * pk.p3 AS yls) AS ys CROSS JOIN LATERAL (SELECT TRUNC(m.r / ys.ys) AS q) AS qv CROSS JOIN LATERAL (SELECT CASE WHEN qv.q = 1.0::double precision THEN m.r - ys.ys ELSE (m.r - qv.q * ys.yhs) - qv.q * ys.yls END AS r0) AS nr WHERE m.r >= m.y AND m.it < 128) SELECT CASE WHEN v.x < 0.0::double precision THEN -(r / sc) ELSE r / sc END FROM __lql_m WHERE r < y OR it >= 128 LIMIT 1) END FROM (VALUES (CAST(",
                        );
                        out.push_fragment(left_value);
                        out.push_str(" AS DOUBLE PRECISION), CAST(");
                        out.push_fragment(right_value);
                        out.push_str(" AS DOUBLE PRECISION))) AS v(x, y)");
                        out
                    }
                    _ => {
                        let mut out = SqlFragment::literal("MOD(CAST(");
                        out.push_fragment(left_value);
                        out.push_str(" AS NUMERIC), CAST(");
                        out.push_fragment(right_value);
                        out.push_str(" AS NUMERIC))");
                        out
                    }
                },
                _ => {
                    let mut out = left_value;
                    out.push_str(&format!(" {} ", op));
                    out.push_fragment(right_value);
                    out
                }
            };
            Ok((SqlFragment::wrap("(", rendered, ")"), result_type))
        }
        Expr::InList {
            expr: value,
            values,
            negated,
        } => {
            let has_null_literal = values.iter().any(is_null_expr);
            let (mut out, _) = render_expr_with_depth(
                value,
                &unknown,
                empty_span,
                ctx,
                alias,
                input_columns,
                next_depth,
            )?;
            let rendered_values = values
                .iter()
                .map(|v| {
                    render_expr_with_depth(
                        v,
                        &unknown,
                        empty_span,
                        ctx,
                        alias,
                        input_columns,
                        next_depth,
                    )
                    .map(|(fragment, _)| fragment)
                })
                .collect::<Result<Vec<_>, _>>()?;
            out.push_str(if *negated { " NOT IN (" } else { " IN (" });
            out.push_joined(&rendered_values, ", ");
            out.push_str(")");
            // ClickHouse's default `transform_null_in = 0` treats NULL in an IN/NOT IN
            // tuple as non-matching instead of applying SQL three-valued logic.
            if ctx.target == Target::ClickHouse && has_null_literal {
                let suffix = if *negated { " AND NULL)" } else { " OR NULL)" };
                out = SqlFragment::wrap("(", out, suffix);
            }
            Ok((out, ValueType::Bool))
        }
        Expr::Between {
            expr: value,
            low,
            high,
            negated,
        } => {
            let (value, _) = render_expr_with_depth(
                value,
                &unknown,
                empty_span,
                ctx,
                alias,
                input_columns,
                next_depth,
            )?;
            let (low, _) = render_expr_with_depth(
                low,
                &unknown,
                empty_span,
                ctx,
                alias,
                input_columns,
                next_depth,
            )?;
            let (high, _) = render_expr_with_depth(
                high,
                &unknown,
                empty_span,
                ctx,
                alias,
                input_columns,
                next_depth,
            )?;
            let mut out = SqlFragment::literal("(");
            out.push_fragment(value);
            out.push_str(if *negated {
                " NOT BETWEEN "
            } else {
                " BETWEEN "
            });
            out.push_fragment(low);
            out.push_str(" AND ");
            out.push_fragment(high);
            out.push_str(")");
            Ok((out, ValueType::Bool))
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
            let rendered_args = args
                .iter()
                .map(|a| {
                    render_expr_with_depth(
                        a,
                        &unknown,
                        empty_span,
                        ctx,
                        alias,
                        input_columns,
                        next_depth,
                    )
                })
                .collect::<Result<Vec<_>, _>>()?;
            let mut values = Vec::with_capacity(rendered_args.len());
            let mut arg_types = Vec::with_capacity(rendered_args.len());
            for (fragment, ty) in rendered_args {
                values.push(fragment);
                arg_types.push(ty);
            }
            let return_type = match &signature.returns {
                crate::functions::ReturnType::Fixed(value_type) => value_type.clone(),
                crate::functions::ReturnType::Arg(index) => {
                    arg_types.get(*index).cloned().unwrap_or(ValueType::Unknown)
                }
                crate::functions::ReturnType::CommonFrom(start) => arg_types
                    .get(*start..)
                    .and_then(|slice| {
                        let first = slice.first()?;
                        let mut acc = first.clone();
                        for ty in &slice[1..] {
                            acc = crate::ir::common_value_type(&acc, ty)?;
                        }
                        Some(acc)
                    })
                    .unwrap_or(ValueType::Unknown),
            };
            let mut vals = values.into_iter();
            let mut next_arg = || vals.next().unwrap_or_default();
            let fragment = match signature.name {
                "if" => {
                    let mut out = SqlFragment::literal("CASE WHEN ");
                    out.push_fragment(next_arg());
                    out.push_str(" THEN ");
                    out.push_fragment(next_arg());
                    out.push_str(" ELSE ");
                    out.push_fragment(next_arg());
                    out.push_str(" END");
                    out
                }
                "ago" => match ctx.target {
                    Target::DuckDB => {
                        SqlFragment::wrap("CAST(NOW() AS TIMESTAMP) - ", next_arg(), "")
                    }
                    Target::ClickHouse | Target::PostgreSQL => {
                        SqlFragment::wrap("NOW() - ", next_arg(), "")
                    }
                },
                "tolower" => SqlFragment::wrap("LOWER(", next_arg(), ")"),
                "toupper" => SqlFragment::wrap("UPPER(", next_arg(), ")"),
                "strlen" => match ctx.target {
                    Target::ClickHouse => SqlFragment::wrap("lengthUTF8(", next_arg(), ")"),
                    Target::DuckDB | Target::PostgreSQL => {
                        SqlFragment::wrap("LENGTH(", next_arg(), ")")
                    }
                },
                "trim" => SqlFragment::wrap("TRIM(", next_arg(), ")"),
                "substring" => {
                    let prefix = match ctx.target {
                        Target::DuckDB => "SUBSTRING(",
                        Target::ClickHouse => "substringUTF8(",
                        Target::PostgreSQL => "SUBSTR(",
                    };
                    let mut out = SqlFragment::literal(prefix);
                    out.push_fragment(next_arg());
                    out.push_str(", ");
                    out.push_fragment(next_arg());
                    out.push_str(", ");
                    out.push_fragment(next_arg());
                    out.push_str(")");
                    out
                }
                "typeof" => render_typeof(&next_arg(), ctx.target),
                "replace" => {
                    let prefix = match ctx.target {
                        Target::DuckDB | Target::PostgreSQL => "REPLACE(",
                        Target::ClickHouse => "replaceAll(",
                    };
                    let mut out = SqlFragment::literal(prefix);
                    out.push_fragment(next_arg());
                    out.push_str(", ");
                    out.push_fragment(next_arg());
                    out.push_str(", ");
                    out.push_fragment(next_arg());
                    out.push_str(")");
                    out
                }
                "to_string" => match ctx.target {
                    Target::DuckDB => SqlFragment::wrap("CAST(", next_arg(), " AS VARCHAR)"),
                    Target::ClickHouse => SqlFragment::wrap("toString(", next_arg(), ")"),
                    Target::PostgreSQL => SqlFragment::wrap("CAST(", next_arg(), " AS TEXT)"),
                },
                "to_int" => match ctx.target {
                    Target::DuckDB => SqlFragment::wrap("CAST(", next_arg(), " AS BIGINT)"),
                    Target::ClickHouse => SqlFragment::wrap("toInt64(", next_arg(), ")"),
                    Target::PostgreSQL => SqlFragment::wrap("CAST(", next_arg(), " AS BIGINT)"),
                },
                "to_float" => match ctx.target {
                    Target::DuckDB => SqlFragment::wrap("CAST(", next_arg(), " AS DOUBLE)"),
                    Target::ClickHouse => SqlFragment::wrap("toFloat64(", next_arg(), ")"),
                    Target::PostgreSQL => {
                        SqlFragment::wrap("CAST(", next_arg(), " AS DOUBLE PRECISION)")
                    }
                },
                "abs" => SqlFragment::wrap("ABS(", next_arg(), ")"),
                "round" => {
                    let rest: Vec<SqlFragment> = vals.collect();
                    if ctx.target == Target::PostgreSQL && rest.len() == 2 {
                        let mut iter = rest.into_iter();
                        let value = iter.next().unwrap_or_default();
                        let scale = iter.next().unwrap_or_default();
                        let mut out = SqlFragment::literal("CAST(ROUND(CAST(");
                        out.push_fragment(value);
                        out.push_str(" AS NUMERIC), CAST(");
                        out.push_fragment(scale);
                        out.push_str(" AS INTEGER)) AS DOUBLE PRECISION)");
                        out
                    } else {
                        let mut out = SqlFragment::literal("ROUND(");
                        out.push_joined(&rest, ", ");
                        out.push_str(")");
                        out
                    }
                }
                "floor" => SqlFragment::wrap("FLOOR(", next_arg(), ")"),
                "ceil" => SqlFragment::wrap("CEIL(", next_arg(), ")"),
                "sqrt" => SqlFragment::wrap("SQRT(", next_arg(), ")"),
                "log" => match ctx.target {
                    Target::DuckDB | Target::PostgreSQL => {
                        SqlFragment::wrap("LN(", next_arg(), ")")
                    }
                    Target::ClickHouse => SqlFragment::wrap("log(", next_arg(), ")"),
                },
                "coalesce" => {
                    let rest: Vec<SqlFragment> = vals.collect();
                    let mut out = SqlFragment::literal("COALESCE(");
                    out.push_joined(&rest, ", ");
                    out.push_str(")");
                    out
                }
                "now" => match ctx.target {
                    Target::DuckDB => SqlFragment::literal("CAST(NOW() AS TIMESTAMP)"),
                    _ => SqlFragment::literal("NOW()"),
                },
                "isempty" => SqlFragment::wrap("(COALESCE(", next_arg(), ", '') = '')"),
                "isnotempty" => SqlFragment::wrap("(COALESCE(", next_arg(), ", '') != '')"),
                "array_length" => match ctx.target {
                    Target::DuckDB => SqlFragment::wrap("ARRAY_LENGTH(", next_arg(), ")"),
                    Target::ClickHouse => SqlFragment::wrap("length(", next_arg(), ")"),
                    Target::PostgreSQL => SqlFragment::wrap("CARDINALITY(", next_arg(), ")"),
                },
                "split" => {
                    let a0 = next_arg();
                    let a1 = next_arg();
                    match ctx.target {
                        Target::DuckDB => {
                            let mut out = SqlFragment::literal("STRING_SPLIT(");
                            out.push_fragment(a0);
                            out.push_str(", ");
                            out.push_fragment(a1);
                            out.push_str(")");
                            out
                        }
                        Target::ClickHouse => {
                            let mut out = SqlFragment::literal("if(isNull(");
                            out.push_fragment_ref(&a0);
                            out.push_str(") OR isNull(");
                            out.push_fragment_ref(&a1);
                            out.push_str("), emptyArrayString(), splitByString(ifNull(");
                            out.push_fragment(a1);
                            out.push_str(", ''), ifNull(");
                            out.push_fragment(a0);
                            out.push_str(", '')))");
                            out
                        }
                        Target::PostgreSQL => {
                            let mut out = SqlFragment::literal("string_to_array(");
                            out.push_fragment(a0);
                            out.push_str(", ");
                            out.push_fragment(a1);
                            out.push_str(")");
                            out
                        }
                    }
                }
                "bin" => {
                    let a0 = next_arg();
                    let a1 = next_arg();
                    match ctx.target {
                        Target::DuckDB => {
                            let mut out = SqlFragment::literal("time_bucket(");
                            out.push_fragment(a1);
                            out.push_str(", ");
                            out.push_fragment(a0);
                            out.push_str(")");
                            out
                        }
                        Target::ClickHouse => {
                            let mut out = SqlFragment::literal("toStartOfInterval(");
                            out.push_fragment(a0);
                            out.push_str(", ");
                            out.push_fragment(a1);
                            out.push_str(")");
                            out
                        }
                        Target::PostgreSQL => {
                            let mut out = SqlFragment::literal("date_bin(");
                            out.push_fragment(a1);
                            out.push_str(", ");
                            out.push_fragment(a0);
                            out.push_str(", TIMESTAMP 'epoch')");
                            out
                        }
                    }
                }
                _ => {
                    return Err(DiagnosticBundle::one(Diagnostic::error(
                        "LQL101",
                        format!("function '{}' cannot be rendered for this target", name),
                        Some(span),
                    )));
                }
            };
            Ok((fragment, return_type))
        }
    }
}

fn render_typeof_template(template: &str, t: &SqlFragment) -> SqlFragment {
    let mut out = SqlFragment::default();
    for (idx, chunk) in template.split("{t}").enumerate() {
        if idx > 0 {
            out.push_fragment_ref(t);
        }
        if !chunk.is_empty() {
            out.push_str(chunk);
        }
    }
    out
}

fn render_typeof(expr: &SqlFragment, target: Target) -> SqlFragment {
    match target {
        Target::DuckDB => {
            let t = SqlFragment::wrap("LOWER(TYPEOF(", expr.clone(), "))");
            render_typeof_template(
                "CASE \
                 WHEN {t} LIKE '%[]' OR {t} LIKE 'array%' OR {t} LIKE 'list%' THEN 'array' \
                 WHEN {t} = 'boolean' THEN 'bool' \
                 WHEN {t} IN ('tinyint', 'smallint', 'integer', 'bigint', 'hugeint', 'utinyint', 'usmallint', 'uinteger', 'ubigint', 'uhugeint') THEN 'int' \
                 WHEN {t} IN ('float', 'double') THEN 'float' \
                 WHEN {t} LIKE 'decimal%' THEN 'decimal' \
                 WHEN {t} = 'varchar' THEN 'string' \
                 WHEN {t} LIKE 'timestamp%' OR {t} = 'date' THEN 'timestamp' \
                 WHEN {t} = 'interval' THEN 'duration' \
                 WHEN {t} = 'json' THEN 'json' \
                 WHEN {t} LIKE 'struct%' OR {t} LIKE 'map%' THEN 'object' \
                 WHEN {t} IN ('sqlnull', '\"null\"', 'null') THEN 'unknown' \
                 ELSE {t} END",
                &t,
            )
        }
        Target::ClickHouse => {
            let t = SqlFragment::wrap(
                "lower(replaceRegexpOne(replaceRegexpOne(toTypeName(",
                expr.clone(),
                "), '^LowCardinality\\\\((.*)\\\\)$', '\\\\1'), '^Nullable\\\\((.*)\\\\)$', '\\\\1'))",
            );
            render_typeof_template(
                "CASE \
                 WHEN {t} LIKE 'array(%' THEN 'array' \
                 WHEN {t} = 'bool' THEN 'bool' \
                 WHEN {t} IN ('int8', 'int16', 'int32', 'int64', 'int128', 'int256', 'uint8', 'uint16', 'uint32', 'uint64', 'uint128', 'uint256') THEN 'int' \
                 WHEN {t} IN ('float32', 'float64') THEN 'float' \
                 WHEN {t} LIKE 'decimal%' THEN 'decimal' \
                 WHEN {t} IN ('string', 'uuid') OR {t} LIKE 'fixedstring%' THEN 'string' \
                 WHEN {t} LIKE 'datetime%' OR {t} IN ('date', 'date32') THEN 'timestamp' \
                 WHEN {t} LIKE 'interval%' THEN 'duration' \
                 WHEN {t} = 'json' OR {t} LIKE 'object%' THEN 'json' \
                 WHEN {t} LIKE 'map(%' OR {t} LIKE 'tuple(%' THEN 'object' \
                 WHEN {t} = 'nothing' THEN 'unknown' \
                 ELSE {t} END",
                &t,
            )
        }
        Target::PostgreSQL => {
            let t = SqlFragment::wrap("LOWER(CAST(pg_typeof(", expr.clone(), ") AS TEXT))");
            render_typeof_template(
                "CASE \
                 WHEN {t} LIKE '%[]' THEN 'array' \
                 WHEN {t} = 'boolean' THEN 'bool' \
                 WHEN {t} IN ('smallint', 'integer', 'bigint') THEN 'int' \
                 WHEN {t} IN ('real', 'double precision') THEN 'float' \
                 WHEN {t} LIKE 'numeric%' THEN 'decimal' \
                 WHEN {t} IN ('text', 'bpchar', 'name', 'uuid') OR {t} LIKE 'character%' THEN 'string' \
                 WHEN {t} LIKE 'timestamp%' OR {t} = 'date' THEN 'timestamp' \
                 WHEN {t} = 'interval' THEN 'duration' \
                 WHEN {t} IN ('json', 'jsonb') THEN 'json' \
                 WHEN {t} IN ('record', 'hstore') THEN 'object' \
                 ELSE {t} END",
                &t,
            )
        }
    }
}

fn render_projection_values(
    expressions: &[TypedExpr],
    input_columns: &[TypedColumn],
    columns: &[TypedColumn],
    ctx: &mut RenderContext<'_>,
) -> Result<Vec<SqlFragment>, DiagnosticBundle> {
    let input_column_count = input_columns.len();
    let mut values = Vec::with_capacity(expressions.len());
    let mut column_index = 0usize;
    for expression in expressions {
        let mut rendered = render_expr(expression, ctx, "q", input_columns)?;
        if expression.expr.is_wildcard() {
            values.push(rendered);
            column_index = column_index.saturating_add(input_column_count);
        } else {
            if let Some(column) = columns.get(column_index) {
                rendered.push_str(" AS ");
                rendered.push_str(&quote_identifier(&column.name, ctx.target));
            }
            values.push(rendered);
            column_index = column_index.saturating_add(1);
        }
    }
    Ok(values)
}

fn render_literal(
    lit: &Literal,
    ty: &ValueType,
    ctx: &mut RenderContext<'_>,
) -> Result<(SqlFragment, ValueType), DiagnosticBundle> {
    if let Literal::Duration(duration) = lit {
        return render_duration(duration, ctx).map(|frag| (frag, ValueType::Duration));
    }
    if matches!(lit, Literal::Null) {
        return Ok((SqlFragment::literal("NULL"), ValueType::Unknown));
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
    let resolved_type = if *ty == ValueType::Unknown {
        inferred
    } else {
        ty.clone()
    };
    Ok((bind(ctx, resolved_type.clone(), value), resolved_type))
}

fn render_duration(
    duration: &crate::ast::Duration,
    ctx: &mut RenderContext<'_>,
) -> Result<SqlFragment, DiagnosticBundle> {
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
    let placeholder = bind(ctx, ValueType::Duration, json!(duration.value));
    Ok(match ctx.target {
        Target::DuckDB | Target::PostgreSQL => {
            let unit = match duration.unit {
                crate::ast::DurationUnit::Milliseconds => "millisecond",
                crate::ast::DurationUnit::Seconds => "second",
                crate::ast::DurationUnit::Minutes => "minute",
                crate::ast::DurationUnit::Hours => "hour",
                crate::ast::DurationUnit::Days => "day",
                crate::ast::DurationUnit::Weeks => "week",
            };
            SqlFragment::wrap("(", placeholder, &format!(" * INTERVAL '1 {unit}')"))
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
            SqlFragment::wrap(&format!("{function}("), placeholder, ")")
        }
    })
}

fn bind(ctx: &mut RenderContext<'_>, ty: ValueType, value: Value) -> SqlFragment {
    let index = ctx.bindings.len();
    ctx.bindings.push(BoundValue {
        logical_type: ty,
        value,
    });
    SqlFragment::bind(index)
}

fn finalize_parameters(
    fragment: &SqlFragment,
    ctx: &mut RenderContext<'_>,
) -> Result<(String, Vec<BoundValue>), DiagnosticBundle> {
    let mut rendered = String::new();
    let mut parameters = Vec::new();
    for part in &fragment.parts {
        ctx.budget.check().map_err(|error| error.bundle())?;
        match part {
            SqlPart::Literal(text) => rendered.push_str(text),
            SqlPart::Bind(binding_index) => {
                let parameter = ctx
                    .bindings
                    .get(*binding_index)
                    .ok_or_else(|| {
                        DiagnosticBundle::one(Diagnostic::error(
                            "LQL203",
                            format!("bind parameter index {binding_index} is out of bounds"),
                            Some(Span::empty(0)),
                        ))
                    })?
                    .clone();
                let output_index = parameters.len();
                match ctx.target {
                    Target::DuckDB => rendered.push('?'),
                    Target::ClickHouse => rendered.push_str(&format!(
                        "{{p{}:{}}}",
                        output_index,
                        clickhouse_type(&parameter.logical_type)
                    )),
                    Target::PostgreSQL => rendered.push_str(&format!("${}", output_index + 1)),
                }
                parameters.push(parameter);
            }
        }
    }
    Ok((rendered, parameters))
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
    let plan = render_with_budget(&optimized, target, &mut budget).map_err(|d| {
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
            "CASE WHEN json_valid(\"events\".\"raw\") THEN CAST(\"events\".\"raw\" AS JSON) END AS \"__lql_raw_0\""
        ));
        assert!(sql.contains(
            "json_extract_string(__lql_raw_scan.\"__lql_raw_0\", '$.message') AS \"message\""
        ));
        assert_eq!(sql.matches("json_valid(").count(), 1);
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
            "CASE WHEN json_valid(\"events\".\"raw\") THEN CAST(\"events\".\"raw\" AS JSON) END AS \"__lql_raw_0\""
        ));
        assert!(
            sql.contains("json_extract_string(__lql_raw_scan.\"__lql_raw_0\", '$.raw') AS \"raw\"")
        );
        assert_eq!(sql.matches("json_valid(").count(), 1);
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
            raw_decrypt_function: None,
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
            raw_decrypt_function: None,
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
                    raw_decrypt_function: None,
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
                        raw_decrypt_function: None,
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
                raw_decrypt_function: None,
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
    fn finalize_parameters_returns_diagnostic_on_out_of_bounds_bind_index() {
        let mut budget = CompileBudget::unlimited();
        let mut ctx = RenderContext {
            target: Target::DuckDB,
            bindings: Vec::new(),
            budget: &mut budget,
        };
        let mut fragment = SqlFragment::literal("SELECT ");
        fragment.push_fragment(SqlFragment::bind(99));

        let bundle = finalize_parameters(&fragment, &mut ctx)
            .expect_err("out-of-bounds bind index should return a diagnostic bundle");
        assert_eq!(bundle.diagnostics.len(), 1);
        assert_eq!(bundle.diagnostics[0].code, "LQL203");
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
    fn unprojected_loza_v1_scan_hoists_raw_parsing_and_decryption_once_per_dialect() {
        let query = r#"from events | where level = "error" | sort timestamp desc | limit 50"#;

        // 1. DuckDB with raw_decrypt_function configured
        let mut doc: serde_json::Value =
            serde_json::from_str(crate::schema::LOZA_V1_SCHEMA_JSON).unwrap();
        doc["sources"]["events"]["raw_decrypt_function"] = serde_json::json!("loza_decrypt_raw");
        let duck_schema = crate::schema::Schema::from_document(&doc, "events").unwrap();
        let duck = crate::render_query_with_options(
            query,
            Target::DuckDB,
            &serde_json::Value::Null,
            &serde_json::Value::Null,
            duck_schema,
            crate::ir::QueryPolicy::default(),
        )
        .unwrap();
        assert_eq!(
            duck.sql.matches("loza_decrypt_raw(").count(),
            1,
            "DuckDB must invoke raw_decrypt_function once: {}",
            duck.sql
        );
        assert_eq!(
            duck.sql.matches("json_valid(").count(),
            1,
            "DuckDB must evaluate json_valid once: {}",
            duck.sql
        );
        assert!(
            !duck.sql.contains("json_valid(\"events\".\"raw\")"),
            "DuckDB must evaluate json_valid on decrypted payload, not raw ciphertext: {}",
            duck.sql
        );
        assert!(
            duck.sql
                .contains("loza_decrypt_raw(\"events\".\"raw\") AS \"__lql_raw_text_0\""),
            "expected single decrypt projection: {}",
            duck.sql
        );
        assert!(
            duck.sql.contains(
                "CASE WHEN json_valid(__lql_raw_dec.\"__lql_raw_text_0\") THEN CAST(__lql_raw_dec.\"__lql_raw_text_0\" AS JSON) END AS \"__lql_raw_0\""
            ),
            "expected json_valid + CAST on decrypted text: {}",
            duck.sql
        );
        assert_eq!(
            duck.sql.matches("AS JSON)").count(),
            1,
            "DuckDB must cast decrypted raw to JSON once: {}",
            duck.sql
        );
        assert_eq!(
            duck.sql
                .matches("json_extract(__lql_raw_scan.\"__lql_raw_0\", '$.attrs')")
                .count(),
            1,
            "DuckDB FieldType::Object should only call json_extract once: {}",
            duck.sql
        );

        // 2. DuckDB without raw_decrypt_function
        let duck_plain = crate::render_query(query, Target::DuckDB).unwrap();
        assert_eq!(duck_plain.sql.matches("json_valid(").count(), 1);
        assert_eq!(duck_plain.sql.matches("AS JSON)").count(), 1);
        assert!(!duck_plain.sql.contains("__lql_raw_dec"));

        // 3. PostgreSQL: exactly 1 ::jsonb cast
        let pg = crate::render_query(query, Target::PostgreSQL).unwrap();
        assert_eq!(
            pg.sql.matches("::jsonb").count(),
            1,
            "PostgreSQL must cast raw to jsonb once: {}",
            pg.sql
        );

        // 4. ClickHouse: exactly 1 top-level full-document raw parse
        let ch = crate::render_query(query, Target::ClickHouse).unwrap();
        assert_eq!(
            ch.sql.matches("JSONExtractKeysAndValuesRaw(").count(),
            1,
            "ClickHouse must parse top-level raw JSON once: {}",
            ch.sql
        );
        assert!(
            !ch.sql.contains("JSONExtract(`loza_events`.`raw`"),
            "ClickHouse must not re-parse raw column directly: {}",
            ch.sql
        );
    }

    #[test]
    fn projection_only_query_omits_raw_subquery_and_decrypt_function() {
        let mut doc: serde_json::Value =
            serde_json::from_str(crate::schema::LOZA_V1_SCHEMA_JSON).unwrap();
        doc["sources"]["events"]["raw_decrypt_function"] = serde_json::json!("loza_decrypt_raw");
        let duck_schema = crate::schema::Schema::from_document(&doc, "events").unwrap();
        let query = r#"from events | where level = "error" | project event_id, timestamp, level"#;

        let duck = crate::render_query_with_options(
            query,
            Target::DuckDB,
            &serde_json::Value::Null,
            &serde_json::Value::Null,
            duck_schema,
            crate::ir::QueryPolicy::default(),
        )
        .unwrap();
        assert!(!duck.sql.contains("__lql_raw_scan"), "{}", duck.sql);
        assert!(!duck.sql.contains("__lql_raw_dec"), "{}", duck.sql);
        assert!(!duck.sql.contains("loza_decrypt_raw"), "{}", duck.sql);
        assert!(!duck.sql.contains("json_valid"), "{}", duck.sql);

        let pg = crate::render_query(query, Target::PostgreSQL).unwrap();
        assert!(!pg.sql.contains("__lql_raw_scan"), "{}", pg.sql);
        assert!(!pg.sql.contains("::jsonb"), "{}", pg.sql);

        let ch = crate::render_query(query, Target::ClickHouse).unwrap();
        assert!(!ch.sql.contains("__lql_raw_scan"), "{}", ch.sql);
        assert!(
            !ch.sql.contains("JSONExtractKeysAndValuesRaw"),
            "{}",
            ch.sql
        );
    }

    #[test]
    fn scan_raw_aliases_avoid_collisions_with_user_columns_and_support_multiple_raw_columns() {
        let document = serde_json::json!({
            "schema_version": "v1",
            "sources": {
                "events": {
                    "physical": "events",
                    "raw_decrypt_function": "loza_decrypt_raw",
                    "fields": [
                        {"name": "__lql_raw_0", "field_type": "string", "physical": {"column": "__lql_raw_0", "storage": "projection"}},
                        {"name": "message", "field_type": "string", "physical": {"column": "raw_a", "storage": "raw"}},
                        {"name": "error.code", "field_type": "string", "physical": {"column": "raw_b", "storage": "raw"}}
                    ]
                }
            }
        });
        let schema = crate::schema::Schema::from_document(&document, "events").unwrap();
        let duck = crate::render_query_with_options(
            "from events | project __lql_raw_0, message, error.code",
            Target::DuckDB,
            &serde_json::Value::Null,
            &serde_json::Value::Null,
            schema,
            crate::ir::QueryPolicy::default(),
        )
        .unwrap();
        assert_eq!(
            duck.sql.matches("loza_decrypt_raw(").count(),
            2,
            "{}",
            duck.sql
        );
        assert_eq!(duck.sql.matches("json_valid(").count(), 2, "{}", duck.sql);
        assert!(duck.sql.contains("AS \"__lql_raw_0_\""), "{}", duck.sql);
        assert!(duck.sql.contains("AS \"__lql_raw_1\""), "{}", duck.sql);
    }
}
