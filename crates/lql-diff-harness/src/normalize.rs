use crate::corpus::OrderingRule;
use chrono::{DateTime, NaiveDateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fmt;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum NormValue {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    String(String),
    Timestamp(String),
    Array(Vec<NormValue>),
}

impl fmt::Display for NormValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            NormValue::Null => write!(f, "NULL"),
            NormValue::Bool(b) => write!(f, "{}", b),
            NormValue::Int(i) => write!(f, "{}", i),
            NormValue::Float(v) => write!(f, "{}", v),
            NormValue::String(s) => write!(f, "{:?}", s),
            NormValue::Timestamp(ts) => write!(f, "TS({})", ts),
            NormValue::Array(items) => {
                write!(f, "[")?;
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "{}", item)?;
                }
                write!(f, "]")
            }
        }
    }
}

impl NormValue {
    pub fn from_json_expected(value: &Value) -> Self {
        match value {
            Value::Null => NormValue::Null,
            Value::Bool(b) => NormValue::Bool(*b),
            Value::Number(n) => {
                if let Some(i) = n.as_i64() {
                    NormValue::Int(i)
                } else if let Some(u) = n.as_u64() {
                    NormValue::Int(u as i64)
                } else if let Some(f) = n.as_f64() {
                    NormValue::Float(f)
                } else {
                    NormValue::String(n.to_string())
                }
            }
            Value::String(s) => {
                if let Some(ts) = try_normalize_timestamp(s) {
                    NormValue::Timestamp(ts)
                } else {
                    NormValue::String(s.clone())
                }
            }
            Value::Array(arr) => {
                NormValue::Array(arr.iter().map(Self::from_json_expected).collect())
            }
            Value::Object(_) => NormValue::String(value.to_string()),
        }
    }

    pub fn sort_key(&self) -> String {
        match self {
            NormValue::Null => "0:null".to_string(),
            NormValue::Bool(b) => format!("1:{}", b),
            NormValue::Int(i) => format!("2:{:020.6}", *i as f64),
            NormValue::Float(f) => format!("2:{:020.6}", f),
            NormValue::String(s) => format!("3:{}", s),
            NormValue::Timestamp(ts) => format!("4:{}", ts),
            NormValue::Array(items) => {
                let parts: Vec<String> = items.iter().map(Self::sort_key).collect();
                format!("5:[{}]", parts.join(","))
            }
        }
    }

    pub fn approx_eq(&self, other: &Self, eps: f64) -> bool {
        match (self, other) {
            (NormValue::Null, NormValue::Null) => true,
            (NormValue::Bool(a), NormValue::Bool(b)) => a == b,
            (NormValue::Int(a), NormValue::Int(b)) => a == b,
            (NormValue::Float(a), NormValue::Float(b)) => {
                (a.is_nan() && b.is_nan()) || (a - b).abs() <= eps
            }
            (NormValue::Int(a), NormValue::Float(b)) | (NormValue::Float(b), NormValue::Int(a)) => {
                ((*a as f64) - b).abs() <= eps
            }
            (NormValue::String(a), NormValue::String(b)) => a == b,
            (NormValue::Timestamp(a), NormValue::Timestamp(b)) => a == b,
            (NormValue::Timestamp(a), NormValue::String(b))
            | (NormValue::String(b), NormValue::Timestamp(a)) => {
                try_normalize_timestamp(b).as_deref() == Some(a.as_str())
            }
            (NormValue::Array(a), NormValue::Array(b)) => {
                a.len() == b.len() && a.iter().zip(b.iter()).all(|(x, y)| x.approx_eq(y, eps))
            }
            _ => false,
        }
    }
}

/// Normalize ISO-8601 / SQL timestamp strings to canonical UTC RFC3339 without fractional zeros:
/// e.g. `2026-01-15T10:00:00Z` or `2026-01-15T10:00:00.123Z`.
pub fn try_normalize_timestamp(s: &str) -> Option<String> {
    let trimmed = s.trim();
    // Avoid misclassifying short strings or non-dates
    if trimmed.len() < 19 || !trimmed.as_bytes()[0].is_ascii_digit() {
        return None;
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
        return Some(format_utc(dt.with_timezone(&Utc)));
    }
    for fmt in [
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%dT%H:%M:%S",
    ] {
        if let Ok(ndt) = NaiveDateTime::parse_from_str(trimmed, fmt) {
            return Some(format_utc(ndt.and_utc()));
        }
    }
    None
}

