#![cfg(not(target_arch = "wasm32"))]

use std::io::{Read, Write};
use std::net::TcpListener;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

fn run(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_lql"))
        .args(args)
        .output()
        .expect("LQL CLI should start")
}

/// Minimal collector that answers requests with `body` and returns each raw
/// request so tests can inspect headers such as `Authorization`.
fn spawn_collector(body: String) -> (u16, mpsc::Receiver<String>) {
    spawn_collector_with_status("200 OK", body)
}

fn spawn_collector_with_status(
    status_line: &'static str,
    body: String,
) -> (u16, mpsc::Receiver<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("listener should bind");
    let port = listener.local_addr().unwrap().port();
    listener
        .set_nonblocking(true)
        .expect("listener should be nonblocking");
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut idle_deadline = None;
        loop {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let mut request = Vec::new();
                    let mut chunk = [0u8; 4096];
                    for _ in 0..4 {
                        match stream.read(&mut chunk) {
                            Ok(0) => break,
                            Ok(n) => {
                                request.extend_from_slice(&chunk[..n]);
                                if request.windows(4).any(|w| w == b"\r\n\r\n") {
                                    break;
                                }
                            }
                            Err(_) => break,
                        }
                    }
                    if let Some(header_end) =
                        request.windows(4).position(|window| window == b"\r\n\r\n")
                    {
                        let headers = String::from_utf8_lossy(&request[..header_end]);
                        let content_length = headers
                            .lines()
                            .find_map(|line| {
                                let (name, value) = line.split_once(':')?;
                                name.eq_ignore_ascii_case("content-length")
                                    .then(|| value.trim().parse::<usize>().ok())
                                    .flatten()
                            })
                            .unwrap_or(0);
                        let request_end = header_end + 4 + content_length;
                        while request.len() < request_end {
                            match stream.read(&mut chunk) {
                                Ok(0) | Err(_) => break,
                                Ok(n) => request.extend_from_slice(&chunk[..n]),
                            }
                        }
                    }
                    let _ = tx.send(String::from_utf8_lossy(&request).into_owned());
                    let response = format!(
                        "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(response.as_bytes());
                    let _ = stream.flush();
                    idle_deadline = Some(std::time::Instant::now() + Duration::from_millis(200));
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    if idle_deadline.is_some_and(|deadline| std::time::Instant::now() >= deadline) {
                        break;
                    }
                    thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });
    (port, rx)
}

fn result_payload(name: &str, note: &str) -> String {
    serde_json::json!({
        "columns": [
            {"name": "name", "type": "string", "nullable": false},
            {"name": "note", "type": "string", "nullable": false}
        ],
        "rows": [{"name": name, "note": note}],
        "duration_ms": 0,
        "row_count": 1
    })
    .to_string()
}

#[test]
fn compile_json_returns_parameterized_plan() {
    let output = run(&[
        "compile",
        "--json",
        r#"from events | where level = "error" | take 2"#,
    ]);
    assert!(output.status.success());
    let body: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(body["ok"], true);
    assert_eq!(body["target"], "duckdb");
    assert!(body["sql"].as_str().unwrap().contains("LIMIT ?"));
    assert_eq!(body["parameters"][0]["value"], "error");
    assert_eq!(body["parameters"][1]["value"], 2);
}

#[test]
fn query_requires_connection_configuration() {
    let output = run(&["query", "--query", "from events"]);
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("invalid LQL connection configuration"));
    assert!(!stderr.contains("password"));
}

#[test]
fn query_rejects_plain_api_key() {
    let output = run(&[
        "query",
        "--endpoint",
        "https://remote.example",
        "--collector",
        "demo",
        "--api-key",
        "secret",
        "--query",
        "from events",
    ]);
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("plain --api-key is not supported"),
        "{}",
        stderr
    );
    assert!(stderr.contains("--api-key-env"), "{}", stderr);
}

