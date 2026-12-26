mod corpus;
mod engines;
mod normalize;

use clap::Parser;
use corpus::{ConformanceCase, Corpus, DialectContract, Expectation, OrderingRule};
use engines::clickhouse::ClickHouseDriver;
use engines::duckdb::DuckDbDriver;
use engines::postgres::PostgresDriver;
use engines::EngineDriver;
use lql::{
    render_query_with_compile_options, render_query_with_options, CompiledQuery, OptimizationLevel,
    QueryPolicy, Target,
};
use normalize::{compare_tables, format_rows, NormValue, QueryResult};
use serde::Serialize;
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::ExitCode;

#[derive(Parser, Debug)]
#[command(
    name = "lql-diff-harness",
    about = "Isolated 3-engine differential conformance harness for LQL"
)]
struct Cli {
    /// Path to versioned conformance corpus JSON
    #[arg(long, default_value = "conformance/v1/corpus.json")]
    corpus: PathBuf,

    /// Path to versioned dialect contract JSON
    #[arg(long, default_value = "conformance/v1/dialect-contract.json")]
    contract: PathBuf,

    /// Comma-separated list of engines to run (duckdb,clickhouse,postgresql)
    #[arg(
        long,
        env = "LQL_DIFF_ENGINES",
        default_value = "duckdb,clickhouse,postgresql"
    )]
    engines: String,

    /// PostgreSQL connection URL
    #[arg(
        long,
        env = "PG_URL",
        default_value = "postgres://lql:lql@127.0.0.1:5432/lql"
    )]
    pg_url: String,

    /// ClickHouse HTTP URL
    #[arg(long, env = "CLICKHOUSE_URL", default_value = "http://127.0.0.1:8123")]
    clickhouse_url: String,

    /// Optional substring filter on case id or category
    #[arg(long)]
    filter: Option<String>,

    /// Optional path to write JSON execution summary report
    #[arg(long)]
    json_report: Option<PathBuf>,
}

#[derive(Debug, Serialize)]
struct CaseReport {
    case_id: String,
    category: String,
    status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    dialect_rule: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    known_failure_reason: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    failures: Vec<String>,
}

#[derive(Debug, Serialize)]
struct RunReport {
    corpus_version: String,
    contract_version: String,
    engines: Vec<String>,
    total_cases: usize,
    passed: usize,
    dialect_exceptions_verified: usize,
    known_failures: usize,
    stale_known_failures: usize,
    unexpected_failures: usize,
    cases: Vec<CaseReport>,
}

