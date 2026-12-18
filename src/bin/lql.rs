#[cfg(target_arch = "wasm32")]
fn main() {}

#[cfg(not(target_arch = "wasm32"))]
fn main() {
    cli::main();
}

#[cfg(not(target_arch = "wasm32"))]
mod cli {
    use std::collections::HashMap;
    use std::io::{self, BufRead, BufReader, Read, Write};

    use lql_client::{Client, ConnectionConfig, QueryValue};
    use serde_json::json;

    pub(super) fn main() {
        let args: Vec<String> = std::env::args().collect();
        let action_flag = args
            .iter()
            .skip(1)
            .take_while(|argument| {
                matches!(
                    argument.as_str(),
                    "--json" | "--help" | "-h" | "--version" | "-v"
                )
            })
            .find_map(|argument| match argument.as_str() {
                "--help" | "-h" => Some("help"),
                "--version" | "-v" => Some("version"),
                _ => None,
            });
        match action_flag {
            Some("help") => {
                print_usage();
                return;
            }
            Some("version") => {
                println!("lql {}", env!("CARGO_PKG_VERSION"));
                return;
            }
            _ => {}
        }
        let json_output = args.iter().skip(1).any(|arg| arg == "--json");
        let code_version = resolve_diagnostic_code_version(&args[1..], json_output);
        let mut command_index = None;
        let mut idx = 1;
        while idx < args.len() {
            let arg = args[idx].as_str();
            if arg == "--diagnostic-codes" {
                idx += 2;
                continue;
            }
            if arg.starts_with("--diagnostic-codes=") {
                idx += 1;
                continue;
            }
            if !arg.starts_with('-') {
                command_index = Some(idx);
                break;
            }
            idx += 1;
        }
        let Some(command_index) = command_index else {
            print_usage();
            std::process::exit(1);
        };
        let command = args[command_index].as_str();
        match command {
            "serve" => run_serve(&args, command_index),
            "compile" | "compile-ch" | "check" => run_offline(
                command,
                &args[command_index + 1..],
                json_output,
                code_version,
            ),
            "format" => run_format(&args[command_index + 1..], json_output, code_version),
            "complete" => run_complete(&args[command_index + 1..], json_output, code_version),
            "explain" => run_explain(&args[command_index + 1..], json_output, code_version),
            "functions" => run_functions(json_output),
            "ast" => run_ast(&args[command_index + 1..], json_output, code_version),
            "fields" => run_fields(json_output),
            "manifest" => run_manifest(),
            "catalog" => println!("{}", lql::language_catalog_json()),
            "query" => run_query(&args[command_index + 1..], json_output),
            "connect" | "shell" => run_shell(&args[command_index + 1..]),
            _ => emit_message_error(json_output, &format!("unknown command: {}", command)),
        }
    }

    fn resolve_diagnostic_code_version(
        args: &[String],
        json_output: bool,
    ) -> lql::DiagnosticCodeVersion {
        let mut i = 0usize;
        while i < args.len() {
            let arg = args[i].as_str();
            if arg == "--" {
                break;
            }
            if arg == "--diagnostic-codes" {
                let Some(raw) = args.get(i + 1) else {
                    emit_message_error(
                        json_output,
                        "--diagnostic-codes requires a value (v1 or v2)",
                    );
                };
                return raw
                    .parse::<lql::DiagnosticCodeVersion>()
                    .unwrap_or_else(|err| {
                        emit_message_error(json_output, &err);
                    });
            }
            if let Some(raw) = arg.strip_prefix("--diagnostic-codes=") {
                return raw
                    .parse::<lql::DiagnosticCodeVersion>()
                    .unwrap_or_else(|err| {
                        emit_message_error(json_output, &err);
                    });
            }
            i += 1;
        }
        if let Ok(raw) = std::env::var("LQL_DIAGNOSTIC_CODES") {
            if !raw.trim().is_empty() {
                return raw
                    .parse::<lql::DiagnosticCodeVersion>()
                    .unwrap_or_else(|err| {
                        emit_message_error(json_output, &err);
                    });
            }
        }
        lql::DiagnosticCodeVersion::V1
    }

    fn run_serve(args: &[String], command_index: usize) {
        if args.get(command_index + 1).map(String::as_str) != Some("--stdio") {
            emit_message_error(false, "serve requires --stdio");
        }
        if let Err(error) = lql::protocol::serve_stdio(BufReader::new(io::stdin()), io::stdout()) {
            eprintln!("protocol error: {}", error);
            std::process::exit(1);
        }
    }

    fn parse_cli_target(value: &str, json_output: bool) -> lql::Target {
        lql::Target::parse(value).unwrap_or_else(|_| {
            emit_message_error(json_output, &format!("unsupported target: {value}"))
        })
    }

    fn analysis_options_for_target(target: lql::Target) -> lql::AnalysisOptions {
        match target {
            lql::Target::DuckDB => lql::AnalysisOptions::duckdb(),
            lql::Target::ClickHouse => lql::AnalysisOptions::clickhouse(),
            lql::Target::PostgreSQL => lql::AnalysisOptions::postgres(),
        }
    }

    fn max_cli_input_bytes() -> usize {
        lql::CompileLimits::default().max_query_bytes
    }

    /// Read at most `max_bytes` from `reader` using `Read::take`, rejecting
    /// oversized inputs without unbounded heap growth.
    fn read_bounded_stdin<R: Read>(reader: R, max_bytes: usize) -> Result<String, String> {
        let mut buf = Vec::new();
        let cap = (max_bytes as u64).saturating_add(1);
        reader
            .take(cap)
            .read_to_end(&mut buf)
            .map_err(|err| format!("failed to read stdin: {err}"))?;
        if buf.len() > max_bytes {
            return Err(format!(
                "stdin input exceeds maximum size of {max_bytes} bytes"
            ));
        }
        String::from_utf8(buf).map_err(|_| "stdin input is not valid UTF-8".to_string())
    }

    enum ShellLine {
        Eof,
        Line(String),
        TooLong,
        InvalidUtf8,
    }