pub fn format_utc(dt: DateTime<Utc>) -> String {
    let millis = dt.timestamp_subsec_millis();
    if millis == 0 {
        dt.format("%Y-%m-%dT%H:%M:%SZ").to_string()
    } else {
        format!("{}.{:03}Z", dt.format("%Y-%m-%dT%H:%M:%S"), millis)
    }
}

#[derive(Debug, Clone)]
pub struct QueryResult {
    pub columns: Vec<String>,
    pub column_types: Vec<String>,
    pub rows: Vec<Vec<NormValue>>,
}

#[derive(Debug, Clone)]
pub enum TableDiff {
    Columns {
        expected: Vec<String>,
        actual: Vec<String>,
    },
    RowCount {
        expected_len: usize,
        actual_len: usize,
        expected_rows: Vec<Vec<NormValue>>,
        actual_rows: Vec<Vec<NormValue>>,
    },
    Row {
        row_index: usize,
        expected_row: Vec<NormValue>,
        actual_row: Vec<NormValue>,
    },
}

impl fmt::Display for TableDiff {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TableDiff::Columns { expected, actual } => {
                write!(
                    f,
                    "column mismatch:\n      expected: {:?}\n      actual:   {:?}",
                    expected, actual
                )
            }
            TableDiff::RowCount {
                expected_len,
                actual_len,
                expected_rows,
                actual_rows,
            } => {
                writeln!(
                    f,
                    "row count mismatch: expected {} rows, got {}",
                    expected_len, actual_len
                )?;
                writeln!(f, "      expected rows: {}", format_rows(expected_rows))?;
                write!(f, "      actual rows:   {}", format_rows(actual_rows))
            }
            TableDiff::Row {
                row_index,
                expected_row,
                actual_row,
            } => {
                writeln!(f, "row mismatch at index {}:", row_index)?;
                writeln!(f, "      expected: [{}]", format_row(expected_row))?;
                write!(f, "      actual:   [{}]", format_row(actual_row))
            }
        }
    }
}

pub fn format_row(row: &[NormValue]) -> String {
    row.iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

pub fn format_rows(rows: &[Vec<NormValue>]) -> String {
    let preview: Vec<String> = rows
        .iter()
        .take(5)
        .map(|r| format!("[{}]", format_row(r)))
        .collect();
    if rows.len() > 5 {
        format!("{} ... (+{} more)", preview.join(", "), rows.len() - 5)
    } else {
        preview.join(", ")
    }
}

pub fn compare_tables(
    expected_cols: &[String],
    expected_rows: &[Vec<NormValue>],
    actual_cols: &[String],
    actual_rows: &[Vec<NormValue>],
    ordering: OrderingRule,
    eps: f64,
) -> Result<(), TableDiff> {
    if expected_cols != actual_cols {
        return Err(TableDiff::Columns {
            expected: expected_cols.to_vec(),
            actual: actual_cols.to_vec(),
        });
    }
    if expected_rows.len() != actual_rows.len() {
        return Err(TableDiff::RowCount {
            expected_len: expected_rows.len(),
            actual_len: actual_rows.len(),
            expected_rows: expected_rows.to_vec(),
            actual_rows: actual_rows.to_vec(),
        });
    }

    let mut exp = expected_rows.to_vec();
    let mut act = actual_rows.to_vec();
    if ordering == OrderingRule::Unordered {
        let key_fn = |r: &Vec<NormValue>| {
            r.iter()
                .map(NormValue::sort_key)
                .collect::<Vec<_>>()
                .join("|")
        };
        exp.sort_by_key(key_fn);
        act.sort_by_key(key_fn);
    }

    for (idx, (er, ar)) in exp.iter().zip(act.iter()).enumerate() {
        if er.len() != ar.len()
            || !er
                .iter()
                .zip(ar.iter())
                .all(|(ev, av)| ev.approx_eq(av, eps))
        {
            return Err(TableDiff::Row {
                row_index: idx,
                expected_row: er.clone(),
                actual_row: ar.clone(),
            });
        }
    }
    Ok(())
}