#[test]
fn invalid_json_query_returns_structured_diagnostics() {
    let output = run(&["check", "--json", "from events | where missing = 1"]);
    assert!(!output.status.success());
    let body: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(body["ok"], false);
    assert_eq!(body["diagnostic_code_version"], "v1");
    assert!(body["diagnostics"][0]["message"]
        .as_str()
        .unwrap()
        .contains("unknown field"));
    assert_eq!(body["diagnostics"][0]["code"], "LQL102");
    assert_eq!(body["diagnostics"][0]["canonical_code"], "LQL1002");
    assert_eq!(body["diagnostics"][0]["legacy_code"], "LQL102");

    // Opt-in v2 4-digit diagnostic codes via --diagnostic-codes v2
    let v2_output = run(&[
        "check",
        "--json",
        "--diagnostic-codes",
        "v2",
        "from events | where missing = 1",
    ]);
    assert!(!v2_output.status.success());
    let v2_body: serde_json::Value = serde_json::from_slice(&v2_output.stdout).unwrap();
    assert_eq!(v2_body["ok"], false);
    assert_eq!(v2_body["diagnostic_code_version"], "v2");
    assert_eq!(v2_body["diagnostics"][0]["code"], "LQL1002");
    assert_eq!(v2_body["diagnostics"][0]["canonical_code"], "LQL1002");
    assert_eq!(v2_body["diagnostics"][0]["legacy_code"], "LQL102");

    // Text rendering also respects v1 default and --diagnostic-codes v2
    let text_v1 = run(&["check", "from events | where missing = 1"]);
    assert!(!text_v1.status.success());
    let stderr_v1 = String::from_utf8_lossy(&text_v1.stderr);
    assert!(stderr_v1.contains("error[LQL102]:"), "{stderr_v1}");

    let text_v2 = run(&[
        "check",
        "--diagnostic-codes=v2",
        "from events | where missing = 1",
    ]);
    assert!(!text_v2.status.success());
    let stderr_v2 = String::from_utf8_lossy(&text_v2.stderr);
    assert!(stderr_v2.contains("error[LQL1002]:"), "{stderr_v2}");

    // Opt-in via LQL_DIAGNOSTIC_CODES=v2 environment variable
    let env_output = Command::new(env!("CARGO_BIN_EXE_lql"))
        .env("LQL_DIAGNOSTIC_CODES", "v2")
        .args(["check", "--json", "from events | where missing = 1"])
        .output()
        .expect("lql CLI should execute");
    assert!(!env_output.status.success());
    let env_body: serde_json::Value = serde_json::from_slice(&env_output.stdout).unwrap();
    assert_eq!(env_body["diagnostic_code_version"], "v2");
    assert_eq!(env_body["diagnostics"][0]["code"], "LQL1002");
}

#[test]
fn successful_json_check_returns_json_success_envelope() {
    let output = run(&["check", "--json", "from events | take 1"]);
    assert!(output.status.success());
    let body: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(body, serde_json::json!({"ok": true, "valid": true}));

    let output = run(&["check", "from events | take 1"]);
    assert!(output.status.success());
    assert_eq!(output.stdout, b"ok\n");
}

