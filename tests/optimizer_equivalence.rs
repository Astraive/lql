use lql::ast::{AggFunction, BinOp, DurationUnit, Expr, Literal, Order, UnaryOp};
use lql::compiler::{self, Target};
use lql::ir::{AnalysisOptions, QueryPolicy, RelationNode, TypedPipeline};
use lql::optimizer;
use lql::schema::Schema;
use std::collections::BTreeMap;

#[allow(deprecated)]
fn direct_schema_for(target: Target) -> Schema {
    match target {
        Target::ClickHouse => Schema::clickhouse_default(),
        Target::DuckDB | Target::PostgreSQL => Schema::duckdb_default(),
    }
}

fn compile_direct(query: &str, target: Target, policy: QueryPolicy) -> lql::CompiledQuery {
    lql::render_query_with_options(
        query,
        target,
        &serde_json::Value::Null,
        &serde_json::Value::Null,
        direct_schema_for(target),
        policy,
    )
    .unwrap()
}

// ── Acceptance criteria: SQL shape & IR optimization ────────────────────────

#[test]
fn fifty_chained_where_clauses_compile_to_single_where_with_zero_filter_subqueries() {
    let fields = [
        "event_id",
        "service",
        "level",
        "environment",
        "request_id",
        "trace_id",
        "message",
        "outcome",
    ];
    let mut query = String::from("from events");
    for i in 0..50 {
        query.push_str(&format!(
            r#" | where {} = "value_{}""#,
            fields[i % fields.len()],
            i
        ));
    }

    for target in Target::ALL {
        // 1. Direct schema: zero subqueries at all.
        let direct = compile_direct(&query, target, QueryPolicy::default());
        assert_eq!(
            direct.sql.matches("SELECT").count(),
            1,
            "expected flat single SELECT on {target:?}: {}",
            direct.sql
        );
        assert_eq!(
            direct.sql.matches("WHERE").count(),
            1,
            "expected single WHERE on {target:?}: {}",
            direct.sql
        );
        assert!(
            !direct.sql.contains("FROM ("),
            "expected zero nested subqueries on {target:?}: {}",
            direct.sql
        );
        assert_eq!(direct.parameters.len(), 50);
        for (i, param) in direct.parameters.iter().enumerate() {
            assert_eq!(param.value, serde_json::json!(format!("value_{i}")));
        }

        // 2. Canonical loza_v1 schema: at most 1 physical scan subquery, zero filter subqueries.
        let canonical = lql::render_query(&query, target).unwrap();
        assert_eq!(
            canonical.sql.matches("WHERE").count(),
            1,
            "expected single WHERE on canonical {target:?}: {}",
            canonical.sql
        );
        assert_eq!(
            canonical.sql.matches("FROM (").count(),
            1,
            "expected only the physical scan wrapper, zero filter subqueries on {target:?}: {}",
            canonical.sql
        );
        assert_eq!(canonical.parameters.len(), 50);
    }
}

#[test]
fn project_extend_where_pushes_base_filter_and_keeps_derived_filter() {
    let query = r#"from events
        | project service, duration_ms
        | extend is_slow = duration_ms > 1000
        | where service = "checkout" and is_slow = true"#;

    for target in Target::ALL {
        let plan = compile_direct(query, target, QueryPolicy::default());
        let first_where = plan.sql.find("WHERE").expect("inner WHERE");
        let last_where = plan.sql.rfind("WHERE").expect("outer WHERE");
        assert!(
            first_where < last_where,
            "expected pushed base-column WHERE before outer derived WHERE on {target:?}: {}",
            plan.sql
        );
        let inner_part = &plan.sql[..last_where];
        let outer_part = &plan.sql[last_where..];
        assert!(
            inner_part.contains("service") && !inner_part.contains("WHERE (q.\"is_slow\""),
            "base filter should be pushed below extend/project on {target:?}: {}",
            plan.sql
        );
        assert!(
            outer_part.contains("is_slow"),
            "derived filter must remain above extend on {target:?}: {}",
            plan.sql
        );
    }
}

