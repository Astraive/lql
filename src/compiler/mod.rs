pub mod clickhouse;
pub mod duckdb;

use crate::ast::{AggFunction, BinOp, Expr, Literal, UnaryOp};
use crate::error::{Diagnostic, DiagnosticBundle, Span};
use crate::escape::{quote_identifier, quote_string_literal};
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
    let marked_sql = render_relation(&pipeline.root, &mut ctx)?;
    let (sql, parameters) = finalize_parameters(&marked_sql, &ctx);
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

fn render_relation(
    node: &RelationNode,
    ctx: &mut RenderContext,
) -> Result<String, DiagnosticBundle> {
    match node {
        RelationNode::Scan {
            source,
            columns,
            physical_columns,
        } => {
            let table = quote_identifier(source, ctx.target);
            if columns.is_empty() {
                return Ok(format!("SELECT 1 FROM {}", table));
            }
            let values = columns
                .iter()
                .map(|column| {
                    let mapping = physical_columns
                        .iter()
                        .find(|mapping| mapping.logical == column.name);
                    let expression = match mapping {
                        Some(mapping) if mapping.storage == "raw" => mapping
                            .expression
                            .as_deref()
                            .expect("raw mapping has a schema expression")
                            .to_string(),
                        Some(mapping) => format!(
                            "{}.{}",
                            table,
                            quote_identifier(&mapping.physical, ctx.target)
                        ),
                        None => {
                            format!("{}.{}", table, quote_identifier(&column.name, ctx.target))
                        }
                    };
                    format!(
                        "{} AS {}",
                        expression,
                        quote_identifier(&column.name, ctx.target)
                    )
                })
                .collect::<Vec<_>>();
            Ok(format!("SELECT {} FROM {}", values.join(", "), table))
        }
        RelationNode::Filter {
            input, predicate, ..
        } => {
            let inner = render_relation(input, ctx)?;
            Ok(format!(
                "SELECT * FROM ({}) AS q WHERE {}",
                inner,
                render_expr(predicate, ctx, "q")?
            ))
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
                return Ok(format!(
                    "SELECT q.*, {} AS {} FROM ({}) AS q",
                    render_expr(expr, ctx, "q")?,
                    quote_identifier(name, ctx.target),
                    inner
                ));
            }
            let values = columns
                .iter()
                .map(|column| {
                    let value = if column.name == *name {
                        render_expr(expr, ctx, "q")?
                    } else {
                        format!("q.{}", quote_identifier(&column.name, ctx.target))
                    };
                    Ok(format!(
                        "{} AS {}",
                        value,
                        quote_identifier(&column.name, ctx.target)
                    ))
                })
                .collect::<Result<Vec<_>, DiagnosticBundle>>()?;
            Ok(format!(
                "SELECT {} FROM ({}) AS q",
                values.join(", "),
                inner
            ))
        }
        RelationNode::Project {
            input,
            expressions,
            columns,
        } => {
            let input_column_count = input.columns().len();
            let inner = render_relation(input, ctx)?;
            let values = render_projection_values(expressions, input_column_count, columns, ctx)?;
            Ok(format!(
                "SELECT {} FROM ({}) AS q",
                values.join(", "),
                inner
            ))
        }
        RelationNode::Distinct {
            input,
            expressions,
            columns,
        } => {
            let input_column_count = input.columns().len();
            let inner = render_relation(input, ctx)?;
            let values = render_projection_values(expressions, input_column_count, columns, ctx)?;
            Ok(format!(
                "SELECT DISTINCT {} FROM ({}) AS q",
                values.join(", "),
                inner
            ))
        }
        RelationNode::Aggregate {
            input,
            aggregations,
            groups,
            columns,
        } => {
            let inner = render_relation(input, ctx)?;
            let group_exprs = groups
                .iter()
                .map(|expr| render_expr(expr, ctx, "q"))
                .collect::<Result<Vec<_>, _>>()?;
            let mut values = group_exprs
                .iter()
                .enumerate()
                .map(|(index, expr)| {
                    if let Some(column) = columns.get(index) {
                        format!("{} AS {}", expr, quote_identifier(&column.name, ctx.target))
                    } else {
                        expr.clone()
                    }
                })
                .collect::<Vec<_>>();
            values.extend(
                aggregations
                    .iter()
                    .map(|agg| render_aggregate(agg, ctx, "q"))
                    .collect::<Result<Vec<_>, _>>()?,
            );
            let mut sql = format!("SELECT {} FROM ({}) AS q", values.join(", "), inner);
            if !groups.is_empty() {
                let group_values = match ctx.target {
                    Target::ClickHouse => group_exprs,
                    Target::DuckDB | Target::PostgreSQL => (1..=groups.len())
                        .map(|ordinal| ordinal.to_string())
                        .collect(),
                };
                sql.push_str(&format!(" GROUP BY {}", group_values.join(", ")));
            }
            Ok(sql)
        }
        RelationNode::Sort { input, keys, .. } => {
            let inner = render_relation(input, ctx)?;
            let values = keys
                .iter()
                .map(|(expr, order)| Ok(format!("{} {}", render_expr(expr, ctx, "q")?, order)))
                .collect::<Result<Vec<_>, DiagnosticBundle>>()?;
            Ok(format!(
                "SELECT * FROM ({}) AS q ORDER BY {}",
                inner,
                values.join(", ")
            ))
        }
        RelationNode::Limit { input, count, .. } => {
            let inner = render_relation(input, ctx)?;
            let placeholder = bind(ctx, ValueType::Int, json!(*count));
            Ok(format!(
                "SELECT * FROM ({}) AS q LIMIT {}",
                inner, placeholder
            ))
        }
        RelationNode::Offset { input, count, .. } => {
            let inner = render_relation(input, ctx)?;
            let placeholder = bind(ctx, ValueType::Int, json!(*count));
            Ok(format!(
                "SELECT * FROM ({}) AS q OFFSET {}",
                inner, placeholder
            ))
        }
        RelationNode::TimeSeries {
            input, interval, ..
        } => {
            let inner = render_relation(input, ctx)?;
            let duration = render_duration(interval, ctx)?;
            let bucket = match ctx.target {
                Target::DuckDB => {
                    format!("time_bucket({}, q.\"timestamp\")", duration)
                }
                Target::ClickHouse => {
                    format!("toStartOfInterval(q.\"timestamp\", {})", duration)
                }
                Target::PostgreSQL => {
                    format!("date_bin({}, q.\"timestamp\", TIMESTAMP 'epoch')", duration)
                }
            };
            let group_by = match ctx.target {
                Target::ClickHouse => bucket.as_str(),
                Target::DuckDB | Target::PostgreSQL => "1",
            };
            Ok(format!(
                "SELECT {} AS \"timestamp\", COUNT(*) AS \"count\" FROM ({}) AS q GROUP BY {}",
                bucket, inner, group_by
            ))
        }
    }
}