    fn read_shell_line_bounded<R: BufRead>(
        reader: &mut R,
        max_bytes: usize,
    ) -> io::Result<ShellLine> {
        let mut buf = Vec::new();
        let mut too_long = false;
        loop {
            let available = reader.fill_buf()?;
            if available.is_empty() {
                return if too_long {
                    Ok(ShellLine::TooLong)
                } else if buf.is_empty() {
                    Ok(ShellLine::Eof)
                } else {
                    match String::from_utf8(buf) {
                        Ok(line) => Ok(ShellLine::Line(line)),
                        Err(_) => Ok(ShellLine::InvalidUtf8),
                    }
                };
            }
            if let Some(pos) = available.iter().position(|&byte| byte == b'\n') {
                let (chunk, _) = available.split_at(pos);
                if !too_long && buf.len() + chunk.len() <= max_bytes {
                    buf.extend_from_slice(chunk);
                    reader.consume(pos + 1);
                    if buf.last() == Some(&b'\r') {
                        buf.pop();
                    }
                    return match String::from_utf8(buf) {
                        Ok(line) => Ok(ShellLine::Line(line)),
                        Err(_) => Ok(ShellLine::InvalidUtf8),
                    };
                }
                reader.consume(pos + 1);
                return Ok(ShellLine::TooLong);
            }
            let len = available.len();
            if !too_long && buf.len() + len <= max_bytes {
                buf.extend_from_slice(available);
            } else {
                too_long = true;
                buf.clear();
            }
            reader.consume(len);
        }
    }

    fn collect_positional_query(
        command_args: &[String],
        value_flags: &[&str],
        bool_flags: &[&str],
        trim_input: bool,
        allow_empty: bool,
        json_output: bool,
    ) -> String {
        let mut query_parts = Vec::new();
        let mut i = 0usize;
        while i < command_args.len() {
            let arg = command_args[i].as_str();
            if arg == "--json"
                || arg.starts_with("--diagnostic-codes=")
                || bool_flags.contains(&arg)
            {
                i += 1;
                continue;
            }
            if arg == "--diagnostic-codes" || value_flags.contains(&arg) {
                if i + 1 >= command_args.len() {
                    emit_message_error(json_output, &format!("{arg} requires a value"));
                }
                i += 2;
                continue;
            }
            query_parts.push(arg);
            i += 1;
        }
        let mut input = if query_parts.is_empty() {
            read_bounded_stdin(io::stdin(), max_cli_input_bytes())
                .unwrap_or_else(|err| emit_message_error(json_output, &err))
        } else {
            query_parts.join(" ")
        };
        if trim_input {
            input = input.trim().to_string();
        }
        if !allow_empty && input.trim().is_empty() {
            emit_message_error(json_output, "empty query");
        }
        input
    }

    fn run_offline(
        command: &str,
        command_args: &[String],
        json_output: bool,
        code_version: lql::DiagnosticCodeVersion,
    ) {
        let default_target = if command == "compile-ch" {
            lql::Target::ClickHouse
        } else {
            lql::Target::DuckDB
        };
        let (options, query_args) = parse_offline_args(command_args, default_target)
            .unwrap_or_else(|error| emit_message_error(json_output, &error));
        let mut input = if query_args.is_empty() {
            read_bounded_stdin(io::stdin(), max_cli_input_bytes())
                .unwrap_or_else(|err| emit_message_error(json_output, &err))
        } else {
            query_args.join(" ")
        };
        input = input.trim().to_string();
        if input.is_empty() {
            emit_message_error(json_output, "empty query");
        }
        match command {
            "compile" | "compile-ch" => match lql::compile_with_options(&input, &options) {
                Ok(plan) => {
                    let mut value = serde_json::to_value(&plan).unwrap_or_else(|_| json!({}));
                    value["ok"] = json!(true);
                    emit_success(json_output, value, &plan.sql);
                }
                Err(bundle) => emit_diagnostics(json_output, code_version, &bundle, &input),
            },
            "check" => match lql::check_with_options(&input, &options) {
                Ok(_) if json_output => println!("{}", json!({"ok": true, "valid": true})),
                Ok(_) => println!("ok"),
                Err(bundle) => emit_diagnostics(json_output, code_version, &bundle, &input),
            },
            _ => unreachable!(),
        }
    }

    fn parse_offline_args(
        args: &[String],
        default_target: lql::Target,
    ) -> Result<(lql::CompileOptions, Vec<String>), String> {
        let mut options = lql::CompileOptions::new(default_target);
        let mut params_map = serde_json::Map::new();
        let mut query_args = Vec::new();
        let mut index = 0;
        let mut after_double_dash = false;

        while index < args.len() {
            let arg = args[index].as_str();
            if after_double_dash {
                query_args.push(args[index].clone());
                index += 1;
                continue;
            }
            match arg {
                "--" => {
                    after_double_dash = true;
                    index += 1;
                }
                "--json" => {
                    index += 1;
                }
                "--diagnostic-codes" => {
                    let _ = args.get(index + 1).ok_or_else(|| {
                        "--diagnostic-codes requires a value (v1 or v2)".to_string()
                    })?;
                    index += 2;
                }
                flag if flag.starts_with("--diagnostic-codes=") => {
                    index += 1;
                }
                "--target" => {
                    let value = args
                        .get(index + 1)
                        .ok_or_else(|| "--target requires a value".to_string())?;
                    options.target = lql::Target::parse(value)?;
                    index += 2;
                }
                "--param" | "--param-string" => {
                    let force_string = arg == "--param-string";
                    let raw = args
                        .get(index + 1)
                        .ok_or_else(|| format!("{arg} requires name=value"))?;
                    let (name, value) = parse_parameter_binding(arg, raw, force_string)?;
                    let encoded = serde_json::to_value(value)
                        .map_err(|error| format!("parameter serialization failed: {error}"))?;
                    params_map.insert(name, encoded);
                    index += 2;
                }
                "--schema" => {
                    let raw = args.get(index + 1).ok_or_else(|| {
                        "--schema requires a JSON document or file path".to_string()
                    })?;
                    let value = load_json_arg("--schema", raw)?;
                    options.schema = if value.is_null() {
                        lql::SchemaSource::Default
                    } else {
                        lql::SchemaSource::Document(value)
                    };
                    index += 2;
                }
                "--policy" => {
                    let raw = args.get(index + 1).ok_or_else(|| {
                        "--policy requires a JSON document or file path".to_string()
                    })?;
                    let value = load_json_arg("--policy", raw)?;
                    options.policy = lql::QueryPolicy::from_value(&value)?;
                    index += 2;
                }
                "--scope" => {
                    let raw = args
                        .get(index + 1)
                        .ok_or_else(|| "--scope requires a JSON object or file path".to_string())?;
                    options.scope = load_json_arg("--scope", raw)?;
                    index += 2;
                }
                flag if flag.starts_with('-') => {
                    return Err(format!("unknown option: {flag}"));
                }
                _ => {
                    query_args.push(args[index].clone());
                    index += 1;
                }
            }
        }

        if !params_map.is_empty() {
            options.parameters = serde_json::Value::Object(params_map);
        }
        Ok((options, query_args))
    }

