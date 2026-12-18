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

/// Guard to ensure test sentinel tables in the default/public namespace are always cleaned up.
struct PgSentinelCleanup {
    url: String,
}

impl Drop for PgSentinelCleanup {
    fn drop(&mut self) {
        if let Ok(mut client) = postgres::Client::connect(&self.url, postgres::NoTls) {
            let _ = client.batch_execute("DROP TABLE IF EXISTS public.loza_events;");
        }
    }
}

/// Verify that `PostgresEngine` operates in an isolated harness-owned schema,
/// never drops or modifies a pre-existing `public.loza_events` table, and drops
/// its own isolated schema on teardown.
#[test]
fn postgres_harness_isolates_schema_and_retains_existing_loza_events_table() {
    let url = std::env::var("LQL_TEST_POSTGRES_URL")
        .unwrap_or_else(|_| "postgres://lql:lql@127.0.0.1:5432/lql".to_string());
    let mut admin = postgres::Client::connect(&url, postgres::NoTls)
        .expect("connect direct PostgreSQL admin client");
    let _cleanup = PgSentinelCleanup { url: url.clone() };

    admin
        .batch_execute(
            "DROP TABLE IF EXISTS public.loza_events;
             CREATE TABLE public.loza_events (
                 sentinel_key TEXT NOT NULL,
                 sentinel_val TEXT NOT NULL
             );
             INSERT INTO public.loza_events (sentinel_key, sentinel_val)
             VALUES ('retain-check', 'must-survive-harness');",
        )
        .expect("seed sentinel public.loza_events table");

    let events = generate_wide_events(12, EQUIV_SEED);
    let schema_name: String;
    {
        let mut pg = PostgresEngine::connect(&url).expect("connect isolated PostgresEngine");
        schema_name = pg.schema_name().to_string();
        assert_ne!(schema_name, "public");
        assert!(
            schema_name.starts_with("lql_harness_"),
            "unexpected harness schema name: {schema_name}"
        );

        pg.reset_and_load(&events)
            .expect("reset_and_load into isolated PostgreSQL schema");
        let plan = lql::render_query(
            r#"from events | summarize cnt = count()"#,
            Target::PostgreSQL,
        )
        .expect("compile count query");
        let res = pg
            .execute(&plan)
            .expect("execute query against isolated PostgreSQL schema");
        assert_eq!(res.rows.len(), 1);
        assert!(
            matches!(res.rows[0].as_slice(), [CellValue::Int(12)]),
            "expected [[Int(12)]], got {:?}",
            res.rows
        );

        // Pre-existing public.loza_events must still exist and hold the sentinel row.
        let row = admin
            .query_one(
                "SELECT sentinel_key, sentinel_val FROM public.loza_events",
                &[],
            )
            .expect("existing public.loza_events must be retained while harness runs");
        assert_eq!(row.get::<_, String>(0), "retain-check");
        assert_eq!(row.get::<_, String>(1), "must-survive-harness");
    }

    // After PostgresEngine is dropped, its isolated schema should be cleaned up...
    let schema_count: i64 = admin
        .query_one(
            "SELECT COUNT(*)::BIGINT FROM information_schema.schemata WHERE schema_name = $1",
            &[&schema_name],
        )
        .expect("query information_schema.schemata")
        .get(0);
    assert_eq!(
        schema_count, 0,
        "isolated schema '{schema_name}' should be dropped on PostgresEngine teardown"
    );

    // ...while public.loza_events remains intact.
    let row = admin
        .query_one(
            "SELECT sentinel_key, sentinel_val FROM public.loza_events",
            &[],
        )
        .expect("existing public.loza_events must remain after harness drop");
    assert_eq!(row.get::<_, String>(0), "retain-check");
    assert_eq!(row.get::<_, String>(1), "must-survive-harness");
}

struct ChSentinelCleanup {
    base_url: String,
    client: reqwest::blocking::Client,
}

impl Drop for ChSentinelCleanup {
    fn drop(&mut self) {
        let _ = self
            .client
            .post(format!("{}/", self.base_url))
            .body("DROP TABLE IF EXISTS default.loza_events SYNC")
            .send();
    }
}

/// Verify that `ClickHouseEngine` operates in an isolated harness-owned database,
/// never drops or modifies a pre-existing `default.loza_events` table, and drops
/// its own isolated database on teardown.
#[test]
fn clickhouse_harness_isolates_database_and_retains_existing_loza_events_table() {
    let base_url = std::env::var("LQL_TEST_CLICKHOUSE_URL")
        .unwrap_or_else(|_| "http://127.0.0.1:8123".to_string())
        .trim_end_matches('/')
        .to_string();
    let http = reqwest::blocking::Client::new();
    let _cleanup = ChSentinelCleanup {
        base_url: base_url.clone(),
        client: http.clone(),
    };

    let ch_post = |sql: &str| -> String {
        let resp = http
            .post(format!("{base_url}/"))
            .body(sql.to_string())
            .send()
            .expect("send ClickHouse admin HTTP request");
        let status = resp.status();
        let body = resp.text().unwrap_or_default();
        assert!(
            status.is_success(),
            "ClickHouse admin SQL failed ({status}): {body}\nSQL: {sql}"
        );
        body
    };

    ch_post("DROP TABLE IF EXISTS default.loza_events SYNC");
    ch_post(
        "CREATE TABLE default.loza_events (
            sentinel_key String,
            sentinel_val String
        ) ENGINE = MergeTree()
        ORDER BY sentinel_key",
    );
    ch_post(
        "INSERT INTO default.loza_events (sentinel_key, sentinel_val)
         VALUES ('retain-check', 'must-survive-harness')",
    );

    let events = generate_wide_events(12, EQUIV_SEED);
    let db_name: String;
    {
        let mut ch =
            ClickHouseEngine::connect(&base_url).expect("connect isolated ClickHouseEngine");
        db_name = ch.database_name().to_string();
        assert_ne!(db_name, "default");
        assert!(
            db_name.starts_with("lql_harness_"),
            "unexpected harness database name: {db_name}"
        );

        ch.reset_and_load(&events)
            .expect("reset_and_load into isolated ClickHouse database");
        let plan = lql::render_query(
            r#"from events | summarize cnt = count()"#,
            Target::ClickHouse,
        )
        .expect("compile count query");
        let res = ch
            .execute(&plan)
            .expect("execute query against isolated ClickHouse database");
        assert_eq!(res.rows.len(), 1);
        assert!(
            matches!(res.rows[0].as_slice(), [CellValue::Int(12)]),
            "expected [[Int(12)]], got {:?}",
            res.rows
        );

        // Pre-existing default.loza_events must still exist and hold the sentinel row.
        let sentinel = ch_post(
            "SELECT sentinel_key, sentinel_val FROM default.loza_events FORMAT TabSeparated",
        );
        assert_eq!(
            sentinel.trim(),
            "retain-check\tmust-survive-harness",
            "existing default.loza_events must be retained while harness runs"
        );
    }

    // After ClickHouseEngine is dropped, its isolated database should be cleaned up...
    let db_exists = ch_post(&format!(
        "SELECT count() FROM system.databases WHERE name = '{db_name}'"
    ));
    assert_eq!(
        db_exists.trim(),
        "0",
        "isolated database '{db_name}' should be dropped on ClickHouseEngine teardown"
    );

    // ...while default.loza_events remains intact.
    let sentinel =
        ch_post("SELECT sentinel_key, sentinel_val FROM default.loza_events FORMAT TabSeparated");
    assert_eq!(
        sentinel.trim(),
        "retain-check\tmust-survive-harness",
        "existing default.loza_events must remain after harness drop"
    );
}
