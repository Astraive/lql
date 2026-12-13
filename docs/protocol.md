# LQL JSON-RPC Protocol & WASM Integration Specification

- **Crate version:** `0.5.1`
- **Protocol version:** `1` (`PROTOCOL_VERSION`)
- **Language version:** `0.1` (`LANGUAGE_VERSION`)
- **Source of truth:** `src/protocol.rs`, `src/lib.rs`, `src/compiler/mod.rs`

## 1. Stdio JSON-RPC Transport (`lql serve --stdio`)

Start the persistent compiler service with:

```bash
lql serve --stdio
```

- **Framing:** Newline-delimited JSON (NDJSON). One JSON object per line on stdin produces one JSON object followed by `\n` on stdout, flushed immediately. Blank lines are ignored.
- **Line size limit:** `MAX_LINE_BYTES = 8 * 1024 * 1024` (8 MiB, excluding the trailing newline). Oversized lines are drained without unbounded allocation and return error code `line_too_long` with `id: null`; the service then continues reading subsequent lines.

### Request Envelope (`RpcRequest`)

```json
{
  "id": 1,
  "method": "compile",
  "protocol_version": 1,
  "language_version": "0.1",
  "params": {}
}
```

Every request must carry `protocol_version: 1` and `language_version: "0.1"`. Mismatches return `version_mismatch`.

### Response Envelope (`RpcResponse`)

Success:

```json
{
  "id": 1,
  "result": { "...": "..." }
}
```

Error (`RpcError`):

```json
{
  "id": 1,
  "error": {
    "code": "compile_failed",
    "message": "LQL compilation failed",
    "diagnostics": [
      {
        "code": "LQL102",
        "severity": "error",
        "message": "unknown field 'bogus'; fields are resolved only from the current stage",
        "primary_span": { "start": 20, "end": 25 },
        "labels": []
      }
    ]
  }
}
```

## 2. JSON-RPC Methods

### `handshake`

Returns compiler metadata and canonical supported target names (`Target::ALL`):

```json
{
  "compiler_version": "0.5.1",
  "language_version": "0.1",
  "protocol_version": 1,
  "targets": ["duckdb", "clickhouse", "postgresql"]
}
```

### `version`

Returns compiler, language, and protocol versions:

```json
{
  "compiler_version": "0.5.1",
  "language_version": "0.1",
  "protocol_version": 1
}
```

### `compile`

Compiles an LQL query into a parameterized `CompiledQuery` plan.

**Parameters (`CompileParams`):**

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `query` | `string` | required | LQL pipeline source |
| `target` | `string` | `"duckdb"` | `"duckdb"`, `"clickhouse"`, `"postgres"`, or `"postgresql"` (case-insensitive) |
| `parameters` | `object \| null` | `null` | Map of `name -> { "type": "...", "value": ... }` for `$name` placeholders |
| `schema` | `object \| null` | `null` | Revisioned `v1` schema document (defaults to `Schema::loza_v1(target)`) |
| `policy` | `object \| null` | `null` | `QueryPolicy` document (defaults to `QueryPolicy::default()`) |
| `scope` | `object \| null` | `null` | Trusted scope (`{ "collector"?: string, "environment"?: string }`) injected after `from` |

**Result:**

```json
{
  "plan": {
    "target": "duckdb",
    "sql": "SELECT * FROM (SELECT * FROM (SELECT ...) AS q WHERE (q.\"level\" = ?)) AS q LIMIT ?",
    "parameters": [
      { "logical_type": "string", "value": "error" },
      { "logical_type": "int", "value": 10 }
    ],
    "output_schema": [
      { "name": "event_id", "field_type": "string", "nullable": false, "origin": "events" }
    ],
    "language_version": "0.1"
  }
}
```

### `check`

Parses and analyzes a query for a target using default `AnalysisOptions`.

**Parameters (`CheckParams`):**

- `query` (`string`, required)
- `target` (`string`, optional, default `"duckdb"`; accepts `"duckdb"`, `"clickhouse"`, `"postgres"`, `"postgresql"`)

**Result:** `{ "ok": true }` on success, or `check_failed` with `diagnostics`.

### `complete`

Returns context-aware completion items for a query and cursor UTF-8 byte offset, delegating to `lql::complete`.

**Parameters (`CompleteParams`):**

- `query` (`string`, optional, default `""`)
- `position` (`integer`, optional, default `query.len()`)
- `target` (`string`, optional, default `"duckdb"`)
- `schema` (`object | null`, optional, default `Schema::default_for(target)`)

**Result:** Serialized `CompletionResult` (`{ "items": [ ... ] }`).

### `format`

Formats an LQL query canonically via `lql::format`.

**Parameters:** `{ "query": "<lql>" }`

**Result:** `{ "formatted": "...", "changed": true|false }`, or `format_failed` with `diagnostics`.

### `explain`

Produces a redacted logical explain plan via `lql::explain_with_parameters`.

