use lql_client::{Client, ConnectionConfig, ErrorCategory, QueryValue};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::thread;
use std::time::{Duration, Instant};

#[test]
fn query_uses_scoped_route_and_bearer_precedence() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut buffer = [0_u8; 8192];
        let size = stream.read(&mut buffer).unwrap();
        let request = String::from_utf8_lossy(&buffer[..size]);
        let request = request.to_ascii_lowercase();
        assert!(request.contains("authorization: bearer api-key"));
        assert!(request.contains("\"connection\":\"analytics\""));
        assert!(request.contains("x-loza-env: prod"));
        assert!(request.contains("x-loza-service: cli"));
        let response = concat!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n",
            "{\"columns\":[{\"name\":\"event_id\",\"type\":\"string\"}],\"rows\":[{\"event_id\":\"evt-1\"}],\"duration_ms\":2,\"row_count\":1}"
        );
        stream.write_all(response.as_bytes()).unwrap();
    });
    let client = Client::new(ConnectionConfig {
        endpoint: Some(format!("http://{address}")),
        collector: Some("demo".into()),
        api_key: Some("api-key".into()),
        username: Some("user".into()),
        password: Some("pass".into()),
        service: Some("cli".into()),
        env: Some("prod".into()),
        database_connection: Some("analytics".into()),
        ..Default::default()
    })
    .unwrap();
    let result = client
        .query(
            "from events | where event_id = $id",
            [("id".into(), QueryValue::new("string", "evt-1"))]
                .into_iter()
                .collect(),
            10,
        )
        .unwrap();
    assert_eq!(result.row_count, 1);
    server.join().unwrap();
}

#[test]
fn oversized_response_is_rejected_without_buffering_the_whole_body() {
    const LIMIT: usize = 64;
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut buffer = [0_u8; 8192];
        let _ = stream.read(&mut buffer).unwrap();
        // Announce a body much larger than the configured limit but send only
        // LIMIT + 1 bytes before closing. A client that buffers the whole body
        // sees a truncated body (a transport error); one that bounds its read
        // stops at LIMIT + 1 bytes and rejects on the size limit instead.
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            LIMIT * 8
        );
        stream.write_all(head.as_bytes()).unwrap();
        stream.write_all(&vec![b'x'; LIMIT + 1]).unwrap();
    });
    let client = Client::new(ConnectionConfig {
        endpoint: Some(format!("http://{address}")),
        collector: Some("demo".into()),
        max_response_bytes: Some(LIMIT),
        ..Default::default()
    })
    .unwrap();
    let error = match client.query("from events", HashMap::new(), 10) {
        Ok(_) => panic!("oversized response must be rejected"),
        Err(error) => error,
    };
    assert_eq!(error.category, ErrorCategory::MalformedResponse);
    assert!(error.message.contains("exceeds the configured size limit"));
    server.join().unwrap();
}

#[test]
fn invalid_configuration_has_stable_category() {
    let error = match Client::new(ConnectionConfig {
        endpoint: Some("http://remote.example".into()),
        ..Default::default()
    }) {
        Ok(_) => panic!("expected invalid configuration"),
        Err(error) => error,
    };
    assert_eq!(error.category, ErrorCategory::InvalidConfiguration);
}

#[test]
fn rejects_client_database_dsns() {
    for dsn in ["postgres://user:pass@db/loza", "duckdb:///tmp/loza.db"] {
        let error = match Client::new(ConnectionConfig {
            dsn: Some(dsn.into()),
            ..Default::default()
        }) {
            Ok(_) => panic!("database DSN must not be accepted"),
            Err(error) => error,
        };
        assert_eq!(error.category, ErrorCategory::InvalidConfiguration);
    }
}

#[test]
fn rejects_api_key_over_plaintext_http_to_remote_host() {
    let error = match Client::new(ConnectionConfig {
        endpoint: Some("http://remote.example".into()),
        collector: Some("demo".into()),
        api_key: Some("secret-api-key".into()),
        ..Default::default()
    }) {
        Ok(_) => panic!("API key over plaintext HTTP must be rejected"),
        Err(error) => error,
    };
    assert_eq!(error.category, ErrorCategory::InvalidConfiguration);
    assert!(error.message.contains("TLS"), "{}", error.message);
}

