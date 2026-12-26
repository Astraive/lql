//! Cross-entry-point policy and schema consistency checks.
//!
//! The WASM `compile_to_*` bindings and the legacy wrappers share the same
//! `compile_compat` helper as the native calls below, so exercising the native
//! wrappers exercises the exact path WASM uses. RPC is driven through the real
//! stdio protocol handler.

use lql::protocol::serve_stdio;
use lql::{
    compile_to_clickhouse, compile_to_duckdb, compile_to_postgres, render_query_with_options,
    validate_query_with_options, QueryPolicy, Schema, Target,
};
use serde_json::{json, Value};
use std::io::Cursor;

fn rpc_compile(query: &str, target: &str, policy: Option<Value>) -> Value {
    let mut params = json!({"query": query, "target": target});
    if let Some(policy) = policy {
        params["policy"] = policy;
    }
    let input = format!(
        "{}\n",
        json!({
            "id": 1,
            "method": "compile",
            "protocol_version": 1,
            "language_version": "0.1",
            "params": params,
        })
    );
    let mut output = Vec::new();
    serve_stdio(Cursor::new(input), &mut output).unwrap();
    serde_json::from_slice(&output).unwrap()
}

fn rpc_accepted(response: &Value) -> bool {
    response
        .get("result")
        .map(|r| r.is_object())
        .unwrap_or(false)
}

fn compat_accepted(result: Result<String, lql::LqlError>) -> bool {
    result.is_ok()
}

#[test]
fn schema_defaults_are_identical_across_targets() {
    let duckdb = Schema::default_for(Target::DuckDB);
    let clickhouse = Schema::default_for(Target::ClickHouse);
    let postgres = Schema::default_for(Target::PostgreSQL);

    let mut duckdb_fields = duckdb.field_names();
    duckdb_fields.sort_unstable();
    let mut clickhouse_fields = clickhouse.field_names();
    clickhouse_fields.sort_unstable();
    let mut postgres_fields = postgres.field_names();
    postgres_fields.sort_unstable();

    assert_eq!(duckdb_fields, clickhouse_fields);
    assert_eq!(duckdb_fields, postgres_fields);
    // The canonical default is the revisioned LOZA schema, not the legacy
    // hand-written `duckdb_default` field set.
    let loza = Schema::loza_v1(Target::DuckDB);
    let mut loza_fields = loza.field_names();
    loza_fields.sort_unstable();
    assert_eq!(duckdb_fields, loza_fields);
}

#[test]
fn wasm_and_rpc_reject_legacy_only_field() {
    // `host` exists only in the legacy `duckdb_default()` schema. Both the
    // WASM/legacy wrapper and RPC must now use the canonical schema and reject.
    let query = r#"from events | where host = "prod""#;

    assert!(
        !compat_accepted(compile_to_duckdb(query)),
        "WASM/legacy DuckDB"
    );
    assert!(
        !compat_accepted(compile_to_clickhouse(query)),
        "WASM/legacy ClickHouse"
    );
    assert!(
        !compat_accepted(compile_to_postgres(query)),
        "WASM/legacy PostgreSQL"
    );

    // `render_query` is the exact function the CLI `compile` command calls.
    assert!(
        lql::render_query(query, Target::DuckDB).is_err(),
        "CLI DuckDB"
    );
    assert!(
        lql::render_query(query, Target::ClickHouse).is_err(),
        "CLI ClickHouse"
    );
    assert!(
        lql::render_query(query, Target::PostgreSQL).is_err(),
        "CLI PostgreSQL"
    );

    for target in ["duckdb", "clickhouse", "postgres"] {
        let response = rpc_compile(query, target, None);
        assert!(!rpc_accepted(&response), "RPC target {target} must reject");
        assert_eq!(response["error"]["code"], "compile_failed");
    }
}

