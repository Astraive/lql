use crate::ast::{
    AggExpr, AggFunction, BinOp, Duration, DurationUnit, Expr, Literal, NullsOrder, Order,
    Pipeline, Source, Statement, UnaryOp,
};
use crate::error::DiagnosticBundle;
use serde::{Deserialize, Serialize};

/// Result of canonical LQL formatting.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FormatResult {
    /// Canonically formatted LQL query text.
    pub formatted: String,
    /// Whether the input differed from the canonical output.
    pub changed: bool,
}

/// Parse valid LQL with `parse_with_node_spans` and emit canonical LQL text.
pub fn format_query(input: &str) -> Result<FormatResult, DiagnosticBundle> {
    let parsed = crate::parse_with_node_spans(input)
        .map_err(|error| crate::structured_error(input, error))?;
    let formatted = format_pipeline(&parsed.pipeline);
    let normalized_input = input
        .strip_suffix("\r\n")
        .or_else(|| input.strip_suffix('\n'))
        .unwrap_or(input);
    let changed = normalized_input != formatted;
    Ok(FormatResult { formatted, changed })
}

/// Format an already-parsed [`Pipeline`] into canonical LQL text.
pub fn format_pipeline(pipeline: &Pipeline) -> String {
    let mut out = String::new();
    for (index, statement) in pipeline.statements.iter().enumerate() {
        if index > 0 {
            out.push_str("\n| ");
        }
        format_statement(statement, &mut out);
    }
    out
}

fn format_statement(statement: &Statement, out: &mut String) {
    match statement {
        Statement::From(source) => {
            out.push_str("from ");
            match source {
                Source::Events => out.push_str("events"),
                Source::Traces => out.push_str("traces"),
                Source::Incidents => out.push_str("incidents"),
                Source::Table(name) => out.push_str(name),
            }
        }
        Statement::Where(expr) => {
            out.push_str("where ");
            format_expr(expr, out);
        }
        Statement::Summarize { aggregations, by } => {
            out.push_str("summarize ");
            for (i, agg) in aggregations.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                format_agg(agg, out);
            }
            if !by.is_empty() {
                out.push_str(" by ");
                format_expr_list(by, out);
            }
        }
        Statement::Sort {
            field,
            order,
            nulls,
        } => {
            out.push_str("sort ");
            format_expr(field, out);
            out.push(' ');
            format_order(*order, out);
            if let Some(nulls) = nulls {
                format_nulls_order(*nulls, out);
            }
        }
        Statement::SortBy { keys } => {
            out.push_str("sort ");
            for (i, key) in keys.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                format_expr(&key.field, out);
                out.push(' ');
                format_order(key.order, out);
                if let Some(nulls) = key.nulls {
                    format_nulls_order(nulls, out);
                }
            }
        }
        Statement::Limit(n) => {
            out.push_str("limit ");
            out.push_str(&n.to_string());
        }
        Statement::Offset(n) => {
            out.push_str("offset ");
            out.push_str(&n.to_string());
        }
        Statement::Distinct(exprs) => {
            out.push_str("distinct ");
            format_expr_list(exprs, out);
        }
        Statement::Project(exprs) => {
            out.push_str("project ");
            format_expr_list(exprs, out);
        }
        Statement::ProjectAway(cols) => {
            out.push_str("project-away ");
            out.push_str(&cols.join(", "));
        }
        Statement::ProjectRename(renames) => {
            out.push_str("project-rename ");
            for (i, rename) in renames.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                out.push_str(&rename.new_name);
                out.push_str(" = ");
                out.push_str(&rename.old_name);
            }
        }
        Statement::Extend { assignments } => {
            out.push_str("extend ");
            for (i, assignment) in assignments.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                out.push_str(&assignment.name);
                out.push_str(" = ");
                format_expr(&assignment.expr, out);
            }
        }
        Statement::Let { name, expr } => {
            out.push_str("let ");
            out.push_str(name);
            out.push_str(" = ");
            format_expr(expr, out);
        }
        Statement::Top { count, by, order } => {
            out.push_str("top ");
            out.push_str(&count.to_string());
            out.push(' ');
            format_order(*order, out);
            out.push_str(" by ");
            format_expr_list(by, out);
        }
        Statement::Timeseries { interval } => {
            out.push_str("timeseries ");
            format_duration(interval, out);
        }
    }
}