#[test]
fn rejects_api_key_from_plaintext_dsn_to_remote_host() {
    let error = match Client::new(ConnectionConfig {
        dsn: Some("loza://remote.example/demo?tls=false".into()),
        api_key: Some("secret-api-key".into()),
        ..Default::default()
    }) {
        Ok(_) => panic!("API key over plaintext DSN must be rejected"),
        Err(error) => error,
    };
    assert_eq!(error.category, ErrorCategory::InvalidConfiguration);
    assert!(error.message.contains("TLS"), "{}", error.message);
}

#[test]
fn rejects_basic_auth_over_plaintext_http_to_remote_host() {
    let error = match Client::new(ConnectionConfig {
        endpoint: Some("http://remote.example".into()),
        collector: Some("demo".into()),
        username: Some("user".into()),
        password: Some("pass".into()),
        ..Default::default()
    }) {
        Ok(_) => panic!("basic auth over plaintext HTTP must be rejected"),
        Err(error) => error,
    };
    assert_eq!(error.category, ErrorCategory::InvalidConfiguration);
    assert!(
        error.message.contains("authentication requires TLS"),
        "{}",
        error.message
    );
}

#[test]
fn allows_api_key_over_tls_to_remote_host() {
    assert!(Client::new(ConnectionConfig {
        endpoint: Some("https://remote.example".into()),
        collector: Some("demo".into()),
        api_key: Some("secret-api-key".into()),
        ..Default::default()
    })
    .is_ok());
}

#[test]
fn rejects_credentials_over_plaintext_nonlocal_endpoint() {
    let configs = [
        ConnectionConfig {
            endpoint: Some("http://remote.example".into()),
            collector: Some("demo".into()),
            api_key: Some("api-key".into()),
            ..Default::default()
        },
        ConnectionConfig {
            endpoint: Some("http://remote.example".into()),
            collector: Some("demo".into()),
            username: Some("user".into()),
            password: Some("pass".into()),
            ..Default::default()
        },
    ];
    for config in configs {
        let error = match Client::new(config) {
            Ok(_) => panic!("credentials over a plaintext non-local endpoint must be rejected"),
            Err(error) => error,
        };
        assert_eq!(error.category, ErrorCategory::InvalidConfiguration);
        assert!(error.message.contains("TLS"));
    }
}

#[test]
fn rejects_dsn_tls_false_with_credentials_for_nonlocal_host() {
    let error = match Client::new(ConnectionConfig {
        dsn: Some("loza://user:pass@remote.example/demo?tls=false".into()),
        ..Default::default()
    }) {
        Ok(_) => panic!("DSN tls=false with credentials must be rejected for non-local hosts"),
        Err(error) => error,
    };
    assert_eq!(error.category, ErrorCategory::InvalidConfiguration);
    assert!(error.message.contains("TLS"));
}

#[test]
fn allows_credentials_over_tls_or_loopback() {
    assert!(Client::new(ConnectionConfig {
        endpoint: Some("https://remote.example".into()),
        collector: Some("demo".into()),
        api_key: Some("api-key".into()),
        ..Default::default()
    })
    .is_ok());
    assert!(Client::new(ConnectionConfig {
        endpoint: Some("http://127.0.0.1:9308".into()),
        collector: Some("demo".into()),
        api_key: Some("api-key".into()),
        ..Default::default()
    })
    .is_ok());
}

#[test]
fn allows_unauthenticated_plaintext_http_to_remote_host() {
    assert!(Client::new(ConnectionConfig {
        endpoint: Some("http://remote.example".into()),
        collector: Some("demo".into()),
        ..Default::default()
    })
    .is_ok());
}

