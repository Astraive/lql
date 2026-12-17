#![no_main]

use libfuzzer_sys::fuzz_target;
use lql::AnalysisOptions;
use lql_fuzz::assert_bundle_spans_valid;

fuzz_target!(|data: &[u8]| {
    let Ok(input) = std::str::from_utf8(data) else {
        return;
    };

    for options in [
        AnalysisOptions::duckdb(),
        AnalysisOptions::clickhouse(),
        AnalysisOptions::postgres(),
    ] {
        if let Err(bundle) = lql::analyze_source(input, &options) {
            assert_bundle_spans_valid(input, &bundle, "analyze_source");
        }
    }
});
