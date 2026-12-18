use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use criterion::{black_box, criterion_group, criterion_main, Criterion};

use lql::compiler::Target;
use lql::lexer::Lexer;
use lql::parser::Parser;
use lql::schema::Schema;
use lql::{compile_to_clickhouse, compile_to_duckdb, compile_to_postgres, parse, render_query};

// ── Heap allocation tracker ──────────────────────────────────────────────────

struct CountingAllocator;

static TRACKING: AtomicBool = AtomicBool::new(false);
static ALLOC_COUNT: AtomicUsize = AtomicUsize::new(0);
static ALLOC_BYTES: AtomicUsize = AtomicUsize::new(0);
static DEALLOC_COUNT: AtomicUsize = AtomicUsize::new(0);
static DEALLOC_BYTES: AtomicUsize = AtomicUsize::new(0);

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if TRACKING.load(Ordering::Relaxed) {
            ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
            ALLOC_BYTES.fetch_add(layout.size(), Ordering::Relaxed);
        }
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        if TRACKING.load(Ordering::Relaxed) {
            DEALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
            DEALLOC_BYTES.fetch_add(layout.size(), Ordering::Relaxed);
        }
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if TRACKING.load(Ordering::Relaxed) {
            ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
            ALLOC_BYTES.fetch_add(new_size, Ordering::Relaxed);
            DEALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
            DEALLOC_BYTES.fetch_add(layout.size(), Ordering::Relaxed);
        }
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[derive(Debug, Clone, Copy)]
struct AllocStats {
    allocations: usize,
    bytes_allocated: usize,
    deallocations: usize,
    bytes_deallocated: usize,
}

fn measure_allocations<F, R>(f: F) -> (R, AllocStats)
where
    F: FnOnce() -> R,
{
    ALLOC_COUNT.store(0, Ordering::SeqCst);
    ALLOC_BYTES.store(0, Ordering::SeqCst);
    DEALLOC_COUNT.store(0, Ordering::SeqCst);
    DEALLOC_BYTES.store(0, Ordering::SeqCst);
    TRACKING.store(true, Ordering::SeqCst);
    let result = f();
    TRACKING.store(false, Ordering::SeqCst);
    let stats = AllocStats {
        allocations: ALLOC_COUNT.load(Ordering::SeqCst),
        bytes_allocated: ALLOC_BYTES.load(Ordering::SeqCst),
        deallocations: DEALLOC_COUNT.load(Ordering::SeqCst),
        bytes_deallocated: DEALLOC_BYTES.load(Ordering::SeqCst),
    };
    (result, stats)
}

// ── Query samples ────────────────────────────────────────────────────────────

const SIMPLE_QUERY: &str = r#"from events | where level = "error" | limit 10"#;

const MEDIUM_QUERY: &str = r#"from events
    | where level = "error" and service = "checkout"
    | summarize count(), avg(duration_ms), p95(duration_ms) by service
    | sort count desc
    | limit 20"#;

const COMPLEX_QUERY: &str = r#"from events
    | where (level = "error" or level = "fatal") and service != "gateway"
    | where duration_ms > 1000 and status_code >= 500
    | extend is_slow = (duration_ms > 5000)
    | summarize cnt = count(), avg_dur = avg(duration_ms), p99_dur = p99(duration_ms), distinct_services = dcount(service) by event
    | where cnt > 10
    | sort p99_dur desc
    | limit 50"#;

const LARGE_QUERY: &str = r#"from events
    | where level = "error" or level = "fatal" or level = "warn"
    | where service = "payments-svc" or service = "checkout" or service = "billing-svc" or service = "inventory-svc"
    | where duration_ms > 500 and duration_ms < 30000
    | where status_code >= 400
    | where environment = "production"
    | where deployment.region = "us-east-1" or deployment.region = "eu-west-1"
    | extend error_bucket = (duration_ms / 1000)
    | extend is_critical = (level = "fatal" and status_code >= 500)
    | summarize total = count(), errors = count(), avg_latency = avg(duration_ms), p50_latency = p50(duration_ms), p95_latency = p95(duration_ms), p99_latency = p99(duration_ms), max_latency = max(duration_ms), min_latency = min(duration_ms), unique_hosts = dcount(http.host), unique_services = dcount(service) by event
    | extend error_rate = (errors * 100.0 / total)
    | where total > 100
    | sort p99_latency desc
    | project event, total, errors, error_rate, avg_latency, p50_latency, p95_latency, p99_latency, max_latency, unique_hosts
    | limit 100"#;