#[test]
fn oversized_response_is_rejected_while_streaming() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut buffer = [0_u8; 8192];
        let _ = stream.read(&mut buffer).unwrap();
        let body = "x".repeat(4096);
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        stream.write_all(response.as_bytes()).unwrap();
    });
    let client = Client::new(ConnectionConfig {
        endpoint: Some(format!("http://{address}")),
        collector: Some("demo".into()),
        max_response_bytes: Some(64),
        ..Default::default()
    })
    .unwrap();
    let error = match client.query("from events", HashMap::new(), 10) {
        Ok(_) => panic!("an oversized response must be rejected"),
        Err(error) => error,
    };
    assert_eq!(error.category, ErrorCategory::MalformedResponse);
    assert!(error.message.contains("size limit"));
    server.join().unwrap();
}
/// Exercises the versioned live-query fixture and checks the redaction contract:
/// credentials carried by a DSN must never surface in client error output.
#[test]
fn live_query_fixture_redaction_contract() {
    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("../../fixtures/live-query-v1.json"))
            .expect("valid live-query fixture");
    assert_eq!(fixture["$schema"], "lql-live-query-fixtures-v1");
    assert_eq!(fixture["version"], "1.0.0");
    assert_eq!(fixture["contract"]["max_limit"], serde_json::json!(1000));

    let case = fixture["cases"]
        .as_array()
        .expect("fixture cases must be an array")
        .iter()
        .find(|case| case["name"] == "redacted credentials")
        .expect("fixture must define the redaction case");
    let dsn = case["dsn"].as_str().expect("redaction case DSN");
    let expected = case["expected_redactions"]
        .as_array()
        .expect("expected redactions must be an array");

    let client = Client::new(ConnectionConfig {
        dsn: Some(dsn.to_string()),
        ..Default::default()
    })
    .expect("DSN carrying credentials is a valid configuration");

    // Trigger an error through a public API; no error surface may echo credentials.
    let error = client
        .query("", HashMap::new(), 10)
        .expect_err("an empty source must fail");
    let rendered = format!("{error:?} {error}");
    for needle in expected {
        let needle = needle.as_str().expect("redaction value must be a string");
        assert!(
            !rendered.contains(needle),
            "client error leaked redacted value '{needle}': {rendered}"
        );
    }
}

fn require_live_collector() -> bool {
    matches!(
        std::env::var("LOZA_REQUIRE_LIVE_COLLECTOR")
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str(),
        "1" | "true" | "yes"
    )
}

