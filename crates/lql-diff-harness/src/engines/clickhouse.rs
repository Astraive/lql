use crate::corpus::LozaEventRow;
use crate::engines::EngineDriver;
use crate::normalize::{try_normalize_timestamp, NormValue, QueryResult};
use lql::{BoundValue, CompiledQuery, Target};
use reqwest::blocking::Client;
use serde::Deserialize;
use serde_json::{json, Value as JsonValue};
use url::Url;

pub struct ClickHouseDriver {
    client: Client,
    base_url: String,
}

#[derive(Debug, Deserialize)]
struct ClickHouseJsonCompact {
    meta: Vec<ClickHouseMeta>,
    data: Vec<Vec<JsonValue>>,
}

#[derive(Debug, Deserialize)]
struct ClickHouseMeta {
    name: String,
    #[serde(rename = "type")]
    col_type: String,
}

impl ClickHouseDriver {
    pub fn connect(base_url: &str) -> Result<Self, String> {
        let client = Client::builder()
            .timeout(std::time::Duration::from_secs(30))
            .build()
            .map_err(|e| format!("failed to build ClickHouse HTTP client: {}", e))?;
        let driver = Self {
            client,
            base_url: base_url.trim_end_matches('/').to_string(),
        };
        driver.exec_ddl("SELECT 1")?;
        Ok(driver)
    }

    fn exec_ddl(&self, sql: &str) -> Result<String, String> {
        let resp = self
            .client
            .post(&self.base_url)
            .body(sql.to_string())
            .send()
            .map_err(|e| format!("ClickHouse HTTP request error: {}", e))?;
        let status = resp.status();
        let text = resp
            .text()
            .map_err(|e| format!("ClickHouse response read error: {}", e))?;
        if !status.is_success() {
            return Err(format!("ClickHouse error ({}): {}", status, text.trim()));
        }
        Ok(text)
    }
}

impl EngineDriver for ClickHouseDriver {
    fn target(&self) -> Target {
        Target::ClickHouse
    }

