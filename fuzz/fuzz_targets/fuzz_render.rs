#![no_main]

use libfuzzer_sys::fuzz_target;
use lql::Target;
use lql_fuzz::assert_bundle_spans_valid;

fuzz_target!(|data: &[u8]| {
    let Ok(input) = std::str::from_utf8(data) else {
        return;
    };

    for target in Target::ALL {
        match lql::render_query(input, target) {
            Ok(compiled) => {
                assert!(!compiled.sql.is_empty(), "rendered SQL must be non-empty");
            }
            Err(bundle) => {
                assert_bundle_spans_valid(input, &bundle, "render_query");
            }
        }
    }
});
