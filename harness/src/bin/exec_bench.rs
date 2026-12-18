use chrono::Utc;
use clap::Parser;
use lql::Target;
use lql_harness::dataset::{generate_wide_events, loza_v1_schema_revision, SchemaRevision};
use lql_harness::engines::clickhouse::ClickHouseEngine;
use lql_harness::engines::duckdb::DuckDbEngine;
use lql_harness::engines::postgres::PostgresEngine;
use lql_harness::engines::Engine;
use serde::Serialize;
use std::path::PathBuf;

#[derive(Parser, Debug)]
#[command(
    name = "exec-bench",
    about = "Wide-event SQL execution benchmark runner for DuckDB, ClickHouse, and PostgreSQL"
)]
struct Cli {
    /// Number of deterministic wide-event rows to seed into each engine
    #[arg(long, default_value_t = 100_000)]
    rows: usize,

    /// Deterministic PRNG seed
    #[arg(long, default_value_t = 0x4C51_4C5F_4245_4E43)]
    seed: u64,

    /// Warmup iterations per query before timing
    #[arg(long, default_value_t = 1)]
    warmup: usize,

    /// Timed iterations per query
    #[arg(long, default_value_t = 5)]
    iterations: usize,

    /// Comma-separated targets to benchmark (duckdb,clickhouse,postgresql)
    #[arg(long, default_value = "duckdb,clickhouse,postgresql")]
    targets: String,

    /// Output JSON file path (writes to stdout if omitted)
    #[arg(long)]
    output: Option<PathBuf>,
}

struct BenchQuery {
    name: &'static str,
    category: &'static str,
    lql: &'static str,
}

const BENCH_QUERIES: &[BenchQuery] = &[
    BenchQuery {
        name: "point_filter",
        category: "point_filter",
        lql: r#"from events | where event_id = "evt_00000042" | project event_id, service, level, duration_ms"#,
    },
    BenchQuery {
        name: "multi_predicate_filter",
        category: "multi_predicate_filter",
        lql: r#"from events | where (level = "error" or level = "fatal") and duration_ms > 500 and deployment.region = "us-east-1" | project event_id, service, level, duration_ms, status_code | sort duration_ms desc | limit 100"#,
    },
    BenchQuery {
        name: "aggregation_grouped",
        category: "aggregation",
        lql: r#"from events | where duration_ms != null | summarize total = count(), avg_dur = avg(duration_ms), max_dur = max(duration_ms), uniq_events = dcount(event) by service, level | sort total desc"#,
    },
    BenchQuery {
        name: "percentiles_by_service",
        category: "percentiles",
        lql: r#"from events | where duration_ms != null | summarize p50_d = p50(duration_ms), p95_d = p95(duration_ms), p99_d = p99(duration_ms) by service | sort p99_d desc"#,
    },
    BenchQuery {
        name: "timeseries_5m",
        category: "timeseries",
        lql: r#"from events | where level = "error" | timeseries 5m | sort timestamp asc"#,
    },
    BenchQuery {
        name: "project_extend_pipeline",
        category: "project_extend",
        lql: r#"from events | where status_code >= 400 | project event_id, service, level, duration_ms, status_code, message | extend is_slow = (duration_ms > 3000) | where is_slow | sort duration_ms desc | limit 50"#,
    },
];

#[derive(Serialize)]
struct LatencyStats {
    min_ms: f64,
    p50_ms: f64,
    p95_ms: f64,
    max_ms: f64,
    mean_ms: f64,
}

#[derive(Serialize)]
struct TargetMetadata {
    target: String,
    engine_version: String,
    load_time_ms: f64,
}

#[derive(Serialize)]
struct QueryBenchResult {
    query_name: String,
    category: String,
    target: String,
    lql: String,
    sql: String,
    param_count: usize,
    row_count: usize,
    warmup_iterations: usize,
    iterations: usize,
    latency: LatencyStats,
    memory_bytes_peak: u64,
    memory_bytes_mean: u64,
    query_plan: String,
}

#[derive(Serialize)]
struct BenchReport {
    generated_at: String,
    schema_revision: SchemaRevision,
    dataset_rows: usize,
    seed: u64,
    targets: Vec<TargetMetadata>,
    results: Vec<QueryBenchResult>,
}

fn summarize_latency(samples_ms: &[f64]) -> LatencyStats {
    let mut sorted = samples_ms.to_vec();
    sorted.sort_by(f64::total_cmp);
    let n = sorted.len();
    let min_ms = sorted.first().copied().unwrap_or(0.0);
    let max_ms = sorted.last().copied().unwrap_or(0.0);
    let mean_ms = if n == 0 {
        0.0
    } else {
        sorted.iter().sum::<f64>() / (n as f64)
    };
    let p50_ms = if n == 0 { 0.0 } else { sorted[n / 2] };
    let p95_idx = ((n as f64) * 0.95).ceil() as usize;
    let p95_ms = if n == 0 {
        0.0
    } else {
        sorted[p95_idx.saturating_sub(1).min(n - 1)]
    };
    LatencyStats {
        min_ms,
        p50_ms,
        p95_ms,
        max_ms,
        mean_ms,
    }
}

