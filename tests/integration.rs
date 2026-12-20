use lql::{
    compile_to_clickhouse, compile_to_duckdb, compile_to_postgres, compile_with_policy, parse,
    render_query, render_query_with_context, render_query_with_parameters, validate_query,
    QueryPolicy, Schema, Target, ValueType,
};

fn schema_without_region() -> Schema {
    let mut schema = Schema::default_for(Target::DuckDB);
    schema.columns.remove("region");
    schema
}

#[test]
fn every_catalog_builtin_renders_for_all_targets() {
    use lql::functions::{Arity, ParamType, FUNCTION_CATALOG};

    let sample_arg = |param: ParamType| match param {
        ParamType::Any | ParamType::Int | ParamType::Numeric => "1",
        ParamType::Bool => "true",
        ParamType::String => "\"sample\"",
        ParamType::Timestamp => "timestamp",
        ParamType::Duration => "1h",
        ParamType::Array => "split(\"a,b\", \",\")",
        ParamType::ObjectOrDynamic => "attrs",
        ParamType::DatePartLiteral => "\"hour\"",
    };

    for signature in FUNCTION_CATALOG {
        let count = match signature.arity {
            Arity::Exact(n) => n,
            Arity::Range(min, _) => min,
            Arity::AtLeast(min) => min,
        };
        let args = (0..count)
            .map(|index| sample_arg(signature.params.expected_at(index)))
            .collect::<Vec<_>>()
            .join(", ");
        let query = format!("from events | project {}({})", signature.name, args);
        for target in [Target::DuckDB, Target::ClickHouse, Target::PostgreSQL] {
            let plan = render_query(&query, target)
                .unwrap_or_else(|error| panic!("{} failed for {:?}: {}", query, target, error));
            assert!(!plan.sql.is_empty(), "empty SQL for {}", query);
        }
    }
}

#[test]
fn smoke_from_events_limit() {
    let sql = compile_to_duckdb("from events | limit 10").unwrap();
    assert!(sql.contains("LIMIT 10"));
}

