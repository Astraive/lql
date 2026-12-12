pub mod clickhouse;
pub mod duckdb;

use crate::ast::{AggFunction, BinOp, Expr, Literal, UnaryOp};
use crate::error::{Diagnostic, DiagnosticBundle, Span};
use crate::escape::quote_identifier;
use crate::functions::{is_builtin_function, validate_function_arity};
use crate::ir::{RelationNode, TypedAggregation, TypedColumn, TypedExpr, TypedPipeline, ValueType};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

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
    let fragment = render_relation(&pipeline.root, &mut ctx)?;
    let (sql, parameters) = finalize_parameters(&fragment, &ctx)?;
    Ok(CompiledQuery {
        target,
        sql,
        parameters,
        output_schema: pipeline.output_schema.clone(),
        language_version: pipeline.language_version.clone(),
    })
}

struct RenderContext {
    target: Target,
    bindings: Vec<BoundValue>,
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
    node: &RelationNode,
    ctx: &mut RenderContext,
) -> Result<SqlFragment, DiagnosticBundle> {
    match node {
        RelationNode::Scan {
            source,
            columns,
            physical_columns,
        } => {
            let table = quote_identifier(source, ctx.target);
            if physical_columns
                .iter()
                .any(|mapping| mapping.logical != mapping.physical || mapping.storage == "raw")
            {
                let values = columns
                    .iter()
                    .map(|column| {
                        let mapping = physical_columns
                            .iter()
                            .find(|mapping| mapping.logical == column.name);
                        let mut item = match mapping {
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
                                SqlFragment::literal(expression)
                            }
                            Some(mapping) => SqlFragment::literal(format!(
                                "{}.{}",
                                table,
                                quote_identifier(&mapping.physical, ctx.target)
                            )),
                            None => SqlFragment::literal(format!(
                                "{}.{}",
                                table,
                                quote_identifier(&column.name, ctx.target)
                            )),
                        };
                        item.push_str(" AS ");
                        item.push_str(&quote_identifier(&column.name, ctx.target));
                        Ok(item)
                    })
                    .collect::<Result<Vec<_>, DiagnosticBundle>>()?;
                let mut sql = SqlFragment::literal("SELECT ");
                sql.push_joined(&values, ", ");
                sql.push_str(" FROM ");
                sql.push_str(&table);
                Ok(sql)
            } else {
                Ok(SqlFragment::literal(format!("SELECT * FROM {}", table)))
            }
        }
        RelationNode::Filter {
            input, predicate, ..
        } => {
            let inner = render_relation(input, ctx)?;
            let predicate_sql = render_expr(predicate, ctx, "q")?;
            let mut sql = SqlFragment::literal("SELECT * FROM (");
            sql.push_fragment(inner);
            sql.push_str(") AS q WHERE ");
            sql.push_fragment(predicate_sql);
            Ok(sql)
        }
        RelationNode::Extend {
            input,
            name,
            expr,
            columns,
        } => {
            let inner = render_relation(input, ctx)?;
            let is_wildcard_projection = input.preserves_wildcard_output();
            if is_wildcard_projection && !input.columns().iter().any(|column| column.name == *name)
            {
                let expr_sql = render_expr(expr, ctx, "q")?;
                let mut sql = SqlFragment::literal("SELECT q.*, ");
                sql.push_fragment(expr_sql);
                sql.push_str(" AS ");
                sql.push_str(&quote_identifier(name, ctx.target));
                sql.push_str(" FROM (");
                sql.push_fragment(inner);
                sql.push_str(") AS q");
                return Ok(sql);
            }
            let values = columns
                .iter()
                .map(|column| {
                    let mut item = if column.name == *name {
                        render_expr(expr, ctx, "q")?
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
            Ok(sql)
        }
        RelationNode::Project {
            input,
            expressions,
            columns,
        } => {
            let input_column_count = input.columns().len();
            let inner = render_relation(input, ctx)?;
            let values = render_projection_values(expressions, input_column_count, columns, ctx)?;
            let mut sql = SqlFragment::literal("SELECT ");
            sql.push_joined(&values, ", ");
            sql.push_str(" FROM (");
            sql.push_fragment(inner);
            sql.push_str(") AS q");
            Ok(sql)
        }
        RelationNode::Distinct {
            input,
            expressions,
            columns,
        } => {
            let input_column_count = input.columns().len();
            let inner = render_relation(input, ctx)?;
            let values = render_projection_values(expressions, input_column_count, columns, ctx)?;
            let mut sql = SqlFragment::literal("SELECT DISTINCT ");
            sql.push_joined(&values, ", ");
            sql.push_str(" FROM (");
            sql.push_fragment(inner);
            sql.push_str(") AS q");
            Ok(sql)
        }
        RelationNode::Aggregate {
            input,
            aggregations,
            groups,
            ..
        } => {
            let inner = render_relation(input, ctx)?;
            let mut values = groups
                .iter()
                .map(|expr| render_expr(expr, ctx, "q"))
                .collect::<Result<Vec<_>, _>>()?;
            values.extend(
                aggregations
                    .iter()
                    .map(|agg| render_aggregate(agg, ctx, "q"))
                    .collect::<Result<Vec<_>, _>>()?,
            );
            let mut sql = SqlFragment::literal("SELECT ");
            sql.push_joined(&values, ", ");
            sql.push_str(" FROM (");
            sql.push_fragment(inner);
            sql.push_str(") AS q");
            if !groups.is_empty() {
                sql.push_str(" GROUP BY ");
                match ctx.target {
                    Target::ClickHouse => {
                        sql.push_joined(&values[..groups.len()], ", ");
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
            Ok(sql)
        }
        RelationNode::Sort { input, keys, .. } => {
            let inner = render_relation(input, ctx)?;
            let values = keys
                .iter()
                .map(|(expr, order)| {
                    let mut item = render_expr(expr, ctx, "q")?;
                    item.push_str(&format!(" {}", order));
                    Ok(item)
                })
                .collect::<Result<Vec<_>, DiagnosticBundle>>()?;
            let mut sql = SqlFragment::literal("SELECT * FROM (");
            sql.push_fragment(inner);
            sql.push_str(") AS q ORDER BY ");
            sql.push_joined(&values, ", ");
            Ok(sql)
        }
        RelationNode::Limit { input, count, .. } => {
            let inner = render_relation(input, ctx)?;
            let placeholder = bind(ctx, ValueType::Int, json!(*count));
            let mut sql = SqlFragment::literal("SELECT * FROM (");
            sql.push_fragment(inner);
            sql.push_str(") AS q LIMIT ");
            sql.push_fragment(placeholder);
            Ok(sql)
        }
        RelationNode::Offset { input, count, .. } => {
            let inner = render_relation(input, ctx)?;
            let placeholder = bind(ctx, ValueType::Int, json!(*count));
            let mut sql = SqlFragment::literal("SELECT * FROM (");
            sql.push_fragment(inner);
            sql.push_str(") AS q OFFSET ");
            sql.push_fragment(placeholder);
            Ok(sql)
        }
        RelationNode::TimeSeries {
            input, interval, ..
        } => {
            let inner = render_relation(input, ctx)?;
            let duration = render_duration(interval, ctx);
            let bucket = match ctx.target {
                Target::DuckDB => SqlFragment::wrap("time_bucket(", duration, ", q.\"timestamp\")"),
                Target::ClickHouse => {
                    SqlFragment::wrap("toStartOfInterval(q.\"timestamp\", ", duration, ")")
                }
                Target::PostgreSQL => SqlFragment::wrap(
                    "date_bin(",
                    duration,
                    ", q.\"timestamp\", TIMESTAMP 'epoch')",
                ),
            };
            let mut sql = SqlFragment::literal("SELECT ");
            sql.push_fragment_ref(&bucket);
            sql.push_str(" AS \"timestamp\", COUNT(*) AS \"count\" FROM (");
            sql.push_fragment(inner);
            sql.push_str(") AS q GROUP BY ");
            match ctx.target {
                Target::ClickHouse => sql.push_fragment_ref(&bucket),
                Target::DuckDB | Target::PostgreSQL => sql.push_str("1"),
            }
            Ok(sql)
        }
    }
}

fn render_aggregate(
    agg: &TypedAggregation,
    ctx: &mut RenderContext,
    alias: &str,
) -> Result<SqlFragment, DiagnosticBundle> {
    let arg = agg
        .arg
        .as_ref()
        .map(|e| render_expr(e, ctx, alias))
        .transpose()?;
    let mut function = match (&agg.function, arg) {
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
            Target::ClickHouse => SqlFragment::wrap("any(", value, ")"),
            Target::PostgreSQL => SqlFragment::wrap("(array_agg(", value, "))[1]"),
        },
        (AggFunction::Last, Some(value)) => match ctx.target {
            Target::DuckDB => SqlFragment::wrap("LAST(", value, ")"),
            Target::ClickHouse => SqlFragment::wrap("anyLast(", value, ")"),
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
            let pct = match func {
                AggFunction::P50 => 0.5,
                AggFunction::P95 => 0.95,
                AggFunction::P99 => 0.99,
                AggFunction::Percentile(p) => *p / 100.0,
                _ => 0.5,
            };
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
    function.push_str(" AS ");
    function.push_str(&quote_identifier(&agg.alias, ctx.target));
    Ok(function)
}

fn render_expr(
    expr: &TypedExpr,
    ctx: &mut RenderContext,
    alias: &str,
) -> Result<SqlFragment, DiagnosticBundle> {
    match &expr.expr {
        Expr::Alias { expr, .. } => render_expr(&typed_child(expr), ctx, alias),
        Expr::Column(name) => Ok(if name == "*" {
            SqlFragment::literal("*")
        } else {
            SqlFragment::literal(format!("{}.{}", alias, quote_identifier(name, ctx.target)))
        }),
        Expr::Parameter(_) => Ok(bind(ctx, ValueType::Dynamic, Value::Null)),
        Expr::Literal(lit) => Ok(render_literal(lit, &expr.field_type, ctx)),
        Expr::Wildcard => Ok(SqlFragment::literal("*")),
        Expr::UnaryOp { op, expr: inner } => {
            let value = render_expr(&typed_child(inner), ctx, alias)?;
            Ok(match op {
                UnaryOp::Not => SqlFragment::wrap("NOT (", value, ")"),
                UnaryOp::Neg => SqlFragment::wrap("-(", value, ")"),
            })
        }
        Expr::BinaryOp { left, op, right } => {
            if matches!(op, BinOp::Eq | BinOp::Neq) && (is_null_expr(left) || is_null_expr(right)) {
                let value = if is_null_expr(left) { right } else { left };
                let rendered = render_expr(&typed_child(value), ctx, alias)?;
                let suffix = if matches!(op, BinOp::Neq) {
                    " IS NOT NULL)"
                } else {
                    " IS NULL)"
                };
                return Ok(SqlFragment::wrap("(", rendered, suffix));
            }
            let left_value = render_expr(&typed_child(left), ctx, alias)?;
            let right_value = render_expr(&typed_child(right), ctx, alias)?;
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
                    Target::DuckDB => {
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
                    Target::PostgreSQL => {
                        let mut out = left_value;
                        out.push_str(" LIKE (");
                        out.push_fragment(right_value);
                        out.push_str(" || '%')");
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
                        let mut out = left_value;
                        out.push_str(" LIKE ('%' || ");
                        out.push_fragment(right_value);
                        out.push_str(")");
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
                _ => {
                    let mut out = left_value;
                    out.push_str(&format!(" {} ", op));
                    out.push_fragment(right_value);
                    out
                }
            };
            Ok(SqlFragment::wrap("(", rendered, ")"))
        }
        Expr::InList {
            expr: value,
            values,
            negated,
        } => {
            let mut out = render_expr(&typed_child(value), ctx, alias)?;
            let values = values
                .iter()
                .map(|v| render_expr(&typed_child(v), ctx, alias))
                .collect::<Result<Vec<_>, _>>()?;
            out.push_str(if *negated { " NOT IN (" } else { " IN (" });
            out.push_joined(&values, ", ");
            out.push_str(")");
            Ok(out)
        }
        Expr::Between {
            expr: value,
            low,
            high,
            negated,
        } => {
            let value = render_expr(&typed_child(value), ctx, alias)?;
            let low = render_expr(&typed_child(low), ctx, alias)?;
            let high = render_expr(&typed_child(high), ctx, alias)?;
            let mut out = SqlFragment::literal(if *negated { "NOT (" } else { "(" });
            out.push_fragment_ref(&value);
            out.push_str(" >= ");
            out.push_fragment(low);
            out.push_str(" AND ");
            out.push_fragment_ref(&value);
            out.push_str(" <= ");
            out.push_fragment(high);
            out.push_str(")");
            Ok(out)
        }
        Expr::Function { name, args } => {
            let lower = name.to_ascii_lowercase();
            if !is_builtin_function(&lower) {
                return Err(DiagnosticBundle::one(Diagnostic::error(
                    "LQL101",
                    format!("unknown function '{}'", name),
                    Some(expr.span),
                )));
            }
            if let Err(error) = validate_function_arity(&lower, args) {
                return Err(DiagnosticBundle::one(Diagnostic::error(
                    "LQL104",
                    error.to_string(),
                    Some(expr.span),
                )));
            }
            let values = args
                .iter()
                .map(|a| render_expr(&typed_child(a), ctx, alias))
                .collect::<Result<Vec<_>, _>>()?;
            let mut vals = values.into_iter();
            let mut next_arg = || vals.next().unwrap_or_default();
            Ok(match lower.as_str() {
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
                "ago" => SqlFragment::wrap("NOW() - ", next_arg(), ""),
                "tolower" => SqlFragment::wrap("LOWER(", next_arg(), ")"),
                "toupper" => SqlFragment::wrap("UPPER(", next_arg(), ")"),
                "strlen" => SqlFragment::wrap("LENGTH(", next_arg(), ")"),
                "trim" => SqlFragment::wrap("TRIM(", next_arg(), ")"),
                "substring" => {
                    let prefix = match ctx.target {
                        Target::DuckDB | Target::PostgreSQL => "SUBSTRING(",
                        Target::ClickHouse => "substring(",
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
                "typeof" => match ctx.target {
                    Target::DuckDB => SqlFragment::wrap("TYPEOF(", next_arg(), ")"),
                    Target::ClickHouse => SqlFragment::wrap("toTypeName(", next_arg(), ")"),
                    Target::PostgreSQL => SqlFragment::wrap("pg_typeof(", next_arg(), ")"),
                },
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
                    let mut out = SqlFragment::literal("ROUND(");
                    out.push_joined(&rest, ", ");
                    out.push_str(")");
                    out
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
                "now" => SqlFragment::literal("NOW()"),
                "isempty" => {
                    let value = next_arg();
                    let mut out = SqlFragment::literal("(");
                    out.push_fragment_ref(&value);
                    out.push_str(" IS NULL OR ");
                    out.push_fragment_ref(&value);
                    out.push_str(" = '')");
                    out
                }
                "isnotempty" => {
                    let value = next_arg();
                    let mut out = SqlFragment::literal("(");
                    out.push_fragment_ref(&value);
                    out.push_str(" IS NOT NULL AND ");
                    out.push_fragment_ref(&value);
                    out.push_str(" != '')");
                    out
                }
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
                            let mut out = SqlFragment::literal("splitByString(");
                            out.push_fragment(a1);
                            out.push_str(", ");
                            out.push_fragment(a0);
                            out.push_str(")");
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
                        Some(expr.span),
                    )));
                }
            })
        }
    }
}

fn is_wildcard_expr(expression: &Expr) -> bool {
    matches!(expression, Expr::Wildcard) || matches!(expression, Expr::Column(name) if name == "*")
}

fn render_projection_values(
    expressions: &[TypedExpr],
    input_column_count: usize,
    columns: &[TypedColumn],
    ctx: &mut RenderContext,
) -> Result<Vec<SqlFragment>, DiagnosticBundle> {
    let mut values = Vec::with_capacity(expressions.len());
    let mut column_index = 0usize;
    for expression in expressions {
        let mut rendered = render_expr(expression, ctx, "q")?;
        if is_wildcard_expr(&expression.expr) {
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

fn typed_child(expr: &Expr) -> TypedExpr {
    TypedExpr {
        expr: expr.clone(),
        field_type: match expr {
            Expr::Literal(Literal::String(_)) => ValueType::String,
            Expr::Literal(Literal::Timestamp(_)) => ValueType::Timestamp,
            Expr::Literal(Literal::Dynamic(_)) => ValueType::Dynamic,
            Expr::Literal(Literal::Integer(_)) => ValueType::Int,
            Expr::Literal(Literal::Float(_)) => ValueType::Float,
            Expr::Literal(Literal::Bool(_)) => ValueType::Bool,
            Expr::Literal(Literal::Duration(_)) => ValueType::Duration,
            Expr::Literal(Literal::Null) => ValueType::Unknown,
            _ => ValueType::Unknown,
        },
        nullable: true,
        symbol: None,
        span: Span::empty(0),
    }
}
fn render_literal(lit: &Literal, ty: &ValueType, ctx: &mut RenderContext) -> SqlFragment {
    if let Literal::Duration(duration) = lit {
        return render_duration(duration, ctx);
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
    bind(
        ctx,
        if *ty == ValueType::Unknown {
            inferred
        } else {
            ty.clone()
        },
        value,
    )
}

fn render_duration(duration: &crate::ast::Duration, ctx: &mut RenderContext) -> SqlFragment {
    let placeholder = bind(ctx, ValueType::Duration, json!(duration.value));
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
    }
}

fn bind(ctx: &mut RenderContext, ty: ValueType, value: Value) -> SqlFragment {
    let index = ctx.bindings.len();
    ctx.bindings.push(BoundValue {
        logical_type: ty,
        value,
    });
    SqlFragment::bind(index)
}

fn finalize_parameters(
    fragment: &SqlFragment,
    ctx: &RenderContext,
) -> Result<(String, Vec<BoundValue>), DiagnosticBundle> {
    let mut rendered = String::new();
    let mut parameters = Vec::new();
    for part in &fragment.parts {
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
    let plan = render(&typed, target).map_err(|d| crate::error::LqlError::Compile {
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
        let ctx = RenderContext {
            target: Target::DuckDB,
            bindings: Vec::new(),
        };
        let mut fragment = SqlFragment::literal("SELECT ");
        fragment.push_fragment(SqlFragment::bind(99));

        let bundle = finalize_parameters(&fragment, &ctx)
            .expect_err("out-of-bounds bind index should return a diagnostic bundle");
        assert_eq!(bundle.diagnostics.len(), 1);
        assert_eq!(bundle.diagnostics[0].code, "LQL203");
    }
}
