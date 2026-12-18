use crate::compare::{CellValue, QueryResult};
use crate::dataset::WideEvent;
use crate::engines::{Engine, MeasuredExecution};
use chrono::{DateTime, NaiveDateTime, Utc};
use lql::{BoundValue, CompiledQuery, Target, ValueType};
use postgres::types::{FromSql, ToSql, Type};
use postgres::{Client, NoTls};
use serde_json::Value as JsonValue;
use std::error::Error;
use std::io::Write;
use std::time::Instant;

pub struct PostgresEngine {
    client: Client,
    fixture_tx_open: bool,
    fixture: Option<(i32, i64)>,
}

impl PostgresEngine {
    pub fn connect(url: &str) -> Result<Self, String> {
        let client = Client::connect(url, NoTls).map_err(|e| format!("postgres connect: {e}"))?;
        Ok(Self {
            client,
            fixture_tx_open: false,
            fixture: None,
        })
    }

    pub fn from_env() -> Result<Self, String> {
        let url = std::env::var("LQL_TEST_POSTGRES_URL")
            .unwrap_or_else(|_| "postgres://lql:lql@127.0.0.1:5432/lql".to_string());
        Self::connect(&url)
    }

    fn fixture_identity(&mut self) -> Result<(i32, i64), String> {
        let row = self
            .client
            .query_one(
                "SELECT pg_backend_pid(), to_regclass('pg_temp.loza_events')::oid::bigint",
                &[],
            )
            .map_err(|e| format!("postgres fixture identity: {e}"))?;
        let backend = row.get(0);
        let oid: Option<i64> = row.get(1);
        oid.map(|oid| (backend, oid))
            .ok_or_else(|| "postgres temporary fixture is missing".to_string())
    }

    fn require_fixture(&mut self) -> Result<(), String> {
        let expected = self
            .fixture
            .ok_or_else(|| "postgres temporary fixture has not been loaded".to_string())?;
        if self.fixture_identity()? != expected {
            return Err("postgres temporary fixture identity changed".to_string());
        }
        Ok(())
    }

    fn execute_in_fixture(&mut self, plan: &CompiledQuery) -> Result<QueryResult, String> {
        let stmt = self
            .client
            .prepare(&plan.sql)
            .map_err(|e| format!("postgres prepare failed: {e}\nSQL: {}", plan.sql))?;
        let param_types = stmt.params();
        let owned_params: Vec<Box<dyn ToSql + Sync>> = plan
            .parameters
            .iter()
            .enumerate()
            .map(|(i, p)| {
                let pg_ty = param_types.get(i).unwrap_or(&Type::TEXT);
                bind_param_for_pg(p, pg_ty)
            })
            .collect();
        let param_refs: Vec<&(dyn ToSql + Sync)> =
            owned_params.iter().map(|b| b.as_ref()).collect();

        let rows = self
            .client
            .query(&stmt, &param_refs)
            .map_err(|e| format!("postgres execute failed: {e}\nSQL: {}", plan.sql))?;

        let columns: Vec<String> = stmt
            .columns()
            .iter()
            .map(|c| c.name().to_string())
            .collect();
        let mut out_rows = Vec::with_capacity(rows.len());
        for row in &rows {
            let mut cells = Vec::with_capacity(columns.len());
            for i in 0..columns.len() {
                cells.push(pg_cell(row, i)?);
            }
            out_rows.push(cells);
        }

        Ok(QueryResult::from_plan(plan, columns, out_rows))
    }

    fn backend_memory_bytes(&mut self) -> u64 {
        self.client
            .query_one(
                "SELECT COALESCE(SUM(used_bytes), 0)::BIGINT FROM pg_backend_memory_contexts",
                &[],
            )
            .ok()
            .and_then(|row| row.try_get::<_, i64>(0).ok())
            .map(|v| v.max(0) as u64)
            .unwrap_or(0)
    }
}

/// Minimal PostgreSQL binary `NUMERIC` codec (base-10000 digits) so `SUM(bigint)`,
/// `AVG(bigint)`, and `NUMERIC` bind parameters work without extra crate dependencies.
#[derive(Debug)]
struct PgNumeric(f64, Option<i64>);

