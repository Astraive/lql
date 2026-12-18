# LQL Specifications

- **Crate version:** `0.5.1`
- **Language version:** `0.1`
- **Protocol version:** `1`
- **Targets:** DuckDB (`duckdb`), ClickHouse (`clickhouse`), PostgreSQL (`postgresql`)

This directory contains the versioned specifications for the LOZA Query Language (LQL) compiler, CLI, JSON-RPC service, and WASM bindings. All specifications describe the shipped `0.5.1` behavior; unshipped roadmap features are marked explicitly as **planned**.

## Specification Index

| Specification | File | Scope |
| --- | --- | --- |
| Grammar | [`grammar.md`](grammar.md) | Lexical structure, literals, operators, pipeline stages, precedence, and parser recursion limit |
| Semantics | [`semantics.md`](semantics.md) | Lexical stage scoping, type system, dialect rules, parameter binding, trusted scope, and diagnostics |
| Function Catalog | [`function-catalog.md`](function-catalog.md) | Scalar function catalog (`FUNCTION_CATALOG`), aggregate functions, arities, return types, and SQL lowering |
| Schema Contract | [`schema.md`](schema.md) | Revisioned `v1` schema documents, physical storage mappings, validation limits, and bundled `loza-v1` schema |
| Query Policy | [`policy.md`](policy.md) | `QueryPolicy` fields, enforcement rules, wildcard restrictions, and policy diagnostic codes |
| JSON-RPC & WASM Protocol | [`protocol.md`](protocol.md) | `lql serve --stdio` JSON-RPC framing, methods, `CompiledQuery` envelopes, and browser `wasm_bindgen` exports |

## CLI Reference Summary

The `lql` binary (`src/bin/lql.rs`) provides both offline compiler commands and Collector-backed live query commands:

| Subcommand | Flags / Arguments | Purpose |
| --- | --- | --- |
| `lql compile` | `[--target duckdb\|clickhouse\|postgres] [--param name=value] [--param-string name=value] [--schema <json\|file>] [--policy <json\|file>] [--scope <json\|file>] [--json] <query>` | Compile a query to a parameterized SQL plan (reads stdin if `<query>` is omitted) |
| `lql compile-ch` | `[--param name=value] [--param-string name=value] [--schema <json\|file>] [--policy <json\|file>] [--scope <json\|file>] [--json] <query>` | Compile a query to a ClickHouse parameterized plan (alias for `compile --target clickhouse`) |
| `lql check` | `[--target duckdb\|clickhouse\|postgres] [--param name=value] [--param-string name=value] [--schema <json\|file>] [--policy <json\|file>] [--scope <json\|file>] [--json] <query>` | Parse, bind parameters/scope, and analyze a query using `CompileOptions` |
| `lql format` | `[--check] [--json] [<query>]` | Format a query canonically (or verify formatting with `--check`) |
| `lql complete` | `[--position <offset>] [--target <target>] [--json] [<query>]` | Return context-aware completion suggestions for a query and cursor offset |
| `lql explain` | `[--target <target>] [--json] [<query>]` | Produce a redacted logical explain plan with target capability decisions |
| `lql functions` | `[--json]` | List scalar function catalog metadata |
| `lql ast` | `[--json] [<query>]` | Parse a query and emit its serializable `Pipeline` AST |
| `lql fields` | `[--json]` | Print sorted known field names from the default `loza-v1` schema |
| `lql manifest` | `[--json]` | Export compiler language metadata manifest JSON for editor integrations |
| `lql catalog` | _(none)_ | Print the structured LQL language catalog JSON |
| `lql serve --stdio` | `--stdio` (required) | Run the persistent line-delimited JSON-RPC compiler service over stdin/stdout |
| `lql query` | `--dsn <loza://...>` \| `--endpoint <url>`, `--query <source>`, `[--database-connection NAME]`, `[--param name=value]`, `[--param-string name=value]`, `[--limit N]`, `[--format table\|json\|csv]`, `[--json]` | Execute a query through a Collector endpoint |
| `lql connect` | `[<dsn>] [--database-connection NAME]` | Start an interactive LQL shell connected to a Collector DSN |
| `lql shell` | `[<dsn>] [--database-connection NAME]` | Alias for `lql connect` |

Global flags before a subcommand: `--help` / `-h`, `--version` / `-v`, `--json`.

Additional connection flags for `query`, `connect`, and `shell`: `--collector`, `--env`, `--service`, `--username`, `--password-env`, `--api-key-env` (plain `--password` and `--api-key` are rejected). Only `loza://` Collector DSNs are accepted; direct database DSNs such as `postgres://` or `duckdb://` are not accepted by the client.

## WASM Exports Summary

When compiled for `wasm32`, `lql` exports the following `wasm_bindgen` functions (`src/lib.rs`). See [`protocol.md`](protocol.md#4-wasm-exports) for full return and error formats:

- `compile(input: &str, options: JsValue) -> Result<JsValue, JsValue>`
- `check(input: &str, options: JsValue) -> Result<JsValue, JsValue>`
- `compile_to_duckdb(input: &str) -> Result<String, JsValue>`
- `compile_to_clickhouse(input: &str) -> Result<String, JsValue>`
- `compile_to_postgres(input: &str) -> Result<String, JsValue>`
- `validate(input: &str) -> Result<JsValue, JsValue>`
- `known_fields() -> JsValue`
- `language_catalog() -> String`
- `parse(input: &str) -> Result<String, JsValue>`
- `ast(input: &str) -> Result<String, JsValue>`
- `analyze(input: &str, target: Option<String>) -> Result<String, JsValue>`
- `format(input: &str) -> Result<String, JsValue>`
- `complete(input: &str, position: usize, target: Option<String>, schema_json: Option<String>) -> Result<String, JsValue>`
- `explain(input: &str, target: Option<String>, parameters_json: Option<String>) -> Result<String, JsValue>`
- `functions() -> String`

## Automated Drift Verification

Documentation parity with `Cargo.toml`, `lql.yaml`, `src/functions.rs`, `src/protocol.rs`, `src/bin/lql.rs`, and `src/lib.rs` is enforced in CI by `scripts/check_docs_drift.py`.