/// Executes all HTTP cases in `clients/fixtures/live-query-v1.json` (`typed scoped query`,
/// `diagnostics`, and `bounded limit`) against a running `loza-collector` when
/// `LOZA_LIVE_COLLECTOR_URL` is configured. Fails instead of skipping when
/// `LOZA_REQUIRE_LIVE_COLLECTOR=1` is set without an endpoint.
#[test]
fn live_query_fixtures_execute_against_live_collector() {
    let endpoint = match std::env::var("LOZA_LIVE_COLLECTOR_URL") {
        Ok(value) if !value.trim().is_empty() => value.trim().trim_end_matches('/').to_string(),
        _ => {
            if require_live_collector() {
                panic!(
                    "LOZA_REQUIRE_LIVE_COLLECTOR is enabled, but LOZA_LIVE_COLLECTOR_URL is unset"
                );
            }
            return;
        }
    };
    let collector = std::env::var("LOZA_LIVE_COLLECTOR")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| "demo".to_string());
    let env_name = std::env::var("LOZA_LIVE_ENV")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| "default".to_string());
    let api_key = std::env::var("LOZA_LIVE_API_KEY")
        .ok()
        .filter(|v| !v.trim().is_empty());

    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("../../fixtures/live-query-v1.json"))
            .expect("valid live-query fixture");
    let cases = fixture["cases"]
        .as_array()
        .expect("fixture cases must be an array");

    // Seed evt-1 into the target collector so the typed scoped query returns 1 row.
    let http = reqwest::blocking::Client::new();
    let seed_url = format!("{endpoint}/collectors/{collector}/events");
    let seed_event = serde_json::json!({
        "schema_version": "v1",
        "event_version": "v1",
        "event_id": "evt-1",
        "timestamp": "2026-01-01T00:00:00Z",
        "service": "lql-live-fixture",
        "event": "fixture.seeded",
        "kind": "event",
        "level": "info",
        "outcome": "success"
    });
    let mut seed_req = http
        .post(&seed_url)
        .header("X-Loza-Env", &env_name)
        .json(&seed_event);
    if let Some(ref key) = api_key {
        seed_req = seed_req.bearer_auth(key);
    }
    let seed_resp = seed_req
        .send()
        .expect("failed to seed fixture event into live collector");
    assert!(
        seed_resp.status().is_success(),
        "seeding fixture event failed with status {}: {}",
        seed_resp.status(),
        seed_resp.text().unwrap_or_default()
    );

    let client = Client::new(ConnectionConfig {
        endpoint: Some(endpoint),
        collector: Some(collector.clone()),
        api_key,
        env: Some(env_name),
        service: Some("lql-live-fixture".into()),
        ..Default::default()
    })
    .expect("valid live collector client configuration");

    // Ingest returns 202 Accepted while DuckDB's async writer loop batches and flushes rows
    // (default flush_interval: 100ms). Poll briefly until evt-1 is visible before running cases.
    let visibility_deadline = Instant::now() + Duration::from_secs(5);
    let mut visible = false;
    while Instant::now() < visibility_deadline {
        let mut check_params = HashMap::new();
        check_params.insert("id".to_string(), QueryValue::new("string", "evt-1"));
        let result = client
            .query("from events | where event_id = $id", check_params, 10)
            .expect("visibility poll query must succeed against live collector");
        if result.row_count >= 1 {
            visible = true;
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    assert!(
        visible,
        "seeded fixture event 'evt-1' did not become queryable within 5s"
    );

    let mut executed_http_cases = 0usize;
    for case in cases {
        let name = case["name"].as_str().expect("fixture case name");
        let Some(query) = case.get("query").and_then(serde_json::Value::as_str) else {
            continue;
        };
        let params: HashMap<String, QueryValue> = case
            .get("parameters")
            .and_then(serde_json::Value::as_object)
            .map(|obj| {
                obj.iter()
                    .map(|(k, v)| {
                        let qv: QueryValue =
                            serde_json::from_value(v.clone()).expect("valid QueryValue in fixture");
                        (k.clone(), qv)
                    })
                    .collect()
            })
            .unwrap_or_default();
        let limit = case["limit"].as_u64().expect("fixture limit") as usize;

        match name {
            "typed scoped query" => {
                if let Some(expected_path) = case["expected_path"].as_str() {
                    assert_eq!(expected_path, format!("/collectors/{collector}/lql/query"));
                }
                let expected_rows = case["expected_row_count"]
                    .as_u64()
                    .expect("expected_row_count") as usize;
                // Ingest acknowledges enqueueing, not query visibility. The DuckDB
                // writer may still be waiting to flush a batch containing this seed.
                let visibility_deadline = Instant::now() + Duration::from_secs(5);
                let result = loop {
                    let result = client
                        .query(query, params.clone(), limit)
                        .expect("typed scoped query must succeed against live collector");
                    if expected_rows == 0 || result.row_count != 0 || !result.rows.is_empty() {
                        break result;
                    }

                    let remaining = visibility_deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        break result;
                    }
                    thread::sleep(Duration::from_millis(50).min(remaining));
                };
                assert_eq!(
                    result.row_count, expected_rows,
                    "typed scoped query row_count mismatch after waiting for the seed: {result:?}"
                );
                assert_eq!(result.rows.len(), expected_rows);
                executed_http_cases += 1;
            }
            "diagnostics" => {
                let expected_status =
                    case["expected_status"].as_u64().expect("expected_status") as u16;
                let err = client
                    .query(query, params, limit)
                    .expect_err("diagnostics fixture query must fail");
                assert_eq!(
                    err.status,
                    Some(expected_status),
                    "unexpected error: {err:?}"
                );
                assert_eq!(
                    err.category,
                    ErrorCategory::Diagnostics,
                    "expected Diagnostics category, got {err:?}"
                );
                assert!(
                    !err.diagnostics.is_empty(),
                    "expected structured diagnostics in 400 response"
                );
                executed_http_cases += 1;
            }
            "bounded limit" => {
                let expected_limit =
                    case["expected_limit"].as_u64().expect("expected_limit") as usize;
                let result = client
                    .query(query, params, limit)
                    .expect("bounded limit query must succeed against live collector");
                assert!(
                    result.row_count <= expected_limit,
                    "row_count {} exceeded expected_limit {}",
                    result.row_count,
                    expected_limit
                );
                assert!(result.row_count >= 1, "expected at least the seeded event");
                executed_http_cases += 1;
            }
            other => panic!("unhandled HTTP fixture case: {other}"),
        }
    }
    assert_eq!(
        executed_http_cases, 3,
        "expected all 3 HTTP cases in live-query-v1.json to execute"
    );
}
