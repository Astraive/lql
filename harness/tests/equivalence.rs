use lql::{Schema, Target};
use lql_harness::compare::{compare_results, CellValue};
use lql_harness::corpus::{diagnostic_corpus, semantic_corpus};
use lql_harness::dataset::generate_wide_events;
use lql_harness::engines::clickhouse::ClickHouseEngine;
use lql_harness::engines::duckdb::DuckDbEngine;
use lql_harness::engines::postgres::PostgresEngine;
use lql_harness::engines::Engine;
use std::sync::{Mutex, OnceLock};

const EQUIV_ROWS: usize = 300;
const EQUIV_SEED: u64 = 0x4C51_4C5F_3230_3236;

struct LiveEngines {
    duck: DuckDbEngine,
    ch: ClickHouseEngine,
    pg: PostgresEngine,
}

fn shared_engines() -> &'static Mutex<LiveEngines> {
    static ENGINES: OnceLock<Mutex<LiveEngines>> = OnceLock::new();
    ENGINES.get_or_init(|| {
        let events = generate_wide_events(EQUIV_ROWS, EQUIV_SEED);

        let mut duck = DuckDbEngine::open_in_memory().expect("open in-memory DuckDB");
        let mut ch = ClickHouseEngine::from_env().expect(
            "connect to ClickHouse (set LQL_TEST_CLICKHOUSE_URL or start clickhouse-server on 127.0.0.1:8123)",
        );
        let mut pg = PostgresEngine::from_env().expect(
            "connect to PostgreSQL (set LQL_TEST_POSTGRES_URL or start postgres on 127.0.0.1:5432)",
        );

        duck.reset_and_load(&events).expect("load DuckDB dataset");
        ch.reset_and_load(&events).expect("load ClickHouse dataset");
        pg.reset_and_load(&events).expect("load PostgreSQL dataset");

        Mutex::new(LiveEngines { duck, ch, pg })
    })
}

#[test]
fn three_engine_semantic_equivalence_corpus() {
    let mut guard = shared_engines().lock().unwrap_or_else(|e| e.into_inner());
    let LiveEngines { duck, ch, pg } = &mut *guard;
    let corpus = semantic_corpus();

    let mut failures = Vec::new();
    for case in &corpus {
        let plan_duck = match case.compile(Target::DuckDB) {
            Ok(p) => p,
            Err(e) => {
                failures.push(e);
                continue;
            }
        };
        let plan_ch = match case.compile(Target::ClickHouse) {
            Ok(p) => p,
            Err(e) => {
                failures.push(e);
                continue;
            }
        };
        let plan_pg = match case.compile(Target::PostgreSQL) {
            Ok(p) => p,
            Err(e) => {
                failures.push(e);
                continue;
            }
        };

        let res_duck = match duck.execute(&plan_duck) {
            Ok(r) => r,
            Err(e) => {
                failures.push(format!("[{}] DuckDB execution failed: {e}", case.name));
                continue;
            }
        };
        let res_ch = match ch.execute(&plan_ch) {
            Ok(r) => r,
            Err(e) => {
                failures.push(format!("[{}] ClickHouse execution failed: {e}", case.name));
                continue;
            }
        };
        let res_pg = match pg.execute(&plan_pg) {
            Ok(r) => r,
            Err(e) => {
                failures.push(format!("[{}] PostgreSQL execution failed: {e}", case.name));
                continue;
            }
        };

        if let Err(report) = compare_results(
            case.name,
            case.lql,
            case.ordered,
            case.float_tol,
            &res_duck,
            &res_ch,
        ) {
            failures.push(report.to_string());
        }
        if let Err(report) = compare_results(
            case.name,
            case.lql,
            case.ordered,
            case.float_tol,
            &res_duck,
            &res_pg,
        ) {
            failures.push(report.to_string());
        }
    }

    assert!(
        failures.is_empty(),
        "{} equivalence failure(s) out of {} corpus cases:\n\n{}",
        failures.len(),
        corpus.len(),
        failures.join("\n---\n")
    );
}

/// `typeof()` returns engine-specific type names (`VARCHAR`, `String`, `oid(...)`),
/// so verify it executes cleanly across all 3 engines and returns non-empty strings
/// with identical row counts.
#[test]
fn typeof_executes_on_all_three_engines() {
    let mut guard = shared_engines().lock().unwrap_or_else(|e| e.into_inner());
    let LiveEngines { duck, ch, pg } = &mut *guard;
    let lql =
        r#"from events | project event_id, t = typeof(service) | sort event_id asc | limit 5"#;

    let r_duck = duck
        .execute(&lql::render_query(lql, Target::DuckDB).unwrap())
        .unwrap();
    let r_ch = ch
        .execute(&lql::render_query(lql, Target::ClickHouse).unwrap())
        .unwrap();
    let r_pg = pg
        .execute(&lql::render_query(lql, Target::PostgreSQL).unwrap())
        .unwrap();

    for res in [&r_duck, &r_ch, &r_pg] {
        assert_eq!(res.columns, vec!["event_id", "t"]);
        assert_eq!(res.rows.len(), 5);
        for row in &res.rows {
            match &row[1] {
                CellValue::String(s) => assert!(!s.is_empty()),
                other => panic!("expected string from typeof(), got {other:?}"),
            }
        }
    }
}

/// Verify error-handling and QueryPolicy contracts produce identical diagnostic
/// codes across DuckDB, ClickHouse, and PostgreSQL.
#[test]
fn diagnostic_and_policy_contracts_match_across_targets() {
    for case in diagnostic_corpus() {
        for target in Target::ALL {
            let err = lql::render_query_with_options(
                case.lql,
                target,
                &case.parameters,
                &serde_json::Value::Null,
                Schema::default_for(target),
                case.policy.clone(),
            )
            .expect_err(&format!(
                "case '{}' should fail for {:?}",
                case.name, target
            ));
            let codes: Vec<&str> = err.diagnostics.iter().map(|d| d.code.as_str()).collect();
            assert!(
                codes.contains(&case.expected_code),
                "case '{}' on {:?}: expected code {}, got {:?}",
                case.name,
                target,
                case.expected_code,
                codes
            );
        }
    }
}

/// Acceptance criterion: intentionally injecting a wrong predicate rewrite or
/// broken aggregate lowering into any target must fail the comparator with a
/// clear diff showing the query, target, and mismatched rows.
#[test]
fn injected_wrong_predicate_or_aggregate_fails_with_clear_diff() {
    let mut guard = shared_engines().lock().unwrap_or_else(|e| e.into_inner());
    let LiveEngines { duck, ch, pg } = &mut *guard;

    // 1. Wrong predicate rewrite injected into PostgreSQL (`=` mutated to `!=`)
    let pred_lql =
        r#"from events | where level = "error" | project event_id, service | sort event_id asc"#;
    let duck_plan = lql::render_query(pred_lql, Target::DuckDB).unwrap();
    let mut broken_pg_plan = lql::render_query(pred_lql, Target::PostgreSQL).unwrap();
    broken_pg_plan.sql = broken_pg_plan.sql.replacen(" = $1", " != $1", 1);

    let res_duck = duck.execute(&duck_plan).unwrap();
    let res_pg = pg.execute(&broken_pg_plan).unwrap();
    let err = compare_results(
        "injected_predicate_bug",
        pred_lql,
        true,
        1e-6,
        &res_duck,
        &res_pg,
    )
    .expect_err("mutated predicate must be caught by comparator");
    let report = err.to_string();
    assert!(report.contains("injected_predicate_bug"), "{report}");
    assert!(report.contains("postgresql"), "{report}");
    assert!(report.contains("row count mismatch"), "{report}");

    // 2. Broken aggregate lowering injected into ClickHouse (`SUM` mutated to `MIN`)
    let agg_lql = r#"from events | where duration_ms != null | summarize total_dur = sum(duration_ms) by service | sort service asc"#;
    let duck_agg = lql::render_query(agg_lql, Target::DuckDB).unwrap();
    let mut broken_ch_agg = lql::render_query(agg_lql, Target::ClickHouse).unwrap();
    broken_ch_agg.sql = broken_ch_agg.sql.replacen("SUM(", "MIN(", 1);

    let res_duck = duck.execute(&duck_agg).unwrap();
    let res_ch = ch.execute(&broken_ch_agg).unwrap();
    let err = compare_results(
        "injected_aggregate_bug",
        agg_lql,
        true,
        1e-6,
        &res_duck,
        &res_ch,
    )
    .expect_err("mutated aggregate must be caught by comparator");
    let report = err.to_string();
    assert!(report.contains("injected_aggregate_bug"), "{report}");
    assert!(report.contains("clickhouse"), "{report}");
    assert!(report.contains("total_dur"), "{report}");
}

