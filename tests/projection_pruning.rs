use lql::ast::{AggFunction, BinOp, Expr, Literal, Order, UnaryOp};
use lql::compiler::{render, Target};
use lql::ir::{AnalysisOptions, QueryPolicy, RelationNode, TypedPipeline};
use lql::optimize::optimize;
use lql::schema::Schema;
use lql::{analyze_source, render_query, render_query_with_options};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet};

fn analysis_options(target: Target) -> AnalysisOptions {
    match target {
        Target::DuckDB => AnalysisOptions::duckdb(),
        Target::ClickHouse => AnalysisOptions::clickhouse(),
        Target::PostgreSQL => AnalysisOptions::postgres(),
    }
}

fn has_raw_json_extraction(sql: &str, target: Target) -> bool {
    match target {
        Target::DuckDB => sql.contains("json_extract_string("),
        Target::ClickHouse => sql.contains("JSONExtractString("),
        Target::PostgreSQL => sql.contains("::jsonb ->>"),
    }
}

fn table_ident(target: Target) -> &'static str {
    match target {
        Target::DuckDB => "\"events\"",
        Target::ClickHouse => "`loza_events`",
        Target::PostgreSQL => "\"loza_events\"",
    }
}

fn quote_ident(name: &str, target: Target) -> String {
    match target {
        Target::ClickHouse => format!("`{name}`"),
        Target::DuckDB | Target::PostgreSQL => format!("\"{name}\""),
    }
}

fn scan_columns(node: &RelationNode) -> Vec<&str> {
    match node {
        RelationNode::Scan { columns, .. } => columns.iter().map(|c| c.name.as_str()).collect(),
        RelationNode::Filter { input, .. }
        | RelationNode::Extend { input, .. }
        | RelationNode::Project { input, .. }
        | RelationNode::ProjectAway { input, .. }
        | RelationNode::ProjectRename { input, .. }
        | RelationNode::Let { input, .. }
        | RelationNode::Aggregate { input, .. }
        | RelationNode::Distinct { input, .. }
        | RelationNode::Sort { input, .. }
        | RelationNode::Limit { input, .. }
        | RelationNode::Offset { input, .. }
        | RelationNode::TimeSeries { input, .. } => scan_columns(input),
    }
}

fn count_extends(node: &RelationNode) -> usize {
    match node {
        RelationNode::Scan { .. } => 0,
        RelationNode::Extend { input, .. } => 1 + count_extends(input),
        RelationNode::Filter { input, .. }
        | RelationNode::Project { input, .. }
        | RelationNode::ProjectAway { input, .. }
        | RelationNode::ProjectRename { input, .. }
        | RelationNode::Let { input, .. }
        | RelationNode::Aggregate { input, .. }
        | RelationNode::Distinct { input, .. }
        | RelationNode::Sort { input, .. }
        | RelationNode::Limit { input, .. }
        | RelationNode::Offset { input, .. }
        | RelationNode::TimeSeries { input, .. } => count_extends(input),
    }
}

// ── Acceptance Criteria Tests ────────────────────────────────────────────────

#[test]
fn multi_stage_extend_drops_dead_extends_and_emits_zero_json_extractions() {
    let query = "from events | extend a = duration_ms * 2 | extend b = duration_ms * 3 | extend c = a + b | project service, a";
    for target in Target::ALL {
        let unoptimized = analyze_source(query, &analysis_options(target)).unwrap();
        let optimized = optimize(&unoptimized);
        let plan = render_query(query, target).unwrap();

        assert_eq!(plan.output_schema, unoptimized.output_schema, "{target:?}");
        assert_eq!(
            scan_columns(&optimized.root),
            vec!["duration_ms", "service"],
            "{target:?}"
        );
        assert_eq!(count_extends(&optimized.root), 1, "{target:?}");
        assert!(
            !has_raw_json_extraction(&plan.sql, target),
            "{target:?} should emit zero raw JSON extractions: {}",
            plan.sql
        );
        assert!(
            !plan
                .sql
                .contains(&format!("AS {}", quote_ident("b", target))),
            "{target:?} should omit dead extend 'b': {}",
            plan.sql
        );
        assert!(
            !plan
                .sql
                .contains(&format!("AS {}", quote_ident("c", target))),
            "{target:?} should omit dead extend 'c': {}",
            plan.sql
        );
        assert!(
            plan.sql
                .contains(&format!("AS {}", quote_ident("a", target))),
            "{target:?} should retain live extend 'a': {}",
            plan.sql
        );
    }
}