fn format_order(order: Order, out: &mut String) {
    match order {
        Order::Asc => out.push_str("asc"),
        Order::Desc => out.push_str("desc"),
    }
}

fn format_nulls_order(nulls: NullsOrder, out: &mut String) {
    match nulls {
        NullsOrder::First => out.push_str(" nulls first"),
        NullsOrder::Last => out.push_str(" nulls last"),
    }
}

fn format_agg(agg: &AggExpr, out: &mut String) {
    if let Some(alias) = &agg.alias {
        out.push_str(alias);
        out.push_str(" = ");
    }
    match &agg.function {
        AggFunction::Count => format_agg_call("count", &agg.args, out),
        AggFunction::CountIf => format_agg_call("countif", &agg.args, out),
        AggFunction::Sum => format_agg_call("sum", &agg.args, out),
        AggFunction::SumIf => format_agg_call("sumif", &agg.args, out),
        AggFunction::Avg => format_agg_call("avg", &agg.args, out),
        AggFunction::Min => format_agg_call("min", &agg.args, out),
        AggFunction::Max => format_agg_call("max", &agg.args, out),
        AggFunction::P50 => format_agg_call("p50", &agg.args, out),
        AggFunction::P95 => format_agg_call("p95", &agg.args, out),
        AggFunction::P99 => format_agg_call("p99", &agg.args, out),
        AggFunction::DCount => format_agg_call("dcount", &agg.args, out),
        AggFunction::First => format_agg_call("first", &agg.args, out),
        AggFunction::Last => format_agg_call("last", &agg.args, out),
        AggFunction::ArgMin => format_agg_call("arg_min", &agg.args, out),
        AggFunction::ArgMax => format_agg_call("arg_max", &agg.args, out),
        AggFunction::Histogram => format_agg_call("histogram", &agg.args, out),
        AggFunction::Percentile(p) => {
            if agg.args.len() >= 2 {
                format_agg_call("percentile", &agg.args, out);
            } else {
                out.push_str("percentile(");
                if let Some(arg) = agg.args.first() {
                    format_expr(arg, out);
                }
                out.push_str(", ");
                format_number_or_float(*p, out);
                out.push(')');
            }
        }
        AggFunction::Unknown(name) => format_agg_call(name, &agg.args, out),
    }
}

fn format_agg_call(name: &str, args: &[Expr], out: &mut String) {
    out.push_str(name);
    out.push('(');
    format_expr_list(args, out);
    out.push(')');
}

fn format_expr_list(exprs: &[Expr], out: &mut String) {
    for (i, expr) in exprs.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        format_expr(expr, out);
    }
}

/// Precedence levels matching `parser.rs` (higher binds tighter).
fn expr_precedence(expr: &Expr) -> u8 {
    match expr {
        Expr::Alias { .. } => 0,
        Expr::BinaryOp { op, .. } => binop_precedence(*op),
        Expr::UnaryOp {
            op: UnaryOp::Not, ..
        } => 3,
        Expr::InList { .. } | Expr::Between { .. } => 4,
        Expr::UnaryOp {
            op: UnaryOp::Neg, ..
        } => 7,
        Expr::Column(_)
        | Expr::Parameter(_)
        | Expr::Literal(_)
        | Expr::Function { .. }
        | Expr::Wildcard => 8,
    }
}

fn binop_precedence(op: BinOp) -> u8 {
    match op {
        BinOp::Or => 1,
        BinOp::And => 2,
        BinOp::Eq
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
        | BinOp::NotMatches => 4,
        BinOp::Add | BinOp::Sub => 5,
        BinOp::Mul | BinOp::Div | BinOp::Mod => 6,
    }
}

