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
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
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
    assert!(body["diagnostics"][0]["message"]
        .as_str()
        .unwrap()
        .contains("unknown field"));
    assert_eq!(body["diagnostics"][0]["code"], "LQL102");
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
