use crate::compare::{CellValue, QueryResult};
use crate::dataset::WideEvent;
use crate::engines::{Engine, MeasuredExecution};
use duckdb::types::{TimeUnit, Value as DuckValue, ValueRef};
use duckdb::{params_from_iter, Connection};
use lql::{BoundValue, CompiledQuery, Target, ValueType};
use serde_json::Value as JsonValue;
use std::time::Instant;

pub struct DuckDbEngine {
    conn: Connection,
}

impl DuckDbEngine {
    pub fn open_in_memory() -> Result<Self, String> {
        let conn = Connection::open_in_memory().map_err(|e| format!("duckdb open: {e}"))?;
        Ok(Self { conn })
    }

    fn current_memory_bytes(&self) -> u64 {
        self.conn
            .query_row(
                "SELECT COALESCE(SUM(memory_usage_bytes), 0)::BIGINT FROM duckdb_memory()",
                [],
                |row| row.get::<_, i64>(0),
            )
            .map(|v| v.max(0) as u64)
            .unwrap_or(0)
    }
}

fn bound_to_duck(param: &BoundValue) -> DuckValue {
    if param.value.is_null() {
        return DuckValue::Null;
    }
    match param.logical_type {
        ValueType::Bool => DuckValue::Boolean(param.value.as_bool().unwrap_or(false)),
        ValueType::Int | ValueType::Duration => {
            if let Some(i) = param.value.as_i64() {
                DuckValue::BigInt(i)
            } else if let Some(u) = param.value.as_u64() {
                DuckValue::BigInt(u as i64)
            } else {
                DuckValue::Null
            }
        }
        ValueType::Float | ValueType::Decimal => {
            DuckValue::Double(param.value.as_f64().unwrap_or(0.0))
        }
        ValueType::String | ValueType::Timestamp | ValueType::Dynamic | ValueType::Unknown => {
            match &param.value {
                JsonValue::String(s) => DuckValue::Text(s.clone()),
                JsonValue::Bool(b) => DuckValue::Boolean(*b),
                JsonValue::Number(n) => {
                    if let Some(i) = n.as_i64() {
                        DuckValue::BigInt(i)
                    } else {
                        DuckValue::Double(n.as_f64().unwrap_or(0.0))
                    }
                }
                other => DuckValue::Text(other.to_string()),
            }
        }
        _ => DuckValue::Text(param.value.to_string()),
    }
}

fn duck_ref_to_cell(val: ValueRef<'_>) -> Result<CellValue, String> {
    match val {
        ValueRef::Null => Ok(CellValue::Null),
        ValueRef::Boolean(b) => Ok(CellValue::Bool(b)),
        ValueRef::TinyInt(v) => Ok(CellValue::Int(i64::from(v))),
        ValueRef::SmallInt(v) => Ok(CellValue::Int(i64::from(v))),
        ValueRef::Int(v) => Ok(CellValue::Int(i64::from(v))),
        ValueRef::BigInt(v) => Ok(CellValue::Int(v)),
        ValueRef::HugeInt(v) => Ok(CellValue::Int(v as i64)),
        ValueRef::UTinyInt(v) => Ok(CellValue::Int(i64::from(v))),
        ValueRef::USmallInt(v) => Ok(CellValue::Int(i64::from(v))),
        ValueRef::UInt(v) => Ok(CellValue::Int(i64::from(v))),
        ValueRef::UBigInt(v) => Ok(CellValue::Int(v as i64)),
        ValueRef::Float(v) => Ok(CellValue::Float(f64::from(v))),
        ValueRef::Double(v) => Ok(CellValue::Float(v)),
        ValueRef::Decimal(d) => {
            let s = d.to_string();
            if let Ok(i) = s.parse::<i64>() {
                Ok(CellValue::Int(i))
            } else if let Ok(f) = s.parse::<f64>() {
                Ok(CellValue::Float(f))
            } else {
                Ok(CellValue::String(s))
            }
        }
        ValueRef::Text(bytes) => {
            let s = String::from_utf8_lossy(bytes).into_owned();
            Ok(CellValue::String(s))
        }
        ValueRef::Timestamp(unit, raw) => {
            let ms = match unit {
                TimeUnit::Second => raw.saturating_mul(1_000),
                TimeUnit::Millisecond => raw,
                TimeUnit::Microsecond => raw / 1_000,
                TimeUnit::Nanosecond => raw / 1_000_000,
            };
            Ok(CellValue::TimestampMs(ms))
        }
        ValueRef::List(list_type, idx) => {
            let owned = val.to_owned();
            let _ = (list_type, idx);
            duck_owned_to_cell(owned)
        }
        other => duck_owned_to_cell(other.to_owned()),
    }
}