#[test]
fn wasm_and_rpc_accept_canonical_only_field() {
    // `delivery_attempts` exists only in the revisioned LOZA schema. Before the
    // fix the WASM/legacy wrapper rejected it while RPC accepted it.
    let query = "from events | project delivery_attempts";

    assert!(
        compat_accepted(compile_to_duckdb(query)),
        "WASM/legacy DuckDB"
    );
    assert!(
        compat_accepted(compile_to_clickhouse(query)),
        "WASM/legacy ClickHouse"
    );
    assert!(
        compat_accepted(compile_to_postgres(query)),
        "WASM/legacy PostgreSQL"
    );

    // `render_query` is the exact function the CLI `compile` command calls.
    assert!(
        lql::render_query(query, Target::DuckDB).is_ok(),
        "CLI DuckDB"
    );
    assert!(
        lql::render_query(query, Target::ClickHouse).is_ok(),
        "CLI ClickHouse"
    );
    assert!(
        lql::render_query(query, Target::PostgreSQL).is_ok(),
        "CLI PostgreSQL"
    );

    for target in ["duckdb", "clickhouse", "postgres"] {
        let response = rpc_compile(query, target, None);
        assert!(rpc_accepted(&response), "RPC target {target} must accept");
    }
}

#[test]
fn policy_violation_is_rejected_by_every_analysis_entry_point() {
    let query = "from events | project message";
    let policy = QueryPolicy::from_value(&json!({
        "allowed_sources": ["events"],
        "sensitive_fields": ["message"],
    }))
    .expect("valid policy");

    // Direct typed path used by the compatibility/WASM wrapper.
    let direct = render_query_with_options(
        query,
        Target::DuckDB,
        &Value::Null,
        &Value::Null,
        Schema::default_for(Target::DuckDB),
        policy.clone(),
    );
    assert!(direct.is_err());
    assert!(direct.unwrap_err().to_string().contains("sensitive"));

    // Dry-run validation path used by WASM `validate`.
    let dry_run = validate_query_with_options(
        query,
        Target::DuckDB,
        &Value::Null,
        &Value::Null,
        Schema::default_for(Target::DuckDB),
        policy.clone(),
    );
    assert!(dry_run.is_err());
    assert!(dry_run.unwrap_err().to_string().contains("sensitive"));

    // RPC compile path.
    let response = rpc_compile(
        query,
        "duckdb",
        Some(json!({"sensitive_fields": ["message"]})),
    );
    assert!(!rpc_accepted(&response));
    assert_eq!(response["error"]["code"], "compile_failed");
    assert!(response["error"]["diagnostics"][0]["message"]
        .as_str()
        .unwrap()
        .contains("sensitive"));
}

#[test]
fn parameter_limit_is_enforced_on_shared_render_path() {
    let policy = QueryPolicy::from_value(&json!({
        "max_parameters": 1,
    }))
    .expect("valid policy");
    let result = render_query_with_options(
        "from events | where event_id = $a or service = $b",
        Target::DuckDB,
        &json!({
            "a": {"type": "string", "value": "e1"},
            "b": {"type": "string", "value": "api"},
        }),
        &Value::Null,
        Schema::default_for(Target::DuckDB),
        policy,
    );
    assert!(result.is_err());
    assert!(result
        .unwrap_err()
        .to_string()
        .contains("parameter count exceeds policy limit"));
}

fn rpc_compile_with_schema(
    query: &str,
    target: &str,
    policy: Option<Value>,
    schema: Option<Value>,
    scope: Option<Value>,
) -> Value {
    let mut params = json!({"query": query, "target": target});
    if let Some(policy) = policy {
        params["policy"] = policy;
    }
    if let Some(schema) = schema {
        params["schema"] = schema;
    }
    if let Some(scope) = scope {
        params["scope"] = scope;
    }
    let input = format!(
        "{}\n",
        json!({
            "id": 1,
            "method": "compile",
            "protocol_version": 1,
            "language_version": "0.1",
            "params": params,
        })
    );
    let mut output = Vec::new();
    serve_stdio(Cursor::new(input), &mut output).unwrap();
    serde_json::from_slice(&output).unwrap()
}

fn schema_doc_with_private(private_fields: &[&str]) -> Value {
    let mut document: Value =
        serde_json::from_str(include_str!("../schemas/loza-v1.json")).expect("bundled schema");
    for field in document["sources"]["events"]["fields"]
        .as_array_mut()
        .expect("events fields")
    {
        if let Some(name) = field.get("name").and_then(Value::as_str) {
            if private_fields.contains(&name) {
                field["sensitivity"] = json!("private");
            }
        }
    }
    document
}