fn run_for_engine(
    engine: &mut dyn Engine,
    events: &[lql_harness::dataset::WideEvent],
    warmup: usize,
    iterations: usize,
) -> Result<(TargetMetadata, Vec<QueryBenchResult>), String> {
    let target = engine.target();
    let version = engine.version()?;
    let load_start = std::time::Instant::now();
    engine.reset_and_load(events)?;
    let load_time_ms = load_start.elapsed().as_secs_f64() * 1000.0;

    eprintln!(
        "[{}] v{} loaded {} rows in {:.1} ms",
        target.canonical_name(),
        version,
        events.len(),
        load_time_ms
    );

    let mut results = Vec::with_capacity(BENCH_QUERIES.len());
    for q in BENCH_QUERIES {
        let plan = lql::render_query(q.lql, target)
            .map_err(|e| format!("compile '{}' for {:?}: {e}", q.name, target))?;

        let query_plan = engine
            .explain(&plan)
            .unwrap_or_else(|e| format!("EXPLAIN unavailable: {e}"));

        for _ in 0..warmup {
            let _ = engine.execute_measured(&plan)?;
        }

        let mut latencies_ms = Vec::with_capacity(iterations);
        let mut mems = Vec::with_capacity(iterations);
        let mut last_rows = 0usize;

        for _ in 0..iterations {
            let m = engine.execute_measured(&plan)?;
            latencies_ms.push(m.elapsed.as_secs_f64() * 1000.0);
            mems.push(m.memory_bytes);
            last_rows = m.row_count;
        }

        let latency = summarize_latency(&latencies_ms);
        let memory_bytes_peak = mems.iter().copied().max().unwrap_or(0);
        let memory_bytes_mean = if mems.is_empty() {
            0
        } else {
            mems.iter().sum::<u64>() / (mems.len() as u64)
        };

        eprintln!(
            "  {:<26} p50={:>8.2} ms  p95={:>8.2} ms  peak_mem={:>10} B  rows={}",
            q.name, latency.p50_ms, latency.p95_ms, memory_bytes_peak, last_rows
        );

        results.push(QueryBenchResult {
            query_name: q.name.to_string(),
            category: q.category.to_string(),
            target: target.canonical_name().to_string(),
            lql: q.lql.to_string(),
            sql: plan.sql,
            param_count: plan.parameters.len(),
            row_count: last_rows,
            warmup_iterations: warmup,
            iterations,
            latency,
            memory_bytes_peak,
            memory_bytes_mean,
            query_plan,
        });
    }

    Ok((
        TargetMetadata {
            target: target.canonical_name().to_string(),
            engine_version: version,
            load_time_ms,
        },
        results,
    ))
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();
    let requested: Vec<Target> = cli
        .targets
        .split(',')
        .map(|s| match s.trim().to_ascii_lowercase().as_str() {
            "duckdb" => Ok(Target::DuckDB),
            "clickhouse" => Ok(Target::ClickHouse),
            "postgresql" | "postgres" => Ok(Target::PostgreSQL),
            other => Err(format!("unknown target '{other}'")),
        })
        .collect::<Result<_, _>>()?;

    eprintln!(
        "Generating {} deterministic wide-event rows (seed=0x{:x})...",
        cli.rows, cli.seed
    );
    let events = generate_wide_events(cli.rows, cli.seed);

    let mut targets = Vec::new();
    let mut results = Vec::new();

    for target in requested {
        let mut engine: Box<dyn Engine> = match target {
            Target::DuckDB => Box::new(DuckDbEngine::open_in_memory()?),
            Target::ClickHouse => Box::new(ClickHouseEngine::from_env()?),
            Target::PostgreSQL => Box::new(PostgresEngine::from_env()?),
        };
        let (meta, target_results) =
            run_for_engine(engine.as_mut(), &events, cli.warmup, cli.iterations)?;
        targets.push(meta);
        results.extend(target_results);
    }

    let report = BenchReport {
        generated_at: Utc::now().to_rfc3339(),
        schema_revision: loza_v1_schema_revision(),
        dataset_rows: cli.rows,
        seed: cli.seed,
        targets,
        results,
    };

    let json = serde_json::to_string_pretty(&report)?;
    if let Some(path) = cli.output {
        std::fs::write(&path, &json)?;
        eprintln!("Wrote execution benchmark report to {}", path.display());
    } else {
        println!("{json}");
    }
    Ok(())
}
