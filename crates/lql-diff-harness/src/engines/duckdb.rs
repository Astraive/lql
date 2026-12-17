use crate::corpus::LozaEventRow;
use crate::engines::EngineDriver;
use crate::normalize::{format_utc, NormValue, QueryResult};
use chrono::DateTime;
use duckdb::types::{TimeUnit, Value as DuckValue};
use duckdb::{params_from_iter, Connection};
use lql::{BoundValue, CompiledQuery, Target, ValueType};
use serde_json::Value as JsonValue;

pub struct DuckDbDriver {
    conn: Connection,
}

impl DuckDbDriver {
    pub fn new_in_memory() -> Result<Self, String> {
        let conn = Connection::open_in_memory()
            .map_err(|e| format!("failed to open in-memory DuckDB: {}", e))?;
        conn.execute_batch("SET TimeZone = 'UTC';")
            .map_err(|e| format!("failed to set DuckDB UTC timezone: {}", e))?;
        Ok(Self { conn })
    }
}

impl EngineDriver for DuckDbDriver {
    fn target(&self) -> Target {
        Target::DuckDB
    }

    fn name(&self) -> &'static str {
        "duckdb"
    }

    fn seed_loza_events(&mut self, rows: &[LozaEventRow]) -> Result<(), String> {
        self.conn
            .execute_batch(
                r#"
                DROP TABLE IF EXISTS events;
                CREATE TABLE events (
                    event_id VARCHAR NOT NULL,
                    event_name VARCHAR NOT NULL,
                    timestamp TIMESTAMP NOT NULL,
                    ts TIMESTAMP NOT NULL,
                    service VARCHAR NOT NULL,
                    level VARCHAR,
                    outcome VARCHAR,
                    duration_ms BIGINT,
                    region VARCHAR,
                    host VARCHAR,
                    http_method VARCHAR,
                    http_path VARCHAR,
                    http_status BIGINT,
                    status_code BIGINT,
                    error_type VARCHAR,
                    error_stack VARCHAR,
                    incident_id VARCHAR,
                    request_id VARCHAR,
                    trace_id VARCHAR,
                    span_id VARCHAR,
                    raw VARCHAR NOT NULL
                );
                "#,
            )
            .map_err(|e| format!("DuckDB DDL error: {}", e))?;

        let mut stmt = self
            .conn
            .prepare(
                r#"
                INSERT INTO events (
                    event_id, event_name, timestamp, ts, service, level, outcome,
                    duration_ms, region, host, http_method, http_path,
                    http_status, status_code, error_type, error_stack,
                    incident_id, request_id, trace_id, span_id, raw
                ) VALUES (?, ?, CAST(? AS TIMESTAMP), CAST(? AS TIMESTAMP), ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                "#,
            )
            .map_err(|e| format!("DuckDB prepare insert error: {}", e))?;

        for row in rows {
            let raw_json = serde_json::to_string(&row.raw)
                .map_err(|e| format!("failed to serialize raw JSON: {}", e))?;
            let ts = row.timestamp.trim_end_matches('Z');
            let error_type = row
                .raw
                .get("error")
                .and_then(|e| e.get("type"))
                .and_then(JsonValue::as_str);
            let error_stack = row
                .raw
                .get("error")
                .and_then(|e| e.get("stack"))
                .and_then(JsonValue::as_str);
            stmt.execute(duckdb::params![
                row.event_id,
                row.event_name,
                ts,
                ts,
                row.service,
                row.level,
                row.outcome,
                row.duration_ms,
                row.region,
                row.host,
                row.http_method,
                row.http_path,
                row.http_status,
                row.status_code,
                error_type,
                error_stack,
                row.incident_id,
                row.request_id,
                row.trace_id,
                row.span_id,
                raw_json,
            ])
            .map_err(|e| format!("DuckDB insert error for {}: {}", row.event_id, e))?;
        }
        Ok(())
    }

    fn execute_plan(&mut self, plan: &CompiledQuery) -> Result<QueryResult, String> {
        let mut stmt = self
            .conn
            .prepare(&plan.sql)
            .map_err(|e| format!("DuckDB prepare error: {}", e))?;

        let bind_values: Vec<DuckValue> = plan.parameters.iter().map(bound_to_duck_value).collect();

        let mut rows_cursor = stmt
            .query(params_from_iter(bind_values.iter()))
            .map_err(|e| format!("DuckDB execution error: {}", e))?;

        let col_count = rows_cursor.as_ref().map(|s| s.column_count()).unwrap_or(0);
        let mut columns = Vec::with_capacity(col_count);
        let mut column_types = Vec::with_capacity(col_count);
        if let Some(stmt_ref) = rows_cursor.as_ref() {
            for i in 0..col_count {
                columns.push(
                    stmt_ref
                        .column_name(i)
                        .map(|s| s.to_string())
                        .unwrap_or_else(|_| format!("col_{}", i)),
                );
                column_types.push(format!("{:?}", stmt_ref.column_type(i)));
            }
        }

        let mut out_rows = Vec::new();
        while let Some(row) = rows_cursor
            .next()
            .map_err(|e| format!("DuckDB row fetch error: {}", e))?
        {
            let mut norm_row = Vec::with_capacity(col_count);
            for i in 0..col_count {
                let val: DuckValue = row
                    .get(i)
                    .map_err(|e| format!("DuckDB column {} decode error: {}", i, e))?;
                norm_row.push(duck_value_to_norm(val));
            }
            out_rows.push(norm_row);
        }

        Ok(QueryResult {
            columns,
            column_types,
            rows: out_rows,
        })
    }
}