#[test]
fn summarize_pushes_group_key_filter_and_keeps_aggregate_filter_post_aggregation() {
    let query = r#"from events
        | summarize total = count() by service
        | where service = "checkout" and total > 10"#;

    for target in Target::ALL {
        let plan = compile_direct(query, target, QueryPolicy::default());
        let group_by_pos = plan.sql.find("GROUP BY").expect("GROUP BY");
        let first_where_pos = plan.sql.find("WHERE").expect("pushed WHERE");
        let last_where_pos = plan.sql.rfind("WHERE").expect("post-agg WHERE");

        assert!(
            first_where_pos < group_by_pos,
            "group-key filter must be pushed before GROUP BY on {target:?}: {}",
            plan.sql
        );
        assert!(
            last_where_pos > group_by_pos,
            "aggregate-output filter must remain after GROUP BY on {target:?}: {}",
            plan.sql
        );
        assert!(
            !plan.sql.contains("HAVING"),
            "must not emit dialect-unsafe HAVING alias reference on {target:?}: {}",
            plan.sql
        );
        if target == Target::ClickHouse {
            assert!(
                !plan.sql.contains("GROUP BY 1"),
                "ClickHouse must not use GROUP BY ordinals: {}",
                plan.sql
            );
        }
    }
}

#[test]
fn limit_folds_with_policy_max_result_rows_using_min() {
    for target in Target::ALL {
        let policy = QueryPolicy {
            max_result_rows: Some(50),
            ..QueryPolicy::default()
        };

        let smaller = compile_direct("from events | limit 10", target, policy.clone());
        assert_eq!(smaller.sql.matches("LIMIT").count(), 1, "{}", smaller.sql);
        assert_eq!(smaller.parameters.len(), 1);
        assert_eq!(smaller.parameters[0].value, serde_json::json!(10));

        let larger = compile_direct("from events | limit 100", target, policy.clone());
        assert_eq!(larger.sql.matches("LIMIT").count(), 1, "{}", larger.sql);
        assert_eq!(larger.parameters.len(), 1);
        assert_eq!(larger.parameters[0].value, serde_json::json!(50));
    }
}

#[test]
fn top_emits_single_order_by_limit_block() {
    for target in Target::ALL {
        let plan = compile_direct(
            "from events | top 10 desc by duration_ms",
            target,
            QueryPolicy::default(),
        );
        assert_eq!(
            plan.sql.matches("SELECT").count(),
            1,
            "top should fuse into a single SELECT block on {target:?}: {}",
            plan.sql
        );
        assert!(plan.sql.contains("ORDER BY"), "{}", plan.sql);
        assert!(plan.sql.contains("DESC"), "{}", plan.sql);
        assert!(plan.sql.contains("LIMIT"), "{}", plan.sql);
        assert!(!plan.sql.contains("FROM ("), "{}", plan.sql);
    }
}

#[test]
fn offset_limit_fuses_while_limit_offset_stays_separate() {
    for target in Target::ALL {
        let fused = compile_direct(
            "from events | sort timestamp asc | offset 5 | limit 10",
            target,
            QueryPolicy::default(),
        );
        assert_eq!(
            fused.sql.matches("SELECT").count(),
            1,
            "offset | limit should fuse into one block on {target:?}: {}",
            fused.sql
        );
        let limit_pos = fused.sql.find("LIMIT").expect("LIMIT");
        let offset_pos = fused.sql.find("OFFSET").expect("OFFSET");
        assert!(limit_pos < offset_pos, "{}", fused.sql);

        let separate = compile_direct(
            "from events | sort timestamp asc | limit 10 | offset 5",
            target,
            QueryPolicy::default(),
        );
        assert_eq!(
            separate.sql.matches("SELECT").count(),
            2,
            "limit | offset must stay separate on {target:?}: {}",
            separate.sql
        );
    }
}

#[test]
fn limit_offset_limit_does_not_fold_across_offset_barrier() {
    let policy = QueryPolicy {
        max_result_rows: Some(50),
        ..QueryPolicy::default()
    };
    let plan = compile_direct(
        "from events | limit 10 | offset 5 | limit 3",
        Target::DuckDB,
        policy,
    );
    // Outer `limit 3` folds with `max_result_rows = 50` -> `3`, but does NOT
    // fold with inner `limit 10` across `offset 5`.
    let values: Vec<_> = plan.parameters.iter().map(|p| p.value.clone()).collect();
    assert_eq!(
        values,
        vec![
            serde_json::json!(10),
            serde_json::json!(3),
            serde_json::json!(5)
        ]
    );
}

