#![cfg(not(target_arch = "wasm32"))]

use lql::ast::{AggregateNodeSpans, ExprNodeSpans, NodeSpans, StatementNodeSpans};
use lql::protocol::serve_stdio;
use lql::{
    analyze_source, parse, parse_diagnostics, parse_spanned, parse_with_max_depth,
    parse_with_node_spans, render_query, validate_query_diagnostics, AnalysisOptions,
    DiagnosticBundle, Span, Target, DEFAULT_MAX_DEPTH,
};
use proptest::prelude::*;
use std::io::Cursor;

fn assert_span_valid(input: &str, span: Span, context: &str) {
    assert!(
        span.start <= span.end,
        "{context}: span start ({}) > end ({}) for input {:?}",
        span.start,
        span.end,
        input
    );
    assert!(
        span.end <= input.len(),
        "{context}: span end ({}) > input.len() ({}) for input {:?}",
        span.end,
        input.len(),
        input
    );
    assert!(
        input.is_char_boundary(span.start),
        "{context}: span start ({}) is not a UTF-8 char boundary in {:?}",
        span.start,
        input
    );
    assert!(
        input.is_char_boundary(span.end),
        "{context}: span end ({}) is not a UTF-8 char boundary in {:?}",
        span.end,
        input
    );
}

fn assert_expr_spans_valid(input: &str, expr: &ExprNodeSpans) {
    assert_span_valid(input, expr.span, "expr.span");
    if let Some(name) = expr.name {
        assert_span_valid(input, name, "expr.name");
    }
    if let Some(alias) = expr.alias {
        assert_span_valid(input, alias, "expr.alias");
    }
    for child in &expr.children {
        assert_expr_spans_valid(input, child);
    }
}

fn assert_agg_spans_valid(input: &str, agg: &AggregateNodeSpans) {
    assert_span_valid(input, agg.span, "agg.span");
    assert_span_valid(input, agg.function, "agg.function");
    if let Some(arg) = &agg.argument {
        assert_expr_spans_valid(input, arg);
    }
    if let Some(alias) = agg.alias {
        assert_span_valid(input, alias, "agg.alias");
    }
}

fn assert_stmt_spans_valid(input: &str, stmt: &StatementNodeSpans) {
    assert_span_valid(input, stmt.span, "stmt.span");
    if let Some(source) = stmt.source {
        assert_span_valid(input, source, "stmt.source");
    }
    for expr in &stmt.expressions {
        assert_expr_spans_valid(input, expr);
    }
    for agg in &stmt.aggregations {
        assert_agg_spans_valid(input, agg);
    }
}

fn assert_node_spans_valid(input: &str, node_spans: &NodeSpans) {
    for stmt in &node_spans.statements {
        assert_stmt_spans_valid(input, stmt);
    }
}

fn assert_bundle_spans_valid(input: &str, bundle: &DiagnosticBundle, context: &str) {
    for diag in &bundle.diagnostics {
        if let Some(span) = diag.primary_span {
            assert_span_valid(input, span, context);
        }
        for label in &diag.labels {
            assert_span_valid(input, label.span, context);
        }
    }
}

fn exercise_all_surfaces(input: &str) {
    match parse(input) {
        Ok(_) => {}
        Err(err) => {
            if let Some(span) = err.diagnostic().primary_span {
                assert_span_valid(input, span, "parse error");
            }
        }
    }

    if let Ok(spanned) = parse_spanned(input) {
        for &span in &spanned.token_spans {
            assert_span_valid(input, span, "token_span");
        }
        for &span in &spanned.statement_spans {
            assert_span_valid(input, span, "statement_span");
        }
    }

    match parse_with_node_spans(input) {
        Ok(parsed) => {
            for &span in &parsed.token_spans {
                assert_span_valid(input, span, "node token_span");
            }
            for &span in &parsed.statement_spans {
                assert_span_valid(input, span, "node statement_span");
            }
            assert_node_spans_valid(input, &parsed.node_spans);
        }
        Err(err) => {
            if let Some(span) = err.diagnostic().primary_span {
                assert_span_valid(input, span, "parse_with_node_spans error");
            }
        }
    }

    if let Err(bundle) = parse_diagnostics(input) {
        assert_bundle_spans_valid(input, &bundle, "parse_diagnostics");
    }

    for (target, options) in [
        (Target::DuckDB, AnalysisOptions::duckdb()),
        (Target::ClickHouse, AnalysisOptions::clickhouse()),
        (Target::PostgreSQL, AnalysisOptions::postgres()),
    ] {
        if let Err(bundle) = analyze_source(input, &options) {
            assert_bundle_spans_valid(input, &bundle, "analyze_source");
        }
        match render_query(input, target) {
            Ok(compiled) => {
                assert!(!compiled.sql.is_empty(), "rendered SQL must be non-empty");
            }
            Err(bundle) => {
                assert_bundle_spans_valid(input, &bundle, "render_query");
            }
        }
    }

    if let Err(bundle) = validate_query_diagnostics(input) {
        assert_bundle_spans_valid(input, &bundle, "validate_query_diagnostics");
    }
}

fn arb_source() -> impl Strategy<Value = &'static str> {
    prop_oneof![Just("events"), Just("traces"), Just("incidents")]
}