    fn load_json_arg(flag: &str, raw: &str) -> Result<serde_json::Value, String> {
        if let Some(path) = raw.strip_prefix('@') {
            let contents = std::fs::read_to_string(path)
                .map_err(|error| format!("failed to read {flag} file '{path}': {error}"))?;
            return serde_json::from_str(&contents)
                .map_err(|error| format!("invalid {flag} JSON in '{path}': {error}"));
        }
        match serde_json::from_str(raw) {
            Ok(value) => Ok(value),
            Err(json_error) => {
                if std::path::Path::new(raw).is_file() {
                    let contents = std::fs::read_to_string(raw)
                        .map_err(|error| format!("failed to read {flag} file '{raw}': {error}"))?;
                    serde_json::from_str(&contents)
                        .map_err(|error| format!("invalid {flag} JSON in '{raw}': {error}"))
                } else {
                    Err(format!("invalid {flag} JSON: {json_error}"))
                }
            }
        }
    }

    fn parse_parameter_binding(
        flag: &str,
        raw: &str,
        force_string: bool,
    ) -> Result<(String, QueryValue), String> {
        let (name, value) = raw
            .split_once('=')
            .ok_or_else(|| format!("{flag} requires name=value"))?;
        if name.is_empty() {
            return Err(format!("{flag} name cannot be empty"));
        }
        let value = if force_string {
            QueryValue::new("string", value)
        } else {
            typed_value(value)?
        };
        Ok((name.to_string(), value))
    }

    fn run_format(
        command_args: &[String],
        json_output: bool,
        code_version: lql::DiagnosticCodeVersion,
    ) {
        let check_mode = command_args.iter().any(|arg| arg == "--check");
        let input =
            collect_positional_query(command_args, &[], &["--check"], false, false, json_output);
        match lql::format(&input) {
            Ok(result) => {
                if check_mode {
                    if result.changed {
                        if json_output {
                            println!(
                                "{}",
                                json!({
                                    "ok": false,
                                    "formatted": result.formatted,
                                    "changed": true
                                })
                            );
                        } else {
                            eprintln!("query is not canonically formatted");
                        }
                        std::process::exit(1);
                    } else if json_output {
                        println!(
                            "{}",
                            json!({
                                "ok": true,
                                "formatted": result.formatted,
                                "changed": false
                            })
                        );
                    }
                } else {
                    emit_success(
                        json_output,
                        json!({
                            "ok": true,
                            "formatted": result.formatted,
                            "changed": result.changed
                        }),
                        &result.formatted,
                    );
                }
            }
            Err(bundle) => emit_diagnostics(json_output, code_version, &bundle, &input),
        }
    }

    fn run_complete(
        command_args: &[String],
        json_output: bool,
        code_version: lql::DiagnosticCodeVersion,
    ) {
        let target = flag_value(command_args, "--target")
            .map(|value| parse_cli_target(&value, json_output))
            .unwrap_or(lql::Target::DuckDB);
        let position_arg = flag_value(command_args, "--position").map(|raw| {
            raw.parse::<usize>().unwrap_or_else(|_| {
                emit_message_error(json_output, &format!("invalid --position value: {raw}"))
            })
        });
        let input = collect_positional_query(
            command_args,
            &["--position", "--target"],
            &[],
            false,
            true,
            json_output,
        );
        let position = position_arg.unwrap_or(input.len());
        let schema = lql::Schema::default_for(target);
        match lql::complete_with_limits(
            &input,
            position,
            target,
            &schema,
            &lql::CompileLimits::default(),
        ) {
            Ok(result) => {
                if json_output {
                    let mut value = serde_json::to_value(&result).unwrap_or_else(|_| json!({}));
                    value["ok"] = json!(true);
                    println!("{}", value);
                } else {
                    for item in &result.items {
                        println!("{}", item.label);
                    }
                }
            }
            Err(bundle) => emit_diagnostics(json_output, code_version, &bundle, &input),
        }
    }

    fn run_explain(
        command_args: &[String],
        json_output: bool,
        code_version: lql::DiagnosticCodeVersion,
    ) {
        let target = flag_value(command_args, "--target")
            .map(|value| parse_cli_target(&value, json_output))
            .unwrap_or(lql::Target::DuckDB);
        let input =
            collect_positional_query(command_args, &["--target"], &[], true, false, json_output);
        let options = analysis_options_for_target(target);
        match lql::explain(&input, &options) {
            Ok(plan) => {
                let mut value = serde_json::to_value(&plan).unwrap_or_else(|_| json!({}));
                value["ok"] = json!(true);
                emit_success(json_output, value, &plan.render_text());
            }
            Err(bundle) => emit_diagnostics(json_output, code_version, &bundle, &input),
        }
    }

