#![cfg(target_arch = "wasm32")]

use serde::Serialize;
use serde_json::{json, Value};
use wasm_bindgen::JsValue;
use wasm_bindgen_test::*;

fn to_js_options(value: &Value) -> JsValue {
    value
        .serialize(&serde_wasm_bindgen::Serializer::json_compatible())
        .expect("options JSON should serialize to JsValue")
}

fn parse_js_diagnostics(js_val: JsValue) -> Vec<Value> {
    let parsed: Value = serde_wasm_bindgen::from_value(js_val)
        .unwrap_or_else(|e| panic!("expected JS diagnostics value: {e}"));
    parsed
        .as_array()
        .unwrap_or_else(|| panic!("expected JS array of diagnostics, got {parsed:?}"))
        .clone()
}

fn assert_diagnostic_js_spans_valid(input: &str, js_val: JsValue) {
    let arr = parse_js_diagnostics(js_val);
    assert!(
        !arr.is_empty(),
        "expected at least one diagnostic for invalid input {input:?}"
    );
    for diag in &arr {
        assert!(diag.get("code").and_then(Value::as_str).is_some());
        assert!(diag.get("message").and_then(Value::as_str).is_some());
        if let Some(span) = diag.get("primary_span").and_then(Value::as_object) {
            let start = span.get("start").and_then(Value::as_u64).unwrap() as usize;
            let end = span.get("end").and_then(Value::as_u64).unwrap() as usize;
            assert!(
                start <= end && end <= input.len(),
                "span {start}..{end} out of bounds for len {} in {input:?}",
                input.len()
            );
            assert!(
                input.is_char_boundary(start) && input.is_char_boundary(end),
                "span {start}..{end} not on UTF-8 char boundary in {input:?}"
            );
        }
    }
}

#[wasm_bindgen_test]
fn wasm_compile_and_check_exports_match_core_contract() {
    let query = r#"from events | where level = "error" | limit 10"#;
    for target in ["duckdb", "clickhouse", "postgresql"] {
        let options_json = json!({ "target": target });
        let js_opts = to_js_options(&options_json);

        let compiled_js = lql::wasm::compile(query, js_opts.clone())
            .expect("wasm::compile should succeed for valid query");
        let compiled: lql::CompiledQuery = serde_wasm_bindgen::from_value(compiled_js)
            .expect("wasm::compile should return CompiledQuery JS object");
        let expected = lql::wasm_compile_value(query, &options_json)
            .expect("wasm_compile_value should succeed");
        assert_eq!(compiled, expected);

        let checked_js =
            lql::wasm::check(query, js_opts).expect("wasm::check should succeed for valid query");
        let checked: lql::CheckResult = serde_wasm_bindgen::from_value(checked_js)
            .expect("wasm::check should return CheckResult JS object");
        assert!(checked.ok && checked.valid);
        assert_eq!(checked.output_schema, expected.output_schema);
    }

    // Invalid options return structured LQL200 JS diagnostic arrays.
    let bad_opts = to_js_options(&json!({ "target": "sqlite" }));
    for err in [
        lql::wasm::compile(query, bad_opts.clone()).expect_err("invalid target should fail"),
        lql::wasm::check(query, bad_opts).expect_err("invalid target should fail"),
    ] {
        let diags = parse_js_diagnostics(err);
        assert!(!diags.is_empty());
        assert_eq!(diags[0].get("code").and_then(Value::as_str), Some("LQL200"));
    }
}

#[wasm_bindgen_test]
fn wasm_compile_to_duckdb_valid_matches_native() {
    let query = r#"from events | where level = "error" and service = "checkout" | summarize count(), avg(duration_ms) by event | sort count desc | limit 20"#;
    let wasm_sql = lql::wasm::compile_to_duckdb(query).expect("valid query should compile");
    let native_sql = lql::compile_to_duckdb(query).expect("native compile should succeed");
    assert_eq!(wasm_sql, native_sql);
    assert!(wasm_sql.contains("SELECT"));
    assert!(wasm_sql.contains("LIMIT 20"));
}

#[wasm_bindgen_test]
fn wasm_compile_to_clickhouse_valid_matches_native() {
    let query = r#"from events | where level = "error" | summarize p95(duration_ms) by service"#;
    let wasm_sql = lql::wasm::compile_to_clickhouse(query).expect("valid query should compile");
    let native_sql = lql::compile_to_clickhouse(query).expect("native compile should succeed");
    assert_eq!(wasm_sql, native_sql);
    assert!(wasm_sql.contains("quantile(0.95)"));
}

