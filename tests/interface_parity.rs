//! Cross-interface parity test matrix across Rust API, CLI, JSON-RPC, and WASM
//! adapters. Every case verifies identical compiled SQL plans, bind parameters,
//! and structured `LQLxxxx` diagnostics with UTF-8 byte spans.

#![cfg(not(target_arch = "wasm32"))]

use lql::protocol::{serve_stdio, LANGUAGE_VERSION, PROTOCOL_VERSION};
use lql::{
    analyze_source, check_with_options, compile_to_clickhouse, compile_to_duckdb,
    compile_to_postgres, compile_with_options, render_query, validate_query,
    validate_query_diagnostics, wasm_check_value, wasm_compile_value, AnalysisOptions,
    CompileOptions, CompiledQuery, Diagnostic, QueryPolicy, SchemaSource, Target,
};
use serde_json::{json, Value};
use std::io::Cursor;
use std::process::Command;

struct ParityCase<'a> {
    name: &'a str,
    query: &'a str,
    target: Target,
    cli_target: &'a str,
    parameters: Value,
    cli_params: Vec<(&'a str, &'a str)>,
    schema: Value,
    policy: Value,
    scope: Value,
}

impl<'a> ParityCase<'a> {
    fn new(name: &'a str, query: &'a str, target: Target) -> Self {
        let cli_target = match target {
            Target::DuckDB => "duckdb",
            Target::ClickHouse => "clickhouse",
            Target::PostgreSQL => "postgres",
        };
        Self {
            name,
            query,
            target,
            cli_target,
            parameters: Value::Null,
            cli_params: Vec::new(),
            schema: Value::Null,
            policy: Value::Null,
            scope: Value::Null,
        }
    }

    fn compile_options(&self) -> CompileOptions {
        CompileOptions {
            target: self.target,
            schema: if self.schema.is_null() {
                SchemaSource::Default
            } else {
                SchemaSource::Document(self.schema.clone())
            },
            policy: QueryPolicy::from_value(&self.policy).expect("valid test policy"),
            parameters: self.parameters.clone(),
            scope: self.scope.clone(),
            language_version: LANGUAGE_VERSION.to_string(),
            offset: None,
        }
    }

    fn wasm_options_json(&self) -> Value {
        json!({
            "target": self.cli_target,
            "schema": self.schema,
            "policy": self.policy,
            "parameters": self.parameters,
            "scope": self.scope,
            "language_version": LANGUAGE_VERSION,
        })
    }
}

