use lql::{CompiledQuery, QueryPolicy, Schema, Target};
use serde_json::{json, Value};

/// One semantic equivalence test case executed across DuckDB, ClickHouse, and PostgreSQL.
#[derive(Debug, Clone)]
pub struct CorpusCase {
    pub name: &'static str,
    pub lql: &'static str,
    pub parameters: Value,
    pub scope: Value,
    /// True when the query has a deterministic `sort` / `sort by` / `top` stage
    /// so row order must match across engines.
    pub ordered: bool,
    /// Relative/absolute floating-point tolerance for numeric comparisons.
    pub float_tol: f64,
}

impl CorpusCase {
    pub fn simple(name: &'static str, lql: &'static str) -> Self {
        Self {
            name,
            lql,
            parameters: Value::Null,
            scope: Value::Null,
            ordered: false,
            float_tol: 1e-6,
        }
    }

    pub fn ordered(mut self) -> Self {
        self.ordered = true;
        self
    }

    pub fn with_tol(mut self, tol: f64) -> Self {
        self.float_tol = tol;
        self
    }

    pub fn with_params(mut self, parameters: Value) -> Self {
        self.parameters = parameters;
        self
    }

    pub fn with_scope(mut self, scope: Value) -> Self {
        self.scope = scope;
        self
    }

    pub fn compile(&self, target: Target) -> Result<CompiledQuery, String> {
        lql::render_query_with_options(
            self.lql,
            target,
            &self.parameters,
            &self.scope,
            Schema::default_for(target),
            QueryPolicy::default(),
        )
        .map_err(|e| format!("compile '{}' for {:?}: {e}", self.name, target))
    }
}

/// Negative / diagnostic contract case expected to fail with a specific LQL code
/// across all three targets.
#[derive(Debug, Clone)]
pub struct DiagnosticCase {
    pub name: &'static str,
    pub lql: &'static str,
    pub parameters: Value,
    pub policy: QueryPolicy,
    pub expected_code: &'static str,
}

