use crate::{
    CompileLimits, CompileOptions, DiagnosticBundle, DiagnosticCodeVersion, QueryPolicy, Schema,
    SchemaSource, Source, Target, WireDiagnostic,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::borrow::Cow;
use std::io::{self, BufRead, Write};

pub const PROTOCOL_VERSION: u32 = 1;
pub const PROTOCOL_VERSION_V2: u32 = 2;
pub const SUPPORTED_PROTOCOL_VERSIONS: [u32; 2] = [PROTOCOL_VERSION, PROTOCOL_VERSION_V2];
pub const LANGUAGE_VERSION: &str = "0.1";

/// Maximum number of bytes in a single stdio JSON-RPC request line, excluding
/// the trailing newline. Lines longer than this are rejected before parsing so
/// an untrusted client cannot exhaust process memory with one request.
pub const MAX_LINE_BYTES: usize = 8 * 1024 * 1024;

/// Maximum serialized byte length allowed for a JSON-RPC `request.id` value.
pub const MAX_ID_BYTES: usize = 1024;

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
    pub diagnostics: Option<Vec<WireDiagnostic>>,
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
    #[serde(default)]
    pub offset: Option<usize>,
    #[serde(default)]
    pub diagnostic_codes: Option<DiagnosticCodeVersion>,
}

#[derive(Debug, Clone, Deserialize)]
struct FormatParams {
    query: String,
    #[serde(default)]
    check: bool,
    #[serde(default)]
    diagnostic_codes: Option<DiagnosticCodeVersion>,
}

#[derive(Debug, Clone, Deserialize)]
struct CompleteParams {
    #[serde(default)]
    query: String,
    position: Option<usize>,
    #[serde(default = "default_target")]
    target: String,
    #[serde(default)]
    schema: Value,
}

#[derive(Debug, Clone, Deserialize)]
struct ExplainParams {
    query: String,
    #[serde(default = "default_target")]
    target: String,
    #[serde(default)]
    parameters: Value,
    #[serde(default)]
    schema: Value,
    #[serde(default)]
    policy: Value,
    #[serde(default)]
    diagnostic_codes: Option<DiagnosticCodeVersion>,
}

#[derive(Debug, Clone, Deserialize)]
struct AstParams {
    query: String,
    #[serde(default)]
    diagnostic_codes: Option<DiagnosticCodeVersion>,
}
fn default_target() -> String {
    "duckdb".to_string()
}

