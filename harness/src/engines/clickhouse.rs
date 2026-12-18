use crate::compare::{CellValue, QueryResult};
use crate::dataset::WideEvent;
use crate::engines::{Engine, MeasuredExecution};
use lql::{BoundValue, CompiledQuery, Target, ValueType};
use reqwest::blocking::Client;
use serde::Deserialize;
use serde_json::{json, Value as JsonValue};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

static QUERY_SEQ: AtomicU64 = AtomicU64::new(1);
static DB_SEQ: AtomicU64 = AtomicU64::new(1);

fn next_isolated_database_name() -> String {
    let ts_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let seq = DB_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("lql_harness_{}_{}_{}", std::process::id(), ts_ms, seq)
}

pub struct ClickHouseEngine {
    base_url: String,
    database_name: String,
    client: Client,
}

#[derive(Debug, Deserialize)]
struct ChColumnMeta {
    name: String,
    #[serde(rename = "type")]
    ch_type: String,
}

#[derive(Debug, Deserialize)]
struct ChJsonCompact {
    meta: Vec<ChColumnMeta>,
    data: Vec<Vec<JsonValue>>,
}

impl ClickHouseEngine {
    pub fn connect(base_url: &str) -> Result<Self, String> {
        let client = Client::builder()
            .timeout(Duration::from_secs(120))
            .build()
            .map_err(|e| format!("clickhouse http client: {e}"))?;
        let trimmed = base_url.trim_end_matches('/').to_string();
        // Verify connectivity
        let resp = client
            .get(format!("{trimmed}/ping"))
            .send()
            .map_err(|e| format!("clickhouse ping ({trimmed}): {e}"))?;
        if !resp.status().is_success() {
            return Err(format!("clickhouse ping returned status {}", resp.status()));
        }
        let database_name = next_isolated_database_name();
        let engine = Self {
            base_url: trimmed,
            database_name,
            client,
        };
        engine.exec_server_ddl(&format!(
            "CREATE DATABASE IF NOT EXISTS `{}`",
            engine.database_name
        ))?;
        Ok(engine)
    }

    pub fn from_env() -> Result<Self, String> {
        let url = std::env::var("LQL_TEST_CLICKHOUSE_URL")
            .unwrap_or_else(|_| "http://127.0.0.1:8123".to_string());
        Self::connect(&url)
    }

    pub fn database_name(&self) -> &str {
        &self.database_name
    }

    fn exec_server_ddl(&self, sql: &str) -> Result<String, String> {
        let resp = self
            .client
            .post(format!("{}/", self.base_url))
            .body(sql.to_string())
            .send()
            .map_err(|e| format!("clickhouse post failed: {e}"))?;
        let status = resp.status();
        let body = resp.text().unwrap_or_default();
        if !status.is_success() {
            return Err(format!("clickhouse error ({status}): {body}\nSQL: {sql}"));
        }
        Ok(body)
    }

    fn exec_db_ddl(&self, sql: &str) -> Result<String, String> {
        let resp = self
            .client
            .post(format!(
                "{}/?database={}",
                self.base_url,
                urlencoding::encode(&self.database_name)
            ))
            .body(sql.to_string())
            .send()
            .map_err(|e| format!("clickhouse post failed: {e}"))?;
        let status = resp.status();
        let body = resp.text().unwrap_or_default();
        if !status.is_success() {
            return Err(format!("clickhouse error ({status}): {body}\nSQL: {sql}"));
        }
        Ok(body)
    }

    fn build_param_url(&self, params: &[BoundValue], extra: &[(&str, &str)]) -> String {
        let mut qs = Vec::with_capacity(1 + params.len() + extra.len());
        qs.push(format!(
            "database={}",
            urlencoding::encode(&self.database_name)
        ));
        for (k, v) in extra {
            qs.push(format!("{k}={}", urlencoding::encode(v)));
        }
        for (idx, param) in params.iter().enumerate() {
            let formatted = format_ch_param(param);
            qs.push(format!("param_p{idx}={}", urlencoding::encode(&formatted)));
        }
        format!("{}/?{}", self.base_url, qs.join("&"))
    }
}