#[test]
fn unified_field_policy_and_scan_pruning_match_across_entry_points_and_targets() {
    let schema_doc = schema_doc_with_private(&["user.email"]);

    for (target, rpc_target) in [
        (Target::DuckDB, "duckdb"),
        (Target::ClickHouse, "clickhouse"),
        (Target::PostgreSQL, "postgres"),
    ] {
        let mut schema = Schema::from_document(&schema_doc, "events").expect("schema");
        if matches!(target, Target::ClickHouse) {
            schema.table = "loza_events".to_string();
        }

        // Explicit references to schema-private child, its parent, raw, and wildcard fail consistently.
        for (query, expected_code) in [
            ("from events | project user.email", "LQL120"),
            ("from events | project user", "LQL120"),
            ("from events | project raw", "LQL120"),
            ("from events | project *", "LQL123"),
        ] {
            let direct = render_query_with_options(
                query,
                target,
                &Value::Null,
                &Value::Null,
                schema.clone(),
                QueryPolicy::default(),
            )
            .expect_err("direct render must reject");
            assert_eq!(
                direct.diagnostics[0].code, expected_code,
                "{target:?} {query}"
            );

            let dry_run = validate_query_with_options(
                query,
                target,
                &Value::Null,
                &Value::Null,
                schema.clone(),
                QueryPolicy::default(),
            )
            .expect_err("dry run must reject");
            assert_eq!(
                dry_run.diagnostics[0].code, expected_code,
                "{target:?} {query}"
            );

            let pipeline = lql::parse(query).expect("parse");
            let validated = lql::validate::validate_for_target(
                &pipeline,
                target,
                QueryPolicy::default(),
                schema.clone(),
            )
            .expect_err("validate_for_target must reject");
            assert_eq!(
                validated.diagnostics[0].code, expected_code,
                "{target:?} {query}"
            );

            let compat = lql::compile_with_policy(
                query,
                target,
                &Value::Null,
                &Value::Null,
                schema.clone(),
                QueryPolicy::default(),
            );
            assert!(compat.is_err(), "{target:?} {query}");

            let rpc =
                rpc_compile_with_schema(query, rpc_target, None, Some(schema_doc.clone()), None);
            assert!(!rpc_accepted(&rpc), "{target:?} {query}: {rpc}");
            assert_eq!(rpc["error"]["diagnostics"][0]["code"], expected_code);
        }

        // Unprojected query under schema sensitivity prunes user, user.email, and raw consistently.
        let direct_plan = render_query_with_options(
            "from events | limit 5",
            target,
            &Value::Null,
            &Value::Null,
            schema.clone(),
            QueryPolicy::default(),
        )
        .expect("direct unprojected query must succeed");
        let rpc_resp = rpc_compile_with_schema(
            "from events | limit 5",
            rpc_target,
            None,
            Some(schema_doc.clone()),
            None,
        );
        assert!(rpc_accepted(&rpc_resp), "{target:?}: {rpc_resp}");
        let rpc_columns: Vec<&str> = rpc_resp["result"]["plan"]["output_schema"]
            .as_array()
            .expect("output_schema array")
            .iter()
            .map(|c| c["name"].as_str().expect("column name"))
            .collect();
        let direct_columns: Vec<&str> = direct_plan
            .output_schema
            .iter()
            .map(|c| c.name.as_str())
            .collect();
        assert_eq!(rpc_columns, direct_columns, "{target:?}");
        assert!(!rpc_columns.contains(&"user"));
        assert!(!rpc_columns.contains(&"user.email"));
        assert!(!rpc_columns.contains(&"raw"));
        assert!(rpc_columns.contains(&"user.id"));
    }
}

