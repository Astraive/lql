# LQL Benchmarks and Three-Engine Equivalence Harness

This directory and the isolated [`../harness`](../harness) crate provide:

1. **Compile benchmarks (`benches/lql_bench.rs`)** — Criterion latency benchmarks and exact heap allocation metrics (allocation count and bytes allocated) for lexing, parsing, and compiling LQL queries to `Target::DuckDB`, `Target::ClickHouse`, and `Target::PostgreSQL`.
2. **Three-engine semantic equivalence suite (`harness/tests/equivalence.rs`)** — Loads an identical deterministic wide-event dataset matching `schemas/loza-v1.json` into embedded DuckDB, live ClickHouse, and live PostgreSQL, executes parameterized `CompiledQuery` plans with bound values, and verifies normalized result parity across all three targets.
3. **Wide-event SQL execution benchmark runner (`harness/src/bin/exec_bench.rs`)** — Measures query execution latency (min/p50/p95/max/mean), engine memory usage, and `EXPLAIN` query plans across DuckDB, ClickHouse, and PostgreSQL, emitting structured JSON for regression comparisons.

Heavy database drivers are isolated in `harness/Cargo.toml` so default `cargo test` and `wasm-pack build` in the core `lql` crate stay fast and free of native database dependencies.

## 1. Compile Benchmarks & Heap Allocations

Run the smoke check (verifies all positive queries compile with zero `LQL1002` errors across DuckDB, ClickHouse, and PostgreSQL, and prints heap allocation metrics):

```bash
cargo bench --bench lql_bench -- --test
```

Run the full Criterion timing suite and optionally write heap allocation metrics to JSON:

```bash
LQL_BENCH_ALLOC_OUT=/tmp/lql-compile-allocs.json cargo bench --bench lql_bench
```

## 2. Starting PostgreSQL and ClickHouse Locally

The equivalence suite and execution benchmark connect to PostgreSQL and ClickHouse via Docker containers (DuckDB runs embedded in-process):

```bash
docker run -d --name lql-test-pg \
  -e POSTGRES_USER=lql -e POSTGRES_PASSWORD=lql -e POSTGRES_DB=lql \
  -p 5432:5432 postgres:16-alpine

docker run -d --name lql-test-ch \
  -e CLICKHOUSE_DB=default -e CLICKHOUSE_USER=default \
  -e CLICKHOUSE_DEFAULT_ACCESS_MANAGEMENT=1 -e CLICKHOUSE_PASSWORD= \
  -p 8123:8123 clickhouse/clickhouse-server:24.8-alpine
```

Optional environment variables override the default endpoints:

- `LQL_TEST_POSTGRES_URL` (default: `postgres://lql:lql@127.0.0.1:5432/lql`)
- `LQL_TEST_CLICKHOUSE_URL` (default: `http://127.0.0.1:8123`)

Use dedicated test services, not production endpoints. The harness only seeds
session-local tables. PostgreSQL requires permission for temporary tables and
keeps its fixture in one transaction. ClickHouse requires temporary MergeTree
support and permission; every reseed uses a fresh HTTP session, which expires
after 120 seconds of inactivity. A missing fixture or session fails instead of
using a persistent table with the same name.

## 3. Running Three-Engine Semantic Equivalence Tests

With bundled DuckDB (zero system library setup; first build compiles DuckDB C++ sources):

```bash
cargo test --manifest-path harness/Cargo.toml -- --nocapture
```

For fast local builds (matching CI), link against the prebuilt `libduckdb` v1.2.2 shared library:

```bash
mkdir -p /tmp/duckdb
curl -fsSL https://github.com/duckdb/duckdb/releases/download/v1.2.2/libduckdb-linux-amd64.zip -o /tmp/duckdb/libduckdb.zip
unzip -o /tmp/duckdb/libduckdb.zip -d /tmp/duckdb

DUCKDB_LIB_DIR=/tmp/duckdb DUCKDB_INCLUDE_DIR=/tmp/duckdb LD_LIBRARY_PATH=/tmp/duckdb \
  cargo test --manifest-path harness/Cargo.toml --no-default-features -- --nocapture
```

## 4. Running Wide-Event Execution Benchmarks

Run against 100,000 deterministic wide-event rows across all three engines and write structured JSON:

```bash
cargo run --manifest-path harness/Cargo.toml --release --bin exec-bench -- \
  --rows 100000 --warmup 1 --iterations 5 --output /tmp/exec-bench-100k.json
```

Or with prebuilt `libduckdb`:

```bash
DUCKDB_LIB_DIR=/tmp/duckdb DUCKDB_INCLUDE_DIR=/tmp/duckdb LD_LIBRARY_PATH=/tmp/duckdb \
  cargo run --manifest-path harness/Cargo.toml --no-default-features --release --bin exec-bench -- \
  --rows 100000 --warmup 1 --iterations 5 --output /tmp/exec-bench-100k.json
```

Use `--rows 2000 --iterations 2` for a quick smoke run, or `--targets duckdb,postgresql` to benchmark a subset of engines. Each JSON report records `schema_revision` (from `schemas/loza-v1.json`), `dataset_rows`, `seed`, `engine_version`, `query_plan`, latency percentiles, and peak/mean memory usage in bytes per query and target.