impl PgNumeric {
    fn from_f64(val: f64) -> Self {
        let exact = if val.fract() == 0.0 && val.abs() < (i64::MAX as f64) {
            Some(val as i64)
        } else {
            None
        };
        Self(val, exact)
    }
}

impl ToSql for PgNumeric {
    fn to_sql(
        &self,
        _ty: &Type,
        out: &mut postgres::types::private::BytesMut,
    ) -> Result<postgres::types::IsNull, Box<dyn Error + Sync + Send>> {
        let mut val = self.0;
        let sign: u16 = if val.is_nan() {
            out.extend_from_slice(&0u16.to_be_bytes());
            out.extend_from_slice(&0i16.to_be_bytes());
            out.extend_from_slice(&0xC000u16.to_be_bytes());
            out.extend_from_slice(&0u16.to_be_bytes());
            return Ok(postgres::types::IsNull::No);
        } else if val < 0.0 {
            val = -val;
            0x4000
        } else {
            0x0000
        };

        // Scale to 4 decimal places (1 base-10000 fractional group)
        let scaled = (val * 10_000.0).round() as u128;
        if scaled == 0 {
            out.extend_from_slice(&0u16.to_be_bytes());
            out.extend_from_slice(&0i16.to_be_bytes());
            out.extend_from_slice(&0u16.to_be_bytes());
            out.extend_from_slice(&0u16.to_be_bytes());
            return Ok(postgres::types::IsNull::No);
        }
        let frac = (scaled % 10_000) as i16;
        let mut int_part = scaled / 10_000;
        let mut int_digits = Vec::new();
        while int_part > 0 {
            int_digits.push((int_part % 10_000) as i16);
            int_part /= 10_000;
        }
        int_digits.reverse();

        let (digits, weight, dscale): (Vec<i16>, i16, u16) = if frac == 0 {
            let w = (int_digits.len() as i16) - 1;
            (int_digits, w, 0)
        } else if int_digits.is_empty() {
            (vec![frac], -1, 4)
        } else {
            let w = (int_digits.len() as i16) - 1;
            int_digits.push(frac);
            (int_digits, w, 4)
        };

        out.extend_from_slice(&(digits.len() as u16).to_be_bytes());
        out.extend_from_slice(&weight.to_be_bytes());
        out.extend_from_slice(&sign.to_be_bytes());
        out.extend_from_slice(&dscale.to_be_bytes());
        for d in digits {
            out.extend_from_slice(&d.to_be_bytes());
        }
        Ok(postgres::types::IsNull::No)
    }

    fn accepts(ty: &Type) -> bool {
        *ty == Type::NUMERIC
    }

    postgres::types::to_sql_checked!();
}

impl<'a> FromSql<'a> for PgNumeric {
    fn from_sql(_ty: &Type, raw: &'a [u8]) -> Result<Self, Box<dyn Error + Sync + Send>> {
        if raw.len() < 8 {
            return Err("invalid pg numeric header".into());
        }
        let ndigits = u16::from_be_bytes([raw[0], raw[1]]) as usize;
        let weight = i16::from_be_bytes([raw[2], raw[3]]);
        let sign = u16::from_be_bytes([raw[4], raw[5]]);
        let dscale = u16::from_be_bytes([raw[6], raw[7]]);
        if sign == 0xC000 {
            return Ok(PgNumeric(f64::NAN, None));
        }
        if raw.len() < 8 + ndigits * 2 {
            return Err("truncated pg numeric digits".into());
        }
        let mut val = 0.0f64;
        for i in 0..ndigits {
            let d = i16::from_be_bytes([raw[8 + i * 2], raw[9 + i * 2]]) as f64;
            let exp = (weight as i32) - (i as i32);
            val += d * 10_000f64.powi(exp);
        }
        if sign == 0x4000 {
            val = -val;
        }
        let exact_int = if dscale == 0 && val.fract() == 0.0 && val.abs() < (i64::MAX as f64) {
            Some(val as i64)
        } else {
            None
        };
        Ok(PgNumeric(val, exact_int))
    }

