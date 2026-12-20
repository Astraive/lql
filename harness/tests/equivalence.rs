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
