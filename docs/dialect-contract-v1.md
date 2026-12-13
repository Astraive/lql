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

All LQL literals and bound `$name` parameters are emitted as ordered bind parameters in `CompiledQuery.parameters` rather than string-interpolated SQL:

| Target | Placeholder Syntax | Native Binding Mechanism |
| --- | --- | --- |
| DuckDB | `?` (positional) | Prepared statement positional parameters |
| ClickHouse | `{p0:Type}`, `{p1:Type}`, ... | HTTP `param_pN` query parameters (TabSeparated encoding) |
| PostgreSQL | `$1`, `$2`, ... (1-based) | Extended query protocol typed bind parameters |

---

## 2.1 UTC Unix-Epoch Bucketing, Numeric `bin()`, and ISO-8601 Coercion

All temporal bucketing (`timeseries` and timestamp `bin(ts, duration)`) is aligned to the **UTC Unix epoch** (`1970-01-01T00:00:00Z`) across all three engines:

- **DuckDB:** `time_bucket(<interval>, <ts>, TIMESTAMP '1970-01-01 00:00:00')`
- **ClickHouse:** `fromUnixTimestamp64Milli(toInt64(floor(toUnixTimestamp64Milli(toDateTime64(<ts>, 3, 'UTC')) / <bucket_ms>)) * <bucket_ms>, 'UTC')`
- **PostgreSQL:** `date_bin(<interval>, <ts>, TIMESTAMP 'epoch')`

Additional cross-engine guarantees:
- **Week normalization:** `1w` (and `Nw`) is normalized to `7 * N` days aligned to UTC Unix epoch, returning a UTC timestamp type on all engines (preventing ClickHouse `Date` return-type mismatches).
- **Numeric `bin(x, size)`:** Overloaded for `(Numeric, Numeric) -> Numeric` and lowered to portable floor-bucket arithmetic (`FLOOR(x / size) * size`, with `DOUBLE PRECISION` division on PostgreSQL for negative-value parity). Non-positive bucket sizes and invalid argument types fail at compile time with `LQL103`.
- **ISO-8601 literal coercion:** String literals compared against `ValueType::Timestamp` operands in binary comparisons, `BETWEEN`, and `IN` lists are validated and normalized to UTC RFC 3339 at compile time (failing with `LQL103` on malformed dates) and bound as UTC timestamps (`CAST(? AS TIMESTAMP)` on DuckDB, `parseDateTime64BestEffort({pN:String}, 3, 'UTC')` on ClickHouse, and `(CAST($N AS TIMESTAMPTZ) AT TIME ZONE 'UTC')` on PostgreSQL).

---

## 3. Intentional Cross-Engine Dialect Differences

Every intentional difference below is declared in `conformance/v1/dialect-contract.json` under `dialect_differences` and automatically validated by `lql-diff-harness`.

### 3.1 `typeof_labels` — `typeof(expr)` Type Names

- **Rendering:**
  - DuckDB: `CASE` mapping over `LOWER(TYPEOF(expr))`
  - ClickHouse: `CASE` mapping over `lower(replaceRegexpOne(replaceRegexpOne(toTypeName(expr), '^LowCardinality\\((.*)\\)$', '\\1'), '^Nullable\\((.*)\\)$', '\\1'))`
  - PostgreSQL: `CASE` mapping over `LOWER(CAST(pg_typeof(expr) AS TEXT))`
- **Behavior:** Standard LQL types are normalized across all three engines to canonical LQL type names (`string`, `int`, `float`, `decimal`, `bool`, `timestamp`, `duration`, `array`, `json`, `object`, `unknown`), falling back to the lowercase engine-native type name for unmapped types.
- **Harness Rule:** `per_engine_expected` — asserts canonical normalized type strings (`string`, `int`) across all three engines.

### 3.2 `integer_division` — `/` on Integer Operands

- **Rendering:** `left / right` on DuckDB and ClickHouse; `CAST(left AS DOUBLE PRECISION) / right` on PostgreSQL.
- **Behavior:**
  - DuckDB: floating-point division (`250 / 100` -> `2.5`)
  - ClickHouse: floating-point division (`250 / 100` -> `2.5`)
  - PostgreSQL: floating-point division (`250 / 100` -> `2.5`)
- **Harness Rule:** `per_engine_expected` — asserts `2.5` on DuckDB, ClickHouse, and PostgreSQL.

### 3.3 `null_sort_order` — Default `NULL` Placement in `sort`

- **Rendering:** `ORDER BY expr ASC|DESC` without explicit `NULLS FIRST`/`NULLS LAST`.
- **Behavior:** Engine defaults for `NULL` ordering can vary by dialect and configuration (`NULLS LAST` vs `NULLS FIRST`).
- **Harness Rule:** `unordered_rows_when_nullable_sort` — verifies identical row multiset when sorting nullable columns without an explicit non-null filter.

### 3.4 `clickhouse_json_extract_null_as_empty` — Missing or JSON `null` Raw Fields

- **Rendering:**
  - DuckDB: `json_extract_string("raw", '$.field')` -> returns SQL `NULL`
  - PostgreSQL: `("raw"::jsonb ->> 'field')` -> returns SQL `NULL`
  - ClickHouse: ``JSONExtractString(`raw`, 'field')`` -> returns empty string `''` (non-nullable `String`)
- **Portable Guidance:** Use `isempty(field)` / `isnotempty(field)` for portable empty-or-null checks on raw JSON string fields.
- **Harness Rule:** `per_engine_expected` — asserts `NULL` on DuckDB/PostgreSQL and `""` on ClickHouse for JSON `null` raw fields.

### 3.5 Numeric Result Types (`avg`, `sum`, `count`, `percentile`)

- **Behavior:** PostgreSQL returns `NUMERIC` for `AVG(bigint)` and `SUM(bigint)`, whereas DuckDB and ClickHouse return `DOUBLE`/`Float64` or `Int64`/`UInt64`.
- **Harness Normalization:** Numeric values are compared semantically within each case's declared `float_tolerance` (default `1e-6`), while compiled `CompiledQuery.output_schema` types are locked per target in `conformance/v1/golden_plans.json`.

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