    fn run_functions(json_output: bool) {
        let functions = lql::functions();
        if json_output {
            println!("{}", json!({"ok": true, "functions": functions}));
        } else {
            for func in functions {
                println!("{} ({}) -> {}", func.name, func.arity, func.return_type);
            }
        }
    }

    fn run_ast(
        command_args: &[String],
        json_output: bool,
        code_version: lql::DiagnosticCodeVersion,
    ) {
        let input = collect_positional_query(command_args, &[], &[], true, false, json_output);
        match lql::ast(&input) {
            Ok(pipeline) => {
                if json_output {
                    println!("{}", json!({"ok": true, "ast": pipeline}));
                } else {
                    let pretty = serde_json::to_string_pretty(&pipeline)
                        .unwrap_or_else(|_| "{}".to_string());
                    println!("{}", pretty);
                }
            }
            Err(bundle) => emit_diagnostics(json_output, code_version, &bundle, &input),
        }
    }

    fn run_fields(json_output: bool) {
        let fields = lql::known_fields();
        if json_output {
            println!("{}", json!({"ok": true, "fields": fields}));
        } else {
            for field in fields {
                println!("{}", field);
            }
        }
    }

    fn run_manifest() {
        let manifest = lql::manifest::language_manifest();
        match serde_json::to_string_pretty(&manifest) {
            Ok(json) => println!("{}", json),
            Err(err) => emit_message_error(true, &format!("failed to serialize manifest: {}", err)),
        }
    }

    fn run_query(args: &[String], json_output: bool) {
        let config =
            connection_config(args).unwrap_or_else(|error| emit_message_error(json_output, &error));
        let limit =
            query_limit(args).unwrap_or_else(|error| emit_message_error(json_output, &error));
        let source =
            query_source(args).unwrap_or_else(|error| emit_message_error(json_output, &error));
        let params =
            query_parameters(args).unwrap_or_else(|error| emit_message_error(json_output, &error));
        let client = Client::new(config)
            .unwrap_or_else(|error| emit_message_error(json_output, &error.to_string()));
        let result = client
            .query(&source, params, limit)
            .unwrap_or_else(|error| emit_query_error(json_output, &error, &source));
        let format = output_format(args, json_output);
        print_result(&result, &format);
    }
    fn connection_config(args: &[String]) -> Result<ConnectionConfig, String> {
        let value = flag_value(args, "--dsn").or_else(|| {
            args.first()
                .filter(|value| !value.starts_with('-'))
                .cloned()
        });
        let endpoint = flag_value(args, "--endpoint");
        let collector = flag_value(args, "--collector");
        let database_connection = flag_value(args, "--database-connection");
        let api_key = env_flag_value(args, "--api-key-env")?;
        let username = flag_value(args, "--username");
        let password = env_flag_value(args, "--password-env")?;
        let env = flag_value(args, "--env");
        let service = flag_value(args, "--service");
        if flag_value(args, "--password").is_some() {
            return Err("plain --password is not supported; use --password-env".into());
        }
        if flag_value(args, "--api-key").is_some() {
            return Err("plain --api-key is not supported; use --api-key-env".into());
        }
        let dsn = value.or_else(|| std::env::var("LOZA_DSN").ok());
        if dsn.is_none() && endpoint.is_none() {
            return Err(
                "invalid LQL connection configuration: --dsn, LOZA_DSN, or --endpoint is required"
                    .into(),
            );
        }
        Ok(ConnectionConfig {
            dsn,
            endpoint,
            collector,
            api_key,
            username,
            password,
            env,
            service,
            database_connection,
            ..Default::default()
        })
    }

    fn env_flag_value(args: &[String], flag: &str) -> Result<Option<String>, String> {
        let Some(name) = flag_value(args, flag) else {
            if args.last().map(String::as_str) == Some(flag) {
                return Err(format!("{flag} requires an environment variable name"));
            }
            return Ok(None);
        };
        if name.trim().is_empty() {
            return Err(format!("{flag} requires an environment variable name"));
        }
        match std::env::var(&name) {
            Ok(value) if !value.is_empty() => Ok(Some(value)),
            Ok(_) => Err(format!("environment variable '{name}' for {flag} is empty")),
            Err(std::env::VarError::NotPresent) => Err(format!(
                "environment variable '{name}' for {flag} is not set"
            )),
            Err(std::env::VarError::NotUnicode(_)) => Err(format!(
                "environment variable '{name}' for {flag} is not valid UTF-8"
            )),
        }
    }

    fn query_source(args: &[String]) -> Result<String, String> {
        query_source_from_reader(args, io::stdin(), max_cli_input_bytes())
    }

    fn query_source_from_reader<R: Read>(
        args: &[String],
        reader: R,
        max_bytes: usize,
    ) -> Result<String, String> {
        if let Some(value) = flag_value(args, "--query") {
            if value.len() > max_bytes {
                return Err(format!("query exceeds maximum size of {max_bytes} bytes"));
            }
            return Ok(value);
        }
        let source = read_bounded_stdin(reader, max_bytes)?;
        let source = source.trim().to_string();
        if source.is_empty() {
            Err("query source is required".into())
        } else {
            Ok(source)
        }
    }

    fn query_parameters(args: &[String]) -> Result<HashMap<String, QueryValue>, String> {
        let mut result = HashMap::new();
        let mut index = 0;
        while index < args.len() {
            if args[index] == "--param" || args[index] == "--param-string" {
                let flag = args[index].as_str();
                let force_string = flag == "--param-string";
                let raw = args
                    .get(index + 1)
                    .ok_or_else(|| format!("{flag} requires name=value"))?;
                let (name, value) = parse_parameter_binding(flag, raw, force_string)?;
                result.insert(name, value);
                index += 2;
            } else {
                index += 1;
            }
        }
        Ok(result)
    }