#[test]
fn scoped_direct_schema_filters_flat_with_preserved_bind_order() {
    let plan = lql::render_query_with_options(
        r#"from events | where level = "error" | limit 5"#,
        Target::DuckDB,
        &serde_json::Value::Null,
        &serde_json::json!({"collector": "tenant-a", "environment": "production"}),
        direct_schema_for(Target::DuckDB),
        QueryPolicy::default(),
    )
    .unwrap();
    assert_eq!(plan.sql.matches("SELECT").count(), 1, "{}", plan.sql);
    assert_eq!(plan.sql.matches("WHERE").count(), 1, "{}", plan.sql);
    let values: Vec<_> = plan.parameters.iter().map(|p| p.value.clone()).collect();
    assert_eq!(
        values,
        vec![
            serde_json::json!("tenant-a"),
            serde_json::json!("production"),
            serde_json::json!("error"),
            serde_json::json!(5),
        ]
    );
}

// ── In-memory 3-valued-logic relational IR evaluator ────────────────────────

#[derive(Debug, Clone, PartialEq)]
enum Cell {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
}

impl Cell {
    fn as_f64(&self) -> Option<f64> {
        match self {
            Cell::Int(i) => Some(*i as f64),
            Cell::Float(f) => Some(*f),
            _ => None,
        }
    }

    fn canonical_key(&self) -> String {
        match self {
            Cell::Null => "NULL".to_string(),
            Cell::Bool(b) => format!("B:{b}"),
            Cell::Int(i) => format!("I:{i}"),
            Cell::Float(f) => format!("F:{:.6}", f),
            Cell::Str(s) => format!("S:{s}"),
        }
    }
}

type Row = Vec<(String, Cell)>;

fn lookup_col(row: &Row, name: &str) -> Cell {
    row.iter()
        .find(|(k, _)| k == name)
        .map(|(_, v)| v.clone())
        .unwrap_or(Cell::Null)
}