    fn accepts(ty: &Type) -> bool {
        *ty == Type::NUMERIC
    }
}

/// Wrapper for PostgreSQL `regtype` (returned by `pg_typeof(...)`).
struct PgRegType(String);

impl<'a> FromSql<'a> for PgRegType {
    fn from_sql(_ty: &Type, raw: &'a [u8]) -> Result<Self, Box<dyn Error + Sync + Send>> {
        if raw.len() == 4 {
            let oid = u32::from_be_bytes([raw[0], raw[1], raw[2], raw[3]]);
            Ok(PgRegType(format!("oid({oid})")))
        } else {
            Ok(PgRegType(String::from_utf8_lossy(raw).into_owned()))
        }
    }

    fn accepts(ty: &Type) -> bool {
        *ty == Type::REGTYPE || ty.name() == "regtype"
    }
}

fn bind_param_for_pg(param: &BoundValue, pg_type: &Type) -> Box<dyn ToSql + Sync> {
    if param.value.is_null() {
        return match *pg_type {
            Type::BOOL => Box::new(Option::<bool>::None),
            Type::INT4 => Box::new(Option::<i32>::None),
            Type::INT8 => Box::new(Option::<i64>::None),
            Type::FLOAT8 => Box::new(Option::<f64>::None),
            Type::TIMESTAMP => Box::new(Option::<NaiveDateTime>::None),
            _ => Box::new(Option::<String>::None),
        };
    }
    match *pg_type {
        Type::BOOL => Box::new(param.value.as_bool().unwrap_or(false)),
        Type::INT2 => Box::new(
            param
                .value
                .as_i64()
                .or_else(|| param.value.as_f64().map(|f| f as i64))
                .unwrap_or(0) as i16,
        ),
        Type::INT4 => Box::new(
            param
                .value
                .as_i64()
                .or_else(|| param.value.as_f64().map(|f| f as i64))
                .unwrap_or(0) as i32,
        ),
        Type::INT8 => Box::new(
            param
                .value
                .as_i64()
                .or_else(|| param.value.as_u64().map(|u| u as i64))
                .or_else(|| param.value.as_f64().map(|f| f as i64))
                .unwrap_or(0),
        ),
        Type::FLOAT4 => Box::new(param.value.as_f64().unwrap_or(0.0) as f32),
        Type::FLOAT8 => Box::new(param.value.as_f64().unwrap_or(0.0)),
        Type::NUMERIC => Box::new(PgNumeric::from_f64(param.value.as_f64().unwrap_or(0.0))),
        Type::TIMESTAMP => {
            if let Some(s) = param.value.as_str() {
                if let Some(ms) = CellValue::parse_timestamp_ms(s) {
                    if let Some(dt) = DateTime::<Utc>::from_timestamp_millis(ms) {
                        return Box::new(dt.naive_utc());
                    }
                }
            }
            Box::new(param.value.as_str().unwrap_or_default().to_string())
        }
        Type::TIMESTAMPTZ => {
            if let Some(s) = param.value.as_str() {
                if let Some(ms) = CellValue::parse_timestamp_ms(s) {
                    if let Some(dt) = DateTime::<Utc>::from_timestamp_millis(ms) {
                        return Box::new(dt);
                    }
                }
            }
            Box::new(param.value.as_str().unwrap_or_default().to_string())
        }
        _ => match (&param.logical_type, &param.value) {
            (ValueType::Bool, JsonValue::Bool(b)) => Box::new(*b),
            (ValueType::Int | ValueType::Duration, JsonValue::Number(n)) => {
                Box::new(n.as_i64().unwrap_or(0))
            }
            (ValueType::Float | ValueType::Decimal, JsonValue::Number(n)) => {
                Box::new(n.as_f64().unwrap_or(0.0))
            }
            (_, JsonValue::String(s)) => Box::new(s.clone()),
            (_, other) => Box::new(other.to_string()),
        },
    }
}