fn duck_owned_to_cell(val: DuckValue) -> Result<CellValue, String> {
    match val {
        DuckValue::Null => Ok(CellValue::Null),
        DuckValue::Boolean(b) => Ok(CellValue::Bool(b)),
        DuckValue::TinyInt(v) => Ok(CellValue::Int(i64::from(v))),
        DuckValue::SmallInt(v) => Ok(CellValue::Int(i64::from(v))),
        DuckValue::Int(v) => Ok(CellValue::Int(i64::from(v))),
        DuckValue::BigInt(v) => Ok(CellValue::Int(v)),
        DuckValue::HugeInt(v) => Ok(CellValue::Int(v as i64)),
        DuckValue::UTinyInt(v) => Ok(CellValue::Int(i64::from(v))),
        DuckValue::USmallInt(v) => Ok(CellValue::Int(i64::from(v))),
        DuckValue::UInt(v) => Ok(CellValue::Int(i64::from(v))),
        DuckValue::UBigInt(v) => Ok(CellValue::Int(v as i64)),
        DuckValue::Float(v) => Ok(CellValue::Float(f64::from(v))),
        DuckValue::Double(v) => Ok(CellValue::Float(v)),
        DuckValue::Text(s) => Ok(CellValue::String(s)),
        DuckValue::Timestamp(unit, raw) => {
            let ms = match unit {
                TimeUnit::Second => raw.saturating_mul(1_000),
                TimeUnit::Millisecond => raw,
                TimeUnit::Microsecond => raw / 1_000,
                TimeUnit::Nanosecond => raw / 1_000_000,
            };
            Ok(CellValue::TimestampMs(ms))
        }
        DuckValue::List(items) | DuckValue::Array(items) => {
            let converted = items
                .into_iter()
                .map(duck_owned_to_cell)
                .collect::<Result<Vec<_>, _>>()?;
            Ok(CellValue::Array(converted))
        }
        other => Ok(CellValue::String(format!("{other:?}"))),
    }
}

impl Engine for DuckDbEngine {
    fn target(&self) -> Target {
        Target::DuckDB
    }

    fn version(&mut self) -> Result<String, String> {
        self.conn
            .query_row("SELECT version()", [], |row| row.get::<_, String>(0))
            .map_err(|e| format!("duckdb version: {e}"))
    }