#[test]
fn cli_uses_canonical_schema_consistent_with_rpc_and_wasm() {
    // `host` exists only in the legacy `duckdb_default` schema, so every entry
    // point must now reject it. CLI `compile` goes through `render_query`.
    let output = run(&["compile", "--json", r#"from events | where host = "prod""#]);
    assert!(!output.status.success());
    let body: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(body["ok"], false);
    assert!(body["diagnostics"][0]["message"]
        .as_str()
        .unwrap()
        .contains("unknown field"));

    // `delivery_attempts` exists only in the revisioned LOZA schema and must
    // be accepted by every entry point.
    let output = run(&[
        "compile",
        "--json",
        "from events | project delivery_attempts",
    ]);
    assert!(output.status.success());
    let body: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(body["ok"], true);
}

#[test]
fn manifest_json_outputs_complete_compiler_metadata() {
    let output = run(&["manifest", "--json"]);
    assert!(output.status.success());
    let body: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(body["schema_version"], "1");
    assert_eq!(body["comments"]["line"], "#");
    assert!(body["comments"]["block"].is_null());
    assert_eq!(body["parameters"]["prefix"], "$");
    assert_eq!(body["functions"].as_array().unwrap().len(), 25);
    assert_eq!(body["aggregates"].as_array().unwrap().len(), 12);
    assert_eq!(body["aliases"].as_array().unwrap().len(), 16);
    assert_eq!(body["canonical_fields"].as_array().unwrap().len(), 85);
    assert!(body["keywords"]
        .as_array()
        .unwrap()
        .iter()
        .any(|k| k == "ago"));
    assert!(body["duration_units"]
        .as_array()
        .unwrap()
        .iter()
        .any(|u| u == "minutes"));
}

#[test]
fn shell_quit_exits_without_running_following_commands() {
    let mut child = Command::new(env!("CARGO_BIN_EXE_lql"))
        .args(["shell", "loza://127.0.0.1:1/events"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("LQL CLI should start");
    {
        let stdin = child.stdin.as_mut().unwrap();
        write!(stdin, "\\q\n\\timing\n").unwrap();
    }
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stdout.contains("timing on"), "\\q must end the shell loop");
    assert!(
        !stderr.contains("unknown shell command"),
        "\\q is a documented command"
    );
}

#[test]
fn shell_connect_preserves_api_key_across_reconnect() {
    let (port, requests) = spawn_collector(result_payload("ok", "done"));
    let first = format!("loza://user:pass@127.0.0.1:{port}/first",);
    let second = format!("loza://127.0.0.1:{port}/second",);
    let mut child = Command::new(env!("CARGO_BIN_EXE_lql"))
        .args(["shell", &first, "--api-key-env", "LQL_TEST_API_KEY"])
        .env("LQL_TEST_API_KEY", "secret-key-123")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("LQL CLI should start");
    {
        let stdin = child.stdin.as_mut().unwrap();
        write!(stdin, "\\connect {second}\nfrom events;\n\\q\n").unwrap();
    }
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("connected"));

    let request = requests
        .recv_timeout(Duration::from_secs(5))
        .expect("collector should receive the query");
    assert!(
        request.contains("/collectors/second/lql/query"),
        "query should target the reconnected collector: {request}"
    );
    assert!(
        request.contains("Bearer secret-key-123"),
        "api_key must survive \\connect: {request}"
    );
}

#[test]
fn shell_submits_one_complete_multiline_query_with_internal_semicolons() {
    let (port, requests) = spawn_collector(result_payload("ok", "done"));
    let dsn = format!("loza://127.0.0.1:{port}/events");
    let mut child = Command::new(env!("CARGO_BIN_EXE_lql"))
        .args(["shell", &dsn])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("LQL CLI should start");
    {
        let stdin = child.stdin.as_mut().unwrap();
        writeln!(
            stdin,
            "from events | where message = \"line one;\nline two\";\n\\q"
        )
        .unwrap();
    }
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    let request = requests
        .recv_timeout(Duration::from_secs(5))
        .expect("collector should receive the query");
    assert!(request.contains("line one;"), "{request}");
    assert!(request.contains("line two"), "{request}");
    assert!(request.contains("line one;\\nline two"), "{request}");
}

#[test]
fn shell_ignores_comment_semicolons_and_strips_trailing_comments_once() {
    for (query, expected_query) in [
        (
            "from events # comment;\n| project service;\n",
            "from events # comment;\n| project service",
        ),
        ("from events; # trailing comment\n", "from events"),
    ] {
        let (port, requests) = spawn_collector(result_payload("ok", "done"));
        let dsn = format!("loza://127.0.0.1:{port}/events");
        let mut child = Command::new(env!("CARGO_BIN_EXE_lql"))
            .args(["shell", &dsn])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("LQL CLI should start");
        {
            let stdin = child.stdin.as_mut().unwrap();
            writeln!(stdin, "{query}\\q").unwrap();
        }
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success());
        let request = requests
            .recv_timeout(Duration::from_secs(5))
            .expect("collector should receive the complete query");
        let request_body = request
            .split("\r\n\r\n")
            .nth(1)
            .expect("collector request should include a body");
        let payload: serde_json::Value =
            serde_json::from_str(request_body).expect("collector body should be JSON");
        assert_eq!(payload["query"], expected_query);
        assert!(
            requests.try_recv().is_err(),
            "shell should submit exactly one request for {query:?}"
        );
    }
}

#[test]
fn query_csv_quotes_and_escapes_fields() {
    let (port, _) = spawn_collector(result_payload("a,b", "say \"hi\"\nnext"));
    let dsn = format!("loza://127.0.0.1:{port}/events",);
    let output = run(&[
        "query",
        "--dsn",
        &dsn,
        "--query",
        "from events",
        "--format",
        "csv",
    ]);
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("name,note"));
    assert!(
        stdout.contains("\"a,b\",\"say \"\"hi\"\"\nnext\"\n"),
        "CSV must quote commas and double embedded quotes/newlines: {stdout:?}"
    );
}