#[test]
fn filtered_timeseries_scans_only_level_and_timestamp() {
    let query = r#"from events | where level = "error" | timeseries 5m"#;
    for target in Target::ALL {
        let unoptimized = analyze_source(query, &analysis_options(target)).unwrap();
        let optimized = optimize(&unoptimized);
        let plan = render_query(query, target).unwrap();

        assert_eq!(plan.output_schema, unoptimized.output_schema, "{target:?}");
        assert_eq!(
            scan_columns(&optimized.root),
            vec!["level", "timestamp"],
            "{target:?}"
        );
        assert!(
            !has_raw_json_extraction(&plan.sql, target),
            "{target:?} should emit zero raw JSON extractions: {}",
            plan.sql
        );
        let expected_level = format!(
            "{}.{} AS {}",
            table_ident(target),
            quote_ident("level", target),
            quote_ident("level", target)
        );
        let expected_ts = format!(
            "{}.{} AS {}",
            table_ident(target),
            quote_ident("timestamp", target),
            quote_ident("timestamp", target)
        );
        assert!(
            plan.sql.contains(&expected_level),
            "{target:?}: {}",
            plan.sql
        );
        assert!(plan.sql.contains(&expected_ts), "{target:?}: {}", plan.sql);
    }
}

#[test]
fn summarize_count_emits_valid_minimal_scan_without_empty_select() {
    let query = "from events | summarize count()";
    for target in Target::ALL {
        let unoptimized = analyze_source(query, &analysis_options(target)).unwrap();
        let optimized = optimize(&unoptimized);
        let plan = render_query(query, target).unwrap();

        assert_eq!(plan.output_schema, unoptimized.output_schema, "{target:?}");
        assert!(scan_columns(&optimized.root).is_empty(), "{target:?}");
        assert!(
            !has_raw_json_extraction(&plan.sql, target),
            "{target:?}: {}",
            plan.sql
        );
        assert!(
            !plan.sql.contains("SELECT  FROM"),
            "{target:?} must not emit empty SELECT: {}",
            plan.sql
        );
        let minimal_scan = format!("SELECT 1 FROM {}", table_ident(target));
        assert!(
            plan.sql.contains(&minimal_scan),
            "{target:?} expected `{minimal_scan}` in: {}",
            plan.sql
        );
    }
}

#[test]
fn extend_shadowing_does_not_scan_original_column() {
    let query = r#"from events | extend service = "replacement" | project service"#;
    for target in Target::ALL {
        let unoptimized = analyze_source(query, &analysis_options(target)).unwrap();
        let optimized = optimize(&unoptimized);
        let plan = render_query(query, target).unwrap();

        assert_eq!(plan.output_schema, unoptimized.output_schema, "{target:?}");
        assert!(scan_columns(&optimized.root).is_empty(), "{target:?}");
        assert!(
            !has_raw_json_extraction(&plan.sql, target),
            "{target:?}: {}",
            plan.sql
        );
        let scanned_service = format!("{}.{}", table_ident(target), quote_ident("service", target));
        assert!(
            !plan.sql.contains(&scanned_service),
            "{target:?} should not scan original service column: {}",
            plan.sql
        );
        let minimal_scan = format!("SELECT 1 FROM {}", table_ident(target));
        assert!(
            plan.sql.contains(&minimal_scan),
            "{target:?} expected `{minimal_scan}` in: {}",
            plan.sql
        );
    }
}

#[test]
fn analytics_summarize_scans_only_referenced_columns() {
    let query =
        r#"from events | where level = "error" | summarize count(), p95(duration_ms) by service"#;
    for target in Target::ALL {
        let unoptimized = analyze_source(query, &analysis_options(target)).unwrap();
        let optimized = optimize(&unoptimized);
        let plan = render_query(query, target).unwrap();

        assert_eq!(plan.output_schema, unoptimized.output_schema, "{target:?}");
        assert_eq!(
            scan_columns(&optimized.root),
            vec!["duration_ms", "level", "service"],
            "{target:?}"
        );
        assert!(
            !has_raw_json_extraction(&plan.sql, target),
            "{target:?}: {}",
            plan.sql
        );
    }
}

