# LQL Query Policy Specification

- **Crate version:** `0.5.1`
- **Language version:** `0.1`
- **Source of truth:** `src/ir.rs` (`QueryPolicy`), `src/lib.rs` (`prepare_pipeline`)

`QueryPolicy` defines caller-owned guardrails enforced during semantic analysis — before SQL is emitted — so untrusted queries cannot access disallowed sources, sensitive fields, unbounded row counts, or excessive parameter counts.

## 1. Policy Schema

`QueryPolicy` is deserialized with `#[serde(deny_unknown_fields)]`. Any unrecognized field in a JSON policy object is rejected (`invalid_policy` in JSON-RPC).

```json
{
  "allowed_sources": ["events"],
  "allowed_fields": ["timestamp", "service", "level", "duration_ms"],
  "sensitive_fields": ["message", "http.client_ip"],
  "max_result_rows": 1000,
  "max_complexity": 16,
  "max_time_ms": 30000,
  "max_parameters": 32
}
```

### Field Reference

| Field | Type | Default | Enforcement |
| --- | --- | --- | --- |
| `allowed_sources` | `string[]` | `["events"]` | `from <source>` must be in `allowed_sources` (and match the loaded `Schema.source`). Empty strings are rejected at policy parse time. |
| `allowed_fields` | `string[]` | `[]` (unrestricted) | When non-empty, every referenced source field must equal an allowed entry or match a `<prefix>.*` child path. |
| `sensitive_fields` | `string[]` | `[]` | Any reference to a listed source field is rejected, even inside aliases (`project alias = sensitive_field`). |
| `max_result_rows` | `usize \| null` | `null` | When set (must be `> 0`), appends a `RelationNode::Limit(max_result_rows)` wrapper around the compiled pipeline. |
| `max_complexity` | `usize \| null` | `null` | When set (must be `> 0`), rejects pipelines with `statements.len() > max_complexity`. |
| `max_time_ms` | `u64 \| null` | `null` | When set, must be `> 0`. Reserved for caller/executor timeout budgets; validated at policy parse time. |
| `max_parameters` | `usize \| null` | `null` | When set (must be `> 0`), rejects requests where supplied parameter keys exceed `max_parameters`. Rendered SQL bind parameters are independently hard-capped at `10,000` by default. |
| `max_sql_bytes` | `usize \| null` | `null` | When set (must be `> 0`), caps rendered SQL byte length (defaults to `1 MiB`). |
| `max_ast_nodes` | `usize \| null` | `null` | When set (must be `> 0`), caps total AST expression nodes during analysis (defaults to `32,768`). |

Setting any numeric limit (`max_result_rows`, `max_complexity`, `max_time_ms`, `max_parameters`, `max_sql_bytes`, `max_ast_nodes`) to `0` fails policy validation.

## 2. Wildcard and Derived-Field Rules

- **Wildcard projections (`project *`, `distinct *`)**: Allowed when both `allowed_fields` and `sensitive_fields` are empty. Rejected with `LQL123` whenever either `allowed_fields` or `sensitive_fields` is configured, preventing wildcard bypass of field policies.
- **Derived aliases (`extend`, `project alias = expr`, `summarize`, `timeseries`)**: Policy checks evaluate source expressions **before** an alias is added to the derived-field set. Once a legal derived column is created, downstream stages may reference that derived column name even when `allowed_fields` is restricted.
- **Trusted scope**: Synthetic `where` predicates injected from `scope` (`collector`, `environment`) are validated alongside the pipeline and bound as SQL parameters.

## 3. Policy Diagnostic Codes

| Code | Condition |
| --- | --- |
| `LQL110` | `from <source>` is not declared in the schema or not listed in `allowed_sources` |
| `LQL120` | Query references a field listed in `sensitive_fields` |
| `LQL121` | Query references a source field not permitted by `allowed_fields` |
| `LQL122` | Supplied parameter keys exceed `max_parameters`, `$param` references exceed compile limit, or rendered bind parameters exceed default `10,000` |
| `LQL123` | Wildcard projection (`*`) used while `allowed_fields` or `sensitive_fields` is configured |
| `LQL124` | Rendered SQL output exceeds `max_sql_bytes` (or default `1 MiB`) |
| `LQL125` | Pipeline stage count exceeds `max_complexity` or AST expression node count exceeds `max_ast_nodes` (or default `32,768`) |

## 4. Trusted vs. Untrusted Entry Points

- **Untrusted queries**: Use `render_query_with_options`, `compile_with_policy`, `validate_query_with_options`, or the JSON-RPC `compile` method with an explicit `QueryPolicy`, `Schema`, and `scope`.
- **Trusted tooling only**: `compile`, `compile_to_duckdb`, `compile_to_clickhouse`, `compile_to_postgres`, `render_query`, and the WASM wrappers use `QueryPolicy::default()` (`allowed_sources: ["events"]`, no field/row/parameter limits).
