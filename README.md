# LOZA Query Language (LQL)

LQL is a small, typed-by-validation, Kusto-inspired query language that compiles to DuckDB, ClickHouse, and PostgreSQL SQL in the Rust library and Collector-managed connections. It is designed for LOZA wide-event data and can run as a Rust library, a native CLI, or a WASM module.

## Current release

- Crate: `lql`
- Version: `0.5.1`
- Library and Collector targets: DuckDB, ClickHouse, and PostgreSQL
- Offline `lql` CLI targets: DuckDB (`compile`, default), ClickHouse (`compile-ch` or `compile --target clickhouse`), and PostgreSQL (`compile --target postgres`)
- Inputs: pipeline queries beginning with `from`

## Quick start

Example LQL query:

```lql
from events | where level = "error" | summarize count() by service | sort count desc | limit 10
```

Offline CLI commands (`compile` defaulting to DuckDB with optional `--target <duckdb|clickhouse|postgres>`, `compile-ch` for ClickHouse, `check` for validation):

```bash
cargo run --bin lql -- compile 'from events | where level = "error" | summarize count() by service | sort count desc | limit 10'
cargo run --bin lql -- compile-ch 'from events | where service contains "api" | limit 20'
cargo run --bin lql -- check 'from events | where duration_ms > 1000'
```

Library usage:

```rust
use lql::{render_query, Target};

let query = r#"from events | where level = "error" | limit 10"#;
let plan = render_query(query, Target::DuckDB)?;
// `plan.sql` contains bind placeholders and `plan.parameters` holds the values.
// Pass both to your driver so values are bound, never string-interpolated.
```

For untrusted queries, always use `render_query_with_options` (with an explicit
`QueryPolicy` and trusted `scope`) or `render_query` /
`render_query_with_parameters`, and bind the returned `plan.parameters` through
your database driver. This enforces source/field allowlists, sensitive fields,
row/parameter limits, and scope filters while keeping all values parameterized.

> [!WARNING]
> The legacy `compile_with_policy`, `compile_to_duckdb`, `compile_to_clickhouse`,
> `compile_to_postgres`, and `compile` helpers inline filter/literal values
> directly into the SQL string. While `compile_with_policy` enforces an explicit
> `QueryPolicy` and scope (whereas `compile_to_*` and `compile` use the
> permissive `QueryPolicy::default()`), all of these string-returning helpers
> inline values and remain **trusted-tooling-only** helpers best suited to
> static queries. When any part of a query comes from an untrusted source, use
> `render_query_with_options` (or `render_query` /
> `render_query_with_parameters`) and bind the returned parameters through your
> database driver instead.

## Specifications

Versioned specifications for LQL `0.5.1` (language version `0.1`, JSON-RPC protocol version `1`) live under [`docs/`](docs/README.md):

- [Grammar](docs/grammar.md) — lexical rules, literals, operators, pipeline stages, and parser recursion limit
- [Semantics](docs/semantics.md) — lexical stage scoping, type rules, dialect differences, parameter binding, trusted scope, and diagnostics
- [Function Catalog](docs/function-catalog.md) — scalar functions (`FUNCTION_CATALOG`) and `summarize` aggregates across DuckDB, ClickHouse, and PostgreSQL
- [Schema Contract](docs/schema.md) — `v1` schema documents, physical storage mappings, safety limits, and bundled `loza-v1` schema
- [Query Policy](docs/policy.md) — `QueryPolicy` guardrails, wildcard restrictions, and policy diagnostic codes
- [JSON-RPC & WASM Protocol](docs/protocol.md) — `serve --stdio` framing, RPC methods, `CompiledQuery` envelopes, and browser WASM exports

## CLI subcommands

The `lql` binary (`src/bin/lql.rs`) supports offline compilation, validation, JSON-RPC serving, and Collector-backed live queries. Global flags `--help` (`-h`), `--version` (`-v`), and `--json` may be passed before the subcommand (`--json` is also accepted after offline subcommands):