fn pg_cell(row: &postgres::Row, idx: usize) -> Result<CellValue, String> {
    let col = &row.columns()[idx];
    let ty = col.type_();
    match *ty {
        Type::BOOL => Ok(row
            .try_get::<_, Option<bool>>(idx)
            .map_err(|e| format!("pg bool col {idx}: {e}"))?
            .map_or(CellValue::Null, CellValue::Bool)),
        Type::INT2 => Ok(row
            .try_get::<_, Option<i16>>(idx)
            .map_err(|e| format!("pg int2 col {idx}: {e}"))?
            .map_or(CellValue::Null, |v| CellValue::Int(i64::from(v)))),
        Type::INT4 => Ok(row
            .try_get::<_, Option<i32>>(idx)
            .map_err(|e| format!("pg int4 col {idx}: {e}"))?
            .map_or(CellValue::Null, |v| CellValue::Int(i64::from(v)))),
        Type::INT8 => Ok(row
            .try_get::<_, Option<i64>>(idx)
            .map_err(|e| format!("pg int8 col {idx}: {e}"))?
            .map_or(CellValue::Null, CellValue::Int)),
        Type::FLOAT4 => Ok(row
            .try_get::<_, Option<f32>>(idx)
            .map_err(|e| format!("pg float4 col {idx}: {e}"))?
            .map_or(CellValue::Null, |v| CellValue::Float(f64::from(v)))),
        Type::FLOAT8 => Ok(row
            .try_get::<_, Option<f64>>(idx)
            .map_err(|e| format!("pg float8 col {idx}: {e}"))?
            .map_or(CellValue::Null, CellValue::Float)),
        Type::NUMERIC => Ok(row
            .try_get::<_, Option<PgNumeric>>(idx)
            .map_err(|e| format!("pg numeric col {idx}: {e}"))?
            .map_or(CellValue::Null, |n| match n.1 {
                Some(i) => CellValue::Int(i),
                None => CellValue::Float(n.0),
            })),
        Type::TIMESTAMP => Ok(row
            .try_get::<_, Option<NaiveDateTime>>(idx)
            .map_err(|e| format!("pg timestamp col {idx}: {e}"))?
            .map_or(CellValue::Null, |dt| {
                CellValue::TimestampMs(dt.and_utc().timestamp_millis())
            })),
        Type::TIMESTAMPTZ => Ok(row
            .try_get::<_, Option<DateTime<Utc>>>(idx)
            .map_err(|e| format!("pg timestamptz col {idx}: {e}"))?
            .map_or(CellValue::Null, |dt| {
                CellValue::TimestampMs(dt.timestamp_millis())
            })),
        Type::TEXT_ARRAY | Type::VARCHAR_ARRAY => Ok(row
            .try_get::<_, Option<Vec<Option<String>>>>(idx)
            .map_err(|e| format!("pg text[] col {idx}: {e}"))?
            .map_or(CellValue::Null, |items| {
                CellValue::Array(
                    items
                        .into_iter()
                        .map(|s| s.map_or(CellValue::Null, CellValue::String))
                        .collect(),
                )
            })),
        Type::REGTYPE => Ok(row
            .try_get::<_, Option<PgRegType>>(idx)
            .map_err(|e| format!("pg regtype col {idx}: {e}"))?
            .map_or(CellValue::Null, |t| CellValue::String(t.0))),
        _ => Ok(row
            .try_get::<_, Option<String>>(idx)
            .map_err(|e| format!("pg text col {idx} (type {}): {e}", ty.name()))?
            .map_or(CellValue::Null, CellValue::String)),
    }
}

fn csv_escape(s: &str, buf: &mut String) {
    buf.push('"');
    for ch in s.chars() {
        if ch == '"' {
            buf.push_str("\"\"");
        } else {
            buf.push(ch);
        }
    }
    buf.push('"');
}

fn push_opt_str(opt: &Option<String>, buf: &mut String) {
    match opt {
        Some(s) => csv_escape(s, buf),
        None => buf.push_str("\\N"),
    }
}

fn push_opt_i64(opt: Option<i64>, buf: &mut String) {
    match opt {
        Some(v) => buf.push_str(&v.to_string()),
        None => buf.push_str("\\N"),
    }
}