#[test]
fn policy_max_parameters_counts_supplied_keys_while_compile_limits_caps_references() {
    let policy = QueryPolicy::from_value(&json!({
        "max_parameters": 1,
    }))
    .expect("valid policy");
    let reused_query = "from events | where event_id = $a or service = $a or level = $a";
    let one_key_values = json!({
        "a": {"type": "string", "value": "val"},
    });
    let one_key_types = json!({
        "a": {"type": "string"},
    });
    let two_keys_values = json!({
        "a": {"type": "string", "value": "x"},
        "b": {"type": "string", "value": "y"},
    });
    let two_keys_types = json!({
        "a": {"type": "string"},
        "b": {"type": "string"},
    });

    // 1. One supplied key reused multiple times succeeds under QueryPolicy.max_parameters = 1
    //    across compile, check, and explain.
    let mut compile_opts = lql::CompileOptions::duckdb();
    compile_opts.policy = policy.clone();
    compile_opts.parameters = one_key_values.clone();

    let compiled = lql::compile_with_options_and_limits(
        reused_query,
        &compile_opts,
        &lql::CompileLimits::default(),
    )
    .expect("one supplied key reused should pass policy.max_parameters = 1 in compile");
    assert_eq!(compiled.parameters.len(), 3);

    lql::check_with_options_and_limits(reused_query, &compile_opts, &lql::CompileLimits::default())
        .expect("one supplied key reused should pass policy.max_parameters = 1 in check");

    let mut explain_opts = lql::AnalysisOptions::duckdb();
    explain_opts.policy = policy.clone();
    let plan = lql::explain_with_parameters_and_limits(
        reused_query,
        &explain_opts,
        &one_key_types,
        &lql::CompileLimits::default(),
    )
    .expect("one supplied key reused should pass policy.max_parameters = 1 in explain");
    assert_eq!(plan.parameters.len(), 3);

    // 2. Two distinct supplied keys exceed QueryPolicy.max_parameters = 1
    //    across compile, check, and explain.
    compile_opts.parameters = two_keys_values;
    let err = lql::compile_with_options_and_limits(
        "from events | where service = $a or level = $b",
        &compile_opts,
        &lql::CompileLimits::default(),
    )
    .expect_err("two supplied keys above policy.max_parameters must fail compile");
    assert_eq!(err.diagnostics[0].code, "LQL122");
    assert!(err
        .to_string()
        .contains("parameter count exceeds policy limit"));

    let err = lql::check_with_options_and_limits(
        "from events | where service = $a or level = $b",
        &compile_opts,
        &lql::CompileLimits::default(),
    )
    .expect_err("two supplied keys above policy.max_parameters must fail check");
    assert_eq!(err.diagnostics[0].code, "LQL122");
    assert!(err
        .to_string()
        .contains("parameter count exceeds policy limit"));

    let err = lql::explain_with_parameters_and_limits(
        "from events | where service = $a or level = $b",
        &explain_opts,
        &two_keys_types,
        &lql::CompileLimits::default(),
    )
    .expect_err("two supplied keys above policy.max_parameters must fail explain");
    assert_eq!(err.diagnostics[0].code, "LQL122");
    assert!(err
        .to_string()
        .contains("parameter count exceeds policy limit"));

    // 3. An explicit tight CompileLimits.max_parameter_references still rejects
    //    repeated $param occurrences across compile, check, and explain.
    let tight_limits = lql::CompileLimits {
        max_parameter_references: 2,
        ..lql::CompileLimits::default()
    };
    compile_opts.parameters = one_key_values;

    let err = lql::compile_with_options_and_limits(reused_query, &compile_opts, &tight_limits)
        .expect_err("repeated references above max_parameter_references must fail compile");
    assert_eq!(err.diagnostics[0].code, "LQL122");
    assert!(err.to_string().contains("exceeds compile limit of 2"));

    let err = lql::check_with_options_and_limits(reused_query, &compile_opts, &tight_limits)
        .expect_err("repeated references above max_parameter_references must fail check");
    assert_eq!(err.diagnostics[0].code, "LQL122");
    assert!(err.to_string().contains("exceeds compile limit of 2"));

    let err = lql::explain_with_parameters_and_limits(
        reused_query,
        &explain_opts,
        &one_key_types,
        &tight_limits,
    )
    .expect_err("repeated references above max_parameter_references must fail explain");
    assert_eq!(err.diagnostics[0].code, "LQL122");
    assert!(err.to_string().contains("exceeds compile limit of 2"));
}

#[test]
fn policy_max_time_ms_triggers_structured_timeout_diagnostic() {
    // Immediate timeout via policy (max_time_ms = 0) on a valid query.
    let policy = QueryPolicy {
        max_time_ms: Some(0),
        ..QueryPolicy::default()
    };
    let err = render_query_with_options(
        "from events | where level = \"error\" | limit 10",
        Target::DuckDB,
        &Value::Null,
        &Value::Null,
        Schema::default_for(Target::DuckDB),
        policy,
    )
    .unwrap_err();
    assert_eq!(err.diagnostics[0].code, "LQL124");
    assert!(err.to_string().contains("time limit"));

    // Also verify real wall-clock timeout (1ms) via JSON-parsed policy on a large adversarial query
    // that stays within DEFAULT_MAX_STAGES and DEFAULT_MAX_DEPTH.
    let mut big_query = String::from("from events");
    for stage in 0..50 {
        big_query.push_str(" | where service = \"svc-0\"");
        for clause in 1..20 {
            big_query.push_str(&format!(" or service = \"svc-{stage}-{clause}\""));
        }
    }
    let policy = QueryPolicy::from_value(&json!({ "max_time_ms": 1 })).expect("valid policy");
    let limits = lql::CompileLimits {
        max_query_bytes: 1024 * 1024,
        max_tokens: 100_000,
        ..lql::CompileLimits::default()
    };
    // Verify either it times out with LQL124 (on slower hardware) or succeeds cleanly without panicking.
    if let Err(bundle) = lql::render_query_with_options_and_limits(
        &big_query,
        Target::DuckDB,
        &Value::Null,
        &Value::Null,
        Schema::default_for(Target::DuckDB),
        policy,
        &limits,
    ) {
        assert_eq!(bundle.diagnostics[0].code, "LQL124");
    }
}