const TIMESERIES_QUERY: &str = r#"from events
    | where level = "error" and service = "api-gateway"
    | timeseries 5m"#;

const PROJECT_EXTEND_QUERY: &str = r#"from events
    | where service = "checkout"
    | project service, level, duration_ms, status_code, message
    | extend is_error = (level = "error")
    | extend is_slow = (duration_ms > 3000)
    | where is_error or is_slow
    | sort duration_ms desc
    | limit 50"#;

const FUNCTION_HEAVY_QUERY: &str = r#"from events
    | where tolower(service) = "payments" and strlen(message) > 10
    | where not isempty(error.message)
    | extend upper_svc = toupper(service)
    | extend rounded = round(duration_ms, 2)
    | extend abs_val = abs(duration_ms - 1000)
    | summarize count(), avg(duration_ms) by service
    | sort count desc
    | limit 20"#;

const POSITIVE_QUERIES: &[(&str, &str)] = &[
    ("simple", SIMPLE_QUERY),
    ("medium", MEDIUM_QUERY),
    ("complex", COMPLEX_QUERY),
    ("large", LARGE_QUERY),
    ("timeseries", TIMESERIES_QUERY),
    ("project_extend", PROJECT_EXTEND_QUERY),
    ("function_heavy", FUNCTION_HEAVY_QUERY),
];

const INVALID_QUERY: &str = r#"from events | where @#$%"#;

const SYNTAX_ERROR_QUERY: &str = r#"from events | where level = "#;

fn assert_compiles_all_targets(name: &str, query: &str) {
    for target in Target::ALL {
        render_query(query, target).unwrap_or_else(|err| {
            panic!(
                "positive benchmark query '{name}' failed to compile for {}: {err}",
                target.canonical_name()
            )
        });
    }
    compile_to_duckdb(query)
        .unwrap_or_else(|err| panic!("'{name}' compile_to_duckdb failed: {err}"));
    compile_to_clickhouse(query)
        .unwrap_or_else(|err| panic!("'{name}' compile_to_clickhouse failed: {err}"));
    compile_to_postgres(query)
        .unwrap_or_else(|err| panic!("'{name}' compile_to_postgres failed: {err}"));
}

// ── LQL benchmarks ───────────────────────────────────────────────────────────

fn bench_allocations_report(_c: &mut Criterion) {
    let mut records = Vec::new();
    eprintln!("\n=== LQL Compile Heap Allocation Metrics (render_query) ===");
    eprintln!(
        "{:<16} {:<12} {:>10} {:>14} {:>10} {:>14}",
        "query", "target", "allocs", "alloc_bytes", "deallocs", "dealloc_bytes"
    );
    for &(name, query) in POSITIVE_QUERIES {
        assert_compiles_all_targets(name, query);
        for target in Target::ALL {
            let (compiled, stats) = measure_allocations(|| render_query(black_box(query), target));
            let plan = compiled.unwrap_or_else(|err| {
                panic!(
                    "allocation benchmark '{name}' failed for {}: {err}",
                    target.canonical_name()
                )
            });
            assert!(!plan.sql.is_empty());
            eprintln!(
                "{:<16} {:<12} {:>10} {:>14} {:>10} {:>14}",
                name,
                target.canonical_name(),
                stats.allocations,
                stats.bytes_allocated,
                stats.deallocations,
                stats.bytes_deallocated
            );
            records.push(serde_json::json!({
                "query": name,
                "target": target.canonical_name(),
                "allocations": stats.allocations,
                "bytes_allocated": stats.bytes_allocated,
                "deallocations": stats.deallocations,
                "bytes_deallocated": stats.bytes_deallocated,
                "sql_bytes": plan.sql.len(),
                "param_count": plan.parameters.len(),
            }));
        }
    }
    if let Ok(path) = std::env::var("LQL_BENCH_ALLOC_OUT") {
        let payload = serde_json::to_string_pretty(&serde_json::json!({
            "compile_allocations": records
        }))
        .expect("serialize allocation metrics");
        std::fs::write(&path, payload)
            .unwrap_or_else(|err| panic!("failed to write allocation metrics to {path}: {err}"));
    }
}

