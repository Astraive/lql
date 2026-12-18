use lql::compiler::{render_with_limits, render_with_structural_limits, RenderLimits};
use lql::error::DiagnosticBundle;
use lql::ir;
use lql::lexer::Lexer;
use lql::limits::CompileLimits;
use lql::optimize;
use lql::parser::Parser;
use lql::protocol::serve_stdio;
use lql::{
    compile_to_clickhouse, compile_to_duckdb, compile_to_postgres, compile_with_policy,
    render_query, render_query_with_options, validate_query, AnalysisOptions, CompiledQuery,
    QueryPolicy, Schema, Target,
};
use serde_json::{json, Value};
use std::io::Cursor;
use std::time::Instant;

fn compile_with_relaxed_parser_limits(
    query: &str,
    target: Target,
    max_depth: usize,
    max_stages: usize,
) -> Result<CompiledQuery, DiagnosticBundle> {
    let lex_limits = CompileLimits {
        max_query_bytes: usize::MAX,
        max_tokens: usize::MAX,
        ..CompileLimits::default()
    };
    let tokens = Lexer::with_limits(query, lex_limits)
        .tokenize()
        .map_err(|err| DiagnosticBundle::one(err.diagnostic()))?;
    let pipeline = Parser::with_max_depth(tokens, max_depth)
        .with_max_stages(max_stages)
        .parse()
        .map_err(|err| DiagnosticBundle::one(err.diagnostic()))?;
    let options = match target {
        Target::DuckDB => AnalysisOptions::duckdb(),
        Target::ClickHouse => AnalysisOptions::clickhouse(),
        Target::PostgreSQL => AnalysisOptions::postgres(),
    };
    let typed = ir::analyze_with_structural_limits(&pipeline, &options, max_stages, max_depth)?;
    let optimized = optimize::optimize(&typed);
    render_with_structural_limits(
        &optimized,
        target,
        RenderLimits::from_policy(&options.policy),
        max_stages,
        max_depth,
    )
}