    fn typed_value(value: &str) -> Result<QueryValue, String> {
        let result = if value == "true" || value == "false" {
            QueryValue::try_new("bool", value == "true")
        } else if let Ok(number) = value.parse::<i64>() {
            QueryValue::try_new("int", number)
        } else if let Ok(number) = value.parse::<f64>() {
            if !number.is_finite() {
                return Err(format!("non-finite numeric parameter {value:?} is not supported; use --param-string name=value to pass it as text"));
            }
            QueryValue::try_new("float", number)
        } else {
            QueryValue::try_new("string", value)
        };
        result.map_err(|error| format!("parameter serialization failed: {error}"))
    }

    fn statement_terminator(source: &str) -> Option<usize> {
        let mut quote = None;
        let mut escaped = false;
        let mut comment = false;
        for (index, ch) in source.char_indices() {
            if comment {
                if ch == '\n' {
                    comment = false;
                }
                continue;
            }
            if let Some(delimiter) = quote {
                if escaped {
                    escaped = false;
                } else if ch == '\\' {
                    escaped = true;
                } else if ch == delimiter {
                    quote = None;
                }
                continue;
            }
            match ch {
                '\'' | '"' => quote = Some(ch),
                '#' => comment = true,
                ';' => return Some(index),
                _ => {}
            }
        }
        None
    }

    fn run_shell(args: &[String]) {
        let mut config =
            connection_config(args).unwrap_or_else(|error| emit_message_error(false, &error));
        let mut client = Client::new(config.clone())
            .unwrap_or_else(|error| emit_message_error(false, &error.to_string()));
        let mut timing = false;
        let max_bytes = max_cli_input_bytes();
        let stdin = io::stdin();
        let mut reader = stdin.lock();
        let mut format = "table".to_string();
        let mut pending = String::new();
        loop {
            print!("lql> ");
            let _ = io::stdout().flush();
            let line = match read_shell_line_bounded(&mut reader, max_bytes) {
                Ok(ShellLine::Eof) => break,
                Ok(ShellLine::TooLong) => {
                    pending.clear();
                    eprintln!("error: query exceeds maximum size of {} bytes", max_bytes);
                    continue;
                }
                Ok(ShellLine::InvalidUtf8) => {
                    pending.clear();
                    eprintln!("error: input line is not valid UTF-8");
                    continue;
                }
                Ok(ShellLine::Line(line)) => line,
                Err(_) => break,
            };
            let command = line.trim();
            if is_quit_command(command) {
                break;
            }
            if pending.is_empty() && command.starts_with('\\') {
                match command.split_once(' ') {
                    Some(("\\connect", dsn)) => {
                        let next_config = reconnect(&config, dsn);
                        match Client::new(next_config.clone()) {
                            Ok(next) => {
                                config = next_config;
                                client = next;
                                println!("connected");
                            }
                            Err(error) => eprintln!("{}", error),
                        }
                    }
                    Some(("\\database", name)) => {
                        let mut next_config = config.clone();
                        next_config.database_connection = Some(name.trim().to_string());
                        match Client::new(next_config.clone()) {
                            Ok(next) => {
                                config = next_config;
                                client = next;
                                println!("database connection selected");
                            }
                            Err(error) => eprintln!("{}", error),
                        }
                    }
                    Some(("\\timing", _)) => {
                        timing = !timing;
                        println!("timing {}", if timing { "on" } else { "off" });
                    }
                    Some(("\\fields", _)) => {
                        for field in lql::known_fields() {
                            println!("{}", field);
                        }
                    }
                    Some(("\\help", _)) => {
                        println!("\\connect <dsn>  \\database <name>  \\fields  \\timing  \\format table|json|csv  \\q")
                    }
                    Some(("\\format", value))
                        if matches!(value.trim(), "table" | "json" | "csv") =>
                    {
                        format = value.trim().to_string()
                    }
                    None if matches!(command, "\\help" | "\\timing" | "\\fields") => {
                        if command == "\\timing" {
                            timing = !timing;
                            println!("timing {}", if timing { "on" } else { "off" });
                        } else if command == "\\fields" {
                            for field in lql::known_fields() {
                                println!("{}", field);
                            }
                        } else {
                            println!(
                            "\\connect <dsn>  \\database <name>  \\fields  \\timing  \\format table|json|csv  \\q"
                        );
                        }
                    }
                    _ => eprintln!("unknown shell command"),
                }
                continue;
            }
            if pending.len().saturating_add(line.len()).saturating_add(1) > max_bytes {
                pending.clear();
                eprintln!("error: query exceeds maximum size of {} bytes", max_bytes);
                continue;
            }
            pending.push_str(&line);
            pending.push('\n');
            if let Some(terminator) = statement_terminator(&pending) {
                let source = pending[..terminator].trim().to_string();
                pending.clear();
                let started = std::time::Instant::now();
                match client.query(&source, HashMap::new(), 1000) {
                    Ok(result) => {
                        print_result(&result, &format);
                        if timing {
                            eprintln!("({} ms)", started.elapsed().as_millis());
                        }
                    }
                    Err(error) => {
                        if let Some(rendered) = render_query_error(&error, &source) {
                            eprintln!("{}", rendered);
                        } else {
                            eprintln!("{}", error);
                        }
                    }
                }
            }
        }
    }

    /// Escape a single CSV field according to RFC 4180 and neutralize spreadsheet
    /// formula injection.
    ///
    /// A value starting with a formula trigger (`'`, `=`, `+`, `-`, `@`) is prefixed
    /// with an apostrophe so spreadsheet applications treat it as literal text.
    /// Fields containing a comma, quote or line break are wrapped in double quotes,
    /// with any embedded quotes doubled.
    fn csv_field(value: &str) -> String {
        let neutralized = match value.chars().next() {
            Some('\'' | '=' | '+' | '-' | '@') => format!("'{}", value),
            _ => value.to_string(),
        };
        if neutralized
            .chars()
            .any(|c| matches!(c, ',' | '"' | '\r' | '\n'))
        {
            format!("\"{}\"", neutralized.replace('"', "\"\""))
        } else {
            neutralized
        }
    }

