use chrono::{DateTime, NaiveDateTime, Utc};
use lql::CompiledQuery;
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::fmt;

/// Canonical normalized cell value used for cross-engine semantic comparison.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum CellValue {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    String(String),
    TimestampMs(i64),
    Array(Vec<CellValue>),
}

impl CellValue {
    /// Parse common timestamp strings returned by DuckDB, ClickHouse, or PostgreSQL
    /// into canonical UTC epoch milliseconds.
    pub fn parse_timestamp_ms(s: &str) -> Option<i64> {
        let trimmed = s.trim();
        if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
            return Some(dt.with_timezone(&Utc).timestamp_millis());
        }
        // Handle formats like "2026-01-15 10:00:00.123+00", "2026-01-15 10:00:00.123", "2026-01-15 10:00:00"
        let normalized = trimmed
            .trim_end_matches("+00:00")
            .trim_end_matches("+00")
            .trim_end_matches('Z');
        for fmt in [
            "%Y-%m-%d %H:%M:%S%.f",
            "%Y-%m-%dT%H:%M:%S%.f",
            "%Y-%m-%d %H:%M:%S",
            "%Y-%m-%dT%H:%M:%S",
        ] {
            if let Ok(ndt) = NaiveDateTime::parse_from_str(normalized, fmt) {
                return Some(ndt.and_utc().timestamp_millis());
            }
        }
        None
    }

    /// Semantic equality with floating-point tolerance.
    /// Preserves strict distinction between Null, Bool, Number, String, Timestamp, and Array.
    pub fn approx_eq(&self, other: &Self, float_tol: f64) -> bool {
        match (self, other) {
            (CellValue::Null, CellValue::Null) => true,
            (CellValue::Bool(a), CellValue::Bool(b)) => a == b,
            (CellValue::Int(a), CellValue::Int(b)) => a == b,
            (CellValue::Float(a), CellValue::Float(b)) => floats_approx_eq(*a, *b, float_tol),
            (CellValue::Int(a), CellValue::Float(b)) | (CellValue::Float(b), CellValue::Int(a)) => {
                floats_approx_eq(*a as f64, *b, float_tol)
            }
            (CellValue::TimestampMs(a), CellValue::TimestampMs(b)) => a == b,
            (CellValue::String(a), CellValue::String(b)) => a == b,
            (CellValue::Array(a), CellValue::Array(b)) => {
                a.len() == b.len()
                    && a.iter()
                        .zip(b.iter())
                        .all(|(x, y)| x.approx_eq(y, float_tol))
            }
            _ => false,
        }
    }

    /// Deterministic sort key for canonicalizing unordered result sets.
    pub fn canonical_cmp(&self, other: &Self) -> Ordering {
        fn tag(v: &CellValue) -> u8 {
            match v {
                CellValue::Null => 0,
                CellValue::Bool(_) => 1,
                CellValue::Int(_) | CellValue::Float(_) => 2,
                CellValue::TimestampMs(_) => 3,
                CellValue::String(_) => 4,
                CellValue::Array(_) => 5,
            }
        }
        match tag(self).cmp(&tag(other)) {
            Ordering::Equal => match (self, other) {
                (CellValue::Null, CellValue::Null) => Ordering::Equal,
                (CellValue::Bool(a), CellValue::Bool(b)) => a.cmp(b),
                (CellValue::Int(a), CellValue::Int(b)) => a.cmp(b),
                (CellValue::Float(a), CellValue::Float(b)) => a.total_cmp(b),
                (CellValue::Int(a), CellValue::Float(b)) => (*a as f64).total_cmp(b),
                (CellValue::Float(a), CellValue::Int(b)) => a.total_cmp(&(*b as f64)),
                (CellValue::TimestampMs(a), CellValue::TimestampMs(b)) => a.cmp(b),
                (CellValue::String(a), CellValue::String(b)) => a.cmp(b),
                (CellValue::Array(a), CellValue::Array(b)) => {
                    for (x, y) in a.iter().zip(b.iter()) {
                        let c = x.canonical_cmp(y);
                        if c != Ordering::Equal {
                            return c;
                        }
                    }
                    a.len().cmp(&b.len())
                }
                _ => Ordering::Equal,
            },
            ord => ord,
        }
    }
}

fn floats_approx_eq(a: f64, b: f64, tol: f64) -> bool {
    if a.is_nan() && b.is_nan() {
        return true;
    }
    if a.is_infinite() || b.is_infinite() {
        return a == b;
    }
    let diff = (a - b).abs();
    let scale = a.abs().max(b.abs()).max(1.0);
    diff <= tol * scale
}

impl fmt::Display for CellValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CellValue::Null => write!(f, "NULL"),
            CellValue::Bool(b) => write!(f, "{b}"),
            CellValue::Int(i) => write!(f, "{i}"),
            CellValue::Float(v) => write!(f, "{v:.6}"),
            CellValue::String(s) => write!(f, "{s:?}"),
            CellValue::TimestampMs(ms) => write!(f, "TS({ms})"),
            CellValue::Array(items) => {
                write!(f, "[")?;
                for (idx, item) in items.iter().enumerate() {
                    if idx > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "{item}")?;
                }
                write!(f, "]")
            }
        }
    }
}

/// Normalized result table returned by an engine execution.
#[derive(Debug, Clone)]
pub struct QueryResult {
    pub target: lql::Target,
    pub columns: Vec<String>,
    pub rows: Vec<Vec<CellValue>>,
    pub sql: String,
    pub param_count: usize,
}