/// Verify that `attrs.<path>` distinguishes genuine empty strings from missing
/// keys, explicit JSON nulls, and missing `attrs` objects identically across
/// DuckDB, ClickHouse, and PostgreSQL for filtering and grouping.
#[test]
fn attrs_null_and_empty_string_parity_across_all_three_engines() {
    use chrono::{TimeZone, Utc};
    use lql_harness::dataset::WideEvent;
    use serde_json::json;

    let base_ts = Utc.with_ymd_and_hms(2026, 1, 15, 10, 0, 0).unwrap();
    let make_event = |id: &str, raw_val: serde_json::Value| WideEvent {
        event_id: id.to_string(),
        timestamp: base_ts,
        service: "checkout".to_string(),
        event_name: "http.request".to_string(),
        level: Some("info".to_string()),
        outcome: Some("success".to_string()),
        duration_ms: Some(10),
        status_code: Some(200),
        http_status: Some(200),
        http_method: Some("GET".to_string()),
        http_path: Some("/api/v1/checkout".to_string()),
        host: Some("api.loza.internal".to_string()),
        region: Some("us-east-1".to_string()),
        request_id: Some(format!("req_{id}")),
        trace_id: None,
        span_id: None,
        incident_id: None,
        raw_json: raw_val.to_string(),
    };

    let events = vec![
        // Present string values
        make_event(
            "evt_1_present",
            json!({
                "attrs": { "tag": "alpha", "http": { "host": "api.loza.dev" } }
            }),
        ),
        // Genuine empty strings
        make_event(
            "evt_2_empty",
            json!({
                "attrs": { "tag": "", "http": { "host": "" } }
            }),
        ),
        // Missing leaf keys inside attrs / nested object
        make_event(
            "evt_3_missing_key",
            json!({
                "attrs": { "http": {} }
            }),
        ),
        // Explicit JSON null values
        make_event(
            "evt_4_json_null",
            json!({
                "attrs": { "tag": null, "http": { "host": null } }
            }),
        ),
        // Missing attrs object altogether
        make_event("evt_5_no_attrs", json!({})),
    ];

    let mut duck = DuckDbEngine::open_in_memory().expect("open in-memory DuckDB");
    let mut ch = ClickHouseEngine::from_env().expect("connect to ClickHouse");
    let mut pg = PostgresEngine::from_env().expect("connect to PostgreSQL");

    duck.reset_and_load(&events)
        .expect("load DuckDB attrs parity fixture");
    ch.reset_and_load(&events)
        .expect("load ClickHouse attrs parity fixture");
    pg.reset_and_load(&events)
        .expect("load PostgreSQL attrs parity fixture");

    let queries: &[(&str, &str, Vec<Vec<CellValue>>)] = &[
        (
            "attrs_filter_empty_string",
            r#"from events | where attrs.tag = "" | project event_id, tag = attrs.tag | sort event_id asc"#,
            vec![vec![
                CellValue::String("evt_2_empty".to_string()),
                CellValue::String(String::new()),
            ]],
        ),
        (
            "attrs_filter_null",
            r#"from events | where attrs.tag = null | project event_id, tag = attrs.tag | sort event_id asc"#,
            vec![
                vec![
                    CellValue::String("evt_3_missing_key".to_string()),
                    CellValue::Null,
                ],
                vec![
                    CellValue::String("evt_4_json_null".to_string()),
                    CellValue::Null,
                ],
                vec![
                    CellValue::String("evt_5_no_attrs".to_string()),
                    CellValue::Null,
                ],
            ],
        ),
        (
            "attrs_filter_not_null",
            r#"from events | where attrs.tag != null | project event_id, tag = attrs.tag | sort event_id asc"#,
            vec![
                vec![
                    CellValue::String("evt_1_present".to_string()),
                    CellValue::String("alpha".to_string()),
                ],
                vec![
                    CellValue::String("evt_2_empty".to_string()),
                    CellValue::String(String::new()),
                ],
            ],
        ),
        (
            "attrs_group_by_flat_null_vs_empty",
            r#"from events | summarize cnt = count() by attrs.tag | sort attrs.tag asc"#,
            vec![
                vec![CellValue::String(String::new()), CellValue::Int(1)],
                vec![CellValue::String("alpha".to_string()), CellValue::Int(1)],
                vec![CellValue::Null, CellValue::Int(3)],
            ],
        ),
        (
            "attrs_nested_filter_empty_string",
            r#"from events | where attrs.http.host = "" | project event_id, host = attrs.http.host | sort event_id asc"#,
            vec![vec![
                CellValue::String("evt_2_empty".to_string()),
                CellValue::String(String::new()),
            ]],
        ),
        (
            "attrs_nested_filter_null",
            r#"from events | where attrs.http.host = null | project event_id, host = attrs.http.host | sort event_id asc"#,
            vec![
                vec![
                    CellValue::String("evt_3_missing_key".to_string()),
                    CellValue::Null,
                ],
                vec![
                    CellValue::String("evt_4_json_null".to_string()),
                    CellValue::Null,
                ],
                vec![
                    CellValue::String("evt_5_no_attrs".to_string()),
                    CellValue::Null,
                ],
            ],
        ),
        (
            "attrs_group_by_nested_null_vs_empty",
            r#"from events | summarize cnt = count() by attrs.http.host | sort attrs.http.host asc"#,
            vec![
                vec![CellValue::String(String::new()), CellValue::Int(1)],
                vec![
                    CellValue::String("api.loza.dev".to_string()),
                    CellValue::Int(1),
                ],
                vec![CellValue::Null, CellValue::Int(3)],
            ],
        ),
    ];

    for (name, lql, expected_rows) in queries {
        let plan_duck = lql::render_query(lql, Target::DuckDB)
            .unwrap_or_else(|e| panic!("[{name}] DuckDB compile failed: {e}"));
        let plan_ch = lql::render_query(lql, Target::ClickHouse)
            .unwrap_or_else(|e| panic!("[{name}] ClickHouse compile failed: {e}"));
        let plan_pg = lql::render_query(lql, Target::PostgreSQL)
            .unwrap_or_else(|e| panic!("[{name}] PostgreSQL compile failed: {e}"));

        let res_duck = duck
            .execute(&plan_duck)
            .unwrap_or_else(|e| panic!("[{name}] DuckDB execution failed: {e}"));
        let res_ch = ch
            .execute(&plan_ch)
            .unwrap_or_else(|e| panic!("[{name}] ClickHouse execution failed: {e}"));
        let res_pg = pg
            .execute(&plan_pg)
            .unwrap_or_else(|e| panic!("[{name}] PostgreSQL execution failed: {e}"));

        let expected = lql_harness::compare::QueryResult::from_plan(
            &plan_duck,
            res_duck.columns.clone(),
            expected_rows.clone(),
        );
        compare_results(name, lql, true, 1e-6, &expected, &res_duck)
            .unwrap_or_else(|report| panic!("{report}\nDuckDB SQL: {}", plan_duck.sql));
        compare_results(name, lql, true, 1e-6, &res_duck, &res_ch)
            .unwrap_or_else(|report| panic!("{report}\nClickHouse SQL: {}", plan_ch.sql));
        compare_results(name, lql, true, 1e-6, &res_duck, &res_pg)
            .unwrap_or_else(|report| panic!("{report}\nPostgreSQL SQL: {}", plan_pg.sql));
    }
}

