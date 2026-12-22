use lql::{Schema, Target};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Corpus {
    pub format_version: String,
    pub description: String,
    pub schemas: BTreeMap<String, SchemaRef>,
    pub datasets: BTreeMap<String, Dataset>,
    pub cases: Vec<ConformanceCase>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct SchemaRef {
    pub kind: String,
    pub schema_file: Option<String>,
    pub source: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Dataset {
    pub schema: String,
    pub rows: Vec<LozaEventRow>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct LozaEventRow {
    pub event_id: String,
    pub event_name: String,
    pub timestamp: String,
    pub service: String,
    pub level: Option<String>,
    pub outcome: Option<String>,
    pub duration_ms: Option<i64>,
    pub region: Option<String>,
    pub host: Option<String>,
    pub http_method: Option<String>,
    pub http_path: Option<String>,
    pub http_status: Option<i64>,
    pub status_code: Option<i64>,
    pub incident_id: Option<String>,
    pub request_id: Option<String>,
    pub trace_id: Option<String>,
    pub span_id: Option<String>,
    pub raw: Value,
}

impl LozaEventRow {
    pub fn error_stack(&self) -> Option<&str> {
        self.raw.get("error")?.get("stack")?.as_str()
    }

    pub fn error_type(&self) -> Option<&str> {
        self.raw.get("error")?.get("type")?.as_str()
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ConformanceCase {
    pub id: String,
    pub category: String,
    pub description: String,
    pub schema: String,
    pub dataset: String,
    pub lql: String,
    #[serde(default)]
    pub parameters: Option<Value>,
    #[serde(default)]
    pub scope: Option<Value>,
    #[serde(default = "default_ordering")]
    pub ordering: OrderingRule,
    #[serde(default = "default_float_tolerance")]
    pub float_tolerance: f64,
    #[serde(default)]
    pub dialect_rule: Option<String>,
    pub expect: Expectation,
}

fn default_ordering() -> OrderingRule {
    OrderingRule::Ordered
}

fn default_float_tolerance() -> f64 {
    1e-6
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OrderingRule {
    Ordered,
    Unordered,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Expectation {
    Rows {
        columns: Vec<String>,
        rows: Vec<Vec<Value>>,
    },
    CrossEngineParity,
    CompileError {
        code: String,
    },
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct DialectContract {
    pub contract_version: String,
    pub doc_path: String,
    pub description: String,
    pub dialect_differences: Vec<DialectDifferenceRule>,
    pub known_failures: Vec<KnownFailure>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct DialectDifferenceRule {
    pub id: String,
    pub summary: String,
    pub validation_mode: String,
    #[serde(default)]
    pub per_engine_expected: BTreeMap<String, ExpectedTable>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ExpectedTable {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Value>>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct KnownFailure {
    pub case_id: String,
    pub engines: Vec<String>,
    pub kind: String,
    pub reason: String,
    #[serde(default)]
    pub tracking_note: String,
}

impl Corpus {
    pub fn load(path: &Path) -> Result<Self, String> {
        let raw = fs::read_to_string(path)
            .map_err(|e| format!("failed to read corpus {}: {}", path.display(), e))?;
        serde_json::from_str(&raw)
            .map_err(|e| format!("failed to parse corpus {}: {}", path.display(), e))
    }

    pub fn resolve_schema(&self, schema_id: &str, target: Target) -> Result<Schema, String> {
        let schema_ref = self
            .schemas
            .get(schema_id)
            .ok_or_else(|| format!("unknown schema '{}' in corpus", schema_id))?;
        match schema_ref.kind.as_str() {
            "bundled_loza_v1" => {
                // Match the 17-column projected DDL seeded by the differential
                // harness drivers (DuckDB `events`, ClickHouse/PostgreSQL
                // `loza_events`) while still exercising raw JSON extraction for
                // non-projected and nested dotted fields.
                let mut schema = Schema::loza_v1(Target::DuckDB);
                if matches!(target, Target::ClickHouse | Target::PostgreSQL) {
                    schema.table = "loza_events".to_string();
                }
                Ok(schema)
            }
            other => Err(format!("unsupported schema kind '{}'", other)),
        }
    }
}

impl DialectContract {
    pub fn load(path: &Path) -> Result<Self, String> {
        let raw = fs::read_to_string(path)
            .map_err(|e| format!("failed to read dialect contract {}: {}", path.display(), e))?;
        serde_json::from_str(&raw)
            .map_err(|e| format!("failed to parse dialect contract {}: {}", path.display(), e))
    }

    pub fn dialect_rule(&self, id: &str) -> Option<&DialectDifferenceRule> {
        self.dialect_differences.iter().find(|r| r.id == id)
    }

    pub fn known_failure(&self, case_id: &str) -> Option<&KnownFailure> {
        self.known_failures.iter().find(|f| f.case_id == case_id)
    }
}