impl QueryResult {
    pub fn from_plan(
        plan: &CompiledQuery,
        columns: Vec<String>,
        rows: Vec<Vec<CellValue>>,
    ) -> Self {
        Self {
            target: plan.target,
            columns,
            rows,
            sql: plan.sql.clone(),
            param_count: plan.parameters.len(),
        }
    }
}

/// Structured mismatch report produced when two engines disagree.
#[derive(Debug, Clone)]
pub struct MismatchReport {
    pub query_name: String,
    pub lql: String,
    pub lhs_target: lql::Target,
    pub rhs_target: lql::Target,
    pub lhs_sql: String,
    pub rhs_sql: String,
    pub reason: String,
}

impl fmt::Display for MismatchReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "EQUIVALENCE MISMATCH for query '{}' ({} vs {}):",
            self.query_name,
            self.lhs_target.canonical_name(),
            self.rhs_target.canonical_name()
        )?;
        writeln!(f, "  LQL: {}", self.lql)?;
        writeln!(
            f,
            "  {} SQL: {}",
            self.lhs_target.canonical_name(),
            self.lhs_sql
        )?;
        writeln!(
            f,
            "  {} SQL: {}",
            self.rhs_target.canonical_name(),
            self.rhs_sql
        )?;
        writeln!(f, "  Diff: {}", self.reason)
    }
}

/// Compare two engine results for semantic equivalence.
///
/// - Checks column count and column names strictly in order.
/// - Checks row count strictly.
/// - When `ordered` is false, canonically sorts both row sets before comparing.
/// - Compares every cell with `float_tol` while preserving Null/Bool/Number/String/Timestamp distinction.
pub fn compare_results(
    query_name: &str,
    lql: &str,
    ordered: bool,
    float_tol: f64,
    lhs: &QueryResult,
    rhs: &QueryResult,
) -> Result<(), Box<MismatchReport>> {
    let make_err = |reason: String| {
        Box::new(MismatchReport {
            query_name: query_name.to_string(),
            lql: lql.to_string(),
            lhs_target: lhs.target,
            rhs_target: rhs.target,
            lhs_sql: lhs.sql.clone(),
            rhs_sql: rhs.sql.clone(),
            reason,
        })
    };

    if lhs.columns != rhs.columns {
        return Err(make_err(format!(
            "column mismatch: {}={:?} vs {}={:?}",
            lhs.target.canonical_name(),
            lhs.columns,
            rhs.target.canonical_name(),
            rhs.columns
        )));
    }

    if lhs.rows.len() != rhs.rows.len() {
        return Err(make_err(format!(
            "row count mismatch: {}={} rows vs {}={} rows",
            lhs.target.canonical_name(),
            lhs.rows.len(),
            rhs.target.canonical_name(),
            rhs.rows.len()
        )));
    }

    let mut lhs_rows = lhs.rows.clone();
    let mut rhs_rows = rhs.rows.clone();

    if !ordered {
        let row_cmp = |a: &Vec<CellValue>, b: &Vec<CellValue>| {
            for (ca, cb) in a.iter().zip(b.iter()) {
                let ord = ca.canonical_cmp(cb);
                if ord != Ordering::Equal {
                    return ord;
                }
            }
            a.len().cmp(&b.len())
        };
        lhs_rows.sort_by(row_cmp);
        rhs_rows.sort_by(row_cmp);
    }

    let mut diffs = Vec::new();
    for (row_idx, (lrow, rrow)) in lhs_rows.iter().zip(rhs_rows.iter()).enumerate() {
        if lrow.len() != rrow.len() {
            diffs.push(format!(
                "row {row_idx}: column width {} vs {}",
                lrow.len(),
                rrow.len()
            ));
            continue;
        }
        for (col_idx, (lc, rc)) in lrow.iter().zip(rrow.iter()).enumerate() {
            if !lc.approx_eq(rc, float_tol) {
                let col_name = lhs.columns.get(col_idx).map(String::as_str).unwrap_or("?");
                diffs.push(format!(
                    "row {row_idx}, col '{col_name}': {}={lc} vs {}={rc}",
                    lhs.target.canonical_name(),
                    rhs.target.canonical_name()
                ));
                if diffs.len() >= 10 {
                    break;
                }
            }
        }
        if diffs.len() >= 10 {
            break;
        }
    }

    if !diffs.is_empty() {
        return Err(make_err(diffs.join("\n        ")));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unordered_comparison_matches_reordered_rows() {
        let lhs = QueryResult {
            target: lql::Target::DuckDB,
            columns: vec!["service".into(), "count".into()],
            rows: vec![
                vec![CellValue::String("b".into()), CellValue::Int(2)],
                vec![CellValue::String("a".into()), CellValue::Int(1)],
            ],
            sql: "SELECT 1".into(),
            param_count: 0,
        };
        let rhs = QueryResult {
            target: lql::Target::PostgreSQL,
            columns: vec!["service".into(), "count".into()],
            rows: vec![
                vec![CellValue::String("a".into()), CellValue::Int(1)],
                vec![CellValue::String("b".into()), CellValue::Int(2)],
            ],
            sql: "SELECT 1".into(),
            param_count: 0,
        };
        assert!(compare_results("test", "from events", false, 1e-6, &lhs, &rhs).is_ok());
        assert!(compare_results("test", "from events", true, 1e-6, &lhs, &rhs).is_err());
    }

    #[test]
    fn null_never_equals_empty_string_or_zero() {
        assert!(!CellValue::Null.approx_eq(&CellValue::String(String::new()), 1e-6));
        assert!(!CellValue::Null.approx_eq(&CellValue::Int(0), 1e-6));
    }
}