fn eval_expr(expr: &Expr, row: &Row) -> Result<Cell, String> {
    match expr {
        Expr::Alias { expr, .. } => eval_expr(expr, row),
        Expr::Column(name) => Ok(lookup_col(row, name)),
        Expr::Literal(lit) => Ok(match lit {
            Literal::Null => Cell::Null,
            Literal::Bool(b) => Cell::Bool(*b),
            Literal::Integer(i) => Cell::Int(*i),
            Literal::Float(f) => Cell::Float(*f),
            Literal::String(s) | Literal::Timestamp(s) => Cell::Str(s.clone()),
            Literal::Dynamic(v) => Cell::Str(v.to_string()),
            Literal::Duration(d) => Cell::Int(d.value as i64),
        }),
        Expr::UnaryOp { op, expr } => {
            let v = eval_expr(expr, row)?;
            match (op, v) {
                (UnaryOp::Not, Cell::Null) => Ok(Cell::Null),
                (UnaryOp::Not, Cell::Bool(b)) => Ok(Cell::Bool(!b)),
                (UnaryOp::Neg, Cell::Null) => Ok(Cell::Null),
                (UnaryOp::Neg, Cell::Int(i)) => Ok(Cell::Int(-i)),
                (UnaryOp::Neg, Cell::Float(f)) => Ok(Cell::Float(-f)),
                _ => Err("unsupported unary op".to_string()),
            }
        }
        Expr::BinaryOp { left, op, right } => {
            // SQL NULL equality handling (`= null` / `!= null`)
            if matches!(op, BinOp::Eq | BinOp::Neq) {
                let left_is_null = matches!(left.as_ref(), Expr::Literal(Literal::Null));
                let right_is_null = matches!(right.as_ref(), Expr::Literal(Literal::Null));
                if left_is_null || right_is_null {
                    let target = if left_is_null { right } else { left };
                    let val = eval_expr(target, row)?;
                    let is_null = matches!(val, Cell::Null);
                    return Ok(Cell::Bool(if matches!(op, BinOp::Neq) {
                        !is_null
                    } else {
                        is_null
                    }));
                }
            }
            // Three-valued logical AND/OR with short-circuiting so guarding filters work.
            match op {
                BinOp::And => {
                    let l = eval_expr(left, row)?;
                    if matches!(l, Cell::Bool(false)) {
                        return Ok(Cell::Bool(false));
                    }
                    let r = eval_expr(right, row)?;
                    return Ok(match (l, r) {
                        (Cell::Bool(true), Cell::Bool(true)) => Cell::Bool(true),
                        (_, Cell::Bool(false)) => Cell::Bool(false),
                        _ => Cell::Null,
                    });
                }
                BinOp::Or => {
                    let l = eval_expr(left, row)?;
                    if matches!(l, Cell::Bool(true)) {
                        return Ok(Cell::Bool(true));
                    }
                    let r = eval_expr(right, row)?;
                    return Ok(match (l, r) {
                        (Cell::Bool(false), Cell::Bool(false)) => Cell::Bool(false),
                        (_, Cell::Bool(true)) => Cell::Bool(true),
                        _ => Cell::Null,
                    });
                }
                _ => {}
            }

            let l = eval_expr(left, row)?;
            let r = eval_expr(right, row)?;
            if matches!(l, Cell::Null) || matches!(r, Cell::Null) {
                return Ok(Cell::Null);
            }
            match op {
                BinOp::Eq => Ok(Cell::Bool(
                    compare_cells(&l, &r) == std::cmp::Ordering::Equal,
                )),
                BinOp::Neq => Ok(Cell::Bool(
                    compare_cells(&l, &r) != std::cmp::Ordering::Equal,
                )),
                BinOp::Gt => Ok(Cell::Bool(
                    compare_cells(&l, &r) == std::cmp::Ordering::Greater,
                )),
                BinOp::Gte => Ok(Cell::Bool(
                    compare_cells(&l, &r) != std::cmp::Ordering::Less,
                )),
                BinOp::Lt => Ok(Cell::Bool(
                    compare_cells(&l, &r) == std::cmp::Ordering::Less,
                )),
                BinOp::Lte => Ok(Cell::Bool(
                    compare_cells(&l, &r) != std::cmp::Ordering::Greater,
                )),
                BinOp::Add => Ok(Cell::Float(l.as_f64().unwrap() + r.as_f64().unwrap())),
                BinOp::Sub => Ok(Cell::Float(l.as_f64().unwrap() - r.as_f64().unwrap())),
                BinOp::Mul => Ok(Cell::Float(l.as_f64().unwrap() * r.as_f64().unwrap())),
                BinOp::Div => {
                    let denom = r.as_f64().unwrap();
                    if denom == 0.0 {
                        return Err("division by zero".to_string());
                    }
                    Ok(Cell::Float(l.as_f64().unwrap() / denom))
                }
                BinOp::Mod => {
                    let denom = r.as_f64().unwrap();
                    if denom == 0.0 {
                        return Err("modulo by zero".to_string());
                    }
                    Ok(Cell::Float(l.as_f64().unwrap() % denom))
                }
                _ => Err(format!("unsupported binary op {op:?}")),
            }
        }
        Expr::Function { name, args } => {
            let lower = name.to_ascii_lowercase();
            let vals: Result<Vec<_>, _> = args.iter().map(|a| eval_expr(a, row)).collect();
            let vals = vals?;
            match lower.as_str() {
                "abs" => match &vals[0] {
                    Cell::Null => Ok(Cell::Null),
                    Cell::Int(i) => Ok(Cell::Int(i.abs())),
                    Cell::Float(f) => Ok(Cell::Float(f.abs())),
                    _ => Err("abs expects numeric".to_string()),
                },
                "tolower" => match &vals[0] {
                    Cell::Null => Ok(Cell::Null),
                    Cell::Str(s) => Ok(Cell::Str(s.to_ascii_lowercase())),
                    _ => Err("tolower expects string".to_string()),
                },
                _ => Err(format!("unsupported function {name}")),
            }
        }
        _ => Err(format!("unsupported expr {expr:?}")),
    }
}

fn compare_cells(a: &Cell, b: &Cell) -> std::cmp::Ordering {
    match (a, b) {
        (Cell::Null, Cell::Null) => std::cmp::Ordering::Equal,
        (Cell::Null, _) => std::cmp::Ordering::Greater,
        (_, Cell::Null) => std::cmp::Ordering::Less,
        (Cell::Bool(x), Cell::Bool(y)) => x.cmp(y),
        (Cell::Str(x), Cell::Str(y)) => x.cmp(y),
        _ => {
            let x = a.as_f64().unwrap_or(0.0);
            let y = b.as_f64().unwrap_or(0.0);
            x.partial_cmp(&y).unwrap_or(std::cmp::Ordering::Equal)
        }
    }
}

