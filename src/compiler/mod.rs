pub mod clickhouse;
pub mod duckdb;

use crate::ast::{AggFunction, BinOp, Expr, Literal, Order, UnaryOp};
use crate::error::{Diagnostic, DiagnosticBundle, Span};
use crate::escape::quote_identifier;
use crate::functions::{is_builtin_function, validate_function_arity};
use crate::ir::{
    PhysicalColumn, RelationNode, TypedAggregation, TypedColumn, TypedExpr, TypedPipeline,
    ValueType,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fmt::Write;

/// Target database dialect.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Target {
    DuckDB,
    ClickHouse,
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
    let mut ctx = RenderContext {
        target,
        bindings: Vec::new(),
    };
    let block = build_select_block(&pipeline.root);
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

struct RenderContext {
    target: Target,
    bindings: Vec<BoundValue>,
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

struct SelectBlock<'a> {
    from: FromSource<'a>,
    where_clauses: Vec<&'a TypedExpr>,
    projection: Projection<'a>,
    order_by: Option<&'a [(TypedExpr, Order)]>,
    limit: Option<usize>,
    offset: Option<usize>,
}

impl<'a> SelectBlock<'a> {
    fn wrap(inner: SelectBlock<'a>) -> Self {
        Self {
            from: FromSource::Subquery(Box::new(inner)),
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

    fn can_accept_sort(&self, keys: &[(TypedExpr, Order)]) -> bool {
        if self.order_by.is_some() || self.limit.is_some() || self.offset.is_some() {
            return false;
        }
        match &self.projection {
            Projection::Wildcard => true,
            Projection::PhysicalScan { .. } | Projection::TimeSeries { .. } => false,
            Projection::Extend { name, .. } => keys.iter().all(|(expr, _)| {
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
                keys.iter().all(|(expr, _)| {
                    crate::optimizer::collect_column_refs(&expr.expr)
                        .is_some_and(|refs| refs.iter().all(|c| passthrough.contains(c.as_str())))
                })
            }
            Projection::Aggregate {
                groups, columns, ..
            } => {
                let group_keys = crate::optimizer::unaliased_group_keys(groups, columns);
                keys.iter().all(|(expr, _)| {
                    crate::optimizer::collect_column_refs(&expr.expr)
                        .is_some_and(|refs| refs.iter().all(|c| group_keys.contains(c.as_str())))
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

fn build_select_block(node: &RelationNode) -> SelectBlock<'_> {
    match node {
        RelationNode::Scan {
            source,
            columns,
            physical_columns,
        } => {
            let needs_physical_projection = physical_columns
                .iter()
                .any(|mapping| mapping.logical != mapping.physical || mapping.storage == "raw");
            SelectBlock {
                from: FromSource::Table(source),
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
        RelationNode::Filter {
            input, predicate, ..
        } => {
            let mut block = build_select_block(input);
            if !block.can_accept_filter() {
                block = SelectBlock::wrap(block);
            }
            block.where_clauses.push(predicate);
            block
        }
        RelationNode::Extend {
            input,
            name,
            expr,
            columns,
        } => {
            let wildcard = input.preserves_wildcard_output()
                && !input.columns().iter().any(|column| column.name == *name);
            let mut block = build_select_block(input);
            if !block.can_accept_projection() {
                block = SelectBlock::wrap(block);
            }
            block.projection = Projection::Extend {
                wildcard,
                name,
                expr,
                columns,
            };
            block
        }
        RelationNode::Project {
            input,
            expressions,
            columns,
        } => {
            let mut block = build_select_block(input);
            if !block.can_accept_projection() {
                block = SelectBlock::wrap(block);
            }
            block.projection = Projection::Project {
                distinct: false,
                expressions,
                input_columns: input.columns(),
                columns,
            };
            block
        }
        RelationNode::Distinct {
            input,
            expressions,
            columns,
        } => {
            let mut block = build_select_block(input);
            if !block.can_accept_projection() {
                block = SelectBlock::wrap(block);
            }
            block.projection = Projection::Project {
                distinct: true,
                expressions,
                input_columns: input.columns(),
                columns,
            };
            block
        }
        RelationNode::Aggregate {
            input,
            aggregations,
            groups,
            columns,
        } => {
            let mut block = build_select_block(input);
            if !block.can_accept_projection() {
                block = SelectBlock::wrap(block);
            }
            block.projection = Projection::Aggregate {
                groups,
                aggregations,
                columns,
            };
            block
        }
        RelationNode::TimeSeries {
            input, interval, ..
        } => {
            let mut block = build_select_block(input);
            if !block.can_accept_projection() {
                block = SelectBlock::wrap(block);
            }
            block.projection = Projection::TimeSeries { interval };
            block
        }
        RelationNode::Sort { input, keys, .. } => {
            let mut block = build_select_block(input);
            if !block.can_accept_sort(keys) {
                block = SelectBlock::wrap(block);
            }
            block.order_by = Some(keys);
            block
        }
        RelationNode::Offset { input, count, .. } => {
            let mut block = build_select_block(input);
            // SQL evaluates OFFSET before LIMIT, so `limit N | offset M` must
            // stay separate while `offset M | limit N` fuses into one block.
            if block.offset.is_some() || block.limit.is_some() {
                block = SelectBlock::wrap(block);
            }
            block.offset = Some(*count);
            block
        }
        RelationNode::Limit { input, count, .. } => {
            let mut block = build_select_block(input);
            if block.limit.is_some() {
                block = SelectBlock::wrap(block);
            }
            block.limit = Some(*count);
            block
        }
    }
}

fn write_select_block(
    block: &SelectBlock<'_>,
    out: &mut String,
    ctx: &mut RenderContext,
) -> Result<(), DiagnosticBundle> {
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
                        out.push_str(
                            mapping
                                .expression
                                .as_deref()
                                .expect("raw mapping has a schema expression"),
                        );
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
        Projection::Extend {
            wildcard,
            name,
            expr,
            columns,
        } => {
            if *wildcard {
                out.push_str("q.*, ");
                write_expr(expr, out, ctx, "q")?;
                out.push_str(" AS ");
                out.push_str(&quote_identifier(name, ctx.target));
            } else {
                for (idx, column) in columns.iter().enumerate() {
                    if idx > 0 {
                        out.push_str(", ");
                    }
                    if column.name == *name {
                        write_expr(expr, out, ctx, "q")?;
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
            write_projection_values(expressions, input_columns.len(), columns, out, ctx)?;
        }
        Projection::Aggregate {
            groups,
            aggregations,
            ..
        } => {
            let mut first = true;
            for expr in *groups {
                if !first {
                    out.push_str(", ");
                }
                first = false;
                write_expr(expr, out, ctx, "q")?;
            }
            for agg in *aggregations {
                if !first {
                    out.push_str(", ");
                }
                first = false;
                write_aggregate(agg, out, ctx, "q")?;
            }
        }
        Projection::TimeSeries { interval } => {
            write_timeseries_bucket(interval, out, ctx);
            out.push_str(" AS \"timestamp\", COUNT(*) AS \"count\"");
        }
    }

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
    if !block.where_clauses.is_empty() {
        out.push_str(" WHERE ");
        if block.where_clauses.len() == 1 {
            write_expr(block.where_clauses[0], out, ctx, "q")?;
        } else {
            out.push('(');
            for (idx, pred) in block.where_clauses.iter().enumerate() {
                if idx > 0 {
                    out.push_str(" AND ");
                }
                write_expr(pred, out, ctx, "q")?;
            }
            out.push(')');
        }
    }

    // GROUP BY clause
    match &block.projection {
        Projection::Aggregate { groups, .. } if !groups.is_empty() => {
            out.push_str(" GROUP BY ");
            match ctx.target {
                Target::ClickHouse => {
                    for (idx, expr) in groups.iter().enumerate() {
                        if idx > 0 {
                            out.push_str(", ");
                        }
                        write_expr(expr, out, ctx, "q")?;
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
        }
        Projection::TimeSeries { interval } => {
            out.push_str(" GROUP BY ");
            match ctx.target {
                Target::ClickHouse => write_timeseries_bucket(interval, out, ctx),
                Target::DuckDB | Target::PostgreSQL => out.push('1'),
            }
        }
        _ => {}
    }

    // ORDER BY clause
    if let Some(keys) = block.order_by {
        out.push_str(" ORDER BY ");
        for (idx, (expr, order)) in keys.iter().enumerate() {
            if idx > 0 {
                out.push_str(", ");
            }
            write_expr(expr, out, ctx, "q")?;
            let _ = write!(out, " {order}");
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
    }

    Ok(())
}

fn write_timeseries_bucket(
    interval: &crate::ast::Duration,
    out: &mut String,
    ctx: &mut RenderContext,
) {
    match ctx.target {
        Target::DuckDB => {
            out.push_str("time_bucket(");
            write_duration(interval, out, ctx);
            out.push_str(", q.\"timestamp\")");
        }
        Target::ClickHouse => {
            out.push_str("toStartOfInterval(q.\"timestamp\", ");
            write_duration(interval, out, ctx);
            out.push(')');
        }
        Target::PostgreSQL => {
            out.push_str("date_bin(");
            write_duration(interval, out, ctx);
            out.push_str(", q.\"timestamp\", TIMESTAMP 'epoch')");
        }
    }
}

fn write_aggregate(
    agg: &TypedAggregation,
    out: &mut String,
    ctx: &mut RenderContext,
    alias: &str,
) -> Result<(), DiagnosticBundle> {
    match (&agg.function, agg.arg.as_ref()) {
        (AggFunction::Count, None) => out.push_str("COUNT(*)"),
        (AggFunction::Count, Some(arg)) => {
            out.push_str("COUNT(");
            write_expr(arg, out, ctx, alias)?;
            out.push(')');
        }
        (AggFunction::DCount, Some(arg)) => {
            out.push_str("COUNT(DISTINCT ");
            write_expr(arg, out, ctx, alias)?;
            out.push(')');
        }
        (AggFunction::Sum, Some(arg)) => {
            out.push_str("SUM(");
            write_expr(arg, out, ctx, alias)?;
            out.push(')');
        }
        (AggFunction::Avg, Some(arg)) => {
            out.push_str("AVG(");
            write_expr(arg, out, ctx, alias)?;
            out.push(')');
        }
        (AggFunction::Min, Some(arg)) => {
            out.push_str("MIN(");
            write_expr(arg, out, ctx, alias)?;
            out.push(')');
        }
        (AggFunction::Max, Some(arg)) => {
            out.push_str("MAX(");
            write_expr(arg, out, ctx, alias)?;
            out.push(')');
        }
        // FIRST_VALUE/LAST_VALUE are window functions that require an OVER()
        // clause and are invalid in an aggregate (GROUP BY) context. Emit
        // dialect-appropriate aggregate functions instead.
        (AggFunction::First, Some(arg)) => match ctx.target {
            Target::DuckDB => {
                out.push_str("FIRST(");
                write_expr(arg, out, ctx, alias)?;
                out.push(')');
            }
            Target::ClickHouse => {
                out.push_str("any(");
                write_expr(arg, out, ctx, alias)?;
                out.push(')');
            }
            Target::PostgreSQL => {
                out.push_str("(array_agg(");
                write_expr(arg, out, ctx, alias)?;
                out.push_str("))[1]");
            }
        },
        (AggFunction::Last, Some(arg)) => match ctx.target {
            Target::DuckDB => {
                out.push_str("LAST(");
                write_expr(arg, out, ctx, alias)?;
                out.push(')');
            }
            Target::ClickHouse => {
                out.push_str("anyLast(");
                write_expr(arg, out, ctx, alias)?;
                out.push(')');
            }
            Target::PostgreSQL => {
                out.push_str("(array_agg(");
                write_expr(arg, out, ctx, alias)?;
                out.push_str("))[array_length(array_agg(");
                write_expr(arg, out, ctx, alias)?;
                out.push_str("), 1)]");
            }
        },
        (func, Some(arg)) => {
            let pct = match func {
                AggFunction::P50 => 0.5,
                AggFunction::P95 => 0.95,
                AggFunction::P99 => 0.99,
                AggFunction::Percentile(p) => *p / 100.0,
                _ => 0.5,
            };
            match ctx.target {
                Target::DuckDB => {
                    out.push_str("quantile_cont(");
                    write_expr(arg, out, ctx, alias)?;
                    out.push_str(", ");
                    bind_into(out, ctx, ValueType::Float, json!(pct));
                    out.push(')');
                }
                Target::ClickHouse => {
                    out.push_str("quantile(");
                    bind_into(out, ctx, ValueType::Float, json!(pct));
                    out.push_str(")(");
                    write_expr(arg, out, ctx, alias)?;
                    out.push(')');
                }
                Target::PostgreSQL => {
                    out.push_str("percentile_cont(");
                    bind_into(out, ctx, ValueType::Float, json!(pct));
                    out.push_str(") WITHIN GROUP (ORDER BY ");
                    write_expr(arg, out, ctx, alias)?;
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
    out.push_str(" AS ");
    out.push_str(&quote_identifier(&agg.alias, ctx.target));
    Ok(())
}

fn write_expr(
    expr: &TypedExpr,
    out: &mut String,
    ctx: &mut RenderContext,
    alias: &str,
) -> Result<(), DiagnosticBundle> {
    match &expr.expr {
        Expr::Alias { expr, .. } => write_raw_expr(expr, out, ctx, alias),
        Expr::Literal(lit) => {
            write_literal(lit, &expr.field_type, out, ctx);
            Ok(())
        }
        _ => write_raw_expr_with_span(&expr.expr, expr.span, out, ctx, alias),
    }
}

fn write_raw_expr(
    expr: &Expr,
    out: &mut String,
    ctx: &mut RenderContext,
    alias: &str,
) -> Result<(), DiagnosticBundle> {
    write_raw_expr_with_span(expr, Span::empty(0), out, ctx, alias)
}

fn write_raw_expr_with_span(
    expr: &Expr,
    span: Span,
    out: &mut String,
    ctx: &mut RenderContext,
    alias: &str,
) -> Result<(), DiagnosticBundle> {
    match expr {
        Expr::Alias { expr, .. } => write_raw_expr(expr, out, ctx, alias),
        Expr::Column(name) => {
            if name == "*" {
                out.push('*');
            } else {
                out.push_str(alias);
                out.push('.');
                out.push_str(&quote_identifier(name, ctx.target));
            }
            Ok(())
        }
        Expr::Parameter(_) => {
            bind_into(out, ctx, ValueType::Dynamic, Value::Null);
            Ok(())
        }
        Expr::Literal(lit) => {
            write_literal(lit, &ValueType::Unknown, out, ctx);
            Ok(())
        }
        Expr::Wildcard => {
            out.push('*');
            Ok(())
        }
        Expr::UnaryOp { op, expr: inner } => {
            match op {
                UnaryOp::Not => out.push_str("NOT ("),
                UnaryOp::Neg => out.push_str("-("),
            }
            write_raw_expr(inner, out, ctx, alias)?;
            out.push(')');
            Ok(())
        }
        Expr::BinaryOp { left, op, right } => {
            if matches!(op, BinOp::Eq | BinOp::Neq) && (is_null_expr(left) || is_null_expr(right)) {
                let value = if is_null_expr(left) { right } else { left };
                out.push('(');
                write_raw_expr(value, out, ctx, alias)?;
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
                        write_raw_expr(left, out, ctx, alias)?;
                        out.push_str(", ");
                        write_raw_expr(right, out, ctx, alias)?;
                        out.push(')');
                    }
                    Target::ClickHouse => {
                        out.push_str("position(");
                        write_raw_expr(left, out, ctx, alias)?;
                        out.push_str(", ");
                        write_raw_expr(right, out, ctx, alias)?;
                        out.push_str(") > 0");
                    }
                    Target::PostgreSQL => {
                        out.push_str("POSITION(");
                        write_raw_expr(right, out, ctx, alias)?;
                        out.push_str(" IN ");
                        write_raw_expr(left, out, ctx, alias)?;
                        out.push_str(") > 0");
                    }
                },
                BinOp::StartsWith => match ctx.target {
                    Target::DuckDB => {
                        out.push_str("starts_with(");
                        write_raw_expr(left, out, ctx, alias)?;
                        out.push_str(", ");
                        write_raw_expr(right, out, ctx, alias)?;
                        out.push(')');
                    }
                    Target::ClickHouse => {
                        out.push_str("startsWith(");
                        write_raw_expr(left, out, ctx, alias)?;
                        out.push_str(", ");
                        write_raw_expr(right, out, ctx, alias)?;
                        out.push(')');
                    }
                    Target::PostgreSQL => {
                        write_raw_expr(left, out, ctx, alias)?;
                        out.push_str(" LIKE (");
                        write_raw_expr(right, out, ctx, alias)?;
                        out.push_str(" || '%')");
                    }
                },
                BinOp::EndsWith => match ctx.target {
                    Target::DuckDB => {
                        out.push_str("ends_with(");
                        write_raw_expr(left, out, ctx, alias)?;
                        out.push_str(", ");
                        write_raw_expr(right, out, ctx, alias)?;
                        out.push(')');
                    }
                    Target::ClickHouse => {
                        out.push_str("endsWith(");
                        write_raw_expr(left, out, ctx, alias)?;
                        out.push_str(", ");
                        write_raw_expr(right, out, ctx, alias)?;
                        out.push(')');
                    }
                    Target::PostgreSQL => {
                        write_raw_expr(left, out, ctx, alias)?;
                        out.push_str(" LIKE ('%' || ");
                        write_raw_expr(right, out, ctx, alias)?;
                        out.push(')');
                    }
                },
                BinOp::Matches | BinOp::NotMatches => match ctx.target {
                    Target::DuckDB => {
                        if matches!(op, BinOp::NotMatches) {
                            out.push_str("NOT ");
                        }
                        out.push_str("regexp_matches(");
                        write_raw_expr(left, out, ctx, alias)?;
                        out.push_str(", ");
                        write_raw_expr(right, out, ctx, alias)?;
                        out.push(')');
                    }
                    Target::ClickHouse => {
                        if matches!(op, BinOp::NotMatches) {
                            out.push_str("NOT ");
                        }
                        out.push_str("match(");
                        write_raw_expr(left, out, ctx, alias)?;
                        out.push_str(", ");
                        write_raw_expr(right, out, ctx, alias)?;
                        out.push(')');
                    }
                    Target::PostgreSQL => {
                        write_raw_expr(left, out, ctx, alias)?;
                        if matches!(op, BinOp::NotMatches) {
                            out.push_str(" !~ ");
                        } else {
                            out.push_str(" ~ ");
                        }
                        write_raw_expr(right, out, ctx, alias)?;
                    }
                },
                _ => {
                    write_raw_expr(left, out, ctx, alias)?;
                    let _ = write!(out, " {op} ");
                    write_raw_expr(right, out, ctx, alias)?;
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
            write_raw_expr(value, out, ctx, alias)?;
            if *negated {
                out.push_str(" NOT IN (");
            } else {
                out.push_str(" IN (");
            }
            for (idx, v) in values.iter().enumerate() {
                if idx > 0 {
                    out.push_str(", ");
                }
                write_raw_expr(v, out, ctx, alias)?;
            }
            out.push(')');
            Ok(())
        }
        Expr::Between {
            expr: value,
            low,
            high,
            negated,
        } => {
            if *negated {
                out.push_str("NOT ");
            }
            out.push('(');
            write_raw_expr(value, out, ctx, alias)?;
            out.push_str(" >= ");
            write_raw_expr(low, out, ctx, alias)?;
            out.push_str(" AND ");
            write_raw_expr(value, out, ctx, alias)?;
            out.push_str(" <= ");
            write_raw_expr(high, out, ctx, alias)?;
            out.push(')');
            Ok(())
        }
        Expr::Function { name, args } => {
            let lower = name.to_ascii_lowercase();
            if !is_builtin_function(&lower) {
                return Err(DiagnosticBundle::one(Diagnostic::error(
                    "LQL101",
                    format!("unknown function '{}'", name),
                    Some(span),
                )));
            }
            if let Err(error) = validate_function_arity(&lower, args) {
                return Err(DiagnosticBundle::one(Diagnostic::error(
                    "LQL104",
                    error.to_string(),
                    Some(span),
                )));
            }
            match lower.as_str() {
                "if" => {
                    out.push_str("CASE WHEN ");
                    write_raw_expr(&args[0], out, ctx, alias)?;
                    out.push_str(" THEN ");
                    write_raw_expr(&args[1], out, ctx, alias)?;
                    out.push_str(" ELSE ");
                    write_raw_expr(&args[2], out, ctx, alias)?;
                    out.push_str(" END");
                }
                "ago" => {
                    out.push_str("NOW() - ");
                    write_raw_expr(&args[0], out, ctx, alias)?;
                }
                "tolower" => {
                    out.push_str("LOWER(");
                    write_raw_expr(&args[0], out, ctx, alias)?;
                    out.push(')');
                }
                "toupper" => {
                    out.push_str("UPPER(");
                    write_raw_expr(&args[0], out, ctx, alias)?;
                    out.push(')');
                }
                "strlen" => {
                    out.push_str("LENGTH(");
                    write_raw_expr(&args[0], out, ctx, alias)?;
                    out.push(')');
                }
                "trim" => {
                    out.push_str("TRIM(");
                    write_raw_expr(&args[0], out, ctx, alias)?;
                    out.push(')');
                }
                "substring" => {
                    match ctx.target {
                        Target::ClickHouse => out.push_str("substring("),
                        Target::DuckDB | Target::PostgreSQL => out.push_str("SUBSTRING("),
                    }
                    write_raw_expr(&args[0], out, ctx, alias)?;
                    out.push_str(", ");
                    write_raw_expr(&args[1], out, ctx, alias)?;
                    out.push_str(", ");
                    write_raw_expr(&args[2], out, ctx, alias)?;
                    out.push(')');
                }
                "typeof" => {
                    match ctx.target {
                        Target::DuckDB => out.push_str("TYPEOF("),
                        Target::ClickHouse => out.push_str("toTypeName("),
                        Target::PostgreSQL => out.push_str("pg_typeof("),
                    }
                    write_raw_expr(&args[0], out, ctx, alias)?;
                    out.push(')');
                }
                "replace" => {
                    match ctx.target {
                        Target::ClickHouse => out.push_str("replaceAll("),
                        Target::DuckDB | Target::PostgreSQL => out.push_str("REPLACE("),
                    }
                    write_raw_expr(&args[0], out, ctx, alias)?;
                    out.push_str(", ");
                    write_raw_expr(&args[1], out, ctx, alias)?;
                    out.push_str(", ");
                    write_raw_expr(&args[2], out, ctx, alias)?;
                    out.push(')');
                }
                "to_string" => match ctx.target {
                    Target::DuckDB => {
                        out.push_str("CAST(");
                        write_raw_expr(&args[0], out, ctx, alias)?;
                        out.push_str(" AS VARCHAR)");
                    }
                    Target::ClickHouse => {
                        out.push_str("toString(");
                        write_raw_expr(&args[0], out, ctx, alias)?;
                        out.push(')');
                    }
                    Target::PostgreSQL => {
                        out.push_str("CAST(");
                        write_raw_expr(&args[0], out, ctx, alias)?;
                        out.push_str(" AS TEXT)");
                    }
                },
                "to_int" => match ctx.target {
                    Target::DuckDB | Target::PostgreSQL => {
                        out.push_str("CAST(");
                        write_raw_expr(&args[0], out, ctx, alias)?;
                        out.push_str(" AS BIGINT)");
                    }
                    Target::ClickHouse => {
                        out.push_str("toInt64(");
                        write_raw_expr(&args[0], out, ctx, alias)?;
                        out.push(')');
                    }
                },
                "to_float" => match ctx.target {
                    Target::DuckDB => {
                        out.push_str("CAST(");
                        write_raw_expr(&args[0], out, ctx, alias)?;
                        out.push_str(" AS DOUBLE)");
                    }
                    Target::ClickHouse => {
                        out.push_str("toFloat64(");
                        write_raw_expr(&args[0], out, ctx, alias)?;
                        out.push(')');
                    }
                    Target::PostgreSQL => {
                        out.push_str("CAST(");
                        write_raw_expr(&args[0], out, ctx, alias)?;
                        out.push_str(" AS DOUBLE PRECISION)");
                    }
                },
                "abs" => {
                    out.push_str("ABS(");
                    write_raw_expr(&args[0], out, ctx, alias)?;
                    out.push(')');
                }
                "round" => {
                    out.push_str("ROUND(");
                    for (idx, a) in args.iter().enumerate() {
                        if idx > 0 {
                            out.push_str(", ");
                        }
                        write_raw_expr(a, out, ctx, alias)?;
                    }
                    out.push(')');
                }
                "floor" => {
                    out.push_str("FLOOR(");
                    write_raw_expr(&args[0], out, ctx, alias)?;
                    out.push(')');
                }
                "ceil" => {
                    out.push_str("CEIL(");
                    write_raw_expr(&args[0], out, ctx, alias)?;
                    out.push(')');
                }
                "sqrt" => {
                    out.push_str("SQRT(");
                    write_raw_expr(&args[0], out, ctx, alias)?;
                    out.push(')');
                }
                "log" => {
                    match ctx.target {
                        Target::ClickHouse => out.push_str("log("),
                        Target::DuckDB | Target::PostgreSQL => out.push_str("LN("),
                    }
                    write_raw_expr(&args[0], out, ctx, alias)?;
                    out.push(')');
                }
                "coalesce" => {
                    out.push_str("COALESCE(");
                    for (idx, a) in args.iter().enumerate() {
                        if idx > 0 {
                            out.push_str(", ");
                        }
                        write_raw_expr(a, out, ctx, alias)?;
                    }
                    out.push(')');
                }
                "now" => out.push_str("NOW()"),
                "isempty" => {
                    out.push('(');
                    write_raw_expr(&args[0], out, ctx, alias)?;
                    out.push_str(" IS NULL OR ");
                    write_raw_expr(&args[0], out, ctx, alias)?;
                    out.push_str(" = '')");
                }
                "isnotempty" => {
                    out.push('(');
                    write_raw_expr(&args[0], out, ctx, alias)?;
                    out.push_str(" IS NOT NULL AND ");
                    write_raw_expr(&args[0], out, ctx, alias)?;
                    out.push_str(" != '')");
                }
                "array_length" => {
                    match ctx.target {
                        Target::DuckDB => out.push_str("ARRAY_LENGTH("),
                        Target::ClickHouse => out.push_str("length("),
                        Target::PostgreSQL => out.push_str("CARDINALITY("),
                    }
                    write_raw_expr(&args[0], out, ctx, alias)?;
                    out.push(')');
                }
                "split" => match ctx.target {
                    Target::DuckDB => {
                        out.push_str("STRING_SPLIT(");
                        write_raw_expr(&args[0], out, ctx, alias)?;
                        out.push_str(", ");
                        write_raw_expr(&args[1], out, ctx, alias)?;
                        out.push(')');
                    }
                    Target::ClickHouse => {
                        out.push_str("splitByString(");
                        write_raw_expr(&args[1], out, ctx, alias)?;
                        out.push_str(", ");
                        write_raw_expr(&args[0], out, ctx, alias)?;
                        out.push(')');
                    }
                    Target::PostgreSQL => {
                        out.push_str("string_to_array(");
                        write_raw_expr(&args[0], out, ctx, alias)?;
                        out.push_str(", ");
                        write_raw_expr(&args[1], out, ctx, alias)?;
                        out.push(')');
                    }
                },
                "bin" => match ctx.target {
                    Target::DuckDB => {
                        out.push_str("time_bucket(");
                        write_raw_expr(&args[1], out, ctx, alias)?;
                        out.push_str(", ");
                        write_raw_expr(&args[0], out, ctx, alias)?;
                        out.push(')');
                    }
                    Target::ClickHouse => {
                        out.push_str("toStartOfInterval(");
                        write_raw_expr(&args[0], out, ctx, alias)?;
                        out.push_str(", ");
                        write_raw_expr(&args[1], out, ctx, alias)?;
                        out.push(')');
                    }
                    Target::PostgreSQL => {
                        out.push_str("date_bin(");
                        write_raw_expr(&args[1], out, ctx, alias)?;
                        out.push_str(", ");
                        write_raw_expr(&args[0], out, ctx, alias)?;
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
    }
}

fn is_wildcard_expr(expression: &Expr) -> bool {
    matches!(expression, Expr::Wildcard) || matches!(expression, Expr::Column(name) if name == "*")
}

fn write_projection_values(
    expressions: &[TypedExpr],
    input_column_count: usize,
    columns: &[TypedColumn],
    out: &mut String,
    ctx: &mut RenderContext,
) -> Result<(), DiagnosticBundle> {
    let mut column_index = 0usize;
    for (idx, expression) in expressions.iter().enumerate() {
        if idx > 0 {
            out.push_str(", ");
        }
        write_expr(expression, out, ctx, "q")?;
        if is_wildcard_expr(&expression.expr) {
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

fn write_literal(lit: &Literal, ty: &ValueType, out: &mut String, ctx: &mut RenderContext) {
    if let Literal::Duration(duration) = lit {
        write_duration(duration, out, ctx);
        return;
    }
    let (value, inferred) = match lit {
        Literal::String(s) => (json!(s), ValueType::String),
        Literal::Timestamp(s) => (json!(s), ValueType::Timestamp),
        Literal::Dynamic(value) => (value.clone(), ValueType::Dynamic),
        Literal::Integer(n) => (json!(n), ValueType::Int),
        Literal::Float(n) => (json!(n), ValueType::Float),
        Literal::Bool(b) => (json!(b), ValueType::Bool),
        Literal::Null => (Value::Null, ValueType::Unknown),
        Literal::Duration(_) => unreachable!("duration handled above"),
    };
    let bound_ty = if *ty == ValueType::Unknown {
        inferred
    } else {
        ty.clone()
    };
    bind_into(out, ctx, bound_ty, value);
}

fn write_duration(duration: &crate::ast::Duration, out: &mut String, ctx: &mut RenderContext) {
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
}

fn bind_into(out: &mut String, ctx: &mut RenderContext, ty: ValueType, value: Value) {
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

/// Escape a string value for embedding in a single-quoted SQL literal of the
/// given dialect. ClickHouse treats backslash as an escape character, so it
/// requires backslashes (and control characters) to be escaped in addition to
/// doubling/escaping the quote. DuckDB and PostgreSQL use standard SQL
/// semantics where only the single quote is special.
pub(crate) fn escape_string_literal(value: &str, target: Target) -> String {
    match target {
        Target::ClickHouse => escape_clickhouse(value, '\''),
        Target::DuckDB | Target::PostgreSQL => value.replace('\'', "''"),
    }
}

/// Compatibility wrapper using [`crate::ir::QueryPolicy::default()`].
///
/// The default policy is permissive (no field, row, or complexity limits) and
/// this function performs no scope binding. Use
/// [`crate::compile_with_policy`] for untrusted input. New callers should use
/// parse -> analyze -> render.
pub(crate) fn escape_clickhouse(value: &str, quote: char) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\0' => out.push_str("\\0"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c => out.push(c),
        }
    }
    out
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
    let options = crate::ir::AnalysisOptions {
        schema: schema.clone(),
        target,
        policy,
        language_version: "0.1".to_string(),
    };
    let typed =
        crate::ir::analyze(pipeline, &options).map_err(|d| crate::error::LqlError::Compile {
            message: d.to_string(),
            span: d.diagnostics.first().and_then(|d| d.primary_span),
        })?;
    let optimized = crate::optimizer::optimize(typed);
    let plan = render(&optimized, target).map_err(|d| crate::error::LqlError::Compile {
        message: d.to_string(),
        span: d.diagnostics.first().and_then(|d| d.primary_span),
    })?;
    Ok(inline_parameters(&plan))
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
                format!("'{}'", escape_string_literal(s, target))
            }
            Value::Null => "NULL".to_string(),
            other => other.to_string(),
        }
    }

    let mut sql = String::with_capacity(plan.sql.len());
    let mut rest = plan.sql.as_str();

    for (index, parameter) in plan.parameters.iter().enumerate() {
        // Each marker is located exactly once, in the original SQL. The inlined
        // value is appended to `sql` and never becomes search input again, so a
        // value containing a later marker token cannot consume that binding.
        let marker = match plan.target {
            Target::DuckDB => "?".to_string(),
            Target::ClickHouse => format!(
                "{{p{}:{}}}",
                index,
                clickhouse_type(&parameter.logical_type)
            ),
            Target::PostgreSQL => format!("${}", index + 1),
        };
        let Some(start) = rest.find(&marker) else {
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
        assert_eq!(escape_string_literal("it's", Target::DuckDB), "it''s");
        assert_eq!(escape_string_literal("it's", Target::PostgreSQL), "it''s");
        assert_eq!(escape_string_literal("it's", Target::ClickHouse), "it\\'s");
        assert_eq!(escape_string_literal("\\'", Target::ClickHouse), "\\\\\\'");
        assert_eq!(
            escape_string_literal("a\\nb", Target::ClickHouse),
            "a\\\\nb"
        );
        assert_eq!(escape_string_literal("a\nb", Target::ClickHouse), "a\\nb");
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
        let sql = render(&typed, Target::DuckDB).unwrap().sql;

        assert!(sql.contains("json_extract_string(\"raw\", '$.message') AS \"message\""));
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

        assert!(sql.contains("json_extract_string(\"raw\", '$.raw') AS \"raw\""));
    }
}