/// Full semantic equivalence corpus covering every pipeline stage, aggregate,
/// scalar function, named parameter, and scope filter in LQL.
pub fn semantic_corpus() -> Vec<CorpusCase> {
    vec![
        // ── Pipeline stages: from, where, project, extend, distinct, sort, limit, offset, top, timeseries ──
        CorpusCase::simple(
            "stage_where_eq_and_project",
            r#"from events | where level = "error" | project event_id, service, level, duration_ms | sort event_id asc"#,
        )
        .ordered(),
        CorpusCase::simple(
            "stage_where_neq_and_or_not",
            r#"from events | where (level = "error" or level = "fatal") and service != "api-gateway" and not (status_code = 200) | project event_id, service, level, status_code | sort event_id asc"#,
        )
        .ordered(),
        CorpusCase::simple(
            "stage_where_numeric_comparisons",
            r#"from events | where duration_ms >= 100 and duration_ms < 5000 and status_code <= 500 and status_code > 200 | project event_id, duration_ms, status_code"#,
        ),
        CorpusCase::simple(
            "stage_where_null_predicates",
            r#"from events | where duration_ms = null or level != null | where incident_id != null | project event_id, incident_id, duration_ms | sort event_id asc"#,
        )
        .ordered(),
        CorpusCase::simple(
            "stage_where_in_and_not_in",
            r#"from events | where service in ("checkout", "payments-svc") and level not in ("debug", "info") | project event_id, service, level"#,
        ),
        CorpusCase::simple(
            "stage_where_between_and_not_between",
            r#"from events | where duration_ms between 100 and 3000 and status_code not between 200 and 299 | project event_id, duration_ms, status_code"#,
        ),
        CorpusCase::simple(
            "stage_where_string_operators",
            r#"from events | where service contains "svc" and path startswith "/api/v1" and http.host endswith ".internal" and message has "handled" | project event_id, service, path, http.host"#,
        ),
        CorpusCase::simple(
            "stage_where_regex_matches_and_not_matches",
            r#"from events | where service matches "^(payments|billing)-svc$" and event not matches "^cache\\." | project event_id, service, event"#,
        ),
        CorpusCase::simple(
            "stage_project_aliases_and_reorder",
            r#"from events | where level = "warn" | project svc = service, dur = duration_ms, id = event_id | sort id asc | limit 15"#,
        )
        .ordered(),
        CorpusCase::simple(
            "stage_extend_and_post_filter",
            r#"from events | where duration_ms != null | extend is_slow = (duration_ms > 5000) | extend dur_sec = to_float(duration_ms) / 1000.0 | where is_slow | project event_id, is_slow, dur_sec | sort event_id asc | limit 20"#,
        )
        .ordered(),
        CorpusCase::simple(
            "stage_distinct_single_and_multi",
            r#"from events | where level != null | distinct service, level"#,
        ),
        CorpusCase::simple(
            "stage_sort_by_multikey_limit_offset",
            r#"from events | where duration_ms != null | project event_id, service, duration_ms | sort service asc, duration_ms desc, event_id asc | limit 10 | offset 5"#,
        )
        .ordered(),
        CorpusCase::simple(
            "stage_take_alias",
            r#"from events | project event_id, service | sort event_id asc | take 12"#,
        )
        .ordered(),
        CorpusCase::simple(
            "stage_top_n_by",
            r#"from events | where duration_ms != null | project event_id, duration_ms | top 10 by duration_ms, event_id"#,
        )
        .ordered(),
        CorpusCase::simple(
            "stage_timeseries_5m",
            r#"from events | where level = "error" | timeseries 5m | sort timestamp asc"#,
        )
        .ordered(),
        CorpusCase::simple(
            "stage_nested_raw_fields",
            r#"from events | where environment = "production" and user.plan = "enterprise" and not isempty(error.message) | project event_id, environment, user.plan, error.code, error.message | sort event_id asc"#,
        )
        .ordered(),
        // ── Aggregates ──
        CorpusCase::simple(
            "agg_global_count_sum_avg_min_max_dcount",
            r#"from events | summarize total = count(), dur_count = count(duration_ms), total_dur = sum(duration_ms), avg_dur = avg(duration_ms), min_dur = min(duration_ms), max_dur = max(duration_ms), uniq_svc = dcount(service)"#,
        ),
        CorpusCase::simple(
            "agg_grouped_with_post_filter_extend_sort",
            r#"from events | where duration_ms != null | summarize cnt = count(), sum_dur = sum(duration_ms), avg_dur = avg(duration_ms), min_dur = min(duration_ms), max_dur = max(duration_ms), uniq_events = dcount(event) by service | where cnt > 5 | extend avg_sec = avg_dur / 1000.0 | sort cnt desc, service asc"#,
        )
        .ordered(),
        // ClickHouse `quantile()` uses an approximate reservoir algorithm while DuckDB/PG
        // use exact `quantile_cont`/`percentile_cont`, so allow a small relative tolerance.
        CorpusCase::simple(
            "agg_percentiles_p50_p95_p99_custom",
            r#"from events | where duration_ms != null | summarize p50_d = p50(duration_ms), p95_d = p95(duration_ms), p99_d = p99(duration_ms), p90_d = percentile(duration_ms, 90) by service | sort service asc"#,
        )
        .ordered()
        .with_tol(0.05),
        CorpusCase::simple(
            "agg_first_and_last_single_value_group",
            r#"from events | where event_id = "evt_00000001" | summarize first_svc = first(service), last_svc = last(service), first_dur = first(duration_ms), last_dur = last(duration_ms)"#,
        ),
        // ── Scalar functions (full FUNCTION_CATALOG coverage) ──
        CorpusCase::simple(
            "fn_string_transforms",
            r#"from events | where isnotempty(message) | project event_id, lo = tolower(service), up = toupper(service), tr = trim(message), len = strlen(service), sub = substring(service, 1, 4), rep = replace(service, "-", "_") | sort event_id asc | limit 15"#,
        )
        .ordered(),
        CorpusCase::simple(
            "fn_isempty_isnotempty_coalesce_if",
            r#"from events | project event_id, empty_msg = isempty(message), non_empty_msg = isnotempty(message), safe_lvl = coalesce(level, "none"), tag = if(status_code >= 500, "5xx", "other") | sort event_id asc | limit 20"#,
        )
        .ordered(),
        CorpusCase::simple(
            "fn_casts_to_string_to_int_to_float",
            r#"from events | where status_code != null and duration_ms != null | project event_id, s = to_string(status_code), i = to_int(duration_ms), f = to_float(duration_ms) | sort event_id asc | limit 15"#,
        )
        .ordered(),
        CorpusCase::simple(
            "fn_math_abs_round_floor_ceil_sqrt_log",
            r#"from events | where duration_ms != null and duration_ms > 0 | project event_id, a = abs(duration_ms - 1000), r = round(to_float(duration_ms) / 10.0), fl = floor(to_float(duration_ms) / 100.0), ce = ceil(to_float(duration_ms) / 100.0), sq = sqrt(duration_ms), lg = log(duration_ms) | sort event_id asc | limit 15"#,
        )
        .ordered()
        .with_tol(1e-5),
        CorpusCase::simple(
            "fn_split_and_array_length",
            r#"from events | project event_id, parts = split(service, "-"), n = array_length(split(service, "-")) | sort event_id asc | limit 15"#,
        )
        .ordered(),
        CorpusCase::simple(
            "fn_bin_timestamp",
            r#"from events | project bucket = bin(timestamp, 10m), event_id | summarize cnt = count() by bucket | sort bucket asc"#,
        )
        .ordered(),
        CorpusCase::simple(
            "fn_now_and_ago_time_bounds",
            r#"from events | where timestamp < now() and timestamp >= ago(3650d) | summarize cnt = count()"#,
        ),
        // ── Named parameters ($param) ──
        CorpusCase::simple(
            "params_bound_filters_and_expressions",
            r#"from events | where service = $svc and duration_ms >= $min_dur and status_code = $code | project event_id, service, duration_ms, status_code | sort event_id asc"#,
        )
        .ordered()
        .with_params(json!({
            "svc": { "type": "string", "value": "checkout" },
            "min_dur": { "type": "int", "value": 100 },
            "code": { "type": "int", "value": 500 }
        })),
        // ── Trusted scope filters (collector, environment) ──
        CorpusCase::simple(
            "scope_filter_on_summarize",
            r#"from events | summarize cnt = count(), avg_dur = avg(duration_ms) by service | sort service asc"#,
        )
        .ordered()
        .with_scope(json!({
            "collector": "tenant-a",
            "environment": "production"
        })),
        CorpusCase::simple(
            "scope_filter_on_project_dropping_scope_cols",
            r#"from events | project event_id, service, duration_ms | sort event_id asc | limit 20"#,
        )
        .ordered()
        .with_scope(json!({
            "collector": "tenant-b",
            "environment": "staging"
        })),
        CorpusCase::simple(
            "scope_filter_on_timeseries",
            r#"from events | timeseries 5m | sort timestamp asc"#,
        )
        .ordered()
        .with_scope(json!({
            "collector": "tenant-a",
            "environment": "production"
        })),
    ]
}