fn bound_to_duck_value(param: &BoundValue) -> DuckValue {
    match &param.value {
        JsonValue::Null => DuckValue::Null,
        JsonValue::Bool(b) => DuckValue::Boolean(*b),
        JsonValue::Number(n) => {
            if matches!(param.logical_type, ValueType::Float | ValueType::Decimal) {
                DuckValue::Double(n.as_f64().unwrap_or(0.0))
            } else if let Some(i) = n.as_i64() {
                DuckValue::BigInt(i)
            } else if let Some(u) = n.as_u64() {
                DuckValue::UBigInt(u)
            } else {
                DuckValue::Double(n.as_f64().unwrap_or(0.0))
            }
        }
        JsonValue::String(s) => DuckValue::Text(s.clone()),
        other => DuckValue::Text(other.to_string()),
    }
}

fn duck_value_to_norm(val: DuckValue) -> NormValue {
    match val {
        DuckValue::Null => NormValue::Null,
        DuckValue::Boolean(b) => NormValue::Bool(b),
        DuckValue::TinyInt(v) => NormValue::Int(v as i64),
        DuckValue::SmallInt(v) => NormValue::Int(v as i64),
        DuckValue::Int(v) => NormValue::Int(v as i64),
        DuckValue::BigInt(v) => NormValue::Int(v),
        DuckValue::HugeInt(v) => NormValue::Int(v as i64),
        DuckValue::UTinyInt(v) => NormValue::Int(v as i64),
        DuckValue::USmallInt(v) => NormValue::Int(v as i64),
        DuckValue::UInt(v) => NormValue::Int(v as i64),
        DuckValue::UBigInt(v) => NormValue::Int(v as i64),
        DuckValue::Float(v) => NormValue::Float(v as f64),
        DuckValue::Double(v) => NormValue::Float(v),
        DuckValue::Decimal(d) => {
            let s = d.to_string();
            s.parse::<f64>()
                .map(NormValue::Float)
                .unwrap_or(NormValue::String(s))
        }
        DuckValue::Text(s) => NormValue::String(s),
        DuckValue::Timestamp(unit, raw) => {
            let dt = match unit {
                TimeUnit::Second => DateTime::from_timestamp(raw, 0),
                TimeUnit::Millisecond => DateTime::from_timestamp_millis(raw),
                TimeUnit::Microsecond => DateTime::from_timestamp_micros(raw),
                TimeUnit::Nanosecond => Some(DateTime::from_timestamp_nanos(raw)),
            };
            match dt {
                Some(dt) => NormValue::Timestamp(format_utc(dt)),
                None => NormValue::String(format!("ts:{}", raw)),
            }
        }
        DuckValue::List(items) | DuckValue::Array(items) => {
            NormValue::Array(items.into_iter().map(duck_value_to_norm).collect())
        }
        other => NormValue::String(format!("{:?}", other)),
    }
}
