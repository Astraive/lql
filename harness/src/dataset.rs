use chrono::{DateTime, Duration, TimeZone, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// Metadata extracted from `schemas/loza-v1.json` for reproducible runs.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SchemaRevision {
    pub schema_version: String,
    pub source_content_sha256: String,
    pub source_revision: String,
}

/// Read the canonical schema revision from `schemas/loza-v1.json`.
pub fn loza_v1_schema_revision() -> SchemaRevision {
    let raw = include_str!("../../schemas/loza-v1.json");
    let doc: Value = serde_json::from_str(raw).expect("valid schemas/loza-v1.json");
    SchemaRevision {
        schema_version: doc["schema_version"].as_str().unwrap_or("v1").to_string(),
        source_content_sha256: doc["source_content_sha256"]
            .as_str()
            .unwrap_or("unknown")
            .to_string(),
        source_revision: doc["source_revision"]
            .as_str()
            .unwrap_or("unknown")
            .to_string(),
    }
}

/// One typed wide-event row matching the physical columns and `raw` JSON
/// contract in `schemas/loza-v1.json`.
#[derive(Debug, Clone)]
pub struct WideEvent {
    pub event_id: String,
    pub timestamp: DateTime<Utc>,
    pub service: String,
    pub event_name: String,
    pub level: Option<String>,
    pub outcome: Option<String>,
    pub duration_ms: Option<i64>,
    pub status_code: Option<i64>,
    pub http_status: Option<i64>,
    pub http_method: Option<String>,
    pub http_path: Option<String>,
    pub host: Option<String>,
    pub region: Option<String>,
    pub request_id: Option<String>,
    pub trace_id: Option<String>,
    pub span_id: Option<String>,
    pub incident_id: Option<String>,
    pub raw_json: String,
}

/// Deterministic SplitMix64 PRNG so dataset generation is 100% reproducible
/// across platforms and Rust versions without external RNG dependencies.
struct SplitMix64(u64);

impl SplitMix64 {
    fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        let idx = (self.next_u64() as usize) % items.len();
        &items[idx]
    }
}

const SERVICES: &[&str] = &[
    "checkout",
    "payments-svc",
    "billing-svc",
    "inventory-svc",
    "api-gateway",
    "auth-svc",
    "search-svc",
    "notifications",
];

const EVENTS: &[&str] = &[
    "http.request",
    "db.query",
    "payment.charge",
    "order.created",
    "cache.miss",
    "job.completed",
    "auth.verify",
];

const LEVELS: &[Option<&str>] = &[
    Some("debug"),
    Some("info"),
    Some("warn"),
    Some("error"),
    Some("fatal"),
    None,
];

const OUTCOMES: &[Option<&str>] = &[
    Some("success"),
    Some("error"),
    Some("timeout"),
    Some("partial"),
    Some("retried"),
    None,
];

const REGIONS: &[Option<&str>] = &[
    Some("us-east-1"),
    Some("us-west-2"),
    Some("eu-west-1"),
    Some("ap-southeast-1"),
    None,
];

const ENVIRONMENTS: &[&str] = &["production", "staging", "dev"];
const COLLECTORS: &[&str] = &["tenant-a", "tenant-b", "tenant-c"];
const METHODS: &[Option<&str>] = &[Some("GET"), Some("POST"), Some("PUT"), Some("DELETE"), None];
const PATHS: &[Option<&str>] = &[
    Some("/api/v1/checkout"),
    Some("/api/v1/payments"),
    Some("/api/v1/orders"),
    Some("/api/v2/search"),
    Some("/healthz"),
    None,
];
const HOSTS: &[Option<&str>] = &[
    Some("api.loza.internal"),
    Some("pay.loza.internal"),
    Some("edge-01.loza.internal"),
    Some("edge-02.loza.internal"),
    None,
];
const STATUS_CODES: &[Option<i64>] = &[
    Some(200),
    Some(201),
    Some(204),
    Some(400),
    Some(404),
    Some(429),
    Some(500),
    Some(502),
    Some(503),
    None,
];
const PLANS: &[&str] = &["free", "pro", "enterprise"];
const ERROR_CODES: &[&str] = &["E_TIMEOUT", "E_CONN_RESET", "E_DECLINED", "E_RATE_LIMIT"];