#[test]
fn wasm_adapter_enforces_limits_uniform_json_errors_and_panic_recovery() {
    let limits = lql::CompileLimits {
        max_query_bytes: 32,
        ..lql::CompileLimits::default()
    };

    // 1. Input size limit rejected with uniform structured JSON diagnostic array across all three exports.
    let oversized = "from events | where message = \"this query is longer than 32 bytes\"";
    for err_json in [
        lql::wasm_adapter::compile_to_duckdb(oversized, &limits).unwrap_err(),
        lql::wasm_adapter::compile_to_clickhouse(oversized, &limits).unwrap_err(),
        lql::wasm_adapter::validate(oversized, &limits).unwrap_err(),
    ] {
        let diagnostics: Vec<lql::Diagnostic> =
            serde_json::from_str(&err_json).expect("WASM error must be JSON Diagnostic[]");
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].code, "LQL005");
    }

    // 2. Syntax/semantic errors return uniform structured JSON diagnostics across all three exports.
    let bad_query = "from events | where @@@";
    for err_json in [
        lql::wasm_adapter::compile_to_duckdb(bad_query, &lql::CompileLimits::default())
            .unwrap_err(),
        lql::wasm_adapter::compile_to_clickhouse(bad_query, &lql::CompileLimits::default())
            .unwrap_err(),
        lql::wasm_adapter::validate(bad_query, &lql::CompileLimits::default()).unwrap_err(),
    ] {
        let diagnostics: Vec<lql::Diagnostic> =
            serde_json::from_str(&err_json).expect("WASM error must be JSON Diagnostic[]");
        assert!(!diagnostics.is_empty());
        assert_eq!(diagnostics[0].code, "LQL001");
    }

    // 3. Internal panic is caught at the adapter boundary and returned as a structured LQL900 diagnostic.
    let panic_json = lql::wasm_adapter::run_guarded(|| panic!("simulated wasm panic")).unwrap_err();
    let diagnostics: Vec<lql::Diagnostic> =
        serde_json::from_str(&panic_json).expect("panic error must be JSON Diagnostic[]");
    assert_eq!(diagnostics.len(), 1);
    assert_eq!(diagnostics[0].code, "LQL900");
    assert!(diagnostics[0].message.contains("simulated wasm panic"));
}

#[test]
fn canonical_schema_supports_nested_unions_parent_span_id_dropped_state_and_timestamps() {
    let schema = Schema::loza_v1(Target::DuckDB);
    assert_eq!(
        schema.columns.get("timestamp").map(|f| &f.field_type),
        Some(&lql::schema::FieldType::Timestamp)
    );
    assert_eq!(
        schema.columns.get("started_at").map(|f| &f.field_type),
        Some(&lql::schema::FieldType::Timestamp)
    );
    assert_eq!(
        schema.columns.get("finished_at").map(|f| &f.field_type),
        Some(&lql::schema::FieldType::Timestamp)
    );
    for field in [
        "service.name",
        "service.version",
        "source.sdk.name",
        "source.sdk.version",
        "parent_span_id",
        "event_state",
    ] {
        assert!(schema.has_field(field), "missing canonical field {field}");
    }

    for query in [
        r#"from events | where service.name = "api""#,
        r#"from events | where source.sdk.name = "loza-js""#,
        r#"from events | where parent_span_id = "abc""#,
        r#"from events | where event_state = "dropped""#,
        r#"from events | where timestamp >= ago(1h) | summarize count() by bin(timestamp, 5m)"#,
        r#"from events | project started_at, finished_at | summarize count() by bin(started_at, 1m)"#,
    ] {
        assert!(
            compat_accepted(compile_to_duckdb(query)),
            "DuckDB should compile canonical query: {query}"
        );
        assert!(
            compat_accepted(compile_to_clickhouse(query)),
            "ClickHouse should compile canonical query: {query}"
        );
        assert!(
            compat_accepted(compile_to_postgres(query)),
            "PostgreSQL should compile canonical query: {query}"
        );
    }
}