#[test]
fn cli_help_and_version_flags_succeed() {
    for flag in ["--help", "-h"] {
        for args in [&[flag][..], &["--json", flag][..], &[flag, "--json"][..]] {
            let output = run(args);
            assert!(
                output.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(String::from_utf8_lossy(&output.stdout).contains("Usage:"));
        }
    }

    for flag in ["--version", "-v"] {
        for args in [&[flag][..], &["--json", flag][..], &[flag, "--json"][..]] {
            let output = run(args);
            assert!(
                output.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(
                String::from_utf8_lossy(&output.stdout),
                format!("lql {}\n", env!("CARGO_PKG_VERSION"))
            );
        }
    }
}

#[test]
fn docker_default_argument_is_a_supported_version_flag() {
    let dockerfile = include_str!("../Dockerfile");
    assert!(dockerfile
        .lines()
        .any(|line| line.trim() == r#"CMD ["--version"]"#));

    let output = run(&["--version"]);
    assert!(output.status.success());
}
#[test]
fn command_option_value_matching_action_flag_does_not_intercept_dispatch() {
    let (port, requests) = spawn_collector(result_payload("ok", "done"));
    let dsn = format!("loza://127.0.0.1:{port}/events");
    let output = run(&[
        "query",
        "--dsn",
        &dsn,
        "--query",
        "from events",
        "--service",
        "--version",
    ]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let request = requests
        .recv_timeout(Duration::from_secs(5))
        .expect("collector should receive the query");
    assert!(
        request
            .to_ascii_lowercase()
            .contains("x-loza-service: --version"),
        "{request}"
    );
}

#[test]
fn check_json_returns_multiple_enriched_diagnostics_with_four_digit_codes() {
    let query = "from events\n| where missing_a = 1\n| bogus_stage x\n| where missing_b = 2";
    let output = run(&["check", "--json", "--diagnostic-codes", "v2", query]);
    assert!(!output.status.success());
    let body: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(body["ok"], false);
    assert_eq!(body["diagnostic_code_version"], "v2");
    let diags = body["diagnostics"].as_array().unwrap();
    assert_eq!(diags.len(), 3);
    for diag in diags {
        let obj = diag.as_object().unwrap();
        for key in [
            "code",
            "canonical_code",
            "legacy_code",
            "severity",
            "message",
            "primary_span",
            "line",
            "column",
            "labels",
            "note",
            "fix",
        ] {
            assert!(obj.contains_key(key), "missing key '{key}' in {diag}");
        }
        let code = diag["code"].as_str().unwrap();
        assert!(code.starts_with("LQL") && code.len() == 7, "code={code}");
        let legacy = diag["legacy_code"].as_str().unwrap();
        assert!(
            legacy.starts_with("LQL") && legacy.len() == 6,
            "legacy={legacy}"
        );
        assert!(diag["line"].as_u64().unwrap() >= 2);
        assert!(diag["column"].as_u64().unwrap() >= 1);
    }
}

#[test]
fn cli_offline_and_query_reject_oversized_stdin() {
    let oversized = "a".repeat(lql::CompileLimits::default().max_query_bytes + 64);

    // `lql compile --json` reading stdin
    let mut child = Command::new(env!("CARGO_BIN_EXE_lql"))
        .args(["compile", "--json"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("LQL CLI should start");
    {
        let stdin = child.stdin.as_mut().unwrap();
        let _ = stdin.write_all(oversized.as_bytes());
    }
    let output = child.wait_with_output().unwrap();
    assert!(!output.status.success());
    let body: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(body["ok"], false);
    assert!(body["error"]
        .as_str()
        .unwrap()
        .contains("exceeds maximum size"));

    // `lql query --dsn ...` reading stdin
    let mut child = Command::new(env!("CARGO_BIN_EXE_lql"))
        .args(["query", "--dsn", "loza://127.0.0.1:1/events"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("LQL CLI should start");
    {
        let stdin = child.stdin.as_mut().unwrap();
        let _ = stdin.write_all(oversized.as_bytes());
    }
    let output = child.wait_with_output().unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("exceeds maximum size"), "{stderr}");
}

#[test]
fn cli_shell_rejects_oversized_stdin_line_and_keeps_running() {
    let oversized = "x".repeat(lql::CompileLimits::default().max_query_bytes + 64);
    let mut child = Command::new(env!("CARGO_BIN_EXE_lql"))
        .args(["shell", "loza://127.0.0.1:1/events"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("LQL CLI should start");
    {
        let stdin = child.stdin.as_mut().unwrap();
        let _ = writeln!(stdin, "{oversized}");
        let _ = writeln!(stdin, "\\q");
    }
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("exceeds maximum size"), "{stderr}");
}

#[test]
fn cli_format_and_check_mode_work_in_text_and_json() {
    let unformatted = "FROM events | WHERE level = 'error' | TAKE 5";
    let expected = "from events\n| where level = \"error\"\n| limit 5";

    let text_out = run(&["format", unformatted]);
    assert!(text_out.status.success());
    assert_eq!(
        String::from_utf8_lossy(&text_out.stdout).trim_end_matches('\n'),
        expected
    );

    let json_out = run(&["format", "--json", unformatted]);
    assert!(json_out.status.success());
    let body: serde_json::Value = serde_json::from_slice(&json_out.stdout).unwrap();
    assert_eq!(body["ok"], true);
    assert_eq!(body["formatted"], expected);
    assert_eq!(body["changed"], true);

    let check_fail = run(&["format", "--check", unformatted]);
    assert!(!check_fail.status.success());

    let check_fail_json = run(&["format", "--check", "--json", unformatted]);
    assert!(!check_fail_json.status.success());
    let fail_body: serde_json::Value = serde_json::from_slice(&check_fail_json.stdout).unwrap();
    assert_eq!(fail_body["ok"], false);
    assert_eq!(fail_body["changed"], true);

    let check_pass = run(&["format", "--check", expected]);
    assert!(check_pass.status.success());

    let check_pass_json = run(&["format", "--check", "--json", expected]);
    assert!(check_pass_json.status.success());
    let pass_body: serde_json::Value = serde_json::from_slice(&check_pass_json.stdout).unwrap();
    assert_eq!(pass_body["ok"], true);
    assert_eq!(pass_body["changed"], false);
}

#[test]
fn cli_complete_explain_functions_ast_and_fields_work() {
    let query = "from events | extend latency_s = duration_ms / 1000.0 | where lat";
    let pos = query.len().to_string();

    let comp_json = run(&["complete", "--position", &pos, "--json", query]);
    assert!(comp_json.status.success());
    let comp_body: serde_json::Value = serde_json::from_slice(&comp_json.stdout).unwrap();
    assert_eq!(comp_body["ok"], true);
    assert!(comp_body["items"]
        .as_array()
        .unwrap()
        .iter()
        .any(|item| item["label"] == "latency_s" && item["kind"] == "alias"));

    let comp_text = run(&["complete", "--position", &pos, query]);
    assert!(comp_text.status.success());
    assert!(String::from_utf8_lossy(&comp_text.stdout).contains("latency_s"));

    let explain_query = r#"from events | where message = "do-not-leak" | summarize p95(duration_ms) by service | limit 5"#;
    let explain_json = run(&["explain", "--target", "postgres", "--json", explain_query]);
    assert!(explain_json.status.success());
    let explain_raw = String::from_utf8_lossy(&explain_json.stdout);
    assert!(!explain_raw.contains("do-not-leak"));
    let explain_body: serde_json::Value = serde_json::from_str(&explain_raw).unwrap();
    assert_eq!(explain_body["ok"], true);
    assert_eq!(explain_body["target"], "postgresql");
    assert!(explain_body["stages"].is_array());
    assert!(explain_body["output_schema"].is_array());
    assert!(explain_body["capabilities"].is_array());
    assert!(explain_body["parameters"].is_array());

    let explain_text = run(&["explain", explain_query]);
    assert!(explain_text.status.success());
    let explain_text_str = String::from_utf8_lossy(&explain_text.stdout);
    assert!(explain_text_str.contains("Target: duckdb"));
    assert!(!explain_text_str.contains("do-not-leak"));

    let funcs_json = run(&["functions", "--json"]);
    assert!(funcs_json.status.success());
    let funcs_body: serde_json::Value = serde_json::from_slice(&funcs_json.stdout).unwrap();
    assert_eq!(funcs_body["ok"], true);
    assert!(!funcs_body["functions"].as_array().unwrap().is_empty());

    let funcs_text = run(&["functions"]);
    assert!(funcs_text.status.success());
    assert!(String::from_utf8_lossy(&funcs_text.stdout).contains("tolower"));

    let ast_json = run(&["ast", "--json", "from events | limit 5"]);
    assert!(ast_json.status.success());
    let ast_body: serde_json::Value = serde_json::from_slice(&ast_json.stdout).unwrap();
    assert_eq!(ast_body["ok"], true);
    assert_eq!(ast_body["ast"]["statements"].as_array().unwrap().len(), 2);

    let ast_text = run(&["ast", "from events | limit 5"]);
    assert!(ast_text.status.success());
    let ast_text_body: serde_json::Value = serde_json::from_slice(&ast_text.stdout).unwrap();
    assert_eq!(ast_text_body["statements"].as_array().unwrap().len(), 2);
}

#[test]
fn shell_fields_prints_sorted_fields_matching_cli_fields() {
    let cli_fields = run(&["fields"]);
    assert!(cli_fields.status.success());
    let expected: Vec<String> = String::from_utf8_lossy(&cli_fields.stdout)
        .lines()
        .map(String::from)
        .collect();
    let mut sorted = expected.clone();
    sorted.sort();
    assert_eq!(expected, sorted);
    assert!(!expected.is_empty());

    let mut child = Command::new(env!("CARGO_BIN_EXE_lql"))
        .args(["shell", "loza://127.0.0.1:1/events"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("LQL CLI should start");
    {
        let stdin = child.stdin.as_mut().unwrap();
        write!(stdin, "\\fields\n\\q\n").unwrap();
    }
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("unknown shell command"),
        "\\fields must be handled in shell, stderr: {stderr}"
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let shell_lines: Vec<String> = stdout
        .lines()
        .map(|line| line.trim_start_matches("lql> ").to_string())
        .filter(|line| !line.is_empty())
        .collect();
    assert_eq!(shell_lines, expected);
}

fn diagnostic_error_payload() -> String {
    serde_json::json!({
        "error": "invalid LQL query",
        "diagnostics": [
            {
                "code": "LQL1002",
                "severity": "error",
                "message": "unknown field 'missing'",
                "primary_span": {"start": 20, "end": 27}
            }
        ]
    })
    .to_string()
}

#[test]
fn live_query_renders_structured_diagnostics_in_text_and_json() {
    let (port, _) = spawn_collector_with_status("400 Bad Request", diagnostic_error_payload());
    let dsn = format!("loza://127.0.0.1:{port}/events");
    let query = "from events | where missing = 1";

    let text_output = run(&["query", "--dsn", &dsn, "--query", query]);
    assert!(!text_output.status.success());
    let stderr = String::from_utf8_lossy(&text_output.stderr);
    assert!(
        stderr.contains("error[LQL1002]: unknown field 'missing'")
            && stderr.contains("--> 1:21")
            && stderr.contains("^^^^^^^"),
        "expected rendered diagnostic with span: {stderr}"
    );

    let (json_port, _) = spawn_collector_with_status("400 Bad Request", diagnostic_error_payload());
    let json_dsn = format!("loza://127.0.0.1:{json_port}/events");
    let json_output = run(&["query", "--json", "--dsn", &json_dsn, "--query", query]);
    assert!(!json_output.status.success());
    let body: serde_json::Value = serde_json::from_slice(&json_output.stdout).unwrap();
    assert_eq!(body["ok"], false);
    assert_eq!(body["error"], "invalid LQL query");
    assert_eq!(body["diagnostics"][0]["code"], "LQL1002");
    assert_eq!(body["diagnostics"][0]["message"], "unknown field 'missing'");
}

#[test]
fn live_query_falls_back_cleanly_on_non_standard_diagnostic_json() {
    let payload = serde_json::json!({
        "error": "query rejected",
        "diagnostics": [{"detail": "custom server diagnostic"}]
    })
    .to_string();
    let (port, _) = spawn_collector_with_status("400 Bad Request", payload);
    let dsn = format!("loza://127.0.0.1:{port}/events");
    let output = run(&["query", "--dsn", &dsn, "--query", "from events"]);
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("query rejected"), "{stderr}");
    assert!(stderr.contains("custom server diagnostic"), "{stderr}");
}

#[test]
fn shell_renders_structured_diagnostics_on_live_query_error() {
    let (port, _) = spawn_collector_with_status("400 Bad Request", diagnostic_error_payload());
    let dsn = format!("loza://127.0.0.1:{port}/events");
    let mut child = Command::new(env!("CARGO_BIN_EXE_lql"))
        .args(["shell", &dsn])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("LQL CLI should start");
    {
        let stdin = child.stdin.as_mut().unwrap();
        write!(stdin, "from events | where missing = 1;\n\\q\n").unwrap();
    }
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("error[LQL1002]: unknown field 'missing'")
            && stderr.contains("--> 1:21")
            && stderr.contains("^^^^^^^"),
        "expected rendered diagnostic in shell stderr: {stderr}"
    );
}

#[test]
fn shell_connect_switches_target_when_started_with_endpoint_and_collector() {
    let (port_a, requests_a) = spawn_collector(result_payload("a", "first"));
    let (port_b, requests_b) = spawn_collector(result_payload("b", "second"));
    let endpoint_a = format!("http://127.0.0.1:{port_a}");
    let dsn_b = format!("loza://127.0.0.1:{port_b}/second?env=prod&service=api");

    let mut child = Command::new(env!("CARGO_BIN_EXE_lql"))
        .args([
            "shell",
            "--endpoint",
            &endpoint_a,
            "--collector",
            "first",
            "--env",
            "staging",
            "--service",
            "billing",
            "--api-key-env",
            "LQL_TEST_RECONNECT_KEY",
        ])
        .env("LQL_TEST_RECONNECT_KEY", "session-api-key")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("LQL CLI should start");
    {
        let stdin = child.stdin.as_mut().unwrap();
        write!(stdin, "\\connect {dsn_b}\nfrom events;\n\\q\n").unwrap();
    }
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("connected"), "{stdout}");

    assert!(
        requests_a.try_recv().is_err(),
        "original endpoint should not receive query after \\connect"
    );
    let request = requests_b
        .recv_timeout(Duration::from_secs(5))
        .expect("reconnected collector should receive query");
    let lower = request.to_ascii_lowercase();
    assert!(
        request.contains("/collectors/second/lql/query"),
        "query should target new collector: {request}"
    );
    assert!(
        request.contains("Bearer session-api-key"),
        "api_key must survive \\connect: {request}"
    );
    assert!(
        lower.contains("x-loza-env: prod"),
        "new DSN env should replace old env: {request}"
    );
    assert!(
        lower.contains("x-loza-service: api"),
        "new DSN service should replace old service: {request}"
    );
}

#[test]
fn shell_failed_connect_rolls_back_config_and_keeps_original_connection() {
    let (port, requests) = spawn_collector(result_payload("ok", "original"));
    let endpoint = format!("http://127.0.0.1:{port}");

    let mut child = Command::new(env!("CARGO_BIN_EXE_lql"))
        .args(["shell", "--endpoint", &endpoint, "--collector", "original"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("LQL CLI should start");
    {
        let stdin = child.stdin.as_mut().unwrap();
        write!(
            stdin,
            "\\connect not-a-valid-dsn\n\\database analytics\nfrom events;\n\\q\n"
        )
        .unwrap();
    }
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("invalid DSN"), "{stderr}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("database connection selected"), "{stdout}");

    let request = requests
        .recv_timeout(Duration::from_secs(5))
        .expect("original collector should still receive query after failed \\connect");
    assert!(
        request.contains("/collectors/original/lql/query"),
        "original collector must stay active: {request}"
    );
    assert!(
        request.contains("\"connection\":\"analytics\""),
        "subsequent \\database should rebuild against preserved config: {request}"
    );
}

#[test]
fn query_rejects_unset_or_empty_credential_env_vars() {
    let dsn = "loza://127.0.0.1:9308/events";

    let unset_api_key = Command::new(env!("CARGO_BIN_EXE_lql"))
        .args([
            "query",
            "--dsn",
            dsn,
            "--api-key-env",
            "LQL_TEST_MISSING_API_KEY",
            "--query",
            "from events",
        ])
        .env_remove("LQL_TEST_MISSING_API_KEY")
        .output()
        .expect("LQL CLI should start");
    assert!(!unset_api_key.status.success());
    let stderr = String::from_utf8_lossy(&unset_api_key.stderr);
    assert!(stderr.contains("LQL_TEST_MISSING_API_KEY"), "{stderr}");
    assert!(stderr.contains("not set"), "{stderr}");

    let empty_api_key = Command::new(env!("CARGO_BIN_EXE_lql"))
        .args([
            "query",
            "--dsn",
            dsn,
            "--api-key-env",
            "LQL_TEST_EMPTY_API_KEY",
            "--query",
            "from events",
        ])
        .env("LQL_TEST_EMPTY_API_KEY", "")
        .output()
        .expect("LQL CLI should start");
    assert!(!empty_api_key.status.success());
    let stderr = String::from_utf8_lossy(&empty_api_key.stderr);
    assert!(stderr.contains("LQL_TEST_EMPTY_API_KEY"), "{stderr}");
    assert!(stderr.contains("empty"), "{stderr}");

    let unset_password = Command::new(env!("CARGO_BIN_EXE_lql"))
        .args([
            "query",
            "--dsn",
            dsn,
            "--username",
            "alice",
            "--password-env",
            "LQL_TEST_MISSING_PASSWORD",
            "--query",
            "from events",
        ])
        .env_remove("LQL_TEST_MISSING_PASSWORD")
        .output()
        .expect("LQL CLI should start");
    assert!(!unset_password.status.success());
    let stderr = String::from_utf8_lossy(&unset_password.stderr);
    assert!(stderr.contains("LQL_TEST_MISSING_PASSWORD"), "{stderr}");
    assert!(stderr.contains("not set"), "{stderr}");

    let empty_password = Command::new(env!("CARGO_BIN_EXE_lql"))
        .args([
            "query",
            "--dsn",
            dsn,
            "--username",
            "alice",
            "--password-env",
            "LQL_TEST_EMPTY_PASSWORD",
            "--query",
            "from events",
        ])
        .env("LQL_TEST_EMPTY_PASSWORD", "")
        .output()
        .expect("LQL CLI should start");
    assert!(!empty_password.status.success());
    let stderr = String::from_utf8_lossy(&empty_password.stderr);
    assert!(stderr.contains("LQL_TEST_EMPTY_PASSWORD"), "{stderr}");
    assert!(stderr.contains("empty"), "{stderr}");
}

#[test]
fn query_rejects_invalid_limit_flags() {
    let dsn = "loza://127.0.0.1:9308/events";
    for bad in ["0", "1001", "-5", "abc"] {
        let output = run(&[
            "query",
            "--dsn",
            dsn,
            "--query",
            "from events",
            "--limit",
            bad,
        ]);
        assert!(!output.status.success(), "expected --limit {bad} to fail");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("--limit"), "stderr for {bad}: {stderr}");
    }

    let json_output = run(&[
        "query",
        "--json",
        "--dsn",
        dsn,
        "--query",
        "from events",
        "--limit",
        "0",
    ]);
    assert!(!json_output.status.success());
    let body: serde_json::Value = serde_json::from_slice(&json_output.stdout).unwrap();
    assert_eq!(body["ok"], false);
    assert!(body["error"].as_str().unwrap().contains("--limit"));
}

#[test]
fn cli_complete_rejects_oversized_stdin() {
    let oversized = format!(
        "from events | where message = \"{}\"",
        "a".repeat(lql::limits::DEFAULT_MAX_QUERY_BYTES + 64)
    );
    let mut child = Command::new(env!("CARGO_BIN_EXE_lql"))
        .args(["complete", "--json"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("LQL CLI should start");
    {
        let stdin = child.stdin.as_mut().unwrap();
        stdin.write_all(oversized.as_bytes()).unwrap();
    }
    let output = child.wait_with_output().unwrap();
    assert!(!output.status.success());
    let body: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(body["ok"], false);
}
