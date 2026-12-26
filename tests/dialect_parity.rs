use lql::{
    compile_to_clickhouse, compile_to_duckdb, compile_to_postgres, render_query,
    render_query_with_options, QueryPolicy, Schema, Target, ValueType,
};
use serde_json::{json, Value};

fn count_placeholders(sql: &str, target: Target) -> usize {
    match target {
        Target::DuckDB => sql.matches('?').count(),
        Target::ClickHouse => sql.matches("{p").count(),
        Target::PostgreSQL => {
            let mut count = 0usize;
            let bytes = sql.as_bytes();
            let mut i = 0usize;
            while i + 1 < bytes.len() {
                if bytes[i] == b'$' && bytes[i + 1].is_ascii_digit() {
                    count += 1;
                    i += 2;
                    while i < bytes.len() && bytes[i].is_ascii_digit() {
                        i += 1;
                    }
                } else {
                    i += 1;
                }
            }
            count
        }
    }
}

fn typed_raw_schema() -> Schema {
    Schema::from_document(
        &json!({
            "schema_version": "v1",
            "sources": {
                "events": {
                    "physical": "events",
                    "fields": [
                        {
                            "name": "service",
                            "field_type": "string",
                            "physical": {"column": "service", "storage": "projection"}
                        },
                        {
                            "name": "timestamp",
                            "field_type": "timestamp",
                            "physical": {"column": "ts", "storage": "projection"}
                        },
                        {
                            "name": "deployment.environment",
                            "field_type": "string",
                            "physical": {"column": "raw", "storage": "raw"}
                        },
                        {
                            "name": "delivery_attempts",
                            "field_type": "int",
                            "physical": {"column": "raw", "storage": "raw"}
                        },
                        {
                            "name": "latency.p99_ms",
                            "field_type": "float",
                            "physical": {"column": "raw", "storage": "raw"}
                        },
                        {
                            "name": "billing.amount",
                            "field_type": "decimal",
                            "physical": {"column": "raw", "storage": "raw"}
                        },
                        {
                            "name": "error.retriable",
                            "field_type": "bool",
                            "physical": {"column": "raw", "storage": "raw"}
                        },
                        {
                            "name": "meta.ingested_at",
                            "field_type": "timestamp",
                            "physical": {"column": "raw", "storage": "raw"}
                        },
                        {
                            "name": "attrs",
                            "field_type": "object",
                            "physical": {"column": "raw", "storage": "raw"}
                        },
                        {
                            "name": "checkpoints",
                            "field_type": "array<dynamic>",
                            "physical": {"column": "raw", "storage": "raw"}
                        },
                        {
                            "name": "source.sdk",
                            "field_type": "dynamic",
                            "physical": {"column": "raw", "storage": "raw"}
                        }
                    ]
                }
            }
        }),
        "events",
    )
    .expect("valid test schema")
}

// ── Requirement 1 & 2: Nested JSON paths and typed raw extraction ───────────