fn format_ch_param(param: &BoundValue) -> String {
    if param.value.is_null() {
        return "\\N".to_string();
    }
    match param.logical_type {
        ValueType::Bool => {
            if param.value.as_bool().unwrap_or(false) {
                "true".to_string()
            } else {
                "false".to_string()
            }
        }
        ValueType::Int | ValueType::Duration => param
            .value
            .as_i64()
            .map(|v| v.to_string())
            .or_else(|| param.value.as_u64().map(|v| v.to_string()))
            .unwrap_or_else(|| "0".to_string()),
        ValueType::Float | ValueType::Decimal => param
            .value
            .as_f64()
            .map(|v| v.to_string())
            .unwrap_or_else(|| "0".to_string()),
        ValueType::Timestamp => {
            let s = param.value.as_str().unwrap_or_default();
            if let Some(ms) = CellValue::parse_timestamp_ms(s) {
                if let Some(dt) = chrono::DateTime::<chrono::Utc>::from_timestamp_millis(ms) {
                    return dt.format("%Y-%m-%d %H:%M:%S%.3f").to_string();
                }
            }
            s.to_string()
        }
        _ => match &param.value {
            JsonValue::String(s) => s.clone(),
            other => other.to_string(),
        },
    }
}

fn unwrap_nullable(ty: &str) -> &str {
    let trimmed = ty.trim();
    if let Some(inner) = trimmed
        .strip_prefix("Nullable(")
        .and_then(|s| s.strip_suffix(')'))
    {
        return unwrap_nullable(inner);
    }
    if let Some(inner) = trimmed
        .strip_prefix("LowCardinality(")
        .and_then(|s| s.strip_suffix(')'))
    {
        return unwrap_nullable(inner);
    }
    trimmed
}

fn ch_json_to_cell(val: &JsonValue, ch_type: &str) -> CellValue {
    if val.is_null() {
        return CellValue::Null;
    }
    let base = unwrap_nullable(ch_type);
    if base == "Bool" {
        return match val {
            JsonValue::Bool(b) => CellValue::Bool(*b),
            JsonValue::Number(n) => CellValue::Bool(n.as_i64().unwrap_or(0) != 0),
            JsonValue::String(s) => CellValue::Bool(s == "true" || s == "1"),
            _ => CellValue::Bool(false),
        };
    }
    if base.starts_with("DateTime") || base == "Date" {
        if let Some(s) = val.as_str() {
            if let Some(ms) = CellValue::parse_timestamp_ms(s) {
                return CellValue::TimestampMs(ms);
            }
        }
    }
    if base.starts_with("Int") || base.starts_with("UInt") {
        // ClickHouse UInt8 is used for boolean expressions like `position(a, b) > 0`
        if let Some(i) = val.as_i64() {
            return CellValue::Int(i);
        }
        if let Some(s) = val.as_str() {
            if let Ok(i) = s.parse::<i64>() {
                return CellValue::Int(i);
            }
            if let Ok(u) = s.parse::<u64>() {
                return CellValue::Int(u as i64);
            }
        }
    }
    if base.starts_with("Float") || base.starts_with("Decimal") {
        if let Some(f) = val.as_f64() {
            return CellValue::Float(f);
        }
        if let Some(s) = val.as_str() {
            if let Ok(f) = s.parse::<f64>() {
                return CellValue::Float(f);
            }
        }
    }
    if let Some(inner_type) = base
        .strip_prefix("Array(")
        .and_then(|s| s.strip_suffix(')'))
    {
        if let Some(arr) = val.as_array() {
            return CellValue::Array(
                arr.iter()
                    .map(|item| ch_json_to_cell(item, inner_type))
                    .collect(),
            );
        }
    }
    match val {
        JsonValue::String(s) => CellValue::String(s.clone()),
        JsonValue::Bool(b) => CellValue::Bool(*b),
        JsonValue::Number(n) => {
            if let Some(i) = n.as_i64() {
                CellValue::Int(i)
            } else {
                CellValue::Float(n.as_f64().unwrap_or(0.0))
            }
        }
        other => CellValue::String(other.to_string()),
    }
}