**Parameters:** `{ "query": "<lql>", "target"?: "duckdb"|"clickhouse"|"postgresql", "parameters"?: { ... }, "schema"?: { ... }, "policy"?: { ... } }`

**Result:** `{ "plan": { ... } }`, or `explain_failed` with `diagnostics`.

### `functions`

Returns sorted scalar function catalog metadata from `lql::functions()`.

**Result:** `{ "functions": [ ... ] }`.

### `ast`

Parses an LQL query and returns its serializable `Pipeline` AST via `lql::ast`.

**Parameters:** `{ "query": "<lql>" }`

**Result:** `{ "ast": { "statements": [ ... ] } }`, or `ast_failed` with `diagnostics`.

## 3. JSON-RPC Error Codes

| Code | Meaning |
| --- | --- |
| `line_too_long` | Request line exceeded `MAX_LINE_BYTES` (8 MiB) |
| `invalid_utf8` | Request line was not valid UTF-8 |
| `invalid_request` | Request line was not valid `RpcRequest` JSON or `request.id` exceeded `MAX_ID_BYTES` (1024 bytes) |
| `version_mismatch` | `protocol_version != 1` or `language_version != "0.1"` |
| `method_not_found` | Unknown RPC `method` |
| `invalid_params` | `params` failed deserialization for the requested method |
| `invalid_target` | Unsupported `target` name |
| `invalid_policy` | `policy` document failed validation (unknown field or zero limit) |
| `invalid_schema` | `schema` document failed `v1` validation |
| `compile_failed` | Parse, analysis, policy, or render failure (`diagnostics` populated) |
| `check_failed` | Parse or analysis failure (`diagnostics` populated) |
| `format_failed` | Parse failure during canonical formatting (`diagnostics` populated) |
| `explain_failed` | Parse, analysis, or policy failure during explain (`diagnostics` populated) |
| `ast_failed` | Parse failure during AST generation (`diagnostics` populated) |

## 4. WASM Exports

When built for `wasm32-unknown-unknown` (e.g., via `wasm-pack build . --target web --release`), `src/lib.rs` exports `#[wasm_bindgen]` functions intended for browser editor feedback (never server authorization or trust):

| Export | Signature | Success Return | Error Return (`JsValue`) |
| --- | --- | --- | --- |
| `compile_to_duckdb` | `(input: &str) -> Result<String, JsValue>` | DuckDB SQL string (parameters inlined; trusted-tooling-only) | JSON array string of `Diagnostic` objects (`serde_json::to_string(&bundle.diagnostics)`) |
| `compile_to_clickhouse` | `(input: &str) -> Result<String, JsValue>` | ClickHouse SQL string (parameters inlined; trusted-tooling-only) | JSON array string of `Diagnostic` objects (`serde_json::to_string(&bundle.diagnostics)`) |
| `validate` | `(input: &str) -> Result<String, JsValue>` | `"{}"` (empty JSON object string) | JSON array string of `Diagnostic` objects (`serde_json::to_string(&bundle.diagnostics)`) |
| `known_fields` | `() -> String` | Sorted JSON array string of known field names from `Schema::default_for(Target::DuckDB)` (fallback `"[]"`) | N/A |
| `language_catalog` | `() -> String` | Pretty-printed JSON `LanguageCatalog` string from `language_catalog_json()` (fallback `"{}"`) | N/A |
| `parse` | `(input: &str) -> Result<String, JsValue>` | JSON string of serialized `Pipeline` AST | JSON array string of `Diagnostic` objects |
| `ast` | `(input: &str) -> Result<String, JsValue>` | JSON string of serialized `Pipeline` AST (alias for `parse`) | JSON array string of `Diagnostic` objects |
| `analyze` | `(input: &str, target: Option<String>) -> Result<String, JsValue>` | JSON string of serialized `TypedPipeline` for the target | JSON array string of `Diagnostic` objects |
| `format` | `(input: &str) -> Result<String, JsValue>` | JSON string of `FormatResult` (`{ formatted, changed }`) | JSON array string of `Diagnostic` objects |
| `complete` | `(input: &str, position: usize, target: Option<String>, schema_json: Option<String>) -> Result<String, JsValue>` | JSON string of `CompletionResult` | JSON array string of `Diagnostic` objects |
| `explain` | `(input: &str, target: Option<String>, parameters_json: Option<String>) -> Result<String, JsValue>` | JSON string of redacted `ExplainPlan` | JSON array string of `Diagnostic` objects |
| `functions` | `() -> String` | Sorted JSON array string of `FunctionMetadata` entries (fallback `"[]"`) | N/A |

PostgreSQL compilation is available via the Rust library (`Target::PostgreSQL`, `compile_to_postgres`, `render_query`), the JSON-RPC `compile` / `check` / `explain` / `complete` methods, and the `target` argument of the WASM `analyze` / `complete` / `explain` exports; it is not currently exported as a separate `compile_to_postgres` `wasm_bindgen` function.
