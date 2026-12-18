use crate::corpus::LozaEventRow;
use crate::engines::EngineDriver;
use crate::normalize::{format_utc, NormValue, QueryResult};
use chrono::{DateTime, NaiveDateTime, Utc};
use lql::{BoundValue, CompiledQuery, Target, ValueType};
use postgres::types::{FromSql, ToSql, Type};
use postgres::{Client, NoTls, Row};
use rust_decimal::prelude::ToPrimitive;
use rust_decimal::Decimal;
use serde_json::Value as JsonValue;
use std::collections::HashMap;
use std::error::Error;

struct PgRegtype(u32);

impl<'a> FromSql<'a> for PgRegtype {
    fn from_sql(_ty: &Type, raw: &'a [u8]) -> Result<Self, Box<dyn Error + Sync + Send>> {
        if raw.len() != 4 {
            return Err(format!("invalid regtype binary length: {}", raw.len()).into());
        }
        Ok(PgRegtype(u32::from_be_bytes([
            raw[0], raw[1], raw[2], raw[3],
        ])))
    }

    fn accepts(ty: &Type) -> bool {
        *ty == Type::REGTYPE || *ty == Type::OID
    }
}

pub struct PostgresDriver {
    client: Client,
    oid_names: HashMap<u32, String>,
}

impl PostgresDriver {
    pub fn connect(url: &str) -> Result<Self, String> {
        let mut client =
            Client::connect(url, NoTls).map_err(|e| format!("PostgreSQL connect error: {}", e))?;
        client
            .batch_execute("SET TIME ZONE 'UTC';")
            .map_err(|e| format!("PostgreSQL SET TIME ZONE error: {}", e))?;

        let mut oid_names = HashMap::new();
        if let Ok(rows) = client.query("SELECT oid::oid, format_type(oid, NULL) FROM pg_type", &[])
        {
            for row in rows {
                if let (Ok(oid), Ok(name)) = (row.try_get::<_, u32>(0), row.try_get::<_, String>(1))
                {
                    oid_names.insert(oid, name);
                }
            }
        }
        Ok(Self { client, oid_names })
    }
}

impl EngineDriver for PostgresDriver {
    fn target(&self) -> Target {
        Target::PostgreSQL
    }