| Subcommand | Usage | Description |
| --- | --- | --- |
| `compile` | `lql compile [--target <duckdb\|clickhouse\|postgres>] [--json] <query>` | Compile LQL to a parameterized plan (defaults to DuckDB; reads stdin if `<query>` is omitted) |
| `compile-ch` | `lql compile-ch [--json] <query>` | Compile LQL to a ClickHouse parameterized plan (reads stdin if `<query>` is omitted) |
| `check` | `lql check [--target <duckdb\|clickhouse\|postgres>] [--json] <query>` | Parse and analyze LQL against default target options |
| `format` | `lql format [--check] [--json] [<query>]` | Format LQL canonically (or verify formatting with `--check`) |
| `complete` | `lql complete [--position <offset>] [--target <target>] [--json] [<query>]` | Return context-aware completion items for a query and cursor offset |
| `explain` | `lql explain [--target <target>] [--json] [<query>]` | Produce a redacted logical explain plan with target capability decisions |
| `functions` | `lql functions [--json]` | List scalar function catalog metadata |
| `ast` | `lql ast [--json] [<query>]` | Parse LQL and emit its serializable `Pipeline` AST |
| `fields` | `lql fields [--json]` | List known fields from the default `loza-v1` schema |
| `manifest` | `lql manifest [--json]` | Export compiler language metadata manifest JSON for editor integrations |
| `catalog` | `lql catalog` | Print the structured LQL language catalog JSON |
| `serve --stdio` | `lql serve --stdio` | Start the line-delimited JSON-RPC compiler service (`protocol_version = 1`, `language_version = "0.1"`) |
| `query` | `lql query --dsn <loza://...> --query <source> [--database-connection NAME] [--param name=value] [--param-string name=value] [--limit N] [--format table\|json\|csv] [--json]` | Run a query against a Collector endpoint (reads stdin if `--query` is omitted) |
| `connect` | `lql connect [<dsn>] [--database-connection NAME]` | Open an interactive LQL shell against a Collector DSN |
| `shell` | `lql shell [<dsn>] [--database-connection NAME]` | Alias for `connect` |

Additional connection flags for `query`, `connect`, and `shell`: `--endpoint`, `--collector`, `--env`, `--service`, `--username`, `--password-env`, and `--api-key-env` (plain `--password` and `--api-key` are rejected).

## WASM exports

When compiled for `wasm32-unknown-unknown` (`wasm-pack build . --target web --release`), `src/lib.rs` exports `wasm_bindgen` functions for browser editor integration (never server authorization):

- `compile(input: &str, options: JsValue) -> Result<JsValue, JsValue>` — compiles LQL using structured `CompileOptions` and returns a structured `CompiledQuery` JS object, or a JS array of `Diagnostic` objects on failure.
- `check(input: &str, options: JsValue) -> Result<JsValue, JsValue>` — validates LQL using structured `CompileOptions` and returns a structured `CheckResult` JS object, or a JS array of `Diagnostic` objects on failure.
- `compile_to_duckdb(input: &str) -> Result<String, JsValue>` — returns DuckDB SQL with parameters inlined (trusted-tooling-only), or a JS array of `Diagnostic` objects on failure.
- `compile_to_clickhouse(input: &str) -> Result<String, JsValue>` — returns ClickHouse SQL with parameters inlined (trusted-tooling-only), or a JS array of `Diagnostic` objects on failure.
- `compile_to_postgres(input: &str) -> Result<String, JsValue>` — returns PostgreSQL SQL with parameters inlined (trusted-tooling-only), or a JS array of `Diagnostic` objects on failure.
- `validate(input: &str) -> Result<JsValue, JsValue>` — returns a structured `CheckResult` JS object when valid, or a JS array of `Diagnostic` objects on failure.
- `known_fields() -> JsValue` — returns a JS array of known field names from the default `loza-v1` schema.
- `language_catalog() -> String` — returns a pretty-printed JSON `LanguageCatalog` describing LQL keywords, operators, functions, and known fields (fallback `"{}"`).
- `parse(input: &str) -> Result<String, JsValue>` — parses LQL and returns the serialized `Pipeline` AST JSON, or a JSON array string of `Diagnostic` objects on failure.
- `ast(input: &str) -> Result<String, JsValue>` — alias for `parse(input)`.
- `analyze(input: &str, target: Option<String>) -> Result<String, JsValue>` — analyzes LQL for the optional target (default `"duckdb"`) and returns the serialized `TypedPipeline` JSON, or diagnostics JSON on failure.
- `format(input: &str) -> Result<String, JsValue>` — formats LQL canonically and returns `{ formatted, changed }` JSON, or diagnostics JSON on failure.
- `complete(input: &str, position: usize, target: Option<String>, schema_json: Option<String>) -> Result<String, JsValue>` — returns context-aware `CompletionResult` JSON for the cursor byte offset, target, and optional schema document.
- `explain(input: &str, target: Option<String>, parameters_json: Option<String>) -> Result<String, JsValue>` — returns a redacted logical `ExplainPlan` JSON for the target and optional parameter map, or diagnostics JSON on failure.
- `functions() -> String` — returns a sorted JSON array string of `FunctionMetadata` entries from `FUNCTION_CATALOG` (fallback `"[]"`).