#[test]
fn nested_and_typed_raw_json_fields_render_golden_sql_across_targets() {
    let schema = typed_raw_schema();

    let duckdb = render_query_with_options(
        r#"from events | where deployment.environment = "prod" and delivery_attempts >= 2 | project deployment.environment, delivery_attempts, latency.p99_ms, billing.amount, error.retriable, meta.ingested_at, attrs, checkpoints, source.sdk"#,
        Target::DuckDB,
        &Value::Null,
        &Value::Null,
        schema.clone(),
        QueryPolicy::default(),
    )
    .unwrap();
    assert!(duckdb.sql.contains(
        r#"CASE WHEN json_valid("events"."raw") THEN json_extract_string("events"."raw", '$.deployment.environment') END AS "deployment.environment""#
    ));
    assert!(duckdb.sql.contains(
        r#"CASE WHEN json_valid("events"."raw") THEN CASE WHEN json_type(json_extract("events"."raw", '$.delivery_attempts')) IN ('BIGINT', 'UBIGINT') THEN TRY_CAST(json_extract_string("events"."raw", '$.delivery_attempts') AS BIGINT) END END AS "delivery_attempts""#
    ));
    assert!(duckdb.sql.contains(
        r#"CASE WHEN json_valid("events"."raw") THEN CASE WHEN json_type(json_extract("events"."raw", '$.latency.p99_ms')) IN ('BIGINT', 'UBIGINT', 'DOUBLE') THEN TRY_CAST(json_extract_string("events"."raw", '$.latency.p99_ms') AS DOUBLE) END END AS "latency.p99_ms""#
    ));
    assert!(duckdb.sql.contains(
        r#"CASE WHEN json_valid("events"."raw") THEN CASE WHEN json_type(json_extract("events"."raw", '$.billing.amount')) IN ('BIGINT', 'UBIGINT', 'DOUBLE') THEN TRY_CAST(json_extract_string("events"."raw", '$.billing.amount') AS DECIMAL(38, 9)) END END AS "billing.amount""#
    ));
    assert!(duckdb.sql.contains(
        r#"CASE WHEN json_valid("events"."raw") THEN CASE WHEN json_type(json_extract("events"."raw", '$.error.retriable')) = 'BOOLEAN' THEN TRY_CAST(json_extract_string("events"."raw", '$.error.retriable') AS BOOLEAN) END END AS "error.retriable""#
    ));
    assert!(duckdb.sql.contains(
        r#"CASE WHEN json_valid("events"."raw") THEN CASE WHEN json_type(json_extract("events"."raw", '$.meta.ingested_at')) = 'VARCHAR' THEN TRY_CAST(json_extract_string("events"."raw", '$.meta.ingested_at') AS TIMESTAMPTZ) END END AS "meta.ingested_at""#
    ));
    assert!(duckdb.sql.contains(
        r#"CASE WHEN json_valid("events"."raw") THEN CASE WHEN json_type(json_extract("events"."raw", '$.attrs')) = 'OBJECT' THEN json_extract("events"."raw", '$.attrs') END END AS "attrs""#
    ));
    assert!(duckdb.sql.contains(
        r#"CASE WHEN json_valid("events"."raw") THEN CASE WHEN json_type(json_extract("events"."raw", '$.checkpoints')) = 'ARRAY' THEN TRY_CAST(json_extract("events"."raw", '$.checkpoints') AS VARCHAR[]) END END AS "checkpoints""#
    ));
    assert!(duckdb.sql.contains(
        r#"CASE WHEN json_valid("events"."raw") THEN json_extract_string("events"."raw", '$.source.sdk') END AS "source.sdk""#
    ));

    let clickhouse = render_query_with_options(
        r#"from events | where deployment.environment = "prod" and delivery_attempts >= 2 | project deployment.environment, delivery_attempts, latency.p99_ms, billing.amount, error.retriable, meta.ingested_at, attrs, checkpoints, source.sdk"#,
        Target::ClickHouse,
        &Value::Null,
        &Value::Null,
        schema.clone(),
        QueryPolicy::default(),
    )
    .unwrap();
    assert!(clickhouse.sql.contains(
        "JSONExtract(`events`.`raw`, 'deployment', 'environment', 'Nullable(String)') AS `deployment.environment`"
    ));
    assert!(clickhouse.sql.contains(
        "if(JSONType(`events`.`raw`, 'delivery_attempts') = 'Int64', JSONExtract(`events`.`raw`, 'delivery_attempts', 'Nullable(Int64)'), NULL) AS `delivery_attempts`"
    ));
    assert!(clickhouse.sql.contains(
        "if(JSONType(`events`.`raw`, 'latency', 'p99_ms') IN ('Int64', 'UInt64', 'Double'), toFloat64OrNull(JSONExtractRaw(`events`.`raw`, 'latency', 'p99_ms')), NULL) AS `latency.p99_ms`"
    ));
    assert!(clickhouse.sql.contains(
        "if(JSONType(`events`.`raw`, 'billing', 'amount') IN ('Int64', 'UInt64', 'Double'), toDecimal128OrNull(JSONExtractRaw(`events`.`raw`, 'billing', 'amount'), 9), NULL) AS `billing.amount`"
    ));
    assert!(clickhouse.sql.contains(
        "if(JSONType(`events`.`raw`, 'error', 'retriable') = 'Bool', JSONExtract(`events`.`raw`, 'error', 'retriable', 'Nullable(Bool)'), NULL) AS `error.retriable`"
    ));
    assert!(clickhouse.sql.contains(
        "if(JSONType(`events`.`raw`, 'meta', 'ingested_at') = 'String', parseDateTime64BestEffortOrNull(JSONExtractString(`events`.`raw`, 'meta', 'ingested_at'), 3), NULL) AS `meta.ingested_at`"
    ));
    assert!(clickhouse.sql.contains(
        "if(JSONType(`events`.`raw`, 'attrs') = 'Object', JSONExtractRaw(`events`.`raw`, 'attrs'), NULL) AS `attrs`"
    ));
    assert!(clickhouse.sql.contains(
        "if(JSONType(`events`.`raw`, 'checkpoints') = 'Array', JSONExtractRaw(`events`.`raw`, 'checkpoints'), NULL) AS `checkpoints`"
    ));
    assert!(clickhouse.sql.contains(
        "multiIf(NOT JSONHas(`events`.`raw`, 'source', 'sdk') OR JSONType(`events`.`raw`, 'source', 'sdk') = 'Null', NULL, JSONType(`events`.`raw`, 'source', 'sdk') = 'String', JSONExtractString(`events`.`raw`, 'source', 'sdk'), JSONExtractRaw(`events`.`raw`, 'source', 'sdk')) AS `source.sdk`"
    ));

    let postgres = render_query_with_options(
        r#"from events | where deployment.environment = "prod" and delivery_attempts >= 2 | project deployment.environment, delivery_attempts, latency.p99_ms, billing.amount, error.retriable, meta.ingested_at, attrs, checkpoints, source.sdk"#,
        Target::PostgreSQL,
        &Value::Null,
        &Value::Null,
        schema,
        QueryPolicy::default(),
    )
    .unwrap();
    assert!(postgres.sql.contains(
        r#"("events"."raw"::jsonb -> 'deployment' ->> 'environment') AS "deployment.environment""#
    ));
    assert!(postgres.sql.contains(
        r#"CASE WHEN jsonb_typeof("events"."raw"::jsonb -> 'delivery_attempts') = 'number' AND ("events"."raw"::jsonb ->> 'delivery_attempts') ~ '^-?[0-9]{1,19}$' THEN CASE WHEN (("events"."raw"::jsonb ->> 'delivery_attempts'))::numeric BETWEEN -9223372036854775808 AND 9223372036854775807 THEN (("events"."raw"::jsonb ->> 'delivery_attempts'))::bigint END END AS "delivery_attempts""#
    ));
    assert!(postgres.sql.contains(
        r#"CASE WHEN jsonb_typeof("events"."raw"::jsonb -> 'latency' -> 'p99_ms') = 'number' AND ("events"."raw"::jsonb -> 'latency' ->> 'p99_ms') !~ '[eE][+-]?[0-9]{4,}' THEN CASE WHEN ABS((("events"."raw"::jsonb -> 'latency' ->> 'p99_ms'))::numeric) <= 1.7976931348623157e308 THEN (("events"."raw"::jsonb -> 'latency' ->> 'p99_ms'))::float8 END END AS "latency.p99_ms""#
    ));
    assert!(postgres.sql.contains(
        r#"CASE WHEN jsonb_typeof("events"."raw"::jsonb -> 'billing' -> 'amount') = 'number' THEN (("events"."raw"::jsonb -> 'billing' ->> 'amount'))::numeric END AS "billing.amount""#
    ));
    assert!(postgres.sql.contains(
        r#"CASE WHEN jsonb_typeof("events"."raw"::jsonb -> 'error' -> 'retriable') = 'boolean' THEN ("events"."raw"::jsonb -> 'error' ->> 'retriable')::boolean END AS "error.retriable""#
    ));
    assert!(postgres
        .sql
        .contains(r#"substr(("events"."raw"::jsonb -> 'meta' ->> 'ingested_at'), 9, 2)::int"#));
    assert!(postgres.sql.contains(
        r#"THEN ("events"."raw"::jsonb -> 'meta' ->> 'ingested_at')::timestamptz END END AS "meta.ingested_at""#
    ));
    assert!(postgres.sql.contains(
        r#"CASE WHEN json_typeof("events"."raw"::json -> 'attrs') = 'object' THEN ("events"."raw"::json -> 'attrs')::text END AS "attrs""#
    ));
    assert!(postgres.sql.contains(
        r#"CASE WHEN json_typeof("events"."raw"::json -> 'checkpoints') = 'array' THEN (SELECT COALESCE(array_agg(CASE WHEN json_typeof(__lql_el) = 'string' THEN __lql_el #>> '{}' WHEN json_typeof(__lql_el) = 'null' THEN NULL ELSE __lql_el::text END ORDER BY __lql_ord), ARRAY[]::text[]) FROM json_array_elements("events"."raw"::json -> 'checkpoints') WITH ORDINALITY AS __lql_arr(__lql_el, __lql_ord)) END AS "checkpoints""#
    ));
    assert!(postgres
        .sql
        .contains(r#"("events"."raw"::json -> 'source' ->> 'sdk') AS "source.sdk""#));
}

// ── Requirement 3: Aggregate group aliases & ClickHouse parameter dedup ─────

#[test]
fn aggregate_emits_group_aliases_and_single_bind_parameter_on_clickhouse() {
    let query = "from events | summarize total = count() by bin(timestamp, 5m) | sort bin asc";

    let duckdb = render_query(query, Target::DuckDB).unwrap();
    assert!(
        duckdb.sql.contains(
            r#"time_bucket((? * INTERVAL '1 minute'), q."timestamp") AS "bin", COUNT(*) AS "total""#
        ),
        "{}",
        duckdb.sql
    );
    assert!(duckdb.sql.contains("GROUP BY 1"), "{}", duckdb.sql);
    assert_eq!(duckdb.parameters.len(), 1);

    let clickhouse = render_query(query, Target::ClickHouse).unwrap();
    assert!(
        clickhouse.sql.contains(
            "toStartOfInterval(q.`timestamp`, toIntervalMinute({p0:Int64})) AS `__lql_g_0`"
        ),
        "{}",
        clickhouse.sql
    );
    assert!(
        clickhouse
            .sql
            .contains("SELECT b.`__lql_g_0` AS `bin`, COUNT(*) AS `total`"),
        "{}",
        clickhouse.sql
    );
    assert!(
        clickhouse.sql.contains("GROUP BY b.`__lql_g_0`"),
        "{}",
        clickhouse.sql
    );
    assert!(
        !clickhouse.sql.contains("{p1:"),
        "ClickHouse GROUP BY must not duplicate bind parameters: {}",
        clickhouse.sql
    );
    assert_eq!(clickhouse.parameters.len(), 1);

    let postgres = render_query(query, Target::PostgreSQL).unwrap();
    assert!(
        postgres.sql.contains(
            r#"date_bin(($1 * INTERVAL '1 minute'), q."timestamp", TIMESTAMP 'epoch') AS "bin", COUNT(*) AS "total""#
        ),
        "{}",
        postgres.sql
    );
    assert!(postgres.sql.contains("GROUP BY 1"), "{}", postgres.sql);
    assert_eq!(postgres.parameters.len(), 1);
}

#[test]
fn aggregate_emits_aliases_for_multiple_group_columns_across_targets() {
    let query = "from events | summarize count() by bin(timestamp, 10m), service";

    let clickhouse = render_query(query, Target::ClickHouse).unwrap();
    assert!(
        clickhouse
            .sql
            .contains("b.`__lql_g_0` AS `bin`, b.`__lql_g_1` AS `service`, COUNT(*) AS `count`"),
        "{}",
        clickhouse.sql
    );
    assert!(
        clickhouse
            .sql
            .contains("GROUP BY b.`__lql_g_0`, b.`__lql_g_1`"),
        "{}",
        clickhouse.sql
    );
    assert_eq!(clickhouse.parameters.len(), 1);

    for target in [Target::DuckDB, Target::PostgreSQL] {
        let plan = render_query(query, target).unwrap();
        assert!(
            plan.sql
                .contains(r#"AS "bin", q."service" AS "service", COUNT(*) AS "count""#),
            "{target:?}: {}",
            plan.sql
        );
        assert!(
            plan.sql.contains("GROUP BY 1, 2"),
            "{target:?}: {}",
            plan.sql
        );
        assert_eq!(plan.parameters.len(), 1);
    }
}

// ── Requirement 4: ClickHouse-compatible OFFSET syntax ──────────────────────

#[test]
fn offset_emits_rows_clause_on_clickhouse() {
    let query = "from events | sort timestamp desc | offset 25";

    let duckdb = render_query(query, Target::DuckDB).unwrap();
    assert!(duckdb.sql.ends_with("OFFSET ?"), "{}", duckdb.sql);

    let postgres = render_query(query, Target::PostgreSQL).unwrap();
    assert!(postgres.sql.ends_with("OFFSET $1"), "{}", postgres.sql);

    let clickhouse = render_query(query, Target::ClickHouse).unwrap();
    assert!(
        clickhouse.sql.ends_with("OFFSET {p0:Int64} ROWS"),
        "{}",
        clickhouse.sql
    );
    assert_eq!(clickhouse.parameters.len(), 1);
    assert_eq!(clickhouse.parameters[0].value, json!(25));

    let clickhouse_inlined = compile_to_clickhouse(query).unwrap();
    assert!(
        clickhouse_inlined.ends_with("OFFSET 25 ROWS"),
        "{clickhouse_inlined}"
    );
}

// ── Requirement 5: TimeSeries ClickHouse alias & deterministic ORDER BY ─────

#[test]
fn timeseries_uses_single_bind_parameter_and_orders_by_timestamp_asc() {
    let query = "from events | timeseries 5m";

    for target in Target::ALL {
        let plan = render_query(query, target).unwrap();
        assert_eq!(
            plan.parameters.len(),
            1,
            "{target:?} must bind interval once: {}",
            plan.sql
        );
        assert_eq!(plan.parameters[0].value, json!(5));
        let expected_order = match target {
            Target::ClickHouse => "ORDER BY b.`timestamp` ASC",
            Target::DuckDB | Target::PostgreSQL => r#"ORDER BY "timestamp" ASC"#,
        };
        assert!(
            plan.sql.ends_with(expected_order),
            "{target:?} must deterministically order time buckets: {}",
            plan.sql
        );
        assert_eq!(
            count_placeholders(&plan.sql, target),
            plan.parameters.len(),
            "{target:?}: {}",
            plan.sql
        );
    }

    let clickhouse = render_query(query, Target::ClickHouse).unwrap();
    assert!(
        clickhouse
            .sql
            .contains("GROUP BY b.`timestamp` ORDER BY b.`timestamp` ASC"),
        "{}",
        clickhouse.sql
    );
    assert!(!clickhouse.sql.contains("{p1:"), "{}", clickhouse.sql);
}

// ── Requirement 6: PostgreSQL startswith & endswith wildcard safety ─────────

#[test]
fn postgres_startswith_and_endswith_handle_like_wildcards_safely() {
    let starts_query = r#"from events | where service startswith "100%_api\\""#;
    let ends_query = r#"from events | where service endswith "100%_api\\""#;

    let pg_starts = render_query(starts_query, Target::PostgreSQL).unwrap();
    assert!(
        pg_starts.sql.contains(r#"starts_with(q."service", $1)"#),
        "{}",
        pg_starts.sql
    );
    assert!(!pg_starts.sql.contains("LIKE"), "{}", pg_starts.sql);
    assert_eq!(pg_starts.parameters.len(), 1);
    assert_eq!(pg_starts.parameters[0].value, json!(r"100%_api\"));

    let pg_ends = render_query(ends_query, Target::PostgreSQL).unwrap();
    assert!(
        pg_ends
            .sql
            .contains(r#"starts_with(reverse(q."service"), reverse($1))"#),
        "{}",
        pg_ends.sql
    );
    assert!(!pg_ends.sql.contains("LIKE"), "{}", pg_ends.sql);
    assert_eq!(pg_ends.parameters.len(), 1);
    assert_eq!(pg_ends.parameters[0].value, json!(r"100%_api\"));

    let duckdb_starts = compile_to_duckdb(starts_query).unwrap();
    assert!(duckdb_starts.contains("starts_with("), "{duckdb_starts}");
    let ch_starts = compile_to_clickhouse(starts_query).unwrap();
    assert!(ch_starts.contains("startsWith("), "{ch_starts}");

    let duckdb_ends = compile_to_duckdb(ends_query).unwrap();
    assert!(duckdb_ends.contains("ends_with("), "{duckdb_ends}");
    let ch_ends = compile_to_clickhouse(ends_query).unwrap();
    assert!(ch_ends.contains("endsWith("), "{ch_ends}");
}

// ── Requirement 7: PostgreSQL numeric /, %, and 2-arg round ─────────────────

#[test]
fn postgres_numeric_division_modulo_and_round_emit_valid_sql() {
    let div_pg = render_query(
        "from events | project status_code / delivery_attempts",
        Target::PostgreSQL,
    )
    .unwrap();
    assert!(
        div_pg
            .sql
            .contains(r#"(CAST(q."status_code" AS DOUBLE PRECISION) / q."delivery_attempts")"#),
        "{}",
        div_pg.sql
    );
    assert_eq!(div_pg.output_schema[0].field_type, ValueType::Float);

    let mod_float_pg = render_query("from events | project 5.5 % 2.0", Target::PostgreSQL).unwrap();
    assert!(
        mod_float_pg.sql.contains(
            "FROM (VALUES (CAST($1 AS DOUBLE PRECISION), CAST($2 AS DOUBLE PRECISION))) AS v(x, y)"
        ),
        "{}",
        mod_float_pg.sql
    );
    assert!(
        mod_float_pg.sql.contains("134217729.0::double precision")
            && mod_float_pg
                .sql
                .contains("WITH RECURSIVE __lql_m(r, y, yh, yl, ly, sc, it)")
            && mod_float_pg.sql.contains("m.it < 128"),
        "floating remainder must use hybrid Dekker fast path + bounded recursive CTE: {}",
        mod_float_pg.sql
    );
    assert!(
        !mod_float_pg.sql.contains("AS NUMERIC"),
        "floating remainder must not cast double precision operands through numeric: {}",
        mod_float_pg.sql
    );
    assert_eq!(mod_float_pg.output_schema[0].field_type, ValueType::Float);
    assert_eq!(mod_float_pg.parameters.len(), 2);
    assert_eq!(
        count_placeholders(&mod_float_pg.sql, Target::PostgreSQL),
        mod_float_pg.parameters.len()
    );
    assert_eq!(mod_float_pg.parameters[0].logical_type, ValueType::Float);
    assert_eq!(mod_float_pg.parameters[1].logical_type, ValueType::Float);

    let mod_int_pg = render_query(
        "from events | project rem = status_code % 3",
        Target::PostgreSQL,
    )
    .unwrap();
    assert!(
        mod_int_pg
            .sql
            .contains(r#"(MOD(CAST(q."status_code" AS BIGINT), CAST($1 AS BIGINT))) AS "rem""#),
        "{}",
        mod_int_pg.sql
    );
    assert_eq!(mod_int_pg.output_schema[0].field_type, ValueType::Int);
    assert_eq!(mod_int_pg.parameters.len(), 1);
    assert_eq!(mod_int_pg.parameters[0].logical_type, ValueType::Int);
    assert_eq!(mod_int_pg.parameters[0].value, json!(3));

    let mod_nested_pg = render_query(
        "from events | where (status_code % 2) = 0 | project t_int = typeof(10 % 3), t_flt = typeof(5.5 % 2.0)",
        Target::PostgreSQL,
    )
    .unwrap();
    assert!(
        mod_nested_pg
            .sql
            .contains(r#"((MOD(CAST(q."status_code" AS BIGINT), CAST($53 AS BIGINT))) = $54)"#),
        "{}",
        mod_nested_pg.sql
    );
    assert!(
        mod_nested_pg
            .sql
            .contains("pg_typeof((MOD(CAST($1 AS BIGINT), CAST($2 AS BIGINT))))"),
        "{}",
        mod_nested_pg.sql
    );
    assert!(
        mod_nested_pg.sql.contains("pg_typeof((SELECT CASE WHEN v.x IS NULL OR v.y IS NULL")
            && mod_nested_pg.sql.contains(
                "FROM (VALUES (CAST($27 AS DOUBLE PRECISION), CAST($28 AS DOUBLE PRECISION))) AS v(x, y))"
            ),
        "{}",
        mod_nested_pg.sql
    );

    let mod_dec_pg = render_query_with_options(
        "from events | project dec_rem = billing.amount % 2, flt_rem = billing.amount % 2.5, int_rem = delivery_attempts % 3, mixed_flt = latency.p99_ms % 2",
        Target::PostgreSQL,
        &Value::Null,
        &Value::Null,
        typed_raw_schema(),
        QueryPolicy::default(),
    )
    .unwrap();
    assert!(
        mod_dec_pg.sql.contains(
            r#"(MOD(CAST(q."billing.amount" AS NUMERIC), CAST($1 AS NUMERIC))) AS "dec_rem""#
        ),
        "{}",
        mod_dec_pg.sql
    );
    assert!(
        mod_dec_pg.sql.contains(
            r#"FROM (VALUES (CAST(q."billing.amount" AS DOUBLE PRECISION), CAST($2 AS DOUBLE PRECISION))) AS v(x, y)) AS "flt_rem""#
        ),
        "{}",
        mod_dec_pg.sql
    );
    assert!(
        mod_dec_pg.sql.contains(
            r#"(MOD(CAST(q."delivery_attempts" AS BIGINT), CAST($3 AS BIGINT))) AS "int_rem""#
        ),
        "{}",
        mod_dec_pg.sql
    );
    assert!(
        mod_dec_pg.sql.contains(
            r#"FROM (VALUES (CAST(q."latency.p99_ms" AS DOUBLE PRECISION), CAST($4 AS DOUBLE PRECISION))) AS v(x, y)) AS "mixed_flt""#
        ),
        "{}",
        mod_dec_pg.sql
    );
    assert_eq!(
        count_placeholders(&mod_dec_pg.sql, Target::PostgreSQL),
        mod_dec_pg.parameters.len()
    );
    assert_eq!(mod_dec_pg.output_schema[0].field_type, ValueType::Decimal);
    assert_eq!(mod_dec_pg.output_schema[1].field_type, ValueType::Float);
    assert_eq!(mod_dec_pg.output_schema[2].field_type, ValueType::Int);
    assert_eq!(mod_dec_pg.output_schema[3].field_type, ValueType::Float);
    assert_eq!(mod_dec_pg.parameters.len(), 4);
    assert_eq!(mod_dec_pg.parameters[0].logical_type, ValueType::Int);
    assert_eq!(mod_dec_pg.parameters[1].logical_type, ValueType::Float);
    assert_eq!(mod_dec_pg.parameters[2].logical_type, ValueType::Int);
    assert_eq!(mod_dec_pg.parameters[3].logical_type, ValueType::Int);

    let round2_pg = render_query(
        "from events | project round(duration_ms, 2)",
        Target::PostgreSQL,
    )
    .unwrap();
    assert!(
        round2_pg
            .sql
            .contains(r#"CAST(ROUND(CAST(q."duration_ms" AS NUMERIC), CAST($1 AS INTEGER)) AS DOUBLE PRECISION)"#),
        "{}",
        round2_pg.sql
    );

    let round1_pg = render_query(
        "from events | project round(duration_ms)",
        Target::PostgreSQL,
    )
    .unwrap();
    assert!(
        round1_pg.sql.contains(r#"ROUND(q."duration_ms")"#),
        "{}",
        round1_pg.sql
    );

    let round2_duck = compile_to_duckdb("from events | project round(duration_ms, 2)").unwrap();
    assert!(
        round2_duck.contains(r#"ROUND(q."duration_ms", 2)"#),
        "{round2_duck}"
    );
    let round2_ch = compile_to_clickhouse("from events | project round(duration_ms, 2)").unwrap();
    assert!(
        round2_ch.contains("ROUND(q.`duration_ms`, 2)"),
        "{round2_ch}"
    );
}

// ── Requirement 8: ClickHouse UTF-8 strlen and substring ────────────────────

#[test]
fn clickhouse_uses_utf8_strlen_and_substring() {
    let query = r#"from events | project len = strlen(message), slice = substring(message, 1, 3)"#;

    let ch = render_query(query, Target::ClickHouse).unwrap();
    assert!(
        ch.sql.contains("lengthUTF8(q.`message`) AS `len`"),
        "{}",
        ch.sql
    );
    assert!(
        ch.sql
            .contains("substringUTF8(q.`message`, {p0:Int64}, {p1:Int64}) AS `slice`"),
        "{}",
        ch.sql
    );

    let duck = render_query(query, Target::DuckDB).unwrap();
    assert!(
        duck.sql.contains(r#"LENGTH(q."message") AS "len""#),
        "{}",
        duck.sql
    );
    assert!(
        duck.sql
            .contains(r#"SUBSTRING(q."message", ?, ?) AS "slice""#),
        "{}",
        duck.sql
    );

    let pg = render_query(query, Target::PostgreSQL).unwrap();
    assert!(
        pg.sql.contains(r#"LENGTH(q."message") AS "len""#),
        "{}",
        pg.sql
    );
    assert!(
        pg.sql.contains(r#"SUBSTR(q."message", $1, $2) AS "slice""#),
        "{}",
        pg.sql
    );
}

// ── Requirement 9: Cross-target parity corpus across all eight fixes ────────

#[test]
fn cross_target_parity_corpus_matches_schema_and_bindings() {
    let queries = [
        r#"from events | where deployment.environment = "prod" and delivery_attempts > 1 | project deployment.environment, delivery_attempts"#,
        r#"from events | summarize total = count(), avg_attempts = avg(delivery_attempts) by deployment.environment | sort total desc"#,
        r#"from events | summarize count() by bin(timestamp, 5m)"#,
        r#"from events | sort timestamp desc | offset 10"#,
        r#"from events | timeseries 15m"#,
        r#"from events | where service startswith "100%_" and service endswith "_v2%""#,
        r#"from events | project ratio = 5 / 2, rem = 5.5 % 2.0, rounded = round(5.555, 2)"#,
        r#"from events | project chars = strlen(message), prefix = substring(message, 1, 4)"#,
    ];

    for query in queries {
        let duckdb = render_query(query, Target::DuckDB)
            .unwrap_or_else(|err| panic!("DuckDB failed for `{query}`: {err}"));
        let clickhouse = render_query(query, Target::ClickHouse)
            .unwrap_or_else(|err| panic!("ClickHouse failed for `{query}`: {err}"));
        let postgres = render_query(query, Target::PostgreSQL)
            .unwrap_or_else(|err| panic!("PostgreSQL failed for `{query}`: {err}"));

        for plan in [&duckdb, &clickhouse, &postgres] {
            assert_eq!(
                count_placeholders(&plan.sql, plan.target),
                plan.parameters.len(),
                "placeholder count mismatch on {:?} for `{query}`: {}",
                plan.target,
                plan.sql
            );
        }

        // Parameter lists must match in count, type, and value across all three dialects.
        assert_eq!(
            duckdb.parameters, clickhouse.parameters,
            "DuckDB vs ClickHouse parameters diverged for `{query}`"
        );
        assert_eq!(
            duckdb.parameters, postgres.parameters,
            "DuckDB vs PostgreSQL parameters diverged for `{query}`"
        );

        // Output column names must match across all three dialects.
        fn names(plan: &lql::CompiledQuery) -> Vec<&str> {
            plan.output_schema.iter().map(|c| c.name.as_str()).collect()
        }
        assert_eq!(
            names(&duckdb),
            names(&clickhouse),
            "DuckDB vs ClickHouse output column names diverged for `{query}`"
        );
        assert_eq!(
            names(&duckdb),
            names(&postgres),
            "DuckDB vs PostgreSQL output column names diverged for `{query}`"
        );

        // Compatibility inlining wrappers must also succeed on all three dialects.
        assert!(
            compile_to_duckdb(query).is_ok(),
            "DuckDB inline failed: {query}"
        );
        assert!(
            compile_to_clickhouse(query).is_ok(),
            "ClickHouse inline failed: {query}"
        );
        assert!(
            compile_to_postgres(query).is_ok(),
            "PostgreSQL inline failed: {query}"
        );
    }
}

#[test]
fn explicit_loza_v1_schema_preserves_collector_object_and_enforces_scope_separately() {
    let explicit_doc = json!({
        "schema_version": "v1",
        "source_revision": "https://github.com/Astraive/loza/spec/schemas/json/event.schema.json",
        "sources": {
            "events": {
                "physical": "events",
                "fields": [
                    { "name": "event_id", "field_type": "string", "nullable": false, "structured": false, "physical": { "column": "event_id", "storage": "projection" } },
                    { "name": "collector", "field_type": "object", "nullable": true, "structured": true, "physical": { "column": "raw", "storage": "raw" } },
                    { "name": "collector.slug", "field_type": "string", "nullable": true, "structured": false, "physical": { "column": "raw", "storage": "raw" } },
                    { "name": "environment", "field_type": "string", "nullable": true, "structured": false, "physical": { "column": "raw", "storage": "raw" } }
                ]
            }
        }
    });
    let schema = Schema::from_document(&explicit_doc, "events").expect("valid explicit schema");

    for target in Target::ALL {
        // User projection preserves Object type on `collector` and String on nested `collector.slug`.
        let proj = render_query_with_options(
            "from events | project event_id, collector, collector.slug",
            target,
            &Value::Null,
            &Value::Null,
            schema.clone(),
            QueryPolicy::default(),
        )
        .unwrap();
        assert_eq!(proj.output_schema[1].name, "collector");
        assert_eq!(proj.output_schema[1].field_type, ValueType::Object);
        assert_eq!(proj.output_schema[2].name, "collector.slug");
        assert_eq!(proj.output_schema[2].field_type, ValueType::String);

        // User-authored `where collector = "col-a"` must fail type checking (Object vs String).
        let err = render_query_with_options(
            r#"from events | where collector = "col-a""#,
            target,
            &Value::Null,
            &Value::Null,
            schema.clone(),
            QueryPolicy::default(),
        )
        .expect_err("user comparison of Object collector with string must fail");
        assert_eq!(err.diagnostics[0].code, "LQL103");

        // Synthetic trusted scope compiles cleanly, binds collector & environment as strings,
        // and still preserves `collector: Object` in user projections.
        let scoped = render_query_with_options(
            "from events | project event_id, collector, collector.slug",
            target,
            &Value::Null,
            &json!({ "collector": "col-a", "environment": "prod" }),
            schema.clone(),
            QueryPolicy::default(),
        )
        .unwrap();
        assert_eq!(scoped.output_schema[1].field_type, ValueType::Object);
        assert_eq!(scoped.output_schema[2].field_type, ValueType::String);
        assert_eq!(scoped.parameters.len(), 2);
        assert_eq!(scoped.parameters[0].value, json!("col-a"));
        assert_eq!(scoped.parameters[0].logical_type, ValueType::String);
        assert_eq!(scoped.parameters[1].value, json!("prod"));
        assert_eq!(scoped.parameters[1].logical_type, ValueType::String);
        assert_eq!(
            count_placeholders(&scoped.sql, target),
            scoped.parameters.len(),
            "{target:?}: {}",
            scoped.sql
        );
    }
}

#[test]
fn clickhouse_group_by_alias_collision_avoids_ambiguity_and_param_duplication() {
    let cases = [
        (
            "from events | extend bin = 5 | summarize count() by bin(timestamp, 5m) | sort bin asc",
            1usize,
            "GROUP BY b.`__lql_g_0`",
        ),
        (
            "from events | extend bin = 5 | where bin > 0 | summarize count() by bin(timestamp, 5m) | sort bin asc",
            3usize,
            "GROUP BY b.`__lql_g_0`",
        ),
        (
            "from events | extend bin = 5 | summarize total = sum(bin), c = count() by bin(timestamp, 5m) | sort bin asc",
            2usize,
            "GROUP BY b.`__lql_g_0`",
        ),
        (
            "from events | extend bin = 5 | where bin > 0 | summarize p50(duration_ms), p95(duration_ms) by bin(timestamp, 5m) | sort bin asc",
            5usize,
            "GROUP BY b.`__lql_g_0`",
        ),
        (
            "from events | extend __lql_g_0 = 5 | summarize total = sum(__lql_g_0), c = count() by bin(timestamp, 5m) | sort bin asc",
            2usize,
            "GROUP BY b.`__lql_g_0_`",
        ),
        (
            "from events | summarize count() by service, level | sort service asc, level asc",
            0usize,
            "GROUP BY q.`service`, q.`level`",
        ),
    ];

    for (query, expected_params, expected_group_by) in cases {
        let clickhouse = render_query(query, Target::ClickHouse)
            .unwrap_or_else(|err| panic!("ClickHouse failed for `{query}`: {err}"));
        assert!(
            clickhouse.sql.contains(expected_group_by),
            "expected `{expected_group_by}` in ClickHouse SQL for `{query}`: {}",
            clickhouse.sql
        );
        assert_eq!(
            clickhouse.parameters.len(),
            expected_params,
            "unexpected parameter count for `{query}`: {:?}",
            clickhouse.parameters
        );
        assert_eq!(
            count_placeholders(&clickhouse.sql, Target::ClickHouse),
            clickhouse.parameters.len(),
            "ClickHouse placeholder/parameter mismatch for `{query}`: {}",
            clickhouse.sql
        );
    }
}