/// Verify that PostgreSQL `%` (remainder) preserves the declared LQL output type
/// (`Int` -> `int8`, `Float` -> `float8`, `Decimal` -> `numeric`) and runtime
/// semantics across integer, floating, decimal, mixed, null, negative, and
/// zero-divisor cases, as well as bind parameters, `typeof()`, and 3-engine parity.
#[test]
fn postgres_remainder_preserves_declared_types_and_semantics() {
    use lql::{QueryPolicy, ValueType};
    use postgres::error::SqlState;
    use postgres::types::{FromSql, ToSql, Type};
    use postgres::{Client, NoTls};
    use serde_json::{json, Value};

    // Exact binary NUMERIC decoder (base-10000 digits) to verify PostgreSQL NUMERIC values
    // without casting away the column's wire type.
    #[derive(Debug, PartialEq)]
    struct DecVal(f64);

    impl<'a> FromSql<'a> for DecVal {
        fn from_sql(
            _ty: &Type,
            raw: &'a [u8],
        ) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
            if raw.len() < 8 {
                return Err("invalid pg numeric header".into());
            }
            let ndigits = u16::from_be_bytes([raw[0], raw[1]]) as usize;
            let weight = i16::from_be_bytes([raw[2], raw[3]]);
            let sign = u16::from_be_bytes([raw[4], raw[5]]);
            if sign == 0xC000 {
                return Ok(DecVal(f64::NAN));
            }
            if raw.len() < 8 + ndigits * 2 {
                return Err("truncated pg numeric digits".into());
            }
            let mut val = 0.0f64;
            for i in 0..ndigits {
                let d = i16::from_be_bytes([raw[8 + i * 2], raw[9 + i * 2]]) as f64;
                let exp = (weight as i32) - (i as i32);
                val += d * 10_000f64.powi(exp);
            }
            if sign == 0x4000 {
                val = -val;
            }
            Ok(DecVal(val))
        }

        fn accepts(ty: &Type) -> bool {
            *ty == Type::NUMERIC
        }
    }

    fn pg_param_type(p: &lql::BoundValue) -> Type {
        match &p.value {
            Value::Bool(_) => Type::BOOL,
            Value::Number(n) => {
                if matches!(p.logical_type, ValueType::Float | ValueType::Decimal)
                    || n.as_i64().is_none()
                {
                    Type::FLOAT8
                } else {
                    Type::INT8
                }
            }
            _ => Type::TEXT,
        }
    }

    fn bind_pg_param(p: &lql::BoundValue, ty: &Type) -> Box<dyn ToSql + Sync> {
        match *ty {
            Type::BOOL => Box::new(p.value.as_bool().unwrap()),
            Type::INT8 => Box::new(p.value.as_i64().unwrap()),
            Type::FLOAT8 => Box::new(p.value.as_f64().unwrap()),
            _ => Box::new(p.value.as_str().unwrap_or_default().to_string()),
        }
    }

    let url = std::env::var("LQL_TEST_POSTGRES_URL")
        .unwrap_or_else(|_| "postgres://lql:lql@127.0.0.1:5432/lql".to_string());
    let mut client = Client::connect(&url, NoTls).expect("connect to live PostgreSQL");

    client
        .batch_execute(
            r#"
            CREATE TEMP TABLE mod_cases (
                id BIGINT NOT NULL,
                int_a BIGINT,
                int_b BIGINT,
                flt_a DOUBLE PRECISION,
                flt_b DOUBLE PRECISION,
                dec_a NUMERIC,
                dec_b NUMERIC
            );
            INSERT INTO mod_cases (id, int_a, int_b, flt_a, flt_b, dec_a, dec_b) VALUES
                (1,   10,    3,   5.5,   2.0,   10.75,   3.50),
                (2,  -10,    3,  -5.5,   2.0,  -10.75,   3.50),
                (3,   10,   -3,   5.5,  -2.0,   10.75,  -3.50),
                (4,  -10,   -3,  -5.5,  -2.0,  -10.75,  -3.50),
                (5, NULL,    3,  NULL,   2.0,    NULL,   3.50),
                (6,   10, NULL,   5.5,  NULL,   10.75,   NULL),
                (7, NULL,    0,  NULL,   0.0,    NULL,   0.00),
                (8,   12,    4,   6.0,   1.5,    7.00,   3.50);
            "#,
        )
        .expect("seed temp mod_cases table");

    let schema = Schema::from_document(
        &json!({
            "schema_version": "v1",
            "sources": {
                "events": {
                    "physical": "mod_cases",
                    "fields": [
                        {"name": "id", "field_type": "int", "nullable": false, "physical": {"column": "id", "storage": "projection"}},
                        {"name": "int_a", "field_type": "int", "nullable": true, "physical": {"column": "int_a", "storage": "projection"}},
                        {"name": "int_b", "field_type": "int", "nullable": true, "physical": {"column": "int_b", "storage": "projection"}},
                        {"name": "flt_a", "field_type": "float", "nullable": true, "physical": {"column": "flt_a", "storage": "projection"}},
                        {"name": "flt_b", "field_type": "float", "nullable": true, "physical": {"column": "flt_b", "storage": "projection"}},
                        {"name": "dec_a", "field_type": "decimal", "nullable": true, "physical": {"column": "dec_a", "storage": "projection"}},
                        {"name": "dec_b", "field_type": "decimal", "nullable": true, "physical": {"column": "dec_b", "storage": "projection"}}
                    ]
                }
            }
        }),
        "events",
    )
    .expect("valid mod_cases schema");

    // 1. Main matrix: Int, Float, Decimal, mixed, negative, null, null % 0, and typeof()
    let query = r#"
        from events
        | project
            id,
            int_col = int_a % int_b,
            int_lit = int_a % 3,
            flt_col = flt_a % flt_b,
            flt_mixed = flt_a % 2,
            int_flt = int_a % 2.5,
            dec_col = dec_a % dec_b,
            dec_int = dec_a % 2,
            dec_flt = dec_a % 2.5,
            t_int = typeof(int_a % int_b),
            t_flt = typeof(flt_a % flt_b),
            t_dec = typeof(dec_a % dec_b)
        | sort id asc
    "#;
    let plan = lql::render_query_with_options(
        query,
        Target::PostgreSQL,
        &Value::Null,
        &Value::Null,
        schema.clone(),
        QueryPolicy::default(),
    )
    .expect("compile main mod_cases query");

    // Verify LQL output schema
    let expected_schema = [
        ("id", ValueType::Int),
        ("int_col", ValueType::Int),
        ("int_lit", ValueType::Int),
        ("flt_col", ValueType::Float),
        ("flt_mixed", ValueType::Float),
        ("int_flt", ValueType::Float),
        ("dec_col", ValueType::Decimal),
        ("dec_int", ValueType::Decimal),
        ("dec_flt", ValueType::Float),
        ("t_int", ValueType::String),
        ("t_flt", ValueType::String),
        ("t_dec", ValueType::String),
    ];
    assert_eq!(plan.output_schema.len(), expected_schema.len());
    for (col, (name, ty)) in plan.output_schema.iter().zip(expected_schema.iter()) {
        assert_eq!(col.name, *name);
        assert_eq!(
            col.field_type, *ty,
            "LQL output schema mismatch for column {name}"
        );
    }

    // Verify LQL bind parameters
    let expected_params = [
        (json!(3), ValueType::Int),
        (json!(2), ValueType::Int),
        (json!(2.5), ValueType::Float),
        (json!(2), ValueType::Int),
        (json!(2.5), ValueType::Float),
    ];
    assert_eq!(plan.parameters.len(), expected_params.len());
    for (param, (val, ty)) in plan.parameters.iter().zip(expected_params.iter()) {
        assert_eq!(param.value, *val);
        assert_eq!(param.logical_type, *ty);
    }

    let param_types: Vec<Type> = plan.parameters.iter().map(pg_param_type).collect();
    let stmt = client
        .prepare_typed(&plan.sql, &param_types)
        .unwrap_or_else(|e| panic!("PG prepare failed: {e}\nSQL: {}", plan.sql));

    // Verify actual PostgreSQL column wire types
    let expected_pg_types = [
        ("id", Type::INT8),
        ("int_col", Type::INT8),
        ("int_lit", Type::INT8),
        ("flt_col", Type::FLOAT8),
        ("flt_mixed", Type::FLOAT8),
        ("int_flt", Type::FLOAT8),
        ("dec_col", Type::NUMERIC),
        ("dec_int", Type::NUMERIC),
        ("dec_flt", Type::FLOAT8),
        ("t_int", Type::TEXT),
        ("t_flt", Type::TEXT),
        ("t_dec", Type::TEXT),
    ];
    assert_eq!(stmt.columns().len(), expected_pg_types.len());
    for (col, (name, pg_ty)) in stmt.columns().iter().zip(expected_pg_types.iter()) {
        assert_eq!(col.name(), *name);
        assert_eq!(
            col.type_(),
            pg_ty,
            "PostgreSQL column '{name}' returned wire type {:?}, expected {:?}\nSQL: {}",
            col.type_(),
            pg_ty,
            plan.sql
        );
    }

    let boxed_params: Vec<Box<dyn ToSql + Sync>> = plan
        .parameters
        .iter()
        .zip(param_types.iter())
        .map(|(p, ty)| bind_pg_param(p, ty))
        .collect();
    let param_refs: Vec<&(dyn ToSql + Sync)> = boxed_params.iter().map(|b| b.as_ref()).collect();
    let rows = client
        .query(&stmt, &param_refs)
        .unwrap_or_else(|e| panic!("PG execute failed: {e}\nSQL: {}", plan.sql));
    assert_eq!(rows.len(), 8);

    #[allow(clippy::type_complexity)]
    let expected_rows: [(
        i64,
        Option<i64>,
        Option<i64>,
        Option<f64>,
        Option<f64>,
        Option<f64>,
        Option<f64>,
        Option<f64>,
        Option<f64>,
    ); 8] = [
        (
            1,
            Some(1),
            Some(1),
            Some(1.5),
            Some(1.5),
            Some(0.0),
            Some(0.25),
            Some(0.75),
            Some(0.75),
        ),
        (
            2,
            Some(-1),
            Some(-1),
            Some(-1.5),
            Some(-1.5),
            Some(0.0),
            Some(-0.25),
            Some(-0.75),
            Some(-0.75),
        ),
        (
            3,
            Some(1),
            Some(1),
            Some(1.5),
            Some(1.5),
            Some(0.0),
            Some(0.25),
            Some(0.75),
            Some(0.75),
        ),
        (
            4,
            Some(-1),
            Some(-1),
            Some(-1.5),
            Some(-1.5),
            Some(0.0),
            Some(-0.25),
            Some(-0.75),
            Some(-0.75),
        ),
        (5, None, None, None, None, None, None, None, None),
        (
            6,
            None,
            Some(1),
            None,
            Some(1.5),
            Some(0.0),
            None,
            Some(0.75),
            Some(0.75),
        ),
        (7, None, None, None, None, None, None, None, None),
        (
            8,
            Some(0),
            Some(0),
            Some(0.0),
            Some(0.0),
            Some(2.0),
            Some(0.0),
            Some(1.0),
            Some(2.0),
        ),
    ];

    for (row, exp) in rows.iter().zip(expected_rows.iter()) {
        assert_eq!(row.get::<_, i64>(0), exp.0);
        assert_eq!(row.get::<_, Option<i64>>(1), exp.1);
        assert_eq!(row.get::<_, Option<i64>>(2), exp.2);
        assert_eq!(row.get::<_, Option<f64>>(3), exp.3);
        assert_eq!(row.get::<_, Option<f64>>(4), exp.4);
        assert_eq!(row.get::<_, Option<f64>>(5), exp.5);
        assert_eq!(row.get::<_, Option<DecVal>>(6).map(|d| d.0), exp.6);
        assert_eq!(row.get::<_, Option<DecVal>>(7).map(|d| d.0), exp.7);
        assert_eq!(row.get::<_, Option<f64>>(8), exp.8);
        assert_eq!(row.get::<_, String>(9), "int");
        assert_eq!(row.get::<_, String>(10), "float");
        assert_eq!(row.get::<_, String>(11), "decimal");
    }

    // 2. Nested expressions: filter predicate, extend, unary negation, literal %, and NULL % 0
    let nested_query = r#"
        from events
        | where (int_a % 3) = 1
        | extend neg_rem = -(int_a % 3)
        | extend flt_lit = 5.5 % 2.0
        | extend null_int = if(false, 10, null) % 0
        | extend null_flt = if(false, 5.5, null) % 0.0
        | project id, neg_rem, flt_lit, null_int, null_flt
        | sort id asc
    "#;
    let nested_plan = lql::render_query_with_options(
        nested_query,
        Target::PostgreSQL,
        &Value::Null,
        &Value::Null,
        schema.clone(),
        QueryPolicy::default(),
    )
    .expect("compile nested mod_cases query");
    assert_eq!(nested_plan.output_schema[0].field_type, ValueType::Int);
    assert_eq!(nested_plan.output_schema[1].field_type, ValueType::Int);
    assert_eq!(nested_plan.output_schema[2].field_type, ValueType::Float);
    assert_eq!(nested_plan.output_schema[3].field_type, ValueType::Int);
    assert_eq!(nested_plan.output_schema[4].field_type, ValueType::Float);

    let nested_param_types: Vec<Type> = nested_plan.parameters.iter().map(pg_param_type).collect();
    let nested_stmt = client
        .prepare_typed(&nested_plan.sql, &nested_param_types)
        .unwrap_or_else(|e| panic!("PG prepare nested failed: {e}\nSQL: {}", nested_plan.sql));
    assert_eq!(nested_stmt.columns()[0].type_(), &Type::INT8);
    assert_eq!(nested_stmt.columns()[1].type_(), &Type::INT8);
    assert_eq!(nested_stmt.columns()[2].type_(), &Type::FLOAT8);
    assert_eq!(nested_stmt.columns()[3].type_(), &Type::INT8);
    assert_eq!(nested_stmt.columns()[4].type_(), &Type::FLOAT8);

    let nested_boxed: Vec<Box<dyn ToSql + Sync>> = nested_plan
        .parameters
        .iter()
        .zip(nested_param_types.iter())
        .map(|(p, ty)| bind_pg_param(p, ty))
        .collect();
    let nested_refs: Vec<&(dyn ToSql + Sync)> = nested_boxed.iter().map(|b| b.as_ref()).collect();
    let nested_rows = client
        .query(&nested_stmt, &nested_refs)
        .unwrap_or_else(|e| panic!("PG execute nested failed: {e}\nSQL: {}", nested_plan.sql));
    assert_eq!(nested_rows.len(), 3); // ids 1, 3, 6 have int_a = 10 -> 10 % 3 = 1
    for (row, expected_id) in nested_rows.iter().zip([1i64, 3, 6]) {
        assert_eq!(row.get::<_, i64>(0), expected_id);
        assert_eq!(row.get::<_, Option<i64>>(1), Some(-1));
        assert_eq!(row.get::<_, Option<f64>>(2), Some(1.5));
        assert_eq!(row.get::<_, Option<i64>>(3), None);
        assert_eq!(row.get::<_, Option<f64>>(4), None);
    }

    // 3. Zero-divisor runtime errors (SQLSTATE 22012 division_by_zero) with preserved types
    for (label, lql_expr, expected_lql_ty, expected_pg_ty) in [
        ("int_zero_div", "int_a % 0", ValueType::Int, Type::INT8),
        (
            "flt_zero_div",
            "flt_a % 0.0",
            ValueType::Float,
            Type::FLOAT8,
        ),
        (
            "dec_zero_div",
            "dec_a % 0",
            ValueType::Decimal,
            Type::NUMERIC,
        ),
    ] {
        let zero_q = format!("from events | where id = 1 | project r = {lql_expr}");
        let zero_plan = lql::render_query_with_options(
            &zero_q,
            Target::PostgreSQL,
            &Value::Null,
            &Value::Null,
            schema.clone(),
            QueryPolicy::default(),
        )
        .unwrap_or_else(|e| panic!("[{label}] compile failed: {e}"));
        assert_eq!(zero_plan.output_schema[0].field_type, expected_lql_ty);

        let zero_param_types: Vec<Type> = zero_plan.parameters.iter().map(pg_param_type).collect();
        let zero_stmt = client
            .prepare_typed(&zero_plan.sql, &zero_param_types)
            .unwrap_or_else(|e| panic!("[{label}] prepare failed: {e}\nSQL: {}", zero_plan.sql));
        assert_eq!(
            zero_stmt.columns()[0].type_(),
            &expected_pg_ty,
            "[{label}] unexpected PG wire type"
        );

        let zero_boxed: Vec<Box<dyn ToSql + Sync>> = zero_plan
            .parameters
            .iter()
            .zip(zero_param_types.iter())
            .map(|(p, ty)| bind_pg_param(p, ty))
            .collect();
        let zero_refs: Vec<&(dyn ToSql + Sync)> = zero_boxed.iter().map(|b| b.as_ref()).collect();
        let err = client
            .query(&zero_stmt, &zero_refs)
            .expect_err(&format!("[{label}] expected division by zero error"));
        assert_eq!(
            err.code(),
            Some(&SqlState::DIVISION_BY_ZERO),
            "[{label}] expected SQLSTATE 22012, got {err:?}"
        );
    }

    // 4. Three-engine parity check for integer & floating remainder (values + typeof)
    let mut guard = shared_engines().lock().unwrap_or_else(|e| e.into_inner());
    let LiveEngines { duck, ch, pg } = &mut *guard;
    let parity_lql = r#"
        from events
        | where status_code != null
        | project
            event_id,
            int_rem = status_code % 7,
            neg_rem = -(status_code % 7),
            flt_rem = 5.5 % 2.0,
            t_int = typeof(status_code % 7),
            t_flt = typeof(5.5 % 2.0)
        | sort event_id asc
        | limit 10
    "#;
    let plan_duck = lql::render_query(parity_lql, Target::DuckDB).unwrap();
    let plan_ch = lql::render_query(parity_lql, Target::ClickHouse).unwrap();
    let plan_pg = lql::render_query(parity_lql, Target::PostgreSQL).unwrap();

    let res_duck = duck.execute(&plan_duck).unwrap();
    let res_ch = ch.execute(&plan_ch).unwrap();
    let res_pg = pg.execute(&plan_pg).unwrap();

    compare_results(
        "remainder_three_engine_parity_ch",
        parity_lql,
        true,
        1e-6,
        &res_duck,
        &res_ch,
    )
    .unwrap();
    compare_results(
        "remainder_three_engine_parity_pg",
        parity_lql,
        true,
        1e-6,
        &res_duck,
        &res_pg,
    )
    .unwrap();
}