/// Negative & policy contract cases verified across DuckDB, ClickHouse, and PostgreSQL.
pub fn diagnostic_corpus() -> Vec<DiagnosticCase> {
    let restricted_source_policy = QueryPolicy {
        allowed_sources: vec!["traces".to_string()],
        ..Default::default()
    };

    let sensitive_policy = QueryPolicy {
        sensitive_fields: vec!["user.email".to_string()],
        ..Default::default()
    };

    let allowed_fields_policy = QueryPolicy {
        allowed_fields: vec!["service".to_string(), "level".to_string()],
        ..Default::default()
    };

    let complexity_policy = QueryPolicy {
        max_complexity: Some(2),
        ..Default::default()
    };

    let param_limit_policy = QueryPolicy {
        max_parameters: Some(1),
        ..Default::default()
    };

    vec![
        DiagnosticCase {
            name: "unknown_field_lql1002",
            lql: r#"from events | where nonexistent_field = "x""#,
            parameters: Value::Null,
            policy: QueryPolicy::default(),
            expected_code: "LQL1002",
        },
        DiagnosticCase {
            name: "unknown_function_lql1001",
            lql: r#"from events | project bogus_fn(service)"#,
            parameters: Value::Null,
            policy: QueryPolicy::default(),
            expected_code: "LQL1001",
        },
        DiagnosticCase {
            name: "bad_arity_lql1006",
            lql: r#"from events | project tolower(service, level)"#,
            parameters: Value::Null,
            policy: QueryPolicy::default(),
            expected_code: "LQL1006",
        },
        DiagnosticCase {
            name: "use_after_project_lql1002",
            lql: r#"from events | project service | where level = "error""#,
            parameters: Value::Null,
            policy: QueryPolicy::default(),
            expected_code: "LQL1002",
        },
        DiagnosticCase {
            name: "missing_parameter_lql1009",
            lql: r#"from events | where service = $svc"#,
            parameters: json!({}),
            policy: QueryPolicy::default(),
            expected_code: "LQL1009",
        },
        DiagnosticCase {
            name: "unknown_parameter_lql1010",
            lql: r#"from events | where service = "checkout""#,
            parameters: json!({ "extra": { "type": "string", "value": "v" } }),
            policy: QueryPolicy::default(),
            expected_code: "LQL1010",
        },
        DiagnosticCase {
            name: "policy_disallowed_source_lql1100",
            lql: r#"from events | limit 5"#,
            parameters: Value::Null,
            policy: restricted_source_policy,
            expected_code: "LQL1100",
        },
        DiagnosticCase {
            name: "policy_sensitive_field_lql1200",
            lql: r#"from events | project user.email"#,
            parameters: Value::Null,
            policy: sensitive_policy,
            expected_code: "LQL1200",
        },
        DiagnosticCase {
            name: "policy_disallowed_field_lql1201",
            lql: r#"from events | project service, duration_ms"#,
            parameters: Value::Null,
            policy: allowed_fields_policy,
            expected_code: "LQL1201",
        },
        DiagnosticCase {
            name: "policy_max_complexity_lql1204",
            lql: r#"from events | where level = "error" | where service = "checkout" | limit 10"#,
            parameters: Value::Null,
            policy: complexity_policy,
            expected_code: "LQL1204",
        },
        DiagnosticCase {
            name: "policy_max_parameters_lql1202",
            lql: r#"from events | where service = $a and level = $b"#,
            parameters: json!({
                "a": { "type": "string", "value": "checkout" },
                "b": { "type": "string", "value": "error" }
            }),
            policy: param_limit_policy,
            expected_code: "LQL1202",
        },
    ]
}