#[test]
fn compile_limits_contract_enforces_provided_key_cap_reference_cap_and_snippet_option() {
    let tight_limits = lql::CompileLimits {
        max_parameter_references: 1,
        max_diagnostic_snippet_bytes: 8,
        ..lql::CompileLimits::default()
    };

    // 1. Provided-key cap via CompileLimits.max_parameter_references on compile and check.
    let two_keys = json!({
        "a": {"type": "string", "value": "x"},
        "b": {"type": "string", "value": "y"},
    });
    let mut options = lql::CompileOptions::duckdb();
    options.parameters = two_keys.clone();
    let err = lql::compile_with_options_and_limits("from events", &options, &tight_limits)
        .expect_err("provided keys above max_parameter_references must fail compile");
    assert_eq!(err.diagnostics[0].code, "LQL122");
    let err = lql::check_with_options_and_limits("from events", &options, &tight_limits)
        .expect_err("provided keys above max_parameter_references must fail check");
    assert_eq!(err.diagnostics[0].code, "LQL122");

    // 2. Repeated $param reference cap via CompileLimits.max_parameter_references.
    let one_key = json!({"a": {"type": "string", "value": "x"}});
    options.parameters = one_key;
    let err = lql::compile_with_options_and_limits(
        "from events | where service = $a or level = $a",
        &options,
        &tight_limits,
    )
    .expect_err("repeated references above max_parameter_references must fail compile");
    assert_eq!(err.diagnostics[0].code, "LQL122");

    // 3. Diagnostic snippet option governs DiagnosticBundle::render_with_limits.
    let bad_query = "from events | where unknown_very_long_column_name = \"x\"";
    let err = lql::compile_with_options_and_limits(
        bad_query,
        &lql::CompileOptions::duckdb(),
        &tight_limits,
    )
    .expect_err("unknown field should return structured diagnostic bundle");
    let rendered = err.render_with_limits(bad_query, &tight_limits);
    assert!(
        rendered.contains("\"unknown_...\""),
        "expected snippet truncated to 8 bytes: {rendered}"
    );
}

#[test]
fn chained_wildcard_queries_rejected_consistently_across_entry_points() {
    let project_176 = format!(
        "from events{}",
        " | project *, *, *, *, *, *, *, *".repeat(5)
    );
    let distinct_165 = format!("from events{}", " | distinct *, *, *, *".repeat(7));
    let project_242 = format!(
        "from events{}",
        " | project *, *, *, *, *, *, *, *".repeat(7)
    );

    for query in [&project_176, &distinct_165, &project_242] {
        assert!(!compat_accepted(compile_to_duckdb(query)));
        assert!(!compat_accepted(compile_to_clickhouse(query)));
        assert!(!compat_accepted(compile_to_postgres(query)));

        for target in Target::ALL {
            let err = lql::render_query(query, target)
                .expect_err("render_query must reject chained wildcard query");
            assert_eq!(err.diagnostics[0].code, "LQL103");
        }

        for target in ["duckdb", "clickhouse", "postgres"] {
            let response = rpc_compile(query, target, None);
            assert!(!rpc_accepted(&response));
            assert_eq!(response["error"]["diagnostics"][0]["code"], "LQL103");
        }
    }

    // Field policy LQL123 retains priority over duplicate wildcard LQL103.
    let policy_response = rpc_compile(
        "from events | project *, *",
        "duckdb",
        Some(json!({"allowed_fields": ["service"]})),
    );
    assert!(!rpc_accepted(&policy_response));
    assert_eq!(policy_response["error"]["diagnostics"][0]["code"], "LQL123");

    // Custom max_relation_columns cap enforced through CompileLimits.
    let tight = lql::CompileLimits {
        max_relation_columns: 4,
        ..lql::CompileLimits::default()
    };
    let err = lql::compile_with_options_and_limits(
        "from events | project *",
        &lql::CompileOptions::duckdb(),
        &tight,
    )
    .expect_err("single wildcard exceeding max_relation_columns must fail");
    assert_eq!(err.diagnostics[0].code, "LQL004");
}