fn main() -> ExitCode {
    let cli = Cli::parse();

    let corpus = match Corpus::load(&cli.corpus) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("ERROR: {}", e);
            return ExitCode::FAILURE;
        }
    };
    let contract = match DialectContract::load(&cli.contract) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("ERROR: {}", e);
            return ExitCode::FAILURE;
        }
    };

    let requested_engines: Vec<String> = cli
        .engines
        .split(',')
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect();

    if requested_engines.is_empty() {
        eprintln!("ERROR: --engines must specify at least one engine");
        return ExitCode::FAILURE;
    }

    let mut drivers: Vec<Box<dyn EngineDriver>> = Vec::new();
    for eng in &requested_engines {
        let driver: Result<Box<dyn EngineDriver>, String> = match eng.as_str() {
            "duckdb" => DuckDbDriver::new_in_memory().map(|d| Box::new(d) as Box<dyn EngineDriver>),
            "postgresql" | "postgres" => {
                PostgresDriver::connect(&cli.pg_url).map(|d| Box::new(d) as Box<dyn EngineDriver>)
            }
            "clickhouse" => ClickHouseDriver::connect(&cli.clickhouse_url)
                .map(|d| Box::new(d) as Box<dyn EngineDriver>),
            other => Err(format!("unknown engine '{}'", other)),
        };
        match driver {
            Ok(d) => drivers.push(d),
            Err(e) => {
                eprintln!("ERROR initializing engine '{}': {}", eng, e);
                return ExitCode::FAILURE;
            }
        }
    }

    let mut active_dataset: Option<String> = None;

    let engine_names: Vec<String> = drivers.iter().map(|d| d.name().to_string()).collect();
    println!(
        "LQL Differential Harness (corpus v{}, contract v{}) — engines: [{}]",
        corpus.format_version,
        contract.contract_version,
        engine_names.join(", ")
    );

    let mut passed = 0usize;
    let mut dialect_exceptions_verified = 0usize;
    let mut known_failures_count = 0usize;
    let mut stale_known_failures = 0usize;
    let mut unexpected_failures = 0usize;
    let mut case_reports = Vec::new();

    for case in &corpus.cases {
        if let Some(ref flt) = cli.filter {
            if !case.id.contains(flt.as_str()) && !case.category.contains(flt.as_str()) {
                continue;
            }
        }

        if active_dataset.as_deref() != Some(case.dataset.as_str()) {
            let Some(dataset) = corpus.datasets.get(&case.dataset) else {
                eprintln!(
                    "ERROR: case '{}' references unknown dataset '{}'",
                    case.id, case.dataset
                );
                return ExitCode::FAILURE;
            };
            for driver in &mut drivers {
                if let Err(e) = driver.seed_loza_events(&dataset.rows) {
                    eprintln!(
                        "ERROR seeding dataset '{}' on {}: {}",
                        case.dataset,
                        driver.name(),
                        e
                    );
                    return ExitCode::FAILURE;
                }
            }
            active_dataset = Some(case.dataset.clone());
        }

        let report = run_case(case, &corpus, &contract, &mut drivers);
        match report.status.as_str() {
            "PASS" => {
                passed += 1;
                if report.dialect_rule.is_some() {
                    dialect_exceptions_verified += 1;
                }
            }
            "KNOWN_FAILURE" => {
                known_failures_count += 1;
                println!(
                    "  [KNOWN_FAILURE] {} ({}) — {}",
                    report.case_id,
                    report.category,
                    report.known_failure_reason.as_deref().unwrap_or("")
                );
            }
            "STALE_KNOWN_FAILURE" => {
                passed += 1;
                stale_known_failures += 1;
                println!(
                    "  [NOTICE] {} passed on all engines but is listed in known_failures (consider removing)",
                    report.case_id
                );
            }
            _ => {
                unexpected_failures += 1;
            }
        }
        case_reports.push(report);
    }

    let total_cases = case_reports.len();
    println!("\n=== Differential Harness Summary ===");
    println!("  Total cases:                 {}", total_cases);
    println!("  Passed:                      {}", passed);
    println!(
        "  Dialect exceptions verified: {}",
        dialect_exceptions_verified
    );
    println!("  Audited known failures:      {}", known_failures_count);
    if stale_known_failures > 0 {
        println!("  Stale known failures:        {}", stale_known_failures);
    }
    println!("  Unexpected failures:         {}", unexpected_failures);

    if let Some(report_path) = cli.json_report {
        let run_report = RunReport {
            corpus_version: corpus.format_version,
            contract_version: contract.contract_version,
            engines: engine_names,
            total_cases,
            passed,
            dialect_exceptions_verified,
            known_failures: known_failures_count,
            stale_known_failures,
            unexpected_failures,
            cases: case_reports,
        };
        match serde_json::to_string_pretty(&run_report) {
            Ok(json) => {
                if let Err(e) = std::fs::write(&report_path, json) {
                    eprintln!("ERROR writing JSON report {}: {}", report_path.display(), e);
                    return ExitCode::FAILURE;
                }
            }
            Err(e) => {
                eprintln!("ERROR serializing JSON report: {}", e);
                return ExitCode::FAILURE;
            }
        }
    }

    if unexpected_failures > 0 {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

fn run_case(
    case: &ConformanceCase,
    corpus: &Corpus,
    contract: &DialectContract,
    drivers: &mut [Box<dyn EngineDriver>],
) -> CaseReport {
    let params = case.parameters.clone().unwrap_or(Value::Null);
    let scope = case.scope.clone().unwrap_or(Value::Null);

    // Handle compile_error expectation separately
    if let Expectation::CompileError { code } = &case.expect {
        let mut failures = Vec::new();
        for driver in drivers.iter() {
            let schema = match corpus.resolve_schema(&case.schema, driver.target()) {
                Ok(s) => s,
                Err(e) => {
                    failures.push(format!("{}: schema error: {}", driver.name(), e));
                    continue;
                }
            };
            match render_query_with_options(
                &case.lql,
                driver.target(),
                &params,
                &scope,
                schema,
                QueryPolicy::default(),
            ) {
                Ok(plan) => {
                    failures.push(format!(
                        "{}: expected compile error '{}', but compiled to SQL: {}",
                        driver.name(),
                        code,
                        plan.sql
                    ));
                }
                Err(bundle) => {
                    let has_code = bundle.diagnostics.iter().any(|d| d.code == *code);
                    if !has_code {
                        let got: Vec<&str> =
                            bundle.diagnostics.iter().map(|d| d.code.as_str()).collect();
                        failures.push(format!(
                            "{}: expected diagnostic code '{}', got {:?} ({})",
                            driver.name(),
                            code,
                            got,
                            bundle
                        ));
                    }
                }
            }
        }
        return finalize_case(
            case,
            contract,
            &BTreeMap::new(),
            &BTreeMap::new(),
            &BTreeMap::new(),
            &BTreeMap::new(),
            failures,
        );
    }

    let dialect_rule = case
        .dialect_rule
        .as_deref()
        .and_then(|id| contract.dialect_rule(id));

    let effective_ordering = if dialect_rule
        .map(|r| r.validation_mode.as_str() == "unordered_rows_when_nullable_sort")
        .unwrap_or(false)
    {
        OrderingRule::Unordered
    } else {
        case.ordering
    };

    let mut plans: BTreeMap<String, CompiledQuery> = BTreeMap::new();
    let mut unopt_plans: BTreeMap<String, CompiledQuery> = BTreeMap::new();
    let mut results: BTreeMap<String, QueryResult> = BTreeMap::new();
    let mut unopt_results: BTreeMap<String, QueryResult> = BTreeMap::new();
    let mut failures: Vec<String> = Vec::new();

    for driver in drivers.iter_mut() {
        let engine = driver.name().to_string();
        let schema = match corpus.resolve_schema(&case.schema, driver.target()) {
            Ok(s) => s,
            Err(e) => {
                failures.push(format!("{}: schema error: {}", engine, e));
                continue;
            }
        };
        let unopt_plan = match render_query_with_compile_options(
            &case.lql,
            driver.target(),
            &params,
            &scope,
            schema.clone(),
            QueryPolicy::default(),
            OptimizationLevel::Disabled,
        ) {
            Ok(p) => p,
            Err(bundle) => {
                failures.push(format!(
                    "{}: unexpected unoptimized compile error: {}",
                    engine, bundle
                ));
                continue;
            }
        };
        let plan = match render_query_with_compile_options(
            &case.lql,
            driver.target(),
            &params,
            &scope,
            schema,
            QueryPolicy::default(),
            OptimizationLevel::Default,
        ) {
            Ok(p) => p,
            Err(bundle) => {
                failures.push(format!("{}: unexpected compile error: {}", engine, bundle));
                continue;
            }
        };

        let unopt_exec = driver.execute_plan(&unopt_plan);
        let exec_res = driver.execute_plan(&plan);
        unopt_plans.insert(engine.clone(), unopt_plan);
        plans.insert(engine.clone(), plan);

        if let Err(msg) = compare_optimizer_outcomes(
            &engine,
            &unopt_exec,
            &exec_res,
            effective_ordering,
            case.float_tolerance,
        ) {
            failures.push(msg);
        }

        if let Ok(unopt_qr) = unopt_exec {
            unopt_results.insert(engine.clone(), unopt_qr);
        }
        match exec_res {
            Ok(qr) => {
                results.insert(engine, qr);
            }
            Err(err) => {
                failures.push(format!("{}: runtime error: {}", engine, err));
            }
        }
    }

    if let Some(rule_id) = &case.dialect_rule {
        if dialect_rule.is_none() {
            failures.push(format!(
                "case references unknown dialect_rule '{}' not present in dialect-contract.json",
                rule_id
            ));
        }
    }

    // 1. Validate against per-engine dialect rule or fixture expected rows
    if let Some(rule) = dialect_rule {
        if rule.validation_mode == "per_engine_expected" {
            for (engine, qr) in &results {
                if let Some(expected) = rule.per_engine_expected.get(engine) {
                    let exp_rows: Vec<Vec<NormValue>> = expected
                        .rows
                        .iter()
                        .map(|r| r.iter().map(NormValue::from_json_expected).collect())
                        .collect();
                    if let Err(diff) = compare_tables(
                        &expected.columns,
                        &exp_rows,
                        &qr.columns,
                        &qr.rows,
                        case.ordering,
                        case.float_tolerance,
                    ) {
                        failures.push(format!(
                            "{}: dialect rule '{}' mismatch: {}",
                            engine, rule.id, diff
                        ));
                    }
                }
            }
            return finalize_case(
                case,
                contract,
                &plans,
                &unopt_plans,
                &results,
                &unopt_results,
                failures,
            );
        }
    }

    // 2. Validate against fixture's expected rows (if specified)
    if let Expectation::Rows { columns, rows } = &case.expect {
        let exp_rows: Vec<Vec<NormValue>> = rows
            .iter()
            .map(|r| r.iter().map(NormValue::from_json_expected).collect())
            .collect();
        for (engine, qr) in &results {
            if let Err(diff) = compare_tables(
                columns,
                &exp_rows,
                &qr.columns,
                &qr.rows,
                case.ordering,
                case.float_tolerance,
            ) {
                failures.push(format!("{}: expected output mismatch: {}", engine, diff));
            }
        }
    }

    // 3. Cross-engine parity check across all engines that executed successfully
    let ordered_engines: Vec<String> = drivers
        .iter()
        .map(|d| d.name().to_string())
        .filter(|name| results.contains_key(name))
        .collect();

    if ordered_engines.len() >= 2 {
        let base_engine = &ordered_engines[0];
        let base = &results[base_engine];
        for other_engine in &ordered_engines[1..] {
            let other = &results[other_engine];
            if let Err(diff) = compare_tables(
                &base.columns,
                &base.rows,
                &other.columns,
                &other.rows,
                effective_ordering,
                case.float_tolerance,
            ) {
                failures.push(format!(
                    "cross-engine parity mismatch ({} vs {}): {}",
                    base_engine, other_engine, diff
                ));
            }
        }
    }

    finalize_case(
        case,
        contract,
        &plans,
        &unopt_plans,
        &results,
        &unopt_results,
        failures,
    )
}

fn compare_optimizer_outcomes(
    engine: &str,
    unopt_exec: &Result<QueryResult, String>,
    opt_exec: &Result<QueryResult, String>,
    ordering: OrderingRule,
    float_tolerance: f64,
) -> Result<(), String> {
    match (unopt_exec, opt_exec) {
        (Ok(unopt_qr), Ok(opt_qr)) => compare_tables(
            &unopt_qr.columns,
            &unopt_qr.rows,
            &opt_qr.columns,
            &opt_qr.rows,
            ordering,
            float_tolerance,
        )
        .map_err(|diff| {
            format!(
                "{}: optimizer parity mismatch (unoptimized vs optimized): {}",
                engine, diff
            )
        }),
        (Ok(_), Err(opt_err)) => Err(format!(
            "{}: optimizer outcome mismatch: unoptimized succeeded, optimized failed with runtime error: {}",
            engine, opt_err
        )),
        (Err(unopt_err), Ok(_)) => Err(format!(
            "{}: optimizer outcome mismatch: unoptimized failed with runtime error ({}), optimized succeeded",
            engine, unopt_err
        )),
        (Err(_), Err(_)) => Ok(()),
    }
}

fn finalize_case(
    case: &ConformanceCase,
    contract: &DialectContract,
    plans: &BTreeMap<String, CompiledQuery>,
    unopt_plans: &BTreeMap<String, CompiledQuery>,
    results: &BTreeMap<String, QueryResult>,
    unopt_results: &BTreeMap<String, QueryResult>,
    failures: Vec<String>,
) -> CaseReport {
    let known = contract.known_failure(&case.id);

    if failures.is_empty() {
        let status = if known.is_some() {
            "STALE_KNOWN_FAILURE"
        } else {
            "PASS"
        };
        return CaseReport {
            case_id: case.id.clone(),
            category: case.category.clone(),
            status: status.to_string(),
            dialect_rule: case.dialect_rule.clone(),
            known_failure_reason: known.map(|k| k.reason.clone()),
            failures,
        };
    }

    if let Some(kf) = known {
        return CaseReport {
            case_id: case.id.clone(),
            category: case.category.clone(),
            status: "KNOWN_FAILURE".to_string(),
            dialect_rule: case.dialect_rule.clone(),
            known_failure_reason: Some(kf.reason.clone()),
            failures,
        };
    }

    // Emit detailed diagnostic for unexpected failure
    eprintln!(
        "\n[FAIL] Fixture: {} (category: {})",
        case.id, case.category
    );
    eprintln!("  Description: {}", case.description);
    eprintln!("  LQL:         {}", case.lql);
    if let Some(ref p) = case.parameters {
        eprintln!("  Input params: {}", p);
    }
    if let Some(ref s) = case.scope {
        eprintln!("  Scope:        {}", s);
    }
    for (engine, plan) in plans {
        if let Some(unopt_plan) = unopt_plans.get(engine) {
            eprintln!("  [{}] Unoptimized SQL: {}", engine, unopt_plan.sql);
        }
        eprintln!("  [{}] Optimized SQL:   {}", engine, plan.sql);
        let bound_str: Vec<String> = plan
            .parameters
            .iter()
            .enumerate()
            .map(|(i, b)| format!("#{}({:?})={}", i, b.logical_type, b.value))
            .collect();
        eprintln!("  [{}] Bound params: [{}]", engine, bound_str.join(", "));
        if let Some(res) = unopt_results.get(engine) {
            eprintln!(
                "  [{}] Unoptimized Result ({} rows, cols={:?}, types={:?}): {}",
                engine,
                res.rows.len(),
                res.columns,
                res.column_types,
                format_rows(&res.rows)
            );
        }
        if let Some(res) = results.get(engine) {
            eprintln!(
                "  [{}] Optimized Result   ({} rows, cols={:?}, types={:?}): {}",
                engine,
                res.rows.len(),
                res.columns,
                res.column_types,
                format_rows(&res.rows)
            );
        }
    }
    for f in &failures {
        eprintln!("  Mismatch: {}", f);
    }

    CaseReport {
        case_id: case.id.clone(),
        category: case.category.clone(),
        status: "FAIL".to_string(),
        dialect_rule: case.dialect_rule.clone(),
        known_failure_reason: None,
        failures,
    }
}

#[allow(dead_code)]
fn _ensure_target_used(_: Target) {}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_result(val: i64) -> QueryResult {
        QueryResult {
            columns: vec!["x".to_string()],
            column_types: vec!["BIGINT".to_string()],
            rows: vec![vec![NormValue::Int(val)]],
        }
    }

    #[test]
    fn optimizer_outcome_comparison_accepts_matching_results_and_matching_errors() {
        assert!(compare_optimizer_outcomes(
            "duckdb",
            &Ok(sample_result(42)),
            &Ok(sample_result(42)),
            OrderingRule::Ordered,
            1e-6,
        )
        .is_ok());

        assert!(compare_optimizer_outcomes(
            "postgresql",
            &Err("division by zero".to_string()),
            &Err("division by zero".to_string()),
            OrderingRule::Ordered,
            1e-6,
        )
        .is_ok());
    }

    #[test]
    fn optimizer_outcome_comparison_flags_row_and_error_divergences() {
        let row_err = compare_optimizer_outcomes(
            "duckdb",
            &Ok(sample_result(42)),
            &Ok(sample_result(99)),
            OrderingRule::Ordered,
            1e-6,
        )
        .unwrap_err();
        assert!(row_err.contains("optimizer parity mismatch"));

        let opt_failed = compare_optimizer_outcomes(
            "clickhouse",
            &Ok(sample_result(42)),
            &Err("missing column".to_string()),
            OrderingRule::Ordered,
            1e-6,
        )
        .unwrap_err();
        assert!(opt_failed.contains("unoptimized succeeded, optimized failed"));

        let unopt_failed = compare_optimizer_outcomes(
            "postgresql",
            &Err("division by zero".to_string()),
            &Ok(sample_result(42)),
            OrderingRule::Ordered,
            1e-6,
        )
        .unwrap_err();
        assert!(unopt_failed.contains("unoptimized failed with runtime error"));
    }
}