/// Live DuckDB, PostgreSQL 16, and ClickHouse 24.8 verification for Finding 1:
/// - Explicit Loza-v1 schema preserves `collector` as `FieldType::Object` for
///   user queries (projection, nested-field access, and LQL103 rejection of
///   user `collector = "..."`).
/// - Synthetic trusted `scope` (`collector` + `environment`) is enforced
///   separately at scan time and matches both slug (`"tenant-a"`) and object
///   (`{"slug": ...}`, `{"id": ...}`, `{"name": ...}`) raw JSON representations
///   while excluding non-matching or malformed rows.
#[test]
fn live_three_engine_collector_object_semantics_and_scope_enforcement() {
    use duckdb::Connection;
    use lql::{QueryPolicy, Schema, Target, ValueType};
    use postgres::{Client, NoTls};
    use serde_json::{json, Value};

    let ch_url = std::env::var("LQL_TEST_CLICKHOUSE_URL")
        .unwrap_or_else(|_| "http://127.0.0.1:8123".to_string());
    let pg_url = std::env::var("LQL_TEST_POSTGRES_URL")
        .unwrap_or_else(|_| "postgres://lql:lql@127.0.0.1:5432/lql".to_string());

    let table = "lql_collector_scope_test";
    let rows: Vec<(&str, Value)> = vec![
        (
            "e1_slug_match",
            json!({"collector": "tenant-a", "environment": "prod", "service": "api"}),
        ),
        (
            "e2_obj_slug_match",
            json!({"collector": {"slug": "tenant-a", "region": "us-east"}, "environment": "prod", "service": "api"}),
        ),
        (
            "e3_obj_id_match",
            json!({"collector": {"id": "tenant-a", "name": "Tenant A"}, "environment": "prod", "service": "worker"}),
        ),
        (
            "e4_obj_name_match",
            json!({"collector": {"name": "tenant-a"}, "environment": "prod", "service": "edge"}),
        ),
        (
            "e5_other_slug",
            json!({"collector": "tenant-b", "environment": "prod", "service": "api"}),
        ),
        (
            "e6_other_obj_slug_precedence",
            json!({"collector": {"slug": "tenant-b", "name": "tenant-a"}, "environment": "prod", "service": "api"}),
        ),
        (
            "e7_wrong_env",
            json!({"collector": {"slug": "tenant-a"}, "environment": "staging", "service": "api"}),
        ),
        (
            "e8_numeric_collector",
            json!({"collector": 123, "environment": "prod", "service": "api"}),
        ),
        (
            "e9_null_collector",
            json!({"collector": null, "environment": "prod", "service": "api"}),
        ),
        (
            "e10_missing_collector",
            json!({"environment": "prod", "service": "api"}),
        ),
    ];

    let explicit_doc = json!({
        "schema_version": "v1",
        "source_revision": "https://github.com/Astraive/loza/spec/schemas/json/event.schema.json",
        "sources": {
            "events": {
                "physical": table,
                "fields": [
                    {"name": "event_id", "field_type": "string", "nullable": false, "structured": false, "physical": {"column": "event_id", "storage": "projection"}},
                    {"name": "collector", "field_type": "object", "nullable": true, "structured": true, "physical": {"column": "raw", "storage": "raw"}},
                    {"name": "collector.slug", "field_type": "string", "nullable": true, "structured": false, "physical": {"column": "raw", "storage": "raw"}},
                    {"name": "collector.id", "field_type": "string", "nullable": true, "structured": false, "physical": {"column": "raw", "storage": "raw"}},
                    {"name": "environment", "field_type": "string", "nullable": true, "structured": false, "physical": {"column": "raw", "storage": "raw"}}
                ]
            }
        }
    });
    let schema = Schema::from_document(&explicit_doc, "events").expect("valid explicit schema");

    // 1. Seed DuckDB
    let duck = Connection::open_in_memory().expect("open DuckDB");
    duck.execute_batch(&format!(
        "CREATE TABLE {table} (event_id VARCHAR NOT NULL, raw VARCHAR NOT NULL);"
    ))
    .expect("create DuckDB table");
    for (id, raw) in &rows {
        duck.execute(
            &format!("INSERT INTO {table} (event_id, raw) VALUES (?, ?)"),
            duckdb::params![*id, raw.to_string()],
        )
        .expect("insert DuckDB row");
    }

    // 2. Seed PostgreSQL
    let mut pg = Client::connect(&pg_url, NoTls).expect("connect PG");
    pg.batch_execute(&format!(
        "CREATE TEMP TABLE {table} (event_id TEXT NOT NULL, raw TEXT NOT NULL);"
    ))
    .expect("create PG temp table");
    for (id, raw) in &rows {
        let raw_str = raw.to_string();
        pg.execute(
            &format!("INSERT INTO {table} (event_id, raw) VALUES ($1, $2)"),
            &[id, &raw_str],
        )
        .expect("insert PG row");
    }

    // 3. Seed ClickHouse
    let http = reqwest::blocking::Client::new();
    let ch_exec = |sql: &str| {
        let resp = http
            .post(format!("{ch_url}/"))
            .body(sql.to_string())
            .send()
            .expect("ClickHouse HTTP request");
        assert!(
            resp.status().is_success(),
            "ClickHouse failed ({}): {}\nSQL: {sql}",
            resp.status(),
            resp.text().unwrap_or_default()
        );
    };
    ch_exec(&format!("DROP TABLE IF EXISTS {table}"));
    ch_exec(&format!(
        "CREATE TABLE {table} (event_id String, raw String) ENGINE = Memory"
    ));
    let mut insert_sql = format!("INSERT INTO {table} (event_id, raw) FORMAT JSONEachRow\n");
    for (id, raw) in &rows {
        insert_sql.push_str(&json!({"event_id": id, "raw": raw.to_string()}).to_string());
        insert_sql.push('\n');
    }
    ch_exec(&insert_sql);

    let scope = json!({"collector": "tenant-a", "environment": "prod"});
    let query = "from events | project event_id, collector, collector.slug, collector.id | sort event_id asc";
    let expected_ids = vec![
        "e1_slug_match".to_string(),
        "e2_obj_slug_match".to_string(),
        "e3_obj_id_match".to_string(),
        "e4_obj_name_match".to_string(),
    ];

    // Verify user query rejects `where collector = "tenant-a"` with LQL103
    for target in Target::ALL {
        let err = lql::render_query_with_options(
            r#"from events | where collector = "tenant-a""#,
            target,
            &Value::Null,
            &Value::Null,
            schema.clone(),
            QueryPolicy::default(),
        )
        .expect_err("user comparison on Object collector must fail");
        assert_eq!(err.diagnostics[0].code, "LQL103");
    }

    // Helper to check the 4 returned rows consistently across all 3 engines
    type CollectorRow = (String, Option<Value>, Option<String>, Option<String>);
    let assert_scoped_rows = |engine: &str, got: Vec<CollectorRow>| {
        let ids: Vec<String> = got.iter().map(|r| r.0.clone()).collect();
        assert_eq!(ids, expected_ids, "[{engine}] scoped row IDs mismatch");
        // e1_slug_match: raw collector is a string slug, so Object projection is NULL
        assert_eq!(
            got[0].1, None,
            "[{engine}] e1 collector object should be NULL for slug row"
        );
        assert_eq!(got[0].2, None, "[{engine}] e1 collector.slug");
        assert_eq!(got[0].3, None, "[{engine}] e1 collector.id");
        // e2_obj_slug_match: preserves full JSON object and nested collector.slug
        assert_eq!(
            got[1].1,
            Some(json!({"slug": "tenant-a", "region": "us-east"})),
            "[{engine}] e2 collector object"
        );
        assert_eq!(
            got[1].2.as_deref(),
            Some("tenant-a"),
            "[{engine}] e2 collector.slug"
        );
        assert_eq!(got[1].3, None, "[{engine}] e2 collector.id");
        // e3_obj_id_match: preserves full JSON object and nested collector.id
        assert_eq!(
            got[2].1,
            Some(json!({"id": "tenant-a", "name": "Tenant A"})),
            "[{engine}] e3 collector object"
        );
        assert_eq!(got[2].2, None, "[{engine}] e3 collector.slug");
        assert_eq!(
            got[2].3.as_deref(),
            Some("tenant-a"),
            "[{engine}] e3 collector.id"
        );
        // e4_obj_name_match: preserves full JSON object
        assert_eq!(
            got[3].1,
            Some(json!({"name": "tenant-a"})),
            "[{engine}] e4 collector object"
        );
        assert_eq!(got[3].2, None, "[{engine}] e4 collector.slug");
        assert_eq!(got[3].3, None, "[{engine}] e4 collector.id");
    };

    // Execute on DuckDB
    let duck_plan = lql::render_query_with_options(
        query,
        Target::DuckDB,
        &Value::Null,
        &scope,
        schema.clone(),
        QueryPolicy::default(),
    )
    .expect("compile DuckDB scoped query");
    assert_eq!(duck_plan.output_schema[1].field_type, ValueType::Object);
    assert_eq!(duck_plan.output_schema[2].field_type, ValueType::String);
    let mut stmt = duck.prepare(&duck_plan.sql).expect("prepare DuckDB");
    let duck_params: Vec<String> = duck_plan
        .parameters
        .iter()
        .map(|p| p.value.as_str().unwrap().to_string())
        .collect();
    let duck_param_refs: Vec<&dyn duckdb::ToSql> = duck_params
        .iter()
        .map(|s| s as &dyn duckdb::ToSql)
        .collect();
    let duck_rows = stmt
        .query_map(duck_param_refs.as_slice(), |row| {
            let id: String = row.get(0)?;
            let col_raw: Option<String> = row.get(1)?;
            let slug: Option<String> = row.get(2)?;
            let cid: Option<String> = row.get(3)?;
            Ok((
                id,
                col_raw.map(|s| serde_json::from_str::<Value>(&s).expect("valid DuckDB JSON")),
                slug,
                cid,
            ))
        })
        .expect("run DuckDB")
        .map(|r| r.unwrap())
        .collect::<Vec<_>>();
    assert_scoped_rows("DuckDB", duck_rows);

    // Execute on PostgreSQL 16
    let pg_plan = lql::render_query_with_options(
        query,
        Target::PostgreSQL,
        &Value::Null,
        &scope,
        schema.clone(),
        QueryPolicy::default(),
    )
    .expect("compile PG scoped query");
    assert_eq!(pg_plan.output_schema[1].field_type, ValueType::Object);
    let pg_params: Vec<String> = pg_plan
        .parameters
        .iter()
        .map(|p| p.value.as_str().unwrap().to_string())
        .collect();
    let pg_param_refs: Vec<&(dyn postgres::types::ToSql + Sync)> = pg_params
        .iter()
        .map(|s| s as &(dyn postgres::types::ToSql + Sync))
        .collect();
    let pg_rows = pg
        .query(&pg_plan.sql, &pg_param_refs)
        .unwrap_or_else(|e| panic!("PG query failed: {e}\nSQL: {}", pg_plan.sql))
        .into_iter()
        .map(|row| {
            let id: String = row.get(0);
            let col_obj: Option<Value> = row.get(1);
            let slug: Option<String> = row.get(2);
            let cid: Option<String> = row.get(3);
            (id, col_obj, slug, cid)
        })
        .collect::<Vec<_>>();
    assert_scoped_rows("PostgreSQL", pg_rows);

    // Execute on ClickHouse 24.8
    let ch_plan = lql::render_query_with_options(
        query,
        Target::ClickHouse,
        &Value::Null,
        &scope,
        schema,
        QueryPolicy::default(),
    )
    .expect("compile ClickHouse scoped query");
    assert_eq!(ch_plan.output_schema[1].field_type, ValueType::Object);
    let mut url = format!("{ch_url}/?default_format=JSONCompactEachRow");
    for (idx, param) in ch_plan.parameters.iter().enumerate() {
        url.push_str(&format!(
            "&param_p{idx}={}",
            urlencoding::encode(param.value.as_str().unwrap())
        ));
    }
    let resp = http
        .post(&url)
        .body(ch_plan.sql.clone())
        .send()
        .expect("ClickHouse query");
    assert!(
        resp.status().is_success(),
        "ClickHouse scoped query failed ({}): {}\nSQL: {}",
        resp.status(),
        resp.text().unwrap_or_default(),
        ch_plan.sql
    );
    let body = resp.text().unwrap();
    let ch_rows: Vec<CollectorRow> = body
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            let arr: Vec<Value> = serde_json::from_str(line).expect("ClickHouse JSONCompact row");
            let id = arr[0].as_str().unwrap().to_string();
            let col_obj = arr[1]
                .as_str()
                .map(|s| serde_json::from_str::<Value>(s).expect("valid CH JSON object"));
            let slug = arr[2].as_str().map(|s| s.to_string());
            let cid = arr[3].as_str().map(|s| s.to_string());
            (id, col_obj, slug, cid)
        })
        .collect();
    assert_scoped_rows("ClickHouse", ch_rows);

    ch_exec(&format!("DROP TABLE IF EXISTS {table}"));
}