fn eval_node(node: &RelationNode, base_rows: &[Row]) -> Result<Vec<Row>, String> {
    match node {
        RelationNode::Scan { .. } => Ok(base_rows.to_vec()),
        RelationNode::Filter {
            input, predicate, ..
        } => {
            let rows = eval_node(input, base_rows)?;
            let mut out = Vec::new();
            for row in rows {
                if matches!(eval_expr(&predicate.expr, &row)?, Cell::Bool(true)) {
                    out.push(row);
                }
            }
            Ok(out)
        }
        RelationNode::Extend {
            input,
            name,
            expr,
            columns,
        } => {
            let rows = eval_node(input, base_rows)?;
            let mut out = Vec::with_capacity(rows.len());
            for row in rows {
                let val = eval_expr(&expr.expr, &row)?;
                let mut new_row = Vec::with_capacity(columns.len());
                for col in columns {
                    if col.name == *name {
                        new_row.push((col.name.clone(), val.clone()));
                    } else {
                        new_row.push((col.name.clone(), lookup_col(&row, &col.name)));
                    }
                }
                out.push(new_row);
            }
            Ok(out)
        }
        RelationNode::Project {
            input,
            expressions,
            columns,
        } => {
            let rows = eval_node(input, base_rows)?;
            let mut out = Vec::with_capacity(rows.len());
            for row in rows {
                let mut new_row = Vec::new();
                let mut col_idx = 0usize;
                for expr in expressions {
                    if matches!(&expr.expr, Expr::Wildcard)
                        || matches!(&expr.expr, Expr::Column(n) if n == "*")
                    {
                        new_row.extend(row.iter().cloned());
                        col_idx += row.len();
                    } else {
                        let val = eval_expr(&expr.expr, &row)?;
                        new_row.push((columns[col_idx].name.clone(), val));
                        col_idx += 1;
                    }
                }
                out.push(new_row);
            }
            Ok(out)
        }
        RelationNode::Distinct {
            input,
            expressions,
            columns,
        } => {
            let projected = eval_node(
                &RelationNode::Project {
                    input: input.clone(),
                    expressions: expressions.clone(),
                    columns: columns.clone(),
                },
                base_rows,
            )?;
            let mut seen = std::collections::HashSet::new();
            let mut out = Vec::new();
            for row in projected {
                let key: Vec<String> = row.iter().map(|(_, c)| c.canonical_key()).collect();
                if seen.insert(key) {
                    out.push(row);
                }
            }
            Ok(out)
        }
        RelationNode::Aggregate {
            input,
            aggregations,
            groups,
            columns,
        } => {
            let rows = eval_node(input, base_rows)?;
            let mut buckets: BTreeMap<Vec<String>, (Vec<Cell>, Vec<Row>)> = BTreeMap::new();
            if groups.is_empty() {
                buckets.insert(Vec::new(), (Vec::new(), rows));
            } else {
                for row in rows {
                    let mut gvals = Vec::with_capacity(groups.len());
                    let mut gkeys = Vec::with_capacity(groups.len());
                    for g in groups {
                        let v = eval_expr(&g.expr, &row)?;
                        gkeys.push(v.canonical_key());
                        gvals.push(v);
                    }
                    buckets
                        .entry(gkeys)
                        .or_insert_with(|| (gvals, Vec::new()))
                        .1
                        .push(row);
                }
            }
            let mut out = Vec::with_capacity(buckets.len());
            for (_key, (gvals, group_rows)) in buckets {
                let mut new_row = Vec::with_capacity(columns.len());
                for (i, v) in gvals.into_iter().enumerate() {
                    new_row.push((columns[i].name.clone(), v));
                }
                for agg in aggregations {
                    let val = match &agg.function {
                        AggFunction::Count => match &agg.arg {
                            None => Cell::Int(group_rows.len() as i64),
                            Some(arg) => {
                                let mut c = 0i64;
                                for r in &group_rows {
                                    if !matches!(eval_expr(&arg.expr, r)?, Cell::Null) {
                                        c += 1;
                                    }
                                }
                                Cell::Int(c)
                            }
                        },
                        AggFunction::Sum => {
                            let arg = agg.arg.as_ref().unwrap();
                            let mut sum = 0.0;
                            let mut any = false;
                            for r in &group_rows {
                                if let Some(v) = eval_expr(&arg.expr, r)?.as_f64() {
                                    sum += v;
                                    any = true;
                                }
                            }
                            if any {
                                Cell::Float(sum)
                            } else {
                                Cell::Null
                            }
                        }
                        _ => return Err(format!("unsupported agg {:?}", agg.function)),
                    };
                    new_row.push((agg.alias.clone(), val));
                }
                out.push(new_row);
            }
            Ok(out)
        }
        RelationNode::TimeSeries {
            input, interval, ..
        } => {
            let rows = eval_node(input, base_rows)?;
            let bucket_secs = match interval.unit {
                DurationUnit::Milliseconds => (interval.value / 1000).max(1),
                DurationUnit::Seconds => interval.value,
                DurationUnit::Minutes => interval.value * 60,
                DurationUnit::Hours => interval.value * 3600,
                DurationUnit::Days => interval.value * 86400,
                DurationUnit::Weeks => interval.value * 604800,
            };
            // Parse simple `2026-01-01T00:MM:SSZ` timestamps into seconds since midnight.
            let mut buckets: BTreeMap<u64, i64> = BTreeMap::new();
            for row in rows {
                if let Cell::Str(ts) = lookup_col(&row, "timestamp") {
                    let mins: u64 = ts[14..16].parse().unwrap_or(0);
                    let secs: u64 = ts[17..19].parse().unwrap_or(0);
                    let total = mins * 60 + secs;
                    let bucket = (total / bucket_secs) * bucket_secs;
                    *buckets.entry(bucket).or_insert(0) += 1;
                }
            }
            Ok(buckets
                .into_iter()
                .map(|(b, count)| {
                    let ts = format!("2026-01-01T00:{:02}:{:02}Z", b / 60, b % 60);
                    vec![
                        ("timestamp".to_string(), Cell::Str(ts)),
                        ("count".to_string(), Cell::Int(count)),
                    ]
                })
                .collect())
        }
        RelationNode::Sort { input, keys, .. } => {
            let mut rows = eval_node(input, base_rows)?;
            let mut keyed = Vec::with_capacity(rows.len());
            for row in rows.drain(..) {
                let mut k = Vec::with_capacity(keys.len());
                for (expr, order, nulls) in keys {
                    k.push((eval_expr(&expr.expr, &row)?, *order, *nulls));
                }
                keyed.push((k, row));
            }
            keyed.sort_by(|(ka, _), (kb, _)| {
                for ((va, order, nulls), (vb, _, _)) in ka.iter().zip(kb.iter()) {
                    let ord = match (va, vb) {
                        (Cell::Null, Cell::Null) => std::cmp::Ordering::Equal,
                        (Cell::Null, _) => match nulls {
                            lql::ast::NullsOrder::First => std::cmp::Ordering::Less,
                            lql::ast::NullsOrder::Last => std::cmp::Ordering::Greater,
                        },
                        (_, Cell::Null) => match nulls {
                            lql::ast::NullsOrder::First => std::cmp::Ordering::Greater,
                            lql::ast::NullsOrder::Last => std::cmp::Ordering::Less,
                        },
                        _ => match order {
                            Order::Asc => compare_cells(va, vb),
                            Order::Desc => compare_cells(va, vb).reverse(),
                        },
                    };
                    if ord != std::cmp::Ordering::Equal {
                        return ord;
                    }
                }
                std::cmp::Ordering::Equal
            });
            Ok(keyed.into_iter().map(|(_, r)| r).collect())
        }
        RelationNode::Offset { input, count, .. } => {
            let rows = eval_node(input, base_rows)?;
            Ok(rows.into_iter().skip(*count).collect())
        }
        RelationNode::Limit { input, count, .. } => {
            let rows = eval_node(input, base_rows)?;
            Ok(rows.into_iter().take(*count).collect())
        }
    }
}