    fn name(&self) -> &'static str {
        "clickhouse"
    }

    fn seed_loza_events(&mut self, rows: &[LozaEventRow]) -> Result<(), String> {
        self.exec_ddl("DROP TABLE IF EXISTS loza_events")?;
        self.exec_ddl(
            r#"
            CREATE TABLE loza_events (
                event_id String,
                event_name String,
                timestamp DateTime64(3, 'UTC'),
                ts DateTime64(3, 'UTC'),
                service String,
                level Nullable(String),
                outcome Nullable(String),
                duration_ms Nullable(Int64),
                region Nullable(String),
                host Nullable(String),
                http_method Nullable(String),
                http_path Nullable(String),
                http_status Nullable(Int64),
                status_code Nullable(Int64),
                error_type Nullable(String),
                error_stack Nullable(String),
                incident_id Nullable(String),
                request_id Nullable(String),
                trace_id Nullable(String),
                span_id Nullable(String),
                raw String
            ) ENGINE = MergeTree()
            ORDER BY event_id
            "#,
        )?;

        let mut ndjson = String::new();
        for row in rows {
            let raw_json = serde_json::to_string(&row.raw)
                .map_err(|e| format!("failed to serialize raw JSON: {}", e))?;
            let ts = row.timestamp.trim_end_matches('Z').replace('T', " ");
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
            let obj = json!({
                "event_id": row.event_id,
                "event_name": row.event_name,
                "timestamp": ts,
                "ts": ts,
                "service": row.service,
                "level": row.level,
                "outcome": row.outcome,
                "duration_ms": row.duration_ms,
                "region": row.region,
                "host": row.host,
                "http_method": row.http_method,
                "http_path": row.http_path,
                "http_status": row.http_status,
                "status_code": row.status_code,
                "error_type": error_type,
                "error_stack": error_stack,
                "incident_id": row.incident_id,
                "request_id": row.request_id,
                "trace_id": row.trace_id,
                "span_id": row.span_id,
                "raw": raw_json,
            });
            ndjson.push_str(&obj.to_string());
            ndjson.push('\n');
        }

        let mut url = Url::parse(&self.base_url)
            .map_err(|e| format!("invalid ClickHouse URL '{}': {}", self.base_url, e))?;
        url.query_pairs_mut()
            .append_pair("query", "INSERT INTO loza_events FORMAT JSONEachRow");

        let resp = self
            .client
            .post(url)
            .body(ndjson)
            .send()
            .map_err(|e| format!("ClickHouse insert HTTP error: {}", e))?;
        let status = resp.status();
        let text = resp
            .text()
            .map_err(|e| format!("ClickHouse insert read error: {}", e))?;
        if !status.is_success() {
            return Err(format!(
                "ClickHouse insert error ({}): {}",
                status,
                text.trim()
            ));
        }
        Ok(())
    }

    fn execute_plan(&mut self, plan: &CompiledQuery) -> Result<QueryResult, String> {
        let mut url = Url::parse(&self.base_url)
            .map_err(|e| format!("invalid ClickHouse URL '{}': {}", self.base_url, e))?;
        {
            let mut pairs = url.query_pairs_mut();
            pairs.append_pair("default_format", "JSONCompact");
            for (idx, param) in plan.parameters.iter().enumerate() {
                let key = format!("param_p{}", idx);
                let val = bound_to_clickhouse_param(param);
                pairs.append_pair(&key, &val);
            }
        }

        let resp = self
            .client
            .post(url)
            .body(plan.sql.clone())
            .send()
            .map_err(|e| format!("ClickHouse query HTTP error: {}", e))?;
        let status = resp.status();
        let text = resp
            .text()
            .map_err(|e| format!("ClickHouse query response read error: {}", e))?;
        if !status.is_success() {
            return Err(format!(
                "ClickHouse execution error ({}): {}",
                status,
                text.trim()
            ));
        }

        let parsed: ClickHouseJsonCompact = serde_json::from_str(&text)
            .map_err(|e| format!("ClickHouse JSONCompact parse error: {} (body: {})", e, text))?;

        let columns: Vec<String> = parsed.meta.iter().map(|m| m.name.clone()).collect();
        let column_types: Vec<String> = parsed.meta.iter().map(|m| m.col_type.clone()).collect();

        let mut out_rows = Vec::with_capacity(parsed.data.len());
        for row in parsed.data {
            let mut norm_row = Vec::with_capacity(columns.len());
            for (idx, cell) in row.into_iter().enumerate() {
                let col_type = column_types.get(idx).map(String::as_str).unwrap_or("");
                norm_row.push(decode_ch_cell(cell, col_type));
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

fn bound_to_clickhouse_param(param: &BoundValue) -> String {
    match &param.value {
        JsonValue::Null => "\\N".to_string(),
        JsonValue::Bool(b) => {
            if *b {
                "true".to_string()
            } else {
                "false".to_string()
            }
        }
        JsonValue::Number(n) => n.to_string(),
        JsonValue::String(s) => {
            // ClickHouse parses HTTP param_* values using TabSeparated format,
            // where backslash starts an escape sequence.
            let mut escaped = String::with_capacity(s.len());
            for ch in s.chars() {
                match ch {
                    '\\' => escaped.push_str("\\\\"),
                    '\n' => escaped.push_str("\\n"),
                    '\r' => escaped.push_str("\\r"),
                    '\t' => escaped.push_str("\\t"),
                    '\0' => escaped.push_str("\\0"),
                    c => escaped.push(c),
                }
            }
            escaped
        }
        other => other.to_string(),
    }
}

fn unwrap_nullable(ty: &str) -> &str {
    let trimmed = ty.trim();
    if let Some(inner) = trimmed
        .strip_prefix("Nullable(")
        .and_then(|s| s.strip_suffix(')'))
    {
        inner
    } else if let Some(inner) = trimmed
        .strip_prefix("LowCardinality(")
        .and_then(|s| s.strip_suffix(')'))
    {
        unwrap_nullable(inner)
    } else {
        trimmed
    }
}

fn decode_ch_cell(cell: JsonValue, col_type: &str) -> NormValue {
    let base = unwrap_nullable(col_type);
    match cell {
        JsonValue::Null => NormValue::Null,
        JsonValue::Bool(b) => NormValue::Bool(b),
        JsonValue::Number(n) => {
            if base.starts_with("Float") || base.starts_with("Decimal") {
                NormValue::Float(n.as_f64().unwrap_or(0.0))
            } else if base == "Bool" {
                NormValue::Bool(n.as_i64().unwrap_or(0) != 0)
            } else if let Some(i) = n.as_i64() {
                NormValue::Int(i)
            } else if let Some(u) = n.as_u64() {
                NormValue::Int(u as i64)
            } else {
                NormValue::Float(n.as_f64().unwrap_or(0.0))
            }
        }
        JsonValue::String(s) => {
            if base.starts_with("Int") || base.starts_with("UInt") {
                if let Ok(i) = s.parse::<i64>() {
                    return NormValue::Int(i);
                }
                if let Ok(u) = s.parse::<u64>() {
                    return NormValue::Int(u as i64);
                }
            }
            if base.starts_with("Float") || base.starts_with("Decimal") {
                if let Ok(f) = s.parse::<f64>() {
                    return NormValue::Float(f);
                }
            }
            if base.starts_with("DateTime") {
                if let Some(ts) = try_normalize_timestamp(&s) {
                    return NormValue::Timestamp(ts);
                }
            }
            NormValue::String(s)
        }
        JsonValue::Array(items) => {
            let elem_type = base
                .strip_prefix("Array(")
                .and_then(|s| s.strip_suffix(')'))
                .unwrap_or("String");
            NormValue::Array(
                items
                    .into_iter()
                    .map(|item| decode_ch_cell(item, elem_type))
                    .collect(),
            )
        }
        other => NormValue::String(other.to_string()),
    }
}