// ── Edge Cases & Guardrails ──────────────────────────────────────────────────

#[test]
fn self_referencing_shadowed_extend_keeps_source_column() {
    let query = "from events | extend service = tolower(service) | project service";
    for target in Target::ALL {
        let typed = analyze_source(query, &analysis_options(target)).unwrap();
        let optimized = optimize(&typed);
        assert_eq!(scan_columns(&optimized.root), vec!["service"], "{target:?}");
    }
}

#[test]
fn chained_shadowed_extend_eliminates_overwritten_stage() {
    let query = "from events | extend x = duration_ms * 2 | extend x = duration_ms * 3 | project x";
    for target in Target::ALL {
        let typed = analyze_source(query, &analysis_options(target)).unwrap();
        let optimized = optimize(&typed);
        assert_eq!(count_extends(&optimized.root), 1, "{target:?}");
        assert_eq!(
            scan_columns(&optimized.root),
            vec!["duration_ms"],
            "{target:?}"
        );
    }
}

#[test]
fn fallible_dead_extends_are_preserved() {
    let fallible_queries = [
        "from events | extend r = duration_ms / status_code | project service",
        "from events | extend m = duration_ms % status_code | project service",
        r#"from events | extend ok = service matches "^api" | project level"#,
        "from events | extend n = to_int(message) | project service",
        "from events | extend f = to_float(message) | project service",
        "from events | extend s = to_string(duration_ms) | project service",
        "from events | extend l = log(duration_ms) | project service",
        "from events | extend sq = sqrt(duration_ms) | project service",
        "from events | extend sub = substring(message, 1, 3) | project service",
    ];
    for query in fallible_queries {
        for target in Target::ALL {
            let typed = analyze_source(query, &analysis_options(target)).unwrap();
            let optimized = optimize(&typed);
            assert_eq!(
                count_extends(&optimized.root),
                1,
                "fallible extend must not be dropped for `{query}` on {target:?}"
            );
        }
    }
}

#[test]
fn safe_dead_extends_with_total_functions_are_eliminated() {
    let safe_queries = [
        "from events | extend m = tolower(message) | project service",
        r#"from events | extend c = coalesce(message, "none") | project service"#,
        "from events | extend a = abs(duration_ms) | project service",
        r#"from events | extend f = if(level = "error", message, "ok") | project service"#,
    ];
    for query in safe_queries {
        for target in Target::ALL {
            let typed = analyze_source(query, &analysis_options(target)).unwrap();
            let optimized = optimize(&typed);
            let plan = render_query(query, target).unwrap();
            assert_eq!(
                count_extends(&optimized.root),
                0,
                "safe dead extend should be eliminated for `{query}` on {target:?}"
            );
            assert_eq!(scan_columns(&optimized.root), vec!["service"], "{target:?}");
            assert!(
                !has_raw_json_extraction(&plan.sql, target),
                "{target:?}: {}",
                plan.sql
            );
        }
    }
}

#[test]
fn distinct_keeps_all_projected_columns_and_wildcards() {
    for target in Target::ALL {
        let narrowed = analyze_source(
            "from events | distinct service, level",
            &analysis_options(target),
        )
        .unwrap();
        let opt_narrowed = optimize(&narrowed);
        assert_eq!(
            scan_columns(&opt_narrowed.root),
            vec!["level", "service"],
            "{target:?}"
        );

        let wildcard =
            analyze_source("from events | distinct *", &analysis_options(target)).unwrap();
        let opt_wildcard = optimize(&wildcard);
        assert_eq!(
            scan_columns(&opt_wildcard.root).len(),
            scan_columns(&wildcard.root).len(),
            "{target:?}"
        );
    }
}

