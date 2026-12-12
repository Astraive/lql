use crate::{Diagnostic, DiagnosticBundle, QueryPolicy, Schema, Source, Target};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::borrow::Cow;
use std::io::{self, BufRead, Write};

pub const PROTOCOL_VERSION: u32 = 1;
pub const LANGUAGE_VERSION: &str = "0.1";

/// Maximum number of bytes in a single stdio JSON-RPC request line, excluding
/// the trailing newline. Lines longer than this are rejected before parsing so
/// an untrusted client cannot exhaust process memory with one request.
pub const MAX_LINE_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RpcRequest {
    pub id: Value,
    pub method: String,
    pub protocol_version: u32,
    pub language_version: String,
    #[serde(default)]
    pub params: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RpcResponse {
    pub id: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<RpcError>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RpcError {
    pub code: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diagnostics: Option<Vec<Diagnostic>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompileParams {
    pub query: String,
    #[serde(default = "default_target")]
    pub target: String,
    #[serde(default)]
    pub parameters: Value,
    #[serde(default)]
    pub schema: Value,
    #[serde(default)]
    pub policy: Value,
    #[serde(default)]
    pub scope: Value,
}

#[derive(Debug, Clone, Deserialize)]
struct CheckParams {
    query: String,
    #[serde(default = "default_target")]
    target: String,
}
fn default_target() -> String {
    "duckdb".to_string()
}

fn parse_target(target: &str) -> Result<Target, ()> {
    match target.to_ascii_lowercase().as_str() {
        "duckdb" => Ok(Target::DuckDB),
        "clickhouse" => Ok(Target::ClickHouse),
        "postgres" | "postgresql" => Ok(Target::PostgreSQL),
        _ => Err(()),
    }
}

/// Outcome of reading one bounded line from the stdio stream.
enum BoundedLine {
    /// The underlying reader reached EOF with no remaining bytes.
    Eof,
    /// A complete line was read (newline stripped, `\r` parity with `lines()`).
    Line(Vec<u8>),
    /// The line exceeded `max` bytes; its remainder was drained through the
    /// newline so that the next line can still be processed.
    TooLong,
}

/// Read a single line while keeping allocation bounded to `max` bytes.
///
/// Unlike `BufRead::lines`, this never accumulates an unbounded line into a
/// `String`. Once the limit is reached, accumulation stops and the rest of the
/// line is discarded up to (and including) the next newline.
fn read_line_bounded<R: BufRead>(reader: &mut R, max: usize) -> io::Result<BoundedLine> {
    let mut buf = Vec::new();
    let mut too_long = false;
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            return if too_long {
                Ok(BoundedLine::TooLong)
            } else if buf.is_empty() {
                Ok(BoundedLine::Eof)
            } else {
                Ok(BoundedLine::Line(buf))
            };
        }
        if let Some(pos) = available.iter().position(|&byte| byte == b'\n') {
            let (chunk, _) = available.split_at(pos);
            if !too_long && buf.len() + chunk.len() <= max {
                buf.extend_from_slice(chunk);
                reader.consume(pos + 1);
                if buf.last() == Some(&b'\r') {
                    buf.pop();
                }
                return Ok(BoundedLine::Line(buf));
            }
            // The line is oversized. Consume through the newline and report it
            // without ever copying the oversized payload into `buf`.
            reader.consume(pos + 1);
            return Ok(BoundedLine::TooLong);
        }
        // No newline in the buffered chunk: copy it only while within budget.
        let len = available.len();
        if !too_long && buf.len() + len <= max {
            buf.extend_from_slice(available);
        } else {
            too_long = true;
            buf.clear();
        }
        reader.consume(len);
    }
}

fn write_response<W: Write>(writer: &mut W, response: &RpcResponse) -> io::Result<()> {
    serde_json::to_writer(&mut *writer, response)?;
    writer.write_all(b"\n")?;
    writer.flush()
}

pub fn serve_stdio<R: BufRead, W: Write>(reader: R, mut writer: W) -> io::Result<()> {
    let mut reader = reader;
    loop {
        match read_line_bounded(&mut reader, MAX_LINE_BYTES)? {
            BoundedLine::Eof => break,
            BoundedLine::TooLong => {
                write_response(
                    &mut writer,
                    &failure(
                        Value::Null,
                        "line_too_long",
                        &format!("request line exceeds {MAX_LINE_BYTES} bytes"),
                        None,
                    ),
                )?;
            }
            BoundedLine::Line(bytes) => {
                let line = String::from_utf8_lossy(&bytes);
                if line.trim().is_empty() {
                    continue;
                }
                let response = match serde_json::from_str::<RpcRequest>(&line) {
                    Ok(request) => handle(request),
                    Err(error) => RpcResponse {
                        id: Value::Null,
                        result: None,
                        error: Some(RpcError {
                            code: "invalid_request".to_string(),
                            message: error.to_string(),
                            diagnostics: None,
                        }),
                    },
                };
                write_response(&mut writer, &response)?;
            }
        }
    }
    Ok(())
}

fn handle(request: RpcRequest) -> RpcResponse {
    if request.protocol_version != PROTOCOL_VERSION || request.language_version != LANGUAGE_VERSION
    {
        return failure(
            request.id,
            "version_mismatch",
            "protocol or language version mismatch",
            None,
        );
    }
    match request.method.as_str() {
        "handshake" => success(
            request.id,
            json!({
                "compiler_version": env!("CARGO_PKG_VERSION"),
                "language_version": LANGUAGE_VERSION,
                "protocol_version": PROTOCOL_VERSION,
                "targets": Target::ALL.map(Target::canonical_name)
            }),
        ),
        "version" => success(
            request.id,
            json!({
                "compiler_version": env!("CARGO_PKG_VERSION"),
                "language_version": LANGUAGE_VERSION,
                "protocol_version": PROTOCOL_VERSION
            }),
        ),
        "compile" => compile(request.id, request.params),
        "check" => check(request.id, request.params),
        "complete" => success(request.id, json!({ "items": crate::known_fields() })),
        _ => failure(
            request.id,
            "method_not_found",
            "unsupported protocol method",
            None,
        ),
    }
}

fn compile(id: Value, params: Value) -> RpcResponse {
    let params = match serde_json::from_value::<CompileParams>(params) {
        Ok(params) => params,
        Err(error) => return failure(id, "invalid_params", &error.to_string(), None),
    };
    let target = match parse_target(&params.target) {
        Ok(target) => target,
        Err(()) => return failure(id, "invalid_target", "unsupported target", None),
    };
    let policy = match QueryPolicy::from_value(&params.policy) {
        Ok(policy) => policy,
        Err(error) => return failure(id, "invalid_policy", &error, None),
    };
    let parsed = match crate::parse_with_node_spans(&params.query) {
        Ok(parsed) => parsed,
        Err(error) => {
            let bundle = crate::structured_error(&params.query, error);
            return failure(id, "compile_failed", "LQL compilation failed", Some(bundle));
        }
    };
    let schema = match schema_for_query(&parsed.pipeline, &params.schema, target) {
        Ok(schema) => schema,
        Err(error) => return failure(id, "invalid_schema", &error, None),
    };
    match crate::render_parsed_with_options(
        parsed,
        &params.query,
        target,
        &params.parameters,
        &params.scope,
        schema.as_ref(),
        &policy,
    ) {
        Ok(plan) => success(id, json!({ "plan": plan })),
        Err(bundle) => failure(id, "compile_failed", "LQL compilation failed", Some(bundle)),
    }
}

fn schema_for_query(
    pipeline: &crate::Pipeline,
    document: &Value,
    target: Target,
) -> Result<Cow<'static, Schema>, String> {
    if document.is_null() {
        return Ok(Cow::Borrowed(Schema::default_ref(target)));
    }
    let Some(crate::Statement::From(source)) = pipeline.statements.first() else {
        return Err("query must start with a source".to_string());
    };
    let source_name = match source {
        Source::Events => "events",
        Source::Traces => "traces",
        Source::Incidents => "incidents",
        Source::Table(name) => name,
    };
    Schema::from_document(document, source_name).map(Cow::Owned)
}
fn check(id: Value, params: Value) -> RpcResponse {
    let params = match serde_json::from_value::<CheckParams>(params) {
        Ok(params) => params,
        Err(error) => return failure(id, "invalid_params", &error.to_string(), None),
    };
    let target = match parse_target(&params.target) {
        Ok(target) => target,
        Err(()) => return failure(id, "invalid_target", "unsupported target", None),
    };
    let parsed = match crate::parse_with_node_spans(&params.query) {
        Ok(parsed) => parsed,
        Err(error) => {
            let bundle = crate::structured_error(&params.query, error);
            return failure(id, "check_failed", "LQL check failed", Some(bundle));
        }
    };
    let policy = QueryPolicy::default();
    match crate::ir::analyze_with_node_spans_and_schema(
        &parsed.pipeline,
        Schema::default_ref(target),
        target,
        &policy,
        &params.query,
        &parsed.token_spans,
        &parsed.node_spans,
        None,
    ) {
        Ok(_) => success(id, json!({ "ok": true })),
        Err(bundle) => failure(id, "check_failed", "LQL check failed", Some(bundle)),
    }
}
fn success(id: Value, result: Value) -> RpcResponse {
    RpcResponse {
        id,
        result: Some(result),
        error: None,
    }
}
fn failure(
    id: Value,
    code: &str,
    message: &str,
    diagnostics: Option<DiagnosticBundle>,
) -> RpcResponse {
    RpcResponse {
        id,
        result: None,
        error: Some(RpcError {
            code: code.to_string(),
            message: message.to_string(),
            diagnostics: diagnostics.map(|b| b.diagnostics),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn stdio_compile_returns_plan_and_bindings() {
        let input = format!(
            "{}\n",
            json!({
                "id": 1, "method": "compile", "protocol_version": 1,
                "language_version": "0.1", "params": {"query": "from events | where level = \"error\" | take 2", "target": "duckdb"}
            })
        );
        let mut output = Vec::new();
        serve_stdio(Cursor::new(input), &mut output).unwrap();
        let response: Value = serde_json::from_slice(&output).unwrap();
        assert_eq!(response["id"], 1);
        assert_eq!(
            response["result"]["plan"]["parameters"][0]["value"],
            "error"
        );
    }

    #[test]
    fn stdio_compile_binds_named_parameter_value() {
        let input = format!(
            "{}\n",
            json!({
                "id": 2, "method": "compile", "protocol_version": 1,
                "language_version": "0.1",
                "params": {
                    "query": "from events | where event_id = $id",
                    "target": "duckdb",
                    "parameters": {"id": {"type": "string", "value": "evt-1"}}
                }
            })
        );
        let mut output = Vec::new();
        serve_stdio(Cursor::new(input), &mut output).unwrap();
        let response: Value = serde_json::from_slice(&output).unwrap();
        assert_eq!(
            response["result"]["plan"]["parameters"][0]["value"],
            "evt-1"
        );
    }

    #[test]
    fn stdio_compile_applies_schema_and_policy() {
        let input = format!(
            "{}\n",
            json!({
                "id": 3, "method": "compile", "protocol_version": 1,
                "language_version": "0.1",
                "params": {
                    "query": "from events | project message",
                    "target": "duckdb",
                    "policy": {"allowed_sources": ["events"], "sensitive_fields": ["message"]}
                }
            })
        );
        let mut output = Vec::new();
        serve_stdio(Cursor::new(input), &mut output).unwrap();
        let response: Value = serde_json::from_slice(&output).unwrap();
        assert_eq!(response["error"]["code"], "compile_failed");
        assert!(response["error"]["diagnostics"][0]["message"]
            .as_str()
            .unwrap()
            .contains("sensitive"));
    }

    #[test]
    fn stdio_compile_rejects_unknown_policy_fields() {
        let input = format!(
            "{}\n",
            json!({
                "id": 4, "method": "compile", "protocol_version": 1,
                "language_version": "0.1",
                "params": {
                    "query": "from events",
                    "target": "duckdb",
                    "policy": {"unknown": true}
                }
            })
        );
        let mut output = Vec::new();
        serve_stdio(Cursor::new(input), &mut output).unwrap();
        let response: Value = serde_json::from_slice(&output).unwrap();
        assert_eq!(response["error"]["code"], "invalid_policy");
    }

    #[test]
    fn stdio_rejects_oversized_line_and_keeps_serving() {
        let oversized = "x".repeat(MAX_LINE_BYTES + 1);
        let valid = json!({
            "id": 42, "method": "version", "protocol_version": 1, "language_version": "0.1"
        });
        let input = format!("{oversized}\n{valid}\n");
        let mut output = Vec::new();
        serve_stdio(Cursor::new(input), &mut output).unwrap();

        let responses: Vec<Value> = output
            .split(|&byte| byte == b'\n')
            .filter(|line| !line.is_empty())
            .map(|line| serde_json::from_slice(line).unwrap())
            .collect();
        assert_eq!(
            responses.len(),
            2,
            "expected error response then normal response"
        );
        assert_eq!(responses[0]["error"]["code"], "line_too_long");
        assert!(responses[0]["error"]["message"]
            .as_str()
            .unwrap()
            .contains("exceeds"));
        assert_eq!(responses[1]["id"], 42);
        assert_eq!(
            responses[1]["result"]["compiler_version"],
            env!("CARGO_PKG_VERSION")
        );
    }

    #[test]
    fn stdio_rejects_oversized_line_at_eof() {
        let oversized = "x".repeat(MAX_LINE_BYTES + 1);
        let mut output = Vec::new();
        serve_stdio(Cursor::new(oversized), &mut output).unwrap();
        let response: Value = serde_json::from_slice(&output).unwrap();
        assert_eq!(response["error"]["code"], "line_too_long");
    }

    #[test]
    fn stdio_accepts_line_at_the_size_limit() {
        let base = json!({
            "id": "", "method": "version", "protocol_version": 1, "language_version": "0.1"
        });
        let base_len = serde_json::to_string(&base).unwrap().len();
        let id = "x".repeat(MAX_LINE_BYTES - base_len);
        let request = json!({
            "id": id, "method": "version", "protocol_version": 1, "language_version": "0.1"
        });
        let line = serde_json::to_string(&request).unwrap();
        assert_eq!(line.len(), MAX_LINE_BYTES);

        let mut output = Vec::new();
        serve_stdio(Cursor::new(format!("{line}\n")), &mut output).unwrap();
        let response: Value = serde_json::from_slice(&output).unwrap();
        assert_eq!(response["id"], id);
        assert!(response["result"].is_object());
        assert!(response["error"].is_null());
    }

    #[test]
    fn stdio_compile_uses_declared_revisioned_source() {
        let input = format!(
            "{}\n",
            json!({
                "id": 5, "method": "compile", "protocol_version": 1,
                "language_version": "0.1",
                "params": {
                    "query": "from audit | project message",
                    "target": "duckdb",
                    "schema": {
                        "schema_version": "v1",
                        "sources": {
                            "audit": {
                                "physical": "audit_rows",
                                "fields": [{
                                    "name": "message",
                                    "field_type": "string",
                                    "nullable": false,
                                    "physical": {
                                        "source": "audit_rows",
                                        "column": "payload",
                                        "storage": "raw"
                                    }
                                }]
                            }
                        }
                    },
                    "policy": {"allowed_sources": ["audit"]}
                }
            })
        );
        let mut output = Vec::new();
        serve_stdio(Cursor::new(input), &mut output).unwrap();
        let response: Value = serde_json::from_slice(&output).unwrap();
        assert!(response["result"]["plan"]["sql"]
            .as_str()
            .unwrap()
            .contains("\"audit_rows\""));
    }

    fn check_response(id: u32, target: &str) -> Value {
        let input = format!(
            "{}\n",
            json!({
                "id": id, "method": "check", "protocol_version": 1,
                "language_version": "0.1",
                "params": {
                    "query": "from events | where level = \"error\" | take 2",
                    "target": target
                }
            })
        );
        let mut output = Vec::new();
        serve_stdio(Cursor::new(input), &mut output).unwrap();
        serde_json::from_slice(&output).unwrap()
    }

    #[test]
    fn stdio_check_rejects_unknown_target() {
        let response = check_response(10, "bogus");
        assert_eq!(response["error"]["code"], "invalid_target");
    }

    #[test]
    fn stdio_check_accepts_supported_targets() {
        for (id, target) in [(11, "duckdb"), (12, "clickhouse"), (13, "postgres")] {
            let response = check_response(id, target);
            assert_eq!(response["id"], id);
            assert_eq!(response["result"]["ok"], true, "target {target} failed");
        }
    }

    #[test]
    fn check_rejects_malformed_parameters_and_keeps_defaults_and_target_options() {
        for params in [
            json!({}),
            json!({"query": 99}),
            json!({"query": "from events", "target": 99}),
        ] {
            assert_eq!(
                check(json!(14), params).error.unwrap().code,
                "invalid_params"
            );
        }
        assert!(check(json!(15), json!({"query": "from events"}))
            .error
            .is_none());
        assert!(check(
            json!(16),
            json!({"query": "from events", "target": "postgres"})
        )
        .error
        .is_none());
    }
    #[test]
    fn handshake_advertises_canonical_targets_from_target_definition() {
        let response = handle(RpcRequest {
            id: json!(20),
            method: "handshake".into(),
            protocol_version: PROTOCOL_VERSION,
            language_version: LANGUAGE_VERSION.into(),
            params: Value::Null,
        });
        let targets = response.result.unwrap()["targets"]
            .as_array()
            .unwrap()
            .clone();
        let names: Vec<_> = targets.iter().map(Value::as_str).collect();
        assert_eq!(names, Target::ALL.map(Target::canonical_name).map(Some));
        for target in names.into_iter().flatten() {
            let response = compile(
                json!(21),
                json!({"query": "from events | project service", "target": target}),
            );
            assert!(
                response.error.is_none(),
                "advertised target {target} must compile"
            );
        }
    }

    #[test]
    fn rpc_compile_and_check_reject_syntax_errors_with_diagnostics() {
        let query = "from events | where @#$%";
        let expected = crate::parse_diagnostics(query).unwrap_err().diagnostics;

        let compile_resp = compile(json!(30), json!({"query": query, "target": "duckdb"}));
        let compile_err = compile_resp.error.expect("compile error");
        assert_eq!(compile_err.code, "compile_failed");
        assert_eq!(compile_err.diagnostics.unwrap(), expected);

        let check_resp = check(json!(31), json!({"query": query, "target": "duckdb"}));
        let check_err = check_resp.error.expect("check error");
        assert_eq!(check_err.code, "check_failed");
        assert_eq!(check_err.diagnostics.unwrap(), expected);
    }

    #[test]
    fn schema_for_query_borrows_default_and_owns_custom_without_polluting_cache() {
        let pipeline = crate::parse("from events | project service").unwrap();
        let default_schema = schema_for_query(&pipeline, &Value::Null, Target::DuckDB).unwrap();
        assert!(matches!(default_schema, Cow::Borrowed(_)));
        assert!(std::ptr::eq(
            default_schema.as_ref(),
            Schema::default_ref(Target::DuckDB)
        ));

        let custom_doc = json!({
            "schema_version": "v1",
            "sources": {
                "events": {
                    "physical": "custom_events",
                    "fields": [{
                        "name": "custom_only",
                        "field_type": "string",
                        "physical": {
                            "column": "payload",
                            "storage": "raw"
                        }
                    }]
                }
            }
        });
        let custom_schema = schema_for_query(&pipeline, &custom_doc, Target::DuckDB).unwrap();
        assert!(matches!(custom_schema, Cow::Owned(_)));
        assert_eq!(custom_schema.table, "custom_events");
        assert!(custom_schema.has_field("custom_only"));

        let cached = Schema::default_ref(Target::DuckDB);
        assert_eq!(cached.table, "events");
        assert!(!cached.has_field("custom_only"));
    }

    #[test]
    fn stdio_check_preserves_diagnostic_schema_with_exact_utf8_syntax_spans() {
        let query = "from events # café\nwhere message = \"é\"";
        let expected_start = query.find("where").unwrap();
        let expected_end = expected_start + "where".len();
        let input = format!(
            "{}\n",
            json!({
                "id": 22, "method": "check", "protocol_version": 1,
                "language_version": "0.1",
                "params": { "query": query, "target": "duckdb" }
            })
        );
        let mut output = Vec::new();
        serve_stdio(Cursor::new(input), &mut output).unwrap();
        let response: Value = serde_json::from_slice(&output).unwrap();
        assert_eq!(response["error"]["code"], "check_failed");
        let diag = &response["error"]["diagnostics"][0];
        assert_eq!(diag["code"], "LQL003");
        assert_eq!(diag["severity"], "error");
        assert_eq!(diag["message"], "unexpected token 'where', expected |");
        assert_eq!(diag["primary_span"]["start"], expected_start);
        assert_eq!(diag["primary_span"]["end"], expected_end);
        assert!(diag["labels"].is_array());
    }
}