    fn reset_and_load(&mut self, events: &[WideEvent]) -> Result<(), String> {
        self.conn
            .execute_batch(
                "DROP TABLE IF EXISTS events;
                 CREATE TABLE events (
                     event_id VARCHAR NOT NULL,
                     timestamp TIMESTAMP NOT NULL,
                     ts BIGINT NOT NULL,
                     service VARCHAR NOT NULL,
                     event_name VARCHAR NOT NULL,
                     level VARCHAR,
                     outcome VARCHAR,
                     duration_ms BIGINT,
                     status_code BIGINT,
                     http_status BIGINT,
                     http_method VARCHAR,
                     http_path VARCHAR,
                     host VARCHAR,
                     region VARCHAR,
                     request_id VARCHAR,
                     trace_id VARCHAR,
                     span_id VARCHAR,
                     incident_id VARCHAR,
                     error_type VARCHAR,
                     error_stack VARCHAR,
                     raw VARCHAR NOT NULL
                 );",
            )
            .map_err(|e| format!("duckdb create table: {e}"))?;

        let mut appender = self
            .conn
            .appender("events")
            .map_err(|e| format!("duckdb appender: {e}"))?;

        for ev in events {
            let ts_str = ev.timestamp.format("%Y-%m-%d %H:%M:%S%.3f").to_string();
            let ts_ms = ev.timestamp.timestamp_millis();
            appender
                .append_row(duckdb::params![
                    &ev.event_id,
                    &ts_str,
                    &ts_ms,
                    &ev.service,
                    &ev.event_name,
                    &ev.level,
                    &ev.outcome,
                    &ev.duration_ms,
                    &ev.status_code,
                    &ev.http_status,
                    &ev.http_method,
                    &ev.http_path,
                    &ev.host,
                    &ev.region,
                    &ev.request_id,
                    &ev.trace_id,
                    &ev.span_id,
                    &ev.incident_id,
                    &ev.error_type,
                    &ev.error_stack,
                    &ev.raw_json,
                ])
                .map_err(|e| format!("duckdb append row: {e}"))?;
        }
        appender
            .flush()
            .map_err(|e| format!("duckdb flush appender: {e}"))?;
        Ok(())
    }

    fn execute(&mut self, plan: &CompiledQuery) -> Result<QueryResult, String> {
        let mut stmt = self
            .conn
            .prepare(&plan.sql)
            .map_err(|e| format!("duckdb prepare failed: {e}\nSQL: {}", plan.sql))?;
        let params: Vec<DuckValue> = plan.parameters.iter().map(bound_to_duck).collect();
        let mut rows_iter = stmt
            .query(params_from_iter(params.iter()))
            .map_err(|e| format!("duckdb execute failed: {e}\nSQL: {}", plan.sql))?;

        let columns = rows_iter
            .as_ref()
            .map(|s| s.column_names())
            .unwrap_or_default();
        let col_count = columns.len();

        let mut out_rows = Vec::new();
        while let Some(row) = rows_iter
            .next()
            .map_err(|e| format!("duckdb next row: {e}"))?
        {
            let mut cells = Vec::with_capacity(col_count);
            for i in 0..col_count {
                let raw = row
                    .get_ref(i)
                    .map_err(|e| format!("duckdb get_ref({i}): {e}"))?;
                cells.push(duck_ref_to_cell(raw)?);
            }
            out_rows.push(cells);
        }

        Ok(QueryResult::from_plan(plan, columns, out_rows))
    }

    fn explain(&mut self, plan: &CompiledQuery) -> Result<String, String> {
        let explain_sql = format!("EXPLAIN {}", plan.sql);
        let mut stmt = self
            .conn
            .prepare(&explain_sql)
            .map_err(|e| format!("duckdb explain prepare: {e}"))?;
        let params: Vec<DuckValue> = plan.parameters.iter().map(bound_to_duck).collect();
        let mut rows = stmt
            .query(params_from_iter(params.iter()))
            .map_err(|e| format!("duckdb explain query: {e}"))?;
        let mut lines = Vec::new();
        while let Some(row) = rows
            .next()
            .map_err(|e| format!("duckdb explain row: {e}"))?
        {
            let val: String = row.get(1).unwrap_or_default();
            lines.push(val);
        }
        Ok(lines.join("\n"))
    }

    fn execute_measured(&mut self, plan: &CompiledQuery) -> Result<MeasuredExecution, String> {
        let mem_before = self.current_memory_bytes();
        let start = Instant::now();
        let res = self.execute(plan)?;
        let elapsed = start.elapsed();
        let mem_after = self.current_memory_bytes();
        let memory_bytes = mem_after.max(mem_before);
        Ok(MeasuredExecution {
            elapsed,
            memory_bytes,
            row_count: res.rows.len(),
        })
    }
}