/// Live ClickHouse 24.8 verification for Finding 2:
/// Tests GROUP BY alias collisions (including `extend bin = 5 | summarize count() by bin(timestamp, 5m)`,
/// shadowed aggregate argument `sum(bin)`, batched percentiles `p50`/`p95`, and renamed column alias
/// `extend service = "override" | summarize count() by service = level`) under BOTH
/// `prefer_column_name_to_alias=0` and `prefer_column_name_to_alias=1`, verifying exact parity
/// against live DuckDB and PostgreSQL 16 and zero duplicated bind parameters.
#[test]
fn live_clickhouse_group_by_alias_collision_under_both_prefer_settings() {
    use lql::Target;

    let mut guard = shared_engines().lock().unwrap_or_else(|e| e.into_inner());
    let LiveEngines { duck, ch, pg } = &mut *guard;

    let queries = [
        (
            "extend_bin_count",
            "from events | extend bin = 5 | summarize count() by bin(timestamp, 5m) | sort bin asc",
            1usize,
            true,
        ),
        (
            "extend_bin_literal_where_count",
            "from events | extend bin = 5 | where bin > 0 | summarize count() by bin(timestamp, 5m) | sort bin asc",
            3usize,
            false,
        ),
        (
            "extend_bin_expr_where_count",
            "from events | extend bin = duration_ms + 5 | where bin > 0 | summarize count() by bin(timestamp, 5m) | sort bin asc",
            3usize,
            true,
        ),
        (
            "extend_bin_sum_and_count",
            "from events | extend bin = duration_ms + 5 | summarize total = sum(bin), c = count() by bin(timestamp, 5m) | sort bin asc",
            2usize,
            true,
        ),
        (
            "extend_bin_batched_percentiles",
            "from events | extend bin = duration_ms + 5 | where bin > 0 | summarize p50(duration_ms), p95(duration_ms) by bin(timestamp, 5m) | sort bin asc",
            5usize,
            true,
        ),
        (
            "direct_columns_service_level",
            "from events | summarize count() by service, level | sort service asc, level asc",
            0usize,
            true,
        ),
    ];

    for (name, query, expected_params, check_pg) in queries {
        let plan_duck = lql::render_query(query, Target::DuckDB).unwrap();
        let plan_pg = lql::render_query(query, Target::PostgreSQL).unwrap();
        let plan_ch = lql::render_query(query, Target::ClickHouse).unwrap();

        assert_eq!(
            plan_ch.parameters.len(),
            expected_params,
            "[{name}] ClickHouse must not duplicate bind parameters: {:?}",
            plan_ch.parameters
        );

        let res_duck = duck
            .execute(&plan_duck)
            .unwrap_or_else(|e| panic!("[{name}] DuckDB failed: {e}"));
        if check_pg {
            let res_pg = pg
                .execute(&plan_pg)
                .unwrap_or_else(|e| panic!("[{name}] PostgreSQL failed: {e}"));
            compare_results(
                &format!("{name}_duck_vs_pg"),
                query,
                true,
                1e-6,
                &res_duck,
                &res_pg,
            )
            .unwrap();
        }

        let res_ch_0 = ch
            .execute_with_settings(&plan_ch, &[("prefer_column_name_to_alias", "0")])
            .unwrap_or_else(|e| {
                panic!("[{name}] ClickHouse failed under prefer_column_name_to_alias=0: {e}")
            });
        let res_ch_1 = ch
            .execute_with_settings(&plan_ch, &[("prefer_column_name_to_alias", "1")])
            .unwrap_or_else(|e| {
                panic!("[{name}] ClickHouse failed under prefer_column_name_to_alias=1: {e}")
            });

        compare_results(
            &format!("{name}_duck_vs_ch_prefer_0"),
            query,
            true,
            1e-6,
            &res_duck,
            &res_ch_0,
        )
        .unwrap();
        compare_results(
            &format!("{name}_duck_vs_ch_prefer_1"),
            query,
            true,
            1e-6,
            &res_duck,
            &res_ch_1,
        )
        .unwrap();
        compare_results(
            &format!("{name}_ch_prefer_0_vs_1"),
            query,
            true,
            1e-6,
            &res_ch_0,
            &res_ch_1,
        )
        .unwrap();
    }
}