fn sample_dataset() -> Vec<Row> {
    vec![
        vec![
            ("event_id".into(), Cell::Str("e1".into())),
            ("timestamp".into(), Cell::Str("2026-01-01T00:01:00Z".into())),
            ("service".into(), Cell::Str("checkout".into())),
            ("level".into(), Cell::Str("error".into())),
            ("duration_ms".into(), Cell::Float(1500.0)),
            ("status_code".into(), Cell::Int(500)),
            ("collector".into(), Cell::Str("tenant-a".into())),
            ("environment".into(), Cell::Str("production".into())),
        ],
        vec![
            ("event_id".into(), Cell::Str("e2".into())),
            ("timestamp".into(), Cell::Str("2026-01-01T00:03:00Z".into())),
            ("service".into(), Cell::Str("checkout".into())),
            ("level".into(), Cell::Str("info".into())),
            ("duration_ms".into(), Cell::Float(0.0)), // tests division-by-zero guard!
            ("status_code".into(), Cell::Int(200)),
            ("collector".into(), Cell::Str("tenant-a".into())),
            ("environment".into(), Cell::Str("production".into())),
        ],
        vec![
            ("event_id".into(), Cell::Str("e3".into())),
            ("timestamp".into(), Cell::Str("2026-01-01T00:06:00Z".into())),
            ("service".into(), Cell::Str("payments".into())),
            ("level".into(), Cell::Str("error".into())),
            ("duration_ms".into(), Cell::Float(25.0)),
            ("status_code".into(), Cell::Int(503)),
            ("collector".into(), Cell::Str("tenant-a".into())),
            ("environment".into(), Cell::Str("production".into())),
        ],
        vec![
            ("event_id".into(), Cell::Str("e4".into())),
            ("timestamp".into(), Cell::Str("2026-01-01T00:07:00Z".into())),
            ("service".into(), Cell::Null), // tests NULL group key & 3-valued logic!
            ("level".into(), Cell::Str("error".into())),
            ("duration_ms".into(), Cell::Null),
            ("status_code".into(), Cell::Null),
            ("collector".into(), Cell::Str("tenant-a".into())),
            ("environment".into(), Cell::Str("production".into())),
        ],
        vec![
            ("event_id".into(), Cell::Str("e5".into())),
            ("timestamp".into(), Cell::Str("2026-01-01T00:08:00Z".into())),
            ("service".into(), Cell::Str("checkout".into())),
            ("level".into(), Cell::Str("error".into())),
            ("duration_ms".into(), Cell::Float(200.0)),
            ("status_code".into(), Cell::Int(500)),
            ("collector".into(), Cell::Str("tenant-b".into())),
            ("environment".into(), Cell::Str("staging".into())),
        ],
        vec![
            ("event_id".into(), Cell::Str("e6".into())),
            ("timestamp".into(), Cell::Str("2026-01-01T00:11:00Z".into())),
            ("service".into(), Cell::Str("checkout".into())),
            ("level".into(), Cell::Str("error".into())),
            ("duration_ms".into(), Cell::Float(50.0)),
            ("status_code".into(), Cell::Int(502)),
            ("collector".into(), Cell::Str("tenant-a".into())),
            ("environment".into(), Cell::Str("production".into())),
        ],
    ]
}

