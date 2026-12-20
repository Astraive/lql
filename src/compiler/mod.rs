pub mod clickhouse;
pub mod duckdb;

use crate::ast::{AggFunction, BinOp, Expr, Literal, NullsOrder, Order, UnaryOp};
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
use std::fmt::Write;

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
    let block = build_select_block(&pipeline.root, ctx.budget)?;
    let mut sql = String::with_capacity(256);
    write_select_block(&block, &mut sql, &mut ctx)?;
    Ok(CompiledQuery {
        target,
        sql,
        parameters: ctx.bindings,
        output_schema: pipeline.output_schema.clone(),
        language_version: pipeline.language_version.clone(),
    })
}

struct RenderContext<'a> {
    target: Target,
    bindings: Vec<BoundValue>,
    budget: &'a mut CompileBudget,
}

enum FromSource<'a> {
    Table(&'a str),
    Subquery(Box<SelectBlock<'a>>),
}

enum Projection<'a> {
    Wildcard,
    PhysicalScan {
        source: &'a str,
        columns: &'a [TypedColumn],
        physical_columns: &'a [PhysicalColumn],
    },
    Extend {
        wildcard: bool,
        name: &'a str,
        expr: &'a TypedExpr,
        columns: &'a [TypedColumn],
    },
    Project {
        distinct: bool,
        expressions: &'a [TypedExpr],
        input_columns: &'a [TypedColumn],
        columns: &'a [TypedColumn],
    },
    Aggregate {
        groups: &'a [TypedExpr],
        aggregations: &'a [TypedAggregation],
        columns: &'a [TypedColumn],
    },
    TimeSeries {
        interval: &'a crate::ast::Duration,
    },
}

struct RawCollectorScope<'a> {
    source: &'a str,
    mapping: &'a PhysicalColumn,
    value: &'a str,
}

enum WherePredicate<'a> {
    Borrowed(&'a TypedExpr),
    Owned(TypedExpr),
}

impl<'a> WherePredicate<'a> {
    fn as_typed_expr(&self) -> &TypedExpr {
        match self {
            Self::Borrowed(expr) => expr,
            Self::Owned(expr) => expr,
        }
    }
}

struct SelectBlock<'a> {
    from: FromSource<'a>,
    input_columns: &'a [TypedColumn],
    raw_collector_scope: Option<RawCollectorScope<'a>>,
    where_clauses: Vec<WherePredicate<'a>>,
    projection: Projection<'a>,
    order_by: Option<&'a [(TypedExpr, Order, NullsOrder)]>,
    limit: Option<usize>,
    offset: Option<usize>,
}

impl<'a> SelectBlock<'a> {
    fn wrap(inner: SelectBlock<'a>, input_columns: &'a [TypedColumn]) -> Self {
        Self {
            from: FromSource::Subquery(Box::new(inner)),
            input_columns,
            raw_collector_scope: None,
            where_clauses: Vec::new(),
            projection: Projection::Wildcard,
            order_by: None,
            limit: None,
            offset: None,
        }
    }

    fn can_accept_filter(&self) -> bool {
        matches!(self.projection, Projection::Wildcard)
            && self.order_by.is_none()
            && self.limit.is_none()
            && self.offset.is_none()
    }

    fn can_accept_projection(&self) -> bool {
        matches!(self.projection, Projection::Wildcard)
            && self.order_by.is_none()
            && self.limit.is_none()
            && self.offset.is_none()
    }

    fn can_accept_sort(&self, keys: &[(TypedExpr, Order, NullsOrder)]) -> bool {
        if self.order_by.is_some() || self.limit.is_some() || self.offset.is_some() {
            return false;
        }
        match &self.projection {
            Projection::Wildcard => true,
            Projection::PhysicalScan { .. } | Projection::TimeSeries { .. } => false,
            Projection::Extend { name, .. } => keys.iter().all(|(expr, _, _)| {
                crate::optimizer::collect_column_refs(&expr.expr)
                    .is_some_and(|refs| !refs.contains(*name))
            }),
            Projection::Project {
                expressions,
                input_columns,
                columns,
                ..
            } => {
                let passthrough =
                    crate::optimizer::passthrough_columns(expressions, columns, input_columns);
                keys.iter().all(|(expr, _, _)| {
                    crate::optimizer::collect_column_refs(&expr.expr)
                        .is_some_and(|refs| refs.iter().all(|c| passthrough.contains(c.as_str())))
                })
            }
            Projection::Aggregate {
                groups, columns, ..
            } => {
                if !groups
                    .iter()
                    .all(|expr| is_direct_input_column(expr, self.input_columns))
                {
                    return false;
                }
                let group_keys = crate::optimizer::unaliased_group_keys(groups, columns);
                keys.iter().all(|(expr, _, _)| {
                    crate::optimizer::collect_column_refs(&expr.expr).is_some_and(|refs| {
                        refs.iter().all(|c| {
                            group_keys.contains(c.as_str())
                                && self.input_columns.iter().any(|col| col.name == c.as_str())
                        })
                    })
                })
            }
        }
    }

    fn needs_table_alias(&self) -> bool {
        match &self.projection {
            Projection::PhysicalScan { .. } => false,
            Projection::Wildcard => !self.where_clauses.is_empty() || self.order_by.is_some(),
            _ => true,
        }
    }
}

fn build_select_block<'a>(
    root: &'a RelationNode,
    budget: &mut CompileBudget,
) -> Result<SelectBlock<'a>, DiagnosticBundle> {
    let mut chain = Vec::new();
    let mut current = root;
    loop {
        budget.check().map_err(|error| error.bundle())?;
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

    let mut iter = chain.into_iter().rev();
    let mut block = match iter.next() {
        Some(RelationNode::Scan {
            source,
            columns,
            physical_columns,
            filtered,
        }) => {
            let needs_physical_projection =
                columns.is_empty() || !physical_columns.is_empty() || *filtered;
            SelectBlock {
                from: FromSource::Table(source),
                input_columns: columns,
                raw_collector_scope: None,
                where_clauses: Vec::new(),
                projection: if needs_physical_projection {
                    Projection::PhysicalScan {
                        source,
                        columns,
                        physical_columns,
                    }
                } else {
                    Projection::Wildcard
                },
                order_by: None,
                limit: None,
                offset: None,
            }
        }
        _ => unreachable!("RelationNode chain always terminates in Scan"),
    };

    for node in iter {
        budget.check().map_err(|error| error.bundle())?;
        match node {
            RelationNode::Scan { .. } => unreachable!("Scan only appears at bottom of chain"),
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
                    if block.raw_collector_scope.is_none()
                        && matches!(block.projection, Projection::PhysicalScan { .. })
                        && block.where_clauses.is_empty()
                        && block.order_by.is_none()
                        && block.limit.is_none()
                        && block.offset.is_none()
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
                            block.raw_collector_scope = Some(RawCollectorScope {
                                source,
                                mapping: collector_mapping,
                                value: collector_value,
                            });
                            if let Some(remaining) = remaining_predicate {
                                block = SelectBlock::wrap(block, input.columns());
                                block.where_clauses.push(WherePredicate::Owned(TypedExpr {
                                    expr: remaining,
                                    field_type: ValueType::Bool,
                                    nullable: true,
                                    symbol: None,
                                    span: predicate.span,
                                }));
                            }
                            continue;
                        }
                    }
                }
                if !block.can_accept_filter() {
                    block = SelectBlock::wrap(block, input.columns());
                }
                block
                    .where_clauses
                    .push(WherePredicate::Borrowed(predicate));
            }
            RelationNode::Extend {
                input,
                name,
                expr,
                columns,
            } => {
                let wildcard = input.preserves_wildcard_output()
                    && !input.columns().iter().any(|column| column.name == *name);
                if !block.can_accept_projection() {
                    block = SelectBlock::wrap(block, input.columns());
                }
                block.projection = Projection::Extend {
                    wildcard,
                    name,
                    expr,
                    columns,
                };
            }
            RelationNode::Project {
                input,
                expressions,
                columns,
            } => {
                if !block.can_accept_projection() {
                    block = SelectBlock::wrap(block, input.columns());
                }
                block.projection = Projection::Project {
                    distinct: false,
                    expressions,
                    input_columns: input.columns(),
                    columns,
                };
            }
            RelationNode::Distinct {
                input,
                expressions,
                columns,
            } => {
                if !block.can_accept_projection() {
                    block = SelectBlock::wrap(block, input.columns());
                }
                block.projection = Projection::Project {
                    distinct: true,
                    expressions,
                    input_columns: input.columns(),
                    columns,
                };
            }
            RelationNode::Aggregate {
                input,
                aggregations,
                groups,
                columns,
            } => {
                if !block.can_accept_projection() {
                    block = SelectBlock::wrap(block, input.columns());
                }
                block.projection = Projection::Aggregate {
                    groups,
                    aggregations,
                    columns,
                };
            }
            RelationNode::TimeSeries {
                input, interval, ..
            } => {
                if !block.can_accept_projection() {
                    block = SelectBlock::wrap(block, input.columns());
                }
                block.projection = Projection::TimeSeries { interval };
            }
            RelationNode::Sort { input, keys, .. } => {
                if !block.can_accept_sort(keys) {
                    block = SelectBlock::wrap(block, input.columns());
                }
                block.order_by = Some(keys);
            }
            RelationNode::Offset { input, count, .. } => {
                // SQL evaluates OFFSET before LIMIT, so `limit N | offset M` must
                // stay separate while `offset M | limit N` fuses into one block.
                if block.offset.is_some() || block.limit.is_some() {
                    block = SelectBlock::wrap(block, input.columns());
                }
                block.offset = Some(*count);
            }
            RelationNode::Limit { input, count, .. } => {
                if block.limit.is_some() {
                    block = SelectBlock::wrap(block, input.columns());
                }
                block.limit = Some(*count);
            }
        }
    }

    Ok(block)
}