/// Live 3-engine regression test for floating remainder (`%`) value parity across
/// DuckDB, ClickHouse, and PostgreSQL. Verifies that PostgreSQL preserves binary
/// IEEE-754 floating-point semantics (instead of rounding through `NUMERIC`) for
/// `0.3 % 0.1`, nearby ULP values, negative sign combinations, small magnitudes,
/// and large magnitudes, while preserving `FLOAT8` wire types and single-evaluation
/// bind parameters.
#[test]
fn live_three_engine_floating_remainder_value_parity() {
    use lql::{QueryPolicy, ValueType};
    use postgres::{types::Type, Client, NoTls};
    use serde_json::{json, Value};

    // 1. Live 3-engine literal expression parity on DuckDB, ClickHouse, and PostgreSQL.
    {
        let mut guard = shared_engines().lock().unwrap_or_else(|e| e.into_inner());
        let LiveEngines { duck, ch, pg } = &mut *guard;

        let lit_query = r#"
            from events
            | sort event_id asc
            | limit 1
            | project
                pos_03_01 = 0.3 % 0.1,
                neg_a_03_01 = -(0.3 % 0.1),
                pos_06_01 = 0.6 % 0.1,
                pos_07_01 = 0.7 % 0.1,
                pos_09_03 = 0.9 % 0.3,
                pos_12_01 = 1.2 % 0.1,
                pos_55_20 = 5.5 % 2.0,
                t_03_01 = typeof(0.3 % 0.1)
        "#;

        let plan_duck = lql::render_query(lit_query, Target::DuckDB).unwrap();
        let plan_ch = lql::render_query(lit_query, Target::ClickHouse).unwrap();
        let plan_pg = lql::render_query(lit_query, Target::PostgreSQL).unwrap();

        // Ensure PostgreSQL does not duplicate bind parameters for floating `%`.
        // (typeof() adds its own parameters on PG, so also check a pure-mod query.)
        let pure_mod_q = "from events | limit 1 | project r = 0.3 % 0.1";
        let pure_duck = lql::render_query(pure_mod_q, Target::DuckDB).unwrap();
        let pure_ch = lql::render_query(pure_mod_q, Target::ClickHouse).unwrap();
        let pure_pg = lql::render_query(pure_mod_q, Target::PostgreSQL).unwrap();
        assert_eq!(pure_duck.parameters.len(), pure_pg.parameters.len());
        assert_eq!(pure_ch.parameters.len(), pure_pg.parameters.len());

        let res_duck = duck.execute(&plan_duck).unwrap();
        let res_ch = ch.execute(&plan_ch).unwrap();
        let res_pg = pg.execute(&plan_pg).unwrap();

        compare_results(
            "float_mod_literals_duck_vs_ch",
            lit_query,
            true,
            1e-12,
            &res_duck,
            &res_ch,
        )
        .unwrap();
        compare_results(
            "float_mod_literals_duck_vs_pg",
            lit_query,
            true,
            1e-12,
            &res_duck,
            &res_pg,
        )
        .unwrap();
        compare_results(
            "float_mod_literals_ch_vs_pg",
            lit_query,
            true,
            1e-15,
            &res_ch,
            &res_pg,
        )
        .unwrap();

        // Confirm `0.3 % 0.1` is ~0.09999999999999998 (IEEE-754 binary64), not decimal 0.0.
        let pg_03_01 = match res_pg.rows[0][0] {
            CellValue::Float(v) => v,
            ref other => panic!("expected Float for 0.3 % 0.1, got {other:?}"),
        };
        assert!(
            (pg_03_01 - (0.3_f64 % 0.1_f64)).abs() < 1e-15,
            "expected binary64 0.3 % 0.1 ~= 0.09999999999999998, got {pg_03_01}"
        );
        let pg_neg_03_01 = match res_pg.rows[0][1] {
            CellValue::Float(v) => v,
            ref other => panic!("expected Float for -0.3 % 0.1, got {other:?}"),
        };
        assert!(
            (pg_neg_03_01 - (-0.3_f64 % 0.1_f64)).abs() < 1e-15,
            "expected binary64 -0.3 % 0.1 ~= -0.09999999999999998, got {pg_neg_03_01}"
        );
    }

    // 2. Column-backed IEEE-754 binary64 matrix (including ULP neighbors, negative,
    // small-magnitude, and large-magnitude cases) executed on live DuckDB, ClickHouse,
    // and PostgreSQL with wire-type verification on PostgreSQL.
    let next_down = |v: f64| f64::from_bits(v.to_bits() - 1);
    let next_up = |v: f64| f64::from_bits(v.to_bits() + 1);

    // (id, label, a, b, ch_matches_fmod)
    // PostgreSQL and DuckDB MUST match bit-for-bit (exact IEEE-754 fmod) across EVERY
    // case — including large-quotient cases where |a / b| >= 2^52 (e.g. 1e20 % 3.0 == 1.0,
    // -1e20 % 3.0 == -1.0, DBL_MAX % 3.0 == 2.0, 1e300 % 1e-300).
    // ClickHouse 24.8's native Float64 `%` (`modulo`) evaluates `a - trunc(a / b) * b` and
    // lacks `fmod`, so it only matches exact fmod where |a / b| < 2^52 (or where the exact
    // remainder happens to be 0.0, e.g. 1e300 % 3.0).
    let cases: Vec<(i64, &str, f64, f64, Option<f64>)> = vec![
        (1, "0.3 % 0.1", 0.3, 0.1, Some(1e-15)),
        (2, "nextdown(0.3) % 0.1", next_down(0.3), 0.1, Some(1e-15)),
        (3, "nextup(0.3) % 0.1", next_up(0.3), 0.1, Some(1e-15)),
        (4, "0.3 % nextdown(0.1)", 0.3, next_down(0.1), Some(1e-15)),
        (5, "0.3 % nextup(0.1)", 0.3, next_up(0.1), Some(1e-15)),
        (6, "-0.3 % 0.1", -0.3, 0.1, Some(1e-15)),
        (7, "0.3 % -0.1", 0.3, -0.1, Some(1e-15)),
        (8, "-0.3 % -0.1", -0.3, -0.1, Some(1e-15)),
        (9, "0.6 % 0.1", 0.6, 0.1, Some(1e-15)),
        (10, "0.7 % 0.1", 0.7, 0.1, Some(1e-15)),
        (11, "1.2 % 0.1", 1.2, 0.1, Some(1e-15)),
        (12, "1e6 % 0.3", 1e6, 0.3, Some(1e-9)),
        (13, "1e9 % 0.3", 1e9, 0.3, Some(1e-7)),
        (14, "1e12 % 3.0", 1e12, 3.0, Some(1e-12)),
        (15, "-1e12 % 3.0", -1e12, 3.0, Some(1e-12)),
        (16, "1e15 % 3.0", 1e15, 3.0, Some(1e-12)),
        (17, "1e300 % 3.0", 1e300, 3.0, Some(1e-12)),
        (18, "1e-10 % 3e-11", 1e-10, 3e-11, Some(1e-24)),
        // Large-quotient cases where |a / b| >= 2^52 (PG == DuckDB exact fmod;
        // ClickHouse 24.8 `modulo` loses precision due to `a - trunc(a / b) * b`):
        (19, "1e20 % 3.0", 1e20, 3.0, None),
        (20, "-1e20 % 3.0", -1e20, 3.0, None),
        (21, "DBL_MAX % 3.0", f64::MAX, 3.0, None),
        (22, "1e300 % 1e-300", 1e300, 1e-300, None),
        // Extreme binary64 boundary, subnormal, and large-divisor scaling cases:
        (
            23,
            "DBL_MAX % DBL_TRUE_MIN",
            f64::MAX,
            f64::from_bits(1),
            None,
        ),
        (24, "1e-320 % 3e-322", 1e-320, 3e-322, Some(1e-322)),
        (25, "DBL_MAX % 1.5e299", f64::MAX, 1.5e299, None),
        // Exact-zero and negative-zero sign-preservation cases:
        (26, "-4.0 % 2.0 (-0.0)", -4.0, 2.0, Some(1e-15)),
        (27, "-4.0 % -2.0 (-0.0)", -4.0, -2.0, Some(1e-15)),
        (28, "-0.0 % 2.0 (-0.0)", -0.0, 2.0, Some(1e-15)),
        (29, "-0.0 % -2.0 (-0.0)", -0.0, -2.0, Some(1e-15)),
        (30, "-1e20 % 2.0 (-0.0)", -1e20, 2.0, Some(1e-15)),
    ];

    let schema = Schema::from_document(
        &json!({
            "schema_version": "v1",
            "sources": {
                "events": {
                    "physical": "fmod_parity_cases",
                    "fields": [
                        {"name": "id", "field_type": "int", "nullable": false, "physical": {"column": "id", "storage": "projection"}},
                        {"name": "a", "field_type": "float", "nullable": false, "physical": {"column": "a", "storage": "projection"}},
                        {"name": "b", "field_type": "float", "nullable": false, "physical": {"column": "b", "storage": "projection"}}
                    ]
                }
            }
        }),
        "events",
    )
    .expect("valid fmod_parity_cases schema");

    let lql_query = "from events | project id, rem = a % b, t = typeof(a % b) | sort id asc";
    let plan_duck = lql::render_query_with_options(
        lql_query,
        Target::DuckDB,
        &Value::Null,
        &Value::Null,
        schema.clone(),
        QueryPolicy::default(),
    )
    .unwrap();
    let plan_ch = lql::render_query_with_options(
        lql_query,
        Target::ClickHouse,
        &Value::Null,
        &Value::Null,
        schema.clone(),
        QueryPolicy::default(),
    )
    .unwrap();
    let plan_pg = lql::render_query_with_options(
        lql_query,
        Target::PostgreSQL,
        &Value::Null,
        &Value::Null,
        schema,
        QueryPolicy::default(),
    )
    .unwrap();
    assert_eq!(plan_pg.output_schema[1].field_type, ValueType::Float);
    assert_eq!(plan_pg.parameters.len(), 0);

    // Seed & run on DuckDB
    let duck_conn = duckdb::Connection::open_in_memory().expect("open duckdb");
    duck_conn
        .execute_batch(
            "CREATE TABLE fmod_parity_cases (id BIGINT NOT NULL, a DOUBLE NOT NULL, b DOUBLE NOT NULL);",
        )
        .unwrap();
    for (id, _, a, b, _) in &cases {
        duck_conn
            .execute(
                "INSERT INTO fmod_parity_cases VALUES (?, ?, ?)",
                duckdb::params![id, a, b],
            )
            .unwrap();
    }
    let mut duck_stmt = duck_conn.prepare(&plan_duck.sql).unwrap();
    let duck_rows: Vec<(i64, f64, String)> = duck_stmt
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .unwrap()
        .map(|r| r.unwrap())
        .collect();

    // Seed & run on PostgreSQL (also checking FLOAT8 wire type)
    let pg_url = std::env::var("LQL_TEST_POSTGRES_URL")
        .unwrap_or_else(|_| "postgres://lql:lql@127.0.0.1:5432/lql".to_string());
    let mut pg_client = Client::connect(&pg_url, NoTls).expect("connect to live PostgreSQL");
    pg_client
        .batch_execute(
            "CREATE TEMP TABLE fmod_parity_cases (id BIGINT NOT NULL, a DOUBLE PRECISION NOT NULL, b DOUBLE PRECISION NOT NULL);",
        )
        .unwrap();
    for (id, _, a, b, _) in &cases {
        pg_client
            .execute(
                "INSERT INTO fmod_parity_cases VALUES ($1, $2, $3)",
                &[id, a, b],
            )
            .unwrap();
    }
    let pg_stmt = pg_client.prepare(&plan_pg.sql).unwrap();
    assert_eq!(pg_stmt.columns()[0].type_(), &Type::INT8);
    assert_eq!(pg_stmt.columns()[1].type_(), &Type::FLOAT8);
    assert_eq!(pg_stmt.columns()[2].type_(), &Type::TEXT);
    let pg_rows: Vec<(i64, f64, String)> = pg_client
        .query(&pg_stmt, &[])
        .unwrap()
        .into_iter()
        .map(|row| (row.get(0), row.get(1), row.get(2)))
        .collect();

    // Seed & run on ClickHouse
    let ch_url = std::env::var("LQL_TEST_CLICKHOUSE_URL")
        .unwrap_or_else(|_| "http://127.0.0.1:8123".to_string());
    let http = reqwest::blocking::Client::new();
    let ch_exec = |sql: &str| -> String {
        let resp = http
            .post(&ch_url)
            .body(sql.to_string())
            .send()
            .expect("send ClickHouse request");
        assert!(
            resp.status().is_success(),
            "ClickHouse query failed: {}\nSQL: {sql}",
            resp.text().unwrap_or_default()
        );
        resp.text().unwrap()
    };
    ch_exec("DROP TABLE IF EXISTS fmod_parity_cases");
    ch_exec("CREATE TABLE fmod_parity_cases (id Int64, a Float64, b Float64) ENGINE = Memory");
    let values_sql: Vec<String> = cases
        .iter()
        .map(|(id, _, a, b, _)| {
            format!(
                "({id}, reinterpretAsFloat64(CAST({} AS UInt64)), reinterpretAsFloat64(CAST({} AS UInt64)))",
                a.to_bits(),
                b.to_bits()
            )
        })
        .collect();
    ch_exec(&format!(
        "INSERT INTO fmod_parity_cases VALUES {}",
        values_sql.join(", ")
    ));
    let ch_body = ch_exec(&format!("{} FORMAT JSONEachRow", plan_ch.sql));
    let ch_rows: Vec<(i64, Option<f64>, String)> = ch_body
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|line| {
            let v: Value = serde_json::from_str(line).unwrap();
            let id = v["id"]
                .as_i64()
                .or_else(|| v["id"].as_str().and_then(|s| s.parse().ok()))
                .unwrap();
            let rem = v["rem"].as_f64();
            let t = v["t"].as_str().unwrap().to_string();
            (id, rem, t)
        })
        .collect();
    ch_exec("DROP TABLE IF EXISTS fmod_parity_cases");

    assert_eq!(duck_rows.len(), cases.len());
    assert_eq!(ch_rows.len(), cases.len());
    assert_eq!(pg_rows.len(), cases.len());

    for (((id, label, _, _, ch_tol), d), (c, p)) in cases
        .iter()
        .zip(duck_rows.iter())
        .zip(ch_rows.iter().zip(pg_rows.iter()))
    {
        assert_eq!(d.0, *id);
        assert_eq!(c.0, *id);
        assert_eq!(p.0, *id);
        assert_eq!(d.2, "float", "[{label}] DuckDB typeof");
        assert_eq!(c.2, "float", "[{label}] ClickHouse typeof");
        assert_eq!(p.2, "float", "[{label}] PostgreSQL typeof");

        // PostgreSQL MUST match DuckDB (exact IEEE-754 fmod) bit-for-bit across EVERY case,
        // including large-quotient inputs where |a / b| >= 2^52 and negative-zero sign bits.
        assert_eq!(p.1, d.1, "[{label}] PG ({:?}) != DuckDB ({:?})", p.1, d.1);
        assert_eq!(
            p.1.to_bits(),
            d.1.to_bits(),
            "[{label}] PG bits ({:#018x}) != DuckDB bits ({:#018x})",
            p.1.to_bits(),
            d.1.to_bits()
        );

        // ClickHouse 24.8 natively implements Float64 `%` (`modulo`) via `a - trunc(a / b) * b`
        // and has no `fmod`, so it matches DuckDB/PostgreSQL for |a / b| < 2^52 (and 1e300 % 3.0).
        if let Some(tol) = ch_tol {
            let c_val = c.1.unwrap_or_else(|| {
                panic!("[{label}] ClickHouse returned non-finite/null remainder")
            });
            assert!(
                (c_val - d.1).abs() <= *tol,
                "[{label}] CH ({:?}) diverged from DuckDB/PG ({:?}) by {:?} > tol {:?}",
                c_val,
                d.1,
                (c_val - d.1).abs(),
                tol
            );
        }
    }

    // Explicit sanity checks on the large-quotient cases that naive `x - trunc(x / y) * y` gets wrong:
    assert_eq!(pg_rows[18].1, 1.0, "1e20 % 3.0 must equal 1.0");
    assert_eq!(pg_rows[19].1, -1.0, "-1e20 % 3.0 must equal -1.0");
    assert_eq!(pg_rows[20].1, 2.0, "DBL_MAX % 3.0 must equal 2.0");

    // Verify nested floating remainder `(a % b) % 0.3` and single-evaluation parameter binding
    // work cleanly on live PostgreSQL and match DuckDB bit-for-bit.
    let nested_lql = "from events | where id = 19 | project rem = (a % b) % 0.3";
    let nested_schema = Schema::from_document(
        &json!({
            "schema_version": "v1",
            "sources": {
                "events": {
                    "physical": "fmod_parity_cases",
                    "fields": [
                        {"name": "id", "field_type": "int", "nullable": false, "physical": {"column": "id", "storage": "projection"}},
                        {"name": "a", "field_type": "float", "nullable": false, "physical": {"column": "a", "storage": "projection"}},
                        {"name": "b", "field_type": "float", "nullable": false, "physical": {"column": "b", "storage": "projection"}}
                    ]
                }
            }
        }),
        "events",
    )
    .unwrap();
    let nested_duck_plan = lql::render_query_with_options(
        nested_lql,
        Target::DuckDB,
        &Value::Null,
        &Value::Null,
        nested_schema.clone(),
        QueryPolicy::default(),
    )
    .unwrap();
    let nested_pg_plan = lql::render_query_with_options(
        nested_lql,
        Target::PostgreSQL,
        &Value::Null,
        &Value::Null,
        nested_schema,
        QueryPolicy::default(),
    )
    .unwrap();
    assert_eq!(nested_pg_plan.output_schema[0].field_type, ValueType::Float);
    assert_eq!(
        nested_pg_plan.parameters.len(),
        nested_duck_plan.parameters.len(),
        "nested floating remainder must bind each operand once (single evaluation)"
    );
    assert_eq!(nested_pg_plan.parameters.len(), 2);

    let nested_duck_params: Vec<Box<dyn duckdb::ToSql>> = nested_duck_plan
        .parameters
        .iter()
        .map(|p| -> Box<dyn duckdb::ToSql> {
            match p.logical_type {
                ValueType::Int => Box::new(p.value.as_i64().unwrap()),
                ValueType::Float => Box::new(p.value.as_f64().unwrap()),
                _ => Box::new(p.value.as_str().unwrap().to_string()),
            }
        })
        .collect();
    let nested_duck_refs: Vec<&dyn duckdb::ToSql> =
        nested_duck_params.iter().map(|b| b.as_ref()).collect();
    let nested_duck_rem: f64 = duck_conn
        .query_row(&nested_duck_plan.sql, nested_duck_refs.as_slice(), |row| {
            row.get(0)
        })
        .unwrap();
    let nested_pg_stmt = pg_client.prepare(&nested_pg_plan.sql).unwrap();
    assert_eq!(nested_pg_stmt.columns()[0].type_(), &Type::FLOAT8);
    let nested_pg_params: Vec<Box<dyn postgres::types::ToSql + Sync>> = nested_pg_plan
        .parameters
        .iter()
        .map(|p| -> Box<dyn postgres::types::ToSql + Sync> {
            match p.logical_type {
                ValueType::Int => Box::new(p.value.as_i64().unwrap()),
                ValueType::Float => Box::new(p.value.as_f64().unwrap()),
                _ => Box::new(p.value.as_str().unwrap().to_string()),
            }
        })
        .collect();
    let nested_pg_refs: Vec<&(dyn postgres::types::ToSql + Sync)> =
        nested_pg_params.iter().map(|b| b.as_ref()).collect();
    let nested_pg_row = pg_client
        .query_one(&nested_pg_stmt, &nested_pg_refs)
        .unwrap();
    let nested_pg_rem: f64 = nested_pg_row.get(0);
    assert_eq!(nested_pg_rem.to_bits(), nested_duck_rem.to_bits());
}