impl Engine for PostgresEngine {
    fn target(&self) -> Target {
        Target::PostgreSQL
    }

    fn version(&mut self) -> Result<String, String> {
        self.client
            .query_one("SHOW server_version", &[])
            .map_err(|e| format!("postgres version: {e}"))
            .and_then(|row| row.try_get::<_, String>(0).map_err(|e| e.to_string()))
    }

    fn reset_and_load(&mut self, events: &[WideEvent]) -> Result<(), String> {
        self.fixture = None;
        // Roll back only our own dataset transaction. Until then it pins the backend,
        // keeps the temp relation live, and excludes the persistent search path.
        if self.fixture_tx_open {
            self.client
                .batch_execute("ROLLBACK")
                .map_err(|e| format!("postgres fixture rollback: {e}"))?;
            self.fixture_tx_open = false;
        }
        self.client
            .batch_execute("BEGIN")
            .map_err(|e| format!("postgres fixture begin: {e}"))?;
        self.fixture_tx_open = true;
        self.client
            .batch_execute(
                "SET LOCAL search_path TO pg_temp, pg_catalog;
                 CREATE TEMPORARY TABLE loza_events (
                     event_id TEXT NOT NULL,
                     timestamp TIMESTAMP NOT NULL,
                     ts TIMESTAMP NOT NULL,
                     service TEXT NOT NULL,
                     event_name TEXT NOT NULL,
                     level TEXT,
                     outcome TEXT,
                     duration_ms BIGINT,
                     status_code BIGINT,
                     http_status BIGINT,
                     http_method TEXT,
                     http_path TEXT,
                     host TEXT,
                     region TEXT,
                     request_id TEXT,
                     trace_id TEXT,
                     span_id TEXT,
                     incident_id TEXT,
                     raw TEXT NOT NULL
                 ) ON COMMIT DROP;",
            )
            .map_err(|e| format!("postgres create table: {e}"))?;

        let mut writer = self
            .client
            .copy_in(
                "COPY pg_temp.loza_events (
                    event_id, timestamp, ts, service, event_name, level, outcome,
                    duration_ms, status_code, http_status, http_method, http_path,
                    host, region, request_id, trace_id, span_id, incident_id, raw
                 ) FROM STDIN WITH (FORMAT csv, NULL '\\N')",
            )
            .map_err(|e| format!("postgres copy_in start: {e}"))?;

