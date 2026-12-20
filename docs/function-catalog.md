# LQL Function Catalog Specification

- **Crate version:** `0.5.1`
- **Language version:** `0.1`
- **Source of truth:** `src/functions.rs` (`FUNCTION_CATALOG`), `src/ast.rs` (`AggFunction`), `src/compiler/mod.rs`

All scalar function names are matched case-insensitively during validation and SQL lowering. Every entry in the scalar table below corresponds 1-to-1 with `FUNCTION_CATALOG` in `src/functions.rs`.

## 1. Scalar Functions (`FUNCTION_CATALOG`)

<!-- BEGIN FUNCTION_CATALOG -->
| Function | Arity | Return Type | DuckDB SQL | ClickHouse SQL | PostgreSQL SQL |
| --- | --- | --- | --- | --- | --- |
| `ago` | Exact(1) | `timestamp` | `NOW() - <d>` | `NOW() - <d>` | `NOW() - <d>` |
| `bin` | Exact(2) | `Arg(0)` | `time_bucket(<interval>, <ts>, TIMESTAMP '1970-01-01 00:00:00')` / `(FLOOR((<x>) / (<size>)) * (<size>))` | `fromUnixTimestamp64Milli(toInt64(floor(toUnixTimestamp64Milli(toDateTime64(<ts>, 3, 'UTC')) / <bucket_ms>)) * <bucket_ms>, 'UTC')` / `(FLOOR((<x>) / (<size>)) * (<size>))` | `date_bin(<interval>, <ts>, TIMESTAMP 'epoch')` / `(FLOOR(CAST((<x>) AS DOUBLE PRECISION) / (<size>)) * (<size>))` |
| `now` | Exact(0) | `timestamp` | `NOW()` | `NOW()` | `NOW()` |
| `coalesce` | AtLeast(1) | `CommonFrom(0)` | `COALESCE(a, ...)` | `COALESCE(a, ...)` | `COALESCE(a, ...)` |
| `if` | Exact(3) | `CommonFrom(1)` | `CASE WHEN c THEN t ELSE f END` | `CASE WHEN c THEN t ELSE f END` | `CASE WHEN c THEN t ELSE f END` |
| `isempty` | Exact(1) | `bool` | `(COALESCE(x, '') = '')` | `(COALESCE(x, '') = '')` | `(COALESCE(x, '') = '')` |
| `isnotempty` | Exact(1) | `bool` | `(COALESCE(x, '') != '')` | `(COALESCE(x, '') != '')` | `(COALESCE(x, '') != '')` |
| `strlen` | Exact(1) | `int` | `LENGTH(s)` | `lengthUTF8(s)` | `LENGTH(s)` |
| `tolower` | Exact(1) | `string` | `LOWER(s)` | `LOWER(s)` | `LOWER(s)` |
| `toupper` | Exact(1) | `string` | `UPPER(s)` | `UPPER(s)` | `UPPER(s)` |
| `trim` | Exact(1) | `string` | `TRIM(s)` | `TRIM(s)` | `TRIM(s)` |
| `substring` | Exact(3) | `string` | `SUBSTRING(s, start, len)` | `substringUTF8(s, start, len)` | `SUBSTRING(s, start, len)` |
| `replace` | Exact(3) | `string` | `REPLACE(s, old, new)` | `replaceAll(s, old, new)` | `REPLACE(s, old, new)` |
| `split` | Exact(2) | `array` | `STRING_SPLIT(s, delim)` | `splitByString(delim, s)` | `string_to_array(s, delim)` |
| `array_length` | Exact(1) | `int` | `ARRAY_LENGTH(a)` | `length(a)` | `CARDINALITY(a)` |
| `typeof` | Exact(1) | `string` | `TYPEOF(x)` | `toTypeName(x)` | `pg_typeof(x)` |
| `to_string` | Exact(1) | `string` | `CAST(x AS VARCHAR)` | `toString(x)` | `CAST(x AS TEXT)` |
| `to_int` | Exact(1) | `int` | `CAST(x AS BIGINT)` | `toInt64(x)` | `CAST(x AS BIGINT)` |
| `to_float` | Exact(1) | `float` | `CAST(x AS DOUBLE)` | `toFloat64(x)` | `CAST(x AS DOUBLE PRECISION)` |
| `abs` | Exact(1) | `Arg(0)` | `ABS(x)` | `ABS(x)` | `ABS(x)` |
| `round` | Range(1, 2) | `Arg(0)` | `ROUND(x[, n])` | `ROUND(x[, n])` | `ROUND(x[, n])` |
| `floor` | Exact(1) | `Arg(0)` | `FLOOR(x)` | `FLOOR(x)` | `FLOOR(x)` |
| `ceil` | Exact(1) | `Arg(0)` | `CEIL(x)` | `CEIL(x)` | `CEIL(x)` |
| `log` | Exact(1) | `float` | `LN(x)` | `log(x)` | `LN(x)` |
| `sqrt` | Exact(1) | `float` | `SQRT(x)` | `SQRT(x)` | `SQRT(x)` |
<!-- END FUNCTION_CATALOG -->