fn canonicalize_rows(mut rows: Vec<Row>, ordered: bool) -> Vec<Vec<(String, String)>> {
    let mut out: Vec<Vec<(String, String)>> = rows
        .drain(..)
        .map(|r| r.into_iter().map(|(k, v)| (k, v.canonical_key())).collect())
        .collect();
    if !ordered {
        out.sort();
    }
    out
}

fn assert_semantic_equivalence(
    query: &str,
    policy: QueryPolicy,
    ordered: bool,
    scope: Option<(&str, &str)>,
) {
    let dataset = sample_dataset();
    for target in Target::ALL {
        let mut parsed = lql::parse(query).unwrap();
        if let Some((collector, env)) = scope {
            let scope_pred = Expr::BinaryOp {
                left: Box::new(Expr::BinaryOp {
                    left: Box::new(Expr::Column("collector".to_string())),
                    op: BinOp::Eq,
                    right: Box::new(Expr::Literal(Literal::String(collector.to_string()))),
                }),
                op: BinOp::And,
                right: Box::new(Expr::BinaryOp {
                    left: Box::new(Expr::Column("environment".to_string())),
                    op: BinOp::Eq,
                    right: Box::new(Expr::Literal(Literal::String(env.to_string()))),
                }),
            };
            parsed
                .statements
                .insert(1, lql::Statement::Where(scope_pred));
        }
        let options = AnalysisOptions {
            schema: direct_schema_for(target),
            target,
            policy: policy.clone(),
            language_version: "0.1".to_string(),
            offset: None,
        };
        let unoptimized: TypedPipeline = lql::analyze_pipeline(&parsed, &options).unwrap();
        let optimized: TypedPipeline = optimizer::optimize(unoptimized.clone());

        // 1. Output schema must be identical.
        assert_eq!(
            unoptimized.output_schema, optimized.output_schema,
            "output_schema diverged for `{query}` on {target:?}"
        );

        // 2. Both must render cleanly for all targets.
        let unopt_sql = compiler::render(&unoptimized, target).unwrap();
        let opt_sql = compiler::render(&optimized, target).unwrap();
        assert_eq!(unopt_sql.output_schema, opt_sql.output_schema);

        // 3. Evaluated row sets must be identical (including 3-valued NULL logic & div-by-zero safety).
        let unopt_rows = eval_node(&unoptimized.root, &dataset)
            .unwrap_or_else(|e| panic!("unoptimized eval failed for `{query}`: {e}"));
        let opt_rows = eval_node(&optimized.root, &dataset)
            .unwrap_or_else(|e| panic!("optimized eval failed for `{query}`: {e}"));

        assert_eq!(
            canonicalize_rows(unopt_rows, ordered),
            canonicalize_rows(opt_rows, ordered),
            "result rows diverged for `{query}` on {target:?}"
        );
    }
}