        let mut line = String::with_capacity(1024);
        for ev in events {
            line.clear();
            csv_escape(&ev.event_id, &mut line);
            line.push(',');
            let ts_formatted = ev.timestamp.format("%Y-%m-%d %H:%M:%S%.3f").to_string();
            line.push_str(&ts_formatted);
            line.push(',');
            line.push_str(&ts_formatted);
            line.push(',');
            csv_escape(&ev.service, &mut line);
            line.push(',');
            csv_escape(&ev.event_name, &mut line);
            line.push(',');
            push_opt_str(&ev.level, &mut line);
            line.push(',');
            push_opt_str(&ev.outcome, &mut line);
            line.push(',');
            push_opt_i64(ev.duration_ms, &mut line);
            line.push(',');
            push_opt_i64(ev.status_code, &mut line);
            line.push(',');
            push_opt_i64(ev.http_status, &mut line);
            line.push(',');
            push_opt_str(&ev.http_method, &mut line);
            line.push(',');
            push_opt_str(&ev.http_path, &mut line);
            line.push(',');
            push_opt_str(&ev.host, &mut line);
            line.push(',');
            push_opt_str(&ev.region, &mut line);
            line.push(',');
            push_opt_str(&ev.request_id, &mut line);
            line.push(',');
            push_opt_str(&ev.trace_id, &mut line);
            line.push(',');
            push_opt_str(&ev.span_id, &mut line);
            line.push(',');
            push_opt_str(&ev.incident_id, &mut line);
            line.push(',');
            csv_escape(&ev.raw_json, &mut line);
            line.push('\n');
            writer
                .write_all(line.as_bytes())
                .map_err(|e| format!("postgres copy_in write: {e}"))?;
        }
        writer
            .finish()
            .map_err(|e| format!("postgres copy_in finish: {e}"))?;
        self.client
            .batch_execute("ANALYZE pg_temp.loza_events;")
            .map_err(|e| format!("postgres analyze: {e}"))?;
        self.fixture = Some(self.fixture_identity()?);
        Ok(())
    }

    fn execute(&mut self, plan: &CompiledQuery) -> Result<QueryResult, String> {
        self.require_fixture()?;
        self.execute_in_fixture(plan)
    }

    fn explain(&mut self, plan: &CompiledQuery) -> Result<String, String> {
        self.require_fixture()?;
        let explain_sql = format!("EXPLAIN (FORMAT TEXT) {}", plan.sql);
        let stmt = self
            .client
            .prepare(&explain_sql)
            .map_err(|e| format!("postgres explain prepare: {e}"))?;
        let param_types = stmt.params();
        let owned_params: Vec<Box<dyn ToSql + Sync>> = plan
            .parameters
            .iter()
            .enumerate()
            .map(|(i, p)| {
                let pg_ty = param_types.get(i).unwrap_or(&Type::TEXT);
                bind_param_for_pg(p, pg_ty)
            })
            .collect();
        let param_refs: Vec<&(dyn ToSql + Sync)> =
            owned_params.iter().map(|b| b.as_ref()).collect();
        let rows = self
            .client
            .query(&stmt, &param_refs)
            .map_err(|e| format!("postgres explain execute: {e}"))?;
        let lines: Vec<String> = rows
            .iter()
            .filter_map(|r| r.try_get::<_, String>(0).ok())
            .collect();
        Ok(lines.join("\n"))
    }

    fn execute_measured(&mut self, plan: &CompiledQuery) -> Result<MeasuredExecution, String> {
        self.require_fixture()?;
        let start = Instant::now();
        let res = self.execute_in_fixture(plan)?;
        let elapsed = start.elapsed();
        let memory_bytes = self.backend_memory_bytes();
        Ok(MeasuredExecution {
            elapsed,
            memory_bytes,
            row_count: res.rows.len(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn postgres_fixture_loss_never_reads_a_persistent_namesake() {
        let mut engine = PostgresEngine::from_env().expect("connect to local test PostgreSQL");
        let plan = lql::render_query(
            "from events | project event_id | limit 1",
            Target::PostgreSQL,
        )
        .expect("compile fixture probe");
        assert!(engine.execute(&plan).is_err());

        let test_rows = crate::dataset::generate_wide_events(1, 19);
        engine.reset_and_load(&test_rows).expect("first fixture");
        engine.reset_and_load(&test_rows).expect("fresh fixture");
        assert_eq!(engine.execute(&plan).unwrap().rows.len(), 1);

        // The new schema is inside the adapter's open transaction and is rolled
        // back. It acts as a visible fallback without touching any existing schema.
        let mut random = [0u8; 16];
        getrandom::fill(&mut random).expect("test schema entropy");
        let schema = format!("lql_probe_{:032x}", u128::from_be_bytes(random));
        engine
            .client
            .batch_execute(&format!(
                "CREATE SCHEMA {schema};
                 CREATE TABLE {schema}.loza_events (event_id TEXT NOT NULL);
                 INSERT INTO {schema}.loza_events VALUES ('not-fixture');
                 SET LOCAL search_path TO pg_temp, {schema}, pg_catalog;
                 DROP TABLE pg_temp.loza_events;"
            ))
            .expect("simulate loss with a transaction-local namesake");
        let sentinel: String = engine
            .client
            .query_one("SELECT event_id FROM loza_events", &[])
            .unwrap()
            .get(0);
        assert_eq!(sentinel, "not-fixture");

        for result in [
            engine.execute(&plan).unwrap_err(),
            engine.explain(&plan).unwrap_err(),
            engine.execute_measured(&plan).unwrap_err(),
        ] {
            assert!(result.contains("temporary fixture is missing"), "{result}");
        }
        engine
            .client
            .batch_execute("ROLLBACK")
            .expect("discard test fixture and fallback schema");
    }
}