    /// Write a query result as CSV, escaping every header and cell value.
    fn write_csv<W: Write>(result: &lql_client::QueryResult, mut out: W) -> io::Result<()> {
        let header = result
            .columns
            .iter()
            .map(|column| csv_field(&column.name))
            .collect::<Vec<_>>()
            .join(",");
        writeln!(out, "{}", header)?;
        for row in &result.rows {
            let line = result
                .columns
                .iter()
                .map(|column| {
                    let value = row.get(&column.name).map(display_value).unwrap_or_default();
                    csv_field(&value)
                })
                .collect::<Vec<_>>()
                .join(",");
            writeln!(out, "{}", line)?;
        }
        Ok(())
    }

    /// Rebuild the connection for a new DSN by resetting target/DSN-derived fields
    /// while preserving session preferences (`api_key`, `database_connection`,
    /// `timeout`, and `max_response_bytes`).
    fn reconnect(config: &ConnectionConfig, dsn: &str) -> ConnectionConfig {
        ConnectionConfig {
            dsn: Some(dsn.trim().to_string()),
            endpoint: None,
            collector: None,
            api_key: config.api_key.clone(),
            username: None,
            password: None,
            env: None,
            service: None,
            database_connection: config.database_connection.clone(),
            timeout: config.timeout,
            max_response_bytes: config.max_response_bytes,
        }
    }

    fn is_quit_command(command: &str) -> bool {
        matches!(command, "\\q" | "\\quit" | "\\exit")
    }

    fn display_value(value: &serde_json::Value) -> String {
        match value {
            serde_json::Value::String(text) => text.clone(),
            other => other.to_string(),
        }
    }

    fn print_result(result: &lql_client::QueryResult, format: &str) {
        match format {
            "json" => println!(
                "{}",
                serde_json::to_string(result).unwrap_or_else(|_| "{}".into())
            ),
            "csv" => {
                if let Err(error) = write_csv(result, io::stdout().lock()) {
                    eprintln!("error writing CSV output: {}", error);
                }
            }
            _ => {
                println!(
                    "{}",
                    result
                        .columns
                        .iter()
                        .map(|column| column.name.as_str())
                        .collect::<Vec<_>>()
                        .join(" | ")
                );
                for row in &result.rows {
                    println!(
                        "{}",
                        result
                            .columns
                            .iter()
                            .map(|column| row
                                .get(&column.name)
                                .map(|v| v.to_string())
                                .unwrap_or_else(|| "null".into()))
                            .collect::<Vec<_>>()
                            .join(" | ")
                    );
                }
            }
        }
    }

    fn query_limit(args: &[String]) -> Result<usize, String> {
        let Some(raw) = flag_value(args, "--limit") else {
            if args.last().map(String::as_str) == Some("--limit") {
                return Err("--limit requires an integer between 1 and 1000".into());
            }
            return Ok(1000);
        };
        let limit = raw.parse::<usize>().map_err(|_| {
            format!("invalid --limit value {raw:?}: expected an integer between 1 and 1000")
        })?;
        if !(1..=1000).contains(&limit) {
            return Err(format!(
                "invalid --limit value {limit}: expected an integer between 1 and 1000"
            ));
        }
        Ok(limit)
    }
    fn output_format(args: &[String], json_output: bool) -> String {
        if json_output {
            "json".into()
        } else {
            flag_value(args, "--format").unwrap_or_else(|| "table".into())
        }
    }
    fn flag_value(args: &[String], name: &str) -> Option<String> {
        args.windows(2)
            .find(|pair| pair[0] == name)
            .map(|pair| pair[1].clone())
    }

    fn emit_success(json_output: bool, value: serde_json::Value, text: &str) {
        if json_output {
            println!("{}", value);
        } else {
            println!("{}", text);
        }
    }
    fn emit_message_error(json_output: bool, message: &str) -> ! {
        if json_output {
            println!("{}", json!({"ok": false, "error": message}));
        } else {
            eprintln!("error: {}", message);
        }
        std::process::exit(1);
    }
    fn render_diagnostics(diagnostics: &[serde_json::Value], source: &str) -> Option<String> {
        if diagnostics.is_empty() {
            return None;
        }
        let parsed: Vec<lql::Diagnostic> = diagnostics
            .iter()
            .cloned()
            .map(serde_json::from_value)
            .collect::<Result<_, _>>()
            .ok()?;
        Some(
            lql::DiagnosticBundle::new(parsed)
                .render_with_limits(source, &lql::CompileLimits::default()),
        )
    }

    fn render_query_error(error: &lql_client::QueryError, source: &str) -> Option<String> {
        render_diagnostics(&error.diagnostics, source)
    }

    fn emit_query_error(json_output: bool, error: &lql_client::QueryError, source: &str) -> ! {
        if json_output {
            if error.diagnostics.is_empty() {
                println!("{}", json!({"ok": false, "error": error.message}));
            } else {
                println!(
                    "{}",
                    json!({
                        "ok": false,
                        "error": error.message,
                        "diagnostics": error.diagnostics
                    })
                );
            }
        } else if let Some(rendered) = render_query_error(error, source) {
            eprintln!("{}", rendered);
        } else {
            eprintln!("error: {}", error);
        }
        std::process::exit(1);
    }

    fn emit_diagnostics(
        json_output: bool,
        code_version: lql::DiagnosticCodeVersion,
        bundle: &lql::DiagnosticBundle,
        source: &str,
    ) -> ! {
        if json_output {
            println!(
                "{}",
                json!({
                    "ok": false,
                    "diagnostic_code_version": code_version.as_str(),
                    "diagnostics": bundle.to_wire(code_version)
                })
            );
        } else {
            eprintln!(
                "{}",
                bundle.render_with_code_version_and_limits(
                    source,
                    code_version,
                    &lql::CompileLimits::default()
                )
            );
        }
        std::process::exit(1);
    }