fn bench_lexer(c: &mut Criterion) {
    for (name, query) in [
        ("lexer_simple", SIMPLE_QUERY),
        ("lexer_complex", COMPLEX_QUERY),
        ("lexer_large", LARGE_QUERY),
    ] {
        assert!(
            Lexer::new(query).tokenize().is_ok(),
            "{name} must tokenize cleanly"
        );
        c.bench_function(name, |b| {
            b.iter(|| {
                let tokens = Lexer::new(black_box(query)).tokenize().unwrap();
                black_box(tokens);
            })
        });
    }
}

fn bench_parser(c: &mut Criterion) {
    for (name, query) in [
        ("parser_simple", SIMPLE_QUERY),
        ("parser_complex", COMPLEX_QUERY),
        ("parser_large", LARGE_QUERY),
    ] {
        let tokens = Lexer::new(query).tokenize().unwrap();
        assert!(
            Parser::new(tokens.clone()).parse().is_ok(),
            "{name} must parse cleanly"
        );
        c.bench_function(name, |b| {
            b.iter(|| {
                let mut parser = Parser::new(black_box(tokens.clone()));
                let pipeline = parser.parse().unwrap();
                black_box(pipeline);
            })
        });
    }
}

fn bench_ast_build(c: &mut Criterion) {
    for &(label, query) in POSITIVE_QUERIES {
        assert!(parse(query).is_ok(), "ast_build_{label} must parse cleanly");
        c.bench_function(&format!("ast_build_{label}"), |b| {
            b.iter(|| {
                let pipeline = parse(black_box(query)).unwrap();
                black_box(pipeline);
            })
        });
    }
}

fn bench_sql_compilation(c: &mut Criterion) {
    // DuckDB end-to-end compilation across all positive queries
    for &(label, query) in POSITIVE_QUERIES {
        assert_compiles_all_targets(label, query);
        c.bench_function(&format!("compile_duckdb_{label}"), |b| {
            b.iter(|| {
                let plan = render_query(black_box(query), Target::DuckDB).unwrap();
                black_box(plan);
            })
        });
    }

    // ClickHouse end-to-end compilation
    for &(label, query) in &[
        ("simple", SIMPLE_QUERY),
        ("complex", COMPLEX_QUERY),
        ("large", LARGE_QUERY),
        ("function_heavy", FUNCTION_HEAVY_QUERY),
    ] {
        c.bench_function(&format!("compile_clickhouse_{label}"), |b| {
            b.iter(|| {
                let plan = render_query(black_box(query), Target::ClickHouse).unwrap();
                black_box(plan);
            })
        });
    }

    // PostgreSQL end-to-end compilation
    for &(label, query) in &[
        ("simple", SIMPLE_QUERY),
        ("complex", COMPLEX_QUERY),
        ("large", LARGE_QUERY),
        ("function_heavy", FUNCTION_HEAVY_QUERY),
    ] {
        c.bench_function(&format!("compile_postgresql_{label}"), |b| {
            b.iter(|| {
                let plan = render_query(black_box(query), Target::PostgreSQL).unwrap();
                black_box(plan);
            })
        });
    }

    // Compile-only (pre-parsed AST) across all three targets
    let pipeline = parse(COMPLEX_QUERY).unwrap();
    for target in Target::ALL {
        let schema = Schema::default_for(target);
        assert!(
            lql::compiler::compile(&pipeline, target, &schema).is_ok(),
            "compile_only_{} must succeed",
            target.canonical_name()
        );
        c.bench_function(&format!("compile_only_{}", target.canonical_name()), |b| {
            b.iter(|| {
                let sql = lql::compiler::compile(black_box(&pipeline), target, black_box(&schema))
                    .unwrap();
                black_box(sql);
            })
        });
    }
}

