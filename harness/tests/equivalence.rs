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
    let make_event = |id: &str, mut raw_val: serde_json::Value| {
        if let Some(obj) = raw_val.as_object_mut() {
            obj.insert("event_id".to_string(), json!(id));
        }
        WideEvent {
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
        }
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