#[test]
fn unprojected_queries_preserve_full_schema() {
    let query = r#"from events | where service = "checkout" | limit 10"#;
    for target in Target::ALL {
        let typed = analyze_source(query, &analysis_options(target)).unwrap();
        let optimized = optimize(&typed);
        assert_eq!(optimized.output_schema, typed.output_schema, "{target:?}");
        assert_eq!(
            scan_columns(&optimized.root),
            scan_columns(&typed.root),
            "{target:?}"
        );
    }
}

#[test]
fn dynamic_attrs_reference_preserves_attrs_column() {
    let query = r#"from events | where attrs.tenant = "acme" | project service, attrs.tenant"#;
    for target in Target::ALL {
        let typed = analyze_source(query, &analysis_options(target)).unwrap();
        let optimized = optimize(&typed);
        let cols = scan_columns(&optimized.root);
        assert!(cols.contains(&"attrs"), "{target:?}: {cols:?}");
        assert!(cols.contains(&"service"), "{target:?}: {cols:?}");
        assert_eq!(cols.len(), 2, "{target:?}: {cols:?}");
    }
}

#[test]
fn stacked_projects_prune_unused_intermediate_columns() {
    let query = "from events | project service, message | project service";
    for target in Target::ALL {
        let typed = analyze_source(query, &analysis_options(target)).unwrap();
        let optimized = optimize(&typed);
        let plan = render_query(query, target).unwrap();
        assert_eq!(scan_columns(&optimized.root), vec!["service"], "{target:?}");
        assert!(
            !has_raw_json_extraction(&plan.sql, target),
            "{target:?}: {}",
            plan.sql
        );
    }
}

#[test]
fn scoped_and_row_limited_queries_prune_unused_columns() {
    let scope = json!({ "collector": "prod-collector", "environment": "production" });
    let policy = QueryPolicy {
        max_result_rows: Some(50),
        ..QueryPolicy::default()
    };
    for target in Target::ALL {
        let plan = render_query_with_options(
            "from events | project service",
            target,
            &Value::Null,
            &scope,
            Schema::default_for(target),
            policy.clone(),
        )
        .unwrap();
        // collector and environment are raw JSON fields in loza-v1, while
        // unrelated raw fields such as message must be pruned.
        assert!(
            plan.sql.contains(&quote_ident("collector", target)),
            "{target:?}: {}",
            plan.sql
        );
        assert!(
            plan.sql.contains(&quote_ident("environment", target)),
            "{target:?}: {}",
            plan.sql
        );
        assert!(
            !plan.sql.contains(&quote_ident("message", target)),
            "{target:?} should prune unreferenced field 'message': {}",
            plan.sql
        );
    }
}

// ── Semantic Equivalence Tests ───────────────────────────────────────────────
//
// Evaluates both the unoptimized IR (`analyze_source`) and the optimized IR
// (`optimize`) against a sample wide-event dataset and asserts identical
// `output_schema`, column values, and row results across all three targets.

type Row = Vec<(String, Value)>;

fn sample_events() -> Vec<Row> {
    let schema = Schema::loza_v1(Target::DuckDB);
    let mut names: Vec<String> = schema.columns.keys().cloned().collect();
    for extra in [&schema.ts_column, &schema.raw_column] {
        if !names.iter().any(|n| n == extra) {
            names.push(extra.clone());
        }
    }
    names.sort();

    let records = [
        (
            "checkout",
            "error",
            120i64,
            500i64,
            1_700_000_000i64,
            "timeout",
        ),
        ("checkout", "info", 40, 200, 1_700_000_060, "ok"),
        ("checkout", "error", 200, 503, 1_700_000_300, "overload"),
        ("billing", "error", 80, 500, 1_700_000_360, "db error"),
        ("billing", "warn", 15, 200, 1_700_000_600, "slow"),
        ("search", "info", 10, 200, 1_700_000_660, "ok"),
    ];

    records
        .iter()
        .map(|(service, level, duration_ms, status_code, ts, message)| {
            names
                .iter()
                .map(|name| {
                    let val = match name.as_str() {
                        "service" => json!(service),
                        "level" => json!(level),
                        "duration_ms" => json!(duration_ms),
                        "status_code" => json!(status_code),
                        "timestamp" | "ts" => json!(ts),
                        "message" => json!(message),
                        "attrs" => json!({"tenant": "acme"}),
                        _ => Value::Null,
                    };
                    (name.clone(), val)
                })
                .collect()
        })
        .collect()
}