fn render_aggregate(
    agg: &TypedAggregation,
    ctx: &mut RenderContext,
    alias: &str,
) -> Result<String, DiagnosticBundle> {
    let arg = agg
        .arg
        .as_ref()
        .map(|e| render_expr(e, ctx, alias))
        .transpose()?;
    let function = match (&agg.function, arg) {
        (AggFunction::Count, None) => "COUNT(*)".to_string(),
        (AggFunction::Count, Some(value)) => format!("COUNT({})", value),
        (AggFunction::DCount, Some(value)) => format!("COUNT(DISTINCT {})", value),
        (AggFunction::Sum, Some(value)) => format!("SUM({})", value),
        (AggFunction::Avg, Some(value)) => format!("AVG({})", value),
        (AggFunction::Min, Some(value)) => format!("MIN({})", value),
        (AggFunction::Max, Some(value)) => format!("MAX({})", value),
        // FIRST_VALUE/LAST_VALUE are window functions that require an OVER()
        // clause and are invalid in an aggregate (GROUP BY) context. Emit
        // dialect-appropriate aggregate functions instead.
        (AggFunction::First, Some(value)) => match ctx.target {
            Target::DuckDB => format!("FIRST({})", value),
            Target::ClickHouse => format!("any({})", value),
            Target::PostgreSQL => format!("(array_agg({}))[1]", value),
        },
        (AggFunction::Last, Some(value)) => match ctx.target {
            Target::DuckDB => format!("LAST({})", value),
            Target::ClickHouse => format!("anyLast({})", value),
            Target::PostgreSQL => {
                format!(
                    "(array_agg({}))[array_length(array_agg({}), 1)]",
                    value, value
                )
            }
        },
        (func, Some(value)) => {
            let pct = match func {
                AggFunction::P50 => 0.5,
                AggFunction::P95 => 0.95,
                AggFunction::P99 => 0.99,
                AggFunction::Percentile(p) => {
                    if !p.is_finite() || !(0.0..=100.0).contains(p) {
                        return Err(DiagnosticBundle::one(Diagnostic::error(
                            "LQL201",
                            "percentile() must be a finite number between 0 and 100",
                            Some(Span::empty(0)),
                        )));
                    }
                    *p / 100.0
                }
                _ => 0.5,
            };
            let placeholder = bind(ctx, ValueType::Float, json!(pct));
            match ctx.target {
                Target::DuckDB => format!("quantile_cont({}, {})", value, placeholder),
                Target::ClickHouse => format!("quantile({})({})", placeholder, value),
                Target::PostgreSQL => format!(
                    "percentile_cont({}) WITHIN GROUP (ORDER BY {})",
                    placeholder, value
                ),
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
    Ok(format!(
        "{} AS {}",
        function,
        quote_identifier(&agg.alias, ctx.target)
    ))
}

fn render_expr(
    expr: &TypedExpr,
    ctx: &mut RenderContext,
    alias: &str,
) -> Result<String, DiagnosticBundle> {
    match &expr.expr {
        Expr::Alias { expr, .. } => render_expr(&typed_child(expr), ctx, alias),
        Expr::Column(name) => Ok(if name == "*" {
            "*".to_string()
        } else {
            format!("{}.{}", alias, quote_identifier(name, ctx.target))
        }),
        Expr::Parameter(_) => Ok(bind(ctx, ValueType::Dynamic, Value::Null)),
        Expr::Literal(lit) => render_literal(lit, &expr.field_type, ctx),
        Expr::Wildcard => Ok("*".to_string()),
        Expr::UnaryOp { op, expr: inner } => {
            let value = render_expr(&typed_child(inner), ctx, alias)?;
            Ok(match op {
                UnaryOp::Not => format!("NOT ({})", value),
                UnaryOp::Neg => format!("-({})", value),
            })
        }
        Expr::BinaryOp { left, op, right } => {
            if matches!(op, BinOp::Eq | BinOp::Neq) && (is_null_expr(left) || is_null_expr(right)) {
                let value = if is_null_expr(left) { right } else { left };
                let rendered = render_expr(&typed_child(value), ctx, alias)?;
                return Ok(format!(
                    "({} IS {}NULL)",
                    rendered,
                    if matches!(op, BinOp::Neq) { "NOT " } else { "" }
                ));
            }
            let left_value = render_expr(&typed_child(left), ctx, alias)?;
            let right_value = render_expr(&typed_child(right), ctx, alias)?;
            let rendered = match op {
                BinOp::Contains | BinOp::Has => match ctx.target {
                    Target::DuckDB => format!("contains({}, {})", left_value, right_value),
                    Target::ClickHouse => format!("position({}, {}) > 0", left_value, right_value),
                    Target::PostgreSQL => {
                        format!("POSITION({} IN {}) > 0", right_value, left_value)
                    }
                },
                BinOp::StartsWith => match ctx.target {
                    Target::DuckDB => format!("starts_with({}, {})", left_value, right_value),
                    Target::ClickHouse => format!("startsWith({}, {})", left_value, right_value),
                    Target::PostgreSQL => format!("starts_with({}, {})", left_value, right_value),
                },
                BinOp::EndsWith => match ctx.target {
                    Target::DuckDB => format!("ends_with({}, {})", left_value, right_value),
                    Target::ClickHouse => format!("endsWith({}, {})", left_value, right_value),
                    Target::PostgreSQL => format!(
                        "{} LIKE ('%' || REPLACE(REPLACE(REPLACE({}, '!', '!!'), '%', '!%'), '_', '!_')) ESCAPE '!'",
                        left_value, right_value
                    ),
                },
                BinOp::Matches | BinOp::NotMatches => match ctx.target {
                    Target::DuckDB => format!(
                        "{}regexp_matches({}, {})",
                        if matches!(op, BinOp::NotMatches) {
                            "NOT "
                        } else {
                            ""
                        },
                        left_value,
                        right_value
                    ),
                    Target::ClickHouse => format!(
                        "{}match({}, {})",
                        if matches!(op, BinOp::NotMatches) {
                            "NOT "
                        } else {
                            ""
                        },
                        left_value,
                        right_value
                    ),
                    Target::PostgreSQL => format!(
                        "{} {} {}",
                        left_value,
                        if matches!(op, BinOp::NotMatches) {
                            "!~"
                        } else {
                            "~"
                        },
                        right_value
                    ),
                },
                BinOp::Div if ctx.target == Target::PostgreSQL => {
                    format!("CAST({} AS DOUBLE PRECISION) / {}", left_value, right_value)
                }
                _ => format!("{} {} {}", left_value, op, right_value),
            };
            Ok(format!("({})", rendered))
        }
        Expr::InList {
            expr: value,
            values,
            negated,
        } => {
            let left = render_expr(&typed_child(value), ctx, alias)?;
            let values = values
                .iter()
                .map(|v| render_expr(&typed_child(v), ctx, alias))
                .collect::<Result<Vec<_>, _>>()?;
            Ok(format!(
                "{} {}IN ({})",
                left,
                if *negated { "NOT " } else { "" },
                values.join(", ")
            ))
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
            Ok(format!(
                "{}({} >= {} AND {} <= {})",
                if *negated { "NOT " } else { "" },
                value,
                low,
                value,
                high
            ))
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
            Ok(match lower.as_str() {
                "if" => format!(
                    "CASE WHEN {} THEN {} ELSE {} END",
                    values[0], values[1], values[2]
                ),
                "ago" => format!("NOW() - {}", values[0]),
                "tolower" => format!("LOWER({})", values[0]),
                "toupper" => format!("UPPER({})", values[0]),
                "strlen" => format!("LENGTH({})", values[0]),
                "trim" => format!("TRIM({})", values[0]),
                "substring" => match ctx.target {
                    Target::DuckDB => {
                        format!("SUBSTRING({}, {}, {})", values[0], values[1], values[2])
                    }
                    Target::ClickHouse => {
                        format!("substring({}, {}, {})", values[0], values[1], values[2])
                    }
                    Target::PostgreSQL => {
                        format!("SUBSTRING({}, {}, {})", values[0], values[1], values[2])
                    }
                },
                "typeof" => render_typeof(&values[0], ctx.target),
                "replace" => match ctx.target {
                    Target::DuckDB => {
                        format!("REPLACE({}, {}, {})", values[0], values[1], values[2])
                    }
                    Target::ClickHouse => {
                        format!("replaceAll({}, {}, {})", values[0], values[1], values[2])
                    }
                    Target::PostgreSQL => {
                        format!("REPLACE({}, {}, {})", values[0], values[1], values[2])
                    }
                },
                "to_string" => match ctx.target {
                    Target::DuckDB => format!("CAST({} AS VARCHAR)", values[0]),
                    Target::ClickHouse => format!("toString({})", values[0]),
                    Target::PostgreSQL => format!("CAST({} AS TEXT)", values[0]),
                },
                "to_int" => match ctx.target {
                    Target::DuckDB => format!("CAST({} AS BIGINT)", values[0]),
                    Target::ClickHouse => format!("toInt64({})", values[0]),
                    Target::PostgreSQL => format!("CAST({} AS BIGINT)", values[0]),
                },
                "to_float" => match ctx.target {
                    Target::DuckDB => format!("CAST({} AS DOUBLE)", values[0]),
                    Target::ClickHouse => format!("toFloat64({})", values[0]),
                    Target::PostgreSQL => format!("CAST({} AS DOUBLE PRECISION)", values[0]),
                },
                "abs" => format!("ABS({})", values[0]),
                "round" => {
                    if ctx.target == Target::PostgreSQL && values.len() == 2 {
                        format!(
                            "CAST(ROUND(CAST({} AS NUMERIC), CAST({} AS INTEGER)) AS DOUBLE PRECISION)",
                            values[0], values[1]
                        )
                    } else {
                        format!("ROUND({})", values.join(", "))
                    }
                }
                "floor" => format!("FLOOR({})", values[0]),
                "ceil" => format!("CEIL({})", values[0]),
                "sqrt" => format!("SQRT({})", values[0]),
                "log" => match ctx.target {
                    Target::DuckDB => format!("LN({})", values[0]),
                    Target::ClickHouse => format!("log({})", values[0]),
                    Target::PostgreSQL => format!("LN({})", values[0]),
                },
                "coalesce" => format!("COALESCE({})", values.join(", ")),
                "now" => "NOW()".to_string(),
                "isempty" => format!("({} IS NULL OR {} = '')", values[0], values[0]),
                "isnotempty" => format!("({} IS NOT NULL AND {} != '')", values[0], values[0]),
                "array_length" => match ctx.target {
                    Target::DuckDB => format!("ARRAY_LENGTH({})", values[0]),
                    Target::ClickHouse => format!("length({})", values[0]),
                    Target::PostgreSQL => format!("CARDINALITY({})", values[0]),
                },
                "split" => match ctx.target {
                    Target::DuckDB => format!("STRING_SPLIT({}, {})", values[0], values[1]),
                    Target::ClickHouse => format!(
                        "if(isNull({}) OR isNull({}), emptyArrayString(), splitByString(ifNull({}, ''), ifNull({}, '')))",
                        values[0], values[1], values[1], values[0]
                    ),
                    Target::PostgreSQL => format!("string_to_array({}, {})", values[0], values[1]),
                },
                "bin" => match ctx.target {
                    Target::DuckDB => format!("time_bucket({}, {})", values[1], values[0]),
                    Target::ClickHouse => {
                        format!("toStartOfInterval({}, {})", values[0], values[1])
                    }
                    Target::PostgreSQL => {
                        format!("date_bin({}, {}, TIMESTAMP 'epoch')", values[1], values[0])
                    }
                },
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

fn render_typeof(expr: &str, target: Target) -> String {
    match target {
        Target::DuckDB => {
            let t = format!("LOWER(TYPEOF({expr}))");
            format!(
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
                 WHEN {t} = 'sqlnull' THEN 'unknown' \
                 ELSE {t} END"
            )
        }
        Target::ClickHouse => {
            let t = format!(
                "lower(replaceRegexpOne(replaceRegexpOne(toTypeName({expr}), '^LowCardinality\\\\((.*)\\\\)$', '\\\\1'), '^Nullable\\\\((.*)\\\\)$', '\\\\1'))"
            );
            format!(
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
                 ELSE {t} END"
            )
        }
        Target::PostgreSQL => {
            let t = format!("LOWER(CAST(pg_typeof({expr}) AS TEXT))");
            format!(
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
                 ELSE {t} END"
            )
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
) -> Result<Vec<String>, DiagnosticBundle> {
    let mut values = Vec::with_capacity(expressions.len());
    let mut column_index = 0usize;
    for expression in expressions {
        let rendered = render_expr(expression, ctx, "q")?;
        if is_wildcard_expr(&expression.expr) {
            values.push(rendered);
            column_index = column_index.saturating_add(input_column_count);
        } else {
            if let Some(column) = columns.get(column_index) {
                values.push(format!(
                    "{} AS {}",
                    rendered,
                    quote_identifier(&column.name, ctx.target)
                ));
            } else {
                values.push(rendered);
            }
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
fn render_literal(
    lit: &Literal,
    ty: &ValueType,
    ctx: &mut RenderContext,
) -> Result<String, DiagnosticBundle> {
    if let Literal::Duration(duration) = lit {
        return render_duration(duration, ctx);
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
        Literal::Null => (Value::Null, ValueType::Unknown),
        Literal::Duration(_) => unreachable!("duration handled above"),
    };
    Ok(bind(
        ctx,
        if *ty == ValueType::Unknown {
            inferred
        } else {
            ty.clone()
        },
        value,
    ))
}

fn render_duration(
    duration: &crate::ast::Duration,
    ctx: &mut RenderContext,
) -> Result<String, DiagnosticBundle> {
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
        Target::DuckDB => {
            let unit = match duration.unit {
                crate::ast::DurationUnit::Milliseconds => "millisecond",
                crate::ast::DurationUnit::Seconds => "second",
                crate::ast::DurationUnit::Minutes => "minute",
                crate::ast::DurationUnit::Hours => "hour",
                crate::ast::DurationUnit::Days => "day",
                crate::ast::DurationUnit::Weeks => "week",
            };
            format!("({placeholder} * INTERVAL '1 {unit}')")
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
            format!("{function}({placeholder})")
        }
        Target::PostgreSQL => {
            let unit = match duration.unit {
                crate::ast::DurationUnit::Milliseconds => "millisecond",
                crate::ast::DurationUnit::Seconds => "second",
                crate::ast::DurationUnit::Minutes => "minute",
                crate::ast::DurationUnit::Hours => "hour",
                crate::ast::DurationUnit::Days => "day",
                crate::ast::DurationUnit::Weeks => "week",
            };
            format!("({placeholder} * INTERVAL '1 {unit}')")
        }
    })
}

fn bind(ctx: &mut RenderContext, ty: ValueType, value: Value) -> String {
    let index = ctx.bindings.len();
    ctx.bindings.push(BoundValue {
        logical_type: ty,
        value,
    });
    format!("\u{1e}{index}\u{1f}")
}

fn finalize_parameters(sql: &str, ctx: &RenderContext) -> (String, Vec<BoundValue>) {
    let mut rendered = String::with_capacity(sql.len());
    let mut parameters = Vec::new();
    let mut rest = sql;
    while let Some(start) = rest.find('\u{1e}') {
        rendered.push_str(&rest[..start]);
        let marker = &rest[start + '\u{1e}'.len_utf8()..];
        let end = marker
            .find('\u{1f}')
            .expect("bind markers are created as complete internal pairs");
        let binding_index = marker[..end]
            .parse::<usize>()
            .expect("bind markers contain numeric indexes");
        let parameter = ctx.bindings[binding_index].clone();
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
        rest = &marker[end + '\u{1f}'.len_utf8()..];
    }
    rendered.push_str(rest);
    (rendered, parameters)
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
    let optimized = crate::optimize::optimize(&typed);
    let plan = render(&optimized, target).map_err(|d| crate::error::LqlError::Compile {
        message: d.to_string(),
        span: d.diagnostics.first().and_then(|d| d.primary_span),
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
        let sql = render(&typed, Target::DuckDB).unwrap().sql;

        assert!(sql.contains("json_extract_string(\"events\".\"raw\", '$.message') AS \"message\""));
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

        assert!(sql.contains("json_extract_string(\"events\".\"raw\", '$.raw') AS \"raw\""));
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
}