fn rpc_compile_with_parameters(
    query: &str,
    target: &str,
    policy: Option<Value>,
    parameters: Option<Value>,
) -> Value {
    let mut params = json!({"query": query, "target": target});
    if let Some(policy) = policy {
        params["policy"] = policy;
    }
    if let Some(parameters) = parameters {
        params["parameters"] = parameters;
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

fn rpc_compile(query: &str, target: &str, policy: Option<Value>) -> Value {
    rpc_compile_with_parameters(query, target, policy, None)
}

#[test]
fn long_add_chain_2000_compiles_quickly_without_quadratic_blowup() {
    let expr = std::iter::repeat_n("1", 2_000)
        .collect::<Vec<_>>()
        .join(" + ");
    let query = format!("from events | extend total = {expr} | project total");

    for target in Target::ALL {
        let start = Instant::now();
        let plan = compile_with_relaxed_parser_limits(&query, target, 4_096, 64)
            .expect("2,000-term add chain must compile");
        let elapsed = start.elapsed();
        assert_eq!(plan.parameters.len(), 2_000);
        if !cfg!(debug_assertions) {
            assert!(
                elapsed.as_millis() < 50,
                "long_add_chain_2000 took {:?} on {:?}",
                elapsed,
                target
            );
        }
    }
}

#[test]
fn long_or_chain_2000_compiles_quickly_without_quadratic_blowup() {
    let terms = std::iter::repeat_n(r#"level = "error""#, 2_000)
        .collect::<Vec<_>>()
        .join(" or ");
    let query = format!("from events | where {terms}");

    for target in Target::ALL {
        let start = Instant::now();
        let plan = compile_with_relaxed_parser_limits(&query, target, 4_096, 64)
            .expect("2,000-term or chain must compile");
        let elapsed = start.elapsed();
        assert_eq!(plan.parameters.len(), 2_000);
        if !cfg!(debug_assertions) {
            assert!(
                elapsed.as_millis() < 50,
                "long_or_chain_2000 took {:?} on {:?}",
                elapsed,
                target
            );
        }
    }
}

#[test]
fn long_and_chain_10000_returns_deterministic_budget_error_fast() {
    let terms = std::iter::repeat_n(r#"level = "error""#, 10_000)
        .collect::<Vec<_>>()
        .join(" and ");
    let query = format!("from events | where {terms}");
    assert!(query.len() > 200_000);

    for target in Target::ALL {
        let start = Instant::now();
        let err = render_query(&query, target)
            .expect_err("10,000-term and chain must hit default token budget");
        let elapsed = start.elapsed();
        assert_eq!(err.diagnostics[0].code, "LQL006");
        if !cfg!(debug_assertions) {
            assert!(
                elapsed.as_millis() < 100,
                "long_and_chain_10000 default parse took {:?} on {:?}",
                elapsed,
                target
            );
        }

        let start = Instant::now();
        let err = compile_with_relaxed_parser_limits(&query, target, 16_384, 64)
            .expect_err("10,000-term and chain must hit AST node complexity budget");
        let elapsed = start.elapsed();
        assert_eq!(err.diagnostics[0].code, "LQL125");
        if !cfg!(debug_assertions) {
            assert!(
                elapsed.as_millis() < 100,
                "long_and_chain_10000 AST budget took {:?} on {:?}",
                elapsed,
                target
            );
        }
    }

    assert!(compile_to_duckdb(&query).is_err());
    assert!(compile_to_clickhouse(&query).is_err());
    assert!(compile_to_postgres(&query).is_err());
    assert!(validate_query(&query).is_err());
}

#[test]
fn nested_isempty_22_fails_fast_with_type_error() {
    let mut expr = "message".to_string();
    for _ in 0..22 {
        expr = format!("isempty({expr})");
    }
    let query = format!("from events | where {expr}");
    assert!(query.len() < 500);

    for target in Target::ALL {
        let start = Instant::now();
        let err = render_query(&query, target)
            .expect_err("nested isempty(isempty(...)) must fail type checking");
        let elapsed = start.elapsed();
        assert_eq!(err.diagnostics[0].code, "LQL103");
        assert!(err.diagnostics[0].message.contains("string argument"));
        if !cfg!(debug_assertions) {
            assert!(
                elapsed.as_millis() < 5,
                "nested_isempty_22 took {:?} on {:?}",
                elapsed,
                target
            );
        }
    }
}

#[test]
fn nested_between_18_fails_fast_with_type_error() {
    let mut expr = "duration_ms".to_string();
    for _ in 0..18 {
        expr = format!("({expr} between 1 and 2)");
    }
    let query = format!("from events | where {expr}");
    assert!(query.len() < 500);

    for target in Target::ALL {
        let start = Instant::now();
        let err = render_query(&query, target)
            .expect_err("nested between returning bool must fail type checking");
        let elapsed = start.elapsed();
        assert_eq!(err.diagnostics[0].code, "LQL103");
        assert!(err.diagnostics[0]
            .message
            .contains("compatible comparable types"));
        if !cfg!(debug_assertions) {
            assert!(
                elapsed.as_millis() < 5,
                "nested_between_18 took {:?} on {:?}",
                elapsed,
                target
            );
        }
    }
}

#[test]
fn many_extend_stages_500_compiles_in_linear_time_and_bounded_memory() {
    let stages = (0..500)
        .map(|i| {
            if i == 0 {
                "extend c0 = 0".to_string()
            } else {
                format!("extend c{i} = c{} + 1", i - 1)
            }
        })
        .collect::<Vec<_>>()
        .join(" | ");
    let query = format!("from events | {stages} | project c0, c499");

    for target in Target::ALL {
        let start = Instant::now();
        let plan = compile_with_relaxed_parser_limits(&query, target, 128, 1_024)
            .expect("500-stage extend pipeline must compile");
        let elapsed = start.elapsed();
        assert_eq!(plan.parameters.len(), 500);
        assert!(
            plan.sql.len() < 64 * 1024,
            "500-stage extend SQL should stay compact, got {} bytes",
            plan.sql.len()
        );
        assert!(plan.sql.contains("SELECT q.*, "));
        if !cfg!(debug_assertions) {
            assert!(
                elapsed.as_millis() < 100,
                "many_extend_stages_500 took {:?} on {:?}",
                elapsed,
                target
            );
        }
    }
}

#[test]
fn cross_dialect_single_evaluation_sql_for_between_isempty_isnotempty_and_extend() {
    for target in Target::ALL {
        // BETWEEN & NOT BETWEEN (including NULL bounds)
        let between = render_query("from events | where duration_ms between 10 and 20", target)
            .expect("valid between");
        assert_eq!(between.parameters.len(), 2);
        assert!(between.sql.contains("BETWEEN"));
        assert!(!between.sql.contains(">="));

        let not_between = render_query(
            "from events | where duration_ms not between 10 and 20",
            target,
        )
        .expect("valid not between");
        assert_eq!(not_between.parameters.len(), 2);
        assert!(not_between.sql.contains("NOT BETWEEN"));

        let null_between = render_query(
            "from events | where duration_ms between null and 20",
            target,
        )
        .expect("null bound in between is allowed");
        assert_eq!(null_between.parameters.len(), 1);
        assert!(null_between.sql.contains("BETWEEN NULL AND"));

        let dynamic_between =
            render_query("from events | where attrs.latency between 1 and 50", target)
                .expect("dynamic column in between is allowed");
        assert_eq!(dynamic_between.parameters.len(), 2);

        // isempty & isnotempty (string, dynamic, null)
        let msg_ident = lql::escape::quote_identifier("message", target);
        let isempty =
            render_query("from events | where isempty(message)", target).expect("isempty(string)");
        assert!(isempty
            .sql
            .contains(&format!("(COALESCE(q.{msg_ident}, '') = '')")));
        assert_eq!(isempty.parameters.len(), 0);

        let tag_expr = match target {
            Target::DuckDB => "json_extract_string(q.\"attrs\", '$.tag')",
            Target::ClickHouse => "JSONExtract(q.`attrs`, 'tag', 'Nullable(String)')",
            Target::PostgreSQL => "(q.\"attrs\"::jsonb #>> ARRAY['tag'])",
        };
        let isnotempty = render_query("from events | where isnotempty(attrs.tag)", target)
            .expect("isnotempty(dynamic)");
        assert!(
            isnotempty
                .sql
                .contains(&format!("(COALESCE({tag_expr}, '') != '')")),
            "unexpected SQL for {target:?}: {}",
            isnotempty.sql
        );

        let null_isempty =
            render_query("from events | where isempty(null)", target).expect("isempty(null)");
        assert_eq!(null_isempty.parameters.len(), 0);
        assert!(null_isempty.sql.contains("(COALESCE(NULL, '') = '')"));

        // Extend append vs replacement
        let extend_append =
            render_query(r#"from events | extend extra = "v1""#, target).expect("extend append");
        assert!(extend_append.sql.contains("SELECT q.*, "));
        assert_eq!(extend_append.parameters.len(), 1);

        let extend_replace =
            render_query(r#"from events | extend service = "v2""#, target).expect("extend replace");
        assert!(!extend_replace.sql.contains("SELECT q.*, "));
        assert_eq!(extend_replace.parameters.len(), 1);
    }

    // Invalid types rejected cleanly
    assert!(render_query("from events | where isempty(duration_ms)", Target::DuckDB).is_err());
    assert!(render_query("from events | where isnotempty(true)", Target::DuckDB).is_err());
    assert!(render_query(
        "from events | where true between false and true",
        Target::DuckDB
    )
    .is_err());
    assert!(render_query(
        r#"from events | where "abc" between 1 and 10"#,
        Target::DuckDB
    )
    .is_err());
}

#[test]
fn render_budgets_enforced_across_rust_policy_and_rpc_entry_points() {
    // 1. max_sql_bytes via render_query_with_options, compile_with_policy, and RPC
    let small_sql_policy = QueryPolicy {
        max_sql_bytes: Some(40),
        ..QueryPolicy::default()
    };
    let err = render_query_with_options(
        r#"from events | where service = "checkout" and level = "error""#,
        Target::DuckDB,
        &Value::Null,
        &Value::Null,
        Schema::default_for(Target::DuckDB),
        small_sql_policy.clone(),
    )
    .expect_err("must reject SQL exceeding max_sql_bytes");
    assert_eq!(err.diagnostics[0].code, "LQL124");

    let compile_err = compile_with_policy(
        r#"from events | where service = "checkout" and level = "error""#,
        Target::PostgreSQL,
        &Value::Null,
        &Value::Null,
        Schema::default_for(Target::PostgreSQL),
        small_sql_policy,
    )
    .expect_err("compile_with_policy must reject SQL exceeding max_sql_bytes");
    assert!(compile_err.to_string().contains("LQL124"));

    let rpc = rpc_compile(
        r#"from events | where service = "checkout" and level = "error""#,
        "clickhouse",
        Some(json!({"max_sql_bytes": 40})),
    );
    assert_eq!(rpc["error"]["code"], "compile_failed");
    assert_eq!(rpc["error"]["diagnostics"][0]["code"], "LQL124");

    // 2. max_parameters for supplied parameter keys via render_query_with_options and RPC
    let small_param_policy = QueryPolicy {
        max_parameters: Some(2),
        ..QueryPolicy::default()
    };
    let three_params = json!({
        "a": {"type": "int", "value": 1},
        "b": {"type": "int", "value": 10},
        "c": {"type": "int", "value": 5},
    });
    let err = render_query_with_options(
        "from events | where duration_ms > $a and duration_ms < $b and duration_ms != $c",
        Target::PostgreSQL,
        &three_params,
        &Value::Null,
        Schema::default_for(Target::PostgreSQL),
        small_param_policy,
    )
    .expect_err("must reject supplied parameters exceeding max_parameters");
    assert_eq!(err.diagnostics[0].code, "LQL122");

    let rpc = rpc_compile_with_parameters(
        "from events | where duration_ms > $a and duration_ms < $b and duration_ms != $c",
        "duckdb",
        Some(json!({"max_parameters": 2})),
        Some(three_params),
    );
    assert_eq!(rpc["error"]["code"], "compile_failed");
    assert_eq!(rpc["error"]["diagnostics"][0]["code"], "LQL122");

    // 3. max_ast_nodes via policy & RPC
    let small_ast_policy = QueryPolicy {
        max_ast_nodes: Some(5),
        ..QueryPolicy::default()
    };
    let err = render_query_with_options(
        "from events | where duration_ms > 1 and duration_ms < 10",
        Target::DuckDB,
        &Value::Null,
        &Value::Null,
        Schema::default_for(Target::DuckDB),
        small_ast_policy,
    )
    .expect_err("must reject AST exceeding max_ast_nodes");
    assert_eq!(err.diagnostics[0].code, "LQL125");

    let rpc = rpc_compile(
        "from events | where duration_ms > 1 and duration_ms < 10",
        "postgres",
        Some(json!({"max_ast_nodes": 5})),
    );
    assert_eq!(rpc["error"]["code"], "compile_failed");
    assert_eq!(rpc["error"]["diagnostics"][0]["code"], "LQL125");

    // 4. Direct render_with_limits check
    let typed = lql::analyze_source(
        "from events | where duration_ms > 1 and duration_ms < 10",
        &AnalysisOptions::duckdb(),
    )
    .unwrap();
    let err = render_with_limits(
        &typed,
        Target::DuckDB,
        RenderLimits {
            max_sql_bytes: 16 * 1024,
            max_parameters: 1,
        },
    )
    .expect_err("render_with_limits must enforce parameter cap");
    assert_eq!(err.diagnostics[0].code, "LQL122");

    // 5. Zero limits rejected in QueryPolicy::from_value
    assert!(QueryPolicy::from_value(&json!({"max_sql_bytes": 0})).is_err());
    assert!(QueryPolicy::from_value(&json!({"max_ast_nodes": 0})).is_err());
}