fn lookup(row: &Row, name: &str) -> Value {
    row.iter()
        .find(|(k, _)| k == name)
        .map(|(_, v)| v.clone())
        .unwrap_or(Value::Null)
}

fn as_f64(v: &Value) -> f64 {
    v.as_f64()
        .or_else(|| v.as_i64().map(|n| n as f64))
        .unwrap_or(0.0)
}

fn eval_expr(expr: &Expr, row: &Row) -> Value {
    match expr {
        Expr::Alias { expr, .. } => eval_expr(expr, row),
        Expr::Column(name) => lookup(row, name),
        Expr::Literal(lit) => match lit {
            Literal::String(s) | Literal::Timestamp(s) => json!(s),
            Literal::Integer(n) => json!(n),
            Literal::Float(f) => json!(f),
            Literal::Bool(b) => json!(b),
            Literal::Null => Value::Null,
            Literal::Dynamic(v) => v.clone(),
            Literal::Duration(d) => json!(d.to_millis()),
        },
        Expr::UnaryOp { op, expr } => {
            let v = eval_expr(expr, row);
            match op {
                UnaryOp::Not => json!(!v.as_bool().unwrap_or(false)),
                UnaryOp::Neg => {
                    if let Some(n) = v.as_i64() {
                        json!(-n)
                    } else {
                        json!(-as_f64(&v))
                    }
                }
            }
        }
        Expr::BinaryOp { left, op, right } => {
            let l = eval_expr(left, row);
            let r = eval_expr(right, row);
            match op {
                BinOp::Eq => json!(l == r),
                BinOp::Neq => json!(l != r),
                BinOp::Gt => json!(as_f64(&l) > as_f64(&r)),
                BinOp::Lt => json!(as_f64(&l) < as_f64(&r)),
                BinOp::Gte => json!(as_f64(&l) >= as_f64(&r)),
                BinOp::Lte => json!(as_f64(&l) <= as_f64(&r)),
                BinOp::And => json!(l.as_bool().unwrap_or(false) && r.as_bool().unwrap_or(false)),
                BinOp::Or => json!(l.as_bool().unwrap_or(false) || r.as_bool().unwrap_or(false)),
                BinOp::Add => json!(as_f64(&l) + as_f64(&r)),
                BinOp::Sub => json!(as_f64(&l) - as_f64(&r)),
                BinOp::Mul => json!(as_f64(&l) * as_f64(&r)),
                BinOp::Div => json!(as_f64(&l) / as_f64(&r)),
                BinOp::Mod => json!(as_f64(&l) % as_f64(&r)),
                BinOp::Contains | BinOp::Has => {
                    json!(l.as_str().unwrap_or("").contains(r.as_str().unwrap_or("")))
                }
                BinOp::StartsWith => {
                    json!(l
                        .as_str()
                        .unwrap_or("")
                        .starts_with(r.as_str().unwrap_or("")))
                }
                BinOp::EndsWith => {
                    json!(l.as_str().unwrap_or("").ends_with(r.as_str().unwrap_or("")))
                }
                _ => Value::Null,
            }
        }
        Expr::Function { name, args } => {
            let vals: Vec<Value> = args.iter().map(|a| eval_expr(a, row)).collect();
            match name.to_ascii_lowercase().as_str() {
                "tolower" => json!(vals[0].as_str().unwrap_or("").to_ascii_lowercase()),
                "toupper" => json!(vals[0].as_str().unwrap_or("").to_ascii_uppercase()),
                "abs" => json!(as_f64(&vals[0]).abs()),
                "coalesce" => vals
                    .into_iter()
                    .find(|v| !v.is_null())
                    .unwrap_or(Value::Null),
                "if" => {
                    if vals[0].as_bool().unwrap_or(false) {
                        vals[1].clone()
                    } else {
                        vals[2].clone()
                    }
                }
                _ => Value::Null,
            }
        }
        Expr::InList {
            expr,
            values,
            negated,
        } => {
            let target = eval_expr(expr, row);
            let found = values.iter().any(|v| eval_expr(v, row) == target);
            json!(if *negated { !found } else { found })
        }
        Expr::Between {
            expr,
            low,
            high,
            negated,
        } => {
            let v = as_f64(&eval_expr(expr, row));
            let lo = as_f64(&eval_expr(low, row));
            let hi = as_f64(&eval_expr(high, row));
            let inside = v >= lo && v <= hi;
            json!(if *negated { !inside } else { inside })
        }
        Expr::Wildcard | Expr::Parameter(_) => Value::Null,
    }
}