#[test]
fn live_duckdb_encrypted_raw_decrypt_and_json_valid_on_decrypted_payload() {
    use duckdb::Connection;
    use lql::{QueryPolicy, Schema, Target};
    use serde_json::{json, Value};

    let conn = Connection::open_in_memory().expect("open in-memory DuckDB");
    conn.execute_batch(
        r#"
        CREATE MACRO loza_decrypt_raw(v) AS
            CASE
                WHEN v IS NULL THEN NULL
                WHEN starts_with(v, 'enc:') THEN substr(v, 5)
                ELSE v
            END;
        CREATE TABLE encrypted_events (
            event_id VARCHAR NOT NULL,
            level VARCHAR NOT NULL,
            raw VARCHAR
        );
        "#,
    )
    .expect("create macro and table");

    let valid_payload = json!({
        "collector": {"slug": "acme"},
        "message": "secret order placed",
        "delivery_attempts": 7,
        "error": {"code": "E_PAY", "retriable": true},
        "attrs": {"region": "us-east"}
    })
    .to_string();

    conn.execute(
        "INSERT INTO encrypted_events (event_id, level, raw) VALUES (?, ?, ?)",
        duckdb::params!["evt-valid", "error", format!("enc:{valid_payload}")],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO encrypted_events (event_id, level, raw) VALUES (?, ?, ?)",
        duckdb::params!["evt-malformed", "error", "enc:{not-valid-json"],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO encrypted_events (event_id, level, raw) VALUES (?, ?, ?)",
        duckdb::params!["evt-empty", "error", "enc:"],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO encrypted_events (event_id, level, raw) VALUES (?, ?, ?)",
        duckdb::params!["evt-null", "error", Option::<String>::None],
    )
    .unwrap();

    let schema_doc = json!({
        "schema_version": "v1",
        "sources": {
            "events": {
                "physical": "encrypted_events",
                "raw_decrypt_function": "loza_decrypt_raw",
                "fields": [
                    {"name": "event_id", "field_type": "string", "nullable": false, "physical": {"column": "event_id", "storage": "projection"}},
                    {"name": "level", "field_type": "string", "nullable": false, "physical": {"column": "level", "storage": "projection"}},
                    {"name": "collector", "field_type": "object", "nullable": true, "structured": true, "physical": {"column": "raw", "storage": "raw"}},
                    {"name": "message", "field_type": "string", "nullable": true, "physical": {"column": "raw", "storage": "raw"}},
                    {"name": "delivery_attempts", "field_type": "int", "nullable": true, "physical": {"column": "raw", "storage": "raw"}},
                    {"name": "error.code", "field_type": "string", "nullable": true, "physical": {"column": "raw", "storage": "raw"}},
                    {"name": "error.retriable", "field_type": "bool", "nullable": true, "physical": {"column": "raw", "storage": "raw"}},
                    {"name": "attrs", "field_type": "object", "nullable": true, "structured": true, "physical": {"column": "raw", "storage": "raw"}}
                ]
            }
        }
    });
    let schema = Schema::from_document(&schema_doc, "events").expect("valid schema");

    // 1. Unscoped query over encrypted, malformed, empty, and NULL raw rows.
    let plan = lql::render_query_with_options(
        r#"from events | where level = "error" | sort event_id asc | project event_id, message, delivery_attempts, error.code, error.retriable, attrs.region"#,
        Target::DuckDB,
        &Value::Null,
        &Value::Null,
        schema.clone(),
        QueryPolicy::default(),
    )
    .expect("compile DuckDB encrypted raw query");

    assert_eq!(
        plan.sql.matches("loza_decrypt_raw(").count(),
        1,
        "{}",
        plan.sql
    );
    assert_eq!(plan.sql.matches("json_valid(").count(), 1, "{}", plan.sql);
    assert!(
        !plan
            .sql
            .contains("json_valid(\"encrypted_events\".\"raw\")"),
        "json_valid must not run on ciphertext: {}",
        plan.sql
    );

    type EncryptedRow = (
        String,
        Option<String>,
        Option<i64>,
        Option<String>,
        Option<bool>,
        Option<String>,
    );
    let mut stmt = conn.prepare(&plan.sql).expect("prepare DuckDB SQL");
    let rows: Vec<EncryptedRow> = stmt
        .query_map(duckdb::params!["error"], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
            ))
        })
        .expect("execute DuckDB SQL")
        .map(|r| r.expect("read row"))
        .collect();

    assert_eq!(
        rows,
        vec![
            ("evt-empty".to_string(), None, None, None, None, None),
            ("evt-malformed".to_string(), None, None, None, None, None),
            ("evt-null".to_string(), None, None, None, None, None),
            (
                "evt-valid".to_string(),
                Some("secret order placed".to_string()),
                Some(7),
                Some("E_PAY".to_string()),
                Some(true),
                Some("us-east".to_string()),
            ),
        ]
    );

    // 2. Scoped query with raw collector object on encrypted rows.
    let scoped = lql::render_query_with_options(
        r#"from events | project event_id, message"#,
        Target::DuckDB,
        &Value::Null,
        &json!({"collector": "acme"}),
        schema,
        QueryPolicy::default(),
    )
    .expect("compile scoped DuckDB encrypted raw query");

    assert_eq!(
        scoped.sql.matches("loza_decrypt_raw(").count(),
        1,
        "{}",
        scoped.sql
    );
    assert_eq!(
        scoped.sql.matches("json_valid(").count(),
        1,
        "{}",
        scoped.sql
    );

    let mut scoped_stmt = conn
        .prepare(&scoped.sql)
        .expect("prepare scoped DuckDB SQL");
    let scoped_rows: Vec<(String, Option<String>)> = scoped_stmt
        .query_map(duckdb::params!["acme"], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .expect("execute scoped DuckDB SQL")
        .map(|r| r.expect("read scoped row"))
        .collect();
    assert_eq!(
        scoped_rows,
        vec![(
            "evt-valid".to_string(),
            Some("secret order placed".to_string())
        )]
    );
}

