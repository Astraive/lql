#![cfg(not(target_arch = "wasm32"))]

use lql::ast::{AggregateNodeSpans, ExprNodeSpans, NodeSpans, StatementNodeSpans};
use lql::protocol::serve_stdio;
use lql::{
    analyze_source, parse, parse_diagnostics, parse_spanned, parse_with_node_spans, render_query,
    validate_query_diagnostics, AnalysisOptions, DiagnosticBundle, Span, Target,
};
use serde_json::json;
use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};

fn collect_corpus_files(dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let entries = fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("failed to read corpus directory {}: {e}", dir.display()));
    for entry in entries {
        let path = entry.expect("failed to read dir entry").path();
        if path.is_dir() {
            files.extend(collect_corpus_files(&path));
        } else if path.is_file() {
            files.push(path);
        }
    }
    files.sort();
    files
}

fn assert_span_valid(input: &str, span: Span, file: &Path, context: &str) {
    assert!(
        span.start <= span.end && span.end <= input.len(),
        "{} ({context}): span {}..{} out of bounds (len {})",
        file.display(),
        span.start,
        span.end,
        input.len()
    );
    assert!(
        input.is_char_boundary(span.start) && input.is_char_boundary(span.end),
        "{} ({context}): span {}..{} not on UTF-8 char boundary",
        file.display(),
        span.start,
        span.end
    );
}

fn assert_expr_spans_valid(input: &str, expr: &ExprNodeSpans, file: &Path) {
    assert_span_valid(input, expr.span, file, "expr.span");
    if let Some(name) = expr.name {
        assert_span_valid(input, name, file, "expr.name");
    }
    if let Some(alias) = expr.alias {
        assert_span_valid(input, alias, file, "expr.alias");
    }
    for child in &expr.children {
        assert_expr_spans_valid(input, child, file);
    }
}

fn assert_agg_spans_valid(input: &str, agg: &AggregateNodeSpans, file: &Path) {
    assert_span_valid(input, agg.span, file, "agg.span");
    assert_span_valid(input, agg.function, file, "agg.function");
    if let Some(arg) = &agg.argument {
        assert_expr_spans_valid(input, arg, file);
    }
    if let Some(alias) = agg.alias {
        assert_span_valid(input, alias, file, "agg.alias");
    }
}

fn assert_stmt_spans_valid(input: &str, stmt: &StatementNodeSpans, file: &Path) {
    assert_span_valid(input, stmt.span, file, "stmt.span");
    if let Some(source) = stmt.source {
        assert_span_valid(input, source, file, "stmt.source");
    }
    for expr in &stmt.expressions {
        assert_expr_spans_valid(input, expr, file);
    }
    for agg in &stmt.aggregations {
        assert_agg_spans_valid(input, agg, file);
    }
}

fn assert_node_spans_valid(input: &str, node_spans: &NodeSpans, file: &Path) {
    for stmt in &node_spans.statements {
        assert_stmt_spans_valid(input, stmt, file);
    }
}

fn assert_bundle_spans_valid(input: &str, bundle: &DiagnosticBundle, file: &Path, context: &str) {
    for diag in &bundle.diagnostics {
        if let Some(span) = diag.primary_span {
            assert_span_valid(input, span, file, context);
        }
        for label in &diag.labels {
            assert_span_valid(input, label.span, file, context);
        }
    }
}

fn replay_protocol(bytes: &[u8], file: &Path) {
    let mut output = Vec::new();
    serve_stdio(Cursor::new(bytes), &mut output)
        .unwrap_or_else(|e| panic!("serve_stdio failed for {}: {e}", file.display()));
    let text = String::from_utf8(output)
        .unwrap_or_else(|e| panic!("serve_stdio non-UTF-8 output for {}: {e}", file.display()));
    for line in text.lines() {
        serde_json::from_str::<serde_json::Value>(line).unwrap_or_else(|e| {
            panic!(
                "serve_stdio emitted invalid JSON for {}: {e} (line: {line})",
                file.display()
            )
        });
    }
}

#[test]
fn replay_regression_corpus() {
    let corpus_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/corpus");
    let files = collect_corpus_files(&corpus_dir);
    assert!(
        !files.is_empty(),
        "expected regression corpus files under {}",
        corpus_dir.display()
    );

    for file in &files {
        let raw_bytes = fs::read(file)
            .unwrap_or_else(|e| panic!("failed to read corpus file {}: {e}", file.display()));

        // Always replay raw bytes through the JSON-RPC stdio handler.
        replay_protocol(&raw_bytes, file);

        let input = String::from_utf8_lossy(&raw_bytes);

        if let Err(err) = parse(&input) {
            if let Some(span) = err.diagnostic().primary_span {
                assert_span_valid(&input, span, file, "parse");
            }
        }

        if let Ok(spanned) = parse_spanned(&input) {
            for &span in &spanned.token_spans {
                assert_span_valid(&input, span, file, "parse_spanned.token_spans");
            }
            for &span in &spanned.statement_spans {
                assert_span_valid(&input, span, file, "parse_spanned.statement_spans");
            }
        }

        match parse_with_node_spans(&input) {
            Ok(parsed) => {
                for &span in &parsed.token_spans {
                    assert_span_valid(&input, span, file, "parse_with_node_spans.token_spans");
                }
                for &span in &parsed.statement_spans {
                    assert_span_valid(&input, span, file, "parse_with_node_spans.statement_spans");
                }
                assert_node_spans_valid(&input, &parsed.node_spans, file);
            }
            Err(err) => {
                if let Some(span) = err.diagnostic().primary_span {
                    assert_span_valid(&input, span, file, "parse_with_node_spans");
                }
            }
        }

        if let Err(bundle) = parse_diagnostics(&input) {
            assert_bundle_spans_valid(&input, &bundle, file, "parse_diagnostics");
        }

        for (target, options) in [
            (Target::DuckDB, AnalysisOptions::duckdb()),
            (Target::ClickHouse, AnalysisOptions::clickhouse()),
            (Target::PostgreSQL, AnalysisOptions::postgres()),
        ] {
            if let Err(bundle) = analyze_source(&input, &options) {
                assert_bundle_spans_valid(&input, &bundle, file, "analyze_source");
            }
            if let Err(bundle) = render_query(&input, target) {
                assert_bundle_spans_valid(&input, &bundle, file, "render_query");
            }
        }

        if let Err(bundle) = validate_query_diagnostics(&input) {
            assert_bundle_spans_valid(&input, &bundle, file, "validate_query_diagnostics");
        }

        // Also wrap the corpus input in compile and check JSON-RPC frames.
        for method in ["compile", "check"] {
            let frame = format!(
                "{}\n",
                json!({
                    "id": 1,
                    "method": method,
                    "protocol_version": 1,
                    "language_version": "0.1",
                    "params": {
                        "query": input.as_ref(),
                        "target": "duckdb"
                    }
                })
            );
            replay_protocol(frame.as_bytes(), file);
        }
    }
}
