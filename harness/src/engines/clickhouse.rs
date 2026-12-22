use crate::compare::{CellValue, QueryResult};
use crate::dataset::WideEvent;
use crate::engines::{Engine, MeasuredExecution};
use lql::{BoundValue, CompiledQuery, Target, ValueType};
use reqwest::blocking::Client;
use serde::Deserialize;
use serde_json::{json, Value as JsonValue};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

static QUERY_SEQ: AtomicU64 = AtomicU64::new(1);
const FIXTURE_SESSION_TIMEOUT: u64 = 120;

struct FixtureSession {
    id: String,
    table_uuid: String,
}

pub struct ClickHouseEngine {
    base_url: String,
    client: Client,
    fixture: Option<FixtureSession>,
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
        let endpoint =
            reqwest::Url::parse(base_url).map_err(|e| format!("invalid ClickHouse URL: {e}"))?;
        if !matches!(endpoint.scheme(), "http" | "https")
            || endpoint.query().is_some()
            || endpoint.fragment().is_some()
        {
            return Err(
                "ClickHouse URL must be an HTTP(S) base without a query or fragment".to_string(),
            );
        }
        let client = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(120))
            .build()
            .map_err(|e| format!("clickhouse http client: {e}"))?;
        let trimmed = base_url.trim_end_matches('/').to_string();
        // Verify connectivity
        let resp = client
            .get(format!("{trimmed}/ping"))
            .send()
            .map_err(|e| format!("clickhouse ping: {}", e.without_url()))?;
        if !resp.status().is_success() {
            return Err(format!("clickhouse ping returned status {}", resp.status()));
        }
        Ok(Self {
            base_url: trimmed,
            client,
            fixture: None,
        })
    }

    pub fn from_env() -> Result<Self, String> {
        let url = std::env::var("LQL_TEST_CLICKHOUSE_URL")
            .unwrap_or_else(|_| "http://127.0.0.1:8123".to_string());
        Self::connect(&url)
    }

    fn exec_sql(&self, url: &str, sql: &str) -> Result<String, String> {
        let resp = self
            .client
            .post(url)
            .body(sql.to_string())
            .send()
            .map_err(|e| format!("clickhouse post failed: {}", e.without_url()))?;
        let status = resp.status();
        let exception = resp.headers().contains_key("x-clickhouse-exception-code");
        let body = resp
            .text()
            .map_err(|e| format!("clickhouse response: {e}"))?;
        if !status.is_success() || exception {
            return Err(format!("clickhouse error ({status}): {body}\nSQL: {sql}"));
        }
        Ok(body)
    }

    fn session_url(&self, id: &str, existing: bool) -> String {
        format!(
            "{}/?session_id={id}&session_timeout={FIXTURE_SESSION_TIMEOUT}&session_check={}",
            self.base_url,
            u8::from(existing)
        )
    }

    fn fixture_uuid(&self, id: &str) -> Result<String, String> {
        let body = self.exec_sql(
            &self.session_url(id, true),
            "SELECT toString(uuid) FROM system.tables WHERE database = '' AND \
             name = 'loza_events' AND is_temporary = 1 AND engine = 'MergeTree' \
             FORMAT TabSeparatedRaw",
        )?;
        let uuid = body.trim();
        if uuid.len() != 36
            || uuid == "00000000-0000-0000-0000-000000000000"
            || !uuid.bytes().enumerate().all(|(i, b)| match i {
                8 | 13 | 18 | 23 => b == b'-',
                _ => b.is_ascii_hexdigit(),
            })
        {
            return Err(
                "ClickHouse temporary MergeTree fixture is missing or ambiguous".to_string(),
            );
        }
        Ok(uuid.to_string())
    }

    fn require_fixture(&self, fixture: &FixtureSession) -> Result<(), String> {
        // Only this engine owns the opaque session. A subsequent request must still
        // find that session, or ClickHouse rejects it before resolving any table.
        if self.fixture_uuid(&fixture.id)? != fixture.table_uuid {
            return Err("ClickHouse temporary fixture identity changed".to_string());
        }
        Ok(())
    }

    fn build_param_url(
        &self,
        params: &[BoundValue],
        extra: &[(&str, &str)],
    ) -> Result<String, String> {
        let fixture = self
            .fixture
            .as_ref()
            .ok_or_else(|| "ClickHouse temporary fixture has not been loaded".to_string())?;
        self.require_fixture(fixture)?;
        let mut qs = Vec::with_capacity(params.len() + extra.len());
        for (k, v) in extra {
            qs.push(format!("{k}={}", urlencoding::encode(v)));
        }
        for (idx, param) in params.iter().enumerate() {
            let formatted = format_ch_param(param);
            qs.push(format!("param_p{idx}={}", urlencoding::encode(&formatted)));
        }
        let mut url = self.session_url(&fixture.id, true);
        if !qs.is_empty() {
            url.push('&');
            url.push_str(&qs.join("&"));
        }
        Ok(url)
    }

    pub fn execute_with_settings(
        &mut self,
        plan: &CompiledQuery,
        extra: &[(&str, &str)],
    ) -> Result<QueryResult, String> {
        let mut settings = Vec::with_capacity(extra.len() + 1);
        settings.push(("default_format", "JSONCompact"));
        settings.extend_from_slice(extra);
        let url = self.build_param_url(&plan.parameters, &settings)?;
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
        let out = self.exec_sql(&format!("{}/", self.base_url), "SELECT version()")?;
        Ok(out.trim().to_string())
    }

    fn reset_and_load(&mut self, events: &[WideEvent]) -> Result<(), String> {
        self.fixture = None;
        let mut random = [0u8; 16];
        getrandom::fill(&mut random)
            .map_err(|e| format!("ClickHouse fixture session entropy: {e}"))?;
        let id = format!("lql_fixture_{:032x}", u128::from_be_bytes(random));
        // Keep the same MergeTree benchmark storage/order, but bind it to a new
        // private HTTP session. Never drop, truncate, or inherit a permanent table.
        let response = self.exec_sql(
            &format!("{}&wait_end_of_query=1", self.session_url(&id, false)),
            "CREATE TEMPORARY TABLE loza_events (
                event_id String,
                timestamp DateTime64(3, 'UTC'),
                ts DateTime64(3, 'UTC'),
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
            ORDER BY (timestamp, event_id)",
        )?;
        if !response.trim().is_empty() {
            return Err(
                "ClickHouse temporary fixture creation did not return an empty success".to_string(),
            );
        }
        let table_uuid = self.fixture_uuid(&id)?;
        let fixture = FixtureSession { id, table_uuid };

        const BATCH_SIZE: usize = 5_000;
        let insert_url = format!(
            "{}&wait_end_of_query=1&query={}",
            self.session_url(&fixture.id, true),
            urlencoding::encode("INSERT INTO loza_events FORMAT JSONEachRow")
        );

        for chunk in events.chunks(BATCH_SIZE) {
            self.require_fixture(&fixture)?;
            let mut body = String::with_capacity(chunk.len() * 512);
            for ev in chunk {
                let ts_formatted = ev.timestamp.format("%Y-%m-%d %H:%M:%S%.3f").to_string();
                let row = json!({
                    "event_id": ev.event_id,
                    "timestamp": ts_formatted,
                    "ts": ts_formatted,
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
                .map_err(|e| format!("clickhouse insert failed: {}", e.without_url()))?;
            let status = resp.status();
            let exception = resp.headers().contains_key("x-clickhouse-exception-code");
            let body = resp
                .text()
                .map_err(|e| format!("clickhouse insert response: {e}"))?;
            if !status.is_success() || exception || !body.trim().is_empty() {
                return Err(format!("clickhouse insert error ({status}): {body}"));
            }
        }
        self.fixture = Some(fixture);
        Ok(())
    }

    fn execute(&mut self, plan: &CompiledQuery) -> Result<QueryResult, String> {
        self.execute_with_settings(plan, &[])
    }

    fn explain(&mut self, plan: &CompiledQuery) -> Result<String, String> {
        let url = self.build_param_url(&plan.parameters, &[])?;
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
        )?;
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

        let _ = self.exec_sql(&format!("{}/", self.base_url), "SYSTEM FLUSH LOGS");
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;

    fn respond_once(listener: &TcpListener, status: &str, body: &str) -> (String, String) {
        let (mut conn, _) = listener.accept().expect("accept loopback request");
        conn.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let mut reader = BufReader::new(&mut conn);
        let mut start = String::new();
        reader.read_line(&mut start).unwrap();
        let mut size = 0;
        loop {
            let mut header = String::new();
            assert!(reader.read_line(&mut header).unwrap() != 0);
            if header == "\r\n" {
                break;
            }
            if let Some((k, v)) = header.split_once(':') {
                if k.eq_ignore_ascii_case("content-length") {
                    size = v.trim().parse().unwrap();
                }
            }
        }
        let mut request_body = vec![0; size];
        reader.read_exact(&mut request_body).unwrap();
        write!(
            conn,
            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        (start, String::from_utf8(request_body).unwrap())
    }

    #[test]
    fn clickhouse_never_queries_a_missing_or_expired_temp_fixture() {
        const UUID: &str = "67c4f88a-405d-4b27-85ef-68d9799d2762\n";
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind isolated loopback");
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let verifier = std::thread::spawn(move || {
            [
                ("200 OK", ""),               // CREATE inside a new session
                ("200 OK", UUID),             // witness after CREATE
                ("200 OK", UUID),             // witness before insert
                ("200 OK", ""),               // INSERT
                ("200 OK", UUID),             // witness before explain
                ("200 OK", "temporary plan"), // EXPLAIN
                ("200 OK", ""),               // temp table missing but session is live
                ("404 Not Found", "expired"), // session gone
                ("200 OK", ""),               // CREATE for reset
                ("200 OK", UUID),             // witness after reset
            ]
            .into_iter()
            .map(|(status, body)| respond_once(&listener, status, body))
            .collect::<Vec<_>>()
        });
        let mut engine = ClickHouseEngine {
            base_url,
            client: Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(3))
                .build()
                .unwrap(),
            fixture: None,
        };
        let plan = lql::render_query(
            "from events | project event_id | limit 1",
            Target::ClickHouse,
        )
        .expect("compile fixture probe");
        assert!(engine.execute(&plan).is_err());
        engine
            .reset_and_load(&crate::dataset::generate_wide_events(1, 19))
            .expect("seed private temporary MergeTree");
        let first_id = engine.fixture.as_ref().unwrap().id.clone();
        assert_eq!(engine.explain(&plan).unwrap(), "temporary plan");
        assert!(engine
            .execute(&plan)
            .unwrap_err()
            .contains("fixture is missing"));
        assert!(engine
            .execute_measured(&plan)
            .unwrap_err()
            .contains("expired"));
        engine.reset_and_load(&[]).expect("new session for reset");
        let second_id = engine.fixture.as_ref().unwrap().id.clone();
        assert_ne!(first_id, second_id);

        let requests = verifier.join().unwrap();
        assert!(requests[0].0.contains("session_check=0"));
        assert!(requests[0]
            .1
            .starts_with("CREATE TEMPORARY TABLE loza_events"));
        assert!(requests[0].1.contains("ENGINE = MergeTree()"));
        assert!(requests[3].0.contains("INSERT%20INTO%20loza_events"));
        assert!(requests[5].1.starts_with("EXPLAIN PLAN "));
        for &(index, id) in &[
            (1, &first_id),
            (2, &first_id),
            (3, &first_id),
            (4, &first_id),
            (5, &first_id),
            (6, &first_id),
            (7, &first_id),
            (9, &second_id),
        ] {
            assert!(requests[index].0.contains("session_check=1"), "{index}");
            assert!(
                requests[index].0.contains(&format!("session_id={id}")),
                "{index}"
            );
        }
        assert!(requests[8].0.contains("session_check=0"));
        assert!(requests[8].0.contains(&format!("session_id={second_id}")));
        for index in [1, 2, 4, 6, 7, 9] {
            assert!(requests[index].1.contains("is_temporary = 1"), "{index}");
        }
        assert!(requests.iter().all(|(_, sql)| !sql.contains("DROP TABLE")));
    }
}
