use lql::{render_query_with_options, CompiledQuery, QueryPolicy, Schema, Target};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::Path;

#[derive(Debug, Deserialize)]
struct Corpus {
    format_version: String,
    cases: Vec<CorpusCase>,
}

#[derive(Debug, Deserialize)]
struct CorpusCase {
    id: String,
    category: String,
    schema: String,
    lql: String,
    #[serde(default)]
    parameters: Option<Value>,
    #[serde(default)]
    scope: Option<Value>,
    #[serde(default)]
    dialect_rule: Option<String>,
    expect: CorpusExpectation,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum CorpusExpectation {
    Rows {},
    CrossEngineParity,
    CompileError { code: String },
}

#[derive(Debug, Deserialize)]
struct DialectContract {
    contract_version: String,
    doc_path: String,
    dialect_differences: Vec<DialectRule>,
    known_failures: Vec<KnownFailure>,
}

#[derive(Debug, Deserialize)]
struct DialectRule {
    id: String,
}

#[derive(Debug, Deserialize)]
struct KnownFailure {
    case_id: String,
    engines: Vec<String>,
    kind: String,
    reason: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct GoldenSnapshotFile {
    snapshot_version: String,
    corpus_version: String,
    cases: BTreeMap<String, BTreeMap<String, GoldenTargetOutcome>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum GoldenTargetOutcome {
    Compiled(CompiledQuery),
    CompileError { codes: Vec<String> },
}

fn load_corpus() -> Corpus {
    let raw = fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("conformance/v1/corpus.json"),
    )
    .expect("read conformance/v1/corpus.json");
    serde_json::from_str(&raw).expect("parse conformance/v1/corpus.json")
}

fn load_contract() -> DialectContract {
    let raw = fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("conformance/v1/dialect-contract.json"),
    )
    .expect("read conformance/v1/dialect-contract.json");
    serde_json::from_str(&raw).expect("parse conformance/v1/dialect-contract.json")
}

#[test]
fn conformance_corpus_and_dialect_contract_are_valid() {
    let corpus = load_corpus();
    let contract = load_contract();

    assert_eq!(corpus.format_version, "1.0");
    assert_eq!(contract.contract_version, "1.0");
    assert!(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(&contract.doc_path)
            .exists(),
        "dialect contract doc '{}' must exist",
        contract.doc_path
    );

    let mut seen_ids = HashSet::new();
    let mut executable_cases = 0usize;
    let rule_ids: HashSet<&str> = contract
        .dialect_differences
        .iter()
        .map(|r| r.id.as_str())
        .collect();

    for case in &corpus.cases {
        assert!(
            seen_ids.insert(case.id.as_str()),
            "duplicate conformance case id '{}'",
            case.id
        );
        assert_eq!(case.schema, "loza-v1", "case '{}' schema", case.id);
        if let Some(ref rule) = case.dialect_rule {
            assert!(
                rule_ids.contains(rule.as_str()),
                "case '{}' references unknown dialect_rule '{}'",
                case.id,
                rule
            );
        }
        if !matches!(case.expect, CorpusExpectation::CompileError { .. }) {
            executable_cases += 1;
        }
    }

    assert!(
        executable_cases >= 50,
        "conformance corpus must contain at least 50 executable queries, found {}",
        executable_cases
    );

    for kf in &contract.known_failures {
        assert!(
            seen_ids.contains(kf.case_id.as_str()),
            "known_failure references unknown case_id '{}'",
            kf.case_id
        );
        assert!(
            !kf.engines.is_empty(),
            "known_failure '{}' must list affected engines",
            kf.case_id
        );
        assert!(
            !kf.reason.trim().is_empty(),
            "known_failure '{}' must document a reason",
            kf.case_id
        );
        assert!(
            matches!(
                kf.kind.as_str(),
                "runtime_error" | "row_mismatch" | "column_mismatch"
            ),
            "known_failure '{}' has invalid kind '{}'",
            kf.case_id,
            kf.kind
        );
    }
}

#[test]
fn golden_compiled_plans_match_snapshots_for_all_targets() {
    let corpus = load_corpus();
    let snapshot_path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("conformance/v1/golden_plans.json");

    let mut actual_cases: BTreeMap<String, BTreeMap<String, GoldenTargetOutcome>> = BTreeMap::new();

    for case in &corpus.cases {
        let params = case.parameters.clone().unwrap_or(Value::Null);
        let scope = case.scope.clone().unwrap_or(Value::Null);
        let mut target_map = BTreeMap::new();

        for target in Target::ALL {
            let schema = Schema::loza_v1(target);
            let outcome = match render_query_with_options(
                &case.lql,
                target,
                &params,
                &scope,
                schema,
                QueryPolicy::default(),
            ) {
                Ok(plan) => {
                    assert!(
                        !matches!(case.expect, CorpusExpectation::CompileError { .. }),
                        "case '{}' ({}) expected compile error on {:?} but compiled to: {}",
                        case.id,
                        case.category,
                        target,
                        plan.sql
                    );
                    GoldenTargetOutcome::Compiled(plan)
                }
                Err(bundle) => {
                    let codes: Vec<String> = bundle
                        .diagnostics
                        .iter()
                        .map(|d| d.code.as_str().to_string())
                        .collect();
                    match &case.expect {
                        CorpusExpectation::CompileError { code } => {
                            assert!(
                                codes.iter().any(|c| c == code),
                                "case '{}' on {:?} expected error code '{}', got {:?}",
                                case.id,
                                target,
                                code,
                                codes
                            );
                        }
                        _ => panic!(
                            "case '{}' ({}) unexpectedly failed to compile on {:?}: {}",
                            case.id, case.category, target, bundle
                        ),
                    }
                    GoldenTargetOutcome::CompileError { codes }
                }
            };
            target_map.insert(target.canonical_name().to_string(), outcome);
        }

        actual_cases.insert(case.id.clone(), target_map);
    }

    let actual_snapshot = GoldenSnapshotFile {
        snapshot_version: "1.0".to_string(),
        corpus_version: corpus.format_version,
        cases: actual_cases,
    };

    if std::env::var("UPDATE_GOLDEN").as_deref() == Ok("1") {
        let serialized = serde_json::to_string_pretty(&actual_snapshot)
            .expect("serialize golden snapshot")
            + "\n";
        fs::write(&snapshot_path, serialized).expect("write conformance/v1/golden_plans.json");
        return;
    }

    let raw_expected = fs::read_to_string(&snapshot_path).unwrap_or_else(|e| {
        panic!(
            "failed to read golden snapshot {} ({}); run `UPDATE_GOLDEN=1 cargo test --test golden_plans` to generate it",
            snapshot_path.display(),
            e
        )
    });
    let expected_snapshot: GoldenSnapshotFile =
        serde_json::from_str(&raw_expected).expect("parse conformance/v1/golden_plans.json");

    assert_eq!(
        actual_snapshot.snapshot_version,
        expected_snapshot.snapshot_version
    );
    assert_eq!(
        actual_snapshot.corpus_version,
        expected_snapshot.corpus_version
    );

    let mut diffs = Vec::new();
    for (case_id, actual_targets) in &actual_snapshot.cases {
        match expected_snapshot.cases.get(case_id) {
            None => diffs.push(format!("missing golden snapshot for case '{}'", case_id)),
            Some(expected_targets) => {
                for (target_name, actual_outcome) in actual_targets {
                    match expected_targets.get(target_name) {
                        None => diffs.push(format!(
                            "missing golden snapshot for case '{}' target '{}'",
                            case_id, target_name
                        )),
                        Some(expected_outcome) if expected_outcome != actual_outcome => {
                            diffs.push(format!(
                                "golden plan mismatch for case '{}' target '{}':\n  expected: {}\n  actual:   {}",
                                case_id,
                                target_name,
                                serde_json::to_string(expected_outcome).unwrap(),
                                serde_json::to_string(actual_outcome).unwrap()
                            ));
                        }
                        Some(_) => {}
                    }
                }
            }
        }
    }
    for case_id in expected_snapshot.cases.keys() {
        if !actual_snapshot.cases.contains_key(case_id) {
            diffs.push(format!(
                "stale golden snapshot for removed case '{}'",
                case_id
            ));
        }
    }

    assert!(
        diffs.is_empty(),
        "golden compiled-plan snapshot mismatches detected ({}). Run `UPDATE_GOLDEN=1 cargo test --test golden_plans` if intentional:\n{}",
        diffs.len(),
        diffs.join("\n\n")
    );
}