fn parse_compile_request(
    id: Value,
    params: Value,
    default_code_version: DiagnosticCodeVersion,
) -> Result<(String, CompileOptions, DiagnosticCodeVersion), Box<RpcResponse>> {
    let params = match serde_json::from_value::<CompileParams>(params) {
        Ok(params) => params,
        Err(error) => {
            return Err(Box::new(failure(
                id,
                "invalid_params",
                &error.to_string(),
                None,
                default_code_version,
            )))
        }
    };
    let code_version = params.diagnostic_codes.unwrap_or(default_code_version);
    let target = match Target::parse(&params.target) {
        Ok(target) => target,
        Err(_) => {
            return Err(Box::new(failure(
                id,
                "invalid_target",
                "unsupported target",
                None,
                code_version,
            )))
        }
    };
    let policy = match QueryPolicy::from_value(&params.policy) {
        Ok(policy) => policy,
        Err(error) => {
            return Err(Box::new(failure(
                id,
                "invalid_policy",
                &error,
                None,
                code_version,
            )))
        }
    };
    let schema = if params.schema.is_null() {
        SchemaSource::Default
    } else {
        SchemaSource::Document(params.schema)
    };
    Ok((
        params.query,
        CompileOptions {
            target,
            schema,
            policy,
            parameters: params.parameters,
            scope: params.scope,
            language_version: LANGUAGE_VERSION.to_string(),
            offset: params.offset,
        },
        code_version,
    ))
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
                        DiagnosticCodeVersion::V1,
                    ),
                )?;
            }
            BoundedLine::Line(bytes) => {
                let line = match std::str::from_utf8(&bytes) {
                    Ok(line) => line,
                    Err(_) => {
                        write_response(
                            &mut writer,
                            &failure(
                                Value::Null,
                                "invalid_utf8",
                                "request line is not valid UTF-8",
                                None,
                                DiagnosticCodeVersion::V1,
                            ),
                        )?;
                        continue;
                    }
                };
                if line.trim().is_empty() {
                    continue;
                }
                let response = match serde_json::from_str::<RpcRequest>(line) {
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
    let id_bytes = serde_json::to_string(&request.id)
        .map(|serialized| serialized.len())
        .unwrap_or(usize::MAX);
    if id_bytes > MAX_ID_BYTES {
        return failure(
            Value::Null,
            "invalid_request",
            &format!("request id exceeds {MAX_ID_BYTES} bytes"),
            None,
            DiagnosticCodeVersion::V1,
        );
    }
    let default_code_version = match request.protocol_version {
        PROTOCOL_VERSION => DiagnosticCodeVersion::V1,
        PROTOCOL_VERSION_V2 => DiagnosticCodeVersion::V2,
        _ => {
            return failure(
                request.id,
                "version_mismatch",
                "protocol or language version mismatch",
                None,
                DiagnosticCodeVersion::V1,
            );
        }
    };
    if request.language_version != LANGUAGE_VERSION {
        return failure(
            request.id,
            "version_mismatch",
            "protocol or language version mismatch",
            None,
            default_code_version,
        );
    }
    match request.method.as_str() {
        "handshake" => success(
            request.id,
            json!({
                "compiler_version": env!("CARGO_PKG_VERSION"),
                "language_version": LANGUAGE_VERSION,
                "protocol_version": request.protocol_version,
                "supported_protocol_versions": SUPPORTED_PROTOCOL_VERSIONS,
                "diagnostic_code_version": default_code_version.as_str(),
                "supported_diagnostic_code_versions": [
                    DiagnosticCodeVersion::V1.as_str(),
                    DiagnosticCodeVersion::V2.as_str(),
                ],
                "targets": Target::ALL.map(Target::canonical_name)
            }),
        ),
        "version" => success(
            request.id,
            json!({
                "compiler_version": env!("CARGO_PKG_VERSION"),
                "language_version": LANGUAGE_VERSION,
                "protocol_version": request.protocol_version,
                "supported_protocol_versions": SUPPORTED_PROTOCOL_VERSIONS,
                "diagnostic_code_version": default_code_version.as_str(),
                "supported_diagnostic_code_versions": [
                    DiagnosticCodeVersion::V1.as_str(),
                    DiagnosticCodeVersion::V2.as_str(),
                ]
            }),
        ),
        "compile" => compile(request.id, request.params, default_code_version),
        "check" => check(request.id, request.params, default_code_version),
        "format" => format_rpc(request.id, request.params, default_code_version),
        "complete" => complete_rpc(request.id, request.params, default_code_version),
        "explain" => explain_rpc(request.id, request.params, default_code_version),
        "functions" => success(request.id, json!({ "functions": crate::functions() })),
        "ast" => ast_rpc(request.id, request.params, default_code_version),
        _ => failure(
            request.id,
            "method_not_found",
            "unsupported protocol method",
            None,
            default_code_version,
        ),
    }
}

fn compile(id: Value, params: Value, default_code_version: DiagnosticCodeVersion) -> RpcResponse {
    let (query, options, code_version) =
        match parse_compile_request(id.clone(), params, default_code_version) {
            Ok(parsed) => parsed,
            Err(response) => return *response,
        };
    let effective_limits = CompileLimits::default().with_policy(&options.policy);
    match crate::compile_with_options_and_limits(&query, &options, &effective_limits) {
        Ok(plan) => success(id, json!({ "plan": plan })),
        Err(bundle) => failure(
            id,
            "compile_failed",
            "LQL compilation failed",
            Some(bundle),
            code_version,
        ),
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

/// Resolve an optional schema document for completion on potentially incomplete
/// queries. Falls back to lexical `from <source>` detection or the first
/// declared source in the schema document.
pub(crate) fn schema_for_completion(
    query: &str,
    document: &Value,
    target: Target,
) -> Result<Schema, String> {
    if document.is_null() {
        return Ok(Schema::loza_v1(target));
    }
    let lexical_source = query
        .trim_start()
        .strip_prefix("from")
        .or_else(|| query.trim_start().strip_prefix("FROM"))
        .and_then(|rest| {
            let trimmed = rest.trim_start();
            let name = trimmed
                .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .next()?;
            (!name.is_empty()).then_some(name)
        });
    if let Some(name) = lexical_source {
        if let Ok(schema) = Schema::from_document(document, name) {
            return Ok(schema);
        }
    }
    if let Some(first_source) = document
        .get("sources")
        .and_then(Value::as_object)
        .and_then(|sources| sources.keys().next())
        .map(String::as_str)
    {
        return Schema::from_document(document, first_source);
    }
    Schema::from_document(document, "events")
}

fn format_rpc(
    id: Value,
    params: Value,
    default_code_version: DiagnosticCodeVersion,
) -> RpcResponse {
    let params = match serde_json::from_value::<FormatParams>(params) {
        Ok(params) => params,
        Err(error) => {
            return failure(
                id,
                "invalid_params",
                &error.to_string(),
                None,
                default_code_version,
            )
        }
    };
    let code_version = params.diagnostic_codes.unwrap_or(default_code_version);
    match crate::format(&params.query) {
        Ok(result) => success(
            id,
            json!({
                "formatted": result.formatted,
                "changed": result.changed,
                "check": params.check,
            }),
        ),
        Err(bundle) => failure(
            id,
            "format_failed",
            "LQL format failed",
            Some(bundle),
            code_version,
        ),
    }
}

fn complete_rpc(
    id: Value,
    params: Value,
    default_code_version: DiagnosticCodeVersion,
) -> RpcResponse {
    let params = if params.is_null() {
        CompleteParams {
            query: String::new(),
            position: None,
            target: default_target(),
            schema: Value::Null,
        }
    } else {
        match serde_json::from_value::<CompleteParams>(params) {
            Ok(params) => params,
            Err(error) => {
                return failure(
                    id,
                    "invalid_params",
                    &error.to_string(),
                    None,
                    default_code_version,
                )
            }
        }
    };
    let target = match Target::parse(&params.target) {
        Ok(target) => target,
        Err(_) => {
            return failure(
                id,
                "invalid_target",
                "unsupported target",
                None,
                default_code_version,
            )
        }
    };
    let limits = CompileLimits::default();
    if let Err(error) = limits.check_query_bytes(&params.query) {
        let bundle = crate::structured_error(&params.query, error);
        return failure(
            id,
            "complete_failed",
            "LQL completion failed",
            Some(bundle),
            default_code_version,
        );
    }
    let schema = match schema_for_completion(&params.query, &params.schema, target) {
        Ok(schema) => schema,
        Err(error) => return failure(id, "invalid_schema", &error, None, default_code_version),
    };
    let position = params.position.unwrap_or(params.query.len());
    match crate::complete_with_limits(&params.query, position, target, &schema, &limits) {
        Ok(result) => success(
            id,
            serde_json::to_value(result).unwrap_or_else(|_| json!({"items": []})),
        ),
        Err(bundle) => failure(
            id,
            "complete_failed",
            "LQL completion failed",
            Some(bundle),
            default_code_version,
        ),
    }
}

fn explain_rpc(
    id: Value,
    params: Value,
    default_code_version: DiagnosticCodeVersion,
) -> RpcResponse {
    let params = match serde_json::from_value::<ExplainParams>(params) {
        Ok(params) => params,
        Err(error) => {
            return failure(
                id,
                "invalid_params",
                &error.to_string(),
                None,
                default_code_version,
            )
        }
    };
    let code_version = params.diagnostic_codes.unwrap_or(default_code_version);
    let target = match Target::parse(&params.target) {
        Ok(target) => target,
        Err(_) => {
            return failure(
                id,
                "invalid_target",
                "unsupported target",
                None,
                code_version,
            )
        }
    };
    let policy = match QueryPolicy::from_value(&params.policy) {
        Ok(policy) => policy,
        Err(error) => return failure(id, "invalid_policy", &error, None, code_version),
    };
    let effective_limits = CompileLimits::default().with_policy(&policy);
    let (parsed, mut budget) = match crate::parse_with_node_spans_and_budget(
        &params.query,
        &effective_limits,
        effective_limits.budget(),
    ) {
        Ok(parsed) => parsed,
        Err(error) => {
            let bundle = crate::structured_error(&params.query, error);
            return failure(
                id,
                "explain_failed",
                "LQL explain failed",
                Some(bundle),
                code_version,
            );
        }
    };
    let schema = match schema_for_query(&parsed.pipeline, &params.schema, target) {
        Ok(schema) => schema,
        Err(error) => return failure(id, "invalid_schema", &error, None, code_version),
    };
    let options = crate::AnalysisOptions {
        schema: schema.into_owned(),
        target,
        policy,
        language_version: LANGUAGE_VERSION.to_string(),
        offset: None,
    };
    match crate::explain::explain_parsed_with_parameters_and_budget(
        &parsed,
        &params.query,
        &options,
        &params.parameters,
        &effective_limits,
        &mut budget,
    ) {
        Ok(plan) => success(id, json!({ "plan": plan })),
        Err(bundle) => failure(
            id,
            "explain_failed",
            "LQL explain failed",
            Some(bundle),
            code_version,
        ),
    }
}

fn ast_rpc(id: Value, params: Value, default_code_version: DiagnosticCodeVersion) -> RpcResponse {
    let params = match serde_json::from_value::<AstParams>(params) {
        Ok(params) => params,
        Err(error) => {
            return failure(
                id,
                "invalid_params",
                &error.to_string(),
                None,
                default_code_version,
            )
        }
    };
    let code_version = params.diagnostic_codes.unwrap_or(default_code_version);
    match crate::ast(&params.query) {
        Ok(pipeline) => success(id, json!({ "ast": pipeline })),
        Err(bundle) => failure(
            id,
            "ast_failed",
            "LQL parse failed",
            Some(bundle),
            code_version,
        ),
    }
}
fn check(id: Value, params: Value, default_code_version: DiagnosticCodeVersion) -> RpcResponse {
    let (query, options, code_version) =
        match parse_compile_request(id.clone(), params, default_code_version) {
            Ok(parsed) => parsed,
            Err(response) => return *response,
        };
    match crate::check_with_options(&query, &options) {
        Ok(_) => success(id, json!({ "ok": true })),
        Err(bundle) => failure(
            id,
            "check_failed",
            "LQL check failed",
            Some(bundle),
            code_version,
        ),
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
    code_version: DiagnosticCodeVersion,
) -> RpcResponse {
    RpcResponse {
        id,
        result: None,
        error: Some(RpcError {
            code: code.to_string(),
            message: message.to_string(),
            diagnostics: diagnostics.map(|b| b.to_wire(code_version)),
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
            "id": 1, "method": "version", "protocol_version": 1, "language_version": "0.1", "params": {"pad": ""}
        });
        let base_len = serde_json::to_string(&base).unwrap().len();
        let pad = "x".repeat(MAX_LINE_BYTES - base_len);
        let request = json!({
            "id": 1, "method": "version", "protocol_version": 1, "language_version": "0.1", "params": {"pad": pad}
        });
        let line = serde_json::to_string(&request).unwrap();
        assert_eq!(line.len(), MAX_LINE_BYTES);

        let mut output = Vec::new();
        serve_stdio(Cursor::new(format!("{line}\n")), &mut output).unwrap();
        let response: Value = serde_json::from_slice(&output).unwrap();
        assert_eq!(response["id"], 1);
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

    #[test]
    fn stdio_compile_wraps_raw_columns_with_raw_decrypt_function_and_omits_empty_env_scope() {
        let input = format!(
            "{}\n",
            json!({
                "id": 6, "method": "compile", "protocol_version": 1,
                "language_version": "0.1",
                "params": {
                    "query": "from events | where error.type = \"TimeoutError\" | project event_id, message",
                    "target": "duckdb",
                    "scope": { "collector": "acme", "environment": "" },
                    "schema": {
                        "schema_version": "v1",
                        "sources": {
                            "events": {
                                "physical": "events",
                                "raw_decrypt_function": "loza_decrypt_raw",
                                "fields": [
                                    {
                                        "name": "event_id",
                                        "field_type": "string",
                                        "physical": { "column": "event_id", "storage": "projection" }
                                    },
                                    {
                                        "name": "collector",
                                        "field_type": "string",
                                        "physical": { "column": "collector", "storage": "projection" }
                                    },
                                    {
                                        "name": "environment",
                                        "field_type": "string",
                                        "physical": { "column": "environment", "storage": "projection" }
                                    },
                                    {
                                        "name": "message",
                                        "field_type": "string",
                                        "physical": { "column": "raw", "storage": "raw" }
                                    },
                                    {
                                        "name": "error.type",
                                        "field_type": "string",
                                        "physical": { "column": "raw", "storage": "raw" }
                                    }
                                ]
                            }
                        }
                    },
                    "policy": {"allowed_sources": ["events"]}
                }
            })
        );
        let mut output = Vec::new();
        serve_stdio(Cursor::new(input), &mut output).unwrap();
        let response: Value = serde_json::from_slice(&output).unwrap();
        assert!(response["error"].is_null(), "unexpected error: {response}");
        let sql = response["result"]["plan"]["sql"].as_str().unwrap();
        assert!(
            sql.contains("json_extract_string(loza_decrypt_raw(\"events\".\"raw\"), '$.message')"),
            "sql: {sql}"
        );
        assert!(
            sql.contains(
                "json_extract_string(loza_decrypt_raw(\"events\".\"raw\"), '$.error.type')"
            ),
            "sql: {sql}"
        );
        assert!(sql.contains("\"events\".\"collector\""), "sql: {sql}");
        assert!(
            !sql.contains("\"environment\""),
            "empty env scope should be omitted: {sql}"
        );
    }

    #[test]
    fn stdio_compile_rejects_invalid_raw_decrypt_function() {
        let input = format!(
            "{}\n",
            json!({
                "id": 7, "method": "compile", "protocol_version": 1,
                "language_version": "0.1",
                "params": {
                    "query": "from events | project message",
                    "target": "duckdb",
                    "schema": {
                        "schema_version": "v1",
                        "sources": {
                            "events": {
                                "physical": "events",
                                "raw_decrypt_function": "bad(); DROP TABLE events",
                                "fields": [{
                                    "name": "message",
                                    "field_type": "string",
                                    "physical": { "column": "raw", "storage": "raw" }
                                }]
                            }
                        }
                    },
                    "policy": {"allowed_sources": ["events"]}
                }
            })
        );
        let mut output = Vec::new();
        serve_stdio(Cursor::new(input), &mut output).unwrap();
        let response: Value = serde_json::from_slice(&output).unwrap();
        assert_eq!(response["error"]["code"], "compile_failed");
        assert_eq!(response["error"]["diagnostics"][0]["code"], "LQL110");
        assert_eq!(
            response["error"]["diagnostics"][0]["canonical_code"],
            "LQL1100"
        );
        assert!(
            response["error"]["diagnostics"][0]["message"]
                .as_str()
                .unwrap_or_default()
                .contains("invalid raw_decrypt_function"),
            "unexpected error response: {response}"
        );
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
                check(json!(14), params, DiagnosticCodeVersion::V1)
                    .error
                    .unwrap()
                    .code,
                "invalid_params"
            );
        }
        assert!(check(
            json!(15),
            json!({"query": "from events"}),
            DiagnosticCodeVersion::V1
        )
        .error
        .is_none());
        assert!(check(
            json!(16),
            json!({"query": "from events", "target": "postgres"}),
            DiagnosticCodeVersion::V1,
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
                DiagnosticCodeVersion::V1,
            );
            assert!(
                response.error.is_none(),
                "advertised target {target} must compile"
            );
        }
    }

    fn rpc_call(id: u32, method: &str, params: Value) -> Value {
        let input = format!(
            "{}\n",
            json!({
                "id": id,
                "method": method,
                "protocol_version": PROTOCOL_VERSION,
                "language_version": LANGUAGE_VERSION,
                "params": params
            })
        );
        let mut output = Vec::new();
        serve_stdio(Cursor::new(input), &mut output).unwrap();
        serde_json::from_slice(&output).unwrap()
    }

    #[test]
    fn stdio_format_returns_canonical_output_and_diagnostics_on_error() {
        let res = rpc_call(
            30,
            "format",
            json!({"query": "FROM events | WHERE level = 'error' | TAKE 5"}),
        );
        assert!(res["error"].is_null());
        assert_eq!(
            res["result"]["formatted"],
            "from events\n| where level = \"error\"\n| limit 5"
        );
        assert_eq!(res["result"]["changed"], true);

        let err = rpc_call(31, "format", json!({"query": "from events | where"}));
        assert_eq!(err["error"]["code"], "format_failed");
        assert!(err["error"]["diagnostics"].is_array());
    }

    #[test]
    fn stdio_complete_uses_query_position_target_and_custom_schema() {
        let query = "from audit | extend extra_ms = 1 | where ext";
        let res = rpc_call(
            32,
            "complete",
            json!({
                "query": query,
                "position": query.len(),
                "target": "duckdb",
                "schema": {
                    "schema_version": "v1",
                    "sources": {
                        "audit": {
                            "physical": "audit_rows",
                            "fields": [{
                                "name": "external_id",
                                "field_type": "string",
                                "nullable": false,
                                "physical": {
                                    "source": "audit_rows",
                                    "column": "external_id",
                                    "storage": "projection"
                                }
                            }]
                        }
                    }
                }
            }),
        );
        assert!(res["error"].is_null());
        let labels: Vec<&str> = res["result"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|item| item["label"].as_str())
            .collect();
        assert!(labels.contains(&"external_id"), "got {labels:?}");
        assert!(labels.contains(&"extra_ms"), "got {labels:?}");
    }

    #[test]
    fn stdio_explain_returns_redacted_plan_and_diagnostics_on_error() {
        let res = rpc_call(
            33,
            "explain",
            json!({
                "query": r#"from events | where message = "secret-lit" and event_id = $tok | summarize p95(duration_ms) by service"#,
                "target": "clickhouse",
                "parameters": {"tok": {"type": "string", "value": "secret-param"}}
            }),
        );
        assert!(res["error"].is_null());
        let serialized = serde_json::to_string(&res).unwrap();
        assert!(!serialized.contains("secret-lit"));
        assert!(!serialized.contains("secret-param"));
        assert_eq!(res["result"]["plan"]["target"], "clickhouse");
        assert!(res["result"]["plan"]["stages"].is_array());
        assert!(res["result"]["plan"]["capabilities"].is_array());

        let err = rpc_call(
            34,
            "explain",
            json!({"query": "from events | where missing_col = 1", "target": "duckdb"}),
        );
        assert_eq!(err["error"]["code"], "explain_failed");
        assert_eq!(err["error"]["diagnostics"][0]["code"], "LQL102");
        assert_eq!(err["error"]["diagnostics"][0]["canonical_code"], "LQL1002");
    }

    #[test]
    fn stdio_functions_and_ast_return_structured_payloads() {
        let funcs = rpc_call(35, "functions", Value::Null);
        assert!(funcs["error"].is_null());
        let list = funcs["result"]["functions"].as_array().unwrap();
        assert_eq!(list.len(), crate::functions::FUNCTION_CATALOG.len());

        let ast_res = rpc_call(36, "ast", json!({"query": "from events | limit 3"}));
        assert!(ast_res["error"].is_null());
        assert_eq!(
            ast_res["result"]["ast"]["statements"]
                .as_array()
                .unwrap()
                .len(),
            2
        );

        let ast_err = rpc_call(37, "ast", json!({"query": "not a valid query"}));
        assert_eq!(ast_err["error"]["code"], "ast_failed");
        assert!(ast_err["error"]["diagnostics"].is_array());
    }

    #[test]
    fn stdio_rejects_invalid_utf8_and_keeps_serving() {
        let mut input = vec![0xff, 0xfe, 0xfd, b'\n'];
        let valid = json!({
            "id": 99, "method": "version", "protocol_version": 1, "language_version": "0.1"
        });
        input.extend_from_slice(serde_json::to_string(&valid).unwrap().as_bytes());
        input.push(b'\n');

        let mut output = Vec::new();
        serve_stdio(Cursor::new(input), &mut output).unwrap();
        let responses: Vec<Value> = output
            .split(|&byte| byte == b'\n')
            .filter(|line| !line.is_empty())
            .map(|line| serde_json::from_slice(line).unwrap())
            .collect();
        assert_eq!(responses.len(), 2);
        assert_eq!(responses[0]["id"], Value::Null);
        assert_eq!(responses[0]["error"]["code"], "invalid_utf8");
        assert_eq!(responses[1]["id"], 99);
        assert!(responses[1]["result"].is_object());
    }

    #[test]
    fn stdio_rejects_oversized_request_id() {
        let oversized_id = "x".repeat(MAX_ID_BYTES + 1);
        let input = format!(
            "{}\n",
            json!({
                "id": oversized_id,
                "method": "version",
                "protocol_version": 1,
                "language_version": "0.1"
            })
        );
        let mut output = Vec::new();
        serve_stdio(Cursor::new(input), &mut output).unwrap();
        let response: Value = serde_json::from_slice(&output).unwrap();
        assert_eq!(response["id"], Value::Null);
        assert_eq!(response["error"]["code"], "invalid_request");
        assert!(response["error"]["message"]
            .as_str()
            .unwrap()
            .contains("request id exceeds"));
    }

    #[test]
    fn stdio_rejects_oversized_query_in_compile_and_check() {
        let oversized_query = format!(
            "from events | where message = \"{}\"",
            "a".repeat(CompileLimits::default().max_query_bytes + 1)
        );
        for (method, expected_code) in [("compile", "compile_failed"), ("check", "check_failed")] {
            let input = format!(
                "{}\n",
                json!({
                    "id": 50,
                    "method": method,
                    "protocol_version": 1,
                    "language_version": "0.1",
                    "params": {"query": oversized_query, "target": "duckdb"}
                })
            );
            let mut output = Vec::new();
            serve_stdio(Cursor::new(input), &mut output).unwrap();
            let response: Value = serde_json::from_slice(&output).unwrap();
            assert_eq!(response["error"]["code"], expected_code);
            assert_eq!(response["error"]["diagnostics"][0]["code"], "LQL005");
        }
    }

    #[test]
    fn stdio_compile_syntax_error_with_custom_schema_returns_compile_failed_and_diagnostics() {
        let input = format!(
            "{}\n",
            json!({
                "id": 60,
                "method": "compile",
                "protocol_version": 1,
                "language_version": "0.1",
                "params": {
                    "query": "from events | where @@@",
                    "target": "duckdb",
                    "schema": {
                        "schema_version": "v1",
                        "sources": {
                            "events": {
                                "physical": "events",
                                "fields": [{
                                    "name": "message",
                                    "field_type": "string",
                                    "nullable": false,
                                    "physical": {
                                        "source": "events",
                                        "column": "message",
                                        "storage": "column"
                                    }
                                }]
                            }
                        }
                    }
                }
            })
        );
        let mut output = Vec::new();
        serve_stdio(Cursor::new(input), &mut output).unwrap();
        let response: Value = serde_json::from_slice(&output).unwrap();
        assert_eq!(response["id"], 60);
        assert_eq!(response["error"]["code"], "compile_failed");
        let diagnostics = response["error"]["diagnostics"].as_array().unwrap();
        assert!(
            !diagnostics.is_empty(),
            "syntax errors must return structured diagnostics even with a custom schema"
        );
        assert_eq!(diagnostics[0]["code"], "LQL001");
    }

    #[test]
    fn stdio_check_enforces_query_policy_and_parameters() {
        let valid_query = "from events | limit 10";
        let allowed = check(
            json!(29),
            json!({
                "query": valid_query,
                "target": "duckdb",
                "policy": {
                    "allowed_sources": ["events"],
                    "max_result_rows": 100
                }
            }),
            DiagnosticCodeVersion::V1,
        );
        assert!(
            allowed.error.is_none(),
            "allowed valid table must pass check: {:?}",
            allowed.error
        );
        assert_eq!(allowed.result.unwrap()["ok"], true);

        let disallowed = check(
            json!(30),
            json!({
                "query": valid_query,
                "target": "duckdb",
                "policy": {
                    "allowed_sources": ["traces"],
                    "max_result_rows": 100
                }
            }),
            DiagnosticCodeVersion::V1,
        );
        let err = disallowed
            .error
            .expect("disallowed valid source must fail check");
        assert_eq!(err.code, "check_failed");
        let diags = err.diagnostics.expect("diagnostics must be present");
        assert_eq!(diags[0].code, "LQL110");
        assert!(
            diags[0]
                .message
                .contains("source 'events' is not declared or allowed"),
            "unexpected diagnostic message: {}",
            diags[0].message
        );
        let span = diags[0]
            .primary_span
            .expect("source policy diagnostic must carry primary_span");
        assert_eq!(&valid_query[span.start..span.end], "events");

        let too_complex = check(
            json!(31),
            json!({
                "query": "from events | where service = \"api\" | limit 10",
                "target": "duckdb",
                "policy": {
                    "allowed_sources": ["events"],
                    "max_complexity": 2
                }
            }),
            DiagnosticCodeVersion::V1,
        );
        let complexity_err = too_complex
            .error
            .expect("complexity limit violation must fail check");
        assert_eq!(complexity_err.code, "check_failed");
        let complexity_diags = complexity_err
            .diagnostics
            .expect("diagnostics must be present");
        assert_eq!(complexity_diags[0].code, "LQL103");
        assert!(
            complexity_diags[0]
                .message
                .contains("query complexity exceeds policy limit"),
            "unexpected complexity diagnostic: {}",
            complexity_diags[0].message
        );

        let sensitive = check(
            json!(32),
            json!({
                "query": "from events | project message | limit 10",
                "target": "duckdb",
                "policy": {
                    "allowed_sources": ["events"],
                    "sensitive_fields": ["message"]
                }
            }),
            DiagnosticCodeVersion::V1,
        );
        let sensitive_err = sensitive
            .error
            .expect("sensitive field access must fail check");
        assert_eq!(sensitive_err.code, "check_failed");
        let sensitive_diags = sensitive_err
            .diagnostics
            .expect("diagnostics must be present");
        assert_eq!(sensitive_diags[0].code, "LQL120");
        assert!(
            sensitive_diags[0]
                .message
                .contains("field 'message' is sensitive and unavailable"),
            "unexpected sensitive field diagnostic: {}",
            sensitive_diags[0].message
        );

        let with_param = check(
            json!(33),
            json!({
                "query": "from events | where service = $svc | limit 10",
                "target": "duckdb",
                "parameters": { "svc": { "type": "string", "value": "api" } },
                "policy": {
                    "allowed_sources": ["events"],
                    "max_result_rows": 100
                }
            }),
            DiagnosticCodeVersion::V1,
        );
        assert!(
            with_param.error.is_none(),
            "valid parameterized check failed: {:?}",
            with_param.error
        );
        assert_eq!(with_param.result.unwrap()["ok"], true);

        let missing_param = check(
            json!(34),
            json!({
                "query": "from events | where service = $svc | limit 10",
                "target": "duckdb",
                "parameters": {}
            }),
            DiagnosticCodeVersion::V1,
        );
        let missing_err = missing_param
            .error
            .expect("missing parameter must fail check");
        assert_eq!(missing_err.code, "check_failed");
        let missing_diags = missing_err
            .diagnostics
            .expect("diagnostics must be present");
        assert_eq!(missing_diags[0].code, "LQL103");
        assert!(
            missing_diags[0]
                .message
                .contains("missing parameter '$svc'"),
            "unexpected missing parameter diagnostic: {}",
            missing_diags[0].message
        );
    }

    #[test]
    fn stdio_check_reports_exact_byte_span_for_double_equals() {
        let query = r#"from events | where service == "api""#;
        let response = check(
            json!(33),
            json!({"query": query, "target": "duckdb"}),
            DiagnosticCodeVersion::V1,
        );
        let err = response.error.expect("invalid query must fail check");
        assert_eq!(err.code, "check_failed");
        let diags = err.diagnostics.expect("diagnostics must be present");
        assert_eq!(diags[0].code, "LQL003");
        let span = diags[0].primary_span.expect("primary_span must be present");
        assert_eq!(&query[span.start..span.end], "==");
    }

    #[test]
    fn rpc_compile_and_check_reject_syntax_errors_with_diagnostics() {
        let query = "from events | where @#$%";
        let expected = crate::parse_diagnostics(query)
            .unwrap_err()
            .to_wire(DiagnosticCodeVersion::V1);

        let compile_resp = compile(
            json!(30),
            json!({"query": query, "target": "duckdb"}),
            DiagnosticCodeVersion::V1,
        );
        let compile_err = compile_resp.error.expect("compile error");
        assert_eq!(compile_err.code, "compile_failed");
        assert_eq!(compile_err.diagnostics.unwrap(), expected);

        let check_resp = check(
            json!(31),
            json!({"query": query, "target": "duckdb"}),
            DiagnosticCodeVersion::V1,
        );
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
        assert_eq!(diag["canonical_code"], "LQL0003");
        assert_eq!(diag["legacy_code"], "LQL003");
        assert_eq!(diag["severity"], "error");
        assert_eq!(diag["message"], "unexpected token 'where', expected |");
        assert_eq!(diag["primary_span"]["start"], expected_start);
        assert_eq!(diag["primary_span"]["end"], expected_end);
        assert!(diag["labels"].is_array());
    }

    #[test]
    fn stdio_protocol_v1_and_v2_negotiate_diagnostic_code_versions() {
        let query = "from events | where nonexistent_field = 1";
        let input = format!(
            "{}\n{}\n{}\n{}\n",
            json!({
                "id": 100, "method": "handshake", "protocol_version": PROTOCOL_VERSION,
                "language_version": LANGUAGE_VERSION, "params": Value::Null
            }),
            json!({
                "id": 101, "method": "handshake", "protocol_version": PROTOCOL_VERSION_V2,
                "language_version": LANGUAGE_VERSION, "params": Value::Null
            }),
            json!({
                "id": 102, "method": "compile", "protocol_version": PROTOCOL_VERSION,
                "language_version": LANGUAGE_VERSION,
                "params": { "query": query, "target": "duckdb" }
            }),
            json!({
                "id": 103, "method": "compile", "protocol_version": PROTOCOL_VERSION_V2,
                "language_version": LANGUAGE_VERSION,
                "params": { "query": query, "target": "duckdb" }
            }),
        );
        let mut output = Vec::new();
        serve_stdio(Cursor::new(input), &mut output).unwrap();
        let responses: Vec<Value> = String::from_utf8(output)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(responses.len(), 4);

        assert_eq!(responses[0]["result"]["protocol_version"], 1);
        assert_eq!(responses[0]["result"]["diagnostic_code_version"], "v1");
        assert_eq!(
            responses[0]["result"]["supported_protocol_versions"],
            json!([1, 2])
        );

        assert_eq!(responses[1]["result"]["protocol_version"], 2);
        assert_eq!(responses[1]["result"]["diagnostic_code_version"], "v2");

        let v1_diag = &responses[2]["error"]["diagnostics"][0];
        assert_eq!(v1_diag["code"], "LQL102");
        assert_eq!(v1_diag["canonical_code"], "LQL1002");
        assert_eq!(v1_diag["legacy_code"], "LQL102");

        let v2_diag = &responses[3]["error"]["diagnostics"][0];
        assert_eq!(v2_diag["code"], "LQL1002");
        assert_eq!(v2_diag["canonical_code"], "LQL1002");
        assert_eq!(v2_diag["legacy_code"], "LQL102");

        // v1 client can also opt into v2 diagnostic codes per request
        let opt_in = rpc_call(
            104,
            "compile",
            json!({ "query": query, "target": "duckdb", "diagnostic_codes": "v2" }),
        );
        assert_eq!(opt_in["error"]["diagnostics"][0]["code"], "LQL1002");
        assert_eq!(opt_in["error"]["diagnostics"][0]["legacy_code"], "LQL102");
    }

    #[test]
    fn stdio_compile_applies_offset_before_max_result_rows_limit() {
        for target in ["duckdb", "postgres", "clickhouse"] {
            let res = rpc_call(
                40,
                "compile",
                json!({
                    "query": "from events",
                    "target": target,
                    "policy": {"max_result_rows": 21},
                    "offset": 40
                }),
            );
            assert!(res["error"].is_null(), "target {target}: {res}");
            let sql = res["result"]["plan"]["sql"].as_str().unwrap();
            let offset_pos = sql
                .find("OFFSET ")
                .unwrap_or_else(|| panic!("target {target}: missing OFFSET in {sql}"));
            let limit_pos = sql
                .find("LIMIT ")
                .unwrap_or_else(|| panic!("target {target}: missing LIMIT in {sql}"));
            assert!(
                offset_pos < limit_pos,
                "target {target}: expected OFFSET before LIMIT in {sql}"
            );
            let params = res["result"]["plan"]["parameters"].as_array().unwrap();
            assert_eq!(params.len(), 2, "target {target}: {params:?}");
            assert_eq!(params[0]["value"], 40);
            assert_eq!(params[1]["value"], 21);
        }

        let zero_offset = rpc_call(
            41,
            "compile",
            json!({
                "query": "from events",
                "target": "duckdb",
                "policy": {"max_result_rows": 11},
                "offset": 0
            }),
        );
        assert!(zero_offset["error"].is_null());
        let sql = zero_offset["result"]["plan"]["sql"].as_str().unwrap();
        assert!(
            !sql.contains("OFFSET "),
            "zero offset should not emit OFFSET: {sql}"
        );
        assert!(sql.contains("LIMIT "));
    }

    #[test]
    fn stdio_complete_rejects_oversized_query_with_complete_failed() {
        let oversized = format!(
            "from events | where message = \"{}\"",
            "a".repeat(crate::limits::DEFAULT_MAX_QUERY_BYTES + 64)
        );
        let res = rpc_call(
            42,
            "complete",
            json!({
                "query": oversized,
                "target": "duckdb"
            }),
        );
        assert_eq!(res["id"], 42);
        assert_eq!(res["error"]["code"], "complete_failed");
        assert_eq!(res["error"]["diagnostics"][0]["code"], "LQL005");
    }

    #[test]
    fn stdio_explain_enforces_limits_and_single_pass_schema_resolution() {
        let oversized = format!(
            "from events | where message = \"{}\"",
            "a".repeat(crate::limits::DEFAULT_MAX_QUERY_BYTES + 64)
        );
        let res = rpc_call(
            43,
            "explain",
            json!({
                "query": oversized,
                "target": "duckdb"
            }),
        );
        assert_eq!(res["id"], 43);
        assert_eq!(res["error"]["code"], "explain_failed");
        assert_eq!(res["error"]["diagnostics"][0]["code"], "LQL005");

        let ok = rpc_call(
            44,
            "explain",
            json!({
                "query": "from events | where level = \"error\" | limit 5",
                "target": "duckdb",
                "policy": {"max_time_ms": 5000}
            }),
        );
        assert!(ok["error"].is_null(), "explain should succeed: {ok}");
        assert_eq!(ok["result"]["plan"]["stages"].as_array().unwrap().len(), 3);
    }
}