fn bench_invalid_query(c: &mut Criterion) {
    assert!(Lexer::new(INVALID_QUERY).tokenize().is_err());
    c.bench_function("lexer_invalid_chars", |b| {
        b.iter(|| {
            let tokens = Lexer::new(black_box(INVALID_QUERY)).tokenize();
            let _ = black_box(tokens);
        })
    });

    c.bench_function("parser_syntax_error", |b| {
        b.iter(|| {
            if let Ok(tokens) = Lexer::new(black_box(SYNTAX_ERROR_QUERY)).tokenize() {
                let mut parser = Parser::new(tokens);
                let result = parser.parse();
                let _ = black_box(result);
            }
        })
    });

    assert!(compile_to_duckdb(INVALID_QUERY).is_err());
    c.bench_function("compile_invalid_query", |b| {
        b.iter(|| {
            let result = compile_to_duckdb(black_box(INVALID_QUERY));
            let _ = black_box(result);
        })
    });
}

fn bench_large_query(c: &mut Criterion) {
    // Construct a very large query with fields from the canonical compile schema.
    let fields = [
        "event_id",
        "service",
        "level",
        "environment",
        "request_id",
        "trace_id",
        "message",
        "outcome",
    ];
    let mut large_where = String::from("from events");
    for i in 0..50 {
        large_where.push_str(&format!(
            r#" | where {} = "value_{}""#,
            fields[i % fields.len()],
            i
        ));
    }
    large_where.push_str(" | summarize count() by service | sort count desc | limit 100");

    assert_compiles_all_targets("50_where_clauses", &large_where);

    c.bench_function("lexer_50_where_clauses", |b| {
        b.iter(|| {
            let tokens = Lexer::new(black_box(&large_where)).tokenize().unwrap();
            black_box(tokens);
        })
    });

    c.bench_function("parse_50_where_clauses", |b| {
        let tokens = Lexer::new(&large_where).tokenize().unwrap();
        b.iter(|| {
            let mut parser = Parser::new(black_box(tokens.clone()));
            let pipeline = parser.parse().unwrap();
            black_box(pipeline);
        })
    });

    for target in Target::ALL {
        c.bench_function(
            &format!("compile_50_where_clauses_{}", target.canonical_name()),
            |b| {
                b.iter(|| {
                    let plan = render_query(black_box(&large_where), target).unwrap();
                    black_box(plan);
                })
            },
        );
    }

    // Large summarize with many aggregation functions
    let large_summarize = r#"from events
        | summarize count(), sum(duration_ms), avg(duration_ms), min(duration_ms), max(duration_ms), p50(duration_ms) as p50_duration_ms, p95(duration_ms) as p95_duration_ms, p99(duration_ms) as p99_duration_ms, dcount(service) as distinct_services, dcount(event_id) as distinct_event_ids, dcount(trace_id) as distinct_trace_ids, first(level) as first_level, last(level) as last_level by event_id, environment, service
        | sort count desc
        | limit 200"#;

    assert_compiles_all_targets("many_aggregations", large_summarize);

    for target in Target::ALL {
        c.bench_function(
            &format!("compile_many_aggregations_{}", target.canonical_name()),
            |b| {
                b.iter(|| {
                    let plan = render_query(black_box(large_summarize), target).unwrap();
                    black_box(plan);
                })
            },
        );
    }
}

criterion_group!(
    benches,
    bench_allocations_report,
    bench_lexer,
    bench_parser,
    bench_ast_build,
    bench_sql_compilation,
    bench_invalid_query,
    bench_large_query,
);
criterion_main!(benches);
