#![no_main]

use libfuzzer_sys::fuzz_target;
use lql_fuzz::{assert_bundle_spans_valid, assert_node_spans_valid, assert_span_valid};

fuzz_target!(|data: &[u8]| {
    let Ok(input) = std::str::from_utf8(data) else {
        return;
    };

    if let Err(err) = lql::parse(input) {
        if let Some(span) = err.diagnostic().primary_span {
            assert_span_valid(input, span, "parse");
        }
    }

    if let Ok(spanned) = lql::parse_spanned(input) {
        for &span in &spanned.token_spans {
            assert_span_valid(input, span, "parse_spanned.token_spans");
        }
        for &span in &spanned.statement_spans {
            assert_span_valid(input, span, "parse_spanned.statement_spans");
        }
    }

    match lql::parse_with_node_spans(input) {
        Ok(parsed) => {
            for &span in &parsed.token_spans {
                assert_span_valid(input, span, "parse_with_node_spans.token_spans");
            }
            for &span in &parsed.statement_spans {
                assert_span_valid(input, span, "parse_with_node_spans.statement_spans");
            }
            assert_node_spans_valid(input, &parsed.node_spans);
        }
        Err(err) => {
            if let Some(span) = err.diagnostic().primary_span {
                assert_span_valid(input, span, "parse_with_node_spans");
            }
        }
    }

    if let Err(bundle) = lql::parse_diagnostics(input) {
        assert_bundle_spans_valid(input, &bundle, "parse_diagnostics");
    }
});