#[wasm_bindgen_test]
fn wasm_compile_to_postgres_valid_matches_native() {
    let query = r#"from events | where level = "error" | limit 10"#;
    let wasm_sql = lql::wasm::compile_to_postgres(query).expect("valid query should compile");
    let native_sql = lql::compile_to_postgres(query).expect("native compile should succeed");
    assert_eq!(wasm_sql, native_sql);
    assert!(wasm_sql.contains("SELECT"));
    assert!(wasm_sql.contains("LIMIT 10"));
}

#[wasm_bindgen_test]
fn wasm_validate_valid_and_invalid_queries() {
    let ok = lql::wasm::validate(r#"from events | where level = "info" | limit 10"#)
        .expect("valid query should validate");
    let parsed: Value =
        serde_wasm_bindgen::from_value(ok).expect("validate should return serializable result");
    assert!(
        parsed.is_object(),
        "expected CheckResult object, got {parsed:?}"
    );

    let invalid = "from events | where nonexistent_field = 1";
    let err = lql::wasm::validate(invalid).expect_err("unknown field should fail validation");
    assert_diagnostic_js_spans_valid(invalid, err);
}

#[wasm_bindgen_test]
fn wasm_exports_enforce_compile_limits_and_timeout_in_wasm() {
    let oversized = format!(
        "from events | where message = \"{}\"",
        "a".repeat(lql::CompileLimits::default().max_query_bytes + 64)
    );
    for err in [
        lql::wasm::compile(&oversized, JsValue::UNDEFINED)
            .expect_err("compile should reject >max_query_bytes"),
        lql::wasm::check(&oversized, JsValue::UNDEFINED)
            .expect_err("check should reject >max_query_bytes"),
        lql::wasm::compile_to_duckdb(&oversized)
            .expect_err("compile_to_duckdb should reject >max_query_bytes"),
        lql::wasm::compile_to_clickhouse(&oversized)
            .expect_err("compile_to_clickhouse should reject >max_query_bytes"),
        lql::wasm::compile_to_postgres(&oversized)
            .expect_err("compile_to_postgres should reject >max_query_bytes"),
        lql::wasm::validate(&oversized).expect_err("validate should reject >max_query_bytes"),
    ] {
        let diags = parse_js_diagnostics(err);
        assert_eq!(diags.len(), 1);
        assert_eq!(diags[0].get("code").and_then(Value::as_str), Some("LQL005"));
    }

    // Deterministic wasm32 step-budget timeout (max_time_ms: 1 => 1,000 steps).
    let long_predicates = format!(
        "from events | where {}",
        vec![r#"level = "error""#; 400].join(" or ")
    );
    let timeout_opts = to_js_options(&json!({
        "target": "duckdb",
        "policy": { "max_time_ms": 1 }
    }));
    for err in [
        lql::wasm::compile(&long_predicates, timeout_opts.clone())
            .expect_err("compile should enforce wasm32 step timeout"),
        lql::wasm::check(&long_predicates, timeout_opts)
            .expect_err("check should enforce wasm32 step timeout"),
    ] {
        let diags = parse_js_diagnostics(err);
        assert_eq!(diags.len(), 1);
        assert_eq!(diags[0].get("code").and_then(Value::as_str), Some("LQL124"));
    }
}

#[wasm_bindgen_test]
fn wasm_panic_guard_diagnostic_contract_in_wasm() {
    // Verify the panic-guard boundary executes cleanly in WebAssembly on Ok/Err paths.
    let ok = lql::wasm_adapter::run_guarded_result(|| Ok::<_, lql::DiagnosticBundle>(42))
        .expect("guarded Ok should pass through");
    assert_eq!(ok, 42);

    let err = lql::wasm_adapter::run_guarded_result(|| {
        Err::<(), _>(lql::DiagnosticBundle::one(lql::Diagnostic::error(
            "LQL001",
            "syntax error",
            None,
        )))
    })
    .expect_err("guarded Err should pass through");
    assert_eq!(err.diagnostics.len(), 1);
    assert_eq!(err.diagnostics[0].code, "LQL001");

    // Verify LQL900 panic diagnostic formatting and JS serialization in WebAssembly.
    let bundle = lql::wasm_adapter::panic_diagnostic_bundle(Box::new("simulated wasm panic"));
    assert_eq!(bundle.diagnostics.len(), 1);
    assert_eq!(bundle.diagnostics[0].code, "LQL900");
    assert!(bundle.diagnostics[0]
        .message
        .contains("simulated wasm panic"));

    let js_diags = bundle
        .diagnostics
        .serialize(&serde_wasm_bindgen::Serializer::json_compatible())
        .expect("LQL900 diagnostics should serialize to JsValue");
    let parsed = parse_js_diagnostics(js_diags);
    assert_eq!(parsed.len(), 1);
    assert_eq!(
        parsed[0].get("code").and_then(Value::as_str),
        Some("LQL900")
    );

    // When built with unwind support, verify actual panic catching in WebAssembly.
    #[cfg(panic = "unwind")]
    {
        let caught =
            lql::wasm_adapter::run_guarded_result(|| -> Result<(), lql::DiagnosticBundle> {
                panic!("simulated wasm unwind panic")
            })
            .expect_err("panic must be caught as LQL900");
        assert_eq!(caught.diagnostics[0].code, "LQL900");
        assert!(caught.diagnostics[0]
            .message
            .contains("simulated wasm unwind panic"));
    }
}

#[wasm_bindgen_test]
fn wasm_known_fields_matches_native() {
    let raw = lql::wasm::known_fields();
    let mut wasm_fields: Vec<String> =
        serde_wasm_bindgen::from_value(raw).expect("known_fields should return valid JS array");
    let mut native_fields = lql::known_fields();
    wasm_fields.sort();
    native_fields.sort();
    assert_eq!(wasm_fields, native_fields);
    assert!(wasm_fields.contains(&"timestamp".to_string()));
    assert!(wasm_fields.contains(&"level".to_string()));
    assert!(wasm_fields.contains(&"service".to_string()));
}

#[wasm_bindgen_test]
fn wasm_exports_handle_adversarial_inputs_without_trapping() {
    let deep_parens = format!(
        "from events | where {}1{}",
        "(".repeat(lql::DEFAULT_MAX_DEPTH + 16),
        ")".repeat(lql::DEFAULT_MAX_DEPTH + 16)
    );
    let deep_or = format!(
        "from events | where {}",
        vec![r#"level = "error""#; 120].join(" or ")
    );
    let adversarial_inputs = [
        "",
        "   \t\n  ",
        "from events | where",
        r#"from events | where message = "🚀🔥日本語" and level = "error""#,
        r#"from events | where message = "unterminated 🚀"#,
        "from events | where duration_ms between 1 and 2 between 3 and 4",
        &deep_parens,
        &deep_or,
    ];

    for input in adversarial_inputs {
        if let Err(js_err) = lql::wasm::compile(input, JsValue::UNDEFINED) {
            assert_diagnostic_js_spans_valid(input, js_err);
        }
        if let Err(js_err) = lql::wasm::check(input, JsValue::UNDEFINED) {
            assert_diagnostic_js_spans_valid(input, js_err);
        }
        if let Err(js_err) = lql::wasm::compile_to_duckdb(input) {
            assert_diagnostic_js_spans_valid(input, js_err);
        }
        if let Err(js_err) = lql::wasm::compile_to_clickhouse(input) {
            assert_diagnostic_js_spans_valid(input, js_err);
        }
        if let Err(js_err) = lql::wasm::compile_to_postgres(input) {
            assert_diagnostic_js_spans_valid(input, js_err);
        }
        if let Err(js_err) = lql::wasm::validate(input) {
            assert_diagnostic_js_spans_valid(input, js_err);
        }
    }
}

#[wasm_bindgen_test]
fn wasm_complete_enforces_compile_limits() {
    let oversized = format!(
        "from events | where message = \"{}\"",
        "a".repeat(lql::limits::DEFAULT_MAX_QUERY_BYTES + 64)
    );
    let err = lql::wasm::complete(
        &oversized,
        oversized.len(),
        Some("duckdb".to_string()),
        None,
    )
    .expect_err("oversized completion query must fail in wasm");
    let raw = err
        .as_string()
        .expect("wasm::complete error should be a JSON diagnostic array string");
    let diags: Vec<Value> = serde_json::from_str(&raw).expect("valid diagnostic JSON array");
    assert!(!diags.is_empty());
    assert_eq!(diags[0].get("code").and_then(Value::as_str), Some("LQL005"));
}

#[wasm_bindgen_test]
fn wasm_exports_reject_chained_duplicate_wildcards() {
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
        for err in [
            lql::wasm::compile(query, JsValue::UNDEFINED)
                .expect_err("wasm::compile must reject chained wildcards"),
            lql::wasm::check(query, JsValue::UNDEFINED)
                .expect_err("wasm::check must reject chained wildcards"),
            lql::wasm::compile_to_duckdb(query)
                .expect_err("wasm::compile_to_duckdb must reject chained wildcards"),
            lql::wasm::compile_to_clickhouse(query)
                .expect_err("wasm::compile_to_clickhouse must reject chained wildcards"),
            lql::wasm::compile_to_postgres(query)
                .expect_err("wasm::compile_to_postgres must reject chained wildcards"),
            lql::wasm::validate(query).expect_err("wasm::validate must reject chained wildcards"),
        ] {
            let diags = parse_js_diagnostics(err.clone());
            assert_eq!(diags.len(), 1);
            assert_eq!(diags[0].get("code").and_then(Value::as_str), Some("LQL103"));
            assert_diagnostic_js_spans_valid(query, err);
        }
    }
}