impl Engine for ClickHouseEngine {
    fn target(&self) -> Target {
        Target::ClickHouse
    }

    fn version(&mut self) -> Result<String, String> {
        let out = self.exec_server_ddl("SELECT version()")?;
        Ok(out.trim().to_string())
    }

    fn reset_and_load(&mut self, events: &[WideEvent]) -> Result<(), String> {
        let db = &self.database_name;
        self.exec_db_ddl(&format!("DROP TABLE IF EXISTS `{db}`.loza_events"))?;
        self.exec_db_ddl(&format!(
            "CREATE TABLE `{db}`.loza_events (
                event_id String,
                timestamp DateTime64(3, 'UTC'),
                ts Int64,
                service String,
                event_name String,
                level Nullable(String),
                outcome Nullable(String),
                duration_ms Nullable(Int64),
                status_code Nullable(Int64),
                http_status Nullable(Int64),
                http_method Nullable(String),
                http_path Nullable(String),
                host Nullable(String),
                region Nullable(String),
                request_id Nullable(String),
                trace_id Nullable(String),
                span_id Nullable(String),
                incident_id Nullable(String),
                raw String
            ) ENGINE = MergeTree()
            ORDER BY (timestamp, event_id)"
        ))?;

        const BATCH_SIZE: usize = 5_000;
        let insert_query = format!("INSERT INTO `{db}`.loza_events FORMAT JSONEachRow");
        let insert_url = format!(
            "{}/?database={}&query={}",
            self.base_url,
            urlencoding::encode(db),
            urlencoding::encode(&insert_query)
        );