    fn name(&self) -> &'static str {
        "postgresql"
    }

    fn seed_loza_events(&mut self, rows: &[LozaEventRow]) -> Result<(), String> {
        self.client
            .batch_execute(
                r#"
                DROP TABLE IF EXISTS loza_events;
                CREATE TABLE loza_events (
                    event_id TEXT NOT NULL,
                    event_name TEXT NOT NULL,
                    timestamp TIMESTAMP NOT NULL,
                    ts TIMESTAMP NOT NULL,
                    service TEXT NOT NULL,
                    level TEXT,
                    outcome TEXT,
                    duration_ms BIGINT,
                    region TEXT,
                    host TEXT,
                    http_method TEXT,
                    http_path TEXT,
                    http_status BIGINT,
                    status_code BIGINT,
                    incident_id TEXT,
                    request_id TEXT,
                    trace_id TEXT,
                    span_id TEXT,
                    error_type TEXT,
                    error_stack TEXT,
                    raw TEXT NOT NULL
                );
                "#,
            )
            .map_err(|e| format!("PostgreSQL DDL error: {}", e))?;

        let stmt = self
            .client
            .prepare(
                r#"
                INSERT INTO loza_events (
                    event_id, event_name, timestamp, ts, service, level, outcome,
                    duration_ms, region, host, http_method, http_path,
                    http_status, status_code, incident_id, request_id,
                    trace_id, span_id, error_type, error_stack, raw
                ) VALUES (
                    $1, $2, $3, $4, $5, $6, $7,
                    $8, $9, $10, $11, $12,
                    $13, $14, $15, $16,
                    $17, $18, $19, $20, $21
                )
                "#,
            )
            .map_err(|e| format!("PostgreSQL prepare insert error: {}", e))?;

        for row in rows {
            let raw_json = serde_json::to_string(&row.raw)
                .map_err(|e| format!("failed to serialize raw JSON: {}", e))?;
            let dt = DateTime::parse_from_rfc3339(&row.timestamp)
                .map_err(|e| format!("invalid timestamp '{}': {}", row.timestamp, e))?
                .naive_utc();
            let error_type: Option<&str> = row
                .raw
                .get("error")
                .and_then(|e| e.get("type"))
                .and_then(|v| v.as_str());
            let error_stack: Option<&str> = row
                .raw
                .get("error")
                .and_then(|e| e.get("stack"))
                .and_then(|v| v.as_str());

            self.client
                .execute(
                    &stmt,
                    &[
                        &row.event_id,
                        &row.event_name,
                        &dt,
                        &dt,
                        &row.service,
                        &row.level,
                        &row.outcome,
                        &row.duration_ms,
                        &row.region,
                        &row.host,
                        &row.http_method,
                        &row.http_path,
                        &row.http_status,
                        &row.status_code,
                        &row.incident_id,
                        &row.request_id,
                        &row.trace_id,
                        &row.span_id,
                        &error_type,
                        &error_stack,
                        &raw_json,
                    ],
                )
                .map_err(|e| format!("PostgreSQL insert error for {}: {}", row.event_id, e))?;
        }
        Ok(())
    }

    fn execute_plan(&mut self, plan: &CompiledQuery) -> Result<QueryResult, String> {
        let param_types: Vec<Type> = plan.parameters.iter().map(bound_to_pg_type).collect();
        let stmt = match self.client.prepare_typed(&plan.sql, &param_types) {
            Ok(s) => s,
            Err(typed_err) => self
                .client
                .prepare(&plan.sql)
                .map_err(|_| format!("PostgreSQL prepare error: {}", typed_err))?,
        };

        let boxed_params: Vec<Box<dyn ToSql + Sync>> = plan
            .parameters
            .iter()
            .enumerate()
            .map(|(idx, p)| bound_to_pg_param(p, stmt.params().get(idx)))
            .collect();
        let param_refs: Vec<&(dyn ToSql + Sync)> =
            boxed_params.iter().map(|b| b.as_ref()).collect();

        let columns: Vec<String> = stmt
            .columns()
            .iter()
            .map(|c| c.name().to_string())
            .collect();
        let column_types: Vec<String> = stmt
            .columns()
            .iter()
            .map(|c| c.type_().name().to_string())
            .collect();

        let rows = self
            .client
            .query(&stmt, &param_refs)
            .map_err(|e| format!("PostgreSQL execution error: {}", e))?;

        let mut out_rows = Vec::with_capacity(rows.len());
        for row in &rows {
            let mut norm_row = Vec::with_capacity(columns.len());
            for (idx, col) in stmt.columns().iter().enumerate() {
                norm_row.push(decode_pg_cell(row, idx, col.type_(), &self.oid_names)?);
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

fn bound_to_pg_type(param: &BoundValue) -> Type {
    match &param.value {
        JsonValue::Null => Type::TEXT,
        JsonValue::Bool(_) => Type::BOOL,
        JsonValue::Number(n) => {
            if matches!(param.logical_type, ValueType::Float | ValueType::Decimal)
                || n.as_i64().is_none()
            {
                Type::FLOAT8
            } else if let Some(i) = n.as_i64() {
                if i32::try_from(i).is_ok() {
                    Type::INT4
                } else {
                    Type::INT8
                }
            } else {
                Type::INT8
            }
        }
        JsonValue::String(_) => Type::TEXT,
        _ => Type::TEXT,
    }
}

fn bound_to_pg_param(param: &BoundValue, expected_ty: Option<&Type>) -> Box<dyn ToSql + Sync> {
    if matches!(param.value, JsonValue::Null) {
        return Box::new(Option::<String>::None);
    }
    if let Some(ty) = expected_ty {
        match *ty {
            Type::INT2 => {
                if let Some(i) = param.value.as_i64() {
                    return Box::new(i as i16);
                }
            }
            Type::INT4 => {
                if let Some(i) = param.value.as_i64() {
                    return Box::new(i as i32);
                }
            }
            Type::INT8 => {
                if let Some(i) = param.value.as_i64() {
                    return Box::new(i);
                }
            }
            Type::FLOAT4 => {
                if let Some(f) = param.value.as_f64() {
                    return Box::new(f as f32);
                }
            }
            Type::FLOAT8 => {
                if let Some(f) = param.value.as_f64() {
                    return Box::new(f);
                }
            }
            Type::NUMERIC => {
                if let Some(s) = param.value.as_str() {
                    if let Ok(d) = s.parse::<Decimal>() {
                        return Box::new(d);
                    }
                } else if let Some(f) = param.value.as_f64() {
                    if let Ok(d) = Decimal::try_from(f) {
                        return Box::new(d);
                    }
                }
            }
            Type::BOOL => {
                if let Some(b) = param.value.as_bool() {
                    return Box::new(b);
                }
            }
            Type::TEXT | Type::VARCHAR | Type::BPCHAR => {
                if let Some(s) = param.value.as_str() {
                    return Box::new(s.to_string());
                }
                return Box::new(param.value.to_string());
            }
            Type::TIMESTAMP => {
                if let Some(s) = param.value.as_str() {
                    if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
                        return Box::new(dt.naive_utc());
                    }
                }
            }
            Type::TIMESTAMPTZ => {
                if let Some(s) = param.value.as_str() {
                    if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
                        return Box::new(dt.with_timezone(&Utc));
                    }
                }
            }
            _ => {}
        }
    }
    match &param.value {
        JsonValue::Null => Box::new(Option::<String>::None),
        JsonValue::Bool(b) => Box::new(*b),
        JsonValue::Number(n) => {
            if matches!(param.logical_type, ValueType::Float | ValueType::Decimal) {
                Box::new(n.as_f64().unwrap_or(0.0))
            } else if let Some(i) = n.as_i64() {
                Box::new(i)
            } else {
                Box::new(n.as_f64().unwrap_or(0.0))
            }
        }
        JsonValue::String(s) => Box::new(s.clone()),
        other => Box::new(other.to_string()),
    }
}

fn decode_pg_cell(
    row: &Row,
    idx: usize,
    ty: &Type,
    oid_names: &HashMap<u32, String>,
) -> Result<NormValue, String> {
    match *ty {
        Type::BOOL => Ok(row
            .try_get::<_, Option<bool>>(idx)
            .map_err(|e| e.to_string())?
            .map(NormValue::Bool)
            .unwrap_or(NormValue::Null)),
        Type::INT2 => Ok(row
            .try_get::<_, Option<i16>>(idx)
            .map_err(|e| e.to_string())?
            .map(|v| NormValue::Int(v as i64))
            .unwrap_or(NormValue::Null)),
        Type::INT4 => Ok(row
            .try_get::<_, Option<i32>>(idx)
            .map_err(|e| e.to_string())?
            .map(|v| NormValue::Int(v as i64))
            .unwrap_or(NormValue::Null)),
        Type::INT8 => Ok(row
            .try_get::<_, Option<i64>>(idx)
            .map_err(|e| e.to_string())?
            .map(NormValue::Int)
            .unwrap_or(NormValue::Null)),
        Type::FLOAT4 => Ok(row
            .try_get::<_, Option<f32>>(idx)
            .map_err(|e| e.to_string())?
            .map(|v| NormValue::Float(v as f64))
            .unwrap_or(NormValue::Null)),
        Type::FLOAT8 => Ok(row
            .try_get::<_, Option<f64>>(idx)
            .map_err(|e| e.to_string())?
            .map(NormValue::Float)
            .unwrap_or(NormValue::Null)),
        Type::NUMERIC => Ok(row
            .try_get::<_, Option<Decimal>>(idx)
            .map_err(|e| e.to_string())?
            .map(|d| {
                d.to_f64()
                    .map(NormValue::Float)
                    .unwrap_or_else(|| NormValue::String(d.to_string()))
            })
            .unwrap_or(NormValue::Null)),
        Type::TIMESTAMP => Ok(row
            .try_get::<_, Option<NaiveDateTime>>(idx)
            .map_err(|e| e.to_string())?
            .map(|dt| NormValue::Timestamp(format_utc(dt.and_utc())))
            .unwrap_or(NormValue::Null)),
        Type::TIMESTAMPTZ => Ok(row
            .try_get::<_, Option<DateTime<Utc>>>(idx)
            .map_err(|e| e.to_string())?
            .map(|dt| NormValue::Timestamp(format_utc(dt)))
            .unwrap_or(NormValue::Null)),
        Type::REGTYPE => Ok(row
            .try_get::<_, Option<PgRegtype>>(idx)
            .map_err(|e| e.to_string())?
            .map(|PgRegtype(oid)| {
                NormValue::String(
                    oid_names
                        .get(&oid)
                        .cloned()
                        .unwrap_or_else(|| format!("oid:{}", oid)),
                )
            })
            .unwrap_or(NormValue::Null)),
        Type::TEXT_ARRAY | Type::VARCHAR_ARRAY => Ok(row
            .try_get::<_, Option<Vec<Option<String>>>>(idx)
            .map_err(|e| e.to_string())?
            .map(|items| {
                NormValue::Array(
                    items
                        .into_iter()
                        .map(|opt| opt.map(NormValue::String).unwrap_or(NormValue::Null))
                        .collect(),
                )
            })
            .unwrap_or(NormValue::Null)),
        Type::TEXT | Type::VARCHAR | Type::BPCHAR | Type::NAME | Type::UNKNOWN => Ok(row
            .try_get::<_, Option<String>>(idx)
            .map_err(|e| e.to_string())?
            .map(NormValue::String)
            .unwrap_or(NormValue::Null)),
        _ => {
            if let Ok(opt) = row.try_get::<_, Option<String>>(idx) {
                Ok(opt.map(NormValue::String).unwrap_or(NormValue::Null))
            } else {
                Err(format!(
                    "PostgreSQL unsupported column type '{}' at index {}",
                    ty.name(),
                    idx
                ))
            }
        }
    }
}