#[test]
fn where_string_equality() {
    let sql = compile_to_duckdb(r#"from events | where service = "checkout""#).unwrap();
    assert!(sql.contains("WHERE"));
    assert!(sql.contains("'checkout'"));
}

#[test]
fn where_numeric_comparison() {
    let sql = compile_to_duckdb("from events | where duration_ms > 1000").unwrap();
    assert!(sql.contains("duration_ms"));
    assert!(sql.contains("> 1000"));
}

#[test]
fn where_and_or() {
    let sql = compile_to_duckdb(
        r#"from events | where level = "error" and service = "api" or outcome = "timeout""#,
    )
    .unwrap();
    assert!(sql.contains("AND"));
    assert!(sql.contains("OR"));
}

#[test]
fn summarize_count_by() {
    let sql = compile_to_duckdb(r#"from events | summarize count() by service"#).unwrap();
    assert!(sql.contains("COUNT(*)"));
    assert!(sql.contains("GROUP BY"));
}

#[test]
fn summarize_avg() {
    let sql = compile_to_duckdb("from events | summarize avg(duration_ms) by event").unwrap();
    assert!(sql.contains("AVG("));
}

#[test]
fn averages_report_target_and_input_aware_types() {
    let schema = Schema::from_document(
        &serde_json::json!({
            "schema_version": "v1",
            "sources": {
                "events": {
                    "physical": "events",
                    "fields": [
                        {
                            "name": "status_code",
                            "field_type": "int",
                            "physical": {"column": "raw", "storage": "raw"}
                        },
                        {
                            "name": "float_metric",
                            "field_type": "float",
                            "physical": {"column": "raw", "storage": "raw"}
                        },
                        {
                            "name": "decimal_metric",
                            "field_type": "decimal",
                            "physical": {"column": "raw", "storage": "raw"}
                        }
                    ]
                }
            }
        }),
        "events",
    )
    .unwrap();

    for (input, postgres_type) in [
        ("status_code", ValueType::Decimal),
        ("float_metric", ValueType::Float),
        ("decimal_metric", ValueType::Decimal),
        ("to_float(status_code)", ValueType::Float),
        ("status_code + float_metric", ValueType::Float),
        ("float_metric + status_code", ValueType::Float),
    ] {
        let query = format!("from events | summarize avg({input})");
        for target in [Target::DuckDB, Target::ClickHouse, Target::PostgreSQL] {
            let plan = lql::render_query_with_options(
                &query,
                target,
                &serde_json::Value::Null,
                &serde_json::Value::Null,
                schema.clone(),
                QueryPolicy::default(),
            )
            .unwrap();
            let expected_type = if target == Target::PostgreSQL {
                postgres_type.clone()
            } else {
                ValueType::Float
            };
            assert_eq!(plan.output_schema[0].field_type, expected_type);
            assert!(plan.sql.contains("AVG("));
            assert_eq!(
                plan.sql.contains("DOUBLE PRECISION"),
                target == Target::PostgreSQL && input == "to_float(status_code)"
            );
        }
    }
    for target in [Target::DuckDB, Target::ClickHouse, Target::PostgreSQL] {
        let plan = lql::render_query_with_options(
            "from events | summarize avg(status_code / status_code)",
            target,
            &serde_json::Value::Null,
            &serde_json::Value::Null,
            schema.clone(),
            QueryPolicy::default(),
        )
        .unwrap();
        assert_eq!(plan.output_schema[0].field_type, ValueType::Float);
    }
}

#[test]
fn summarize_percentile() {
    let plan = render_query("from events | summarize p95(duration_ms)", Target::DuckDB).unwrap();
    assert!(plan.sql.contains("quantile_cont(q.\"duration_ms\", ?)"));
    assert_eq!(plan.parameters[0].value, serde_json::json!(0.95));
}

#[test]
fn duckdb_percentiles_render_value_before_quantile() {
    for (query, percentile) in [
        ("p50(duration_ms)", 0.5),
        ("p95(duration_ms)", 0.95),
        ("p99(duration_ms)", 0.99),
        ("percentile(duration_ms, 75)", 0.75),
    ] {
        let plan =
            render_query(&format!("from events | summarize {query}"), Target::DuckDB).unwrap();
        assert!(
            plan.sql.contains("quantile_cont(q.\"duration_ms\", ?)"),
            "{query}: {}",
            plan.sql
        );
        assert_eq!(plan.parameters[0].value, serde_json::json!(percentile));
    }
    assert!(
        compile_to_clickhouse("from events | summarize p95(duration_ms)")
            .unwrap()
            .contains("quantile(0.95)")
    );
}

#[test]
fn unaliased_aggregates_on_the_same_field_get_distinct_names() {
    let percentiles = render_query(
        "from events | summarize p50(duration_ms), p95(duration_ms)",
        Target::DuckDB,
    )
    .unwrap();
    assert!(percentiles.sql.contains("AS \"p50_duration_ms\""));
    assert!(percentiles.sql.contains("AS \"p95_duration_ms\""));

    let endpoints = render_query(
        "from events | summarize first(service), last(service)",
        Target::DuckDB,
    )
    .unwrap();
    assert!(endpoints.sql.contains("AS \"first_service\""));
    assert!(endpoints.sql.contains("AS \"last_service\""));

    assert!(render_query(
        "from events | summarize first_service = first(service), first_service = last(service)",
        Target::DuckDB,
    )
    .is_err());
}

#[test]
fn arbitrary_percentiles_are_distinct_and_do_not_collide_with_groups() {
    let plan = render_query(
        "from events | extend p95_duration_ms = duration_ms | summarize percentile(duration_ms, 90), percentile(duration_ms, 99) by p95_duration_ms",
        Target::DuckDB,
    )
    .unwrap();
    assert!(plan.sql.contains("AS \"percentile_90_duration_ms\""));
    assert!(plan.sql.contains("AS \"percentile_99_duration_ms\""));
    assert!(plan.sql.contains("AS \"p95_duration_ms\""));

    assert!(render_query(
        "from events | extend p95_duration_ms = duration_ms | summarize p95(duration_ms) by p95_duration_ms",
        Target::DuckDB,
    )
    .is_err());
}

#[test]
fn fractional_percentile_name_is_identifier_safe_and_referencable() {
    let plan = render_query(
        "from events | summarize percentile(duration_ms, 90.5) | sort percentile_90p5_duration_ms desc",
        Target::DuckDB,
    )
    .unwrap();
    assert!(plan.sql.contains("AS \"percentile_90p5_duration_ms\""));
    assert!(plan.sql.contains("ORDER BY"));
}

#[test]
fn sort_desc_limit() {
    let sql = compile_to_duckdb("from events | sort duration_ms desc | limit 20").unwrap();
    assert!(sql.contains("ORDER BY"));
    assert!(sql.contains("DESC"));
    assert!(sql.contains("LIMIT 20"));
}

#[test]
fn project_specific_fields() {
    let sql = compile_to_duckdb(r#"from events | project service, event, level"#).unwrap();
    assert!(sql.contains("q.\"service\""));
    assert!(sql.contains("q.\"event\""));
    assert!(sql.contains("q.\"level\""));
}

#[test]
fn projected_expression_name_survives_following_stages() {
    let plan = render_query(
        "from events | project strlen(service) | sort strlen | where strlen > 3 | project strlen",
        Target::DuckDB,
    )
    .unwrap();
    assert!(plan.sql.contains("AS \"strlen\""));
    assert!(plan.sql.contains("q.\"strlen\""));
    assert_eq!(plan.output_schema[0].name, "strlen");
}

#[test]
fn schema_physical_table_and_column_mapping_are_rendered() {
    let document = serde_json::json!({
        "schema_version": "v1",
        "sources": {
            "events": {
                "physical": "audit_events",
                "fields": [{
                    "name": "service",
                    "field_type": "string",
                    "physical": {"column": "svc", "storage": "projection"}
                }]
            }
        }
    });
    let schema = Schema::from_document(&document, "events").unwrap();
    let plan = lql::render_query_with_options(
        "from events | project service",
        Target::DuckDB,
        &serde_json::Value::Null,
        &serde_json::Value::Null,
        schema,
        QueryPolicy::default(),
    )
    .unwrap();
    assert!(plan.sql.contains("audit_events"));
    assert!(plan.sql.contains("\"svc\" AS \"service\""));
    assert!(!plan.sql.contains("FROM \"events\""));
}

#[test]
fn extend_replaces_existing_columns_and_keeps_new_columns_downstream() {
    let replacement = compile_to_duckdb(
        r#"from events | extend service = "replacement" | where service = "replacement" | project service"#,
    )
    .unwrap();
    assert!(replacement.contains("'replacement' AS \"service\""));
    assert!(replacement.contains("WHERE (q.\"service\" = 'replacement')"));
    assert!(!replacement.contains("SELECT q.*,"));

    let added =
        compile_to_duckdb(r#"from events | extend region = "west" | project service, region"#)
            .unwrap();
    assert!(added.contains("q.\"service\" AS \"service\""));
    assert!(added.contains("'west' AS \"region\""));
    let wildcard_replacement = compile_to_duckdb(
        r#"from events | project * | extend service = "replacement" | where service = "replacement" | project service"#,
    )
    .unwrap();
    assert!(wildcard_replacement.contains("'replacement' AS \"service\""));
    assert!(wildcard_replacement.contains("WHERE (q.\"service\" = 'replacement')"));
    assert!(!wildcard_replacement.contains("SELECT q.*,"));
    assert!(!wildcard_replacement.contains("AS *"));
}

#[test]
fn extend_adds_new_column_after_wildcard_projection() {
    let plan = render_query(
        r#"from events | project * | extend new_region = "west" | where new_region = "west" | project service, new_region"#,
        Target::DuckDB,
    )
    .unwrap();

    assert!(plan.sql.contains("SELECT q.*, ? AS \"new_region\""));
    assert!(plan.sql.contains("q.\"new_region\""));
    assert!(!plan.sql.contains("AS *"));
    assert_eq!(
        plan.output_schema
            .iter()
            .map(|column| column.name.as_str())
            .collect::<Vec<_>>(),
        ["service", "new_region"]
    );
}

#[test]
fn extend_after_mixed_wildcard_projection_preserves_columns_and_duplicates() {
    let plan = lql::render_query_with_options(
        r#"from events | project *, service | extend region = "west""#,
        Target::DuckDB,
        &serde_json::Value::Null,
        &serde_json::Value::Null,
        schema_without_region(),
        QueryPolicy::default(),
    )
    .unwrap();

    assert!(plan.sql.contains("q.\"service\" AS \"service\""));
    assert!(plan.sql.contains("SELECT q.*, ? AS \"region\""));
    assert!(!plan.sql.contains("AS *"));
    let names = plan
        .output_schema
        .iter()
        .map(|column| column.name.as_str())
        .collect::<Vec<_>>();
    assert!(!names.contains(&"*"));
    assert_eq!(
        names.iter().filter(|name| **name == "service").count(),
        2,
        "{names:?}"
    );
    assert_eq!(names.last(), Some(&"region"));
}

#[test]
fn extend_after_filtered_mixed_wildcard_preserves_duplicate_columns() {
    let plan = lql::render_query_with_options(
        r#"from events | project *, service | where duration_ms > 0 | extend region = "west""#,
        Target::DuckDB,
        &serde_json::Value::Null,
        &serde_json::Value::Null,
        schema_without_region(),
        QueryPolicy::default(),
    )
    .unwrap();

    assert!(plan.sql.contains("SELECT q.*, ? AS \"region\""));
    assert!(!plan.sql.contains("AS *"));
    let names = plan
        .output_schema
        .iter()
        .map(|column| column.name.as_str())
        .collect::<Vec<_>>();
    assert_eq!(names.iter().filter(|name| **name == "service").count(), 2);
    assert_eq!(names.last(), Some(&"region"));
}

#[test]
#[allow(deprecated)]
fn extend_rejects_replacement_with_duplicate_output_columns() {
    let error = lql::render_query_with_options(
        r#"from events | project *, service | extend region = "west""#,
        Target::DuckDB,
        &serde_json::Value::Null,
        &serde_json::Value::Null,
        Schema::duckdb_default(),
        QueryPolicy::default(),
    )
    .unwrap_err();

    assert!(
        error.to_string().contains("duplicate output column"),
        "{error}"
    );
}

#[test]
fn extend_after_distinct_wildcard_preserves_columns() {
    let plan = lql::render_query_with_options(
        r#"from events | distinct * | extend region = "west""#,
        Target::DuckDB,
        &serde_json::Value::Null,
        &serde_json::Value::Null,
        schema_without_region(),
        QueryPolicy::default(),
    )
    .unwrap();

    assert!(plan.sql.contains("SELECT DISTINCT *"));
    assert!(plan.sql.contains("SELECT q.*, ? AS \"region\""));
    assert!(!plan.sql.contains("AS *"));
    let names = plan
        .output_schema
        .iter()
        .map(|column| column.name.as_str())
        .collect::<Vec<_>>();
    assert!(!names.contains(&"*"));
    assert!(names.contains(&"service"));
    assert_eq!(names.last(), Some(&"region"));
}

#[test]
fn extend_resolves_and_replaces_computed_projection_alias() {
    let plan = render_query(
        "from events | project magnitude = abs(duration_ms) | extend adjusted = magnitude + 1 | extend magnitude = adjusted + 1 | where magnitude > 2 | project magnitude, adjusted",
        Target::DuckDB,
    )
    .unwrap();

    assert!(plan.sql.contains("ABS(q.\"duration_ms\") AS \"magnitude\""));
    assert!(plan.sql.contains("(q.\"magnitude\" + ?) AS \"adjusted\""));
    assert!(plan.sql.contains("(q.\"adjusted\" + ?) AS \"magnitude\""));
    assert!(plan.sql.contains("WHERE (q.\"magnitude\" > ?)"));
    assert_eq!(
        plan.output_schema
            .iter()
            .map(|column| column.name.as_str())
            .collect::<Vec<_>>(),
        ["magnitude", "adjusted"]
    );
    assert_eq!(plan.output_schema[0].field_type, ValueType::Int);
    assert_eq!(plan.output_schema[1].field_type, ValueType::Int);
}

#[test]
fn timeseries_5m() {
    let sql = compile_to_duckdb("from events | timeseries 5m").unwrap();
    assert!(sql.contains("time_bucket((5 * INTERVAL '1 minute')"));
    assert!(sql.contains("COUNT(*)"));
    assert!(sql.contains("GROUP BY"));
}

#[test]
fn parameterized_bucket_grouping_reuses_selected_expressions() {
    for target in [Target::DuckDB, Target::PostgreSQL] {
        let timeseries = render_query("from events | timeseries 5m", target).unwrap();
        assert!(
            timeseries.sql.contains("GROUP BY 1"),
            "{target:?}: {}",
            timeseries.sql
        );
        assert_eq!(timeseries.parameters.len(), 1, "{target:?}");
        assert_eq!(timeseries.parameters[0].value, serde_json::json!(5));

        let bin = render_query(
            "from events | summarize count() by bin(timestamp, 5m)",
            target,
        )
        .unwrap();
        assert!(bin.sql.contains("GROUP BY 1"), "{target:?}: {}", bin.sql);
        assert_eq!(bin.parameters.len(), 1, "{target:?}");
        assert_eq!(bin.parameters[0].value, serde_json::json!(5));
    }
}

#[test]
fn clickhouse_grouping_uses_expressions_not_ordinals() {
    let ordinary = render_query(
        "from events | summarize count() by service, level",
        Target::ClickHouse,
    )
    .unwrap();
    assert!(
        ordinary.sql.contains("GROUP BY q.`service`, q.`level`"),
        "{}",
        ordinary.sql
    );
    assert!(!ordinary.sql.contains("GROUP BY 1"), "{}", ordinary.sql);

    let timeseries = render_query("from events | timeseries 5m", Target::ClickHouse).unwrap();
    assert!(
        timeseries.sql.contains(
            "SELECT b.`timestamp` AS `timestamp`, COUNT(*) AS `count` FROM (SELECT toStartOfInterval(q.`timestamp`, toIntervalMinute({p0:Int64})) AS `timestamp` FROM ("
        ),
        "{}",
        timeseries.sql
    );
    assert!(
        timeseries
            .sql
            .ends_with(") AS b GROUP BY b.`timestamp` ORDER BY b.`timestamp` ASC"),
        "{}",
        timeseries.sql
    );
    assert_eq!(
        timeseries.sql.matches("toStartOfInterval(").count(),
        1,
        "{}",
        timeseries.sql
    );
    assert!(
        !timeseries.sql.contains("\"timestamp\"") && !timeseries.sql.contains("\"count\""),
        "{}",
        timeseries.sql
    );
    assert_eq!(timeseries.parameters.len(), 1);
    assert_eq!(timeseries.parameters[0].value, serde_json::json!(5));
    assert!(!timeseries.sql.contains("GROUP BY 1"), "{}", timeseries.sql);
}

#[test]
fn summarize_bin_sort_aliases_group_column_across_dialects() {
    let query =
        "from events | summarize event_count = count() by bin(timestamp, 5m) | sort bin asc";

    let duckdb = compile_to_duckdb(query).unwrap();
    assert!(
        duckdb.contains(
            "SELECT time_bucket((5 * INTERVAL '1 minute'), q.\"timestamp\") AS \"bin\", COUNT(*) AS \"event_count\""
        ),
        "DuckDB SQL: {duckdb}"
    );
    assert!(duckdb.contains("GROUP BY 1"), "DuckDB SQL: {duckdb}");
    assert!(
        duckdb.contains("ORDER BY q.\"bin\" ASC"),
        "DuckDB SQL: {duckdb}"
    );

    let postgres = compile_to_postgres(query).unwrap();
    assert!(
        postgres.contains(
            "SELECT date_bin((5 * INTERVAL '1 minute'), q.\"timestamp\", TIMESTAMP 'epoch') AS \"bin\", COUNT(*) AS \"event_count\""
        ),
        "PostgreSQL SQL: {postgres}"
    );
    assert!(
        postgres.contains("GROUP BY 1"),
        "PostgreSQL SQL: {postgres}"
    );
    assert!(
        postgres.contains("ORDER BY q.\"bin\" ASC"),
        "PostgreSQL SQL: {postgres}"
    );

    let clickhouse = compile_to_clickhouse(query).unwrap();
    assert!(
        clickhouse.contains("toStartOfInterval(q.`timestamp`, toIntervalMinute(5)) AS `__lql_g_0`"),
        "ClickHouse SQL: {clickhouse}"
    );
    assert!(
        clickhouse.contains("SELECT b.`__lql_g_0` AS `bin`, COUNT(*) AS `event_count`"),
        "ClickHouse SQL: {clickhouse}"
    );
    assert!(
        clickhouse.contains("GROUP BY b.`__lql_g_0`)"),
        "ClickHouse GROUP BY must reference qualified derived group column: {clickhouse}"
    );
    assert!(
        !clickhouse.contains("GROUP BY toStartOfInterval(q.`timestamp`, toIntervalMinute(5)) AS"),
        "ClickHouse GROUP BY must not contain AS alias: {clickhouse}"
    );
    assert!(
        clickhouse.contains("ORDER BY q.`bin` ASC"),
        "ClickHouse SQL: {clickhouse}"
    );
}

#[test]
fn summarize_multi_group_aliases_all_group_columns_across_dialects() {
    let query =
        "from events | summarize total = count() by bin(timestamp, 5m), service | sort bin asc";

    for target in [Target::DuckDB, Target::PostgreSQL] {
        let rendered = render_query(query, target).unwrap();
        assert!(
            rendered
                .sql
                .contains("AS \"bin\", q.\"service\" AS \"service\", COUNT(*) AS \"total\""),
            "{target:?}: {}",
            rendered.sql
        );
        assert!(
            rendered.sql.contains("GROUP BY 1, 2"),
            "{target:?}: {}",
            rendered.sql
        );
        assert!(
            rendered.sql.contains("ORDER BY q.\"bin\" ASC"),
            "{target:?}: {}",
            rendered.sql
        );
        assert_eq!(rendered.parameters.len(), 1, "{target:?}");
    }

    let clickhouse = render_query(query, Target::ClickHouse).unwrap();
    assert!(
        clickhouse.sql.contains(
            "SELECT b.`__lql_g_0` AS `bin`, b.`__lql_g_1` AS `service`, COUNT(*) AS `total`"
        ),
        "ClickHouse SQL: {}",
        clickhouse.sql
    );
    assert!(
        clickhouse
            .sql
            .contains("GROUP BY b.`__lql_g_0`, b.`__lql_g_1`) AS q ORDER BY q.`bin` ASC"),
        "ClickHouse GROUP BY must reference qualified derived group columns: {}",
        clickhouse.sql
    );
    assert!(
        !clickhouse.sql.contains("GROUP BY 1"),
        "ClickHouse SQL: {}",
        clickhouse.sql
    );
    assert_eq!(clickhouse.parameters.len(), 1);
}

#[test]
fn summarize_function_group_expression_aliases_column() {
    let query = "from events | summarize count() by tolower(service) | sort tolower asc";

    let duckdb = compile_to_duckdb(query).unwrap();
    assert!(
        duckdb.contains("SELECT LOWER(q.\"service\") AS \"tolower\", COUNT(*) AS \"count\""),
        "DuckDB SQL: {duckdb}"
    );
    assert!(
        duckdb.contains("ORDER BY q.\"tolower\" ASC"),
        "DuckDB SQL: {duckdb}"
    );

    let clickhouse = compile_to_clickhouse(query).unwrap();
    assert!(
        clickhouse.contains("LOWER(q.`service`) AS `__lql_g_0`"),
        "ClickHouse SQL: {clickhouse}"
    );
    assert!(
        clickhouse.contains("SELECT b.`__lql_g_0` AS `tolower`, COUNT(*) AS `count`"),
        "ClickHouse SQL: {clickhouse}"
    );
    assert!(
        clickhouse.contains("GROUP BY b.`__lql_g_0`) AS q ORDER BY q.`tolower` ASC"),
        "ClickHouse SQL: {clickhouse}"
    );
}

#[test]
fn clickhouse_output() {
    let sql = compile_to_clickhouse(r#"from events | where level = "error" | limit 5"#).unwrap();
    assert!(sql.contains("LIMIT 5"));
    assert!(sql.contains("'error'"));
}

#[test]
fn clickhouse_percentile() {
    let sql = compile_to_clickhouse("from events | summarize p95(duration_ms)").unwrap();
    assert!(sql.contains("quantile(0.95)"));
}

#[test]
fn clickhouse_string_literals_escape_backslashes() {
    // A backslash followed by a quote must be escaped too. Without it, `\'` is
    // consumed as an escaped quote and the trailing text breaks out of the literal.
    let sql = compile_to_clickhouse(r#"from events | where service = "a\\' OR 1=1 --""#).unwrap();
    assert!(
        sql.contains(r#"'a\\\' OR 1=1 --'"#),
        "backslash must be doubled and the quote backslash-escaped so the payload stays inside the literal: {sql}"
    );
}

#[test]
#[allow(deprecated)]
fn clickhouse_compiler_literal_escapes_backslashes() {
    // Exercises compiler::clickhouse::compile directly (the location named in the
    // finding), alongside the public compile_to_clickhouse path above.
    let pipeline = parse(r#"from events | where service = "a\\' OR 1=1 --""#).unwrap();
    let sql =
        lql::compiler::clickhouse::compile(&pipeline, &lql::Schema::clickhouse_default()).unwrap();
    assert!(
        sql.contains(r#"q.`service` = 'a\\\' OR 1=1 --'"#),
        "direct compiler must double the backslash and escape the quote: {sql}"
    );
}

#[test]
fn clickhouse_string_literals_escape_single_quotes() {
    // ClickHouse escapes embedded single quotes with a backslash.
    let sql = compile_to_clickhouse(r#"from events | where service = "o'brien""#).unwrap();
    assert!(
        sql.contains(r"o\'brien"),
        "single quotes must be backslash-escaped: {sql}"
    );
}

#[test]
fn clickhouse_string_literals_escape_standalone_backslashes() {
    let sql = compile_to_clickhouse(r#"from events | where path = "C:\\temp\\new""#).unwrap();
    assert!(
        sql.contains("'C:\\\\temp\\\\new'"),
        "every backslash must be doubled: {sql}"
    );
}

#[test]
fn clickhouse_timeseries() {
    let sql = compile_to_clickhouse("from events | timeseries 1h").unwrap();
    assert!(sql.contains("toStartOfInterval"));
    assert!(sql.contains("toIntervalHour(1)"));
}

#[test]
fn inline_parameters_duckdb_value_containing_question_mark() {
    // The '?' inside the first literal is data, not a placeholder. Inlining must
    // not re-scan the already-substituted value and bind the second parameter
    // into it, leaving the real second placeholder unbound.
    let sql = compile_to_duckdb(r#"from events | where message = "what?" and duration_ms > 1000"#)
        .unwrap();
    assert!(
        sql.contains("'what?'"),
        "first literal must be preserved: {sql}"
    );
    assert!(
        sql.contains("> 1000"),
        "second parameter must be inlined: {sql}"
    );
    assert!(!sql.contains("> ?"), "no placeholder may remain: {sql}");
}

#[test]
fn inline_parameters_clickhouse_value_containing_later_marker() {
    // A literal containing the text of a later ClickHouse marker must survive
    // verbatim; replacement must happen in a single pass over the original SQL.
    let sql =
        compile_to_clickhouse(r#"from events | where message = "{p1:String}" and service = "api""#)
            .unwrap();
    assert!(
        sql.contains("'{p1:String}'"),
        "marker-like text in the first literal must be preserved: {sql}"
    );
    assert!(
        sql.contains("= 'api'"),
        "second parameter must be inlined: {sql}"
    );
}

#[test]
fn inline_parameters_postgres_value_containing_later_marker() {
    // Same hazard for PostgreSQL positional markers: '$2' inside an earlier
    // value must not consume the binding belonging to the second parameter.
    let sql =
        compile_to_postgres(r#"from events | where message = "$2" and service = "api""#).unwrap();
    assert!(
        sql.contains("'$2'"),
        "marker-like text must be preserved: {sql}"
    );
    assert!(
        sql.contains("= 'api'"),
        "second parameter must be inlined: {sql}"
    );
}

#[test]
fn pipeline_parse_ast() {
    let pipeline = parse(r#"from events | where level = "error" | summarize count() by service | sort count desc | limit 10"#).unwrap();
    assert_eq!(pipeline.statements.len(), 5);
}

#[test]
fn validate_valid_query() {
    assert!(validate_query(r#"from events | where service = "checkout" | limit 10"#).is_ok());
}

#[test]
fn validate_unknown_field() {
    assert!(validate_query(r#"from events | where totally_fake_field = "x""#).is_err());
}

#[test]
fn where_has_string() {
    let sql = compile_to_duckdb(r#"from events | where message has "100%_done""#).unwrap();
    assert!(sql.contains("contains("));
    assert!(sql.contains("'100%_done'"));
}

#[test]
fn where_startswith() {
    let sql = compile_to_duckdb(r#"from events | where service startswith "check_""#).unwrap();
    assert!(sql.contains("starts_with("));
    assert!(sql.contains("'check_'"));
}

#[test]
fn summarize_with_alias() {
    let sql = compile_to_duckdb(r#"from events | summarize cnt = count() by service"#).unwrap();
    assert!(sql.contains("AS"));
}

#[test]
fn where_in_list() {
    let sql = compile_to_duckdb(r#"from events | where level in ("error", "fatal")"#).unwrap();
    assert!(sql.contains("IN ("));
}

#[test]
fn nested_field_access_requires_declared_dynamic_root() {
    assert!(validate_query(r#"from events | where not_declared.id = "u123""#).is_err());
}
#[test]
fn take_alias_emits_limit() {
    let sql = compile_to_duckdb("from events | take 7").unwrap();
    assert!(sql.contains("LIMIT 7"));
}

#[test]
fn project_wildcard_preserves_wildcard_sql() {
    let sql = compile_to_duckdb("from events | project *").unwrap();
    assert!(sql.contains("SELECT * FROM"));
    assert!(!sql.contains("AS \"*\""));
}

#[test]
fn distinct_wildcard_preserves_wildcard_sql() {
    let sql = compile_to_duckdb("from events | distinct *").unwrap();
    assert!(sql.contains("SELECT DISTINCT * FROM"));
    assert!(!sql.contains("AS \"*\""));
}

#[test]
fn distinct_projects_unique_values() {
    let sql = compile_to_duckdb("from events | distinct service").unwrap();
    assert!(sql.starts_with("SELECT DISTINCT"));
    assert!(sql.contains("\"service\""));
}

#[test]
fn between_is_inclusive_and_clickhouse_parity_exists() {
    let duckdb = compile_to_duckdb("from events | where duration_ms between 100 and 200").unwrap();
    assert!(
        duckdb.contains("(q.\"duration_ms\" BETWEEN 100 AND 200)"),
        "{duckdb}"
    );

    let clickhouse =
        compile_to_clickhouse("from events | where duration_ms not between 100 and 200").unwrap();
    assert!(
        clickhouse.contains("(q.`duration_ms` NOT BETWEEN 100 AND 200)"),
        "{clickhouse}"
    );

    let postgres =
        compile_to_postgres("from events | where duration_ms between 100 and 200").unwrap();
    assert!(
        postgres.contains("(q.\"duration_ms\" BETWEEN 100 AND 200)"),
        "{postgres}"
    );
}

#[test]
fn not_in_and_regex_match_compile_for_both_targets() {
    let duckdb = compile_to_duckdb(
        r#"from events | where service not in ("api", "web") and message matches "^fail""#,
    )
    .unwrap();
    assert!(duckdb.contains("NOT IN"));
    assert!(duckdb.contains("regexp_matches("));

    let clickhouse =
        compile_to_clickhouse(r#"from events | where message not matches "timeout""#).unwrap();
    assert!(clickhouse.contains("NOT match("));
}

#[test]
fn postgres_regex_match_and_not_match_use_single_negation() {
    let not_matches = render_query(
        r#"from events | where service not matches "^api$" | project service"#,
        Target::PostgreSQL,
    )
    .unwrap();
    assert!(not_matches.sql.contains("q.\"service\" !~ $1"));
    assert!(!not_matches.sql.contains("NOT"));
    assert_eq!(not_matches.parameters[0].value, serde_json::json!("^api$"));

    let matches = render_query(
        r#"from events | where service matches "^api$" | project service"#,
        Target::PostgreSQL,
    )
    .unwrap();
    assert!(matches.sql.contains("q.\"service\" ~ $1"));
    assert!(!matches.sql.contains("!~"));

    let sql = compile_to_postgres(r#"from events | where message not matches "^timeout""#).unwrap();
    assert!(sql.contains("!~"));
    assert!(!sql.contains("NOT"));
}

#[test]
fn compile_rejects_unknown_fields_before_sql_generation() {
    let error = compile_to_duckdb(r#"from events | where definitely_missing = "x""#).unwrap_err();
    assert!(error.to_string().contains("unknown field"));
}

#[test]
fn invalid_function_arity_returns_error_instead_of_panicking() {
    let error = compile_to_duckdb("from events | where isempty()").unwrap_err();
    assert!(error.to_string().contains("invalid argument count"));
}

#[test]
fn validate_rejects_invalid_function_arity() {
    assert!(validate_query("from events | where isempty()").is_err());
}

#[test]
fn string_and_array_builtins_compile_for_both_targets() {
    let duckdb = compile_to_duckdb(
        r#"from events | project replace(message, "old", "new"), split(service, "/"), array_length(split(service, "/"))"#,
    )
    .unwrap();
    assert!(duckdb.contains("REPLACE("));
    assert!(duckdb.contains("STRING_SPLIT("));
    assert!(duckdb.contains("ARRAY_LENGTH("));

    let clickhouse = compile_to_clickhouse(
        r#"from events | project replace(message, "old", "new"), split(service, "/"), array_length(split(service, "/"))"#,
    )
    .unwrap();
    assert!(clickhouse.contains("replaceAll("));
    assert!(clickhouse.contains("splitByString("));
    assert!(clickhouse.contains("length("));
    let duckdb_bin = compile_to_duckdb("from events | project bin(timestamp, 1h)").unwrap();
    assert!(duckdb_bin.contains("time_bucket("));
    let clickhouse_bin = compile_to_clickhouse("from events | project bin(timestamp, 1h)").unwrap();
    assert!(clickhouse_bin.contains("toStartOfInterval("));
}

#[test]
fn strlen_returns_integer_and_supports_arithmetic_and_comparisons() {
    for target in [Target::DuckDB, Target::ClickHouse, Target::PostgreSQL] {
        let alone = render_query("from events | project strlen(service)", target).unwrap();
        assert_eq!(alone.output_schema[0].field_type, ValueType::Int);
        match target {
            Target::ClickHouse => assert!(alone.sql.contains("lengthUTF8("), "{}", alone.sql),
            Target::DuckDB | Target::PostgreSQL => {
                assert!(alone.sql.contains("LENGTH("), "{}", alone.sql)
            }
        }

        let arithmetic = render_query(
            "from events | extend size = strlen(service) + 1 | project size",
            target,
        )
        .unwrap();
        assert_eq!(arithmetic.output_schema[0].field_type, ValueType::Int);

        render_query("from events | where strlen(service) > 3", target)
            .expect("strlen should be valid in numeric comparisons");
    }
}

#[test]
fn clickhouse_split_guards_nullable_inputs_and_preserves_parameter_bindings() {
    let ch_plan = render_query(
        r#"from events | project split(message, "-")"#,
        Target::ClickHouse,
    )
    .unwrap();
    assert!(
        ch_plan.sql.contains(
            "if(isNull(q.`message`) OR isNull({p0:String}), emptyArrayString(), splitByString(ifNull({p1:String}, ''), ifNull(q.`message`, '')))"
        ),
        "unexpected ClickHouse split SQL: {}",
        ch_plan.sql
    );
    assert_eq!(ch_plan.parameters.len(), 2);
    assert_eq!(ch_plan.parameters[0].value, serde_json::json!("-"));
    assert_eq!(ch_plan.parameters[1].value, serde_json::json!("-"));
    assert_eq!(ch_plan.parameters[0].logical_type, ValueType::String);
    assert_eq!(ch_plan.parameters[1].logical_type, ValueType::String);

    let ch_inlined = compile_to_clickhouse(r#"from events | project split(message, "-")"#).unwrap();
    assert!(
        ch_inlined.contains(
            "if(isNull(q.`message`) OR isNull('-'), emptyArrayString(), splitByString(ifNull('-', ''), ifNull(q.`message`, '')))"
        ),
        "unexpected inlined ClickHouse split SQL: {}",
        ch_inlined
    );

    let duckdb = compile_to_duckdb(r#"from events | project split(message, "-")"#).unwrap();
    assert!(duckdb.contains(r#"STRING_SPLIT(q."message", '-')"#));

    let postgres = compile_to_postgres(r#"from events | project split(message, "-")"#).unwrap();
    assert!(postgres.contains(r#"string_to_array(q."message", '-')"#));
}

#[test]
fn split_array_length_log_and_sqrt_report_accurate_types_and_support_comparisons() {
    for target in [Target::DuckDB, Target::ClickHouse, Target::PostgreSQL] {
        let split_plan =
            render_query(r#"from events | project split(service, "/")"#, target).unwrap();
        assert_eq!(split_plan.output_schema[0].field_type, ValueType::Array);

        let split_len_plan = render_query(
            r#"from events | project array_length(split(service, "/"))"#,
            target,
        )
        .unwrap();
        assert_eq!(split_len_plan.output_schema[0].field_type, ValueType::Int);

        render_query(
            r#"from events | where array_length(split(service, "/")) > 1"#,
            target,
        )
        .expect("array_length should be valid in numeric comparisons");

        let arr_len_arith = render_query(
            r#"from events | extend parts = array_length(split(service, "/")) + 1 | project parts"#,
            target,
        )
        .unwrap();
        assert_eq!(arr_len_arith.output_schema[0].field_type, ValueType::Int);

        let log_plan = render_query("from events | project log(duration_ms)", target).unwrap();
        assert_eq!(log_plan.output_schema[0].field_type, ValueType::Float);

        let sqrt_plan = render_query("from events | project sqrt(duration_ms)", target).unwrap();
        assert_eq!(sqrt_plan.output_schema[0].field_type, ValueType::Float);

        render_query("from events | where log(duration_ms) > 1.5", target)
            .expect("log should be valid in numeric comparisons");
        render_query("from events | where sqrt(duration_ms) >= 2.0", target)
            .expect("sqrt should be valid in numeric comparisons");

        let sqrt_arith = render_query(
            "from events | extend s = sqrt(duration_ms) + 1.0 | project s",
            target,
        )
        .unwrap();
        assert_eq!(sqrt_arith.output_schema[0].field_type, ValueType::Float);
    }
}

#[test]
fn typeof_normalizes_dialect_types_to_canonical_lql_names() {
    let duckdb = render_query("from events | project typeof(service)", Target::DuckDB).unwrap();
    assert_eq!(duckdb.output_schema[0].field_type, ValueType::String);
    assert!(duckdb
        .sql
        .contains("CASE WHEN LOWER(TYPEOF(q.\"service\"))"));
    assert!(duckdb.sql.contains("THEN 'array'"));
    assert!(duckdb.sql.contains("THEN 'bool'"));
    assert!(duckdb.sql.contains("THEN 'int'"));
    assert!(duckdb.sql.contains("THEN 'float'"));
    assert!(duckdb.sql.contains("THEN 'string'"));
    assert!(duckdb.sql.contains("THEN 'timestamp'"));
    assert!(duckdb.sql.contains("ELSE LOWER(TYPEOF(q.\"service\")) END"));

    let clickhouse =
        render_query("from events | project typeof(error)", Target::ClickHouse).unwrap();
    assert_eq!(clickhouse.output_schema[0].field_type, ValueType::String);
    assert!(clickhouse.sql.contains("toTypeName(q.`error`)"));
    assert!(clickhouse.sql.contains("^Nullable\\\\((.*)\\\\)$"));
    assert!(clickhouse.sql.contains("^LowCardinality\\\\((.*)\\\\)$"));
    assert!(clickhouse.sql.contains("THEN 'array'"));
    assert!(clickhouse.sql.contains("THEN 'bool'"));
    assert!(clickhouse.sql.contains("THEN 'int'"));
    assert!(clickhouse.sql.contains("THEN 'float'"));
    assert!(clickhouse.sql.contains("THEN 'string'"));
    assert!(clickhouse.sql.contains("THEN 'timestamp'"));
    assert!(clickhouse.sql.contains("THEN 'unknown'"));
    assert!(clickhouse.sql.contains("ELSE lower(replaceRegexpOne("));

    let postgres =
        render_query("from events | project typeof(service)", Target::PostgreSQL).unwrap();
    assert_eq!(postgres.output_schema[0].field_type, ValueType::String);
    assert!(postgres
        .sql
        .contains("LOWER(CAST(pg_typeof(q.\"service\") AS TEXT))"));
    assert!(postgres.sql.contains("THEN 'array'"));
    assert!(postgres.sql.contains("THEN 'bool'"));
    assert!(postgres.sql.contains("THEN 'int'"));
    assert!(postgres.sql.contains("THEN 'float'"));
    assert!(postgres.sql.contains("THEN 'string'"));
    assert!(postgres.sql.contains("THEN 'timestamp'"));
    assert!(postgres
        .sql
        .contains("ELSE LOWER(CAST(pg_typeof(q.\"service\") AS TEXT)) END"));

    for target in [Target::DuckDB, Target::ClickHouse, Target::PostgreSQL] {
        let lit_plan = render_query(r#"from events | project typeof("hello")"#, target).unwrap();
        assert_eq!(lit_plan.output_schema[0].field_type, ValueType::String);
        assert!(
            !lit_plan.parameters.is_empty(),
            "typeof with literal should bind parameters for {:?}",
            target
        );
        assert!(lit_plan
            .parameters
            .iter()
            .all(|p| p.value == serde_json::json!("hello")));
    }
}

#[test]
fn parameter_order_follows_generated_sql_text() {
    let plan = render_query(
        "from events | where timestamp >= ago(24h) | summarize p95(duration_ms) by service",
        Target::DuckDB,
    )
    .unwrap();
    assert!(
        plan.sql.find("quantile_cont(").unwrap()
            < plan.sql.find("CAST(NOW() AS TIMESTAMP) -").unwrap()
    );
    assert_eq!(plan.parameters[0].value, serde_json::json!(0.95));
    assert_eq!(plan.parameters[1].value, serde_json::json!(24));
}

#[test]
fn isempty_and_between_evaluate_operands_once() {
    let empty = render_query(r#"from events | project isempty("x")"#, Target::DuckDB).unwrap();
    assert_eq!(empty.sql.matches('?').count(), 1, "{}", empty.sql);
    assert_eq!(empty.parameters.len(), 1);
    assert!(
        empty.sql.contains("(COALESCE(?, '') = '')"),
        "{}",
        empty.sql
    );

    let nonempty =
        render_query(r#"from events | project isnotempty("x")"#, Target::DuckDB).unwrap();
    assert_eq!(nonempty.sql.matches('?').count(), 1, "{}", nonempty.sql);
    assert_eq!(nonempty.parameters.len(), 1);
    assert!(
        nonempty.sql.contains("(COALESCE(?, '') != '')"),
        "{}",
        nonempty.sql
    );

    let between = render_query("from events | where 5 between 1 and 10", Target::DuckDB).unwrap();
    assert_eq!(between.sql.matches('?').count(), 3, "{}", between.sql);
    assert_eq!(
        between
            .parameters
            .iter()
            .map(|parameter| parameter.value.clone())
            .collect::<Vec<_>>(),
        vec![
            serde_json::json!(5),
            serde_json::json!(1),
            serde_json::json!(10)
        ]
    );
}

#[test]
fn null_comparisons_use_sql_null_predicates() {
    let equals = render_query("from events | where error = null", Target::DuckDB).unwrap();
    assert!(equals.sql.contains("IS NULL"));
    assert!(equals.parameters.is_empty());

    let not_equals = render_query("from events | where null != error", Target::ClickHouse).unwrap();
    assert!(not_equals.sql.contains("IS NOT NULL"));
    assert!(not_equals.parameters.is_empty());
}

#[test]
fn non_equality_null_literals_emit_sql_null_without_bind_parameters() {
    let cases = [
        (
            "from events | project msg = coalesce(null, message)",
            "COALESCE(NULL,",
            0usize,
        ),
        (
            "from events | project lowered = tolower(null)",
            "LOWER(NULL)",
            0usize,
        ),
        (
            "from events | where service not in (\"auth\", null) | project event_id",
            ", NULL)",
            1usize,
        ),
        (
            "from events | where status_code not in (2, null) | project event_id",
            ", NULL)",
            1usize,
        ),
        (
            "from events | project x = if(level = \"error\", duration_ms, null)",
            "ELSE NULL END",
            1usize,
        ),
        (
            "from events | extend x = null | project event_id, x",
            "NULL AS",
            0usize,
        ),
        (
            "from events | where isempty(null) and not isnotempty(null) | project event_id",
            "(COALESCE(NULL, '') = '') AND NOT ((COALESCE(NULL, '') != ''))",
            0usize,
        ),
        ("from events | project t = typeof(null)", "(NULL)", 0usize),
    ];

    for target in Target::ALL {
        for (query, expected_sql_fragment, expected_param_count) in &cases {
            let plan = render_query(query, target)
                .unwrap_or_else(|err| panic!("failed on {target:?} for `{query}`: {err}"));
            assert!(
                plan.sql.contains(expected_sql_fragment),
                "expected `{expected_sql_fragment}` in SQL on {target:?} for `{query}`, got: {}",
                plan.sql
            );
            assert_eq!(
                plan.parameters.len(),
                *expected_param_count,
                "unexpected bind parameter count on {target:?} for `{query}`: {:?}",
                plan.parameters
            );
        }

        // Named parameter with `"type": "null"` lowers identically to SQL NULL.
        let named_null = render_query_with_parameters(
            "from events | project x = coalesce($p, service)",
            target,
            &serde_json::json!({
                "p": {"type": "null", "value": null}
            }),
        )
        .unwrap();
        assert!(
            named_null.sql.contains("COALESCE(NULL,"),
            "expected COALESCE(NULL, ...) on {target:?}, got: {}",
            named_null.sql
        );
        assert!(
            named_null.parameters.is_empty(),
            "expected zero bind parameters for named null parameter on {target:?}, got: {:?}",
            named_null.parameters
        );

        // Non-null dynamic parameter must remain bound as a parameter.
        let dynamic_param = render_query_with_parameters(
            "from events | project x = $payload",
            target,
            &serde_json::json!({
                "payload": {"type": "dynamic", "value": {"ok": true}}
            }),
        )
        .unwrap();
        assert_eq!(dynamic_param.parameters.len(), 1);
        assert_eq!(dynamic_param.parameters[0].logical_type, ValueType::Dynamic);
    }
}

#[test]
fn duration_arithmetic_and_bucketing_use_native_intervals() {
    let duckdb = compile_to_duckdb(
        "from events | where timestamp >= now() - 24h | project bin(timestamp, 5m)",
    )
    .unwrap();
    assert!(duckdb.contains("CAST(NOW() AS TIMESTAMP) - (24 * INTERVAL '1 hour')"));
    assert!(duckdb.contains("time_bucket((5 * INTERVAL '1 minute')"));

    let clickhouse = compile_to_clickhouse(
        "from events | where timestamp >= ago(24h) | project bin(timestamp, 5m)",
    )
    .unwrap();
    assert!(clickhouse.contains("NOW() - toIntervalHour(24)"));
    assert!(clickhouse.contains("toStartOfInterval"));
    assert!(clickhouse.contains("toIntervalMinute(5)"));
}

#[test]
fn typed_timestamp_and_dynamic_parameters_are_preserved() {
    let timestamp = render_query_with_parameters(
        "from events | where timestamp >= $from",
        Target::ClickHouse,
        &serde_json::json!({
            "from": {"type": "timestamp", "value": "2026-01-01T00:00:00Z"}
        }),
    )
    .unwrap();
    assert_eq!(timestamp.parameters[0].logical_type, ValueType::Timestamp);
    assert_eq!(
        timestamp.parameters[0].value,
        serde_json::json!("2026-01-01T00:00:00Z")
    );
    assert!(timestamp.sql.contains("DateTime64(3)"));

    let dynamic = render_query_with_parameters(
        "from events | project $payload",
        Target::DuckDB,
        &serde_json::json!({
            "payload": {"type": "dynamic", "value": {"attempt": 2, "ok": true}}
        }),
    )
    .unwrap();
    assert_eq!(dynamic.parameters[0].logical_type, ValueType::Dynamic);
    assert_eq!(
        dynamic.parameters[0].value,
        serde_json::json!({"attempt": 2, "ok": true})
    );
}

#[test]
fn last_aggregate_is_reachable() {
    let duckdb = compile_to_duckdb("from events | summarize last(service)").unwrap();
    assert!(duckdb.contains("LAST("));
    assert!(!duckdb.contains("LAST_VALUE("));
}

#[test]
fn first_and_last_aggregates_render_as_dialect_aggregates() {
    // FIRST_VALUE/LAST_VALUE are window functions requiring OVER(); they must
    // never be emitted for a summarize aggregation on any target.
    let duckdb_first = compile_to_duckdb("from events | summarize first(service)").unwrap();
    assert!(
        duckdb_first.contains("FIRST(q.\"service\")"),
        "{duckdb_first}"
    );
    assert!(!duckdb_first.contains("FIRST_VALUE"), "{duckdb_first}");

    let duckdb_last = compile_to_duckdb("from events | summarize last(service)").unwrap();
    assert!(duckdb_last.contains("LAST(q.\"service\")"), "{duckdb_last}");
    assert!(!duckdb_last.contains("LAST_VALUE"), "{duckdb_last}");

    let clickhouse_first = compile_to_clickhouse("from events | summarize first(service)").unwrap();
    assert!(
        clickhouse_first.contains("any_respect_nulls(q.`service`)"),
        "{clickhouse_first}"
    );

    let clickhouse_last = compile_to_clickhouse("from events | summarize last(service)").unwrap();
    assert!(
        clickhouse_last.contains("anyLast_respect_nulls(q.`service`)"),
        "{clickhouse_last}"
    );

    let postgres_first = compile_to_postgres("from events | summarize first(service)").unwrap();
    assert!(
        postgres_first.contains("(array_agg(q.\"service\"))[1]"),
        "{postgres_first}"
    );
    assert!(!postgres_first.contains("FIRST_VALUE"), "{postgres_first}");

    let postgres_last = compile_to_postgres("from events | summarize last(service)").unwrap();
    assert_eq!(
        postgres_last.matches("array_agg(q.\"service\")").count(),
        1,
        "{postgres_last}"
    );
    assert!(
        postgres_last.contains("array_length(a.\"__lql_last_0\", 1)"),
        "{postgres_last}"
    );
    assert!(!postgres_last.contains("LAST_VALUE"), "{postgres_last}");
}

#[test]
fn first_and_last_aggregates_preserve_argument_types_in_output_schema() {
    let document = serde_json::json!({
        "schema_version": "v1",
        "sources": {
            "events": {
                "physical": "events",
                "fields": [
                    {"name": "service", "field_type": "string", "physical": {"column": "service", "storage": "projection"}},
                    {"name": "duration_ms", "field_type": "float", "physical": {"column": "duration_ms", "storage": "projection"}}
                ]
            }
        }
    });
    let schema = Schema::from_document(&document, "events").unwrap();
    let plan = lql::render_query_with_options(
        "from events | summarize first_service = first(service), last_service = last(service), first_duration = first(duration_ms), last_duration = last(duration_ms)",
        Target::DuckDB,
        &serde_json::Value::Null,
        &serde_json::Value::Null,
        schema,
        QueryPolicy::default(),
    )
    .unwrap();

    assert_eq!(
        plan.output_schema
            .iter()
            .map(|column| column.field_type.clone())
            .collect::<Vec<_>>(),
        vec![
            ValueType::String,
            ValueType::String,
            ValueType::Float,
            ValueType::Float
        ]
    );
    assert!(plan.output_schema.iter().all(|column| column.nullable));
    assert!(plan.sql.contains("FIRST(q.\"service\")"));
    assert!(plan.sql.contains("LAST(q.\"service\")"));
    assert!(plan.sql.contains("FIRST(q.\"duration_ms\")"));
    assert!(plan.sql.contains("LAST(q.\"duration_ms\")"));
}

#[test]
fn log_has_natural_logarithm_semantics_on_both_targets() {
    let duckdb = compile_to_duckdb("from events | project log(duration_ms)").unwrap();
    assert!(duckdb.contains("LN("));
    let clickhouse = compile_to_clickhouse("from events | project log(duration_ms)").unwrap();
    assert!(clickhouse.contains("log("));
}

#[test]
fn semantic_corpus_v01_keeps_target_contracts() {
    let cases = [
        ("from events | where level = \"error\" | take 5", "LIMIT"),
        ("from events | summarize count() by service", "COUNT"),
        ("from events | project to_string(status_code)", "CAST"),
    ];
    for (source, duckdb_marker) in cases {
        let duckdb = compile_to_duckdb(source).unwrap();
        assert!(
            duckdb.contains(duckdb_marker),
            "DuckDB corpus case: {source}"
        );
        let clickhouse = compile_to_clickhouse(source).unwrap();
        assert!(!clickhouse.is_empty(), "ClickHouse corpus case: {source}");
    }
}

/// Both scope predicates must be bound as parameters, in order, applied
/// directly to the source scan (not appended after aggregation/projection).
fn assert_source_scope(plan: &lql::CompiledQuery) {
    assert!(
        plan.sql
            .contains(r#"FROM "events" WHERE (CASE WHEN json_valid("events"."raw")"#)
            && plan
                .sql
                .contains(r#"= ?)) AS q WHERE (q."environment" = ?)"#),
        "scope predicate must filter the source scan directly: {}",
        plan.sql
    );
    let values: Vec<_> = plan.parameters.iter().map(|p| p.value.clone()).collect();
    assert_eq!(
        &values[..2],
        &[
            serde_json::json!("tenant-a"),
            serde_json::json!("production")
        ]
    );
    assert_eq!(plan.parameters[0].logical_type, ValueType::String);
    assert_eq!(plan.parameters[1].logical_type, ValueType::String);
}

#[test]
fn scoped_summarize_query_filters_at_source() {
    let plan = render_query_with_context(
        r#"from events | summarize count(), avg(duration_ms) by service | sort count desc"#,
        Target::DuckDB,
        &serde_json::json!({}),
        &serde_json::json!({"collector": "tenant-a", "environment": "production"}),
    )
    .unwrap();

    assert_source_scope(&plan);
    assert!(plan.sql.contains("GROUP BY"), "{}", plan.sql);
    assert!(plan.sql.contains("COUNT(*)"), "{}", plan.sql);
}

#[test]
fn scoped_project_query_dropping_scope_columns_still_filters_at_source() {
    // Regression: previously the scope `Where` was appended after `project`, so
    // `collector`/`environment` no longer existed and analysis failed.
    let plan = render_query_with_context(
        r#"from events | project service, duration_ms | sort duration_ms desc"#,
        Target::DuckDB,
        &serde_json::json!({}),
        &serde_json::json!({"collector": "tenant-a", "environment": "production"}),
    )
    .unwrap();

    assert_source_scope(&plan);
    assert!(plan.sql.contains("SELECT q.\"service\""), "{}", plan.sql);
}

#[test]
fn scoped_sort_query_filters_at_source() {
    let plan = render_query_with_context(
        r#"from events | sort timestamp desc | limit 10"#,
        Target::DuckDB,
        &serde_json::json!({}),
        &serde_json::json!({"collector": "tenant-a", "environment": "production"}),
    )
    .unwrap();

    assert_source_scope(&plan);
    assert!(plan.sql.contains("ORDER BY"), "{}", plan.sql);
    assert!(plan.sql.contains("LIMIT ?"), "{}", plan.sql);
}

#[test]
fn scoped_query_with_single_scope_field_filters_at_source() {
    let plan = render_query_with_context(
        r#"from events | summarize count() by service"#,
        Target::DuckDB,
        &serde_json::json!({}),
        &serde_json::json!({"collector": "tenant-a"}),
    )
    .unwrap();

    assert!(
        plan.sql
            .contains(r#"FROM "events" WHERE (CASE WHEN json_valid("events"."raw")"#)
            && plan.sql.contains(r#"= ?)) AS q GROUP BY 1"#),
        "single scope predicate must filter the source: {}",
        plan.sql
    );
    assert_eq!(plan.parameters.len(), 1);
    assert_eq!(plan.parameters[0].value, serde_json::json!("tenant-a"));
}

#[test]
fn postgres_uses_numbered_parameters_and_native_dialect() {
    let plan = render_query(
        "from events | where service startswith \"api\" and duration_ms >= 5 | take 2",
        Target::PostgreSQL,
    )
    .unwrap();
    assert!(plan.sql.contains("$1"));
    assert!(plan.sql.contains("$2"));
    let sql = compile_to_postgres("from events | where level = \"error\"").unwrap();
    assert!(sql.contains("'error'"));
}

#[test]
fn division_types_and_sql_match_backend_semantics() {
    let postgres_int_division =
        render_query("from events | project 5 / 2", Target::PostgreSQL).unwrap();
    assert!(
        postgres_int_division
            .sql
            .contains("(CAST($1 AS DOUBLE PRECISION) / $2)"),
        "PostgreSQL integer division must cast dividend to DOUBLE PRECISION: {}",
        postgres_int_division.sql
    );
    assert_eq!(
        postgres_int_division.output_schema[0].field_type,
        ValueType::Float
    );

    let postgres_mixed_division =
        render_query("from events | project 5 / 2.0", Target::PostgreSQL).unwrap();
    assert!(
        postgres_mixed_division
            .sql
            .contains("(CAST($1 AS DOUBLE PRECISION) / $2)"),
        "PostgreSQL mixed division must cast dividend to DOUBLE PRECISION: {}",
        postgres_mixed_division.sql
    );
    assert_eq!(
        postgres_mixed_division.output_schema[0].field_type,
        ValueType::Float
    );

    let duckdb_div = render_query("from events | project 5 / 2", Target::DuckDB).unwrap();
    assert_eq!(duckdb_div.output_schema[0].field_type, ValueType::Float);
    assert!(
        duckdb_div
            .sql
            .starts_with(r#"SELECT (? / ?) AS "expression" FROM"#),
        "DuckDB: {}",
        duckdb_div.sql
    );

    let clickhouse_div = render_query("from events | project 5 / 2", Target::ClickHouse).unwrap();
    assert_eq!(clickhouse_div.output_schema[0].field_type, ValueType::Float);
    assert!(
        clickhouse_div
            .sql
            .starts_with("SELECT ({p0:Int64} / {p1:Int64}) AS `expression` FROM"),
        "ClickHouse: {}",
        clickhouse_div.sql
    );
}

#[test]
fn postgres_startswith_and_endswith_escape_wildcards() {
    let starts = render_query(
        r#"from events | where service startswith "api_v1%""#,
        Target::PostgreSQL,
    )
    .unwrap();
    assert!(
        starts.sql.contains(r#"starts_with(q."service", $1)"#),
        "PostgreSQL startswith must use starts_with(): {}",
        starts.sql
    );
    assert!(
        !starts.sql.contains("LIKE"),
        "PostgreSQL startswith must not emit LIKE: {}",
        starts.sql
    );

    let ends = render_query(
        r#"from events | where service endswith "v1_0%!""#,
        Target::PostgreSQL,
    )
    .unwrap();
    assert!(
        ends.sql
            .contains(r#"starts_with(reverse(q."service"), reverse($1))"#),
        "PostgreSQL endswith must use starts_with(reverse(...), reverse(...)): {}",
        ends.sql
    );
    assert!(
        !ends.sql.contains("LIKE"),
        "PostgreSQL endswith must not emit LIKE: {}",
        ends.sql
    );
}

#[test]
fn postgres_two_arg_round_casts_arguments_and_result() {
    let pg_two_arg = render_query(
        "from events | project round(duration_ms, 1)",
        Target::PostgreSQL,
    )
    .unwrap();
    assert!(
        pg_two_arg.sql.contains(
            r#"CAST(ROUND(CAST(q."duration_ms" AS NUMERIC), CAST($1 AS INTEGER)) AS DOUBLE PRECISION)"#
        ),
        "PostgreSQL 2-arg round must cast to NUMERIC/INTEGER and back to DOUBLE PRECISION: {}",
        pg_two_arg.sql
    );

    let pg_one_arg = render_query(
        "from events | project round(duration_ms)",
        Target::PostgreSQL,
    )
    .unwrap();
    assert!(
        pg_one_arg.sql.contains(r#"ROUND(q."duration_ms")"#),
        "PostgreSQL 1-arg round must remain uncast ROUND(): {}",
        pg_one_arg.sql
    );
    assert!(
        !pg_one_arg.sql.contains("NUMERIC"),
        "PostgreSQL 1-arg round must not cast to NUMERIC: {}",
        pg_one_arg.sql
    );

    for target in [Target::DuckDB, Target::ClickHouse] {
        let plan = render_query("from events | project round(duration_ms, 1)", target).unwrap();
        assert!(
            plan.sql.contains("ROUND(") && !plan.sql.contains("NUMERIC"),
            "{target:?} 2-arg round must remain uncast: {}",
            plan.sql
        );
    }
}

// ── Policy-aware compatibility compile path (MASS-1001) ────────────────────

fn policy_query(
    input: &str,
    policy: QueryPolicy,
    parameters: &serde_json::Value,
    scope: &serde_json::Value,
) -> Result<String, lql::LqlError> {
    compile_with_policy(
        input,
        Target::DuckDB,
        parameters,
        scope,
        Schema::default_for(Target::DuckDB),
        policy,
    )
}

#[test]
fn policy_compile_matches_legacy_wrapper_under_default_policy() {
    let input = r#"from events | where level = "error" | summarize count() by service | limit 3"#;
    let legacy = compile_to_duckdb(input).unwrap();
    let aware = policy_query(
        input,
        QueryPolicy::default(),
        &serde_json::Value::Null,
        &serde_json::Value::Null,
    )
    .unwrap();
    assert_eq!(legacy, aware);
}

#[test]
fn policy_compile_rejects_sensitive_fields() {
    let policy = QueryPolicy {
        sensitive_fields: vec!["message".to_string()],
        ..QueryPolicy::default()
    };
    let error = policy_query(
        r#"from events | project message"#,
        policy,
        &serde_json::Value::Null,
        &serde_json::Value::Null,
    )
    .unwrap_err();
    assert!(error.to_string().contains("sensitive"), "{error}");

    // The legacy wrapper keeps its permissive default-policy behavior.
    assert!(compile_to_duckdb(r#"from events | project message"#).is_ok());
}

#[test]
fn policy_compile_rejects_fields_outside_allowlist() {
    let policy = QueryPolicy {
        allowed_fields: vec!["service".to_string()],
        ..QueryPolicy::default()
    };
    let error = policy_query(
        "from events | project duration_ms",
        policy,
        &serde_json::Value::Null,
        &serde_json::Value::Null,
    )
    .unwrap_err();
    assert!(
        error.to_string().contains("not allowed by policy"),
        "{error}"
    );
}

#[test]
fn policy_allows_derived_summarize_outputs_but_not_unallowed_sources() {
    let policy = QueryPolicy {
        allowed_fields: vec!["duration_ms".to_string()],
        ..QueryPolicy::default()
    };
    let sql = policy_query(
        "from events | summarize total = sum(duration_ms) | where total > 1 | project total",
        policy.clone(),
        &serde_json::Value::Null,
        &serde_json::Value::Null,
    )
    .unwrap();
    assert!(sql.contains("\"total\""));

    let error = policy_query(
        "from events | where service = \"api\" | summarize total = sum(duration_ms)",
        policy,
        &serde_json::Value::Null,
        &serde_json::Value::Null,
    )
    .unwrap_err();
    assert!(
        error.to_string().contains("not allowed by policy"),
        "{error}"
    );
}

#[test]
fn custom_source_synthetic_columns_obey_field_policies() {
    let mut schema = Schema::default_for(Target::DuckDB);
    schema.source = "audit".to_string();
    schema.table = "audit".to_string();
    let compile = |query: &str, policy| {
        compile_with_policy(
            query,
            Target::DuckDB,
            &serde_json::Value::Null,
            &serde_json::Value::Null,
            schema.clone(),
            policy,
        )
    };
    let allowlisted = QueryPolicy {
        allowed_sources: vec!["audit".to_string()],
        allowed_fields: vec!["service".to_string()],
        ..QueryPolicy::default()
    };

    for field in ["ts", "raw"] {
        let error = compile(
            &format!("from audit | project {field}"),
            allowlisted.clone(),
        )
        .unwrap_err();
        assert!(
            error.to_string().contains("not allowed by policy"),
            "{field}: {error}"
        );
    }

    let sensitive = QueryPolicy {
        allowed_sources: vec!["audit".to_string()],
        sensitive_fields: vec!["raw".to_string()],
        ..QueryPolicy::default()
    };
    let error = compile("from audit | project raw", sensitive).unwrap_err();
    assert!(error.to_string().contains("sensitive"), "{error}");
}

#[test]
fn custom_source_names_do_not_collide_with_derived_provenance() {
    let mut schema = Schema::default_for(Target::DuckDB);
    schema.source = "aggregate".to_string();
    schema.table = "aggregate".to_string();
    let aggregate_policy = QueryPolicy {
        allowed_sources: vec!["aggregate".to_string()],
        allowed_fields: vec!["duration_ms".to_string()],
        ..QueryPolicy::default()
    };
    let aggregate_sql = compile_with_policy(
        "from aggregate | summarize total = sum(duration_ms) | where total > 1 | project total",
        Target::DuckDB,
        &serde_json::Value::Null,
        &serde_json::Value::Null,
        schema,
        aggregate_policy,
    )
    .unwrap();
    assert!(aggregate_sql.contains("\"total\""));

    let mut schema = Schema::default_for(Target::DuckDB);
    schema.source = "group".to_string();
    schema.table = "group".to_string();
    let group_policy = QueryPolicy {
        allowed_sources: vec!["group".to_string()],
        allowed_fields: vec!["service".to_string()],
        ..QueryPolicy::default()
    };
    let group_sql = compile_with_policy(
        "from group | extend grouped_service = service | summarize count() by grouped_service | where grouped_service = \"api\" | project grouped_service",
        Target::DuckDB,
        &serde_json::Value::Null,
        &serde_json::Value::Null,
        schema,
        group_policy,
    )
    .unwrap();
    assert!(group_sql.contains("\"grouped_service\""));
}

#[test]
fn policy_compile_enforces_allowed_sources() {
    let policy = QueryPolicy {
        allowed_sources: vec!["traces".to_string()],
        ..QueryPolicy::default()
    };
    let error = policy_query(
        "from events | limit 1",
        policy,
        &serde_json::Value::Null,
        &serde_json::Value::Null,
    )
    .unwrap_err();
    assert!(
        error.to_string().contains("not declared or allowed"),
        "{error}"
    );
}

#[test]
fn policy_compile_enforces_max_result_rows() {
    let policy = QueryPolicy {
        max_result_rows: Some(5),
        ..QueryPolicy::default()
    };
    let sql = policy_query(
        "from events | limit 100",
        policy,
        &serde_json::Value::Null,
        &serde_json::Value::Null,
    )
    .unwrap();
    assert!(sql.contains("LIMIT 5"), "{sql}");
}

#[test]
fn policy_compile_enforces_max_parameters() {
    let policy = QueryPolicy {
        max_parameters: Some(1),
        ..QueryPolicy::default()
    };
    let parameters = serde_json::json!({
        "a": { "type": "int", "value": 1 },
        "b": { "type": "int", "value": 2 }
    });
    let error =
        policy_query("from events", policy, &parameters, &serde_json::Value::Null).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("parameter count exceeds policy limit"),
        "{error}"
    );
}

#[test]
fn policy_compile_applies_scope_filter() {
    let scope = serde_json::json!({ "collector": "edge", "environment": "prod" });
    let sql = policy_query(
        "from events | limit 10",
        QueryPolicy::default(),
        &serde_json::Value::Null,
        &scope,
    )
    .unwrap();
    assert!(sql.contains("collector"), "{sql}");
    assert!(sql.contains("'edge'"), "{sql}");
    assert!(sql.contains("environment"), "{sql}");
    assert!(sql.contains("'prod'"), "{sql}");
}

#[test]
fn compatibility_wrapper_still_enforces_default_source_policy() {
    assert!(compile_to_duckdb("from incidents | limit 1").is_err());
}

// ── Scope filter placement (MASS-1000 / issue #62) ──────────────────────────

#[test]
fn scope_filter_is_applied_before_column_replacing_transforms() {
    // The scope predicate references the base-table columns `collector` and
    // `environment`. `summarize` replaces the column set, so a scope `where`
    // appended at the end of the pipeline fails analysis with
    // "unknown field 'collector'". The filter belongs immediately after
    // `from`, before any transform, so it filters at scan time.
    let scope = serde_json::json!({ "collector": "edge", "environment": "prod" });

    let plan = render_query_with_context(
        r#"from events | summarize count() by service"#,
        Target::DuckDB,
        &serde_json::Value::Null,
        &scope,
    )
    .expect("scoped query with a column-replacing transform must compile");

    assert!(plan.sql.contains("WHERE"), "{sql}", sql = plan.sql);
    assert!(plan.sql.contains("collector"), "{sql}", sql = plan.sql);
    assert!(plan.sql.contains("environment"), "{sql}", sql = plan.sql);

    // The scope filter must run before aggregation, not after it.
    let where_pos = plan.sql.find("WHERE").expect("WHERE clause");
    let group_pos = plan.sql.find("GROUP BY").expect("GROUP BY clause");
    assert!(
        where_pos < group_pos,
        "scope filter must precede aggregation: {sql}",
        sql = plan.sql
    );

    // The trusted scope values are bound into the plan.
    let values: Vec<_> = plan
        .parameters
        .iter()
        .filter_map(|p| p.value.as_str())
        .collect();
    assert!(values.contains(&"edge"), "{values:?}");
    assert!(values.contains(&"prod"), "{values:?}");
}

// --- LQL-SEC-001: SQL injection regressions for the inlining wrappers -------

#[test]
fn single_quote_is_escaped_for_all_targets() {
    let source = r#"from events | where message = "it's""#;
    // Standard SQL dialects double the quote.
    assert!(compile_to_duckdb(source).unwrap().contains(r#"'it''s'"#));
    assert!(compile_to_postgres(source).unwrap().contains(r#"'it''s'"#));
    // ClickHouse uses backslash escaping inside string literals.
    assert!(compile_to_clickhouse(source)
        .unwrap()
        .contains(r#"'it\'s'"#));
}

#[test]
fn clickhouse_escapes_backslash_and_quote_breakout() {
    // A value ending in a single backslash must not escape the closing quote.
    let trailing = compile_to_clickhouse(r#"from events | where message = "\\""#).unwrap();
    assert!(trailing.contains(r#"'\\'"#), "{trailing}");

    // A backslash immediately before a quote is the classic ClickHouse
    // breakout; both characters must be escaped.
    let breakout = compile_to_clickhouse(r#"from events | where message = "\'""#).unwrap();
    assert!(breakout.contains(r#"'\\\''"#), "{breakout}");
}

#[test]
fn backslash_is_preserved_for_standard_sql_targets() {
    // Backslash is not an escape character in DuckDB/PostgreSQL string
    // literals; only the quote is doubled.
    let source = r#"from events | where message = "\'""#;
    assert!(compile_to_duckdb(source).unwrap().contains(r#"'\'''"#));
    assert!(compile_to_postgres(source).unwrap().contains(r#"'\'''"#));
}

#[test]
fn inlined_question_mark_is_not_resubstituted() {
    // The inlined `?` must not be consumed by the substitution of the second
    // parameter (the legacy sequential replacen corrupted it to ''SENTINEL'').
    let source = r#"from events | where message = "?" and service = "SENTINEL""#;
    for (sql, expected, sentinel) in [
        (
            compile_to_duckdb(source).unwrap(),
            r#"q."message" = '?'"#,
            r#"q."service" = 'SENTINEL'"#,
        ),
        (
            compile_to_clickhouse(source).unwrap(),
            "q.`message` = '?'",
            "q.`service` = 'SENTINEL'",
        ),
        (
            compile_to_postgres(source).unwrap(),
            r#"q."message" = '?'"#,
            r#"q."service" = 'SENTINEL'"#,
        ),
    ] {
        assert!(sql.contains(expected), "{sql}");
        assert!(sql.contains(sentinel), "{sql}");
    }
}

#[test]
fn inlined_numbered_placeholder_is_not_resubstituted() {
    // An inlined value containing `$2` must not be re-scanned when the `$2`
    // bind marker of a later parameter is substituted.
    let source = r#"from events | where message = "$2" and service = "SENTINEL""#;
    let expected = r#"q."message" = '$2'"#;
    let sentinel = r#"q."service" = 'SENTINEL'"#;
    let pg = compile_to_postgres(source).unwrap();
    assert!(pg.contains(expected), "{pg}");
    assert!(pg.contains(sentinel), "{pg}");

    let source = r#"from events | where message = "$1" and service = "SENTINEL""#;
    let expected = r#"q."message" = '$1'"#;
    let pg = compile_to_postgres(source).unwrap();
    assert!(pg.contains(expected), "{pg}");
    assert!(pg.contains(r#"q."service" = 'SENTINEL'"#), "{pg}");
}

#[test]
fn newline_payload_is_escaped_or_preserved_per_dialect() {
    let source = r#"from events | where message = "line1\nline2""#;
    // ClickHouse escapes the control character as `\n`.
    assert!(compile_to_clickhouse(source)
        .unwrap()
        .contains(r#"'line1\nline2'"#));
    // Standard SQL keeps the (harmless, still quoted) literal newline.
    assert!(compile_to_duckdb(source)
        .unwrap()
        .contains("q.\"message\" = 'line1\nline2'"));
    assert!(compile_to_postgres(source)
        .unwrap()
        .contains("q.\"message\" = 'line1\nline2'"));
}

#[test]
fn deeply_nested_input_returns_diagnostic_instead_of_crashing() {
    let input = format!(
        "from events | where {}1{}",
        "(".repeat(10_000),
        ")".repeat(10_000)
    );

    // The public parse API must return an error, not abort the process.
    assert!(parse(&input).is_err());

    // Structured diagnostics carry a dedicated, actionable code.
    let bundle = lql::parse_diagnostics(&input).unwrap_err();
    assert_eq!(bundle.diagnostics.len(), 1);
    assert_eq!(bundle.diagnostics[0].code, "LQL004");
    assert!(bundle.diagnostics[0].message.contains("nesting depth"));

    // The nesting budget is configurable through the public API.
    let shallow = "from events | where (((((1)))))";
    assert!(lql::parse_with_max_depth(shallow, 3).is_err());
    assert!(lql::parse_with_max_depth(shallow, 10).is_ok());
}

fn find_scan_node(node: &lql::RelationNode) -> &lql::RelationNode {
    match node {
        lql::RelationNode::Scan { .. } => node,
        lql::RelationNode::Filter { input, .. }
        | lql::RelationNode::Extend { input, .. }
        | lql::RelationNode::Project { input, .. }
        | lql::RelationNode::ProjectAway { input, .. }
        | lql::RelationNode::ProjectRename { input, .. }
        | lql::RelationNode::Aggregate { input, .. }
        | lql::RelationNode::Distinct { input, .. }
        | lql::RelationNode::Sort { input, .. }
        | lql::RelationNode::Limit { input, .. }
        | lql::RelationNode::Offset { input, .. }
        | lql::RelationNode::TimeSeries { input, .. }
        | lql::RelationNode::Let { input, .. } => find_scan_node(input),
    }
}

#[test]
fn scan_prunes_unreferenced_raw_fields_for_narrowing_queries() {
    let query = r#"from events | where deployment.environment = "prod" | project event_id"#;
    for target in [Target::DuckDB, Target::ClickHouse, Target::PostgreSQL] {
        let options = match target {
            Target::DuckDB => lql::AnalysisOptions::duckdb(),
            Target::ClickHouse => lql::AnalysisOptions::clickhouse(),
            Target::PostgreSQL => lql::AnalysisOptions::postgres(),
        };
        let typed = lql::analyze_source(query, &options).expect("analyze");
        let optimized = lql::optimize(&typed);
        let lql::RelationNode::Scan {
            columns,
            physical_columns,
            ..
        } = find_scan_node(&optimized.root)
        else {
            unreachable!()
        };
        let mut names: Vec<&str> = columns.iter().map(|c| c.name.as_str()).collect();
        names.sort();
        assert_eq!(names, vec!["deployment.environment", "event_id"]);
        let mut phys_names: Vec<&str> = physical_columns
            .iter()
            .map(|p| p.logical.as_str())
            .collect();
        phys_names.sort();
        assert_eq!(phys_names, vec!["deployment.environment", "event_id"]);

        let plan = render_query(query, target).expect("render");
        assert!(plan.sql.contains("deployment.environment"), "{}", plan.sql);
        assert!(plan.sql.contains("event_id"), "{}", plan.sql);
        assert!(!plan.sql.contains("delivery_attempts"), "{}", plan.sql);
        assert!(!plan.sql.contains("error.retriable"), "{}", plan.sql);
        assert!(!plan.sql.contains("checkpoints"), "{}", plan.sql);
    }
}

#[test]
fn scan_retains_all_columns_for_wildcard_and_non_narrowing_queries() {
    let full_count = Schema::default_for(Target::DuckDB).columns.len();
    for query in [
        r#"from events | where deployment.environment = "prod""#,
        r#"from events | where deployment.environment = "prod" | limit 10"#,
        r#"from events | project *"#,
        r#"from events | distinct *"#,
        r#"from events | extend extra = delivery_attempts + 1"#,
    ] {
        let typed = lql::analyze_source(query, &lql::AnalysisOptions::duckdb()).expect("analyze");
        let optimized = lql::optimize(&typed);
        let lql::RelationNode::Scan { columns, .. } = find_scan_node(&optimized.root) else {
            unreachable!()
        };
        assert!(
            columns.len() >= full_count,
            "query {query} should retain all schema columns, got {}",
            columns.len()
        );
    }
}

fn loza_schema_with_private_fields(target: Target, private_fields: &[&str]) -> Schema {
    let mut document: serde_json::Value =
        serde_json::from_str(include_str!("../schemas/loza-v1.json")).expect("bundled schema");
    let fields = document["sources"]["events"]["fields"]
        .as_array_mut()
        .expect("events fields");
    for field in fields {
        if let Some(name) = field.get("name").and_then(serde_json::Value::as_str) {
            if private_fields.contains(&name) {
                field["sensitivity"] = serde_json::json!("private");
            }
        }
    }
    let mut schema = Schema::from_document(&document, "events").expect("valid schema");
    if matches!(target, Target::ClickHouse | Target::PostgreSQL) {
        schema.table = "loza_events".to_string();
    }
    schema
}

#[test]
fn unprojected_queries_prune_sensitive_and_raw_columns_across_all_targets() {
    for target in Target::ALL {
        let policy = QueryPolicy {
            sensitive_fields: vec!["message".to_string(), "user.email".to_string()],
            ..QueryPolicy::default()
        };
        let plan = lql::render_query_with_options(
            "from events | limit 5",
            target,
            &serde_json::Value::Null,
            &serde_json::Value::Null,
            Schema::default_for(target),
            policy,
        )
        .expect("unprojected query under sensitive policy should compile");

        let output_names: Vec<&str> = plan.output_schema.iter().map(|c| c.name.as_str()).collect();
        assert!(
            !output_names.contains(&"message"),
            "{target:?}: {output_names:?}"
        );
        assert!(
            !output_names.contains(&"user"),
            "{target:?}: {output_names:?}"
        );
        assert!(
            !output_names.contains(&"user.email"),
            "{target:?}: {output_names:?}"
        );
        assert!(
            !output_names.contains(&"raw"),
            "{target:?}: {output_names:?}"
        );
        assert!(
            output_names.contains(&"service"),
            "{target:?}: {output_names:?}"
        );
        assert!(
            output_names.contains(&"user.id"),
            "{target:?}: {output_names:?}"
        );

        let quote = |name: &str| match target {
            Target::ClickHouse => format!("`{name}`"),
            Target::DuckDB | Target::PostgreSQL => format!("\"{name}\""),
        };
        assert!(
            !plan.sql.contains(&format!("AS {}", quote("message"))),
            "{target:?}: {}",
            plan.sql
        );
        assert!(
            !plan.sql.contains(&format!("AS {}", quote("user"))),
            "{target:?}: {}",
            plan.sql
        );
        assert!(
            !plan.sql.contains(&format!("AS {}", quote("user.email"))),
            "{target:?}: {}",
            plan.sql
        );
        assert!(
            !plan.sql.contains(&format!("AS {}", quote("raw"))),
            "{target:?}: {}",
            plan.sql
        );
        assert!(
            !plan.sql.contains(&format!(
                "SELECT * FROM {}",
                quote(
                    if matches!(target, Target::ClickHouse | Target::PostgreSQL) {
                        "loza_events"
                    } else {
                        "events"
                    }
                )
            )),
            "{target:?}: {}",
            plan.sql
        );

        // Same behavior when sensitivity comes from the schema instead of QueryPolicy.
        let schema_plan = lql::render_query_with_options(
            "from events | limit 5",
            target,
            &serde_json::Value::Null,
            &serde_json::Value::Null,
            loza_schema_with_private_fields(target, &["message", "user.email"]),
            QueryPolicy::default(),
        )
        .expect("unprojected query under sensitive schema should compile");
        let schema_names: Vec<&str> = schema_plan
            .output_schema
            .iter()
            .map(|c| c.name.as_str())
            .collect();
        assert_eq!(schema_names, output_names, "{target:?}");
        assert_eq!(schema_plan.sql, plan.sql, "{target:?}");
    }
}

#[test]
fn unprojected_queries_with_allowed_fields_render_explicit_select_across_all_targets() {
    for target in Target::ALL {
        let policy = QueryPolicy {
            allowed_fields: vec!["level".to_string()],
            ..QueryPolicy::default()
        };
        let plan = lql::render_query_with_options(
            "from events | limit 5",
            target,
            &serde_json::Value::Null,
            &serde_json::Value::Null,
            Schema::default_for(target),
            policy,
        )
        .expect("allowlisted unprojected query should compile");

        let output_names: Vec<&str> = plan.output_schema.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(output_names, vec!["level"], "{target:?}");

        let expected_scan = match target {
            Target::DuckDB => r#"SELECT "events"."level" AS "level" FROM "events""#,
            Target::PostgreSQL => r#"SELECT "loza_events"."level" AS "level" FROM "loza_events""#,
            Target::ClickHouse => "SELECT `loza_events`.`level` AS `level` FROM `loza_events`",
        };
        assert!(
            plan.sql.contains(expected_scan),
            "{target:?}: expected {expected_scan} in {}",
            plan.sql
        );
        assert!(
            !plan.sql.contains("SELECT * FROM \"events\"")
                && !plan.sql.contains("SELECT * FROM \"loza_events\"")
                && !plan.sql.contains("SELECT * FROM `loza_events`"),
            "{target:?}: must not fall back to SELECT * on base table: {}",
            plan.sql
        );
    }
}

#[test]
fn scan_pruning_tracks_extend_summarize_distinct_and_timeseries() {
    // Extend + Project
    let typed = lql::analyze_source(
        "from events | extend attempts_plus = delivery_attempts + 1 | project event_id, attempts_plus",
        &lql::AnalysisOptions::duckdb(),
    )
    .expect("analyze extend+project");
    let optimized = lql::optimize(&typed);
    let lql::RelationNode::Scan { columns, .. } = find_scan_node(&optimized.root) else {
        unreachable!()
    };
    let mut names: Vec<&str> = columns.iter().map(|c| c.name.as_str()).collect();
    names.sort();
    assert_eq!(names, vec!["delivery_attempts", "event_id"]);

    // Unused extend is not scanned
    let typed = lql::analyze_source(
        "from events | extend unused = message | project event_id",
        &lql::AnalysisOptions::duckdb(),
    )
    .expect("analyze unused extend");
    let optimized = lql::optimize(&typed);
    let lql::RelationNode::Scan { columns, .. } = find_scan_node(&optimized.root) else {
        unreachable!()
    };
    assert_eq!(
        columns.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(),
        vec!["event_id"]
    );

    // Summarize
    let typed = lql::analyze_source(
        "from events | summarize avg(delivery_attempts) by deployment.environment",
        &lql::AnalysisOptions::clickhouse(),
    )
    .expect("analyze summarize");
    let optimized = lql::optimize(&typed);
    let lql::RelationNode::Scan { columns, .. } = find_scan_node(&optimized.root) else {
        unreachable!()
    };
    let mut names: Vec<&str> = columns.iter().map(|c| c.name.as_str()).collect();
    names.sort();
    assert_eq!(names, vec!["delivery_attempts", "deployment.environment"]);

    // TimeSeries only needs timestamp
    let typed = lql::analyze_source(
        "from events | timeseries 5m",
        &lql::AnalysisOptions::postgres(),
    )
    .expect("analyze timeseries");
    let optimized = lql::optimize(&typed);
    let lql::RelationNode::Scan { columns, .. } = find_scan_node(&optimized.root) else {
        unreachable!()
    };
    assert_eq!(
        columns.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(),
        vec!["timestamp"]
    );
}

#[test]
fn raw_nested_typed_and_null_queries_compile_across_all_targets() {
    // 1. Nested string raw field
    let q_nested = r#"from events | where deployment.environment = "prod" | project event_id"#;
    assert!(compile_to_duckdb(q_nested).unwrap().contains(
        "CASE WHEN json_valid(\"events\".\"raw\") THEN json_extract_string(\"events\".\"raw\", '$.deployment.environment') END AS \"deployment.environment\""
    ));
    assert!(compile_to_clickhouse(q_nested)
        .unwrap()
        .contains("JSONExtract(`loza_events`.`raw`, 'deployment', 'environment', 'Nullable(String)') AS `deployment.environment`"));
    assert!(compile_to_postgres(q_nested).unwrap().contains(
        "(\"loza_events\".\"raw\"::jsonb -> 'deployment' ->> 'environment') AS \"deployment.environment\""
    ));

    // 2. Numeric raw field
    let q_int = "from events | where delivery_attempts > 1 | project event_id";
    assert!(compile_to_duckdb(q_int)
        .unwrap()
        .contains("CASE WHEN json_valid(\"events\".\"raw\") THEN TRY_CAST(json_extract_string(\"events\".\"raw\", '$.delivery_attempts') AS BIGINT) END AS \"delivery_attempts\""));
    assert!(compile_to_clickhouse(q_int).unwrap().contains(
        "JSONExtract(`loza_events`.`raw`, 'delivery_attempts', 'Nullable(Int64)') AS `delivery_attempts`"
    ));
    assert!(compile_to_postgres(q_int)
        .unwrap()
        .contains("CASE WHEN jsonb_typeof(\"loza_events\".\"raw\"::jsonb -> 'delivery_attempts') = 'number' AND (\"loza_events\".\"raw\"::jsonb ->> 'delivery_attempts') ~ '^-?[0-9]+$' THEN (\"loza_events\".\"raw\"::jsonb ->> 'delivery_attempts')::bigint END AS \"delivery_attempts\""));

    // 3. Boolean nested raw field
    let q_bool = "from events | where error.retriable = true | project event_id";
    assert!(compile_to_duckdb(q_bool)
        .unwrap()
        .contains("CASE WHEN json_valid(\"events\".\"raw\") THEN TRY_CAST(json_extract_string(\"events\".\"raw\", '$.error.retriable') AS BOOLEAN) END AS \"error.retriable\""));
    assert!(compile_to_clickhouse(q_bool).unwrap().contains(
        "JSONExtract(`loza_events`.`raw`, 'error', 'retriable', 'Nullable(Bool)') AS `error.retriable`"
    ));
    assert!(compile_to_postgres(q_bool)
        .unwrap()
        .contains("CASE WHEN jsonb_typeof(\"loza_events\".\"raw\"::jsonb -> 'error' -> 'retriable') = 'boolean' THEN (\"loza_events\".\"raw\"::jsonb -> 'error' ->> 'retriable')::boolean END AS \"error.retriable\""));

    // 4. Null check on ClickHouse uses Nullable(String) extraction + IS NULL
    let q_null = "from events | where environment = null | project event_id";
    let ch_null = compile_to_clickhouse(q_null).unwrap();
    assert!(
        ch_null.contains(
            "JSONExtract(`loza_events`.`raw`, 'environment', 'Nullable(String)') AS `environment`"
        ),
        "{ch_null}"
    );
    assert!(ch_null.contains("IS NULL"), "{ch_null}");
}

#[test]
fn scoped_queries_with_restrictive_allowlist_filter_before_pruning_across_all_targets() {
    for target in Target::ALL {
        let policy = QueryPolicy {
            allowed_fields: vec!["service".to_string(), "duration_ms".to_string()],
            ..QueryPolicy::default()
        };
        let scope = serde_json::json!({
            "collector": "collector-a",
            "environment": "prod"
        });
        let plan = lql::render_query_with_options(
            "from events | limit 5",
            target,
            &serde_json::Value::Null,
            &scope,
            Schema::default_for(target),
            policy.clone(),
        )
        .expect("scoped query with restrictive allowlist should compile");

        let output_names: Vec<&str> = plan.output_schema.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(
            output_names,
            vec!["duration_ms", "service", "service.name", "service.version"],
            "{target:?}"
        );
        assert!(plan.sql.contains("WHERE"), "{target:?}: {}", plan.sql);
        assert!(
            plan.parameters
                .iter()
                .any(|p| p.value == serde_json::json!("collector-a")),
            "{target:?}: {:?}",
            plan.parameters
        );
        assert!(
            plan.parameters
                .iter()
                .any(|p| p.value == serde_json::json!("prod")),
            "{target:?}: {:?}",
            plan.parameters
        );

        let quote = |name: &str| match target {
            Target::ClickHouse => format!("`{name}`"),
            Target::DuckDB | Target::PostgreSQL => format!("\"{name}\""),
        };
        assert!(
            plan.sql.contains(&format!(
                "SELECT q.{} AS {}, q.{} AS {}, q.{} AS {}, q.{} AS {} FROM",
                quote("duration_ms"),
                quote("duration_ms"),
                quote("service"),
                quote("service"),
                quote("service.name"),
                quote("service.name"),
                quote("service.version"),
                quote("service.version"),
            )),
            "{target:?}: outer projection should prune scope columns: {}",
            plan.sql
        );

        // User-authored references to non-allowlisted scope columns are still rejected.
        let err = lql::render_query_with_options(
            "from events | project collector",
            target,
            &serde_json::Value::Null,
            &scope,
            Schema::default_for(target),
            policy,
        )
        .expect_err("explicit reference to non-allowlisted scope column must fail");
        assert_eq!(err.diagnostics[0].code, "LQL121", "{target:?}: {err}");
    }
}

#[test]
fn dcountif_is_rejected_with_diagnostic_and_exact_span() {
    let query = r#"from events | summarize dcountif(service, level = "error") by environment"#;
    let expected_start = query.find("dcountif").unwrap();
    let expected_end = expected_start + "dcountif".len();

    for target in Target::ALL {
        let bundle = render_query(query, target).unwrap_err();
        assert_eq!(bundle.diagnostics.len(), 1, "target={target:?}");
        let diag = &bundle.diagnostics[0];
        assert_eq!(diag.code, "LQL101", "target={target:?}: {diag:?}");
        assert!(
            diag.message.contains("dcountif"),
            "target={target:?}: {}",
            diag.message
        );
        let span = diag.primary_span.expect("expected exact source span");
        assert_eq!(span.start, expected_start, "target={target:?}: {span:?}");
        assert!(
            span.end >= expected_end,
            "target={target:?}: span {span:?} should cover dcountif"
        );
    }
}

#[test]
fn conditional_aggregates_countif_and_sumif_render_across_targets() {
    let query = r#"from events | summarize errors = countif(level = "error"), err_ms = sumif(duration_ms, level = "error") by service"#;

    let duck = render_query(query, Target::DuckDB).unwrap();
    assert!(
        duck.sql
            .contains(r#"COUNT(*) FILTER (WHERE (q."level" = ?)) AS "errors""#),
        "{}",
        duck.sql
    );
    assert!(
        duck.sql
            .contains(r#"SUM(q."duration_ms") FILTER (WHERE (q."level" = ?)) AS "err_ms""#),
        "{}",
        duck.sql
    );
    assert_eq!(duck.parameters.len(), 2);
    assert_eq!(duck.parameters[0].value, serde_json::json!("error"));
    assert_eq!(duck.parameters[1].value, serde_json::json!("error"));

    let ch = render_query(query, Target::ClickHouse).unwrap();
    assert!(
        ch.sql
            .contains("countIf((q.`level` = {p0:String})) AS `errors`"),
        "{}",
        ch.sql
    );
    assert!(
        ch.sql
            .contains("sumIf(q.`duration_ms`, (q.`level` = {p1:String})) AS `err_ms`"),
        "{}",
        ch.sql
    );
    assert_eq!(ch.parameters.len(), 2);

    let pg = render_query(query, Target::PostgreSQL).unwrap();
    assert!(
        pg.sql
            .contains(r#"COUNT(*) FILTER (WHERE (q."level" = $1)) AS "errors""#),
        "{}",
        pg.sql
    );
    assert!(
        pg.sql
            .contains(r#"SUM(q."duration_ms") FILTER (WHERE (q."level" = $2)) AS "err_ms""#),
        "{}",
        pg.sql
    );
    assert_eq!(pg.parameters.len(), 2);

    // Output schema types and nullability
    let errors_col = duck
        .output_schema
        .iter()
        .find(|c| c.name == "errors")
        .unwrap();
    assert_eq!(errors_col.field_type, ValueType::Int);
    assert!(!errors_col.nullable);

    let err_ms_col = duck
        .output_schema
        .iter()
        .find(|c| c.name == "err_ms")
        .unwrap();
    assert_eq!(err_ms_col.field_type, ValueType::Int);
    assert!(err_ms_col.nullable);

    // Type errors: non-bool predicate and non-numeric value
    assert!(render_query("from events | summarize countif(service)", Target::DuckDB).is_err());
    assert!(render_query(
        r#"from events | summarize sumif(service, level = "error")"#,
        Target::DuckDB
    )
    .is_err());
}

#[test]
fn arg_min_and_arg_max_render_across_targets_and_preserve_value_type() {
    let query = "from events | summarize fastest = arg_min(event_id, duration_ms), slowest = arg_max(event_id, duration_ms) by service";

    let duck = render_query(query, Target::DuckDB).unwrap();
    assert!(
        duck.sql
            .contains(r#"arg_min(q."event_id", q."duration_ms") AS "fastest""#),
        "{}",
        duck.sql
    );
    assert!(
        duck.sql
            .contains(r#"arg_max(q."event_id", q."duration_ms") AS "slowest""#),
        "{}",
        duck.sql
    );

    let ch = render_query(query, Target::ClickHouse).unwrap();
    assert!(
        ch.sql
            .contains("argMin(q.`event_id`, q.`duration_ms`) AS `fastest`"),
        "{}",
        ch.sql
    );
    assert!(
        ch.sql
            .contains("argMax(q.`event_id`, q.`duration_ms`) AS `slowest`"),
        "{}",
        ch.sql
    );

    let pg = render_query(query, Target::PostgreSQL).unwrap();
    assert!(
        pg.sql.contains(
            r#"(array_agg(q."event_id" ORDER BY q."duration_ms" ASC NULLS LAST) FILTER (WHERE q."duration_ms" IS NOT NULL))[1] AS "fastest""#
        ),
        "{}",
        pg.sql
    );
    assert!(
        pg.sql.contains(
            r#"(array_agg(q."event_id" ORDER BY q."duration_ms" DESC NULLS LAST) FILTER (WHERE q."duration_ms" IS NOT NULL))[1] AS "slowest""#
        ),
        "{}",
        pg.sql
    );

    for col_name in ["fastest", "slowest"] {
        let col = duck
            .output_schema
            .iter()
            .find(|c| c.name == col_name)
            .unwrap();
        assert_eq!(col.field_type, ValueType::String);
        assert!(col.nullable);
    }

    // Dynamic ordering key is rejected without explicit cast
    assert!(render_query(
        r#"from events | summarize arg_max(event_id, get(attrs, "latency"))"#,
        Target::DuckDB
    )
    .is_err());
}

#[test]
fn histogram_renders_parameterized_on_duckdb_and_clickhouse_and_rejects_postgres() {
    let one_arg = "from events | summarize buckets = histogram(duration_ms) by service";
    let two_arg = "from events | summarize buckets = histogram(duration_ms, 20) by service";

    let duck1 = render_query(one_arg, Target::DuckDB).unwrap();
    assert!(
        duck1
            .sql
            .contains(r#"histogram(q."duration_ms") AS "buckets""#),
        "{}",
        duck1.sql
    );
    assert!(duck1.parameters.is_empty());

    let duck2 = render_query(two_arg, Target::DuckDB).unwrap();
    assert!(
        duck2.sql.contains(
            r#"histogram(q."duration_ms", equi_width_bins(MIN(q."duration_ms"), MAX(q."duration_ms"), ?)) AS "buckets""#
        ),
        "{}",
        duck2.sql
    );
    assert_eq!(duck2.parameters.len(), 1);
    assert_eq!(duck2.parameters[0].value, serde_json::json!(20));

    let ch1 = render_query(one_arg, Target::ClickHouse).unwrap();
    assert!(
        ch1.sql
            .contains("histogram({p0:Int64})(q.`duration_ms`) AS `buckets`"),
        "{}",
        ch1.sql
    );
    assert_eq!(ch1.parameters.len(), 1);
    assert_eq!(ch1.parameters[0].value, serde_json::json!(10));

    let ch2 = render_query(two_arg, Target::ClickHouse).unwrap();
    assert!(
        ch2.sql
            .contains("histogram({p0:Int64})(q.`duration_ms`) AS `buckets`"),
        "{}",
        ch2.sql
    );
    assert_eq!(ch2.parameters.len(), 1);
    assert_eq!(ch2.parameters[0].value, serde_json::json!(20));

    // PostgreSQL returns structured capability error LQL202
    let pg_err = render_query(two_arg, Target::PostgreSQL).unwrap_err();
    assert_eq!(pg_err.diagnostics[0].code, "LQL202");
    assert!(pg_err.diagnostics[0].message.contains("histogram"));
    assert!(pg_err.diagnostics[0].primary_span.is_some());

    // Invalid bucket count or non-numeric input rejected
    assert!(render_query(
        "from events | summarize histogram(duration_ms, 0)",
        Target::DuckDB
    )
    .is_err());
    assert!(render_query(
        "from events | summarize histogram(service, 10)",
        Target::DuckDB
    )
    .is_err());
}

#[test]
fn null_helpers_is_null_and_is_not_null_render_across_targets() {
    let query = r#"from events | where is_not_null(get(attrs, "region")) | project no_svc = is_null(service)"#;
    for target in Target::ALL {
        let plan = render_query(query, target).unwrap();
        let expected_is_null = match target {
            Target::ClickHouse => "(q.`service` IS NULL)",
            Target::DuckDB | Target::PostgreSQL => r#"(q."service" IS NULL)"#,
        };
        assert!(plan.sql.contains("IS NOT NULL"), "{target:?}: {}", plan.sql);
        assert!(
            plan.sql.contains(expected_is_null),
            "{target:?}: {}",
            plan.sql
        );
        assert_eq!(plan.output_schema[0].field_type, ValueType::Bool);
        assert!(!plan.output_schema[0].nullable);
    }
}

#[test]
fn ambiguous_duplicate_columns_are_rejected_after_project_and_distinct() {
    let options = lql::AnalysisOptions::duckdb();

    let project_err = lql::analyze_source(
        "from events | project service, service | where service = \"api\"",
        &options,
    )
    .expect_err("referencing duplicate projected column must fail");
    assert_eq!(project_err.diagnostics[0].code, "LQL102");
    assert!(
        project_err.diagnostics[0]
            .message
            .contains("ambiguous field 'service'"),
        "{project_err}"
    );

    let distinct_err = lql::analyze_source(
        "from events | distinct service, service | sort service desc",
        &options,
    )
    .expect_err("referencing duplicate distinct column must fail");
    assert_eq!(distinct_err.diagnostics[0].code, "LQL102");
    assert!(
        distinct_err.diagnostics[0]
            .message
            .contains("ambiguous field 'service'"),
        "{distinct_err}"
    );

    let extend_err = lql::analyze_source(
        "from events | project service, service | extend tag = \"x\"",
        &options,
    )
    .expect_err("extend must reject duplicate output columns without wildcard pass-through");
    assert_eq!(extend_err.diagnostics[0].code, "LQL103");
    assert!(
        extend_err.diagnostics[0]
            .message
            .contains("duplicate output column 'service'"),
        "{extend_err}"
    );
}

#[test]
fn utf8_byte_spans_and_unexpected_char_offsets_are_exact() {
    let valid = "from events # café 🚀\n | where message = \"héllo\\n🌍\" | limit 5";
    let spanned = lql::lexer::Lexer::new(valid)
        .tokenize_spanned()
        .expect("valid UTF-8 query should tokenize");
    for token in &spanned {
        assert!(valid.is_char_boundary(token.span.start));
        assert!(valid.is_char_boundary(token.span.end));
    }
    let lit = spanned
        .iter()
        .find(|t| matches!(t.token, lql::lexer::Token::StringLit(_)))
        .expect("string literal token");
    assert_eq!(&valid[lit.span.start..lit.span.end], "\"héllo\\n🌍\"");
    assert_eq!(
        lit.token,
        lql::lexer::Token::StringLit("héllo\n🌍".to_string())
    );

    let invalid = "from events # café\n | where 🚀 = 1";
    let expected_pos = invalid.find('🚀').unwrap();
    let err = lql::lexer::Lexer::new(invalid)
        .tokenize()
        .expect_err("invalid UTF-8 character must error");
    match err {
        lql::LqlError::UnexpectedChar { char, pos } => {
            assert_eq!(char, '🚀');
            assert_eq!(pos, expected_pos);
        }
        other => panic!("expected UnexpectedChar, got {other:?}"),
    }
}

#[test]
fn date_part_renders_across_targets_and_rejects_invalid_parts() {
    let query = r#"from events | project hr = date_part("hour", timestamp)"#;

    let duck = render_query(query, Target::DuckDB).unwrap();
    assert!(
        duck.sql.contains(r#"date_part(?, q."timestamp") AS "hr""#),
        "{}",
        duck.sql
    );
    assert_eq!(duck.parameters.len(), 1);
    assert_eq!(duck.parameters[0].value, serde_json::json!("hour"));
    assert_eq!(duck.output_schema[0].field_type, ValueType::Int);

    let pg = render_query(query, Target::PostgreSQL).unwrap();
    assert!(
        pg.sql
            .contains(r#"CAST(date_part($1, q."timestamp") AS BIGINT) AS "hr""#),
        "{}",
        pg.sql
    );
    assert_eq!(pg.parameters.len(), 1);
    assert_eq!(pg.parameters[0].value, serde_json::json!("hour"));

    let ch = render_query(query, Target::ClickHouse).unwrap();
    assert!(
        ch.sql.contains("toHour(q.`timestamp`) AS `hr`"),
        "{}",
        ch.sql
    );
    assert!(ch.parameters.is_empty());

    // Invalid date_part name or non-timestamp argument rejected
    assert!(render_query(
        r#"from events | project date_part("century", timestamp)"#,
        Target::DuckDB
    )
    .is_err());
    assert!(render_query(
        r#"from events | project date_part("hour", duration_ms)"#,
        Target::DuckDB
    )
    .is_err());
}

#[test]
fn dynamic_get_returns_nullable_dynamic_and_enforces_explicit_casts() {
    let query = r#"from events | project region = get(attrs, "region")"#;

    let duck = render_query(query, Target::DuckDB).unwrap();
    assert!(
        duck.sql
            .contains(r#"json_extract(q."attrs", ?) AS "region""#),
        "{}",
        duck.sql
    );
    assert_eq!(duck.parameters.len(), 1);
    assert_eq!(duck.parameters[0].value, serde_json::json!("region"));
    assert_eq!(duck.output_schema[0].field_type, ValueType::Dynamic);
    assert!(duck.output_schema[0].nullable);

    let ch = render_query(query, Target::ClickHouse).unwrap();
    assert!(
        ch.sql
            .contains("JSONExtractRaw(q.`attrs`, {p0:String}) AS `region`"),
        "{}",
        ch.sql
    );
    assert_eq!(ch.parameters[0].value, serde_json::json!("region"));

    let pg = render_query(query, Target::PostgreSQL).unwrap();
    assert!(
        pg.sql.contains(r#"(q."attrs"::jsonb -> $1) AS "region""#),
        "{}",
        pg.sql
    );
    assert_eq!(pg.parameters[0].value, serde_json::json!("region"));

    // Uncast dynamic values are rejected for numeric, boolean, time, and ordering ops
    let invalid_queries = [
        r#"from events | project get(attrs, "ms") + 1"#,
        r#"from events | where get(attrs, "flag")"#,
        r#"from events | where not get(attrs, "flag")"#,
        r#"from events | summarize countif(get(attrs, "flag"))"#,
        r#"from events | project date_part("hour", get(attrs, "ts"))"#,
        r#"from events | where get(attrs, "ms") > 10"#,
        r#"from events | where get(attrs, "ms") between 1 and 10"#,
    ];
    for bad in invalid_queries {
        assert!(
            render_query(bad, Target::DuckDB).is_err(),
            "expected dynamic cast error for: {bad}"
        );
    }

    // Explicit casts succeed across all targets
    let cast_query = r#"from events | where to_int(get(attrs, "ms")) > 10 and to_string(get(attrs, "region")) = "us-east" | project service"#;
    for target in Target::ALL {
        let plan = render_query(cast_query, target).unwrap();
        assert_eq!(plan.parameters.len(), 4, "target={target:?}");
    }
}

#[test]
fn sort_by_nulls_first_and_nulls_last_render_across_targets() {
    let multi =
        "from events | sort by duration_ms desc nulls last, service asc nulls first | limit 5";
    let single = "from events | sort duration_ms asc nulls first | limit 5";

    for target in Target::ALL {
        let plan = render_query(multi, target).unwrap();
        let expected_multi = match target {
            Target::ClickHouse => {
                "ORDER BY q.`duration_ms` DESC NULLS LAST, q.`service` ASC NULLS FIRST"
            }
            Target::DuckDB | Target::PostgreSQL => {
                r#"ORDER BY q."duration_ms" DESC NULLS LAST, q."service" ASC NULLS FIRST"#
            }
        };
        assert!(
            plan.sql.contains(expected_multi),
            "{target:?}: {}",
            plan.sql
        );
        let plan_single = render_query(single, target).unwrap();
        let expected_single = match target {
            Target::ClickHouse => "ORDER BY q.`duration_ms` ASC NULLS FIRST",
            Target::DuckDB | Target::PostgreSQL => r#"ORDER BY q."duration_ms" ASC NULLS FIRST"#,
        };
        assert!(
            plan_single.sql.contains(expected_single),
            "{target:?}: {}",
            plan_single.sql
        );
    }
}

#[test]
fn deep_pipeline_and_nested_expressions_compile_across_targets() {
    let mut query = String::from("from events");
    for i in 0..60 {
        query.push_str(&format!(
            r#" | where (level = "error" or status_code >= {}) and tolower(service) != "svc_{}""#,
            400 + (i % 100),
            i
        ));
    }
    query.push_str(
        " | extend adjusted = round(abs(duration_ms - 100), 2) | sort adjusted desc | limit 25",
    );

    for target in lql::Target::ALL {
        let plan = lql::render_query(&query, target)
            .unwrap_or_else(|err| panic!("deep pipeline failed for {target:?}: {err}"));
        assert!(plan.sql.contains("ORDER BY"), "{target:?}: {}", plan.sql);
        assert!(plan.sql.contains("LIMIT"), "{target:?}: {}", plan.sql);
        assert!(!plan.parameters.is_empty());
    }
}

#[test]
fn relation_node_json_roundtrip_preserves_columns_array() {
    let options = lql::AnalysisOptions::duckdb();
    let typed = lql::analyze_source(
        "from events | where level = \"error\" | sort duration_ms desc | limit 10",
        &options,
    )
    .expect("analyze pipeline");

    let json = serde_json::to_value(&typed).expect("serialize TypedPipeline");
    let columns = json["root"]["Limit"]["columns"]
        .as_array()
        .expect("RelationNode::Limit.columns should serialize as a JSON array");
    assert_eq!(columns.len(), typed.output_schema.len());

    let roundtrip: lql::TypedPipeline =
        serde_json::from_value(json).expect("deserialize TypedPipeline");
    assert_eq!(roundtrip, typed);
}

#[test]
fn iterative_drop_handles_twenty_thousand_deep_trees_on_two_mib_stack() {
    let handle = std::thread::Builder::new()
        .stack_size(2 * 1024 * 1024)
        .spawn(|| {
            // 1. Deep Expr (binary chain, 25,000 nodes)
            let mut expr = lql::Expr::Literal(lql::ast::Literal::Integer(1));
            for _ in 0..25_000 {
                expr = lql::Expr::BinaryOp {
                    left: Box::new(expr),
                    op: lql::ast::BinOp::Add,
                    right: Box::new(lql::Expr::Literal(lql::ast::Literal::Integer(1))),
                };
            }
            drop(expr);

            // 2. Deep Expr (InList chain, 25,000 nodes)
            let mut in_expr = lql::Expr::Literal(lql::ast::Literal::Integer(1));
            for _ in 0..25_000 {
                in_expr = lql::Expr::InList {
                    expr: Box::new(lql::Expr::Column("x".to_string())),
                    values: vec![in_expr],
                    negated: false,
                };
            }
            drop(in_expr);

            // 3. Deep ExprNodeSpans (25,000 nodes)
            let mut span_tree = lql::ast::ExprNodeSpans::default();
            for i in 0..25_000 {
                span_tree = lql::ast::ExprNodeSpans {
                    span: lql::Span::new(0, i),
                    name: None,
                    alias: None,
                    children: vec![span_tree],
                };
            }
            drop(span_tree);

            // 4. Deep RelationNode (25,000 nodes)
            let mut relation = lql::RelationNode::Scan {
                source: "events".to_string(),
                columns: Vec::new(),
                physical_columns: Vec::new(),
                filtered: false,
            };
            for _ in 0..25_000 {
                relation = lql::RelationNode::Limit {
                    input: Box::new(relation),
                    count: 10,
                    columns: Vec::new(),
                };
            }
            drop(relation);
        })
        .expect("spawn 2 MiB thread");
    handle
        .join()
        .expect("2 MiB thread should drop deep trees cleanly");
}

#[test]
fn adversarial_queries_return_structured_diagnostics_on_two_mib_stack() {
    let handle = std::thread::Builder::new()
        .stack_size(2 * 1024 * 1024)
        .spawn(|| {
            let nested_in = format!(
                "from events | where {}1{}",
                "level in (".repeat(2_500),
                ")".repeat(2_500)
            );
            assert!(nested_in.len() > 17_500);
            let err = lql::render_query(&nested_in, Target::DuckDB).unwrap_err();
            assert_eq!(err.diagnostics[0].code, "LQL004");

            let or_chain = format!(
                "from events | where {}",
                (0..4_000)
                    .map(|_| "level = \"error\"")
                    .collect::<Vec<_>>()
                    .join(" or ")
            );
            assert!(or_chain.len() > 32_000);
            let err = lql::render_query(&or_chain, Target::DuckDB).unwrap_err();
            assert_eq!(err.diagnostics[0].code, "LQL004");

            let pipe_chain = format!("from events{}", " | limit 10".repeat(4_000));
            assert!(pipe_chain.len() > 44_000);
            let err = lql::render_query(&pipe_chain, Target::DuckDB).unwrap_err();
            assert!(!err.diagnostics.is_empty());

            // Verify stdio protocol server rejects all three and stays alive for valid queries.
            let requests = [
                serde_json::json!({
                    "id": 1,
                    "method": "compile",
                    "protocol_version": 1,
                    "language_version": "0.1",
                    "params": { "query": nested_in, "target": "duckdb" }
                }),
                serde_json::json!({
                    "id": 2,
                    "method": "compile",
                    "protocol_version": 1,
                    "language_version": "0.1",
                    "params": { "query": or_chain, "target": "duckdb" }
                }),
                serde_json::json!({
                    "id": 3,
                    "method": "compile",
                    "protocol_version": 1,
                    "language_version": "0.1",
                    "params": { "query": pipe_chain, "target": "duckdb" }
                }),
                serde_json::json!({
                    "id": 4,
                    "method": "compile",
                    "protocol_version": 1,
                    "language_version": "0.1",
                    "params": { "query": "from events | where service = \"checkout\" | limit 5", "target": "duckdb" }
                }),
            ];
            let stdin_payload = requests
                .iter()
                .map(|r| serde_json::to_string(r).unwrap())
                .collect::<Vec<_>>()
                .join("\n")
                + "\n";
            let mut stdout = Vec::new();
            lql::protocol::serve_stdio(std::io::Cursor::new(stdin_payload), &mut stdout)
                .expect("serve_stdio should complete cleanly");
            let responses: Vec<serde_json::Value> = String::from_utf8(stdout)
                .unwrap()
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
            assert_eq!(responses.len(), 4);
            assert!(responses[0]["error"].is_object());
            assert_eq!(responses[0]["error"]["diagnostics"][0]["code"], "LQL004");
            assert!(responses[1]["error"].is_object());
            assert_eq!(responses[1]["error"]["diagnostics"][0]["code"], "LQL004");
            assert!(responses[2]["error"].is_object());
            assert!(responses[3]["result"]["plan"]["sql"].is_string());
            assert!(responses[3]["error"].is_null());
        })
        .expect("spawn 2 MiB thread");
    handle.join().expect("2 MiB thread should not overflow");
}

#[test]
fn canonical_loza_v1_scan_and_extend_then_where_omit_synthetic_ts() {
    let queries = [
        "from events | limit 5",
        "from events | extend slow = duration_ms > 100 | where slow = true",
    ];
    for query in queries {
        let duckdb = compile_to_duckdb(query).unwrap();
        assert!(!duckdb.contains("\"ts\""), "DuckDB ({query}): {duckdb}");

        let clickhouse = compile_to_clickhouse(query).unwrap();
        assert!(
            !clickhouse.contains("`ts`"),
            "ClickHouse ({query}): {clickhouse}"
        );

        let postgres = compile_to_postgres(query).unwrap();
        assert!(
            !postgres.contains("\"ts\""),
            "PostgreSQL ({query}): {postgres}"
        );
    }
}

#[test]
fn project_away_removes_columns_and_validates_errors() {
    let query = "from events | project service, level, duration_ms | project-away level";
    for target in Target::ALL {
        let plan = render_query(query, target).unwrap();
        let names: Vec<&str> = plan.output_schema.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["service", "duration_ms"]);
        let expected = match target {
            Target::ClickHouse => {
                "SELECT q.`service` AS `service`, q.`duration_ms` AS `duration_ms`"
            }
            Target::DuckDB | Target::PostgreSQL => {
                r#"SELECT q."service" AS "service", q."duration_ms" AS "duration_ms""#
            }
        };
        assert!(plan.sql.contains(expected), "{target:?}: {}", plan.sql);
    }

    // Downstream reference to removed column fails
    assert!(render_query(
        r#"from events | project-away service | where service = "api""#,
        Target::DuckDB
    )
    .is_err());
    // Duplicate column in project-away fails
    assert!(render_query(
        "from events | project-away service, service",
        Target::DuckDB
    )
    .is_err());
    // Unknown column in project-away fails
    assert!(render_query("from events | project-away nonexistent_col", Target::DuckDB).is_err());
    // Removing every column fails
    assert!(render_query(
        "from events | project service | project-away service",
        Target::DuckDB
    )
    .is_err());
}

#[test]
fn project_rename_renames_columns_and_validates_errors() {
    let query = r#"from events | project service, duration_ms | project-rename svc = service, ms = duration_ms | where svc = "api""#;
    for target in Target::ALL {
        let plan = render_query(query, target).unwrap();
        let names: Vec<&str> = plan.output_schema.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["svc", "ms"]);
        let expected = match target {
            Target::ClickHouse => "SELECT q.`service` AS `svc`, q.`duration_ms` AS `ms`",
            Target::DuckDB | Target::PostgreSQL => {
                r#"SELECT q."service" AS "svc", q."duration_ms" AS "ms""#
            }
        };
        assert!(plan.sql.contains(expected), "{target:?}: {}", plan.sql);
    }

    // Old name is no longer available downstream
    assert!(render_query(
        r#"from events | project-rename svc = service | where service = "api""#,
        Target::DuckDB
    )
    .is_err());
    // Missing source column rejected
    assert!(render_query(
        "from events | project-rename x = missing_col",
        Target::DuckDB
    )
    .is_err());
    // Duplicate target name rejected
    assert!(render_query(
        "from events | project-rename x = service, x = level",
        Target::DuckDB
    )
    .is_err());
    // Collision with existing unrenamed column rejected
    assert!(render_query(
        "from events | project-rename level = service",
        Target::DuckDB
    )
    .is_err());
}

#[test]
fn multi_assignment_extend_adds_columns_and_rejects_duplicates_and_shadowing() {
    let query = r#"from events | extend latency_s = duration_ms / 1000.0, is_err = level = "error" | project service, latency_s, is_err"#;
    for target in Target::ALL {
        let plan = render_query(query, target).unwrap();
        assert_eq!(plan.output_schema[1].name, "latency_s");
        assert_eq!(plan.output_schema[1].field_type, ValueType::Float);
        assert_eq!(plan.output_schema[2].name, "is_err");
        assert_eq!(plan.output_schema[2].field_type, ValueType::Bool);
    }

    // Duplicate alias in multi-assignment extend rejected
    assert!(render_query("from events | extend a = 1, a = 2", Target::DuckDB).is_err());
    // Shadowing existing column in multi-assignment extend rejected
    assert!(render_query(
        r#"from events | extend service = "x", extra = 1"#,
        Target::DuckDB
    )
    .is_err());
}

#[test]
fn let_bindings_leading_and_piped_scope_and_validation() {
    let leading = r#"let threshold = 500; let err = "error"; from events | where duration_ms > threshold and level = err | project service"#;
    for target in Target::ALL {
        let plan = render_query(leading, target).unwrap();
        assert_eq!(plan.parameters.len(), 2, "target={target:?}");
        assert_eq!(plan.parameters[0].value, serde_json::json!(500));
        assert_eq!(plan.parameters[1].value, serde_json::json!("error"));
    }

    let piped = r#"from events | let slow = duration_ms > 1000 | summarize slow_count = countif(slow) by service"#;
    for target in Target::ALL {
        let plan = render_query(piped, target).unwrap();
        assert_eq!(plan.parameters.len(), 1, "target={target:?}");
        assert_eq!(plan.parameters[0].value, serde_json::json!(1000));
    }

    // Duplicate let rejected
    assert!(render_query(
        "let x = 1; let x = 2; from events | project x",
        Target::DuckDB
    )
    .is_err());
    // Cyclic self-reference rejected
    assert!(render_query("let x = x + 1; from events | project x", Target::DuckDB).is_err());
    // Let referencing column dropped by project-away fails when used downstream
    assert!(render_query(
        r#"from events | let s = service | project-away service | where s = "api""#,
        Target::DuckDB
    )
    .is_err());
}

#[test]
fn end_to_end_incident_triage_and_wide_event_scenarios() {
    let incident = r#"
        let err_level = "error";
        from events
        | extend hour = date_part("hour", timestamp), is_err = level = err_level
        | summarize errors = countif(is_err), peak_trace = arg_max(event_id, duration_ms) by service, hour
        | sort by errors desc, service asc nulls last
        | limit 20
    "#;
    let wide_event = r#"
        from events
        | where is_not_null(get(attrs, "region"))
        | extend region = to_string(get(attrs, "region")), latency_ms = to_int(get(attrs, "latency_ms"))
        | where latency_ms > 100
        | project service, region, latency_ms, level
        | project-away level
        | project-rename svc = service
        | sort by latency_ms desc nulls last
    "#;

    for target in Target::ALL {
        let plan1 = render_query(incident, target).unwrap();
        assert!(!plan1.sql.is_empty());
        assert_eq!(plan1.output_schema.len(), 4);

        let plan2 = render_query(wide_event, target).unwrap();
        let names: Vec<&str> = plan2
            .output_schema
            .iter()
            .map(|c| c.name.as_str())
            .collect();
        assert_eq!(names, vec!["svc", "region", "latency_ms"]);
    }
}

#[test]
fn policy_enforcement_for_new_aggregates_helpers_and_stages() {
    let policy = QueryPolicy {
        allowed_sources: vec!["events".to_string()],
        allowed_fields: vec!["service".to_string(), "duration_ms".to_string()],
        sensitive_fields: vec!["message".to_string()],
        ..QueryPolicy::default()
    };
    let schema = Schema::default_for(Target::DuckDB);

    let forbidden = [
        r#"from events | summarize countif(message = "secret") by service"#,
        r#"from events | summarize sumif(duration_ms, message = "secret") by service"#,
        r#"from events | summarize arg_max(message, duration_ms) by service"#,
        r#"from events | project is_null(message)"#,
        r#"from events | project-rename msg = message"#,
        r#"from events | let m = message | project m"#,
        r#"from events | project get(attrs, "region")"#,
    ];
    let empty_obj = serde_json::json!({});
    for query in forbidden {
        assert!(
            compile_with_policy(
                query,
                Target::DuckDB,
                &empty_obj,
                &empty_obj,
                schema.clone(),
                policy.clone(),
            )
            .is_err(),
            "policy should reject: {query}"
        );
    }

    let allowed = r#"from events | let slow = duration_ms > 100 | summarize countif(slow) by service | project-rename svc = service"#;
    assert!(compile_with_policy(
        allowed,
        Target::DuckDB,
        &empty_obj,
        &empty_obj,
        schema,
        policy,
    )
    .is_ok());
}

#[test]
fn projection_only_schema_rejects_undeclared_ts_and_raw() {
    let document = serde_json::json!({
        "schema_version": "v1",
        "sources": {
            "events": {
                "physical": "metrics_rows",
                "fields": [
                    {
                        "name": "service",
                        "field_type": "string",
                        "physical": { "column": "svc", "storage": "projection" }
                    },
                    {
                        "name": "duration_ms",
                        "field_type": "float",
                        "physical": { "column": "duration_ms", "storage": "projection" }
                    }
                ]
            }
        }
    });
    let schema = Schema::from_document(&document, "events").unwrap();
    let policy = QueryPolicy {
        allowed_sources: vec!["events".to_string()],
        ..QueryPolicy::default()
    };

    let sql = compile_with_policy(
        "from events | extend slow = duration_ms > 50 | where slow = true",
        Target::DuckDB,
        &serde_json::Value::Null,
        &serde_json::Value::Null,
        schema.clone(),
        policy.clone(),
    )
    .unwrap();
    assert!(!sql.contains("\"ts\""), "{sql}");
    assert!(!sql.contains("\"raw\""), "{sql}");

    for undeclared in ["ts", "raw"] {
        let err = compile_with_policy(
            &format!("from events | project {undeclared}"),
            Target::DuckDB,
            &serde_json::Value::Null,
            &serde_json::Value::Null,
            schema.clone(),
            policy.clone(),
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("unknown field"),
            "{undeclared}: {err}"
        );
    }
}

#[test]
fn custom_schema_with_declared_ts_compiles_cleanly() {
    let document = serde_json::json!({
        "schema_version": "v1",
        "sources": {
            "events": {
                "physical": "events",
                "fields": [
                    {
                        "name": "ts",
                        "field_type": "timestamp",
                        "physical": { "column": "ts", "storage": "projection" }
                    },
                    {
                        "name": "service",
                        "field_type": "string",
                        "physical": { "column": "service", "storage": "projection" }
                    }
                ]
            }
        }
    });
    let schema = Schema::from_document(&document, "events").unwrap();
    let policy = QueryPolicy {
        allowed_sources: vec!["events".to_string()],
        ..QueryPolicy::default()
    };

    let sql = compile_with_policy(
        "from events | extend svc = service | where svc = \"api\" | project ts, svc",
        Target::PostgreSQL,
        &serde_json::Value::Null,
        &serde_json::Value::Null,
        schema,
        policy,
    )
    .unwrap();
    assert!(sql.contains("\"ts\""), "{sql}");
    assert!(!sql.contains("\"raw\""), "{sql}");
}

#[test]
fn huge_float_literal_returns_diagnostic_across_all_dialects() {
    let query = format!("from events | where duration_ms > {}.0", "9".repeat(400));
    for target in [Target::DuckDB, Target::ClickHouse, Target::PostgreSQL] {
        let err = render_query(&query, target)
            .expect_err("non-finite overflowing float literal must be rejected");
        assert!(err.has_errors());
        assert!(err.to_string().contains("non-finite"), "{target:?}: {err}");
    }
}

#[test]
fn i64_min_compiles_cleanly_and_out_of_range_integers_fail() {
    let query = "from events | where duration_ms = -9223372036854775808";
    for target in [Target::DuckDB, Target::ClickHouse, Target::PostgreSQL] {
        let plan = render_query(query, target)
            .unwrap_or_else(|e| panic!("i64::MIN should compile for {target:?}: {e}"));
        assert_eq!(plan.parameters.len(), 1);
        assert_eq!(plan.parameters[0].value, serde_json::json!(i64::MIN));
        let inlined = lql::compiler::inline_parameters(&plan);
        assert!(inlined.contains("-9223372036854775808"), "{inlined}");
    }

    for invalid in [
        "from events | where duration_ms = 9223372036854775808",
        "from events | where duration_ms = -9223372036854775809",
        "from events | where duration_ms = --9223372036854775808",
    ] {
        for target in [Target::DuckDB, Target::ClickHouse, Target::PostgreSQL] {
            assert!(
                render_query(invalid, target).is_err(),
                "{invalid} must fail for {target:?}"
            );
        }
    }
}

#[test]
fn overflowing_durations_and_invalid_percentiles_are_rejected() {
    for target in [Target::DuckDB, Target::ClickHouse, Target::PostgreSQL] {
        // u64 overflow in lexer
        let err = render_query("from events | timeseries 999999999999999999999999s", target)
            .expect_err("u64 overflowing duration must fail");
        assert_eq!(err.diagnostics[0].code, "LQL104");

        // > i64::MAX in IR/compiler
        let err = render_query("from events | timeseries 9223372036854775808s", target)
            .expect_err("duration > i64::MAX must fail");
        assert_eq!(err.diagnostics[0].code, "LQL104");

        // Non-numeric percentile argument
        let err = render_query("from events | summarize p95(service)", target)
            .expect_err("non-numeric p95 argument must fail");
        assert!(err.has_errors());
    }
}

#[test]
fn dynamic_json_parameters_inline_as_quoted_strings() {
    let query = "from events | where attrs.payload = $payload";
    let params = serde_json::json!({
        "payload": {
            "type": "dynamic",
            "value": {"user": "o'hare", "tags": ["a", "b"]}
        }
    });
    for (target, expected_snippet) in [
        (Target::DuckDB, r#"'{"tags":["a","b"],"user":"o''hare"}'"#),
        (
            Target::PostgreSQL,
            r#"'{"tags":["a","b"],"user":"o''hare"}'"#,
        ),
        (
            Target::ClickHouse,
            r#"'{"tags":["a","b"],"user":"o\'hare"}'"#,
        ),
    ] {
        let plan = render_query_with_parameters(query, target, &params)
            .unwrap_or_else(|e| panic!("dynamic param should render for {target:?}: {e}"));
        let inlined = lql::compiler::inline_parameters(&plan);
        assert!(
            inlined.contains(expected_snippet),
            "{target:?}: expected {expected_snippet} in {inlined}"
        );
    }
}

#[test]
fn multi_percentile_aggregations_batch_per_target_expression_across_dialects() {
    let query = "from events | summarize med = p50(duration_ms), cnt = count(), high = p95(duration_ms), tail = p99(duration_ms) by service";

    let duckdb = render_query(query, Target::DuckDB).unwrap();
    assert_eq!(
        duckdb.sql.matches("quantile_cont(").count(),
        1,
        "{}",
        duckdb.sql
    );
    assert!(
        duckdb
            .sql
            .contains("quantile_cont(q.\"duration_ms\", [?, ?, ?]) AS \"__lql_pct_0\""),
        "{}",
        duckdb.sql
    );
    assert!(
        duckdb.sql.starts_with(
            "SELECT a.\"__lql_g_0\" AS \"service\", a.\"__lql_pct_0\"[1] AS \"med\", a.\"__lql_agg_1\" AS \"cnt\", a.\"__lql_pct_0\"[2] AS \"high\", a.\"__lql_pct_0\"[3] AS \"tail\" FROM ("
        ),
        "{}",
        duckdb.sql
    );
    assert_eq!(
        duckdb
            .parameters
            .iter()
            .map(|p| p.value.clone())
            .collect::<Vec<_>>(),
        vec![
            serde_json::json!(0.5),
            serde_json::json!(0.95),
            serde_json::json!(0.99)
        ]
    );
    assert_eq!(
        duckdb
            .output_schema
            .iter()
            .map(|c| c.name.as_str())
            .collect::<Vec<_>>(),
        vec!["service", "med", "cnt", "high", "tail"]
    );

    let clickhouse = render_query(query, Target::ClickHouse).unwrap();
    assert_eq!(
        clickhouse.sql.matches("quantiles(").count(),
        1,
        "{}",
        clickhouse.sql
    );
    assert!(
        clickhouse.sql.contains(
            "quantiles({p0:Float64}, {p1:Float64}, {p2:Float64})(q.`duration_ms`) AS `__lql_pct_0`"
        ),
        "{}",
        clickhouse.sql
    );
    assert!(
        clickhouse.sql.starts_with(
            "SELECT a.`__lql_g_0` AS `service`, a.`__lql_pct_0`[1] AS `med`, a.`__lql_agg_1` AS `cnt`, a.`__lql_pct_0`[2] AS `high`, a.`__lql_pct_0`[3] AS `tail` FROM ("
        ),
        "{}",
        clickhouse.sql
    );
    assert!(
        clickhouse.sql.contains("GROUP BY q.`service`"),
        "{}",
        clickhouse.sql
    );
    assert_eq!(clickhouse.parameters.len(), 3);

    let postgres = render_query(query, Target::PostgreSQL).unwrap();
    assert_eq!(
        postgres.sql.matches("percentile_cont(").count(),
        1,
        "{}",
        postgres.sql
    );
    assert!(
        postgres.sql.contains(
            "percentile_cont(ARRAY[$1, $2, $3]::double precision[]) WITHIN GROUP (ORDER BY q.\"duration_ms\") AS \"__lql_pct_0\""
        ),
        "{}",
        postgres.sql
    );
    assert!(
        postgres.sql.starts_with(
            "SELECT a.\"__lql_g_0\" AS \"service\", a.\"__lql_pct_0\"[1] AS \"med\", a.\"__lql_agg_1\" AS \"cnt\", a.\"__lql_pct_0\"[2] AS \"high\", a.\"__lql_pct_0\"[3] AS \"tail\" FROM ("
        ),
        "{}",
        postgres.sql
    );
    assert!(postgres.sql.contains("GROUP BY 1"), "{}", postgres.sql);
    assert_eq!(postgres.parameters.len(), 3);

    // Distinct target expressions form separate batches.
    let multi_col = render_query(
        "from events | summarize p50(duration_ms), p95(duration_ms), p50(status_code), p99(status_code)",
        Target::PostgreSQL,
    )
    .unwrap();
    assert_eq!(
        multi_col.sql.matches("percentile_cont(").count(),
        2,
        "{}",
        multi_col.sql
    );
    assert_eq!(multi_col.parameters.len(), 4);

    // Single-percentile queries retain their flat SQL shape without an outer wrapper.
    for target in Target::ALL {
        let single = render_query(
            "from events | summarize p95(duration_ms) by service",
            target,
        )
        .unwrap();
        assert!(!single.sql.contains(") AS a"), "{target:?}: {}", single.sql);
        assert_eq!(single.parameters.len(), 1, "{target:?}");
    }
}

#[test]
fn postgres_last_aggregate_deduplicates_array_agg_with_and_without_groups() {
    let grouped = render_query(
        "from events | summarize last_svc = last(service), first_svc = first(service) by level",
        Target::PostgreSQL,
    )
    .unwrap();
    assert_eq!(
        grouped.sql.matches("array_agg(q.\"service\")").count(),
        2,
        "one array_agg for last() and one for first(): {}",
        grouped.sql
    );
    assert!(
        grouped
            .sql
            .contains("a.\"__lql_last_0\"[array_length(a.\"__lql_last_0\", 1)] AS \"last_svc\""),
        "{}",
        grouped.sql
    );
    assert!(!grouped.sql.contains("cardinality"), "{}", grouped.sql);
    assert!(grouped.sql.contains("GROUP BY 1"), "{}", grouped.sql);
    assert_eq!(
        grouped
            .output_schema
            .iter()
            .map(|c| c.name.as_str())
            .collect::<Vec<_>>(),
        vec!["level", "last_svc", "first_svc"]
    );

    // Repeated last() on the same expression reuses a single array_agg call.
    let repeated = render_query(
        "from events | summarize a = last(service), b = last(service)",
        Target::PostgreSQL,
    )
    .unwrap();
    assert_eq!(
        repeated.sql.matches("array_agg(q.\"service\")").count(),
        1,
        "{}",
        repeated.sql
    );
}

#[test]
fn postgres_startswith_and_endswith_avoid_like_wildcards() {
    let plan = render_query(
        r#"from events | where service startswith "100%_" and message endswith "_50%""#,
        Target::PostgreSQL,
    )
    .unwrap();
    assert!(
        plan.sql.contains("starts_with(q.\"service\", $1)"),
        "{}",
        plan.sql
    );
    assert!(
        plan.sql
            .contains("starts_with(reverse(q.\"message\"), reverse($2))"),
        "{}",
        plan.sql
    );
    assert!(!plan.sql.contains("LIKE"), "{}", plan.sql);
    assert_eq!(plan.parameters.len(), 2);
    assert_eq!(plan.parameters[0].value, serde_json::json!("100%_"));
    assert_eq!(plan.parameters[1].value, serde_json::json!("_50%"));

    let inlined = compile_to_postgres(
        r#"from events | where service startswith "100%_" and message endswith "_50%""#,
    )
    .unwrap();
    assert!(
        inlined.contains("starts_with(q.\"service\", '100%_')"),
        "{inlined}"
    );
    assert!(
        inlined.contains("starts_with(reverse(q.\"message\"), reverse('_50%'))"),
        "{inlined}"
    );
    assert!(!inlined.contains("LIKE"), "{inlined}");
}

#[test]
fn between_and_emptiness_predicates_evaluate_operands_once_across_dialects() {
    for target in Target::ALL {
        let between =
            render_query("from events | where duration_ms between 10 and 20", target).unwrap();
        assert!(
            between.sql.contains("BETWEEN ") && !between.sql.contains("NOT BETWEEN"),
            "{target:?}: {}",
            between.sql
        );
        assert_eq!(between.parameters.len(), 2, "{target:?}");

        let not_between = render_query(
            "from events | where duration_ms not between 10 and 20",
            target,
        )
        .unwrap();
        assert!(
            not_between.sql.contains("NOT BETWEEN "),
            "{target:?}: {}",
            not_between.sql
        );
        assert_eq!(not_between.parameters.len(), 2, "{target:?}");

        let empty = render_query("from events | where isempty(message)", target).unwrap();
        assert!(
            empty.sql.contains("COALESCE(") && empty.sql.contains(", '') = '')"),
            "{target:?}: {}",
            empty.sql
        );
        assert!(
            !empty.sql.contains("IS NULL OR"),
            "{target:?}: {}",
            empty.sql
        );

        let nonempty = render_query("from events | where isnotempty(message)", target).unwrap();
        assert!(
            nonempty.sql.contains("COALESCE(") && nonempty.sql.contains(", '') != '')"),
            "{target:?}: {}",
            nonempty.sql
        );
        assert!(
            !nonempty.sql.contains("IS NOT NULL AND"),
            "{target:?}: {}",
            nonempty.sql
        );
    }
}

#[test]
fn sort_null_placement_parity_across_all_targets() {
    // Ascending sort defaults to NULLS LAST across all targets
    let asc_query = "from events | sort duration_ms asc";
    let duckdb = compile_to_duckdb(asc_query).unwrap();
    let clickhouse = compile_to_clickhouse(asc_query).unwrap();
    let postgres = compile_to_postgres(asc_query).unwrap();
    assert!(
        duckdb.contains(r#"ORDER BY q."duration_ms" ASC NULLS LAST"#),
        "{duckdb}"
    );
    assert!(
        clickhouse.contains("ORDER BY q.`duration_ms` ASC NULLS LAST"),
        "{clickhouse}"
    );
    assert!(
        postgres.contains(r#"ORDER BY q."duration_ms" ASC NULLS LAST"#),
        "{postgres}"
    );

    // Multi-key descending + ascending sort emits explicit NULLS LAST for every key
    let desc_multi =
        "from events | project event_id, duration_ms | sort duration_ms desc, event_id asc";
    let duckdb = compile_to_duckdb(desc_multi).unwrap();
    let clickhouse = compile_to_clickhouse(desc_multi).unwrap();
    let postgres = compile_to_postgres(desc_multi).unwrap();
    assert!(
        duckdb.contains(r#"ORDER BY q."duration_ms" DESC NULLS LAST, q."event_id" ASC NULLS LAST"#),
        "{duckdb}"
    );
    assert!(
        clickhouse
            .contains("ORDER BY q.`duration_ms` DESC NULLS LAST, q.`event_id` ASC NULLS LAST"),
        "{clickhouse}"
    );
    assert!(
        postgres
            .contains(r#"ORDER BY q."duration_ms" DESC NULLS LAST, q."event_id" ASC NULLS LAST"#),
        "{postgres}"
    );

    // Explicit NULLS FIRST on descending sort
    let nulls_first = "from events | sort duration_ms desc nulls first";
    let duckdb = compile_to_duckdb(nulls_first).unwrap();
    let clickhouse = compile_to_clickhouse(nulls_first).unwrap();
    let postgres = compile_to_postgres(nulls_first).unwrap();
    assert!(
        duckdb.contains(r#"ORDER BY q."duration_ms" DESC NULLS FIRST"#),
        "{duckdb}"
    );
    assert!(
        clickhouse.contains("ORDER BY q.`duration_ms` DESC NULLS FIRST"),
        "{clickhouse}"
    );
    assert!(
        postgres.contains(r#"ORDER BY q."duration_ms" DESC NULLS FIRST"#),
        "{postgres}"
    );
}

#[test]
fn top_stage_emits_explicit_nulls_order_across_all_targets() {
    let top_default = "from events | top 3 by duration_ms";
    let duckdb = compile_to_duckdb(top_default).unwrap();
    let clickhouse = compile_to_clickhouse(top_default).unwrap();
    let postgres = compile_to_postgres(top_default).unwrap();
    assert!(
        duckdb.contains(r#"ORDER BY q."duration_ms" DESC NULLS LAST"#)
            && duckdb.contains("LIMIT 3"),
        "{duckdb}"
    );
    assert!(
        clickhouse.contains("ORDER BY q.`duration_ms` DESC NULLS LAST")
            && clickhouse.contains("LIMIT 3"),
        "{clickhouse}"
    );
    assert!(
        postgres.contains(r#"ORDER BY q."duration_ms" DESC NULLS LAST"#)
            && postgres.contains("LIMIT 3"),
        "{postgres}"
    );

    let top_nulls_first = "from events | top 3 desc nulls first by duration_ms";
    let duckdb = compile_to_duckdb(top_nulls_first).unwrap();
    let clickhouse = compile_to_clickhouse(top_nulls_first).unwrap();
    let postgres = compile_to_postgres(top_nulls_first).unwrap();
    assert!(
        duckdb.contains(r#"ORDER BY q."duration_ms" DESC NULLS FIRST"#),
        "{duckdb}"
    );
    assert!(
        clickhouse.contains("ORDER BY q.`duration_ms` DESC NULLS FIRST"),
        "{clickhouse}"
    );
    assert!(
        postgres.contains(r#"ORDER BY q."duration_ms" DESC NULLS FIRST"#),
        "{postgres}"
    );
}

#[test]
fn ordered_first_last_over_nullable_column_parity_across_all_targets() {
    let query = r#"from events | where service = "api_v1" | sort event_id asc | summarize f = first(duration_ms), l = last(duration_ms)"#;

    let duckdb = compile_to_duckdb(query).unwrap();
    assert!(
        duckdb.contains(r#"ORDER BY q."event_id" ASC NULLS LAST"#),
        "{duckdb}"
    );
    assert!(
        duckdb.contains(r#"FIRST(q."duration_ms") AS "f""#),
        "{duckdb}"
    );
    assert!(
        duckdb.contains(r#"LAST(q."duration_ms") AS "l""#),
        "{duckdb}"
    );

    let clickhouse = compile_to_clickhouse(query).unwrap();
    assert!(
        clickhouse.contains("ORDER BY q.`event_id` ASC NULLS LAST"),
        "{clickhouse}"
    );
    assert!(
        clickhouse.contains("any_respect_nulls(q.`duration_ms`) AS `f`"),
        "{clickhouse}"
    );
    assert!(
        clickhouse.contains("anyLast_respect_nulls(q.`duration_ms`) AS `l`"),
        "{clickhouse}"
    );

    let postgres = compile_to_postgres(query).unwrap();
    assert!(
        postgres.contains(r#"ORDER BY q."event_id" ASC NULLS LAST"#),
        "{postgres}"
    );
    assert!(
        postgres.contains(r#"(array_agg(q."duration_ms"))[1] AS "__lql_agg_0""#)
            && postgres.contains(r#"a."__lql_agg_0" AS "f""#),
        "{postgres}"
    );
    assert!(
        postgres.contains(r#"array_agg(q."duration_ms") AS "__lql_last_0""#)
            && postgres.contains(r#"a."__lql_last_0"[array_length(a."__lql_last_0", 1)] AS "l""#),
        "{postgres}"
    );
}

#[test]
fn legacy_serialized_sort_and_top_ast_default_to_nulls_last() {
    let legacy_pipeline_json = serde_json::json!({
        "statements": [
            { "From": "Events" },
            { "Sort": { "field": { "Column": "duration_ms" }, "order": "Desc" } },
            { "SortBy": { "keys": [[{ "Column": "duration_ms" }, "Desc"], [{ "Column": "event_id" }, "Asc"]] } },
            { "Top": { "count": 3, "by": [{ "Column": "duration_ms" }], "order": "Desc" } }
        ]
    });

    let pipeline: lql::Pipeline = serde_json::from_value(legacy_pipeline_json).unwrap();
    assert!(matches!(
        &pipeline.statements[1],
        lql::Statement::Sort {
            order: lql::Order::Desc,
            nulls: lql::NullsOrder::Last,
            ..
        }
    ));
    assert!(matches!(
        &pipeline.statements[2],
        lql::Statement::SortBy { keys }
            if keys == &vec![
                (lql::Expr::Column("duration_ms".to_string()), lql::Order::Desc, lql::NullsOrder::Last),
                (lql::Expr::Column("event_id".to_string()), lql::Order::Asc, lql::NullsOrder::Last),
            ]
    ));
    assert!(matches!(
        &pipeline.statements[3],
        lql::Statement::Top {
            count: 3,
            order: lql::Order::Desc,
            nulls: lql::NullsOrder::Last,
            ..
        }
    ));
}

#[test]
fn aggregate_bin_group_expression_is_aliased_across_dialects() {
    let query = "from events | summarize cnt = count() by bin(timestamp, 5m) | sort bin asc";

    let duckdb = render_query(query, Target::DuckDB).unwrap();
    assert!(
        duckdb.sql.contains(
            r#"SELECT time_bucket((? * INTERVAL '1 minute'), q."timestamp") AS "bin", COUNT(*) AS "cnt""#
        ),
        "DuckDB: {}",
        duckdb.sql
    );
    assert!(duckdb.sql.contains("GROUP BY 1"), "DuckDB: {}", duckdb.sql);
    assert!(
        duckdb.sql.contains(r#"ORDER BY q."bin" ASC"#),
        "DuckDB: {}",
        duckdb.sql
    );
    assert_eq!(duckdb.parameters.len(), 1);
    assert_eq!(duckdb.parameters[0].value, serde_json::json!(5));

    let postgres = render_query(query, Target::PostgreSQL).unwrap();
    assert!(
        postgres.sql.contains(
            r#"SELECT date_bin(($1 * INTERVAL '1 minute'), q."timestamp", TIMESTAMP 'epoch') AS "bin", COUNT(*) AS "cnt""#
        ),
        "PostgreSQL: {}",
        postgres.sql
    );
    assert!(
        postgres.sql.contains("GROUP BY 1"),
        "PostgreSQL: {}",
        postgres.sql
    );
    assert!(
        postgres.sql.contains(r#"ORDER BY q."bin" ASC"#),
        "PostgreSQL: {}",
        postgres.sql
    );
    assert_eq!(postgres.parameters.len(), 1);
    assert_eq!(postgres.parameters[0].value, serde_json::json!(5));

    let clickhouse = render_query(query, Target::ClickHouse).unwrap();
    assert!(
        clickhouse.sql.contains(
            "toStartOfInterval(q.`timestamp`, toIntervalMinute({p0:Int64})) AS `__lql_g_0`"
        ),
        "ClickHouse: {}",
        clickhouse.sql
    );
    assert!(
        clickhouse
            .sql
            .contains("SELECT b.`__lql_g_0` AS `bin`, COUNT(*) AS `cnt`"),
        "ClickHouse: {}",
        clickhouse.sql
    );
    assert!(
        clickhouse.sql.contains("GROUP BY b.`__lql_g_0`"),
        "ClickHouse: {}",
        clickhouse.sql
    );
    assert!(
        !clickhouse.sql.contains("GROUP BY 1"),
        "ClickHouse: {}",
        clickhouse.sql
    );
    let group_by_segment = clickhouse
        .sql
        .split("GROUP BY ")
        .nth(1)
        .expect("ClickHouse GROUP BY clause")
        .split(") AS q")
        .next()
        .expect("ClickHouse GROUP BY end");
    assert!(
        !group_by_segment.contains(" AS "),
        "ClickHouse GROUP BY must not include AS alias: {group_by_segment}"
    );
    assert!(
        clickhouse.sql.contains("ORDER BY q.`bin` ASC"),
        "ClickHouse: {}",
        clickhouse.sql
    );
    assert_eq!(clickhouse.parameters.len(), 1);
    assert_eq!(clickhouse.parameters[0].value, serde_json::json!(5));
}

#[test]
fn aggregate_function_group_expression_is_aliased_for_downstream_filter() {
    let query = r#"from events | summarize count() by tolower(service) | where tolower = "api""#;

    let duckdb = render_query(query, Target::DuckDB).unwrap();
    assert!(
        duckdb
            .sql
            .contains(r#"SELECT LOWER(q."service") AS "tolower", COUNT(*) AS "count""#),
        "DuckDB: {}",
        duckdb.sql
    );
    assert!(duckdb.sql.contains("GROUP BY 1"), "DuckDB: {}", duckdb.sql);
    assert!(
        duckdb.sql.contains(r#"WHERE (q."tolower" = ?)"#),
        "DuckDB: {}",
        duckdb.sql
    );
    assert_eq!(duckdb.parameters.len(), 1);
    assert_eq!(duckdb.parameters[0].value, serde_json::json!("api"));

    let postgres = render_query(query, Target::PostgreSQL).unwrap();
    assert!(
        postgres
            .sql
            .contains(r#"SELECT LOWER(q."service") AS "tolower", COUNT(*) AS "count""#),
        "PostgreSQL: {}",
        postgres.sql
    );
    assert!(
        postgres.sql.contains("GROUP BY 1"),
        "PostgreSQL: {}",
        postgres.sql
    );
    assert!(
        postgres.sql.contains(r#"WHERE (q."tolower" = $1)"#),
        "PostgreSQL: {}",
        postgres.sql
    );
    assert_eq!(postgres.parameters.len(), 1);
    assert_eq!(postgres.parameters[0].value, serde_json::json!("api"));

    let clickhouse = render_query(query, Target::ClickHouse).unwrap();
    assert!(
        clickhouse.sql.contains("LOWER(q.`service`) AS `__lql_g_0`"),
        "ClickHouse: {}",
        clickhouse.sql
    );
    assert!(
        clickhouse
            .sql
            .contains("SELECT b.`__lql_g_0` AS `tolower`, COUNT(*) AS `count`"),
        "ClickHouse: {}",
        clickhouse.sql
    );
    assert!(
        clickhouse.sql.contains("GROUP BY b.`__lql_g_0`"),
        "ClickHouse: {}",
        clickhouse.sql
    );
    assert!(
        !clickhouse.sql.contains("GROUP BY b.`__lql_g_0` AS"),
        "ClickHouse: {}",
        clickhouse.sql
    );
    assert!(
        clickhouse.sql.contains("WHERE (q.`tolower` = {p0:String})"),
        "ClickHouse: {}",
        clickhouse.sql
    );
    assert_eq!(clickhouse.parameters.len(), 1);
    assert_eq!(clickhouse.parameters[0].value, serde_json::json!("api"));
}