fn format_expr(expr: &Expr, out: &mut String) {
    match expr {
        Expr::Column(name) => out.push_str(name),
        Expr::Parameter(name) => {
            out.push('$');
            out.push_str(name);
        }
        Expr::Wildcard => out.push('*'),
        Expr::Literal(lit) => format_literal(lit, out),
        Expr::Alias { name, expr } => {
            out.push_str(name);
            out.push_str(" = ");
            format_expr(expr, out);
        }
        Expr::UnaryOp { op, expr } => match op {
            UnaryOp::Not => {
                out.push_str("not ");
                let needs_parens = expr_precedence(expr) <= 3;
                if needs_parens {
                    out.push('(');
                    format_expr(expr, out);
                    out.push(')');
                } else {
                    format_expr(expr, out);
                }
            }
            UnaryOp::Neg => {
                out.push('-');
                let needs_parens = expr_precedence(expr) < 8;
                if needs_parens {
                    out.push('(');
                    format_expr(expr, out);
                    out.push(')');
                } else {
                    format_expr(expr, out);
                }
            }
        },
        Expr::BinaryOp { left, op, right } => {
            let prec = binop_precedence(*op);
            let left_prec = expr_precedence(left);
            let right_prec = expr_precedence(right);
            let left_needs_parens = if prec == 4 {
                left_prec <= 4
            } else {
                left_prec < prec
            };
            let right_needs_parens = if prec == 4 {
                right_prec <= 4
            } else if matches!(op, BinOp::Sub | BinOp::Div | BinOp::Mod) {
                right_prec <= prec
            } else {
                right_prec < prec
            };

            if left_needs_parens {
                out.push('(');
                format_expr(left, out);
                out.push(')');
            } else {
                format_expr(left, out);
            }
            out.push(' ');
            format_binop(*op, out);
            out.push(' ');
            if right_needs_parens {
                out.push('(');
                format_expr(right, out);
                out.push(')');
            } else {
                format_expr(right, out);
            }
        }
        Expr::Function { name, args } => {
            out.push_str(&name.to_ascii_lowercase());
            out.push('(');
            format_expr_list(args, out);
            out.push(')');
        }
        Expr::InList {
            expr,
            values,
            negated,
        } => {
            if expr_precedence(expr) <= 4 {
                out.push('(');
                format_expr(expr, out);
                out.push(')');
            } else {
                format_expr(expr, out);
            }
            if *negated {
                out.push_str(" not in (");
            } else {
                out.push_str(" in (");
            }
            format_expr_list(values, out);
            out.push(')');
        }
        Expr::Between {
            expr,
            low,
            high,
            negated,
        } => {
            if expr_precedence(expr) <= 4 {
                out.push('(');
                format_expr(expr, out);
                out.push(')');
            } else {
                format_expr(expr, out);
            }
            if *negated {
                out.push_str(" not between ");
            } else {
                out.push_str(" between ");
            }
            if expr_precedence(low) <= 4 {
                out.push('(');
                format_expr(low, out);
                out.push(')');
            } else {
                format_expr(low, out);
            }
            out.push_str(" and ");
            if expr_precedence(high) <= 4 {
                out.push('(');
                format_expr(high, out);
                out.push(')');
            } else {
                format_expr(high, out);
            }
        }
    }
}

fn format_binop(op: BinOp, out: &mut String) {
    let text = match op {
        BinOp::Eq => "=",
        BinOp::Neq => "!=",
        BinOp::Gt => ">",
        BinOp::Lt => "<",
        BinOp::Gte => ">=",
        BinOp::Lte => "<=",
        BinOp::Like => "=~",
        BinOp::NotLike => "!~",
        BinOp::Contains => "contains",
        BinOp::Has => "has",
        BinOp::StartsWith => "startswith",
        BinOp::EndsWith => "endswith",
        BinOp::Matches => "matches",
        BinOp::NotMatches => "not matches",
        BinOp::And => "and",
        BinOp::Or => "or",
        BinOp::Add => "+",
        BinOp::Sub => "-",
        BinOp::Mul => "*",
        BinOp::Div => "/",
        BinOp::Mod => "%",
    };
    out.push_str(text);
}

fn format_literal(lit: &Literal, out: &mut String) {
    match lit {
        Literal::String(s) | Literal::Timestamp(s) => format_string_literal(s, out),
        Literal::Dynamic(v) => format_string_literal(&v.to_string(), out),
        Literal::Integer(n) => out.push_str(&n.to_string()),
        Literal::Float(f) => format_float(*f, out),
        Literal::Bool(true) => out.push_str("true"),
        Literal::Bool(false) => out.push_str("false"),
        Literal::Null => out.push_str("null"),
        Literal::Duration(d) => format_duration(d, out),
    }
}

fn format_string_literal(s: &str, out: &mut String) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out.push('"');
}