PostgreSQL compilation is supported via the Rust library (`Target::PostgreSQL`, `render_query`, `compile_to_postgres`) and the JSON-RPC `compile` / `check` methods.

## Collector-managed database targets

The released client uses only `loza://` Collector DSNs for transport and
credentials. Pass `--database-connection NAME` to `query` or `shell` to select
a configured Collector connection. The selector is sent to the Collector; the
client never accepts or opens `postgres://`, `duckdb://`, or other direct
database DSNs. DuckDB is a server-side file path, while PostgreSQL and
ClickHouse use server-side host/port credentials.

## Security model: trusted scope

Queries that carry a trusted `scope` (via `render_query_with_context` /
`render_query_with_options`, or the `compile` RPC) have their `collector` and
`environment` predicates injected as a `where` filter **immediately after the
source stage** — before any user `where`, `summarize`, `project`, `extend`,
`distinct`, `sort` or `top`. The scope values are always bound as SQL
parameters, never inlined into the query text.

Applying the filter at the source means every later stage only ever sees rows
inside the caller's tenant/environment, and the scoped columns need not survive
aggregation or projection. Scope enforcement therefore cannot be bypassed by
reshaping the pipeline, and cannot fail just because a projection drops the
`collector` or `environment` column.
## Parser recursion limit

Deeply nested parentheses and function calls are bounded by a parser nesting
budget so that a malicious query returns a diagnostic instead of exhausting the
stack. The default is `128` nested expressions
(`lql::DEFAULT_MAX_DEPTH`); exceeding it produces diagnostic `LQL004`
("expression nesting depth exceeds the configured limit").

The budget is configurable through the library API:

```rust
use lql::{parse, parse_with_max_depth, DEFAULT_MAX_DEPTH};

let query = r#"from events | where (((level = "error")))"#;
let pipeline = parse(query)?;                       // uses DEFAULT_MAX_DEPTH
let pipeline = parse_with_max_depth(query, 64)?;    // custom budget
```

`lql::parser::Parser::with_max_depth` provides the same control at the token
level, and `lql::parse_diagnostics_with_max_depth` returns the limit violation
as a structured diagnostic. All CLI, RPC, and WASM entry points use the safe
default.

## Diagnostic code compatibility & versioned rollout

To keep existing CLI, JSON-RPC (`protocol_version: 1`), and WebAssembly
consumers backward compatible while rolling out typed 4-digit `LQLxxxx`
diagnostic codes:

- **CLI**: defaults to `v1` (`LQLxxx`) codes while including `canonical_code`
  (`LQLxxxx`) in `--json` output; pass `--diagnostic-codes v2` or set
  `LQL_DIAGNOSTIC_CODES=v2` to emit 4-digit `code` values.
- **JSON-RPC (`lql serve --stdio`)**: `protocol_version: 1` defaults to `v1`
  codes (`LQLxxx` + `canonical_code`); `protocol_version: 2` (or per-request
  `params.diagnostic_codes: "v2"`) emits `v2` codes (`LQLxxxx` + `legacy_code`).
- **WebAssembly**: defaults to `v1` codes (`LQLxxx` + `canonical_code`); pass
  `{ diagnostic_codes: "v2" }` in `compile` / `check` options to opt into `v2`.

See `docs/semantics.md` and `docs/protocol.md` for the full `v1` ↔ `v2` mapping.

## Development

```bash
cargo test --all-features
cargo bench --bench lql_bench -- --test
cargo run --bin lql -- --help
```

See [`benches/README.md`](benches/README.md) for instructions on running the three-engine (DuckDB, ClickHouse, PostgreSQL) semantic equivalence suite and wide-event SQL execution benchmarks.

The archived 0.1 design plan is preserved for historical context in [`PLAN.md`](PLAN.md).