    fn print_usage() {
        println!("Loza Query Language (LQL) compiler and live client\n\nUsage:\n  lql compile [--json] [--diagnostic-codes v1|v2] [--target duckdb|clickhouse|postgres] [--param name=value] [--param-string name=value] [--schema JSON|PATH] [--policy JSON|PATH] [--scope JSON|PATH] <query>\n  lql compile-ch [--json] [--diagnostic-codes v1|v2] [--param name=value] [--param-string name=value] [--schema JSON|PATH] [--policy JSON|PATH] [--scope JSON|PATH] <query>\n  lql check [--json] [--diagnostic-codes v1|v2] [--target duckdb|clickhouse|postgres] [--param name=value] [--param-string name=value] [--schema JSON|PATH] [--policy JSON|PATH] [--scope JSON|PATH] <query>\n  lql format [--check] [--json] [--diagnostic-codes v1|v2] <query>\n  lql complete [--position <offset>] [--target duckdb|clickhouse|postgres] [--json] <query>\n  lql explain [--target duckdb|clickhouse|postgres] [--json] [--diagnostic-codes v1|v2] <query>\n  lql ast [--json] [--diagnostic-codes v1|v2] <query>\n  lql functions [--json]\n  lql fields [--json]\n  lql manifest [--json]\n  lql query --dsn <loza://...> --query <source> [--database-connection NAME] [--param name=value] [--param-string name=value]\n    Use --param-string name=value to force a parameter to remain text.\n  lql connect [<dsn>] [--database-connection NAME]\n  lql shell [<dsn>] [--database-connection NAME]\n  lql serve --stdio");
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use lql_client::QueryColumn;
        use serde_json::{json, Value};
        use std::collections::HashMap;

        fn query_result(
            names: &[&str],
            rows: Vec<HashMap<String, Value>>,
        ) -> lql_client::QueryResult {
            let row_count = rows.len();
            lql_client::QueryResult {
                columns: names
                    .iter()
                    .map(|name| QueryColumn {
                        name: (*name).to_string(),
                        value_type: "string".to_string(),
                        nullable: true,
                    })
                    .collect(),
                rows,
                duration_ms: 0,
                row_count,
            }
        }

        #[test]
        fn reconnect_clears_dsn_fields_and_preserves_session_preferences() {
            let config = ConnectionConfig {
                dsn: Some("loza://old-host/collector".into()),
                endpoint: Some("http://old-host:9308".into()),
                collector: Some("collector".into()),
                api_key: Some("secret-key".into()),
                username: Some("user".into()),
                password: Some("pass".into()),
                env: Some("staging".into()),
                service: Some("billing".into()),
                database_connection: Some("warehouse".into()),
                timeout: Some(std::time::Duration::from_secs(7)),
                max_response_bytes: Some(4096),
            };

            let next = reconnect(&config, "  loza://new-host/other  ");

            assert_eq!(next.dsn.as_deref(), Some("loza://new-host/other"));
            assert_eq!(next.endpoint, None);
            assert_eq!(next.collector, None);
            assert_eq!(next.username, None);
            assert_eq!(next.password, None);
            assert_eq!(next.env, None);
            assert_eq!(next.service, None);
            assert_eq!(next.api_key, config.api_key);
            assert_eq!(next.database_connection, config.database_connection);
            assert_eq!(next.timeout, config.timeout);
            assert_eq!(next.max_response_bytes, config.max_response_bytes);
        }

        #[test]
        fn query_limit_defaults_and_validates_range() {
            assert_eq!(query_limit(&[]).unwrap(), 1000);
            assert_eq!(query_limit(&["--limit".into(), "1".into()]).unwrap(), 1);
            assert_eq!(query_limit(&["--limit".into(), "250".into()]).unwrap(), 250);
            assert_eq!(
                query_limit(&["--limit".into(), "1000".into()]).unwrap(),
                1000
            );

            for invalid in ["0", "1001", "-1", "abc", ""] {
                let error = query_limit(&["--limit".into(), invalid.into()]).unwrap_err();
                assert!(
                    error.contains("--limit"),
                    "expected --limit in error for {invalid:?}: {error}"
                );
            }
            assert!(query_limit(&["--limit".into()])
                .unwrap_err()
                .contains("--limit"));
        }

        #[test]
        fn connection_config_rejects_unset_credential_env_vars() {
            let error = connection_config(&[
                "--dsn".into(),
                "loza://127.0.0.1:9308/events".into(),
                "--api-key-env".into(),
                "LQL_TEST_UNSET_API_KEY_ENV_VAR".into(),
            ])
            .unwrap_err();
            assert!(error.contains("LQL_TEST_UNSET_API_KEY_ENV_VAR"), "{error}");
            assert!(error.contains("--api-key-env"), "{error}");

            let error = connection_config(&[
                "--dsn".into(),
                "loza://127.0.0.1:9308/events".into(),
                "--password-env".into(),
                "LQL_TEST_UNSET_PASSWORD_ENV_VAR".into(),
            ])
            .unwrap_err();
            assert!(error.contains("LQL_TEST_UNSET_PASSWORD_ENV_VAR"), "{error}");
            assert!(error.contains("--password-env"), "{error}");
        }

        #[test]
        fn render_diagnostics_renders_valid_diagnostics_and_falls_back_on_invalid_json() {
            let source = "from events | where missing = 1";
            let valid = vec![json!({
                "code": "LQL1002",
                "severity": "error",
                "message": "unknown field 'missing'",
                "primary_span": {"start": 20, "end": 27}
            })];
            let rendered = render_diagnostics(&valid, source).expect("should render diagnostic");
            assert!(
                rendered.contains("error[LQL1002]: unknown field 'missing'"),
                "{rendered}"
            );
            assert!(rendered.contains("--> 1:21"), "{rendered}");
            assert!(rendered.contains("^^^^^^^"), "{rendered}");

            let malformed = vec![json!({"unexpected": true})];
            assert!(render_diagnostics(&malformed, source).is_none());
            assert!(render_diagnostics(&[], source).is_none());
        }

        #[test]
        fn csv_field_quotes_commas_quotes_and_newlines() {
            assert_eq!(csv_field("plain"), "plain");
            assert_eq!(csv_field("a,b"), "\"a,b\"");
            assert_eq!(csv_field("say \"hi\""), "\"say \"\"hi\"\"\"");
            assert_eq!(csv_field("line1\nline2"), "\"line1\nline2\"");
            assert_eq!(csv_field("a\r\nb"), "\"a\r\nb\"");
        }

        #[test]
        fn csv_field_neutralizes_leading_formula_characters() {
            for value in ["'leading", "=1+1", "+cmd", "-42", "@SUM(A1)"] {
                assert_eq!(csv_field(value), format!("'{}", value));
            }
            // Neutralization and quoting compose for a value that also has a comma.
            assert_eq!(csv_field("=a,b"), "\"'=a,b\"");
        }

        #[test]
        fn write_csv_escapes_headers_and_rows() {
            let mut row = HashMap::new();
            row.insert("last,name".to_string(), json!("Doe, John"));
            row.insert("net".to_string(), json!(-5));
            row.insert("note".to_string(), json!("line1\nline2"));
            let result = query_result(&["last,name", "net", "note"], vec![row]);

            let mut out = Vec::new();
            write_csv(&result, &mut out).unwrap();
            assert_eq!(
                String::from_utf8(out).unwrap(),
                "\"last,name\",net,note\n\"Doe, John\",'-5,\"line1\nline2\"\n"
            );
            assert_eq!(csv_field("first\nsecond"), "\"first\nsecond\"");
            assert_eq!(csv_field("first\rsecond"), "\"first\rsecond\"");
        }

        #[test]
        fn parameter_values_support_explicit_strings_and_reject_non_finite_numbers() {
            let params = query_parameters(&[
                "--param".into(),
                "id=00123".into(),
                "--param".into(),
                "truth=true".into(),
                "--param-string".into(),
                "literal=00123".into(),
                "--param-string".into(),
                "truth_text=true".into(),
            ])
            .unwrap();

            assert_eq!(params["id"].value, json!(123));
            assert_eq!(params["truth"].value, json!(true));
            assert_eq!(params["literal"].value, json!("00123"));
            assert_eq!(params["truth_text"].value, json!("true"));

            assert!(typed_value("NaN").unwrap_err().contains("non-finite"));
            assert!(typed_value("inf")
                .unwrap_err()
                .contains("--param-string name=value"));
        }
        #[test]
        fn parameter_errors_name_the_selected_flag() {
            assert_eq!(
                query_parameters(&["--param".into()]).err().as_deref(),
                Some("--param requires name=value")
            );
            assert_eq!(
                query_parameters(&["--param".into(), "=x".into()])
                    .err()
                    .as_deref(),
                Some("--param name cannot be empty")
            );
            assert_eq!(
                query_parameters(&["--param-string".into()])
                    .err()
                    .as_deref(),
                Some("--param-string requires name=value")
            );
            assert_eq!(
                query_parameters(&["--param-string".into(), "=x".into()])
                    .err()
                    .as_deref(),
                Some("--param-string name cannot be empty")
            );
        }

        #[test]
        fn string_prefix_in_parameter_value_is_literal_without_override() {
            let params =
                query_parameters(&["--param".into(), "value=string:hello".into()]).unwrap();

            assert_eq!(params["value"].value, json!("string:hello"));
        }

        #[test]
        fn shell_statement_terminator_ignores_quotes_and_comments_across_lines() {
            assert!(
                statement_terminator("from events | where message = \"line one;\nline two\"")
                    .is_none()
            );
            assert!(statement_terminator("from events # comment;\n| project service").is_none());
            assert!(
                statement_terminator("from events | where message = \"line one; two\";").is_some()
            );
        }
        #[test]
        fn quit_aliases_are_recognized() {
            for command in ["\\q", "\\quit", "\\exit"] {
                assert!(is_quit_command(command), "{command} should quit");
            }
            for command in ["\\help", "\\timing", "\\connect dsn", "select 1;"] {
                assert!(!is_quit_command(command), "{command} should not quit");
            }
        }

        #[test]
        fn bounded_stdin_rejects_oversized_and_invalid_utf8_payloads() {
            let exact = "a".repeat(16);
            assert_eq!(
                read_bounded_stdin(std::io::Cursor::new(exact.as_bytes()), 16).unwrap(),
                exact
            );

            let oversized = "a".repeat(17);
            let err =
                read_bounded_stdin(std::io::Cursor::new(oversized.as_bytes()), 16).unwrap_err();
            assert!(err.contains("exceeds maximum size of 16 bytes"));

            let invalid = vec![0xff, 0xfe];
            let err = read_bounded_stdin(std::io::Cursor::new(invalid), 16).unwrap_err();
            assert!(err.contains("not valid UTF-8"));
        }

        #[test]
        fn query_source_from_reader_enforces_size_limit() {
            let oversized = "a".repeat(33);
            let err = query_source_from_reader(&[], std::io::Cursor::new(oversized.as_bytes()), 32)
                .unwrap_err();
            assert!(err.contains("exceeds maximum size of 32 bytes"));

            let err = query_source_from_reader(
                &["--query".into(), oversized],
                std::io::Cursor::new(&[][..]),
                32,
            )
            .unwrap_err();
            assert!(err.contains("exceeds maximum size of 32 bytes"));
        }

        #[test]
        fn shell_line_bounded_drains_oversized_line_and_reads_next() {
            let input = format!("{}\nfrom events;\n", "x".repeat(40));
            let mut cursor = std::io::Cursor::new(input.as_bytes());
            assert!(matches!(
                read_shell_line_bounded(&mut cursor, 16).unwrap(),
                ShellLine::TooLong
            ));
            match read_shell_line_bounded(&mut cursor, 16).unwrap() {
                ShellLine::Line(line) => assert_eq!(line, "from events;"),
                _ => panic!("expected next line after draining oversized line"),
            }
            assert!(matches!(
                read_shell_line_bounded(&mut cursor, 16).unwrap(),
                ShellLine::Eof
            ));
        }
    }
}
