use lql::ast::{AggregateNodeSpans, ExprNodeSpans, NodeSpans, StatementNodeSpans};
use lql::{DiagnosticBundle, Span};

pub fn assert_span_valid(input: &str, span: Span, context: &str) {
    assert!(
        span.start <= span.end && span.end <= input.len(),
        "{context}: span {}..{} out of bounds (len {})",
        span.start,
        span.end,
        input.len()
    );
    assert!(
        input.is_char_boundary(span.start) && input.is_char_boundary(span.end),
        "{context}: span {}..{} not on UTF-8 char boundary",
        span.start,
        span.end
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

pub fn assert_node_spans_valid(input: &str, node_spans: &NodeSpans) {
    for stmt in &node_spans.statements {
        assert_stmt_spans_valid(input, stmt);
    }
}

pub fn assert_bundle_spans_valid(input: &str, bundle: &DiagnosticBundle, context: &str) {
    for diag in &bundle.diagnostics {
        if let Some(span) = diag.primary_span {
            assert_span_valid(input, span, context);
        }
        for label in &diag.labels {
            assert_span_valid(input, label.span, context);
        }
    }
}