        for chunk in events.chunks(BATCH_SIZE) {
            let mut body = String::with_capacity(chunk.len() * 512);
            for ev in chunk {
                let row = json!({
                    "event_id": ev.event_id,
                    "timestamp": ev.timestamp.format("%Y-%m-%d %H:%M:%S%.3f").to_string(),
                    "ts": ev.timestamp.timestamp_millis(),
                    "service": ev.service,
                    "event_name": ev.event_name,
                    "level": ev.level,
                    "outcome": ev.outcome,
                    "duration_ms": ev.duration_ms,
                    "status_code": ev.status_code,
                    "http_status": ev.http_status,
                    "http_method": ev.http_method,
                    "http_path": ev.http_path,
                    "host": ev.host,
                    "region": ev.region,
                    "request_id": ev.request_id,
                    "trace_id": ev.trace_id,
                    "span_id": ev.span_id,
                    "incident_id": ev.incident_id,
                    "raw": ev.raw_json,
                });
                body.push_str(&row.to_string());
                body.push('\n');
            }
            let resp = self
                .client
                .post(&insert_url)
                .body(body)
                .send()
                .map_err(|e| format!("clickhouse insert failed: {e}"))?;
            if !resp.status().is_success() {
                let status = resp.status();
                let err_text = resp.text().unwrap_or_default();
                return Err(format!("clickhouse insert error ({status}): {err_text}"));
            }
        }
        Ok(())
    }

    fn execute(&mut self, plan: &CompiledQuery) -> Result<QueryResult, String> {
        let url = self.build_param_url(&plan.parameters, &[("default_format", "JSONCompact")]);
        let resp = self
            .client
            .post(&url)
            .body(plan.sql.clone())
            .send()
            .map_err(|e| format!("clickhouse query failed: {e}\nSQL: {}", plan.sql))?;
        let status = resp.status();
        let body = resp.text().unwrap_or_default();
        if !status.is_success() {
            return Err(format!(
                "clickhouse query error ({status}): {body}\nSQL: {}\nParams: {:?}",
                plan.sql, plan.parameters
            ));
        }

        let parsed: ChJsonCompact = serde_json::from_str(&body)
            .map_err(|e| format!("clickhouse JSONCompact decode: {e}\nBody: {body}"))?;
        let columns: Vec<String> = parsed.meta.iter().map(|m| m.name.clone()).collect();
        let mut out_rows = Vec::with_capacity(parsed.data.len());
        for row in &parsed.data {
            let mut cells = Vec::with_capacity(parsed.meta.len());
            for (idx, meta) in parsed.meta.iter().enumerate() {
                let val = row.get(idx).unwrap_or(&JsonValue::Null);
                let mut cell = ch_json_to_cell(val, &meta.ch_type);
                // If LQL output_schema declares Bool, normalize ClickHouse UInt8 (0/1) to Bool
                if let Some(col_schema) = plan.output_schema.get(idx) {
                    if col_schema.field_type == ValueType::Bool {
                        if let CellValue::Int(n) = cell {
                            cell = CellValue::Bool(n != 0);
                        }
                    }
                }
                cells.push(cell);
            }
            out_rows.push(cells);
        }

        Ok(QueryResult::from_plan(plan, columns, out_rows))
    }

    fn explain(&mut self, plan: &CompiledQuery) -> Result<String, String> {
        let url = self.build_param_url(&plan.parameters, &[]);
        let explain_sql = format!("EXPLAIN PLAN {}", plan.sql);
        let resp = self
            .client
            .post(&url)
            .body(explain_sql)
            .send()
            .map_err(|e| format!("clickhouse explain failed: {e}"))?;
        let status = resp.status();
        let body = resp.text().unwrap_or_default();
        if !status.is_success() {
            return Err(format!("clickhouse explain error ({status}): {body}"));
        }
        Ok(body.trim().to_string())
    }

    fn execute_measured(&mut self, plan: &CompiledQuery) -> Result<MeasuredExecution, String> {
        let qid = format!(
            "lql_bench_{}_{}",
            std::process::id(),
            QUERY_SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let url = self.build_param_url(
            &plan.parameters,
            &[
                ("default_format", "JSONCompact"),
                ("query_id", &qid),
                ("log_queries", "1"),
            ],
        );
        let start = Instant::now();
        let resp = self
            .client
            .post(&url)
            .body(plan.sql.clone())
            .send()
            .map_err(|e| format!("clickhouse measured query failed: {e}"))?;
        let status = resp.status();
        let body = resp.text().unwrap_or_default();
        let elapsed = start.elapsed();
        if !status.is_success() {
            return Err(format!("clickhouse measured error ({status}): {body}"));
        }
        let parsed: ChJsonCompact =
            serde_json::from_str(&body).map_err(|e| format!("clickhouse decode: {e}"))?;

        let _ = self.exec_server_ddl("SYSTEM FLUSH LOGS");
        let mem_url = format!("{}/?param_qid={}", self.base_url, urlencoding::encode(&qid));
        let memory_bytes = self
            .client
            .post(&mem_url)
            .body("SELECT memory_usage FROM system.query_log WHERE query_id = {qid:String} AND type = 'QueryFinish' LIMIT 1")
            .send()
            .ok()
            .and_then(|r| r.text().ok())
            .and_then(|t| t.trim().parse::<u64>().ok())
            .unwrap_or(0);

        Ok(MeasuredExecution {
            elapsed,
            memory_bytes,
            row_count: parsed.data.len(),
        })
    }
}

impl Drop for ClickHouseEngine {
    fn drop(&mut self) {
        let _ = self.exec_server_ddl(&format!(
            "DROP DATABASE IF EXISTS `{}` SYNC",
            self.database_name
        ));
    }
}
