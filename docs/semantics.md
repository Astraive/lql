# LQL Semantic Rules Specification

- **Crate version:** `0.5.1`
- **Language version:** `0.1`
- **Source of truth:** `src/ir.rs`, `src/lib.rs`, `src/error.rs`, `src/compiler/mod.rs`

## 1. Compilation Pipeline

Public compilation follows a single deterministic sequence:

```text
source text -> parse (AST + spans) -> prepare (bind $params + inject scope) -> analyze (TypedPipeline IR) -> render (CompiledQuery)
```

Every stage in `TypedPipeline` is represented as a nested `RelationNode` (`Scan`, `Filter`, `Extend`, `Project`, `Aggregate`, `Distinct`, `Sort`, `Limit`, `Offset`, `TimeSeries`) and rendered as nested subqueries (`SELECT ... FROM (...) AS q`) so later stages never alter the semantics of earlier stages.

## 2. Stage-Aware Lexical Scoping

Each stage receives the exact column list produced by its predecessor:

- **`from <source>`**: Introduces all columns declared in `Schema` plus `ts` (`Timestamp`, nullable) and `raw` (`Json`, nullable) if not already present. The source must match `options.schema.source` and be listed in `policy.allowed_sources` (`LQL110`).
- **`where <expr>`**: Predicate must type-check to `bool` (`LQL103`). Output columns are unchanged.
- **`extend name = <expr>`**: Evaluates `<expr>` against input columns, then appends `name` (or replaces an existing column with the same name). Rejects reprojection if the input already contains duplicate column names (`LQL103`), unless wildcard preservation applies.
- **`project <expr_list>`**: Replaces the active column set with the projected expressions. Wildcard `*` expands to all current input columns. Omitted fields are no longer visible in subsequent stages (`LQL102`).
- **`distinct <expr_list>`**: Deduplicates and replaces the active column set with the listed expressions (same column resolution rules as `project`).
- **`summarize <aggs> [by <groups>]`**: Replaces the active column set with group expressions followed by aggregate outputs. Duplicate output names in the same `summarize` stage are rejected (`LQL103`).
- **`sort` / `top`**: Validates sort expressions against current columns. Every sort key renders explicit `NULLS FIRST` or `NULLS LAST` (defaulting to `NULLS LAST` when omitted) across DuckDB, ClickHouse, and PostgreSQL. `top N [asc|desc] [nulls first|last] by ...` lowers to `Sort` followed by `Limit(N)`. Output columns are unchanged.
- **`limit N` / `offset N`**: Output columns are unchanged.
- **`timeseries <duration>`**: Replaces the active column set with two non-nullable columns: `timestamp` (`timestamp`) and `count` (`int`).

### Dynamic `attrs.*` Paths

Any dotted field reference whose root segment is `attrs` (e.g., `attrs.region`) resolves to `ValueType::Dynamic` (`nullable: true`) even if not explicitly listed as a top-level column. All other unknown fields fail with `LQL102`.

## 3. Type System (`ValueType`)

The analyzer assigns one of the following logical types (`src/ir.rs`):

`bool`, `int`, `float`, `decimal`, `string`, `timestamp`, `duration`, `json`, `array`, `object`, `dynamic`, `unknown`.

### Operator Type Rules

- **Logical operators** (`and`, `or`, `not`): Require `bool` operands; return `bool`.
- **Unary minus** (`-`): Requires a numeric operand (`int`, `float`, or `decimal`); preserves operand type.
- **Arithmetic** (`+`, `-`, `*`, `/`, `%`):
  - `timestamp + duration` and `duration + timestamp` -> `timestamp`
  - `timestamp - duration` -> `timestamp`
  - `timestamp - timestamp` -> `duration`
  - Numeric operands (`int`, `float`, `decimal`):
    - If either operand is `float` -> `float`.
    - If either operand is `decimal` -> `float` for `/` on DuckDB and ClickHouse, otherwise `decimal`.
    - If both operands are `int` -> `float` for `/` on DuckDB and ClickHouse, `int` for `/` on PostgreSQL, and `int` for `+`, `-`, `*`, `%`.
  - Any other operand combination fails with `LQL103`.
- **Comparisons, string matching, regex, `in`, `between`**: Return `bool`.
- **Null equality**: `expr = null` renders to `(expr IS NULL)` and `expr != null` renders to `(expr IS NOT NULL)`.

### Target-Specific Type Differences

- **`avg(expr)`**: Returns `decimal` on PostgreSQL when `expr` is `int` or `decimal`; returns `float` on DuckDB, ClickHouse, and for `float` inputs on PostgreSQL.
- **Integer/decimal division (`/`)**: Returns `float` on DuckDB and ClickHouse; preserves `int`/`decimal` on PostgreSQL.

## 4. Named Parameter Binding

When compiling via `render_query_with_parameters`, `render_query_with_context`, `render_query_with_options`, `compile_with_policy`, or the JSON-RPC `compile` method:

- Every `$name` in the query must exist in the `parameters` object (`LQL103` if missing).
- Every key in `parameters` must be referenced by the query (`LQL104` if unused/unknown).
- Each parameter object has shape `{"type": "<type>", "value": <json_value>}` where `<type>` is one of:
  - `string` (JSON string)
  - `timestamp` (JSON string)
  - `int` (JSON integer)
  - `float` (JSON number)
  - `bool` (JSON boolean)
  - `null` (any value -> compiles directly to SQL `NULL` without adding a bind parameter)
  - `duration` (unsigned integer milliseconds)
  - `dynamic` (any JSON value)
- All non-null literal and parameter values are emitted as ordered bind parameters in `CompiledQuery.parameters` (`BoundValue`), never interpolated into SQL; `null` literals and `"type": "null"` parameters compile directly to SQL `NULL`.
  - DuckDB placeholders: `?`
  - ClickHouse placeholders: `{p0:Type}`, `{p1:Type}`, ...
  - PostgreSQL placeholders: `$1`, `$2`, ...

## 5. Trusted Scope Injection

When a caller supplies a non-null `scope` object containing `collector` and/or `environment` string fields:

- LQL injects a synthetic `where` stage (`collector = <bound>` and/or `environment = <bound>`) **immediately after `from`**, before any user `where`, `project`, `extend`, `summarize`, `distinct`, `sort`, `top`, or `timeseries`.
- Scope values are always bound as SQL parameters.
- Because the filter runs against base source columns before projections or aggregations, downstream stages cannot bypass tenant scope or fail when `collector` / `environment` are projected away.

## 6. Structured Diagnostics

All parse, analysis, policy, and render errors serialize as `DiagnosticBundle { diagnostics: Vec<Diagnostic> }` in Rust (using typed 4-digit `DiagnosticCode` values) and as `WireDiagnostic` across CLI, JSON-RPC, and WebAssembly boundaries:

```json
{
  "code": "LQL102",
  "canonical_code": "LQL1002",
  "legacy_code": "LQL102",
  "severity": "error",
  "message": "unknown field 'foo'; fields are resolved only from the current stage",
  "primary_span": { "start": 20, "end": 23 },
  "line": 1,
  "column": 21,
  "labels": [],
  "note": null,
  "fix": null
}
```

To support a non-breaking rollout from legacy 3-digit `LQLxxx` codes (`v1`) to typed 4-digit `LQLxxxx` codes (`v2`):
- **CLI** defaults to `v1` (`code: "LQL102"`, `canonical_code: "LQL1002"`); pass `--diagnostic-codes v2` or set `LQL_DIAGNOSTIC_CODES=v2` to emit 4-digit `code` values.
- **JSON-RPC (`lql serve --stdio`)** defaults to `v1` on `protocol_version: 1` and `v2` on `protocol_version: 2` (or via per-request `params.diagnostic_codes`).
- **WebAssembly** defaults to `v1` and accepts `{ diagnostic_codes: "v2" }` in `compile` / `check` options.

| Legacy (`v1`) | Canonical (`v2`) | Category | Meaning |
| --- | --- | --- | --- |
| `LQL001` | `LQL0001`, `LQL0006` | Lexer | Unexpected character (`LQL0001`) or invalid numeric literal (`LQL0006`) |
| `LQL002` | `LQL0002`, `LQL0005` | Lexer / Parser | Unexpected end of input (`LQL0002`) or unterminated string literal (`LQL0005`) |
| `LQL003` | `LQL0003` | Parser | Unexpected token |
| `LQL004` | `LQL0004` | Parser | Expression nesting depth exceeds configured limit (`DEFAULT_MAX_DEPTH = 128`) |
| `LQL100` | `LQL1000` | Analyzer | Query does not start with a `from` source |
| `LQL101` | `LQL1001`, `LQL2002` | Analyzer / Compiler | Unknown (`LQL1001`) or target-unsupported (`LQL2002`) scalar function |
| `LQL102` | `LQL1002`, `LQL1007` | Analyzer | Unknown (`LQL1002`) or ambiguous (`LQL1007`) field reference |
| `LQL103` | `LQL1003`, `LQL1008`, `LQL1009`, `LQL1011`, `LQL1204` | Analyzer / Policy | Type mismatch (`LQL1003`), duplicate output column (`LQL1008`), missing parameter (`LQL1009`), invalid parameter value (`LQL1011`), or policy complexity limit (`LQL1204`) |
| `LQL104` | `LQL1004`, `LQL1006`, `LQL1010` | Analyzer | Invalid duration (`LQL1004`), invalid function arity (`LQL1006`), or unknown/unused parameter (`LQL1010`) |
| `LQL105` | `LQL1005` | Analyzer | Invalid aggregation |
| `LQL110` | `LQL1100` | Policy | Source is not declared in schema or not in `allowed_sources` |
| `LQL120` | `LQL1200` | Policy | Sensitive field referenced (`sensitive_fields`) |
| `LQL121` | `LQL1201` | Policy | Field not permitted by `allowed_fields` |
| `LQL122` | `LQL1202` | Policy | Parameter count exceeds `max_parameters` |
| `LQL123` | `LQL1203` | Policy | Wildcard projection (`*`) disallowed when field policy is active |
| `LQL200` | `LQL2000`, `LQL2003`, `LQL2004` | Compiler | General compilation error (`LQL2000`), missing raw schema expression (`LQL2003`), or invalid bind index (`LQL2004`) |
| `LQL201` | `LQL2001` | Compiler | Aggregate missing required argument |