#[test]
fn semantic_equivalence_across_targets() {
    let default = QueryPolicy::default();
    let capped_2 = QueryPolicy {
        max_result_rows: Some(2),
        ..QueryPolicy::default()
    };
    let capped_10 = QueryPolicy {
        max_result_rows: Some(10),
        ..QueryPolicy::default()
    };

    // NULLs & three-valued logic
    assert_semantic_equivalence(
        r#"from events | where service = null or service = "checkout" | where duration_ms != null"#,
        default.clone(),
        false,
        None,
    );
    assert_semantic_equivalence(
        r#"from events | where not (service = "payments") | where level = "error""#,
        default.clone(),
        false,
        None,
    );

    // Shadowing via extend
    assert_semantic_equivalence(
        r#"from events | extend service = "shadow" | where service = "shadow" and level = "error" | project event_id, service"#,
        default.clone(),
        false,
        None,
    );

    // Guarding filter + potentially erroring division-by-zero expression
    assert_semantic_equivalence(
        r#"from events | extend is_positive = duration_ms > 0.0 | where is_positive and (100.0 / duration_ms > 1.0) | project event_id, duration_ms"#,
        default.clone(),
        false,
        None,
    );

    // Project pass-through vs computed alias
    assert_semantic_equivalence(
        r#"from events | project event_id, service, doubled = duration_ms * 2.0 | where service = "checkout" and doubled > 50.0"#,
        default.clone(),
        false,
        None,
    );

    // Limit / Offset ordering & policy cap folding
    assert_semantic_equivalence(
        r#"from events | sort event_id asc | offset 2 | limit 3"#,
        default.clone(),
        true,
        None,
    );
    assert_semantic_equivalence(
        r#"from events | sort event_id asc | limit 4 | offset 2"#,
        default.clone(),
        true,
        None,
    );
    assert_semantic_equivalence(
        r#"from events | sort event_id asc | limit 4 | offset 1 | limit 2"#,
        capped_10.clone(),
        true,
        None,
    );
    assert_semantic_equivalence(
        r#"from events | sort event_id asc | limit 5"#,
        capped_2.clone(),
        true,
        None,
    );
    assert_semantic_equivalence(
        r#"from events | sort event_id asc | limit 1"#,
        capped_2.clone(),
        true,
        None,
    );

    // Distinct with pass-through filter and NULLs
    assert_semantic_equivalence(
        r#"from events | distinct service, level | where level = "error""#,
        default.clone(),
        false,
        None,
    );

    // Summarize: group-key pushdown + aggregate filter + NULL group key
    assert_semantic_equivalence(
        r#"from events | summarize total = count(), total_ms = sum(duration_ms) by service | where service = "checkout" and total > 1"#,
        default.clone(),
        false,
        None,
    );
    assert_semantic_equivalence(
        r#"from events | summarize total = count() by service | where service = null"#,
        default.clone(),
        false,
        None,
    );
    // Ungrouped summarize with constant false filter must preserve 0 rows (not push below aggregate!)
    assert_semantic_equivalence(
        r#"from events | summarize total = count() | where 1 = 0"#,
        default.clone(),
        false,
        None,
    );

    // TimeSeries: bucket-boundary filter must NOT push below bucketing
    assert_semantic_equivalence(
        r#"from events | timeseries 5m | where timestamp >= "2026-01-01T00:02:00Z""#,
        default.clone(),
        true,
        None,
    );
    assert_semantic_equivalence(
        r#"from events | timeseries 5m | where count >= 2"#,
        default.clone(),
        true,
        None,
    );

    // Top
    assert_semantic_equivalence(
        r#"from events | where duration_ms != null | top 3 desc by duration_ms"#,
        default.clone(),
        true,
        None,
    );

    // Tenant scope across transforms
    assert_semantic_equivalence(
        r#"from events | project event_id, service, level | where level = "error" | sort event_id asc"#,
        default.clone(),
        true,
        Some(("tenant-a", "production")),
    );
    assert_semantic_equivalence(
        r#"from events | summarize total = count() by service | where service = "checkout" and total >= 1"#,
        capped_10,
        false,
        Some(("tenant-a", "production")),
    );
}