### Arity and Return Type Conventions

- `Exact(n)`: Requires exactly `n` arguments.
- `Range(min, max)`: Accepts between `min` and `max` arguments inclusive.
- `AtLeast(n)`: Requires at least `n` arguments.
- `Arg(i)`: Result type is inferred from the 0-based argument at index `i`.
- `CommonFrom(i)`: Result type is the common compatible type across all arguments starting at 0-based index `i`.
- Calling an unlisted function produces diagnostic `LQL101`; passing an invalid argument count produces `LQL104`.

## 2. Aggregate Functions (`summarize`)

Aggregate functions are valid inside `summarize` stages (`src/parser.rs`, `src/ir.rs`, `src/compiler/mod.rs`):

| Aggregate | Aliases | Arguments | Default Output Name | Return Type | DuckDB SQL | ClickHouse SQL | PostgreSQL SQL |
| --- | --- | --- | --- | --- | --- | --- | --- |
| `count` | — | 0 or 1 | `count` | `int` (non-null) | `COUNT(*)` / `COUNT(x)` | `COUNT(*)` / `COUNT(x)` | `COUNT(*)` / `COUNT(x)` |
| `dcount` | `dcountif` | 1 | `dcount_<arg>` | `int` (non-null) | `COUNT(DISTINCT x)` | `COUNT(DISTINCT x)` | `COUNT(DISTINCT x)` |
| `sum` | — | 1 (numeric) | `sum` | `<arg type>` (nullable) | `SUM(x)` | `SUM(x)` | `SUM(x)` |
| `avg` | `average` | 1 (numeric) | `avg` | `float` (`decimal` on PG for `int`/`decimal`) | `AVG(x)` | `AVG(x)` | `AVG(x)` |
| `min` | — | 1 (ordered) | `min` | `<arg type>` (nullable) | `MIN(x)` | `MIN(x)` | `MIN(x)` |
| `max` | — | 1 (ordered) | `max` | `<arg type>` (nullable) | `MAX(x)` | `MAX(x)` | `MAX(x)` |
| `p50` | `median` | 1 (numeric) | `p50_<arg>` | `float` (nullable) | `quantile_cont(x, 0.5)` | `quantile(0.5)(x)` | `percentile_cont(0.5) WITHIN GROUP (ORDER BY x)` |
| `p95` | — | 1 (numeric) | `p95_<arg>` | `float` (nullable) | `quantile_cont(x, 0.95)` | `quantile(0.95)(x)` | `percentile_cont(0.95) WITHIN GROUP (ORDER BY x)` |
| `p99` | — | 1 (numeric) | `p99_<arg>` | `float` (nullable) | `quantile_cont(x, 0.99)` | `quantile(0.99)(x)` | `percentile_cont(0.99) WITHIN GROUP (ORDER BY x)` |
| `percentile` | `quantile` | 2 (numeric `expr, 0..=100`) | `percentile_<p>_<arg>` | `float` (nullable) | `quantile_cont(x, p/100)` | `quantile(p/100)(x)` | `percentile_cont(p/100) WITHIN GROUP (ORDER BY x)` |
| `first` | — | 1 | `first_<arg>` | `<arg type>` (nullable) | `FIRST(x)` | `any_respect_nulls(x)` | `(array_agg(x))[1]` |
| `last` | — | 1 | `last_<arg>` | `<arg type>` (nullable) | `LAST(x)` | `anyLast_respect_nulls(x)` | `(array_agg(x))[array_length(array_agg(x), 1)]` |

## 3. Planned Functions (Not Yet Shipped in `0.5.1`)

- Conditional aggregates `countif` and `sumif`
- `arg_min`, `arg_max`, and histogram aggregates
- Explicit `is_null`, `is_not_null`, `date_part`, `rate`, `delta`, and window functions (`row_number`, `rank`, `lag`, `lead`)
