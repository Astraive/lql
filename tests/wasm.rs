#![cfg(target_arch = "wasm32")]

use serde_json::Value;
use wasm_bindgen_test::*;

fn assert_diagnostic_js_spans_valid(input: &str, js_val: wasm_bindgen::JsValue) {
    let parsed: Value = serde_wasm_bindgen::from_value(js_val)
        .unwrap_or_else(|e| panic!("expected JS diagnostics value for {input:?}: {e}"));
    let arr = parsed
        .as_array()
        .unwrap_or_else(|| panic!("expected JSON array of diagnostics, got {parsed:?}"));
    assert!(
        !arr.is_empty(),
        "expected at least one diagnostic for invalid input {input:?}"
    );
    for diag in arr {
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
    assert_diagnostic_js_spans_valid(invalid, err.clone());
    let v1_parsed: Value = serde_wasm_bindgen::from_value(err).unwrap();
    assert_eq!(v1_parsed[0]["code"], "LQL102");
    assert_eq!(v1_parsed[0]["canonical_code"], "LQL1002");
    assert_eq!(v1_parsed[0]["legacy_code"], "LQL102");

    let v2_opts = serde_wasm_bindgen::to_value(&serde_json::json!({"diagnostic_codes": "v2"}))
        .expect("serialize options");
    let v2_err = lql::wasm::check(invalid, v2_opts).expect_err("unknown field should fail check");
    let v2_parsed: Value = serde_wasm_bindgen::from_value(v2_err).unwrap();
    assert_eq!(v2_parsed[0]["code"], "LQL1002");
    assert_eq!(v2_parsed[0]["canonical_code"], "LQL1002");
    assert_eq!(v2_parsed[0]["legacy_code"], "LQL102");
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
        let _ = lql::wasm::compile_to_duckdb(input);
        let _ = lql::wasm::compile_to_clickhouse(input);
        if let Err(js_err) = lql::wasm::validate(input) {
            assert_diagnostic_js_spans_valid(input, js_err);
        }
    }
}