/// Generate `count` deterministic wide-event rows matching `schemas/loza-v1.json`.
///
/// Covers nulls, nested attributes, timestamps across multiple time buckets,
/// numeric edge cases (0, small, large, null), and high-cardinality strings.
pub fn generate_wide_events(count: usize, seed: u64) -> Vec<WideEvent> {
    let mut rng = SplitMix64::new(seed);
    // Fixed deterministic base timestamp: 2026-01-15T10:00:00.000Z
    let base_ts = Utc.with_ymd_and_hms(2026, 1, 15, 10, 0, 0).unwrap();

    let mut rows = Vec::with_capacity(count);
    for i in 0..count {
        let event_id = format!("evt_{i:08}");
        // Spread timestamps across 30 minutes (0..1800 seconds) with millisecond precision
        let offset_ms = ((i as i64 * 7_331) % 1_800_000) + ((rng.next_u64() % 999) as i64);
        let timestamp = base_ts + Duration::milliseconds(offset_ms);
        let ts_str = timestamp.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string();

        let service = (*rng.pick(SERVICES)).to_string();
        let event_name = (*rng.pick(EVENTS)).to_string();
        let level = (*rng.pick(LEVELS)).map(str::to_string);
        let outcome = (*rng.pick(OUTCOMES)).map(str::to_string);
        let region = (*rng.pick(REGIONS)).map(str::to_string);
        let environment = *rng.pick(ENVIRONMENTS);
        let collector = *rng.pick(COLLECTORS);
        let http_method = (*rng.pick(METHODS)).map(str::to_string);
        let http_path = (*rng.pick(PATHS)).map(str::to_string);
        let host = (*rng.pick(HOSTS)).map(str::to_string);
        let status_code = *rng.pick(STATUS_CODES);
        let http_status = status_code;

        // Numeric edge cases on early rows, varied distribution afterward
        let duration_ms = match i % 25 {
            0 => Some(0),
            1 => Some(1),
            2 => Some(100),
            3 => Some(5000),
            4 => Some(29_999),
            5 => None,
            _ => Some(10 + (rng.next_u64() % 12_000) as i64),
        };

        let request_id = if i % 11 == 0 {
            None
        } else {
            Some(format!("req_{:08x}_{i:06}", rng.next_u64() & 0xFFFF_FFFF))
        };
        let trace_id = if i % 13 == 0 {
            None
        } else {
            Some(format!("trc_{:016x}", rng.next_u64()))
        };
        let span_id = trace_id
            .as_ref()
            .map(|_| format!("spn_{:08x}", rng.next_u64() & 0xFFFF_FFFF));
        let incident_id = if level.as_deref() == Some("fatal") {
            Some(format!("inc_{:04}", i % 17))
        } else {
            None
        };

        // Include whitespace, mixed case, empty string, and missing message cases
        let message: Option<String> = match i % 10 {
            0 => Some(format!("  Processed {event_name} for {service}  ")),
            1 => Some(String::new()),
            2 => None,
            3 => Some(format!("ERROR: upstream timeout in {service} ({i})")),
            _ => Some(format!("handled {event_name} on {service} seq={i}")),
        };

        let is_error = matches!(level.as_deref(), Some("error") | Some("fatal"));
        let error_code = if is_error {
            Some(*rng.pick(ERROR_CODES))
        } else {
            None
        };
        let error_message = if is_error && i % 4 != 0 {
            Some(format!(
                "failure in {service}: {}",
                error_code.unwrap_or("E_UNKNOWN")
            ))
        } else {
            None
        };

        let user_id = format!("usr_{:06}", i % 500);
        let user_plan = *rng.pick(PLANS);
        let delivery_attempts = (i % 5 + 1) as i64;

        let mut raw_obj = serde_json::Map::new();
        raw_obj.insert("schema_version".into(), json!("1.0"));
        raw_obj.insert("event_version".into(), json!("1.0"));
        raw_obj.insert("kind".into(), json!("event"));
        raw_obj.insert("event_id".into(), json!(event_id));
        raw_obj.insert("timestamp".into(), json!(ts_str));
        raw_obj.insert("service".into(), json!(service));
        raw_obj.insert("event".into(), json!(event_name));
        if let Some(ref lvl) = level {
            raw_obj.insert("level".into(), json!(lvl));
        }
        if let Some(ref out) = outcome {
            raw_obj.insert("outcome".into(), json!(out));
        }
        if let Some(dur) = duration_ms {
            raw_obj.insert("duration_ms".into(), json!(dur));
        }
        if let Some(code) = status_code {
            raw_obj.insert("status_code".into(), json!(code));
        }
        if let Some(ref m) = http_method {
            raw_obj.insert("method".into(), json!(m));
        }
        if let Some(ref p) = http_path {
            raw_obj.insert("path".into(), json!(p));
        }
        if let Some(ref rid) = request_id {
            raw_obj.insert("request_id".into(), json!(rid));
        }
        if let Some(ref tid) = trace_id {
            raw_obj.insert("trace_id".into(), json!(tid));
        }
        if let Some(ref sid) = span_id {
            raw_obj.insert("span_id".into(), json!(sid));
        }
        if let Some(ref iid) = incident_id {
            raw_obj.insert("incident_id".into(), json!(iid));
        }
        let mut http_obj = serde_json::Map::new();
        if let Some(ref h) = host {
            http_obj.insert("host".into(), json!(h));
        }
        if let Some(hs) = http_status {
            http_obj.insert("status_code".into(), json!(hs));
        }
        if !http_obj.is_empty() {
            raw_obj.insert("http".into(), Value::Object(http_obj));
        }
        raw_obj.insert("collector".into(), json!(collector));
        raw_obj.insert("environment".into(), json!(environment));
        raw_obj.insert("version".into(), json!(format!("1.{}.0", i % 10)));
        raw_obj.insert("release".into(), json!(format!("rel-2026-{:02}", i % 12)));
        raw_obj.insert("delivery_attempts".into(), json!(delivery_attempts));
        raw_obj.insert("partial".into(), json!(i % 7 == 0));
        raw_obj.insert("started_at".into(), json!(ts_str));
        if let Some(ref msg) = message {
            raw_obj.insert("message".into(), json!(msg));
        }
        if let Some(ref p) = http_path {
            raw_obj.insert("route".into(), json!(p));
        }
        if let Some(ref em) = error_message {
            raw_obj.insert(
                "error".into(),
                json!({
                    "code": error_code.unwrap_or("E_UNKNOWN"),
                    "message": em,
                    "type": "RuntimeError",
                    "retriable": i % 2 == 0,
                }),
            );
        }
        raw_obj.insert(
            "user".into(),
            json!({
                "id": user_id,
                "email": format!("{user_id}@example.com"),
                "plan": user_plan,
            }),
        );
        let mut deployment_obj = serde_json::Map::new();
        deployment_obj.insert("environment".into(), json!(environment));
        if let Some(ref r) = region {
            deployment_obj.insert("region".into(), json!(r));
        }
        raw_obj.insert("deployment".into(), Value::Object(deployment_obj));
        raw_obj.insert(
            "sdk".into(),
            json!({
                "name": "loza-rust",
                "version": "0.5.1",
                "language": "rust",
            }),
        );
        raw_obj.insert(
            "attrs".into(),
            json!({
                "shard": i % 8,
                "high_card": format!("hc_{i:08}"),
            }),
        );

        let raw_json = Value::Object(raw_obj).to_string();

        rows.push(WideEvent {
            event_id,
            timestamp,
            service,
            event_name,
            level,
            outcome,
            duration_ms,
            status_code,
            http_status,
            http_method,
            http_path,
            host,
            region,
            request_id,
            trace_id,
            span_id,
            incident_id,
            raw_json,
        });
    }
    rows
}