fn preserves_wildcard(node: &RelationNode) -> bool {
    match node {
        RelationNode::Project { expressions, .. } | RelationNode::Distinct { expressions, .. } => {
            expressions.iter().any(|e| {
                matches!(e.expr, Expr::Wildcard) || matches!(&e.expr, Expr::Column(n) if n == "*")
            })
        }
        RelationNode::Filter { input, .. }
        | RelationNode::Sort { input, .. }
        | RelationNode::Limit { input, .. }
        | RelationNode::Offset { input, .. } => preserves_wildcard(input),
        RelationNode::Extend {
            input, assignments, ..
        } => {
            !assignments
                .iter()
                .any(|a| input.columns().iter().any(|c| c.name == a.name))
                && preserves_wildcard(input)
        }
        _ => false,
    }
}

fn eval_relation(node: &RelationNode, source_rows: &[Row]) -> Vec<Row> {
    match node {
        RelationNode::Scan { columns, .. } => {
            if columns.is_empty() {
                // `SELECT 1 FROM table`: preserves exact row count with no source columns.
                return source_rows.iter().map(|_| Vec::new()).collect();
            }
            source_rows
                .iter()
                .map(|row| {
                    columns
                        .iter()
                        .map(|col| (col.name.clone(), lookup(row, &col.name)))
                        .collect()
                })
                .collect()
        }
        RelationNode::Filter {
            input, predicate, ..
        } => eval_relation(input, source_rows)
            .into_iter()
            .filter(|row| eval_expr(&predicate.expr, row).as_bool().unwrap_or(false))
            .collect(),
        RelationNode::Extend {
            input,
            assignments,
            columns,
        } => eval_relation(input, source_rows)
            .into_iter()
            .map(|row| {
                let mut env = row.clone();
                let mut computed_map = Vec::with_capacity(assignments.len());
                for assignment in assignments {
                    let val = eval_expr(&assignment.expr.expr, &env);
                    if let Some(existing) = env.iter_mut().find(|(k, _)| k == &assignment.name) {
                        existing.1 = val.clone();
                    } else {
                        env.push((assignment.name.clone(), val.clone()));
                    }
                    computed_map.push((assignment.name.clone(), val));
                }
                let replaces_existing = assignments
                    .iter()
                    .any(|a| input.columns().iter().any(|c| c.name == a.name));
                if preserves_wildcard(input) && !replaces_existing {
                    let mut out = row;
                    out.extend(computed_map);
                    out
                } else {
                    columns
                        .iter()
                        .map(|col| {
                            if let Some((_, val)) =
                                computed_map.iter().find(|(k, _)| k == &col.name)
                            {
                                (col.name.clone(), val.clone())
                            } else {
                                (col.name.clone(), lookup(&row, &col.name))
                            }
                        })
                        .collect()
                }
            })
            .collect(),
        RelationNode::ProjectAway { input, columns, .. } => eval_relation(input, source_rows)
            .into_iter()
            .map(|row| {
                columns
                    .iter()
                    .map(|col| (col.name.clone(), lookup(&row, &col.name)))
                    .collect()
            })
            .collect(),
        RelationNode::ProjectRename {
            input,
            renames,
            columns,
        } => eval_relation(input, source_rows)
            .into_iter()
            .map(|row| {
                columns
                    .iter()
                    .map(|col| {
                        let source_name = renames
                            .iter()
                            .find(|(new_name, _)| *new_name == col.name)
                            .map(|(_, old_name)| old_name.as_str())
                            .unwrap_or(col.name.as_str());
                        (col.name.clone(), lookup(&row, source_name))
                    })
                    .collect()
            })
            .collect(),
        RelationNode::Let { input, .. } => eval_relation(input, source_rows),
        RelationNode::Project {
            input,
            expressions,
            columns,
        } => {
            let input_rows = eval_relation(input, source_rows);
            let input_col_count = input.columns().len();
            input_rows
                .into_iter()
                .map(|row| {
                    let mut out = Vec::new();
                    let mut col_idx = 0usize;
                    for expr in expressions {
                        if matches!(expr.expr, Expr::Wildcard)
                            || matches!(&expr.expr, Expr::Column(n) if n == "*")
                        {
                            out.extend(row.iter().cloned());
                            col_idx += input_col_count;
                        } else {
                            let val = eval_expr(&expr.expr, &row);
                            out.push((columns[col_idx].name.clone(), val));
                            col_idx += 1;
                        }
                    }
                    out
                })
                .collect()
        }
        RelationNode::Distinct {
            input,
            expressions,
            columns,
        } => {
            let projected = eval_relation(
                &RelationNode::Project {
                    input: input.clone(),
                    expressions: expressions.clone(),
                    columns: columns.clone(),
                },
                source_rows,
            );
            let mut seen = HashSet::new();
            projected
                .into_iter()
                .filter(|row| {
                    let key = serde_json::to_string(row).unwrap();
                    seen.insert(key)
                })
                .collect()
        }
        RelationNode::Aggregate {
            input,
            aggregations,
            groups,
            columns,
        } => {
            let input_rows = eval_relation(input, source_rows);
            let mut buckets: BTreeMap<String, (Vec<Value>, Vec<Row>)> = BTreeMap::new();
            for row in input_rows {
                let group_vals: Vec<Value> =
                    groups.iter().map(|g| eval_expr(&g.expr, &row)).collect();
                let key = serde_json::to_string(&group_vals).unwrap();
                buckets
                    .entry(key)
                    .or_insert_with(|| (group_vals, Vec::new()))
                    .1
                    .push(row);
            }
            buckets
                .into_values()
                .map(|(group_vals, rows)| {
                    let mut out = Vec::new();
                    for (idx, val) in group_vals.into_iter().enumerate() {
                        out.push((columns[idx].name.clone(), val));
                    }
                    for agg in aggregations {
                        let val = match &agg.function {
                            AggFunction::Count => json!(rows.len() as i64),
                            AggFunction::Sum => {
                                let arg = agg.args.first().unwrap();
                                let sum: f64 =
                                    rows.iter().map(|r| as_f64(&eval_expr(&arg.expr, r))).sum();
                                json!(sum)
                            }
                            AggFunction::Avg => {
                                let arg = agg.args.first().unwrap();
                                let sum: f64 =
                                    rows.iter().map(|r| as_f64(&eval_expr(&arg.expr, r))).sum();
                                json!(sum / rows.len() as f64)
                            }
                            AggFunction::Min => {
                                let arg = agg.args.first().unwrap();
                                let min = rows
                                    .iter()
                                    .map(|r| as_f64(&eval_expr(&arg.expr, r)))
                                    .fold(f64::INFINITY, f64::min);
                                json!(min)
                            }
                            AggFunction::Max => {
                                let arg = agg.args.first().unwrap();
                                let max = rows
                                    .iter()
                                    .map(|r| as_f64(&eval_expr(&arg.expr, r)))
                                    .fold(f64::NEG_INFINITY, f64::max);
                                json!(max)
                            }
                            _ => Value::Null,
                        };
                        out.push((agg.alias.clone(), val));
                    }
                    out
                })
                .collect()
        }
        RelationNode::Sort { input, keys, .. } => {
            let mut rows = eval_relation(input, source_rows);
            rows.sort_by(|a, b| {
                for (expr, order, nulls) in keys {
                    let va = eval_expr(&expr.expr, a);
                    let vb = eval_expr(&expr.expr, b);
                    let ordered = match (va.is_null(), vb.is_null()) {
                        (true, true) => std::cmp::Ordering::Equal,
                        (true, false) => match nulls {
                            lql::NullsOrder::First => std::cmp::Ordering::Less,
                            lql::NullsOrder::Last => std::cmp::Ordering::Greater,
                        },
                        (false, true) => match nulls {
                            lql::NullsOrder::First => std::cmp::Ordering::Greater,
                            lql::NullsOrder::Last => std::cmp::Ordering::Less,
                        },
                        (false, false) => {
                            let cmp = match (va.as_f64(), vb.as_f64()) {
                                (Some(fa), Some(fb)) => fa.total_cmp(&fb),
                                _ => va.to_string().cmp(&vb.to_string()),
                            };
                            match order {
                                Order::Asc => cmp,
                                Order::Desc => cmp.reverse(),
                            }
                        }
                    };
                    if ordered != std::cmp::Ordering::Equal {
                        return ordered;
                    }
                }
                std::cmp::Ordering::Equal
            });
            rows
        }
        RelationNode::Limit { input, count, .. } => eval_relation(input, source_rows)
            .into_iter()
            .take(*count)
            .collect(),
        RelationNode::Offset { input, count, .. } => eval_relation(input, source_rows)
            .into_iter()
            .skip(*count)
            .collect(),
        RelationNode::TimeSeries {
            input, interval, ..
        } => {
            let bucket_secs = (interval.to_millis() / 1000).max(1) as i64;
            let input_rows = eval_relation(input, source_rows);
            let mut buckets: BTreeMap<i64, i64> = BTreeMap::new();
            for row in input_rows {
                let ts = lookup(&row, "timestamp").as_i64().unwrap_or(0);
                let bucket = (ts / bucket_secs) * bucket_secs;
                *buckets.entry(bucket).or_insert(0) += 1;
            }
            buckets
                .into_iter()
                .map(|(bucket, count)| {
                    vec![
                        ("timestamp".to_string(), json!(bucket)),
                        ("count".to_string(), json!(count)),
                    ]
                })
                .collect()
        }
    }
}