fn run_cli_json(subcommand: &str, case: &ParityCase<'_>) -> (bool, Value) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_lql"));
    cmd.arg(subcommand).arg("--json");
    if subcommand != "compile-ch" {
        cmd.arg("--target").arg(case.cli_target);
    }
    for (flag, binding) in &case.cli_params {
        cmd.arg(flag).arg(binding);
    }
    if !case.schema.is_null() {
        cmd.arg("--schema").arg(case.schema.to_string());
    }
    if !case.policy.is_null() {
        cmd.arg("--policy").arg(case.policy.to_string());
    }
    if !case.scope.is_null() {
        cmd.arg("--scope").arg(case.scope.to_string());
    }
    cmd.arg(case.query);

    let output = cmd.output().expect("lql CLI should execute");
    let body: Value = serde_json::from_slice(&output.stdout).unwrap_or_else(|err| {
        panic!(
            "CLI {} ({}) returned non-JSON stdout ({err}): stdout={:?} stderr={:?}",
            subcommand,
            case.name,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    });
    (output.status.success(), body)
}

fn run_rpc(method: &str, case: &ParityCase<'_>) -> Value {
    let request = json!({
        "id": 1,
        "method": method,
        "protocol_version": PROTOCOL_VERSION,
        "language_version": LANGUAGE_VERSION,
        "params": {
            "query": case.query,
            "target": case.cli_target,
            "parameters": case.parameters,
            "schema": case.schema,
            "policy": case.policy,
            "scope": case.scope,
        }
    });
    let mut output = Vec::new();
    serve_stdio(Cursor::new(format!("{request}\n")), &mut output).unwrap();
    serde_json::from_slice(&output).unwrap()
}

fn custom_audit_schema() -> Value {
    json!({
        "schema_version": "v1",
        "sources": {
            "audit": {
                "physical": "audit_rows",
                "fields": [
                    {
                        "name": "message",
                        "field_type": "string",
                        "nullable": false,
                        "physical": {
                            "source": "audit_rows",
                            "column": "payload",
                            "storage": "raw"
                        }
                    },
                    {
                        "name": "actor",
                        "field_type": "string",
                        "nullable": false,
                        "physical": {
                            "source": "audit_rows",
                            "column": "actor",
                            "storage": "projection"
                        }
                    }
                ]
            }
        }
    })
}

fn assert_success_parity(case: &ParityCase<'_>) -> CompiledQuery {
    let options = case.compile_options();

    // 1. Rust API
    let rust_plan = compile_with_options(case.query, &options)
        .unwrap_or_else(|err| panic!("Rust compile failed for {}: {err}", case.name));
    let rust_typed = check_with_options(case.query, &options)
        .unwrap_or_else(|err| panic!("Rust check failed for {}: {err}", case.name));
    assert_eq!(rust_plan.output_schema, rust_typed.output_schema);
    assert_eq!(rust_plan.target, case.target);

    // 2. CLI compile + check
    let (cli_compile_ok, mut cli_compile_body) = run_cli_json("compile", case);
    assert!(
        cli_compile_ok,
        "CLI compile failed for {}: {cli_compile_body}",
        case.name
    );
    assert_eq!(cli_compile_body["ok"], true);
    cli_compile_body.as_object_mut().unwrap().remove("ok");
    let cli_plan: CompiledQuery = serde_json::from_value(cli_compile_body).unwrap();
    assert_eq!(cli_plan, rust_plan, "CLI compile drift for {}", case.name);

    if case.target == Target::ClickHouse {
        let (ch_ok, mut ch_body) = run_cli_json("compile-ch", case);
        assert!(ch_ok, "CLI compile-ch failed for {}: {ch_body}", case.name);
        ch_body.as_object_mut().unwrap().remove("ok");
        let ch_plan: CompiledQuery = serde_json::from_value(ch_body).unwrap();
        assert_eq!(ch_plan, rust_plan, "CLI compile-ch drift for {}", case.name);
    }

    let (cli_check_ok, cli_check_body) = run_cli_json("check", case);
    assert!(
        cli_check_ok,
        "CLI check failed for {}: {cli_check_body}",
        case.name
    );
    assert_eq!(cli_check_body, json!({"ok": true, "valid": true}));

    // 3. JSON-RPC compile + check
    let rpc_compile = run_rpc("compile", case);
    assert!(
        rpc_compile["error"].is_null(),
        "RPC compile failed for {}: {rpc_compile}",
        case.name
    );
    let rpc_plan: CompiledQuery =
        serde_json::from_value(rpc_compile["result"]["plan"].clone()).unwrap();
    assert_eq!(rpc_plan, rust_plan, "RPC compile drift for {}", case.name);

    let rpc_check = run_rpc("check", case);
    assert!(
        rpc_check["error"].is_null(),
        "RPC check failed for {}: {rpc_check}",
        case.name
    );
    assert_eq!(rpc_check["result"]["ok"], true);

    // 4. WASM adapter compile + check
    let wasm_opts = case.wasm_options_json();
    let wasm_plan = wasm_compile_value(case.query, &wasm_opts)
        .unwrap_or_else(|err| panic!("WASM compile failed for {}: {err:?}", case.name));
    assert_eq!(wasm_plan, rust_plan, "WASM compile drift for {}", case.name);

    let wasm_check = wasm_check_value(case.query, &wasm_opts)
        .unwrap_or_else(|err| panic!("WASM check failed for {}: {err:?}", case.name));
    assert!(wasm_check.ok && wasm_check.valid);
    assert_eq!(wasm_check.target, case.target);
    assert_eq!(wasm_check.output_schema, rust_plan.output_schema);
    assert_eq!(wasm_check.language_version, rust_plan.language_version);

    rust_plan
}

fn assert_failure_parity(case: &ParityCase<'_>, expected_code: &str) -> Vec<Diagnostic> {
    let options = case.compile_options();

    // 1. Rust API
    let rust_compile_err = compile_with_options(case.query, &options)
        .expect_err(&format!("Rust compile should fail for {}", case.name));
    let rust_check_err = check_with_options(case.query, &options)
        .expect_err(&format!("Rust check should fail for {}", case.name));
    assert_eq!(
        rust_compile_err.diagnostics, rust_check_err.diagnostics,
        "Rust compile vs check diagnostic drift for {}",
        case.name
    );
    assert_eq!(
        rust_compile_err.diagnostics[0].code, expected_code,
        "unexpected diagnostic code for {}: {:?}",
        case.name, rust_compile_err.diagnostics
    );

    // 2. CLI compile + check
    let (cli_compile_ok, cli_compile_body) = run_cli_json("compile", case);
    assert!(!cli_compile_ok, "CLI compile should fail for {}", case.name);
    assert_eq!(cli_compile_body["ok"], false);
    let cli_compile_diags: Vec<Diagnostic> =
        serde_json::from_value(cli_compile_body["diagnostics"].clone()).unwrap();
    assert_eq!(
        cli_compile_diags, rust_compile_err.diagnostics,
        "CLI compile diagnostic drift for {}",
        case.name
    );

    let (cli_check_ok, cli_check_body) = run_cli_json("check", case);
    assert!(!cli_check_ok, "CLI check should fail for {}", case.name);
    assert_eq!(cli_check_body["ok"], false);
    let cli_check_diags: Vec<Diagnostic> =
        serde_json::from_value(cli_check_body["diagnostics"].clone()).unwrap();
    assert_eq!(
        cli_check_diags, rust_compile_err.diagnostics,
        "CLI check diagnostic drift for {}",
        case.name
    );

    // 3. JSON-RPC compile + check
    let rpc_compile = run_rpc("compile", case);
    assert_eq!(
        rpc_compile["error"]["code"], "compile_failed",
        "RPC compile error code mismatch for {}: {rpc_compile}",
        case.name
    );
    let rpc_compile_diags: Vec<Diagnostic> =
        serde_json::from_value(rpc_compile["error"]["diagnostics"].clone()).unwrap();
    assert_eq!(
        rpc_compile_diags, rust_compile_err.diagnostics,
        "RPC compile diagnostic drift for {}",
        case.name
    );

    let rpc_check = run_rpc("check", case);
    assert_eq!(
        rpc_check["error"]["code"], "check_failed",
        "RPC check error code mismatch for {}: {rpc_check}",
        case.name
    );
    let rpc_check_diags: Vec<Diagnostic> =
        serde_json::from_value(rpc_check["error"]["diagnostics"].clone()).unwrap();
    assert_eq!(
        rpc_check_diags, rust_compile_err.diagnostics,
        "RPC check diagnostic drift for {}",
        case.name
    );

    // 4. WASM adapter compile + check
    let wasm_opts = case.wasm_options_json();
    let wasm_compile_diags = wasm_compile_value(case.query, &wasm_opts)
        .expect_err(&format!("WASM compile should fail for {}", case.name));
    assert_eq!(
        wasm_compile_diags, rust_compile_err.diagnostics,
        "WASM compile diagnostic drift for {}",
        case.name
    );

    let wasm_check_diags = wasm_check_value(case.query, &wasm_opts)
        .expect_err(&format!("WASM check should fail for {}", case.name));
    assert_eq!(
        wasm_check_diags, rust_compile_err.diagnostics,
        "WASM check diagnostic drift for {}",
        case.name
    );

    rust_compile_err.diagnostics
}

#[test]
fn valid_queries_match_across_all_interfaces_and_targets() {
    for target in Target::ALL {
        let case = ParityCase::new(
            "basic_filter_and_limit",
            r#"from events | where level = "error" | project service, duration_ms | take 5"#,
            target,
        );
        let plan = assert_success_parity(&case);
        assert_eq!(plan.parameters.len(), 2);
        assert_eq!(plan.parameters[0].value, json!("error"));
        assert_eq!(plan.parameters[1].value, json!(5));
    }
}

#[test]
fn unbound_parameter_fails_with_lql103_on_every_surface() {
    let query = "from events | where event_id = $id";
    let expected_span_start = query.find("$id").unwrap();

    for target in Target::ALL {
        let case = ParityCase::new("unbound_param", query, target);
        let diagnostics = assert_failure_parity(&case, "LQL103");
        let span = diagnostics[0].primary_span.expect("span for $id");
        assert_eq!(span.start, expected_span_start);
        assert_eq!(&query[span.start..span.end], "$id");

        // Also verify legacy Rust helpers route through the same engine and never lower to NULL.
        let render_err = render_query(query, target).unwrap_err();
        assert_eq!(render_err.diagnostics, diagnostics);

        let analysis_opts = match target {
            Target::DuckDB => AnalysisOptions::duckdb(),
            Target::ClickHouse => AnalysisOptions::clickhouse(),
            Target::PostgreSQL => AnalysisOptions::postgres(),
        };
        let analyze_err = analyze_source(query, &analysis_opts).unwrap_err();
        assert_eq!(analyze_err.diagnostics, diagnostics);
    }

    assert!(compile_to_duckdb(query)
        .unwrap_err()
        .to_string()
        .contains("LQL103"));
    assert!(compile_to_clickhouse(query)
        .unwrap_err()
        .to_string()
        .contains("LQL103"));
    assert!(compile_to_postgres(query)
        .unwrap_err()
        .to_string()
        .contains("LQL103"));
    assert!(validate_query(query)
        .unwrap_err()
        .to_string()
        .contains("LQL103"));
    assert_eq!(
        validate_query_diagnostics(query).unwrap_err().diagnostics[0].code,
        "LQL103"
    );
}

#[test]
fn parameterized_and_scoped_queries_match_across_all_interfaces() {
    for target in Target::ALL {
        let mut case = ParityCase::new(
            "parameterized_and_scoped",
            "from events | where event_id = $id and status_code >= $min_status | project service",
            target,
        );
        case.parameters = json!({
            "id": {"type": "string", "value": "00123"},
            "min_status": {"type": "int", "value": 500}
        });
        case.cli_params = vec![
            ("--param-string", "id=00123"),
            ("--param", "min_status=500"),
        ];
        case.scope = json!({
            "collector": "prod-collector",
            "environment": "production"
        });

        let plan = assert_success_parity(&case);
        assert!(plan.parameters.iter().any(|p| p.value == json!("00123")));
        assert!(plan.parameters.iter().any(|p| p.value == json!(500)));
        assert!(plan
            .parameters
            .iter()
            .any(|p| p.value == json!("prod-collector")));
        assert!(plan
            .parameters
            .iter()
            .any(|p| p.value == json!("production")));
    }
}

#[test]
fn unknown_extra_parameter_fails_with_lql104_across_all_interfaces() {
    let mut case = ParityCase::new("unknown_param", "from events | take 1", Target::PostgreSQL);
    case.parameters = json!({"unused": {"type": "string", "value": "x"}});
    case.cli_params = vec![("--param", "unused=x")];
    assert_failure_parity(&case, "LQL104");
}

#[test]
fn custom_schema_valid_invalid_and_parse_error_match_across_all_interfaces() {
    let schema = custom_audit_schema();
    let policy = json!({"allowed_sources": ["audit"]});

    // 1. Valid query against custom schema
    for target in Target::ALL {
        let mut case = ParityCase::new(
            "custom_schema_valid",
            "from audit | where actor = $actor | project message",
            target,
        );
        case.schema = schema.clone();
        case.policy = policy.clone();
        case.parameters = json!({"actor": {"type": "string", "value": "alice"}});
        case.cli_params = vec![("--param", "actor=alice")];

        let plan = assert_success_parity(&case);
        assert!(plan.sql.contains("audit_rows"), "sql={}", plan.sql);
    }

    // 2. Unknown field in custom schema -> LQL102
    let mut unknown_field = ParityCase::new(
        "custom_schema_unknown_field",
        "from audit | project missing_col",
        Target::PostgreSQL,
    );
    unknown_field.schema = schema.clone();
    unknown_field.policy = policy.clone();
    let diags = assert_failure_parity(&unknown_field, "LQL102");
    let span = diags[0].primary_span.unwrap();
    assert_eq!(&unknown_field.query[span.start..span.end], "missing_col");

    // 3. Syntax error WITH custom schema -> compile_failed / check_failed with structured diagnostics
    let mut syntax_error = ParityCase::new(
        "custom_schema_syntax_error",
        "from audit | where =",
        Target::DuckDB,
    );
    syntax_error.schema = schema;
    syntax_error.policy = policy;
    let diags = assert_failure_parity(&syntax_error, "LQL003");
    assert!(
        diags[0].primary_span.is_some(),
        "syntax error with custom schema must carry a byte span"
    );
}

#[test]
fn policy_restrictions_match_across_all_interfaces() {
    // Sensitive field -> LQL120
    let mut sensitive = ParityCase::new(
        "policy_sensitive",
        "from events | project message",
        Target::PostgreSQL,
    );
    sensitive.policy = json!({"sensitive_fields": ["message"]});
    assert_failure_parity(&sensitive, "LQL120");

    // Disallowed field -> LQL121
    let mut disallowed_field = ParityCase::new(
        "policy_disallowed_field",
        "from events | project service",
        Target::DuckDB,
    );
    disallowed_field.policy = json!({"allowed_fields": ["event_id"]});
    assert_failure_parity(&disallowed_field, "LQL121");

    // Disallowed source -> LQL110
    let mut disallowed_source = ParityCase::new(
        "policy_disallowed_source",
        "from events | project service",
        Target::ClickHouse,
    );
    disallowed_source.policy = json!({"allowed_sources": ["traces"]});
    assert_failure_parity(&disallowed_source, "LQL110");

    // Max parameters exceeded -> LQL122
    let mut max_params = ParityCase::new(
        "policy_max_parameters",
        "from events | where event_id = $a or service = $b",
        Target::PostgreSQL,
    );
    max_params.policy = json!({"max_parameters": 1});
    max_params.parameters = json!({
        "a": {"type": "string", "value": "e1"},
        "b": {"type": "string", "value": "api"}
    });
    max_params.cli_params = vec![("--param", "a=e1"), ("--param", "b=api")];
    assert_failure_parity(&max_params, "LQL122");
}

fn assert_option_validation_failure_parity(
    case: &ParityCase<'_>,
    expected_code: &str,
    check_cli: bool,
) -> Vec<Diagnostic> {
    let options = case.compile_options();

    // 1. Rust API
    let rust_compile_err = compile_with_options(case.query, &options)
        .expect_err(&format!("Rust compile should fail for {}", case.name));
    let rust_check_err = check_with_options(case.query, &options)
        .expect_err(&format!("Rust check should fail for {}", case.name));
    assert_eq!(
        rust_compile_err.diagnostics, rust_check_err.diagnostics,
        "Rust compile vs check diagnostic drift for {}",
        case.name
    );
    assert_eq!(
        rust_compile_err.diagnostics[0].code, expected_code,
        "unexpected diagnostic code for {}: {:?}",
        case.name, rust_compile_err.diagnostics
    );

    // 2. CLI compile + check (when the payload can be passed via CLI flags)
    if check_cli {
        let (cli_compile_ok, cli_compile_body) = run_cli_json("compile", case);
        assert!(!cli_compile_ok, "CLI compile should fail for {}", case.name);
        assert_eq!(cli_compile_body["ok"], false);
        let cli_compile_diags: Vec<Diagnostic> =
            serde_json::from_value(cli_compile_body["diagnostics"].clone()).unwrap();
        assert_eq!(
            cli_compile_diags, rust_compile_err.diagnostics,
            "CLI compile diagnostic drift for {}",
            case.name
        );

        let (cli_check_ok, cli_check_body) = run_cli_json("check", case);
        assert!(!cli_check_ok, "CLI check should fail for {}", case.name);
        assert_eq!(cli_check_body["ok"], false);
        let cli_check_diags: Vec<Diagnostic> =
            serde_json::from_value(cli_check_body["diagnostics"].clone()).unwrap();
        assert_eq!(
            cli_check_diags, rust_compile_err.diagnostics,
            "CLI check diagnostic drift for {}",
            case.name
        );
    }

    // 3. JSON-RPC compile + check
    let rpc_compile = run_rpc("compile", case);
    assert_eq!(
        rpc_compile["error"]["code"], "invalid_params",
        "RPC compile error code mismatch for {}: {rpc_compile}",
        case.name
    );
    let rpc_compile_diags: Vec<Diagnostic> =
        serde_json::from_value(rpc_compile["error"]["diagnostics"].clone()).unwrap();
    assert_eq!(
        rpc_compile_diags, rust_compile_err.diagnostics,
        "RPC compile diagnostic drift for {}",
        case.name
    );

    let rpc_check = run_rpc("check", case);
    assert_eq!(
        rpc_check["error"]["code"], "invalid_params",
        "RPC check error code mismatch for {}: {rpc_check}",
        case.name
    );
    let rpc_check_diags: Vec<Diagnostic> =
        serde_json::from_value(rpc_check["error"]["diagnostics"].clone()).unwrap();
    assert_eq!(
        rpc_check_diags, rust_compile_err.diagnostics,
        "RPC check diagnostic drift for {}",
        case.name
    );

    // 4. WASM adapter compile + check
    let wasm_opts = case.wasm_options_json();
    let wasm_compile_diags = wasm_compile_value(case.query, &wasm_opts)
        .expect_err(&format!("WASM compile should fail for {}", case.name));
    assert_eq!(
        wasm_compile_diags, rust_compile_err.diagnostics,
        "WASM compile diagnostic drift for {}",
        case.name
    );

    let wasm_check_diags = wasm_check_value(case.query, &wasm_opts)
        .expect_err(&format!("WASM check should fail for {}", case.name));
    assert_eq!(
        wasm_check_diags, rust_compile_err.diagnostics,
        "WASM check diagnostic drift for {}",
        case.name
    );

    rust_compile_err.diagnostics
}

#[test]
fn malformed_scopes_fail_closed_with_lql200_across_all_interfaces() {
    let malformed_scopes: Vec<(&str, Value)> = vec![
        ("scope_string", json!("acme")),
        ("scope_array", json!(["acme"])),
        ("scope_number", json!(42)),
        ("scope_bool", json!(true)),
        (
            "scope_unknown_key",
            json!({"collector": "acme", "env": "prod"}),
        ),
        ("scope_non_string_value", json!({"collector": 123})),
        ("scope_blank_collector", json!({"collector": "   "})),
        (
            "scope_whitespace_environment",
            json!({"collector": "acme", "environment": "   "}),
        ),
        ("scope_empty_object", json!({})),
        (
            "scope_empty_env_without_collector",
            json!({"environment": ""}),
        ),
        (
            "scope_null_fields_only",
            json!({"collector": null, "environment": null}),
        ),
    ];

    for (name, scope) in malformed_scopes {
        let mut case = ParityCase::new(name, "from events | take 5", Target::DuckDB);
        case.scope = scope;
        assert_option_validation_failure_parity(&case, "LQL200", true);
    }
}

#[test]
fn non_object_parameters_fail_closed_with_lql200_before_max_parameters() {
    let non_object_params: Vec<(&str, Value)> = vec![
        ("params_array", json!(["a", "b"])),
        ("params_string", json!("raw")),
        ("params_number", json!(123)),
        ("params_bool", json!(true)),
    ];

    for (name, params) in non_object_params {
        let mut case = ParityCase::new(name, "from events | take 5", Target::DuckDB);
        case.policy = json!({"max_parameters": 1});
        case.parameters = params.clone();
        assert_option_validation_failure_parity(&case, "LQL200", false);

        // Rust explain_query_with_parameters
        let mut analysis_opts = AnalysisOptions::duckdb();
        analysis_opts.policy.max_parameters = Some(1);
        let explain_err =
            lql::explain::explain_query_with_parameters(case.query, &analysis_opts, &params)
                .expect_err(&format!("Rust explain should reject {name}"));
        assert_eq!(explain_err.diagnostics[0].code, "LQL200");

        // JSON-RPC explain
        let rpc_explain = run_rpc("explain", &case);
        assert_eq!(
            rpc_explain["error"]["code"], "invalid_params",
            "RPC explain error code mismatch for {name}: {rpc_explain}"
        );
        assert_eq!(rpc_explain["error"]["diagnostics"][0]["code"], "LQL200");
    }
}

#[test]
fn valid_loza_scopes_preserve_expected_predicates_across_all_interfaces() {
    let query = "from events | project service | take 5";

    // 1. Unscoped (scope: null)
    let unscoped = ParityCase::new("loza_scope_null", query, Target::DuckDB);
    let plan = assert_success_parity(&unscoped);
    assert!(!plan.sql.contains("\"collector\""), "sql={}", plan.sql);
    assert!(!plan.sql.contains("\"environment\""), "sql={}", plan.sql);

    // 2. Collector only
    let mut collector_only = ParityCase::new("loza_scope_collector_only", query, Target::DuckDB);
    collector_only.scope = json!({"collector": "acme"});
    let plan = assert_success_parity(&collector_only);
    assert!(plan.sql.contains("\"collector\""), "sql={}", plan.sql);
    assert!(!plan.sql.contains("\"environment\""), "sql={}", plan.sql);
    assert!(plan.parameters.iter().any(|p| p.value == json!("acme")));

    // 3. Collector + environment
    let mut both = ParityCase::new("loza_scope_collector_and_env", query, Target::DuckDB);
    both.scope = json!({"collector": "acme", "environment": "prod"});
    let plan = assert_success_parity(&both);
    assert!(plan.sql.contains("\"collector\""), "sql={}", plan.sql);
    assert!(plan.sql.contains("\"environment\""), "sql={}", plan.sql);
    assert!(plan.parameters.iter().any(|p| p.value == json!("acme")));
    assert!(plan.parameters.iter().any(|p| p.value == json!("prod")));

    // 4. Collector + exact empty string environment (omits environment predicate)
    let mut empty_env = ParityCase::new("loza_scope_collector_empty_env", query, Target::DuckDB);
    empty_env.scope = json!({"collector": "acme", "environment": ""});
    let plan = assert_success_parity(&empty_env);
    assert!(plan.sql.contains("\"collector\""), "sql={}", plan.sql);
    assert!(!plan.sql.contains("\"environment\""), "sql={}", plan.sql);
    assert!(plan.parameters.iter().any(|p| p.value == json!("acme")));

    // 5. Loza zero-value LQLScope{} serializes as {"collector": ""}; remains fail-closed
    // by emitting a collector = '' predicate rather than running unscoped.
    let mut empty_collector =
        ParityCase::new("loza_scope_zero_value_collector", query, Target::DuckDB);
    empty_collector.scope = json!({"collector": ""});
    let plan = assert_success_parity(&empty_collector);
    assert!(plan.sql.contains("\"collector\""), "sql={}", plan.sql);
    assert!(!plan.sql.contains("\"environment\""), "sql={}", plan.sql);
    assert!(plan.parameters.iter().any(|p| p.value == json!("")));
}

#[test]
fn explain_rejects_unknown_parameter_keys_with_lql104_matching_compile() {
    let query = "from events | take 1";
    let params = json!({"unused": {"type": "string", "value": "x"}});

    let mut compile_opts = CompileOptions::duckdb();
    compile_opts.parameters = params.clone();
    let compile_err = compile_with_options(query, &compile_opts).expect_err("compile should fail");
    assert_eq!(compile_err.diagnostics[0].code, "LQL104");

    let analysis_opts = AnalysisOptions::duckdb();
    let explain_err = lql::explain::explain_query_with_parameters(query, &analysis_opts, &params)
        .expect_err("Rust explain should fail on unknown parameter");
    assert_eq!(explain_err.diagnostics, compile_err.diagnostics);

    let mut case = ParityCase::new("explain_unknown_param", query, Target::DuckDB);
    case.parameters = params;
    let rpc_explain = run_rpc("explain", &case);
    assert_eq!(rpc_explain["error"]["code"], "explain_failed");
    let rpc_diags: Vec<Diagnostic> =
        serde_json::from_value(rpc_explain["error"]["diagnostics"].clone()).unwrap();
    assert_eq!(rpc_diags, compile_err.diagnostics);
}