fn arb_column() -> impl Strategy<Value = &'static str> {
    prop_oneof![
        Just("level"),
        Just("service"),
        Just("event"),
        Just("message"),
        Just("duration_ms"),
        Just("timestamp"),
        Just("region"),
        Just("status_code"),
    ]
}

fn arb_string_lit() -> impl Strategy<Value = String> {
    prop_oneof![
        Just("\"error\"".to_string()),
        Just("\"info\"".to_string()),
        Just("\"checkout\"".to_string()),
        Just("\"日本語🚀\"".to_string()),
        Just("\"\"".to_string()),
    ]
}

fn arb_leaf_expr() -> impl Strategy<Value = String> {
    prop_oneof![
        arb_column().prop_map(str::to_string),
        arb_string_lit(),
        (-10_000i64..10_000i64).prop_map(|n| n.to_string()),
        Just("true".to_string()),
        Just("false".to_string()),
        Just("null".to_string()),
    ]
}

fn arb_expr() -> impl Strategy<Value = String> {
    arb_leaf_expr().prop_recursive(4, 32, 3, |inner| {
        prop_oneof![
            (inner.clone(), inner.clone()).prop_map(|(a, b)| format!("({a} = {b})")),
            (inner.clone(), inner.clone()).prop_map(|(a, b)| format!("({a} != {b})")),
            (inner.clone(), inner.clone()).prop_map(|(a, b)| format!("({a} and {b})")),
            (inner.clone(), inner.clone()).prop_map(|(a, b)| format!("({a} or {b})")),
            (inner.clone(), inner.clone()).prop_map(|(a, b)| format!("({a} + {b})")),
            (inner.clone(), inner.clone()).prop_map(|(a, b)| format!("({a} * {b})")),
            inner.clone().prop_map(|a| format!("not ({a})")),
            (inner.clone(), inner.clone(), inner.clone())
                .prop_map(|(v, lo, hi)| format!("{v} between {lo} and {hi}")),
            (inner.clone(), prop::collection::vec(inner.clone(), 1..4))
                .prop_map(|(v, list)| format!("{v} in ({})", list.join(", "))),
            inner.prop_map(|a| format!("lower({a})")),
        ]
    })
}

fn arb_stage() -> impl Strategy<Value = String> {
    prop_oneof![
        arb_expr().prop_map(|e| format!("where {e}")),
        prop::collection::vec(arb_column(), 1..4)
            .prop_map(|cols| format!("project {}", cols.join(", "))),
        (arb_column(), prop_oneof![Just("asc"), Just("desc")])
            .prop_map(|(col, ord)| format!("sort {col} {ord}")),
        (1usize..500).prop_map(|n| format!("limit {n}")),
        (0usize..100).prop_map(|n| format!("offset {n}")),
        arb_column().prop_map(|col| format!("distinct {col}")),
        arb_column().prop_map(|col| format!("summarize count() by {col}")),
        (1usize..20, arb_column()).prop_map(|(n, col)| format!("top {n} by {col} desc")),
        Just("timeseries 5m".to_string()),
    ]
}

fn arb_query() -> impl Strategy<Value = String> {
    (arb_source(), prop::collection::vec(arb_stage(), 0..5)).prop_map(|(src, stages)| {
        if stages.is_empty() {
            format!("from {src}")
        } else {
            format!("from {src} | {}", stages.join(" | "))
        }
    })
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 64,
        failure_persistence: None,
        .. ProptestConfig::default()
    })]

    #[test]
    fn arbitrary_utf8_never_panics_and_preserves_span_invariants(input in "\\PC{0,256}") {
        exercise_all_surfaces(&input);
    }

    #[test]
    fn generated_lql_queries_preserve_invariants_and_determinism(query in arb_query()) {
        exercise_all_surfaces(&query);

        // Rendering must be deterministic across repeated invocations.
        for target in Target::ALL {
            let first = render_query(&query, target);
            let second = render_query(&query, target);
            prop_assert_eq!(first, second);
        }
    }

    #[test]
    fn nested_parentheses_respect_depth_limit(depth in 1usize..(DEFAULT_MAX_DEPTH + 32)) {
        let query = format!(
            "from events | where {}1{}",
            "(".repeat(depth),
            ")".repeat(depth)
        );
        let result = parse_with_max_depth(&query, DEFAULT_MAX_DEPTH);
        if depth >= DEFAULT_MAX_DEPTH {
            prop_assert!(result.is_err());
        } else {
            prop_assert!(result.is_ok());
        }
        exercise_all_surfaces(&query);
    }

    #[test]
    fn nested_expressions_never_panic(expr in arb_expr()) {
        let query = format!("from events | where {expr}");
        exercise_all_surfaces(&query);
    }

    #[test]
    fn protocol_serve_stdio_handles_arbitrary_bytes(bytes in prop::collection::vec(any::<u8>(), 0..512)) {
        let mut output = Vec::new();
        let res = serve_stdio(Cursor::new(bytes), &mut output);
        prop_assert!(res.is_ok());
        let text = String::from_utf8(output).expect("protocol responses must be valid UTF-8");
        for line in text.lines() {
            let parsed: Result<serde_json::Value, _> = serde_json::from_str(line);
            prop_assert!(parsed.is_ok(), "invalid JSON response line: {}", line);
        }
    }
}