fn assert_semantic_equivalence(query: &str) {
    let dataset = sample_events();
    for target in Target::ALL {
        let unoptimized: TypedPipeline =
            analyze_source(query, &analysis_options(target)).expect("analyze should succeed");
        let optimized = optimize(&unoptimized);

        // Both unoptimized and optimized pipelines must render cleanly and
        // preserve identical output_schema and metadata.
        let unopt_compiled = render(&unoptimized, target).expect("unoptimized render");
        let opt_compiled = render(&optimized, target).expect("optimized render");
        assert_eq!(
            opt_compiled.output_schema, unopt_compiled.output_schema,
            "output_schema mismatch for `{query}` on {target:?}"
        );
        assert_eq!(opt_compiled.target, unopt_compiled.target);
        assert_eq!(
            opt_compiled.language_version,
            unopt_compiled.language_version
        );

        // Evaluate both IR trees on the wide-event dataset and verify exact
        // row-by-row and column-by-column equivalence.
        let unopt_rows = eval_relation(&unoptimized.root, &dataset);
        let opt_rows = eval_relation(&optimized.root, &dataset);
        assert_eq!(
            opt_rows, unopt_rows,
            "row result mismatch for `{query}` on {target:?}"
        );
    }
}

#[test]
fn semantic_equivalence_across_all_targets() {
    let queries = [
        "from events | extend a = duration_ms * 2 | extend b = duration_ms * 3 | extend c = a + b | project service, a",
        r#"from events | where level = "error" | timeseries 5m"#,
        "from events | summarize count()",
        r#"from events | extend service = "replacement" | project service"#,
        "from events | extend service = tolower(service) | project service",
        r#"from events | where level = "error" | summarize count(), avg(duration_ms), max(duration_ms) by service | sort count desc"#,
        "from events | distinct service, level | sort service asc",
        "from events | distinct * | limit 3",
        r#"from events | where service = "checkout" | limit 10"#,
        r#"from events | project * | extend service = "replacement" | where service = "replacement" | project service"#,
        r#"from events | project * | extend custom_tag = "v1" | where custom_tag = "v1" | project service, custom_tag"#,
        "from events | project service, message | project service",
        "from events | extend r = duration_ms / status_code | project service",
        "from events | extend x = duration_ms * 2 | extend x = duration_ms * 3 | project x | sort x desc | offset 1 | limit 2",
    ];
    for query in queries {
        assert_semantic_equivalence(query);
    }
}
