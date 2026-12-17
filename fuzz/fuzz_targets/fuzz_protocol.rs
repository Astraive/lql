#![no_main]

use libfuzzer_sys::fuzz_target;
use std::io::Cursor;

fuzz_target!(|data: &[u8]| {
    let mut output = Vec::new();
    let result = lql::protocol::serve_stdio(Cursor::new(data), &mut output);
    assert!(result.is_ok(), "serve_stdio failed on in-memory buffer");
    let text = String::from_utf8(output).expect("protocol responses must be valid UTF-8");
    for line in text.lines() {
        serde_json::from_str::<serde_json::Value>(line)
            .expect("protocol response line must be valid JSON");
    }
});