#[test]
fn live_three_engine_hoisted_raw_scan_preserves_projected_predicate_pushdown() {
    let mut guard = shared_engines().lock().unwrap_or_else(|e| e.into_inner());
    let LiveEngines { duck, ch, pg } = &mut *guard;

    let unprojected = r#"from events | where level = "error" | sort timestamp desc | limit 50"#;
    let projected_raw = r#"from events | where level = "error" | sort timestamp desc | limit 50 | project event_id, timestamp, level, message, delivery_attempts, error.code, error.retriable, deployment.environment"#;

    // Verify 3-engine execution parity over hoisted projected + typed raw columns.
    let duck_proj = lql::render_query(projected_raw, Target::DuckDB).unwrap();
    let pg_proj = lql::render_query(projected_raw, Target::PostgreSQL).unwrap();
    let ch_proj = lql::render_query(projected_raw, Target::ClickHouse).unwrap();
    let res_duck = duck.execute(&duck_proj).expect("DuckDB execute");
    let res_pg = pg.execute(&pg_proj).expect("PostgreSQL execute");
    let res_ch = ch.execute(&ch_proj).expect("ClickHouse execute");
    compare_results(
        "hoisted_projected_raw",
        projected_raw,
        false,
        1e-6,
        &res_duck,
        &res_pg,
    )
    .expect("DuckDB vs PostgreSQL parity");
    compare_results(
        "hoisted_projected_raw",
        projected_raw,
        false,
        1e-6,
        &res_duck,
        &res_ch,
    )
    .expect("DuckDB vs ClickHouse parity");

    // Verify projected column predicate pushdown in EXPLAIN plans for the full unprojected query.
    let duck_plan = lql::render_query(unprojected, Target::DuckDB).unwrap();
    let pg_plan = lql::render_query(unprojected, Target::PostgreSQL).unwrap();
    let ch_plan = lql::render_query(unprojected, Target::ClickHouse).unwrap();

    let duck_explain = duck.explain(&duck_plan).expect("DuckDB explain");
    assert!(
        duck_explain.contains("level") && duck_explain.contains("SEQ_SCAN"),
        "expected DuckDB plan to scan events with level filter pushdown:\n{duck_explain}"
    );

    let pg_explain = pg.explain(&pg_plan).expect("PostgreSQL explain");
    assert!(
        pg_explain.contains("Filter:") && pg_explain.contains("level"),
        "expected PostgreSQL plan to push level filter down to base scan:\n{pg_explain}"
    );

    let ch_explain = ch.explain(&ch_plan).expect("ClickHouse explain");
    assert!(
        (ch_explain.contains("WHERE") || ch_explain.contains("Filter"))
            && ch_explain.contains("ReadFromMergeTree"),
        "expected ClickHouse plan to include WHERE over ReadFromMergeTree:\n{ch_explain}"
    );
}