fn format_float(f: f64, out: &mut String) {
    if f.fract() == 0.0 && f.is_finite() {
        out.push_str(&format!("{:.1}", f));
    } else {
        out.push_str(&f.to_string());
    }
}

fn format_number_or_float(f: f64, out: &mut String) {
    if f.fract() == 0.0 && f.is_finite() {
        out.push_str(&(f as i64).to_string());
    } else {
        out.push_str(&f.to_string());
    }
}

fn format_duration(d: &Duration, out: &mut String) {
    out.push_str(&d.value.to_string());
    let unit = match d.unit {
        DurationUnit::Milliseconds => "ms",
        DurationUnit::Seconds => "s",
        DurationUnit::Minutes => "m",
        DurationUnit::Hours => "h",
        DurationUnit::Days => "d",
        DurationUnit::Weeks => "w",
    };
    out.push_str(unit);
}

#[cfg(test)]
mod tests {
    use super::*;

    const CORPUS: &[&str] = &[
        "from events",
        "from traces | limit 5",
        "from incidents | offset 10 | take 20",
        r#"from events | where level = "error" and service = "checkout""#,
        r#"from events | where (level = "error" or level = "warn") and not (service = "health")"#,
        r#"from events | where timestamp >= ago(1h) and status_code between 400 and 599"#,
        r#"from events | where level in ("warn", "error") and service not in ("probe", "canary")"#,
        r#"from events | where message =~ "%timeout%" and path !~ "%health%""#,
        r#"from events | where message contains "err" and message matches "^[A-Z]+$" and message not matches "ok""#,
        r#"from events | where service startswith "pay" and path endswith "/v1" and message has "fail""#,
        r#"from events | extend latency_s = duration_ms / 1000.0 | project timestamp, service, latency_s"#,
        r#"from events | extend diff = (duration_ms - 10.0) - (5.0 - 1.0) | project diff, negated = -duration_ms"#,
        r#"from events | summarize total = count(), avg_ms = avg(duration_ms), p95_ms = p95(duration_ms), p90 = percentile(duration_ms, 90), uniq = dcount(service), first_msg = first(message), last_msg = last(message) by service, bin(timestamp, 5m)"#,
        r#"from events | summarize count() by service | sort count desc, service asc | limit 10"#,
        r#"from events | distinct service, level"#,
        r#"from events | top 5 desc by duration_ms"#,
        r#"from events | timeseries 5m"#,
        r#"from events | where event_id = $id and duration_ms > 0.5 and level != null"#,
        r#"from events | project *, lower_svc = tolower(service), tag = if(level = "error", "bad", "ok")"#,
        r#"from events | where message = "line1\nline2\t\"quoted\"\\slash""#,
    ];

    #[test]
    fn formatting_is_idempotent_and_preserves_ast_across_corpus() {
        for query in CORPUS {
            let first = format_query(query).unwrap_or_else(|e| panic!("failed on {query}: {e}"));
            let second = format_query(&first.formatted)
                .unwrap_or_else(|e| panic!("re-format failed on {}: {e}", first.formatted));
            assert_eq!(
                first.formatted, second.formatted,
                "formatting not idempotent for {query}"
            );
            assert!(
                !second.changed,
                "second format should report changed=false for {query}"
            );

            let ast_orig = crate::parse(query).expect("original query should parse");
            let ast_fmt = crate::parse(&first.formatted).expect("formatted query should parse");
            assert_eq!(
                ast_orig, ast_fmt,
                "formatted query changed AST for {query}\nformatted:\n{}",
                first.formatted
            );
        }
    }

    #[test]
    fn check_mode_detects_unformatted_and_canonical_input() {
        let unformatted = "FROM   events |   WHERE level = 'error'   | TAKE 10";
        let res = format_query(unformatted).unwrap();
        assert!(res.changed);
        assert_eq!(
            res.formatted,
            "from events\n| where level = \"error\"\n| limit 10"
        );

        let canonical = format_query(&res.formatted).unwrap();
        assert!(!canonical.changed);

        let canonical_with_newline = format_query(&format!("{}\n", res.formatted)).unwrap();
        assert!(!canonical_with_newline.changed);
    }

    #[test]
    fn invalid_query_returns_diagnostics() {
        let err = format_query("from events | where").unwrap_err();
        assert!(!err.diagnostics.is_empty());
    }
}