fn write_select_block(
    block: &SelectBlock<'_>,
    out: &mut String,
    ctx: &mut RenderContext<'_>,
) -> Result<(), DiagnosticBundle> {
    ctx.budget.check().map_err(|error| error.bundle())?;
    if ctx.target == Target::ClickHouse {
        if let Projection::TimeSeries { interval } = &block.projection {
            let ts_col = quote_identifier("timestamp", ctx.target);
            let count_col = quote_identifier("count", ctx.target);
            let _ = write!(
                out,
                "SELECT b.{ts_col} AS {ts_col}, COUNT(*) AS {count_col} FROM (SELECT "
            );
            write_timeseries_bucket(interval, out, ctx)?;
            let _ = write!(out, " AS {ts_col}");
            write_from_and_where(block, out, ctx)?;
            let _ = write!(out, ") AS b GROUP BY b.{ts_col} ORDER BY b.{ts_col} ASC");
            write_order_limit_offset(block, out, ctx)?;
            return Ok(());
        }
    }

    if let Projection::Aggregate {
        groups,
        aggregations,
        columns,
    } = &block.projection
    {
        if let Some(plan) = build_dedup_aggregate_plan(aggregations, ctx.target)? {
            return write_dedup_aggregate_block(
                block,
                groups,
                aggregations,
                columns,
                &plan,
                out,
                ctx,
            );
        }
        if ctx.target == Target::ClickHouse
            && !groups.is_empty()
            && !groups
                .iter()
                .all(|expr| is_direct_input_column(expr, block.input_columns))
        {
            return write_clickhouse_derived_aggregate_block(
                block,
                groups,
                aggregations,
                columns,
                out,
                ctx,
            );
        }
    }

    out.push_str("SELECT ");
    match &block.projection {
        Projection::Wildcard => {
            out.push('*');
        }
        Projection::PhysicalScan {
            source,
            columns,
            physical_columns,
        } => {
            if columns.is_empty() {
                out.push('1');
            } else {
                let table = quote_identifier(source, ctx.target);
                let mut phys_cursor = 0usize;
                for (idx, column) in columns.iter().enumerate() {
                    if idx > 0 {
                        out.push_str(", ");
                    }
                    let mapping = if physical_columns
                        .get(phys_cursor)
                        .is_some_and(|m| m.logical == column.name)
                    {
                        let m = &physical_columns[phys_cursor];
                        phys_cursor += 1;
                        Some(m)
                    } else {
                        physical_columns
                            .iter()
                            .find(|mapping| mapping.logical == column.name)
                    };
                    match mapping {
                        Some(mapping) if mapping.storage == "raw" => {
                            let expression = mapping.expression.as_deref().ok_or_else(|| {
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
                                let raw_col = quote_identifier(&mapping.physical, ctx.target);
                                out.push_str("CASE WHEN json_valid(");
                                out.push_str(&table);
                                out.push('.');
                                out.push_str(&raw_col);
                                out.push_str(") THEN ");
                                out.push_str(expression);
                                out.push_str(" END");
                            } else {
                                out.push_str(expression);
                            }
                        }
                        Some(mapping) => {
                            out.push_str(&table);
                            out.push('.');
                            out.push_str(&quote_identifier(&mapping.physical, ctx.target));
                        }
                        None => {
                            out.push_str(&table);
                            out.push('.');
                            out.push_str(&quote_identifier(&column.name, ctx.target));
                        }
                    }
                    out.push_str(" AS ");
                    out.push_str(&quote_identifier(&column.name, ctx.target));
                }
            }
        }
        Projection::Extend {
            wildcard,
            name,
            expr,
            columns,
        } => {
            if *wildcard {
                out.push_str("q.*, ");
                write_expr(expr, out, ctx, "q", block.input_columns)?;
                out.push_str(" AS ");
                out.push_str(&quote_identifier(name, ctx.target));
            } else {
                for (idx, column) in columns.iter().enumerate() {
                    if idx > 0 {
                        out.push_str(", ");
                    }
                    if column.name == *name {
                        write_expr(expr, out, ctx, "q", block.input_columns)?;
                    } else {
                        out.push_str("q.");
                        out.push_str(&quote_identifier(&column.name, ctx.target));
                    }
                    out.push_str(" AS ");
                    out.push_str(&quote_identifier(&column.name, ctx.target));
                }
            }
        }
        Projection::Project {
            distinct,
            expressions,
            input_columns,
            columns,
        } => {
            if *distinct {
                out.push_str("DISTINCT ");
            }
            write_projection_values(expressions, input_columns, columns, out, ctx)?;
        }
        Projection::Aggregate {
            groups,
            aggregations,
            columns,
        } => {
            let mut first = true;
            for (index, expr) in groups.iter().enumerate() {
                if !first {
                    out.push_str(", ");
                }
                first = false;
                write_expr(expr, out, ctx, "q", block.input_columns)?;
                let alias_name = columns
                    .get(index)
                    .map(|column| column.name.as_str())
                    .or_else(|| groups.get(index).and_then(|g| g.symbol.as_deref()))
                    .unwrap_or("group");
                out.push_str(" AS ");
                out.push_str(&quote_identifier(alias_name, ctx.target));
            }
            for agg in *aggregations {
                if !first {
                    out.push_str(", ");
                }
                first = false;
                write_aggregate(agg, out, ctx, "q", block.input_columns)?;
            }
        }
        Projection::TimeSeries { interval } => {
            let ts_col = quote_identifier("timestamp", ctx.target);
            let count_col = quote_identifier("count", ctx.target);
            write_timeseries_bucket(interval, out, ctx)?;
            let _ = write!(out, " AS {ts_col}, COUNT(*) AS {count_col}");
        }
    }

    write_from_and_where(block, out, ctx)?;

    // GROUP BY clause
    match &block.projection {
        Projection::Aggregate { groups, .. } if !groups.is_empty() => {
            write_group_by(groups, block.input_columns, out, ctx)?;
        }
        Projection::TimeSeries { interval } => {
            let ts_col = quote_identifier("timestamp", ctx.target);
            out.push_str(" GROUP BY ");
            match ctx.target {
                Target::ClickHouse => write_timeseries_bucket(interval, out, ctx)?,
                Target::DuckDB | Target::PostgreSQL => {
                    let _ = write!(out, "1 ORDER BY {ts_col} ASC");
                }
            }
        }
        _ => {}
    }

    write_order_limit_offset(block, out, ctx)?;

    Ok(())
}

fn write_from_and_where(
    block: &SelectBlock<'_>,
    out: &mut String,
    ctx: &mut RenderContext<'_>,
) -> Result<(), DiagnosticBundle> {
    // FROM clause
    out.push_str(" FROM ");
    match &block.from {
        FromSource::Table(source) => {
            out.push_str(&quote_identifier(source, ctx.target));
            if block.needs_table_alias() {
                out.push_str(" AS q");
            }
        }
        FromSource::Subquery(inner) => {
            out.push('(');
            write_select_block(inner, out, ctx)?;
            out.push_str(") AS q");
        }
    }

    // WHERE clause
    if let Some(scope) = &block.raw_collector_scope {
        let scope_expr = raw_collector_scope_expr(scope.source, scope.mapping, ctx.target);
        out.push_str(" WHERE (");
        out.push_str(&scope_expr);
        out.push_str(" = ");
        bind_into(out, ctx, ValueType::String, json!(scope.value));
        out.push(')');
    } else if !block.where_clauses.is_empty() {
        out.push_str(" WHERE ");
        if block.where_clauses.len() == 1 {
            write_expr(
                block.where_clauses[0].as_typed_expr(),
                out,
                ctx,
                "q",
                block.input_columns,
            )?;
        } else {
            out.push('(');
            for (idx, pred) in block.where_clauses.iter().enumerate() {
                if idx > 0 {
                    out.push_str(" AND ");
                }
                write_expr(pred.as_typed_expr(), out, ctx, "q", block.input_columns)?;
            }
            out.push(')');
        }
    }

    Ok(())
}

fn write_group_by(
    groups: &[TypedExpr],
    input_columns: &[TypedColumn],
    out: &mut String,
    ctx: &mut RenderContext<'_>,
) -> Result<(), DiagnosticBundle> {
    if groups.is_empty() {
        return Ok(());
    }
    out.push_str(" GROUP BY ");
    match ctx.target {
        Target::ClickHouse => {
            for (idx, expr) in groups.iter().enumerate() {
                if idx > 0 {
                    out.push_str(", ");
                }
                write_expr(expr, out, ctx, "q", input_columns)?;
            }
        }
        Target::DuckDB | Target::PostgreSQL => {
            for ordinal in 1..=groups.len() {
                if ordinal > 1 {
                    out.push_str(", ");
                }
                let _ = write!(out, "{ordinal}");
            }
        }
    }
    Ok(())
}

fn write_order_limit_offset(
    block: &SelectBlock<'_>,
    out: &mut String,
    ctx: &mut RenderContext<'_>,
) -> Result<(), DiagnosticBundle> {
    // ORDER BY clause
    if let Some(keys) = block.order_by {
        out.push_str(" ORDER BY ");
        for (idx, (expr, order, nulls)) in keys.iter().enumerate() {
            if idx > 0 {
                out.push_str(", ");
            }
            write_expr(expr, out, ctx, "q", block.input_columns)?;
            let _ = write!(out, " {order} {nulls}");
        }
    }

    // LIMIT / OFFSET clauses (SQL evaluates OFFSET before LIMIT)
    if let Some(limit) = block.limit {
        out.push_str(" LIMIT ");
        bind_into(out, ctx, ValueType::Int, json!(limit));
    }
    if let Some(offset) = block.offset {
        out.push_str(" OFFSET ");
        bind_into(out, ctx, ValueType::Int, json!(offset));
        if ctx.target == Target::ClickHouse && block.limit.is_none() {
            out.push_str(" ROWS");
        }
    }

    Ok(())
}

fn write_clickhouse_derived_aggregate_block(
    block: &SelectBlock<'_>,
    groups: &[TypedExpr],
    aggregations: &[TypedAggregation],
    columns: &[TypedColumn],
    out: &mut String,
    ctx: &mut RenderContext<'_>,
) -> Result<(), DiagnosticBundle> {
    let internal_names: Vec<String> = (0..groups.len())
        .map(|index| fresh_group_alias(index, block.input_columns, columns))
        .collect();

    out.push_str("SELECT ");
    let mut first = true;
    for (index, internal_name) in internal_names.iter().enumerate() {
        if !first {
            out.push_str(", ");
        }
        first = false;
        let quoted_internal = quote_identifier(internal_name, ctx.target);
        let alias_name = columns
            .get(index)
            .map(|column| column.name.as_str())
            .or_else(|| groups.get(index).and_then(|g| g.symbol.as_deref()))
            .unwrap_or("group");
        let quoted_alias = quote_identifier(alias_name, ctx.target);
        let _ = write!(out, "b.{quoted_internal} AS {quoted_alias}");
    }
    for agg in aggregations {
        if !first {
            out.push_str(", ");
        }
        first = false;
        write_aggregate(agg, out, ctx, "b", block.input_columns)?;
    }

    out.push_str(" FROM (SELECT ");
    let mut first_derived = true;
    if !block.input_columns.is_empty() {
        out.push_str("q.*");
        first_derived = false;
    }
    for (expr, internal_name) in groups.iter().zip(internal_names.iter()) {
        if !first_derived {
            out.push_str(", ");
        }
        first_derived = false;
        write_expr(expr, out, ctx, "q", block.input_columns)?;
        out.push_str(" AS ");
        out.push_str(&quote_identifier(internal_name, ctx.target));
    }
    write_from_and_where(block, out, ctx)?;
    out.push_str(") AS b GROUP BY ");
    for (idx, internal_name) in internal_names.iter().enumerate() {
        if idx > 0 {
            out.push_str(", ");
        }
        let quoted_internal = quote_identifier(internal_name, ctx.target);
        let _ = write!(out, "b.{quoted_internal}");
    }
    write_order_limit_offset(block, out, ctx)?;
    Ok(())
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

fn peel_raw_collector_eq(expr: &Expr) -> Option<(&str, Option<Expr>)> {
    if let Some(value) = match_collector_eq_string(expr) {
        return Some((value, None));
    }
    if let Expr::BinaryOp {
        left,
        op: BinOp::And,
        right,
    } = expr
    {
        if let Some((value, rem_left)) = peel_raw_collector_eq(left) {
            let remaining = match rem_left {
                None => (**right).clone(),
                Some(rl) => Expr::BinaryOp {
                    left: Box::new(rl),
                    op: BinOp::And,
                    right: right.clone(),
                },
            };
            return Some((value, Some(remaining)));
        }
    }
    None
}

fn extract_raw_collector_scope_predicate<'a>(
    predicate: &'a TypedExpr,
    scan_columns: &[TypedColumn],
    physical_columns: &[PhysicalColumn],
) -> Option<(&'a str, Option<Expr>)> {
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
    peel_raw_collector_eq(&predicate.expr)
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

fn write_timeseries_bucket(
    interval: &crate::ast::Duration,
    out: &mut String,
    ctx: &mut RenderContext<'_>,
) -> Result<(), DiagnosticBundle> {
    let ts_col = quote_identifier("timestamp", ctx.target);
    match ctx.target {
        Target::DuckDB => {
            out.push_str("time_bucket(");
            write_duration(interval, out, ctx)?;
            let _ = write!(out, ", q.{ts_col})");
        }
        Target::ClickHouse => {
            let _ = write!(out, "toStartOfInterval(q.{ts_col}, ");
            write_duration(interval, out, ctx)?;
            out.push(')');
        }
        Target::PostgreSQL => {
            out.push_str("date_bin(");
            write_duration(interval, out, ctx)?;
            let _ = write!(out, ", q.{ts_col}, TIMESTAMP 'epoch')");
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

struct DedupAggregatePlan<'a> {
    percentile_batches: Vec<PercentileBatch<'a>>,
    pg_last_args: Vec<&'a TypedExpr>,
    plans: Vec<AggPlan>,
}

fn build_dedup_aggregate_plan<'a>(
    aggregations: &'a [TypedAggregation],
    target: Target,
) -> Result<Option<DedupAggregatePlan<'a>>, DiagnosticBundle> {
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
    if !has_batched_percentiles && !has_pg_last {
        return Ok(None);
    }

    Ok(Some(DedupAggregatePlan {
        percentile_batches,
        pg_last_args,
        plans,
    }))
}

fn write_dedup_aggregate_block(
    block: &SelectBlock<'_>,
    groups: &[TypedExpr],
    aggregations: &[TypedAggregation],
    columns: &[TypedColumn],
    dedup: &DedupAggregatePlan<'_>,
    out: &mut String,
    ctx: &mut RenderContext<'_>,
) -> Result<(), DiagnosticBundle> {
    let wrap_for_order = block.order_by.is_some();
    if wrap_for_order {
        out.push_str("SELECT * FROM (");
    }

    // Outer SELECT (no bind parameters — only references aliases on `a`)
    out.push_str("SELECT ");
    let mut first_outer = true;
    for i in 0..groups.len() {
        if !first_outer {
            out.push_str(", ");
        }
        first_outer = false;
        let inner_alias = quote_identifier(&format!("__lql_g_{i}"), ctx.target);
        if let Some(column) = columns.get(i) {
            let out_alias = quote_identifier(&column.name, ctx.target);
            let _ = write!(out, "a.{inner_alias} AS {out_alias}");
        } else {
            let _ = write!(out, "a.{inner_alias}");
        }
    }
    for (idx, (agg, plan)) in aggregations.iter().zip(dedup.plans.iter()).enumerate() {
        if !first_outer {
            out.push_str(", ");
        }
        first_outer = false;
        let out_alias = quote_identifier(&agg.alias, ctx.target);
        match plan {
            AggPlan::Direct => {
                let inner_alias = quote_identifier(&format!("__lql_agg_{idx}"), ctx.target);
                let _ = write!(out, "a.{inner_alias} AS {out_alias}");
            }
            AggPlan::BatchedPercentile {
                batch_index,
                position,
            } => {
                let inner_alias = quote_identifier(&format!("__lql_pct_{batch_index}"), ctx.target);
                let _ = write!(out, "a.{inner_alias}[{position}] AS {out_alias}");
            }
            AggPlan::PostgresLast { last_index } => {
                let inner_alias = quote_identifier(&format!("__lql_last_{last_index}"), ctx.target);
                let _ = write!(
                    out,
                    "a.{inner_alias}[array_length(a.{inner_alias}, 1)] AS {out_alias}"
                );
            }
        }
    }

    let ch_derived_groups: Option<Vec<String>> = if ctx.target == Target::ClickHouse
        && !groups.is_empty()
        && !groups
            .iter()
            .all(|expr| is_direct_input_column(expr, block.input_columns))
    {
        Some(
            (0..groups.len())
                .map(|index| fresh_group_alias(index, block.input_columns, columns))
                .collect(),
        )
    } else {
        None
    };
    let source_alias = if ch_derived_groups.is_some() {
        "b"
    } else {
        "q"
    };

    // Inner aggregate SELECT
    out.push_str(" FROM (SELECT ");
    let mut first_inner = true;
    for (i, group_expr) in groups.iter().enumerate() {
        if !first_inner {
            out.push_str(", ");
        }
        first_inner = false;
        let inner_alias = quote_identifier(&format!("__lql_g_{i}"), ctx.target);
        if let Some(derived_names) = &ch_derived_groups {
            let quoted_derived = quote_identifier(&derived_names[i], ctx.target);
            let _ = write!(out, "b.{quoted_derived} AS {inner_alias}");
        } else {
            write_expr(group_expr, out, ctx, "q", block.input_columns)?;
            let _ = write!(out, " AS {inner_alias}");
        }
    }

    let mut emitted_batches = vec![false; dedup.percentile_batches.len()];
    let mut emitted_lasts = vec![false; dedup.pg_last_args.len()];

    for (idx, (agg, plan)) in aggregations.iter().zip(dedup.plans.iter()).enumerate() {
        match plan {
            AggPlan::Direct => {
                if !first_inner {
                    out.push_str(", ");
                }
                first_inner = false;
                write_aggregate_expr(agg, out, ctx, source_alias, block.input_columns)?;
                let inner_alias = quote_identifier(&format!("__lql_agg_{idx}"), ctx.target);
                let _ = write!(out, " AS {inner_alias}");
            }
            AggPlan::BatchedPercentile { batch_index, .. } => {
                if !emitted_batches[*batch_index] {
                    emitted_batches[*batch_index] = true;
                    if !first_inner {
                        out.push_str(", ");
                    }
                    first_inner = false;
                    let batch = &dedup.percentile_batches[*batch_index];
                    match ctx.target {
                        Target::DuckDB => {
                            out.push_str("quantile_cont(");
                            write_expr(batch.arg, out, ctx, source_alias, block.input_columns)?;
                            out.push_str(", [");
                            for (i, (_, pct)) in batch.members.iter().enumerate() {
                                if i > 0 {
                                    out.push_str(", ");
                                }
                                bind_into(out, ctx, ValueType::Float, json!(pct));
                            }
                            out.push_str("])");
                        }
                        Target::ClickHouse => {
                            out.push_str("quantiles(");
                            for (i, (_, pct)) in batch.members.iter().enumerate() {
                                if i > 0 {
                                    out.push_str(", ");
                                }
                                bind_into(out, ctx, ValueType::Float, json!(pct));
                            }
                            out.push_str(")(");
                            write_expr(batch.arg, out, ctx, source_alias, block.input_columns)?;
                            out.push(')');
                        }
                        Target::PostgreSQL => {
                            out.push_str("percentile_cont(ARRAY[");
                            for (i, (_, pct)) in batch.members.iter().enumerate() {
                                if i > 0 {
                                    out.push_str(", ");
                                }
                                bind_into(out, ctx, ValueType::Float, json!(pct));
                            }
                            out.push_str("]::double precision[]) WITHIN GROUP (ORDER BY ");
                            write_expr(batch.arg, out, ctx, source_alias, block.input_columns)?;
                            out.push(')');
                        }
                    }
                    let inner_alias =
                        quote_identifier(&format!("__lql_pct_{batch_index}"), ctx.target);
                    let _ = write!(out, " AS {inner_alias}");
                }
            }
            AggPlan::PostgresLast { last_index } => {
                if !emitted_lasts[*last_index] {
                    emitted_lasts[*last_index] = true;
                    if !first_inner {
                        out.push_str(", ");
                    }
                    first_inner = false;
                    out.push_str("array_agg(");
                    write_expr(
                        dedup.pg_last_args[*last_index],
                        out,
                        ctx,
                        source_alias,
                        block.input_columns,
                    )?;
                    out.push(')');
                    let inner_alias =
                        quote_identifier(&format!("__lql_last_{last_index}"), ctx.target);
                    let _ = write!(out, " AS {inner_alias}");
                }
            }
        }
    }

    if let Some(derived_names) = &ch_derived_groups {
        out.push_str(" FROM (SELECT ");
        let mut first_derived = true;
        if !block.input_columns.is_empty() {
            out.push_str("q.*");
            first_derived = false;
        }
        for (expr, derived_name) in groups.iter().zip(derived_names.iter()) {
            if !first_derived {
                out.push_str(", ");
            }
            first_derived = false;
            write_expr(expr, out, ctx, "q", block.input_columns)?;
            out.push_str(" AS ");
            out.push_str(&quote_identifier(derived_name, ctx.target));
        }
        write_from_and_where(block, out, ctx)?;
        out.push_str(") AS b GROUP BY ");
        for (idx, derived_name) in derived_names.iter().enumerate() {
            if idx > 0 {
                out.push_str(", ");
            }
            let quoted_derived = quote_identifier(derived_name, ctx.target);
            let _ = write!(out, "b.{quoted_derived}");
        }
    } else {
        write_from_and_where(block, out, ctx)?;
        write_group_by(groups, block.input_columns, out, ctx)?;
    }
    out.push_str(") AS a");

    if wrap_for_order {
        out.push_str(") AS q");
    }

    write_order_limit_offset(block, out, ctx)?;
    Ok(())
}

fn write_aggregate_expr(
    agg: &TypedAggregation,
    out: &mut String,
    ctx: &mut RenderContext<'_>,
    alias: &str,
    input_columns: &[TypedColumn],
) -> Result<(), DiagnosticBundle> {
    match (&agg.function, agg.arg.as_ref()) {
        (AggFunction::Count, None) => out.push_str("COUNT(*)"),
        (AggFunction::Count, Some(arg)) => {
            out.push_str("COUNT(");
            write_expr(arg, out, ctx, alias, input_columns)?;
            out.push(')');
        }
        (AggFunction::DCount, Some(arg)) => {
            out.push_str("COUNT(DISTINCT ");
            write_expr(arg, out, ctx, alias, input_columns)?;
            out.push(')');
        }
        (AggFunction::Sum, Some(arg)) => {
            out.push_str("SUM(");
            write_expr(arg, out, ctx, alias, input_columns)?;
            out.push(')');
        }
        (AggFunction::Avg, Some(arg)) => {
            out.push_str("AVG(");
            write_expr(arg, out, ctx, alias, input_columns)?;
            out.push(')');
        }
        (AggFunction::Min, Some(arg)) => {
            out.push_str("MIN(");
            write_expr(arg, out, ctx, alias, input_columns)?;
            out.push(')');
        }
        (AggFunction::Max, Some(arg)) => {
            out.push_str("MAX(");
            write_expr(arg, out, ctx, alias, input_columns)?;
            out.push(')');
        }
        // FIRST_VALUE/LAST_VALUE are window functions that require an OVER()
        // clause and are invalid in an aggregate (GROUP BY) context. Emit
        // dialect-appropriate aggregate functions instead.
        (AggFunction::First, Some(arg)) => match ctx.target {
            Target::DuckDB => {
                out.push_str("FIRST(");
                write_expr(arg, out, ctx, alias, input_columns)?;
                out.push(')');
            }
            Target::ClickHouse => {
                out.push_str("any_respect_nulls(");
                write_expr(arg, out, ctx, alias, input_columns)?;
                out.push(')');
            }
            Target::PostgreSQL => {
                out.push_str("(array_agg(");
                write_expr(arg, out, ctx, alias, input_columns)?;
                out.push_str("))[1]");
            }
        },
        (AggFunction::Last, Some(arg)) => match ctx.target {
            Target::DuckDB => {
                out.push_str("LAST(");
                write_expr(arg, out, ctx, alias, input_columns)?;
                out.push(')');
            }
            Target::ClickHouse => {
                out.push_str("anyLast_respect_nulls(");
                write_expr(arg, out, ctx, alias, input_columns)?;
                out.push(')');
            }
            Target::PostgreSQL => {
                out.push_str("(array_agg(");
                write_expr(arg, out, ctx, alias, input_columns)?;
                out.push_str("))[array_length(array_agg(");
                write_expr(arg, out, ctx, alias, input_columns)?;
                out.push_str("), 1)]");
            }
        },
        (func, Some(arg)) => {
            let pct = percentile_fraction(func)?.unwrap_or(0.5);
            match ctx.target {
                Target::DuckDB => {
                    out.push_str("quantile_cont(");
                    write_expr(arg, out, ctx, alias, input_columns)?;
                    out.push_str(", ");
                    bind_into(out, ctx, ValueType::Float, json!(pct));
                    out.push(')');
                }
                Target::ClickHouse => {
                    out.push_str("quantile(");
                    bind_into(out, ctx, ValueType::Float, json!(pct));
                    out.push_str(")(");
                    write_expr(arg, out, ctx, alias, input_columns)?;
                    out.push(')');
                }
                Target::PostgreSQL => {
                    out.push_str("percentile_cont(");
                    bind_into(out, ctx, ValueType::Float, json!(pct));
                    out.push_str(") WITHIN GROUP (ORDER BY ");
                    write_expr(arg, out, ctx, alias, input_columns)?;
                    out.push(')');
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

fn write_aggregate(
    agg: &TypedAggregation,
    out: &mut String,
    ctx: &mut RenderContext<'_>,
    alias: &str,
    input_columns: &[TypedColumn],
) -> Result<(), DiagnosticBundle> {
    write_aggregate_expr(agg, out, ctx, alias, input_columns)?;
    out.push_str(" AS ");
    out.push_str(&quote_identifier(&agg.alias, ctx.target));
    Ok(())
}

fn write_attrs_column(
    name: &str,
    alias: &str,
    target: Target,
    span: Span,
    out: &mut String,
) -> Result<(), DiagnosticBundle> {
    let path = name.strip_prefix("attrs.").unwrap_or("");
    if path.is_empty()
        || !crate::escape::is_safe_schema_name(path)
        || path
            .split('.')
            .any(|segment| segment.is_empty() || !crate::escape::is_safe_schema_name(segment))
    {
        return Err(DiagnosticBundle::one(Diagnostic::error(
            "LQL102",
            format!("invalid attrs field path '{name}'"),
            Some(span),
        )));
    }
    let attrs_ident = quote_identifier("attrs", target);
    match target {
        Target::DuckDB => {
            let _ = write!(out, "json_extract_string({alias}.{attrs_ident}, '$.");
            for (idx, segment) in path.split('.').enumerate() {
                if idx > 0 {
                    out.push('.');
                }
                out.push_str(&crate::escape::escape_string_literal(segment, target));
            }
            out.push_str("')");
        }
        Target::ClickHouse => {
            let _ = write!(out, "JSONExtract({alias}.{attrs_ident}, ");
            for (idx, segment) in path.split('.').enumerate() {
                if idx > 0 {
                    out.push_str(", ");
                }
                out.push('\'');
                out.push_str(&crate::escape::escape_string_literal(segment, target));
                out.push('\'');
            }
            out.push_str(", 'Nullable(String)')");
        }
        Target::PostgreSQL => {
            let _ = write!(out, "({alias}.{attrs_ident}::jsonb #>> ARRAY[");
            for (idx, segment) in path.split('.').enumerate() {
                if idx > 0 {
                    out.push_str(", ");
                }
                out.push('\'');
                out.push_str(&crate::escape::escape_string_literal(segment, target));
                out.push('\'');
            }
            out.push_str("])");
        }
    }
    Ok(())
}

struct ExprRenderEnv<'a> {
    alias: &'a str,
    input_columns: &'a [TypedColumn],
}

fn write_expr(
    expr: &TypedExpr,
    out: &mut String,
    ctx: &mut RenderContext<'_>,
    alias: &str,
    input_columns: &[TypedColumn],
) -> Result<(), DiagnosticBundle> {
    let env = ExprRenderEnv {
        alias,
        input_columns,
    };
    write_expr_with_depth(&expr.expr, &expr.field_type, expr.span, out, ctx, &env, 0)
}

fn write_expr_with_depth(
    expr: &Expr,
    field_type: &ValueType,
    span: Span,
    out: &mut String,
    ctx: &mut RenderContext<'_>,
    env: &ExprRenderEnv<'_>,
    depth: usize,
) -> Result<(), DiagnosticBundle> {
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
        Expr::Alias { expr, .. } => {
            write_expr_with_depth(expr, field_type, span, out, ctx, env, next_depth)
        }
        Expr::Column(name) => {
            if name == "*" {
                out.push('*');
            } else if name.starts_with("attrs.")
                && !env.input_columns.iter().any(|column| column.name == *name)
            {
                write_attrs_column(name, env.alias, ctx.target, span, out)?;
            } else {
                out.push_str(env.alias);
                out.push('.');
                out.push_str(&quote_identifier(name, ctx.target));
            }
            Ok(())
        }
        Expr::Parameter(name) => Err(DiagnosticBundle::one(Diagnostic::error(
            "LQL103",
            format!("missing parameter '${name}'"),
            Some(span),
        ))),
        Expr::Literal(lit) => write_literal(lit, field_type, out, ctx),
        Expr::Wildcard => {
            out.push('*');
            Ok(())
        }
        Expr::UnaryOp { op, expr: inner } => {
            match op {
                UnaryOp::Not => out.push_str("NOT ("),
                UnaryOp::Neg => out.push_str("-("),
            }
            write_expr_with_depth(inner, &unknown, empty_span, out, ctx, env, next_depth)?;
            out.push(')');
            Ok(())
        }
        Expr::BinaryOp { left, op, right } => {
            if matches!(op, BinOp::Eq | BinOp::Neq) && (is_null_expr(left) || is_null_expr(right)) {
                let value = if is_null_expr(left) { right } else { left };
                out.push('(');
                write_expr_with_depth(value, &unknown, empty_span, out, ctx, env, next_depth)?;
                if matches!(op, BinOp::Neq) {
                    out.push_str(" IS NOT NULL)");
                } else {
                    out.push_str(" IS NULL)");
                }
                return Ok(());
            }
            out.push('(');
            match op {
                BinOp::Contains | BinOp::Has => match ctx.target {
                    Target::DuckDB => {
                        out.push_str("contains(");
                        write_expr_with_depth(
                            left, &unknown, empty_span, out, ctx, env, next_depth,
                        )?;
                        out.push_str(", ");
                        write_expr_with_depth(
                            right, &unknown, empty_span, out, ctx, env, next_depth,
                        )?;
                        out.push(')');
                    }
                    Target::ClickHouse => {
                        out.push_str("position(");
                        write_expr_with_depth(
                            left, &unknown, empty_span, out, ctx, env, next_depth,
                        )?;
                        out.push_str(", ");
                        write_expr_with_depth(
                            right, &unknown, empty_span, out, ctx, env, next_depth,
                        )?;
                        out.push_str(") > 0");
                    }
                    Target::PostgreSQL => {
                        out.push_str("POSITION(");
                        write_expr_with_depth(
                            right, &unknown, empty_span, out, ctx, env, next_depth,
                        )?;
                        out.push_str(" IN ");
                        write_expr_with_depth(
                            left, &unknown, empty_span, out, ctx, env, next_depth,
                        )?;
                        out.push_str(") > 0");
                    }
                },
                BinOp::StartsWith => match ctx.target {
                    Target::DuckDB | Target::PostgreSQL => {
                        out.push_str("starts_with(");
                        write_expr_with_depth(
                            left, &unknown, empty_span, out, ctx, env, next_depth,
                        )?;
                        out.push_str(", ");
                        write_expr_with_depth(
                            right, &unknown, empty_span, out, ctx, env, next_depth,
                        )?;
                        out.push(')');
                    }
                    Target::ClickHouse => {
                        out.push_str("startsWith(");
                        write_expr_with_depth(
                            left, &unknown, empty_span, out, ctx, env, next_depth,
                        )?;
                        out.push_str(", ");
                        write_expr_with_depth(
                            right, &unknown, empty_span, out, ctx, env, next_depth,
                        )?;
                        out.push(')');
                    }
                },
                BinOp::EndsWith => match ctx.target {
                    Target::DuckDB => {
                        out.push_str("ends_with(");
                        write_expr_with_depth(
                            left, &unknown, empty_span, out, ctx, env, next_depth,
                        )?;
                        out.push_str(", ");
                        write_expr_with_depth(
                            right, &unknown, empty_span, out, ctx, env, next_depth,
                        )?;
                        out.push(')');
                    }
                    Target::ClickHouse => {
                        out.push_str("endsWith(");
                        write_expr_with_depth(
                            left, &unknown, empty_span, out, ctx, env, next_depth,
                        )?;
                        out.push_str(", ");
                        write_expr_with_depth(
                            right, &unknown, empty_span, out, ctx, env, next_depth,
                        )?;
                        out.push(')');
                    }
                    Target::PostgreSQL => {
                        out.push_str("starts_with(reverse(");
                        write_expr_with_depth(
                            left, &unknown, empty_span, out, ctx, env, next_depth,
                        )?;
                        out.push_str("), reverse(");
                        write_expr_with_depth(
                            right, &unknown, empty_span, out, ctx, env, next_depth,
                        )?;
                        out.push_str("))");
                    }
                },
                BinOp::Matches | BinOp::NotMatches => match ctx.target {
                    Target::DuckDB => {
                        if matches!(op, BinOp::NotMatches) {
                            out.push_str("NOT ");
                        }
                        out.push_str("regexp_matches(");
                        write_expr_with_depth(
                            left, &unknown, empty_span, out, ctx, env, next_depth,
                        )?;
                        out.push_str(", ");
                        write_expr_with_depth(
                            right, &unknown, empty_span, out, ctx, env, next_depth,
                        )?;
                        out.push(')');
                    }
                    Target::ClickHouse => {
                        if matches!(op, BinOp::NotMatches) {
                            out.push_str("NOT ");
                        }
                        out.push_str("match(");
                        write_expr_with_depth(
                            left, &unknown, empty_span, out, ctx, env, next_depth,
                        )?;
                        out.push_str(", ");
                        write_expr_with_depth(
                            right, &unknown, empty_span, out, ctx, env, next_depth,
                        )?;
                        out.push(')');
                    }
                    Target::PostgreSQL => {
                        write_expr_with_depth(
                            left, &unknown, empty_span, out, ctx, env, next_depth,
                        )?;
                        if matches!(op, BinOp::NotMatches) {
                            out.push_str(" !~ ");
                        } else {
                            out.push_str(" ~ ");
                        }
                        write_expr_with_depth(
                            right, &unknown, empty_span, out, ctx, env, next_depth,
                        )?;
                    }
                },
                BinOp::Div if ctx.target == Target::PostgreSQL => {
                    out.push_str("CAST(");
                    write_expr_with_depth(left, &unknown, empty_span, out, ctx, env, next_depth)?;
                    out.push_str(" AS DOUBLE PRECISION) / ");
                    write_expr_with_depth(right, &unknown, empty_span, out, ctx, env, next_depth)?;
                }
                BinOp::Mod if ctx.target == Target::PostgreSQL => {
                    let result_type =
                        infer_expr_type(expr, field_type, env.input_columns, ctx.target, depth);
                    match result_type {
                        ValueType::Int => {
                            out.push_str("MOD(CAST(");
                            write_expr_with_depth(
                                left, &unknown, empty_span, out, ctx, env, next_depth,
                            )?;
                            out.push_str(" AS BIGINT), CAST(");
                            write_expr_with_depth(
                                right, &unknown, empty_span, out, ctx, env, next_depth,
                            )?;
                            out.push_str(" AS BIGINT))");
                        }
                        ValueType::Float => {
                            out.push_str(
                                "SELECT CASE WHEN v.x IS NULL OR v.y IS NULL THEN NULL::double precision WHEN v.y = 0.0::double precision THEN v.x / v.y WHEN v.x = 'NaN'::double precision OR v.y = 'NaN'::double precision OR ABS(v.x) = 'Infinity'::double precision THEN 'NaN'::double precision WHEN ABS(v.y) = 'Infinity'::double precision OR ABS(v.x) < ABS(v.y) THEN v.x WHEN ABS(v.y) < 1e299::double precision AND ABS(v.x) < ABS(v.y) * 67108864.0::double precision THEN CASE WHEN v.x < 0.0::double precision THEN -1.0::double precision ELSE 1.0::double precision END * CASE WHEN ABS(v.x) - ABS(v.y) < ABS(v.y) THEN ABS(v.x) - ABS(v.y) ELSE CASE WHEN (ABS(v.x) - TRUNC(ABS(v.x) / ABS(v.y)) * ((ABS(v.y) * 134217729.0::double precision) - ((ABS(v.y) * 134217729.0::double precision) - ABS(v.y)))) - TRUNC(ABS(v.x) / ABS(v.y)) * (ABS(v.y) - ((ABS(v.y) * 134217729.0::double precision) - ((ABS(v.y) * 134217729.0::double precision) - ABS(v.y)))) < 0.0::double precision THEN ((ABS(v.x) - TRUNC(ABS(v.x) / ABS(v.y)) * ((ABS(v.y) * 134217729.0::double precision) - ((ABS(v.y) * 134217729.0::double precision) - ABS(v.y)))) - TRUNC(ABS(v.x) / ABS(v.y)) * (ABS(v.y) - ((ABS(v.y) * 134217729.0::double precision) - ((ABS(v.y) * 134217729.0::double precision) - ABS(v.y))))) + ABS(v.y) ELSE (ABS(v.x) - TRUNC(ABS(v.x) / ABS(v.y)) * ((ABS(v.y) * 134217729.0::double precision) - ((ABS(v.y) * 134217729.0::double precision) - ABS(v.y)))) - TRUNC(ABS(v.x) / ABS(v.y)) * (ABS(v.y) - ((ABS(v.y) * 134217729.0::double precision) - ((ABS(v.y) * 134217729.0::double precision) - ABS(v.y)))) END END ELSE (WITH RECURSIVE __lql_m(r, y, yh, yl, ly, sc, it) AS (SELECT b.r0, b.y0, b.t - (b.t - b.y0), b.y0 - (b.t - (b.t - b.y0)), FLOOR(LN(b.y0) / LN(2.0::double precision)), b.sc, 0 FROM (SELECT ABS(v.x) * s.sc AS r0, ABS(v.y) * s.sc AS y0, ABS(v.y) * s.sc * 134217729.0::double precision AS t, s.sc FROM (SELECT CASE WHEN ABS(v.y) >= 1e299::double precision THEN POWER(2.0::double precision, -54.0::double precision) ELSE 1.0::double precision END AS sc) AS s) AS b UNION ALL SELECT CASE WHEN nr.r0 < 0.0::double precision THEN nr.r0 + ys.ys WHEN nr.r0 >= ys.ys THEN nr.r0 - ys.ys ELSE nr.r0 END, m.y, m.yh, m.yl, m.ly, m.sc, m.it + 1 FROM __lql_m AS m CROSS JOIN LATERAL (SELECT GREATEST(FLOOR(LN(m.r) / LN(2.0::double precision)) - m.ly - 23.0::double precision, 0.0::double precision) AS k) AS dk CROSS JOIN LATERAL (SELECT POWER(2.0::double precision, LEAST(dk.k, 1023.0::double precision)) AS p1, POWER(2.0::double precision, LEAST(GREATEST(dk.k - 1023.0::double precision, 0.0::double precision), 1023.0::double precision)) AS p2, POWER(2.0::double precision, GREATEST(dk.k - 2046.0::double precision, 0.0::double precision)) AS p3) AS pk CROSS JOIN LATERAL (SELECT m.y * pk.p1 * pk.p2 * pk.p3 AS ys, m.yh * pk.p1 * pk.p2 * pk.p3 AS yhs, m.yl * pk.p1 * pk.p2 * pk.p3 AS yls) AS ys CROSS JOIN LATERAL (SELECT TRUNC(m.r / ys.ys) AS q) AS qv CROSS JOIN LATERAL (SELECT CASE WHEN qv.q = 1.0::double precision THEN m.r - ys.ys ELSE (m.r - qv.q * ys.yhs) - qv.q * ys.yls END AS r0) AS nr WHERE m.r >= m.y AND m.it < 128) SELECT CASE WHEN v.x < 0.0::double precision THEN -(r / sc) ELSE r / sc END FROM __lql_m WHERE r < y OR it >= 128 LIMIT 1) END FROM (VALUES (CAST(",
                            );
                            write_expr_with_depth(
                                left, &unknown, empty_span, out, ctx, env, next_depth,
                            )?;
                            out.push_str(" AS DOUBLE PRECISION), CAST(");
                            write_expr_with_depth(
                                right, &unknown, empty_span, out, ctx, env, next_depth,
                            )?;
                            out.push_str(" AS DOUBLE PRECISION))) AS v(x, y)");
                        }
                        _ => {
                            out.push_str("MOD(CAST(");
                            write_expr_with_depth(
                                left, &unknown, empty_span, out, ctx, env, next_depth,
                            )?;
                            out.push_str(" AS NUMERIC), CAST(");
                            write_expr_with_depth(
                                right, &unknown, empty_span, out, ctx, env, next_depth,
                            )?;
                            out.push_str(" AS NUMERIC))");
                        }
                    }
                }
                _ => {
                    write_expr_with_depth(left, &unknown, empty_span, out, ctx, env, next_depth)?;
                    let _ = write!(out, " {op} ");
                    write_expr_with_depth(right, &unknown, empty_span, out, ctx, env, next_depth)?;
                }
            }
            out.push(')');
            Ok(())
        }
        Expr::InList {
            expr: value,
            values,
            negated,
        } => {
            let has_null_literal = values.iter().any(is_null_expr);
            let wrap_ch_null = ctx.target == Target::ClickHouse && has_null_literal;
            if wrap_ch_null {
                out.push('(');
            }
            write_expr_with_depth(value, &unknown, empty_span, out, ctx, env, next_depth)?;
            if *negated {
                out.push_str(" NOT IN (");
            } else {
                out.push_str(" IN (");
            }
            for (idx, v) in values.iter().enumerate() {
                if idx > 0 {
                    out.push_str(", ");
                }
                write_expr_with_depth(v, &unknown, empty_span, out, ctx, env, next_depth)?;
            }
            out.push(')');
            // ClickHouse's default `transform_null_in = 0` treats NULL in an IN/NOT IN
            // tuple as non-matching instead of applying SQL three-valued logic.
            if wrap_ch_null {
                if *negated {
                    out.push_str(" AND NULL)");
                } else {
                    out.push_str(" OR NULL)");
                }
            }
            Ok(())
        }
        Expr::Between {
            expr: value,
            low,
            high,
            negated,
        } => {
            out.push('(');
            write_expr_with_depth(value, &unknown, empty_span, out, ctx, env, next_depth)?;
            if *negated {
                out.push_str(" NOT BETWEEN ");
            } else {
                out.push_str(" BETWEEN ");
            }
            write_expr_with_depth(low, &unknown, empty_span, out, ctx, env, next_depth)?;
            out.push_str(" AND ");
            write_expr_with_depth(high, &unknown, empty_span, out, ctx, env, next_depth)?;
            out.push(')');
            Ok(())
        }
        Expr::Function { name, args } => {
            write_function_expr(name, args, span, out, ctx, env, next_depth)
        }
    }
}

fn infer_expr_type(
    expr: &Expr,
    field_type: &ValueType,
    input_columns: &[TypedColumn],
    target: Target,
    depth: usize,
) -> ValueType {
    if depth > MAX_RENDER_EXPR_DEPTH {
        return ValueType::Unknown;
    }
    let next_depth = depth + 1;
    let unknown = ValueType::Unknown;
    match expr {
        Expr::Alias { expr, .. } => {
            infer_expr_type(expr, field_type, input_columns, target, next_depth)
        }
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
                    .unwrap_or_else(|| {
                        if *field_type != ValueType::Unknown {
                            field_type.clone()
                        } else {
                            ValueType::Dynamic
                        }
                    })
            }
        }
        Expr::Parameter(_) | Expr::Wildcard => ValueType::Unknown,
        Expr::Literal(lit) => match lit {
            Literal::Duration(_) => ValueType::Duration,
            Literal::Null => ValueType::Unknown,
            _ => {
                if *field_type != ValueType::Unknown {
                    field_type.clone()
                } else {
                    match lit {
                        Literal::String(_) => ValueType::String,
                        Literal::Timestamp(_) => ValueType::Timestamp,
                        Literal::Dynamic(_) => ValueType::Dynamic,
                        Literal::Integer(_) => ValueType::Int,
                        Literal::Float(_) => ValueType::Float,
                        Literal::Bool(_) => ValueType::Bool,
                        Literal::Null | Literal::Duration(_) => unreachable!(),
                    }
                }
            }
        },
        Expr::UnaryOp { op, expr: inner } => match op {
            UnaryOp::Not => ValueType::Bool,
            UnaryOp::Neg => infer_expr_type(inner, &unknown, input_columns, target, next_depth),
        },
        Expr::BinaryOp { left, op, right } => {
            if matches!(op, BinOp::Eq | BinOp::Neq) && (is_null_expr(left) || is_null_expr(right)) {
                return ValueType::Bool;
            }
            let left_ty = infer_expr_type(left, &unknown, input_columns, target, next_depth);
            let right_ty = infer_expr_type(right, &unknown, input_columns, target, next_depth);
            match op {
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
                        crate::ir::numeric_binary_type(op, &left_ty, &right_ty, target)
                    } else if field_type.is_numeric() {
                        field_type.clone()
                    } else {
                        ValueType::Unknown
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
                    .map(|arg| infer_expr_type(arg, &unknown, input_columns, target, next_depth))
                    .unwrap_or(ValueType::Unknown),
                crate::functions::ReturnType::CommonFrom(start) => args
                    .get(*start..)
                    .and_then(|slice| {
                        let first = slice.first()?;
                        let mut acc =
                            infer_expr_type(first, &unknown, input_columns, target, next_depth);
                        for arg in &slice[1..] {
                            let ty =
                                infer_expr_type(arg, &unknown, input_columns, target, next_depth);
                            acc = crate::ir::common_value_type(&acc, &ty)?;
                        }
                        Some(acc)
                    })
                    .unwrap_or(ValueType::Unknown),
            }
        }
    }
}

#[inline(never)]
fn write_function_expr(
    name: &str,
    args: &[Expr],
    span: Span,
    out: &mut String,
    ctx: &mut RenderContext<'_>,
    env: &ExprRenderEnv<'_>,
    next_depth: usize,
) -> Result<(), DiagnosticBundle> {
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
    let unknown = ValueType::Unknown;
    let empty_span = Span::empty(0);
    let write_arg = |arg: &Expr, out: &mut String, ctx: &mut RenderContext<'_>| {
        write_expr_with_depth(arg, &unknown, empty_span, out, ctx, env, next_depth)
    };
    match signature.name {
        "if" => {
            out.push_str("CASE WHEN ");
            write_arg(&args[0], out, ctx)?;
            out.push_str(" THEN ");
            write_arg(&args[1], out, ctx)?;
            out.push_str(" ELSE ");
            write_arg(&args[2], out, ctx)?;
            out.push_str(" END");
        }
        "ago" => {
            match ctx.target {
                Target::DuckDB => out.push_str("CAST(NOW() AS TIMESTAMP) - "),
                Target::ClickHouse | Target::PostgreSQL => out.push_str("NOW() - "),
            }
            write_arg(&args[0], out, ctx)?;
        }
        "tolower" => {
            out.push_str("LOWER(");
            write_arg(&args[0], out, ctx)?;
            out.push(')');
        }
        "toupper" => {
            out.push_str("UPPER(");
            write_arg(&args[0], out, ctx)?;
            out.push(')');
        }
        "strlen" => {
            match ctx.target {
                Target::ClickHouse => out.push_str("lengthUTF8("),
                Target::DuckDB | Target::PostgreSQL => out.push_str("LENGTH("),
            }
            write_arg(&args[0], out, ctx)?;
            out.push(')');
        }
        "trim" => {
            out.push_str("TRIM(");
            write_arg(&args[0], out, ctx)?;
            out.push(')');
        }
        "substring" => {
            match ctx.target {
                Target::DuckDB => out.push_str("SUBSTRING("),
                Target::ClickHouse => out.push_str("substringUTF8("),
                Target::PostgreSQL => out.push_str("SUBSTR("),
            }
            write_arg(&args[0], out, ctx)?;
            out.push_str(", ");
            write_arg(&args[1], out, ctx)?;
            out.push_str(", ");
            write_arg(&args[2], out, ctx)?;
            out.push(')');
        }
        "typeof" => {
            write_typeof(&args[0], out, ctx, env, next_depth)?;
        }
        "replace" => {
            match ctx.target {
                Target::ClickHouse => out.push_str("replaceAll("),
                Target::DuckDB | Target::PostgreSQL => out.push_str("REPLACE("),
            }
            write_arg(&args[0], out, ctx)?;
            out.push_str(", ");
            write_arg(&args[1], out, ctx)?;
            out.push_str(", ");
            write_arg(&args[2], out, ctx)?;
            out.push(')');
        }
        "to_string" => match ctx.target {
            Target::DuckDB => {
                out.push_str("CAST(");
                write_arg(&args[0], out, ctx)?;
                out.push_str(" AS VARCHAR)");
            }
            Target::ClickHouse => {
                out.push_str("toString(");
                write_arg(&args[0], out, ctx)?;
                out.push(')');
            }
            Target::PostgreSQL => {
                out.push_str("CAST(");
                write_arg(&args[0], out, ctx)?;
                out.push_str(" AS TEXT)");
            }
        },
        "to_int" => match ctx.target {
            Target::DuckDB | Target::PostgreSQL => {
                out.push_str("CAST(");
                write_arg(&args[0], out, ctx)?;
                out.push_str(" AS BIGINT)");
            }
            Target::ClickHouse => {
                out.push_str("toInt64(");
                write_arg(&args[0], out, ctx)?;
                out.push(')');
            }
        },
        "to_float" => match ctx.target {
            Target::DuckDB => {
                out.push_str("CAST(");
                write_arg(&args[0], out, ctx)?;
                out.push_str(" AS DOUBLE)");
            }
            Target::ClickHouse => {
                out.push_str("toFloat64(");
                write_arg(&args[0], out, ctx)?;
                out.push(')');
            }
            Target::PostgreSQL => {
                out.push_str("CAST(");
                write_arg(&args[0], out, ctx)?;
                out.push_str(" AS DOUBLE PRECISION)");
            }
        },
        "abs" => {
            out.push_str("ABS(");
            write_arg(&args[0], out, ctx)?;
            out.push(')');
        }
        "round" => {
            if ctx.target == Target::PostgreSQL && args.len() == 2 {
                out.push_str("CAST(ROUND(CAST(");
                write_arg(&args[0], out, ctx)?;
                out.push_str(" AS NUMERIC), CAST(");
                write_arg(&args[1], out, ctx)?;
                out.push_str(" AS INTEGER)) AS DOUBLE PRECISION)");
            } else {
                out.push_str("ROUND(");
                for (idx, a) in args.iter().enumerate() {
                    if idx > 0 {
                        out.push_str(", ");
                    }
                    write_arg(a, out, ctx)?;
                }
                out.push(')');
            }
        }
        "floor" => {
            out.push_str("FLOOR(");
            write_arg(&args[0], out, ctx)?;
            out.push(')');
        }
        "ceil" => {
            out.push_str("CEIL(");
            write_arg(&args[0], out, ctx)?;
            out.push(')');
        }
        "sqrt" => {
            out.push_str("SQRT(");
            write_arg(&args[0], out, ctx)?;
            out.push(')');
        }
        "log" => {
            match ctx.target {
                Target::ClickHouse => out.push_str("log("),
                Target::DuckDB | Target::PostgreSQL => out.push_str("LN("),
            }
            write_arg(&args[0], out, ctx)?;
            out.push(')');
        }
        "coalesce" => {
            out.push_str("COALESCE(");
            for (idx, a) in args.iter().enumerate() {
                if idx > 0 {
                    out.push_str(", ");
                }
                write_arg(a, out, ctx)?;
            }
            out.push(')');
        }
        "now" => match ctx.target {
            Target::DuckDB => out.push_str("CAST(NOW() AS TIMESTAMP)"),
            _ => out.push_str("NOW()"),
        },
        "isempty" => {
            out.push_str("(COALESCE(");
            write_arg(&args[0], out, ctx)?;
            out.push_str(", '') = '')");
        }
        "isnotempty" => {
            out.push_str("(COALESCE(");
            write_arg(&args[0], out, ctx)?;
            out.push_str(", '') != '')");
        }
        "array_length" => {
            match ctx.target {
                Target::DuckDB => out.push_str("ARRAY_LENGTH("),
                Target::ClickHouse => out.push_str("length("),
                Target::PostgreSQL => out.push_str("CARDINALITY("),
            }
            write_arg(&args[0], out, ctx)?;
            out.push(')');
        }
        "split" => match ctx.target {
            Target::DuckDB => {
                out.push_str("STRING_SPLIT(");
                write_arg(&args[0], out, ctx)?;
                out.push_str(", ");
                write_arg(&args[1], out, ctx)?;
                out.push(')');
            }
            Target::ClickHouse => {
                out.push_str("if(isNull(");
                write_arg(&args[0], out, ctx)?;
                out.push_str(") OR isNull(");
                write_arg(&args[1], out, ctx)?;
                out.push_str("), emptyArrayString(), splitByString(ifNull(");
                write_arg(&args[1], out, ctx)?;
                out.push_str(", ''), ifNull(");
                write_arg(&args[0], out, ctx)?;
                out.push_str(", '')))");
            }
            Target::PostgreSQL => {
                out.push_str("string_to_array(");
                write_arg(&args[0], out, ctx)?;
                out.push_str(", ");
                write_arg(&args[1], out, ctx)?;
                out.push(')');
            }
        },
        "bin" => match ctx.target {
            Target::DuckDB => {
                out.push_str("time_bucket(");
                write_arg(&args[1], out, ctx)?;
                out.push_str(", ");
                write_arg(&args[0], out, ctx)?;
                out.push(')');
            }
            Target::ClickHouse => {
                out.push_str("toStartOfInterval(");
                write_arg(&args[0], out, ctx)?;
                out.push_str(", ");
                write_arg(&args[1], out, ctx)?;
                out.push(')');
            }
            Target::PostgreSQL => {
                out.push_str("date_bin(");
                write_arg(&args[1], out, ctx)?;
                out.push_str(", ");
                write_arg(&args[0], out, ctx)?;
                out.push_str(", TIMESTAMP 'epoch')");
            }
        },
        _ => {
            return Err(DiagnosticBundle::one(Diagnostic::error(
                "LQL101",
                format!("function '{}' cannot be rendered for this target", name),
                Some(span),
            )));
        }
    }
    Ok(())
}

fn write_projection_values(
    expressions: &[TypedExpr],
    input_columns: &[TypedColumn],
    columns: &[TypedColumn],
    out: &mut String,
    ctx: &mut RenderContext<'_>,
) -> Result<(), DiagnosticBundle> {
    let input_column_count = input_columns.len();
    let mut column_index = 0usize;
    for (idx, expression) in expressions.iter().enumerate() {
        if idx > 0 {
            out.push_str(", ");
        }
        write_expr(expression, out, ctx, "q", input_columns)?;
        if expression.expr.is_wildcard() {
            column_index = column_index.saturating_add(input_column_count);
        } else {
            if let Some(column) = columns.get(column_index) {
                out.push_str(" AS ");
                out.push_str(&quote_identifier(&column.name, ctx.target));
            }
            column_index = column_index.saturating_add(1);
        }
    }
    Ok(())
}

fn write_typeof(
    arg: &Expr,
    out: &mut String,
    ctx: &mut RenderContext<'_>,
    env: &ExprRenderEnv<'_>,
    depth: usize,
) -> Result<(), DiagnosticBundle> {
    fn write_type_expr(
        arg: &Expr,
        out: &mut String,
        ctx: &mut RenderContext<'_>,
        env: &ExprRenderEnv<'_>,
        depth: usize,
    ) -> Result<(), DiagnosticBundle> {
        let unknown = ValueType::Unknown;
        let empty_span = Span::empty(0);
        match ctx.target {
            Target::DuckDB => {
                out.push_str("LOWER(TYPEOF(");
                write_expr_with_depth(arg, &unknown, empty_span, out, ctx, env, depth)?;
                out.push_str("))");
            }
            Target::ClickHouse => {
                out.push_str("lower(replaceRegexpOne(replaceRegexpOne(toTypeName(");
                write_expr_with_depth(arg, &unknown, empty_span, out, ctx, env, depth)?;
                out.push_str("), '^LowCardinality\\\\((.*)\\\\)$', '\\\\1'), '^Nullable\\\\((.*)\\\\)$', '\\\\1'))");
            }
            Target::PostgreSQL => {
                out.push_str("LOWER(CAST(pg_typeof(");
                write_expr_with_depth(arg, &unknown, empty_span, out, ctx, env, depth)?;
                out.push_str(") AS TEXT))");
            }
        }
        Ok(())
    }

    out.push_str("CASE ");
    match ctx.target {
        Target::DuckDB => {
            out.push_str("WHEN ");
            write_type_expr(arg, out, ctx, env, depth)?;
            out.push_str(" LIKE '%[]' OR ");
            write_type_expr(arg, out, ctx, env, depth)?;
            out.push_str(" LIKE 'array%' OR ");
            write_type_expr(arg, out, ctx, env, depth)?;
            out.push_str(" LIKE 'list%' THEN 'array' WHEN ");
            write_type_expr(arg, out, ctx, env, depth)?;
            out.push_str(" = 'boolean' THEN 'bool' WHEN ");
            write_type_expr(arg, out, ctx, env, depth)?;
            out.push_str(" IN ('tinyint', 'smallint', 'integer', 'bigint', 'hugeint', 'utinyint', 'usmallint', 'uinteger', 'ubigint', 'uhugeint') THEN 'int' WHEN ");
            write_type_expr(arg, out, ctx, env, depth)?;
            out.push_str(" IN ('float', 'double') THEN 'float' WHEN ");
            write_type_expr(arg, out, ctx, env, depth)?;
            out.push_str(" LIKE 'decimal%' THEN 'decimal' WHEN ");
            write_type_expr(arg, out, ctx, env, depth)?;
            out.push_str(" = 'varchar' THEN 'string' WHEN ");
            write_type_expr(arg, out, ctx, env, depth)?;
            out.push_str(" LIKE 'timestamp%' OR ");
            write_type_expr(arg, out, ctx, env, depth)?;
            out.push_str(" = 'date' THEN 'timestamp' WHEN ");
            write_type_expr(arg, out, ctx, env, depth)?;
            out.push_str(" = 'interval' THEN 'duration' WHEN ");
            write_type_expr(arg, out, ctx, env, depth)?;
            out.push_str(" = 'json' THEN 'json' WHEN ");
            write_type_expr(arg, out, ctx, env, depth)?;
            out.push_str(" LIKE 'struct%' OR ");
            write_type_expr(arg, out, ctx, env, depth)?;
            out.push_str(" LIKE 'map%' THEN 'object' WHEN ");
            write_type_expr(arg, out, ctx, env, depth)?;
            out.push_str(" IN ('sqlnull', '\"null\"', 'null') THEN 'unknown' ELSE ");
            write_type_expr(arg, out, ctx, env, depth)?;
            out.push_str(" END");
        }
        Target::ClickHouse => {
            out.push_str("WHEN ");
            write_type_expr(arg, out, ctx, env, depth)?;
            out.push_str(" LIKE 'array(%' THEN 'array' WHEN ");
            write_type_expr(arg, out, ctx, env, depth)?;
            out.push_str(" = 'bool' THEN 'bool' WHEN ");
            write_type_expr(arg, out, ctx, env, depth)?;
            out.push_str(" IN ('int8', 'int16', 'int32', 'int64', 'int128', 'int256', 'uint8', 'uint16', 'uint32', 'uint64', 'uint128', 'uint256') THEN 'int' WHEN ");
            write_type_expr(arg, out, ctx, env, depth)?;
            out.push_str(" IN ('float32', 'float64') THEN 'float' WHEN ");
            write_type_expr(arg, out, ctx, env, depth)?;
            out.push_str(" LIKE 'decimal%' THEN 'decimal' WHEN ");
            write_type_expr(arg, out, ctx, env, depth)?;
            out.push_str(" IN ('string', 'uuid') OR ");
            write_type_expr(arg, out, ctx, env, depth)?;
            out.push_str(" LIKE 'fixedstring%' THEN 'string' WHEN ");
            write_type_expr(arg, out, ctx, env, depth)?;
            out.push_str(" LIKE 'datetime%' OR ");
            write_type_expr(arg, out, ctx, env, depth)?;
            out.push_str(" IN ('date', 'date32') THEN 'timestamp' WHEN ");
            write_type_expr(arg, out, ctx, env, depth)?;
            out.push_str(" LIKE 'interval%' THEN 'duration' WHEN ");
            write_type_expr(arg, out, ctx, env, depth)?;
            out.push_str(" = 'json' OR ");
            write_type_expr(arg, out, ctx, env, depth)?;
            out.push_str(" LIKE 'object%' THEN 'json' WHEN ");
            write_type_expr(arg, out, ctx, env, depth)?;
            out.push_str(" LIKE 'map(%' OR ");
            write_type_expr(arg, out, ctx, env, depth)?;
            out.push_str(" LIKE 'tuple(%' THEN 'object' WHEN ");
            write_type_expr(arg, out, ctx, env, depth)?;
            out.push_str(" = 'nothing' THEN 'unknown' ELSE ");
            write_type_expr(arg, out, ctx, env, depth)?;
            out.push_str(" END");
        }
        Target::PostgreSQL => {
            out.push_str("WHEN ");
            write_type_expr(arg, out, ctx, env, depth)?;
            out.push_str(" LIKE '%[]' THEN 'array' WHEN ");
            write_type_expr(arg, out, ctx, env, depth)?;
            out.push_str(" = 'boolean' THEN 'bool' WHEN ");
            write_type_expr(arg, out, ctx, env, depth)?;
            out.push_str(" IN ('smallint', 'integer', 'bigint') THEN 'int' WHEN ");
            write_type_expr(arg, out, ctx, env, depth)?;
            out.push_str(" IN ('real', 'double precision') THEN 'float' WHEN ");
            write_type_expr(arg, out, ctx, env, depth)?;
            out.push_str(" LIKE 'numeric%' THEN 'decimal' WHEN ");
            write_type_expr(arg, out, ctx, env, depth)?;
            out.push_str(" IN ('text', 'bpchar', 'name', 'uuid') OR ");
            write_type_expr(arg, out, ctx, env, depth)?;
            out.push_str(" LIKE 'character%' THEN 'string' WHEN ");
            write_type_expr(arg, out, ctx, env, depth)?;
            out.push_str(" LIKE 'timestamp%' OR ");
            write_type_expr(arg, out, ctx, env, depth)?;
            out.push_str(" = 'date' THEN 'timestamp' WHEN ");
            write_type_expr(arg, out, ctx, env, depth)?;
            out.push_str(" = 'interval' THEN 'duration' WHEN ");
            write_type_expr(arg, out, ctx, env, depth)?;
            out.push_str(" IN ('json', 'jsonb') THEN 'json' WHEN ");
            write_type_expr(arg, out, ctx, env, depth)?;
            out.push_str(" IN ('record', 'hstore') THEN 'object' ELSE ");
            write_type_expr(arg, out, ctx, env, depth)?;
            out.push_str(" END");
        }
    }
    Ok(())
}

fn write_literal(
    lit: &Literal,
    ty: &ValueType,
    out: &mut String,
    ctx: &mut RenderContext<'_>,
) -> Result<(), DiagnosticBundle> {
    if let Literal::Duration(duration) = lit {
        return write_duration(duration, out, ctx);
    }
    if matches!(lit, Literal::Null) {
        out.push_str("NULL");
        return Ok(());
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
    let bound_ty = if *ty == ValueType::Unknown {
        inferred
    } else {
        ty.clone()
    };
    bind_into(out, ctx, bound_ty, value);
    Ok(())
}

fn write_duration(
    duration: &crate::ast::Duration,
    out: &mut String,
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
            out.push('(');
            bind_into(out, ctx, ValueType::Duration, json!(duration.value));
            let _ = write!(out, " * INTERVAL '1 {unit}')");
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
            out.push_str(function);
            out.push('(');
            bind_into(out, ctx, ValueType::Duration, json!(duration.value));
            out.push(')');
        }
    }
    Ok(())
}

fn bind_into(out: &mut String, ctx: &mut RenderContext<'_>, ty: ValueType, value: Value) {
    let output_index = ctx.bindings.len();
    match ctx.target {
        Target::DuckDB => out.push('?'),
        Target::ClickHouse => {
            let _ = write!(out, "{{p{}:{}}}", output_index, clickhouse_type(&ty));
        }
        Target::PostgreSQL => {
            let _ = write!(out, "${}", output_index + 1);
        }
    }
    ctx.bindings.push(BoundValue {
        logical_type: ty,
        value,
    });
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
        true,
        &mut budget,
    )
    .map_err(|d| crate::error::LqlError::Compile {
        message: d.to_string(),
        span: d.diagnostics.first().and_then(|d| d.primary_span),
    })?;
    let optimized = crate::optimizer::optimize(typed);
    let optimized =
        crate::optimize::optimize_with_budget(&optimized, &mut budget).map_err(|d| {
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
}
