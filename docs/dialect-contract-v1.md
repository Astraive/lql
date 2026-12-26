# LQL Dialect-Difference and Capability Contract (v1)

**Contract Version:** `1.0`  
**Machine-Readable Manifest:** `conformance/v1/dialect-contract.json`  
**Conformance Corpus:** `conformance/v1/corpus.json`  
**Golden Plan Snapshots:** `conformance/v1/golden_plans.json`  

## 1. Purpose

LQL compiles a single query language into parameterized SQL plans (`CompiledQuery`) for three target engines:

- **DuckDB** (`Target::DuckDB`)
- **ClickHouse** (`Target::ClickHouse`)
- **PostgreSQL** (`Target::PostgreSQL`)

Target parity is **semantic**, not textual SQL equality (see `PLAN.md`, Verification Matrix). When a feature is portable across all three targets, executing the compiled parameterized plan against identical seed datasets must produce identical normalized columns and rows.

This contract documents:
1. Parameter binding and type normalization rules across engines.
2. Every **intentional** cross-engine dialect difference enforced by the conformance harness.
3. Explicit compile-time capability and validation errors that must hold across all targets.
4. The auditable **known-failure** policy for tracking pre-existing compiler defects without masking new regressions.

---

## 2. Parameter Binding Protocol

All non-null LQL literals and bound `$name` parameters are emitted as ordered bind parameters in `CompiledQuery.parameters` rather than string-interpolated SQL. `null` literals and `"type": "null"` named parameters compile directly to SQL `NULL` without adding a bind parameter:

| Target | Placeholder Syntax | Native Binding Mechanism |
| --- | --- | --- |
| DuckDB | `?` (positional) | Prepared statement positional parameters |
| ClickHouse | `{p0:Type}`, `{p1:Type}`, ... | HTTP `param_pN` query parameters (TabSeparated encoding) |
| PostgreSQL | `$1`, `$2`, ... (1-based) | Extended query protocol typed bind parameters |

---

## 3. Intentional Cross-Engine Dialect Differences

Every intentional difference below is declared in `conformance/v1/dialect-contract.json` under `dialect_differences` and automatically validated by `lql-diff-harness`. (Both `typeof(expr)` and `/` on integer operands are normalized across all three targets—returning canonical LQL type names and floating-point division results respectively—and are therefore validated for exact cross-engine parity.)

### 3.1 Numeric Result Types (`avg`, `sum`, `count`, `percentile`)

- **Behavior:** PostgreSQL returns `NUMERIC` for `AVG(bigint)` and `SUM(bigint)`, whereas DuckDB and ClickHouse return `DOUBLE`/`Float64` or `Int64`/`UInt64`.
- **Harness Normalization:** Numeric values are compared semantically within each case's declared `float_tolerance` (default `1e-6`), while compiled `CompiledQuery.output_schema` types are locked per target in `conformance/v1/golden_plans.json`.

> **Note:** `typeof(expr)` (canonical LQL type labels), `/` on integer operands (floating-point division across DuckDB, ClickHouse, and PostgreSQL), explicit `NULLS LAST` default ordering in `sort`/`top`, and strict typed `Nullable(...)` raw JSON extraction (preserving SQL `NULL` for missing keys, JSON `null`, or mismatched JSON types) are normalized at SQL lowering time and verified for cross-engine parity.

### 3.2 Strict JSON-Type Raw Extraction Contract

Raw JSON fields declared in a schema (`storage: "raw"`) are lowered with strict JSON-type matching across DuckDB, ClickHouse, and PostgreSQL so that heterogeneous JSON payloads never coerce divergently or raise cast errors at query time:

| Schema Field Type | Accepted JSON Value | Mismatched Type / Overflow / Invalid Value | Normalized Output / Lowering |
| --- | --- | --- | --- |
| `int` (`FieldType::Integer`) | JSON integer within signed 64-bit bounds (`-9223372036854775808` ..= `9223372036854775807`); strings (e.g. `"5"`), floats (e.g. `3.5`), booleans, and 64-bit overflows are rejected | SQL `NULL` | `BIGINT` / `Nullable(Int64)` / `bigint` |
| `float` (`FieldType::Float`) | JSON number (integer or floating-point within IEEE-754 binary64 bounds) | SQL `NULL` | `DOUBLE` / `Nullable(Float64)` / `float8` |
| `decimal` (`FieldType::Decimal`) | JSON number | SQL `NULL` | `DECIMAL(38, 9)` / `Nullable(Decimal128(9))` / `numeric` |
| `bool` (`FieldType::Boolean`) | JSON boolean (`true`, `false`); strings (`"true"`) and numbers (`1`, `0`) are rejected | SQL `NULL` | `BOOLEAN` / `Nullable(Bool)` / `boolean` |
| `timestamp` (`FieldType::Timestamp`) | JSON string with a valid Gregorian ISO-8601 date/time; invalid calendar dates (e.g. `"2026-02-30T00:00:00Z"`) are rejected | SQL `NULL` | `TIMESTAMPTZ` / `Nullable(DateTime64(3))` / `timestamptz` |
| `duration` (`FieldType::Duration`) | JSON duration string (e.g. `"5 seconds"`, `"250 ms"`) | SQL `NULL` | `INTERVAL` / `Nullable(IntervalMillisecond)` / `interval` |
| `array` / `array<dynamic>` (`FieldType::Array`) | JSON array | SQL `NULL` | `VARCHAR[]` (DuckDB), `text[]` (PostgreSQL), `Nullable(String)` with `JSONLength`-backed `array_length()` (ClickHouse); `typeof()` returns `'array'` |
| `object` (`FieldType::Object`) | JSON object | SQL `NULL` | Compact JSON text (`JSON` / `Nullable(String)` / `text`); `typeof()` returns `'object'` |
| `dynamic` / `any` (`FieldType::Any`) | Any non-null JSON value (strings unquoted; objects/arrays as compact JSON text) | SQL `NULL` | `VARCHAR` / `Nullable(String)` / `text`; `typeof()` returns `'string'` |

---

## 4. Explicit Capability & Validation Errors

Unsupported functions, invalid arities, unknown schema fields, and unbound `$param` references must fail deterministically at compile time on **all three targets** with identical diagnostic codes:

| Diagnostic Code | Meaning |
| --- | --- |
| `LQL101` | Unknown or disallowed scalar function |
| `LQL102` | Unknown column/field in current pipeline stage |
| `LQL103` | Missing or incompatible named `$parameter` binding |
| `LQL104` | Invalid function arity or unknown supplied parameter |
| `LQL122` | Policy limit violation (e.g., `max_parameters`) |

---

## 5. Auditable Known-Failure Policy

Pre-existing compiler defects discovered by the differential harness are tracked in `conformance/v1/dialect-contract.json` under `known_failures`:

- Every entry must reference an existing `case_id` in `conformance/v1/corpus.json` (enforced by offline `tests/golden_plans.rs`).
- Listed known failures are reported as `KNOWN_FAILURE` during differential runs so CI blocks **all new regressions** immediately.
- If a listed known failure begins passing on all engines, the harness emits a `STALE_KNOWN_FAILURE` notice so the entry can be removed in the fix PR.
- No unlisted query may produce a runtime error, column mismatch, or normalized row mismatch.
