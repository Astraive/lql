use crate::escape::{
    escape_string_literal, is_safe_schema_name, quote_identifier, MAX_SCHEMA_FIELDS,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;
/// Bundled canonical LOZA v1 event schema JSON document.
pub const LOZA_V1_SCHEMA_JSON: &str = include_str!("../schemas/loza-v1.json");

/// Metadata for a single field in the Loza event schema.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FieldInfo {
    pub name: String,
    pub field_type: FieldType,
    pub description: String,
    pub is_nested: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum FieldType {
    String,
    Integer,
    Float,
    Decimal,
    Boolean,
    Timestamp,
    Duration,
    Array,
    Object,
    Any,
}

/// The full Loza event schema, used for validation and column mapping.
#[derive(Debug, Clone)]
pub struct Schema {
    pub source: String,
    pub table: String,
    pub columns: HashMap<String, FieldInfo>,
    pub raw_column: String,
    pub ts_column: String,
    nullability: HashMap<String, bool>,
    sensitivity: HashSet<String>,
    physical_columns: HashMap<String, (String, String)>,
    inject_synthetic_columns: bool,
    raw_decrypt_function: Option<String>,
}

impl Schema {
    /// Optional DuckDB scalar function used to decrypt raw JSON payloads before
    /// extracting fields.
    pub fn raw_decrypt_function(&self) -> Option<&str> {
        self.raw_decrypt_function.as_deref()
    }

    /// Whether `schema_columns` should inject legacy synthetic `ts`/`raw` columns.
    pub fn inject_synthetic_columns(&self) -> bool {
        self.inject_synthetic_columns
    }
    /// Physical storage column for a logical field, if explicitly mapped.
    pub fn physical_column(&self, logical: &str) -> Option<&str> {
        self.physical_columns
            .get(logical)
            .map(|(physical, _)| physical.as_str())
    }

    /// Storage mode for an explicitly mapped logical field.
    pub fn physical_storage(&self, logical: &str) -> Option<&str> {
        self.physical_columns
            .get(logical)
            .map(|(_, storage)| storage.as_str())
    }

    /// Create the legacy flat DuckDB schema.
    ///
    /// Prefer [`Schema::loza_v1`] or [`Schema::default_for`] so field definitions
    /// stay aligned with the canonical `schemas/loza-v1.json` contract.
    #[deprecated(note = "use Schema::loza_v1 or Schema::default_for")]
    pub fn duckdb_default() -> Self {
        let mut columns = HashMap::new();
        let fields = vec![
            ("event_id", FieldType::String, "Unique event identifier"),
            ("timestamp", FieldType::Timestamp, "Event timestamp"),
            ("service", FieldType::String, "Service name"),
            ("version", FieldType::String, "Service version"),
            ("environment", FieldType::String, "Deployment environment"),
            ("collector", FieldType::String, "Collector scope"),
            ("attrs", FieldType::Object, "Structured dynamic attributes"),
            ("event", FieldType::String, "Event name"),
            ("kind", FieldType::String, "Event kind (event, log, metric, span)"),
            ("level", FieldType::String, "Log level (debug, info, notice, warn, error, fatal)"),
            ("outcome", FieldType::String, "Event outcome (success, error, partial, abandoned, retried, cancelled, timeout, skipped, rejected, quarantined, unknown)"),
            ("message", FieldType::String, "Human-readable message"),
            ("error_code", FieldType::String, "Error code"),
            ("error_type", FieldType::String, "Error type"),
            ("error_message", FieldType::String, "Error message"),
            ("duration_ms", FieldType::Float, "Duration in milliseconds"),
            ("started_at", FieldType::Timestamp, "Event start time"),
            ("finished_at", FieldType::Timestamp, "Event finish time"),
            ("event_state", FieldType::String, "Lifecycle state"),
            ("request_id", FieldType::String, "Request identifier"),
            ("trace_id", FieldType::String, "Distributed trace identifier"),
            ("span_id", FieldType::String, "Span identifier"),
            ("incident_id", FieldType::String, "Incident identifier"),
            ("method", FieldType::String, "HTTP method"),
            ("path", FieldType::String, "HTTP path"),
            ("route", FieldType::String, "HTTP route"),
            ("status_code", FieldType::Integer, "HTTP status code"),
            ("user_agent", FieldType::String, "User agent string"),
            ("http_status", FieldType::Integer, "HTTP status"),
            ("region", FieldType::String, "Deployment region"),
            ("host", FieldType::String, "Host name"),
            ("release", FieldType::String, "Release identifier"),
            ("deployment_id", FieldType::String, "Deployment identifier"),
            ("sdk_name", FieldType::String, "SDK name"),
            ("sdk_version", FieldType::String, "SDK version"),
            ("schema_version", FieldType::String, "Event schema version"),
            ("event_version", FieldType::String, "Event version"),
        ];

        for (name, ft, desc) in fields {
            columns.insert(
                name.to_string(),
                FieldInfo {
                    name: name.to_string(),
                    field_type: ft,
                    description: desc.to_string(),
                    is_nested: false,
                },
            );
        }

        Schema {
            source: "events".to_string(),
            table: "events".to_string(),
            nullability: columns.keys().map(|name| (name.clone(), true)).collect(),
            sensitivity: HashSet::new(),
            physical_columns: HashMap::new(),
            columns,
            raw_column: "raw".to_string(),
            ts_column: "timestamp".to_string(),
            inject_synthetic_columns: true,
            raw_decrypt_function: None,
        }
    }

    /// Load a versioned schema document for one declared logical source.
    pub fn from_document(document: &Value, source: &str) -> Result<Self, String> {
        let version = document
            .get("schema_version")
            .and_then(Value::as_str)
            .ok_or_else(|| "schema_version is required".to_string())?;
        if version != "v1" {
            return Err(format!("unsupported schema_version '{version}'"));
        }
        let source_document = document
            .get("sources")
            .and_then(Value::as_object)
            .and_then(|sources| sources.get(source))
            .and_then(Value::as_object)
            .ok_or_else(|| format!("source '{source}' is not declared"))?;
        let table = source_document
            .get("physical")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("source '{source}' physical table is required"))?;
        if !is_safe_schema_name(table) {
            return Err(format!(
                "source '{source}' has an unsafe physical table name"
            ));
        }
        let raw_decrypt_function = match source_document.get("raw_decrypt_function") {
            None | Some(Value::Null) => None,
            Some(Value::String(name)) => {
                if !is_valid_ident(name) || !is_safe_schema_name(name) {
                    return Err(format!(
                        "source '{source}' has an invalid raw_decrypt_function '{name}'"
                    ));
                }
                Some(name.to_string())
            }
            Some(_) => {
                return Err(format!(
                    "source '{source}' raw_decrypt_function must be a string"
                ));
            }
        };
        let fields = source_document
            .get("fields")
            .and_then(Value::as_array)
            .ok_or_else(|| format!("source '{source}' fields are required"))?;
        if fields.len() > MAX_SCHEMA_FIELDS {
            return Err(format!(
                "source '{source}' has too many fields (limit {MAX_SCHEMA_FIELDS})"
            ));
        }
        let mut columns = HashMap::with_capacity(fields.len());
        let mut nullability = HashMap::with_capacity(fields.len());
        let mut sensitivity = HashSet::new();
        let mut physical_columns = HashMap::with_capacity(fields.len());
        let mut raw_column = String::new();
        for field in fields {
            let name = field
                .get("name")
                .and_then(Value::as_str)
                .ok_or_else(|| "schema field name is required".to_string())?;
            if !is_valid_field_name(name) {
                return Err(format!("invalid schema field name '{name}'"));
            }
            if !is_safe_schema_name(name) {
                return Err(format!("schema field name {name:?} is not allowed"));
            }
            if columns.contains_key(name) {
                return Err(format!("duplicate schema field '{name}'"));
            }
            let field_type_name = field
                .get("field_type")
                .and_then(Value::as_str)
                .ok_or_else(|| format!("schema field '{name}' type is required"))?;
            let field_type = parse_field_type(field_type_name)?;
            let physical = field
                .get("physical")
                .and_then(Value::as_object)
                .ok_or_else(|| format!("schema field '{name}' physical mapping is required"))?;
            let physical_column = physical
                .get("column")
                .and_then(Value::as_str)
                .ok_or_else(|| format!("schema field '{name}' physical column is required"))?;
            if !is_valid_ident(physical_column) {
                return Err(format!(
                    "invalid physical column '{physical_column}' for schema field '{name}'"
                ));
            }
            if !is_safe_schema_name(physical_column) {
                return Err(format!(
                    "schema field {name:?} has an unsafe physical column name"
                ));
            }
            let storage = physical
                .get("storage")
                .and_then(Value::as_str)
                .ok_or_else(|| format!("schema field '{name}' storage is required"))?;
            if !matches!(storage, "raw" | "projection") {
                return Err(format!(
                    "schema field '{name}' has unsupported storage '{storage}'"
                ));
            }
            if storage == "raw" {
                raw_column = physical_column.to_string();
            }
            let nullable = field
                .get("nullable")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let field_sensitivity = field
                .get("sensitivity")
                .and_then(Value::as_str)
                .unwrap_or("public");
            if field_sensitivity != "public" {
                sensitivity.insert(name.to_string());
            }
            nullability.insert(name.to_string(), nullable);
            physical_columns.insert(
                name.to_string(),
                (physical_column.to_string(), storage.to_string()),
            );
            let is_nested = field
                .get("structured")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            columns.insert(
                name.to_string(),
                FieldInfo {
                    name: name.to_string(),
                    field_type,
                    description: field
                        .get("description")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    is_nested,
                },
            );
        }
        let ts_column = match source_document.get("ts_column") {
            Some(Value::Null) | None => {
                if columns.contains_key("ts") {
                    "ts".to_string()
                } else {
                    String::new()
                }
            }
            Some(value) => {
                let ts_col = value
                    .as_str()
                    .ok_or_else(|| format!("source '{source}' ts_column must be a string"))?;
                if !is_valid_ident(ts_col) {
                    return Err(format!(
                        "source '{source}' has an invalid ts_column '{ts_col}'"
                    ));
                }
                if !is_safe_schema_name(ts_col) {
                    return Err(format!("source '{source}' has an unsafe ts_column name"));
                }
                ts_col.to_string()
            }
        };
        Ok(Self {
            source: source.to_string(),
            table: table.to_string(),
            columns,
            raw_column,
            ts_column,
            nullability,
            sensitivity,
            physical_columns,
            inject_synthetic_columns: false,
            raw_decrypt_function,
        })
    }

    /// Borrow the cached bundled revisioned LOZA schema for a target.
    pub fn loza_v1_ref(target: crate::compiler::Target) -> &'static Self {
        match target {
            crate::compiler::Target::ClickHouse | crate::compiler::Target::PostgreSQL => {
                bundled_loza_v1_loza_events()
            }
            crate::compiler::Target::DuckDB => bundled_loza_v1_events(),
        }
    }

    /// Load the bundled revisioned LOZA schema for a target.
    pub fn loza_v1(target: crate::compiler::Target) -> Self {
        Self::loza_v1_ref(target).clone()
    }

    /// Borrow the canonical default schema for a target.
    ///
    /// Every public entry point (WASM, CLI, RPC and the compatibility wrappers)
    /// must use this single default so query validity does not depend on which
    /// interface a caller happens to use.
    pub fn default_ref(target: crate::compiler::Target) -> &'static Self {
        Self::loza_v1_ref(target)
    }

    /// Canonical default schema for a target.
    ///
    /// Every public entry point (WASM, CLI, RPC and the compatibility wrappers)
    /// must use this single default so query validity does not depend on which
    /// interface a caller happens to use.
    pub fn default_for(target: crate::compiler::Target) -> Self {
        Self::default_ref(target).clone()
    }

    /// Create the legacy flat ClickHouse schema.
    ///
    /// Prefer [`Schema::loza_v1`] or [`Schema::default_for`] so field definitions
    /// stay aligned with the canonical `schemas/loza-v1.json` contract.
    #[deprecated(note = "use Schema::loza_v1 or Schema::default_for")]
    #[allow(deprecated)]
    pub fn clickhouse_default() -> Self {
        let mut schema = Self::duckdb_default();
        schema.table = "loza_events".to_string();
        schema.ts_column = "timestamp".to_string();
        schema.raw_column = "raw".to_string();
        schema
    }

    /// Check if a field name exists in the schema.
    pub fn has_field(&self, name: &str) -> bool {
        self.columns.contains_key(name)
    }

    pub fn nullable(&self, name: &str) -> bool {
        self.nullability.get(name).copied().unwrap_or(true)
    }

    pub fn is_sensitive(&self, name: &str) -> bool {
        self.sensitivity
            .iter()
            .any(|field| field_paths_overlap(name, field))
    }

    pub fn has_sensitive_fields(&self) -> bool {
        !self.sensitivity.is_empty()
    }

    /// Get the SQL expression for a field. Identifiers are quoted and field
    /// names are escaped with the shared dialect-aware helpers so that a
    /// client-supplied name can never break out of its SQL literal.
    pub fn column_expr(&self, field: &str, target: crate::compiler::Target) -> String {
        self.field_sql_expr(field, target, false)
    }

    /// Get the table-qualified SQL expression for a field. Qualifying the
    /// physical column with its table identifier prevents DuckDB from binding
    /// an unqualified `raw` reference inside a SELECT list to a later `AS "raw"`
    /// alias.
    pub fn qualified_column_expr(&self, field: &str, target: crate::compiler::Target) -> String {
        self.field_sql_expr(field, target, true)
    }

    fn field_sql_expr(
        &self,
        field: &str,
        target: crate::compiler::Target,
        qualify_table: bool,
    ) -> String {
        use crate::compiler::Target;
        let (column, storage) = self
            .physical_columns
            .get(field)
            .map(|(column, storage)| (column.as_str(), storage.as_str()))
            .unwrap_or((self.raw_column.as_str(), "raw"));
        let column_sql = if qualify_table {
            format!(
                "{}.{}",
                quote_identifier(&self.table, target),
                quote_identifier(column, target)
            )
        } else {
            quote_identifier(column, target)
        };
        if storage == "projection" {
            return column_sql;
        }
        let field_type = self
            .columns
            .get(field)
            .map(|info| &info.field_type)
            .unwrap_or(&FieldType::String);
        let segments: Vec<String> = field
            .split('.')
            .map(|segment| escape_string_literal(segment, target))
            .collect();
        match target {
            Target::DuckDB => {
                let raw_expr = match self.raw_decrypt_function.as_deref() {
                    Some(decrypt_fn) => format!("{decrypt_fn}({column_sql})"),
                    None => column_sql,
                };
                duckdb_raw_expr(&raw_expr, &segments, field_type)
            }
            Target::ClickHouse => clickhouse_raw_expr(&column_sql, &segments, field_type),
            Target::PostgreSQL => postgres_raw_expr(&column_sql, &segments, field_type),
        }
    }

    /// Return all known field names for autocomplete/validation.
    pub fn field_names(&self) -> Vec<&str> {
        self.columns.keys().map(|s| s.as_str()).collect()
    }
}

fn duckdb_raw_expr(column: &str, segments: &[String], field_type: &FieldType) -> String {
    let path = format!("$.{}", segments.join("."));
    let text_expr = format!("json_extract_string({column}, '{path}')");
    let json_expr = format!("json_extract({column}, '{path}')");
    match field_type {
        FieldType::String | FieldType::Any => text_expr,
        FieldType::Integer => format!(
            "CASE WHEN json_type({json_expr}) IN ('BIGINT', 'UBIGINT') THEN TRY_CAST({text_expr} AS BIGINT) END"
        ),
        FieldType::Float => format!(
            "CASE WHEN json_type({json_expr}) IN ('BIGINT', 'UBIGINT', 'DOUBLE') THEN TRY_CAST({text_expr} AS DOUBLE) END"
        ),
        FieldType::Decimal => format!(
            "CASE WHEN json_type({json_expr}) IN ('BIGINT', 'UBIGINT', 'DOUBLE') THEN TRY_CAST({text_expr} AS DECIMAL(38, 9)) END"
        ),
        FieldType::Boolean => format!(
            "CASE WHEN json_type({json_expr}) = 'BOOLEAN' THEN TRY_CAST({text_expr} AS BOOLEAN) END"
        ),
        FieldType::Timestamp => format!(
            "CASE WHEN json_type({json_expr}) = 'VARCHAR' THEN TRY_CAST({text_expr} AS TIMESTAMPTZ) END"
        ),
        FieldType::Duration => format!(
            "CASE WHEN json_type({json_expr}) = 'VARCHAR' THEN TRY_CAST({text_expr} AS INTERVAL) END"
        ),
        FieldType::Array => format!(
            "CASE WHEN json_type({json_expr}) = 'ARRAY' THEN TRY_CAST({json_expr} AS VARCHAR[]) END"
        ),
        FieldType::Object => {
            format!("CASE WHEN json_type({json_expr}) = 'OBJECT' THEN {json_expr} END")
        }
    }
}

fn clickhouse_raw_expr(column: &str, segments: &[String], field_type: &FieldType) -> String {
    let args = segments
        .iter()
        .map(|segment| format!("'{segment}'"))
        .collect::<Vec<_>>()
        .join(", ");
    match field_type {
        FieldType::String => format!("JSONExtract({column}, {args}, 'Nullable(String)')"),
        FieldType::Integer => format!(
            "if(JSONType({column}, {args}) = 'Int64', JSONExtract({column}, {args}, 'Nullable(Int64)'), NULL)"
        ),
        FieldType::Float => format!(
            "if(JSONType({column}, {args}) IN ('Int64', 'UInt64', 'Double'), toFloat64OrNull(JSONExtractRaw({column}, {args})), NULL)"
        ),
        FieldType::Decimal => format!(
            "if(JSONType({column}, {args}) IN ('Int64', 'UInt64', 'Double'), toDecimal128OrNull(JSONExtractRaw({column}, {args}), 9), NULL)"
        ),
        FieldType::Boolean => format!(
            "if(JSONType({column}, {args}) = 'Bool', JSONExtract({column}, {args}, 'Nullable(Bool)'), NULL)"
        ),
        FieldType::Timestamp => format!(
            "if(JSONType({column}, {args}) = 'String', parseDateTime64BestEffortOrNull(JSONExtractString({column}, {args}), 3), NULL)"
        ),
        FieldType::Duration => {
            let s = format!("JSONExtractString({column}, {args})");
            let num = format!(
                "toFloat64OrNull(extract({s}, '^([+-]?[0-9]{{1,12}}(?:\\\\.[0-9]+)?) *(?:ms|milliseconds?|s|sec|seconds?|m|min|minutes?|h|hours?|d|days?|w|weeks?)$'))"
            );
            let unit = format!(
                "extract({s}, '^[+-]?[0-9]{{1,12}}(?:\\\\.[0-9]+)? *(ms|milliseconds?|s|sec|seconds?|m|min|minutes?|h|hours?|d|days?|w|weeks?)$')"
            );
            format!(
                "toIntervalMillisecond(if(JSONType({column}, {args}) = 'String', CAST(round({num} * multiIf({unit} IN ('ms', 'millisecond', 'milliseconds'), 1.0, {unit} IN ('s', 'sec', 'second', 'seconds'), 1000.0, {unit} IN ('m', 'min', 'minute', 'minutes'), 60000.0, {unit} IN ('h', 'hour', 'hours'), 3600000.0, {unit} IN ('d', 'day', 'days'), 86400000.0, {unit} IN ('w', 'week', 'weeks'), 604800000.0, NULL)) AS Nullable(Int64)), CAST(NULL AS Nullable(Int64))))"
            )
        }
        FieldType::Array => {
            format!("if(JSONType({column}, {args}) = 'Array', JSONExtractRaw({column}, {args}), NULL)")
        }
        FieldType::Object => {
            format!("if(JSONType({column}, {args}) = 'Object', JSONExtractRaw({column}, {args}), NULL)")
        }
        FieldType::Any => format!(
            "multiIf(NOT JSONHas({column}, {args}) OR JSONType({column}, {args}) = 'Null', NULL, JSONType({column}, {args}) = 'String', JSONExtractString({column}, {args}), JSONExtractRaw({column}, {args}))"
        ),
    }
}

fn postgres_raw_expr(column: &str, segments: &[String], field_type: &FieldType) -> String {
    let jsonb_path = segments
        .iter()
        .fold(format!("{column}::jsonb"), |acc, segment| {
            format!("{acc} -> '{segment}'")
        });
    let json_path = segments
        .iter()
        .fold(format!("{column}::json"), |acc, segment| {
            format!("{acc} -> '{segment}'")
        });
    let text_path = match segments.split_last() {
        Some((last, init)) => {
            let prefix = init
                .iter()
                .fold(format!("{column}::jsonb"), |acc, segment| {
                    format!("{acc} -> '{segment}'")
                });
            format!("({prefix} ->> '{last}')")
        }
        None => format!("({column}::jsonb ->> '')"),
    };
    let json_text_path = match segments.split_last() {
        Some((last, init)) => {
            let prefix = init.iter().fold(format!("{column}::json"), |acc, segment| {
                format!("{acc} -> '{segment}'")
            });
            format!("({prefix} ->> '{last}')")
        }
        None => format!("({column}::json ->> '')"),
    };
    match field_type {
        FieldType::String => text_path,
        FieldType::Any => json_text_path,
        FieldType::Integer => format!(
            "CASE WHEN jsonb_typeof({jsonb_path}) = 'number' AND {text_path} ~ '^-?[0-9]{{1,19}}$' THEN CASE WHEN ({text_path})::numeric BETWEEN -9223372036854775808 AND 9223372036854775807 THEN ({text_path})::bigint END END"
        ),
        FieldType::Float => format!(
            "CASE WHEN jsonb_typeof({jsonb_path}) = 'number' AND {text_path} !~ '[eE][+-]?[0-9]{{4,}}' THEN CASE WHEN ABS(({text_path})::numeric) <= 1.7976931348623157e308 THEN ({text_path})::float8 END END"
        ),
        FieldType::Decimal => format!(
            "CASE WHEN jsonb_typeof({jsonb_path}) = 'number' THEN ({text_path})::numeric END"
        ),
        FieldType::Boolean => format!(
            "CASE WHEN jsonb_typeof({jsonb_path}) = 'boolean' THEN {text_path}::boolean END"
        ),
        FieldType::Timestamp => format!(
            "CASE WHEN jsonb_typeof({jsonb_path}) = 'string' AND {text_path} ~ '^(000[1-9]|00[1-9][0-9]|0[1-9][0-9]{{2}}|[1-9][0-9]{{3}})-(0[1-9]|1[0-2])-(0[1-9]|[12][0-9]|3[01])([T ]([01][0-9]|2[0-3]):[0-5][0-9]:[0-5][0-9](\\.[0-9]+)?(Z|[+-](0[0-9]|1[0-5]):?[0-5][0-9])?)?$' THEN CASE WHEN substr({text_path}, 9, 2)::int <= CASE WHEN substr({text_path}, 6, 2)::int IN (4, 6, 9, 11) THEN 30 WHEN substr({text_path}, 6, 2)::int = 2 THEN CASE WHEN (substr({text_path}, 1, 4)::int % 4 = 0 AND substr({text_path}, 1, 4)::int % 100 != 0) OR (substr({text_path}, 1, 4)::int % 400 = 0) THEN 29 ELSE 28 END ELSE 31 END THEN {text_path}::timestamptz END END"
        ),
        FieldType::Duration => format!(
            "CASE WHEN jsonb_typeof({jsonb_path}) = 'string' AND {text_path} ~ '^[+-]?[0-9]{{1,12}}(\\.[0-9]+)? *(ms|milliseconds?|s|sec|seconds?|m|min|minutes?|h|hours?|d|days?|w|weeks?)$' THEN {text_path}::interval END"
        ),
        FieldType::Array => format!(
            "CASE WHEN json_typeof({json_path}) = 'array' THEN (SELECT COALESCE(array_agg(CASE WHEN json_typeof(__lql_el) = 'string' THEN __lql_el #>> '{{}}' WHEN json_typeof(__lql_el) = 'null' THEN NULL ELSE __lql_el::text END ORDER BY __lql_ord), ARRAY[]::text[]) FROM json_array_elements({json_path}) WITH ORDINALITY AS __lql_arr(__lql_el, __lql_ord)) END"
        ),
        FieldType::Object => format!(
            "CASE WHEN json_typeof({json_path}) = 'object' THEN ({json_path})::text END"
        ),
    }
}

fn bundled_loza_v1_events() -> &'static Schema {
    static SCHEMA: OnceLock<Schema> = OnceLock::new();
    SCHEMA.get_or_init(|| {
        let document: Value =
            serde_json::from_str(LOZA_V1_SCHEMA_JSON).expect("valid bundled LOZA schema");
        Schema::from_document(&document, "events").expect("valid bundled LOZA events schema")
    })
}

fn bundled_loza_v1_loza_events() -> &'static Schema {
    static SCHEMA: OnceLock<Schema> = OnceLock::new();
    SCHEMA.get_or_init(|| {
        let mut schema = bundled_loza_v1_events().clone();
        schema.table = "loza_events".to_string();
        schema
    })
}

/// Returns true when two dot-delimited field paths are identical or one is a
/// parent/child path of the other (e.g. `user` and `user.email`), without
/// matching unrelated shared prefixes (e.g. `user` and `user_id`).
pub(crate) fn field_paths_overlap(a: &str, b: &str) -> bool {
    a == b
        || a.strip_prefix(b).is_some_and(|rest| rest.starts_with('.'))
        || b.strip_prefix(a).is_some_and(|rest| rest.starts_with('.'))
}

fn parse_field_type(name: &str) -> Result<FieldType, String> {
    match name {
        "string" => Ok(FieldType::String),
        "int" => Ok(FieldType::Integer),
        "float" => Ok(FieldType::Float),
        "decimal" | "numeric" => Ok(FieldType::Decimal),
        "bool" => Ok(FieldType::Boolean),
        "timestamp" => Ok(FieldType::Timestamp),
        "duration" => Ok(FieldType::Duration),
        "object" => Ok(FieldType::Object),
        "array<dynamic>" | "array" => Ok(FieldType::Array),
        "dynamic" | "any" => Ok(FieldType::Any),
        other => Err(format!("unsupported schema field type '{other}'")),
    }
}

/// Strict SQL identifier: an ASCII letter or underscore followed by ASCII
/// letters, digits, or underscores. Rejects quotes, backslashes, whitespace
/// and anything else that could alter generated SQL.
fn is_valid_ident(value: &str) -> bool {
    let mut chars = value.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphabetic() || first == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// JSON path field name: one or more dot-separated strict identifiers.
fn is_valid_field_name(value: &str) -> bool {
    !value.is_empty() && value.split('.').all(is_valid_ident)
}

#[cfg(test)]
#[allow(deprecated)]
mod tests {
    use super::*;

    #[test]
    fn default_schema_has_core_fields() {
        let schema = Schema::duckdb_default();
        assert!(schema.has_field("event_id"));
        assert!(schema.has_field("service"));
        assert!(schema.has_field("level"));
        assert!(schema.has_field("duration_ms"));
        assert!(schema.has_field("trace_id"));
        assert!(!schema.has_field("nonexistent"));
    }

    #[test]
    fn column_expr_duckdb() {
        let schema = Schema::duckdb_default();
        let expr = schema.column_expr("service", crate::compiler::Target::DuckDB);
        assert_eq!(expr, "json_extract_string(\"raw\", '$.service')");
    }

    #[test]
    fn column_expr_clickhouse() {
        let schema = Schema::clickhouse_default();
        let expr = schema.column_expr("service", crate::compiler::Target::ClickHouse);
        assert_eq!(expr, "JSONExtract(`raw`, 'service', 'Nullable(String)')");
    }

    #[test]
    fn column_expr_escapes_field_payloads_for_every_dialect() {
        let schema = Schema::duckdb_default();
        let payload = "x' OR 1=1 --";
        assert_eq!(
            schema.column_expr(payload, crate::compiler::Target::DuckDB),
            "json_extract_string(\"raw\", '$.x'' OR 1=1 --')"
        );
        assert_eq!(
            schema.column_expr(payload, crate::compiler::Target::ClickHouse),
            "JSONExtract(`raw`, 'x\\' OR 1=1 --', 'Nullable(String)')"
        );
        assert_eq!(
            schema.column_expr(payload, crate::compiler::Target::PostgreSQL),
            "(\"raw\"::jsonb ->> 'x'' OR 1=1 --')"
        );
    }

    #[test]
    fn column_expr_splits_nested_paths_for_every_dialect() {
        let schema = Schema::loza_v1(crate::compiler::Target::DuckDB);
        assert_eq!(
            schema.column_expr("deployment.environment", crate::compiler::Target::DuckDB),
            "json_extract_string(\"raw\", '$.deployment.environment')"
        );
        assert_eq!(
            schema.column_expr(
                "deployment.environment",
                crate::compiler::Target::ClickHouse
            ),
            "JSONExtract(`raw`, 'deployment', 'environment', 'Nullable(String)')"
        );
        assert_eq!(
            schema.column_expr(
                "deployment.environment",
                crate::compiler::Target::PostgreSQL
            ),
            "(\"raw\"::jsonb -> 'deployment' ->> 'environment')"
        );
    }

    #[test]
    fn column_expr_emits_typed_extraction_for_every_field_type() {
        let document = serde_json::json!({
            "schema_version": "v1",
            "sources": {
                "events": {
                    "physical": "events",
                    "fields": [
                        { "name": "f_str", "field_type": "string", "physical": { "column": "raw", "storage": "raw" } },
                        { "name": "f_int", "field_type": "int", "physical": { "column": "raw", "storage": "raw" } },
                        { "name": "f_float", "field_type": "float", "physical": { "column": "raw", "storage": "raw" } },
                        { "name": "f_dec", "field_type": "decimal", "physical": { "column": "raw", "storage": "raw" } },
                        { "name": "nested.f_bool", "field_type": "bool", "physical": { "column": "raw", "storage": "raw" } },
                        { "name": "f_ts", "field_type": "timestamp", "physical": { "column": "raw", "storage": "raw" } },
                        { "name": "f_dur", "field_type": "duration", "physical": { "column": "raw", "storage": "raw" } },
                        { "name": "f_arr", "field_type": "array<dynamic>", "physical": { "column": "raw", "storage": "raw" } },
                        { "name": "f_obj", "field_type": "object", "physical": { "column": "raw", "storage": "raw" } },
                        { "name": "f_any", "field_type": "dynamic", "physical": { "column": "raw", "storage": "raw" } }
                    ]
                }
            }
        });
        let schema = Schema::from_document(&document, "events").expect("valid schema");

        // DuckDB
        assert_eq!(
            schema.column_expr("f_str", crate::compiler::Target::DuckDB),
            "json_extract_string(\"raw\", '$.f_str')"
        );
        assert_eq!(
            schema.column_expr("f_int", crate::compiler::Target::DuckDB),
            "CASE WHEN json_type(json_extract(\"raw\", '$.f_int')) IN ('BIGINT', 'UBIGINT') THEN TRY_CAST(json_extract_string(\"raw\", '$.f_int') AS BIGINT) END"
        );
        assert_eq!(
            schema.column_expr("f_float", crate::compiler::Target::DuckDB),
            "CASE WHEN json_type(json_extract(\"raw\", '$.f_float')) IN ('BIGINT', 'UBIGINT', 'DOUBLE') THEN TRY_CAST(json_extract_string(\"raw\", '$.f_float') AS DOUBLE) END"
        );
        assert_eq!(
            schema.column_expr("f_dec", crate::compiler::Target::DuckDB),
            "CASE WHEN json_type(json_extract(\"raw\", '$.f_dec')) IN ('BIGINT', 'UBIGINT', 'DOUBLE') THEN TRY_CAST(json_extract_string(\"raw\", '$.f_dec') AS DECIMAL(38, 9)) END"
        );
        assert_eq!(
            schema.column_expr("nested.f_bool", crate::compiler::Target::DuckDB),
            "CASE WHEN json_type(json_extract(\"raw\", '$.nested.f_bool')) = 'BOOLEAN' THEN TRY_CAST(json_extract_string(\"raw\", '$.nested.f_bool') AS BOOLEAN) END"
        );
        assert_eq!(
            schema.column_expr("f_ts", crate::compiler::Target::DuckDB),
            "CASE WHEN json_type(json_extract(\"raw\", '$.f_ts')) = 'VARCHAR' THEN TRY_CAST(json_extract_string(\"raw\", '$.f_ts') AS TIMESTAMPTZ) END"
        );
        assert_eq!(
            schema.column_expr("f_dur", crate::compiler::Target::DuckDB),
            "CASE WHEN json_type(json_extract(\"raw\", '$.f_dur')) = 'VARCHAR' THEN TRY_CAST(json_extract_string(\"raw\", '$.f_dur') AS INTERVAL) END"
        );
        assert_eq!(
            schema.column_expr("f_arr", crate::compiler::Target::DuckDB),
            "CASE WHEN json_type(json_extract(\"raw\", '$.f_arr')) = 'ARRAY' THEN TRY_CAST(json_extract(\"raw\", '$.f_arr') AS VARCHAR[]) END"
        );
        assert_eq!(
            schema.column_expr("f_obj", crate::compiler::Target::DuckDB),
            "CASE WHEN json_type(json_extract(\"raw\", '$.f_obj')) = 'OBJECT' THEN json_extract(\"raw\", '$.f_obj') END"
        );
        assert_eq!(
            schema.column_expr("f_any", crate::compiler::Target::DuckDB),
            "json_extract_string(\"raw\", '$.f_any')"
        );

        // ClickHouse
        assert_eq!(
            schema.column_expr("f_str", crate::compiler::Target::ClickHouse),
            "JSONExtract(`raw`, 'f_str', 'Nullable(String)')"
        );
        assert_eq!(
            schema.column_expr("f_int", crate::compiler::Target::ClickHouse),
            "if(JSONType(`raw`, 'f_int') = 'Int64', JSONExtract(`raw`, 'f_int', 'Nullable(Int64)'), NULL)"
        );
        assert_eq!(
            schema.column_expr("f_float", crate::compiler::Target::ClickHouse),
            "if(JSONType(`raw`, 'f_float') IN ('Int64', 'UInt64', 'Double'), toFloat64OrNull(JSONExtractRaw(`raw`, 'f_float')), NULL)"
        );
        assert_eq!(
            schema.column_expr("f_dec", crate::compiler::Target::ClickHouse),
            "if(JSONType(`raw`, 'f_dec') IN ('Int64', 'UInt64', 'Double'), toDecimal128OrNull(JSONExtractRaw(`raw`, 'f_dec'), 9), NULL)"
        );
        assert_eq!(
            schema.column_expr("nested.f_bool", crate::compiler::Target::ClickHouse),
            "if(JSONType(`raw`, 'nested', 'f_bool') = 'Bool', JSONExtract(`raw`, 'nested', 'f_bool', 'Nullable(Bool)'), NULL)"
        );
        assert_eq!(
            schema.column_expr("f_ts", crate::compiler::Target::ClickHouse),
            "if(JSONType(`raw`, 'f_ts') = 'String', parseDateTime64BestEffortOrNull(JSONExtractString(`raw`, 'f_ts'), 3), NULL)"
        );
        let ch_dur = schema.column_expr("f_dur", crate::compiler::Target::ClickHouse);
        assert!(
            ch_dur.starts_with("toIntervalMillisecond(if(JSONType(`raw`, 'f_dur') = 'String',"),
            "{ch_dur}"
        );
        assert_eq!(
            schema.column_expr("f_arr", crate::compiler::Target::ClickHouse),
            "if(JSONType(`raw`, 'f_arr') = 'Array', JSONExtractRaw(`raw`, 'f_arr'), NULL)"
        );
        assert_eq!(
            schema.column_expr("f_obj", crate::compiler::Target::ClickHouse),
            "if(JSONType(`raw`, 'f_obj') = 'Object', JSONExtractRaw(`raw`, 'f_obj'), NULL)"
        );
        assert_eq!(
            schema.column_expr("f_any", crate::compiler::Target::ClickHouse),
            "multiIf(NOT JSONHas(`raw`, 'f_any') OR JSONType(`raw`, 'f_any') = 'Null', NULL, JSONType(`raw`, 'f_any') = 'String', JSONExtractString(`raw`, 'f_any'), JSONExtractRaw(`raw`, 'f_any'))"
        );

        // PostgreSQL
        assert_eq!(
            schema.column_expr("f_str", crate::compiler::Target::PostgreSQL),
            "(\"raw\"::jsonb ->> 'f_str')"
        );
        assert_eq!(
            schema.column_expr("f_int", crate::compiler::Target::PostgreSQL),
            "CASE WHEN jsonb_typeof(\"raw\"::jsonb -> 'f_int') = 'number' AND (\"raw\"::jsonb ->> 'f_int') ~ '^-?[0-9]{1,19}$' THEN CASE WHEN ((\"raw\"::jsonb ->> 'f_int'))::numeric BETWEEN -9223372036854775808 AND 9223372036854775807 THEN ((\"raw\"::jsonb ->> 'f_int'))::bigint END END"
        );
        assert_eq!(
            schema.column_expr("f_float", crate::compiler::Target::PostgreSQL),
            "CASE WHEN jsonb_typeof(\"raw\"::jsonb -> 'f_float') = 'number' AND (\"raw\"::jsonb ->> 'f_float') !~ '[eE][+-]?[0-9]{4,}' THEN CASE WHEN ABS(((\"raw\"::jsonb ->> 'f_float'))::numeric) <= 1.7976931348623157e308 THEN ((\"raw\"::jsonb ->> 'f_float'))::float8 END END"
        );
        assert_eq!(
            schema.column_expr("f_dec", crate::compiler::Target::PostgreSQL),
            "CASE WHEN jsonb_typeof(\"raw\"::jsonb -> 'f_dec') = 'number' THEN ((\"raw\"::jsonb ->> 'f_dec'))::numeric END"
        );
        assert_eq!(
            schema.column_expr("nested.f_bool", crate::compiler::Target::PostgreSQL),
            "CASE WHEN jsonb_typeof(\"raw\"::jsonb -> 'nested' -> 'f_bool') = 'boolean' THEN (\"raw\"::jsonb -> 'nested' ->> 'f_bool')::boolean END"
        );
        let pg_ts = schema.column_expr("f_ts", crate::compiler::Target::PostgreSQL);
        assert!(
            pg_ts.contains("substr((\"raw\"::jsonb ->> 'f_ts'), 9, 2)::int"),
            "{pg_ts}"
        );
        assert!(
            pg_ts.ends_with("THEN (\"raw\"::jsonb ->> 'f_ts')::timestamptz END END"),
            "{pg_ts}"
        );
        assert!(schema
            .column_expr("f_dur", crate::compiler::Target::PostgreSQL)
            .ends_with("THEN (\"raw\"::jsonb ->> 'f_dur')::interval END"));
        assert_eq!(
            schema.column_expr("f_arr", crate::compiler::Target::PostgreSQL),
            "CASE WHEN json_typeof(\"raw\"::json -> 'f_arr') = 'array' THEN (SELECT COALESCE(array_agg(CASE WHEN json_typeof(__lql_el) = 'string' THEN __lql_el #>> '{}' WHEN json_typeof(__lql_el) = 'null' THEN NULL ELSE __lql_el::text END ORDER BY __lql_ord), ARRAY[]::text[]) FROM json_array_elements(\"raw\"::json -> 'f_arr') WITH ORDINALITY AS __lql_arr(__lql_el, __lql_ord)) END"
        );
        assert_eq!(
            schema.column_expr("f_obj", crate::compiler::Target::PostgreSQL),
            "CASE WHEN json_typeof(\"raw\"::json -> 'f_obj') = 'object' THEN (\"raw\"::json -> 'f_obj')::text END"
        );
        assert_eq!(
            schema.column_expr("f_any", crate::compiler::Target::PostgreSQL),
            "(\"raw\"::json ->> 'f_any')"
        );
    }

    #[test]
    fn column_expr_quotes_projection_identifiers() {
        let document = serde_json::json!({
            "schema_version": "v1",
            "sources": {
                "events": {
                    "physical": "events_rows",
                    "fields": [{
                        "name": "service",
                        "field_type": "string",
                        "physical": {
                            "column": "svc_name",
                            "storage": "projection"
                        }
                    }]
                }
            }
        });
        let schema = Schema::from_document(&document, "events").expect("schema document");
        assert_eq!(
            schema.column_expr("service", crate::compiler::Target::DuckDB),
            "\"svc_name\""
        );
        assert_eq!(
            schema.column_expr("service", crate::compiler::Target::ClickHouse),
            "`svc_name`"
        );
    }

    #[test]
    fn default_ref_returns_identical_static_references_per_target() {
        use crate::compiler::Target;
        let duckdb_a = Schema::default_ref(Target::DuckDB);
        let duckdb_b = Schema::default_ref(Target::DuckDB);
        let postgres = Schema::default_ref(Target::PostgreSQL);
        let clickhouse_a = Schema::default_ref(Target::ClickHouse);
        let clickhouse_b = Schema::default_ref(Target::ClickHouse);

        assert!(std::ptr::eq(duckdb_a, duckdb_b));
        assert!(std::ptr::eq(clickhouse_a, clickhouse_b));
        assert!(std::ptr::eq(clickhouse_a, postgres));
        assert!(!std::ptr::eq(duckdb_a, clickhouse_a));
        assert!(!std::ptr::eq(duckdb_a, postgres));
        assert!(std::ptr::eq(duckdb_a, Schema::loza_v1_ref(Target::DuckDB)));
        assert!(std::ptr::eq(
            clickhouse_a,
            Schema::loza_v1_ref(Target::ClickHouse)
        ));
        assert!(std::ptr::eq(
            postgres,
            Schema::loza_v1_ref(Target::PostgreSQL)
        ));
    }

    #[test]
    fn cached_default_schemas_match_fresh_from_document_across_targets() {
        use crate::compiler::Target;
        let document: Value = serde_json::from_str(include_str!("../schemas/loza-v1.json"))
            .expect("valid bundled LOZA schema");
        for target in Target::ALL {
            let mut fresh = Schema::from_document(&document, "events").expect("fresh schema");
            if matches!(target, Target::ClickHouse | Target::PostgreSQL) {
                fresh.table = "loza_events".to_string();
            }
            let cached = Schema::default_ref(target);
            assert_eq!(cached.source, fresh.source);
            assert_eq!(cached.table, fresh.table);
            assert_eq!(cached.raw_column, fresh.raw_column);
            assert_eq!(cached.ts_column, fresh.ts_column);
            assert_eq!(cached.columns.len(), fresh.columns.len());
            for (name, fresh_field) in &fresh.columns {
                let cached_field = cached
                    .columns
                    .get(name)
                    .expect("cached schema missing field");
                assert_eq!(cached_field.name, fresh_field.name);
                assert_eq!(cached_field.field_type, fresh_field.field_type);
                assert_eq!(cached_field.description, fresh_field.description);
                assert_eq!(cached_field.is_nested, fresh_field.is_nested);
                assert_eq!(cached.nullable(name), fresh.nullable(name));
                assert_eq!(cached.is_sensitive(name), fresh.is_sensitive(name));
                assert_eq!(cached.physical_column(name), fresh.physical_column(name));
                assert_eq!(cached.physical_storage(name), fresh.physical_storage(name));
            }
        }
    }

    #[test]
    fn owned_default_for_clone_is_independent_from_cache() {
        use crate::compiler::Target;
        let mut owned = Schema::default_for(Target::DuckDB);
        owned.table = "mutated_events".to_string();
        owned.columns.remove("service");
        let cached = Schema::default_ref(Target::DuckDB);
        assert_eq!(cached.table, "events");
        assert!(cached.has_field("service"));
    }

    #[test]
    #[allow(deprecated)]
    fn default_schemas_set_ts_column_to_declared_timestamp() {
        let duckdb = Schema::duckdb_default();
        assert_eq!(duckdb.ts_column, "timestamp");

        let clickhouse = Schema::clickhouse_default();
        assert_eq!(clickhouse.ts_column, "timestamp");

        let loza = Schema::loza_v1(crate::compiler::Target::DuckDB);
        assert!(!loza.inject_synthetic_columns());
        assert!(loza.ts_column.is_empty());
        assert!(!loza.has_field("ts"));
    }

    #[test]
    fn from_document_preserves_explicit_ts_and_omits_undeclared_ts() {
        // Explicit `ts` field sets ts_column to "ts".
        let with_custom_ts = serde_json::json!({
            "schema_version": "v1",
            "sources": {
                "events": {
                    "physical": "events",
                    "fields": [
                        {
                            "name": "service",
                            "field_type": "string",
                            "physical": { "column": "service", "storage": "projection" }
                        },
                        {
                            "name": "ts",
                            "field_type": "timestamp",
                            "physical": { "column": "ts", "storage": "projection" }
                        }
                    ]
                }
            }
        });
        let schema = Schema::from_document(&with_custom_ts, "events").unwrap();
        assert_eq!(schema.ts_column, "ts");
        assert!(schema.has_field("ts"));
        assert!(!schema.inject_synthetic_columns());

        // Empty string when `ts` is not declared.
        let without_ts = serde_json::json!({
            "schema_version": "v1",
            "sources": {
                "events": {
                    "physical": "events",
                    "fields": [
                        {
                            "name": "service",
                            "field_type": "string",
                            "physical": { "column": "service", "storage": "projection" }
                        }
                    ]
                }
            }
        });
        let schema = Schema::from_document(&without_ts, "events").unwrap();
        assert_eq!(schema.ts_column, "");
        assert!(!schema.inject_synthetic_columns());
    }
}

#[cfg(test)]
mod revisioned_document_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn revisioned_document_loads_declared_source_and_mapping() {
        let document = json!({
            "schema_version": "v1",
            "sources": {
                "audit": {
                    "physical": "audit_rows",
                    "fields": [{
                        "name": "message",
                        "field_type": "string",
                        "nullable": false,
                        "sensitivity": "private",
                        "physical": {
                            "source": "audit_rows",
                            "column": "payload",
                            "storage": "raw"
                        }
                    }]
                }
            }
        });
        let schema = Schema::from_document(&document, "audit").expect("schema document");
        assert_eq!(schema.source, "audit");
        assert_eq!(schema.table, "audit_rows");
        assert_eq!(schema.ts_column, "");
        assert_eq!(
            schema.column_expr("message", crate::compiler::Target::DuckDB),
            "json_extract_string(\"payload\", '$.message')"
        );
        assert!(!schema.nullable("message"));
        assert!(schema.is_sensitive("message"));
        assert!(schema.has_sensitive_fields());
    }

    #[test]
    fn sensitivity_matches_parent_and_child_paths_without_prefix_collisions() {
        let document = json!({
            "schema_version": "v1",
            "sources": {
                "events": {
                    "physical": "events",
                    "fields": [
                        {
                            "name": "user.email",
                            "field_type": "string",
                            "sensitivity": "private",
                            "physical": { "column": "raw", "storage": "raw" }
                        },
                        {
                            "name": "http",
                            "field_type": "object",
                            "sensitivity": "pii",
                            "physical": { "column": "raw", "storage": "raw" }
                        },
                        {
                            "name": "user_id",
                            "field_type": "string",
                            "sensitivity": "public",
                            "physical": { "column": "user_id", "storage": "projection" }
                        }
                    ]
                }
            }
        });
        let schema = Schema::from_document(&document, "events").expect("schema document");
        assert!(schema.has_sensitive_fields());
        assert!(schema.is_sensitive("user.email"));
        assert!(schema.is_sensitive("user"));
        assert!(schema.is_sensitive("user.email.domain"));
        assert!(!schema.is_sensitive("user.id"));
        assert!(!schema.is_sensitive("user_id"));
        assert!(schema.is_sensitive("http"));
        assert!(schema.is_sensitive("http.client_ip"));
        assert!(!schema.is_sensitive("http_status"));
        assert!(!Schema::default_for(crate::compiler::Target::DuckDB).has_sensitive_fields());
    }

    #[test]
    fn from_document_resolves_explicit_and_fallback_ts_column() {
        let with_timestamp = json!({
            "schema_version": "v1",
            "sources": {
                "events": {
                    "physical": "events",
                    "fields": [{
                        "name": "timestamp",
                        "field_type": "timestamp",
                        "physical": {
                            "column": "timestamp",
                            "storage": "projection"
                        }
                    }]
                }
            }
        });
        let schema = Schema::from_document(&with_timestamp, "events").expect("timestamp fallback");
        assert_eq!(schema.ts_column, "");

        let with_explicit_ts = json!({
            "schema_version": "v1",
            "sources": {
                "events": {
                    "physical": "events",
                    "ts_column": "occurred_at",
                    "fields": [{
                        "name": "timestamp",
                        "field_type": "timestamp",
                        "physical": {
                            "column": "occurred_at",
                            "storage": "projection"
                        }
                    }]
                }
            }
        });
        let schema =
            Schema::from_document(&with_explicit_ts, "events").expect("explicit ts_column");
        assert_eq!(schema.ts_column, "occurred_at");

        let invalid_ts = json!({
            "schema_version": "v1",
            "sources": {
                "events": {
                    "physical": "events",
                    "ts_column": "ts; DROP TABLE events",
                    "fields": [{
                        "name": "message",
                        "field_type": "string",
                        "physical": {
                            "column": "raw",
                            "storage": "raw"
                        }
                    }]
                }
            }
        });
        assert!(Schema::from_document(&invalid_ts, "events").is_err());

        let non_string_ts = json!({
            "schema_version": "v1",
            "sources": {
                "events": {
                    "physical": "events",
                    "ts_column": 123,
                    "fields": [{
                        "name": "message",
                        "field_type": "string",
                        "physical": {
                            "column": "raw",
                            "storage": "raw"
                        }
                    }]
                }
            }
        });
        assert!(Schema::from_document(&non_string_ts, "events").is_err());
    }

    #[test]
    fn compiled_sql_omits_synthetic_ts_when_timestamp_field_exists() {
        let document = json!({
            "schema_version": "v1",
            "sources": {
                "events": {
                    "physical": "events",
                    "ts_column": "timestamp",
                    "fields": [
                        {
                            "name": "timestamp",
                            "field_type": "timestamp",
                            "physical": { "column": "timestamp", "storage": "projection" }
                        },
                        {
                            "name": "service",
                            "field_type": "string",
                            "physical": { "column": "service", "storage": "projection" }
                        },
                        {
                            "name": "message",
                            "field_type": "string",
                            "physical": { "column": "raw", "storage": "raw" }
                        }
                    ]
                }
            }
        });
        let schema = Schema::from_document(&document, "events").expect("schema");
        let compiled = crate::render_query_with_options(
            "from events | take 5",
            crate::compiler::Target::DuckDB,
            &json!({}),
            &json!({}),
            schema,
            crate::QueryPolicy::default(),
        )
        .expect("compiled query");
        assert!(
            !compiled.sql.contains(r#"."ts""#),
            "compiled SQL unexpectedly projected missing ts column: {}",
            compiled.sql
        );
        assert!(
            compiled
                .sql
                .contains(r#""events"."timestamp" AS "timestamp""#),
            "compiled SQL should project timestamp column: {}",
            compiled.sql
        );
    }

    fn document_with_names(name: &str, column: &str, table: &str) -> serde_json::Value {
        json!({
            "schema_version": "v1",
            "sources": {
                "events": {
                    "physical": table,
                    "fields": [{
                        "name": name,
                        "field_type": "string",
                        "physical": {
                            "column": column,
                            "storage": "projection"
                        }
                    }]
                }
            }
        })
    }

    #[test]
    fn malicious_schema_names_are_rejected() {
        for payload in ["a'b", "a;b", "a\\b", "a\"b", "a) --", ""] {
            let document = document_with_names(payload, "raw", "events_rows");
            assert!(
                Schema::from_document(&document, "events").is_err(),
                "field name {payload:?} should be rejected"
            );

            let document = document_with_names("message", payload, "events_rows");
            assert!(
                Schema::from_document(&document, "events").is_err(),
                "physical column {payload:?} should be rejected"
            );

            let document = document_with_names("message", "raw", payload);
            assert!(
                Schema::from_document(&document, "events").is_err(),
                "table name {payload:?} should be rejected"
            );
        }
    }

    #[test]
    fn oversized_schema_documents_are_rejected() {
        let too_long = "a".repeat(crate::escape::MAX_SCHEMA_NAME_LEN + 1);
        let document = document_with_names(&too_long, "raw", "events_rows");
        assert!(Schema::from_document(&document, "events").is_err());

        let fields = (0..=crate::escape::MAX_SCHEMA_FIELDS)
            .map(|i| {
                json!({
                    "name": format!("field_{i}"),
                    "field_type": "string",
                    "physical": { "column": "raw", "storage": "raw" }
                })
            })
            .collect::<Vec<_>>();
        let document = json!({
            "schema_version": "v1",
            "sources": { "events": { "physical": "events_rows", "fields": fields } }
        });
        assert!(Schema::from_document(&document, "events").is_err());
    }
}

#[cfg(test)]
#[allow(deprecated)]
mod sql_injection_regression_tests {
    use super::*;
    use serde_json::json;

    fn document_with(column: &str, name: &str) -> serde_json::Value {
        json!({
            "schema_version": "v1",
            "sources": {
                "events": {
                    "physical": "events",
                    "fields": [{
                        "name": name,
                        "field_type": "string",
                        "physical": {
                            "column": column,
                            "storage": "raw"
                        }
                    }]
                }
            }
        })
    }

    #[test]
    fn rejects_field_name_that_breaks_out_of_sql_literal() {
        let document = document_with("raw", r#"service' OR '1'='1"#);
        let error = Schema::from_document(&document, "events").unwrap_err();
        assert!(error.contains("invalid schema field name"), "{error}");
    }

    #[test]
    fn rejects_physical_column_containing_sql() {
        let document = document_with("raw' || (SELECT 1) || '", "message");
        let error = Schema::from_document(&document, "events").unwrap_err();
        assert!(error.contains("invalid physical column"), "{error}");
    }

    #[test]
    fn column_expr_escapes_field_for_every_target() {
        let schema = Schema::duckdb_default();
        let field = r#"x' OR '1'='1"#;
        assert_eq!(
            schema.column_expr(field, crate::compiler::Target::DuckDB),
            r#"json_extract_string("raw", '$.x'' OR ''1''=''1')"#
        );
        assert_eq!(
            schema.column_expr(field, crate::compiler::Target::ClickHouse),
            r"JSONExtract(`raw`, 'x\' OR \'1\'=\'1', 'Nullable(String)')"
        );
        assert_eq!(
            schema.column_expr(field, crate::compiler::Target::PostgreSQL),
            r#"("raw"::jsonb ->> 'x'' OR ''1''=''1')"#
        );

        let multi_segment = r#"a'b.c' OR '1'='1"#;
        assert_eq!(
            schema.column_expr(multi_segment, crate::compiler::Target::DuckDB),
            r#"json_extract_string("raw", '$.a''b.c'' OR ''1''=''1')"#
        );
        assert_eq!(
            schema.column_expr(multi_segment, crate::compiler::Target::ClickHouse),
            r"JSONExtract(`raw`, 'a\'b', 'c\' OR \'1\'=\'1', 'Nullable(String)')"
        );
        assert_eq!(
            schema.column_expr(multi_segment, crate::compiler::Target::PostgreSQL),
            r#"("raw"::jsonb -> 'a''b' ->> 'c'' OR ''1''=''1')"#
        );
    }

    #[test]
    fn clickhouse_escapes_backslashes_in_field() {
        let schema = Schema::clickhouse_default();
        assert_eq!(
            schema.column_expr(r"a\b", crate::compiler::Target::ClickHouse),
            r"JSONExtract(`raw`, 'a\\b', 'Nullable(String)')"
        );
        assert_eq!(
            schema.column_expr(r"a\b.c\d", crate::compiler::Target::ClickHouse),
            r"JSONExtract(`raw`, 'a\\b', 'c\\d', 'Nullable(String)')"
        );
    }

    #[test]
    fn valid_dotted_field_names_are_still_accepted() {
        let document = document_with("payload", "error.code");
        let schema = Schema::from_document(&document, "events").expect("valid dotted field name");
        assert_eq!(
            schema.column_expr("error.code", crate::compiler::Target::DuckDB),
            "json_extract_string(\"payload\", '$.error.code')"
        );
        assert_eq!(
            schema.column_expr("error.code", crate::compiler::Target::ClickHouse),
            "JSONExtract(`payload`, 'error', 'code', 'Nullable(String)')"
        );
        assert_eq!(
            schema.column_expr("error.code", crate::compiler::Target::PostgreSQL),
            "(\"payload\"::jsonb -> 'error' ->> 'code')"
        );
    }

    #[test]
    fn column_expr_escapes_dotted_injection_payloads_per_segment() {
        let schema = Schema::duckdb_default();
        let payload = "a.b' OR '1'='1";
        assert_eq!(
            schema.column_expr(payload, crate::compiler::Target::DuckDB),
            r#"json_extract_string("raw", '$.a.b'' OR ''1''=''1')"#
        );
        assert_eq!(
            schema.column_expr(payload, crate::compiler::Target::ClickHouse),
            r"JSONExtract(`raw`, 'a', 'b\' OR \'1\'=\'1', 'Nullable(String)')"
        );
        assert_eq!(
            schema.column_expr(payload, crate::compiler::Target::PostgreSQL),
            r#"("raw"::jsonb -> 'a' ->> 'b'' OR ''1''=''1')"#
        );
    }

    #[test]
    fn column_expr_emits_typed_extraction_for_non_string_fields() {
        let schema = Schema::loza_v1(crate::compiler::Target::DuckDB);
        assert_eq!(
            schema.column_expr("delivery_attempts", crate::compiler::Target::DuckDB),
            "CASE WHEN json_type(json_extract(\"raw\", '$.delivery_attempts')) IN ('BIGINT', 'UBIGINT') THEN TRY_CAST(json_extract_string(\"raw\", '$.delivery_attempts') AS BIGINT) END"
        );
        assert_eq!(
            schema.column_expr("delivery_attempts", crate::compiler::Target::ClickHouse),
            "if(JSONType(`raw`, 'delivery_attempts') = 'Int64', JSONExtract(`raw`, 'delivery_attempts', 'Nullable(Int64)'), NULL)"
        );
        assert_eq!(
            schema.column_expr("delivery_attempts", crate::compiler::Target::PostgreSQL),
            "CASE WHEN jsonb_typeof(\"raw\"::jsonb -> 'delivery_attempts') = 'number' AND (\"raw\"::jsonb ->> 'delivery_attempts') ~ '^-?[0-9]{1,19}$' THEN CASE WHEN ((\"raw\"::jsonb ->> 'delivery_attempts'))::numeric BETWEEN -9223372036854775808 AND 9223372036854775807 THEN ((\"raw\"::jsonb ->> 'delivery_attempts'))::bigint END END"
        );

        assert_eq!(
            schema.column_expr("error.retriable", crate::compiler::Target::DuckDB),
            "CASE WHEN json_type(json_extract(\"raw\", '$.error.retriable')) = 'BOOLEAN' THEN TRY_CAST(json_extract_string(\"raw\", '$.error.retriable') AS BOOLEAN) END"
        );
        assert_eq!(
            schema.column_expr("error.retriable", crate::compiler::Target::ClickHouse),
            "if(JSONType(`raw`, 'error', 'retriable') = 'Bool', JSONExtract(`raw`, 'error', 'retriable', 'Nullable(Bool)'), NULL)"
        );
        assert_eq!(
            schema.column_expr("error.retriable", crate::compiler::Target::PostgreSQL),
            "CASE WHEN jsonb_typeof(\"raw\"::jsonb -> 'error' -> 'retriable') = 'boolean' THEN (\"raw\"::jsonb -> 'error' ->> 'retriable')::boolean END"
        );

        // `collector` is declared as an object in loza-v1 and must preserve
        // object extraction for user queries (trusted scope enforces separately).
        assert_eq!(
            schema.column_expr("collector", crate::compiler::Target::DuckDB),
            "CASE WHEN json_type(json_extract(\"raw\", '$.collector')) = 'OBJECT' THEN json_extract(\"raw\", '$.collector') END"
        );
        assert_eq!(
            schema.column_expr("collector", crate::compiler::Target::ClickHouse),
            "if(JSONType(`raw`, 'collector') = 'Object', JSONExtractRaw(`raw`, 'collector'), NULL)"
        );
        assert_eq!(
            schema.column_expr("collector", crate::compiler::Target::PostgreSQL),
            "CASE WHEN json_typeof(\"raw\"::json -> 'collector') = 'object' THEN (\"raw\"::json -> 'collector')::text END"
        );

        // Structured fields must preserve compact JSON objects rather than silently stringifying.
        assert_eq!(
            schema.column_expr("attrs", crate::compiler::Target::DuckDB),
            "CASE WHEN json_type(json_extract(\"raw\", '$.attrs')) = 'OBJECT' THEN json_extract(\"raw\", '$.attrs') END"
        );
        assert_eq!(
            schema.column_expr("attrs", crate::compiler::Target::ClickHouse),
            "if(JSONType(`raw`, 'attrs') = 'Object', JSONExtractRaw(`raw`, 'attrs'), NULL)"
        );
        assert_eq!(
            schema.column_expr("attrs", crate::compiler::Target::PostgreSQL),
            "CASE WHEN json_typeof(\"raw\"::json -> 'attrs') = 'object' THEN (\"raw\"::json -> 'attrs')::text END"
        );
    }

    #[test]
    fn from_document_does_not_inject_undeclared_ts_or_raw() {
        let document = serde_json::json!({
            "schema_version": "v1",
            "sources": {
                "events": {
                    "physical": "events",
                    "fields": [
                        {
                            "name": "timestamp",
                            "field_type": "timestamp",
                            "physical": { "column": "timestamp", "storage": "projection" }
                        },
                        {
                            "name": "level",
                            "field_type": "string",
                            "physical": { "column": "level", "storage": "projection" }
                        }
                    ]
                }
            }
        });
        let schema = Schema::from_document(&document, "events").expect("projection-only schema");
        assert!(!schema.inject_synthetic_columns());
        assert!(schema.ts_column.is_empty());
        assert!(schema.raw_column.is_empty());
        assert!(!schema.has_field("ts"));
        assert!(!schema.has_field("raw"));
    }

    #[test]
    fn qualified_column_expr_qualifies_raw_column_for_every_dialect() {
        let document = document_with("raw", "message");
        let schema = Schema::from_document(&document, "events").expect("raw schema");
        assert_eq!(
            schema.qualified_column_expr("message", crate::compiler::Target::DuckDB),
            "json_extract_string(\"events\".\"raw\", '$.message')"
        );
        assert_eq!(
            schema.qualified_column_expr("message", crate::compiler::Target::ClickHouse),
            "JSONExtract(`events`.`raw`, 'message', 'Nullable(String)')"
        );
        assert_eq!(
            schema.qualified_column_expr("message", crate::compiler::Target::PostgreSQL),
            "(\"events\".\"raw\"::jsonb ->> 'message')"
        );
    }

    #[test]
    fn loza_v1_preserves_collector_object_semantics() {
        let duckdb = Schema::loza_v1(crate::compiler::Target::DuckDB);
        let collector = duckdb.columns.get("collector").expect("collector field");
        assert_eq!(collector.field_type, FieldType::Object);
        assert!(collector.is_nested);
        assert_eq!(
            duckdb.qualified_column_expr("collector", crate::compiler::Target::DuckDB),
            "CASE WHEN json_type(json_extract(\"events\".\"raw\", '$.collector')) = 'OBJECT' THEN json_extract(\"events\".\"raw\", '$.collector') END"
        );

        let clickhouse = Schema::loza_v1(crate::compiler::Target::ClickHouse);
        assert_eq!(
            clickhouse.qualified_column_expr("collector", crate::compiler::Target::ClickHouse),
            "if(JSONType(`loza_events`.`raw`, 'collector') = 'Object', JSONExtractRaw(`loza_events`.`raw`, 'collector'), NULL)"
        );

        let postgres = Schema::loza_v1(crate::compiler::Target::PostgreSQL);
        assert_eq!(
            postgres.qualified_column_expr("collector", crate::compiler::Target::PostgreSQL),
            "CASE WHEN json_typeof(\"loza_events\".\"raw\"::json -> 'collector') = 'object' THEN (\"loza_events\".\"raw\"::json -> 'collector')::text END"
        );
    }

    #[test]
    fn explicit_loza_v1_schema_document_preserves_raw_object_collector_and_nested_fields() {
        let document = json!({
            "schema_version": "v1",
            "source_revision": "https://github.com/Astraive/loza/spec/schemas/json/event.schema.json",
            "sources": {
                "events": {
                    "physical": "events",
                    "fields": [
                        {
                            "name": "collector",
                            "field_type": "object",
                            "nullable": true,
                            "structured": true,
                            "physical": { "column": "raw", "storage": "raw" }
                        },
                        {
                            "name": "collector.slug",
                            "field_type": "string",
                            "nullable": true,
                            "structured": false,
                            "physical": { "column": "raw", "storage": "raw" }
                        },
                        {
                            "name": "event_id",
                            "field_type": "string",
                            "nullable": false,
                            "structured": false,
                            "physical": { "column": "event_id", "storage": "projection" }
                        }
                    ]
                }
            }
        });
        let schema = Schema::from_document(&document, "events").expect("valid explicit schema");
        let collector = schema.columns.get("collector").expect("collector field");
        assert_eq!(collector.field_type, FieldType::Object);
        assert!(collector.is_nested);
        assert_eq!(
            schema.qualified_column_expr("collector", crate::compiler::Target::DuckDB),
            "CASE WHEN json_type(json_extract(\"events\".\"raw\", '$.collector')) = 'OBJECT' THEN json_extract(\"events\".\"raw\", '$.collector') END"
        );
        assert_eq!(
            schema.qualified_column_expr("collector", crate::compiler::Target::ClickHouse),
            "if(JSONType(`events`.`raw`, 'collector') = 'Object', JSONExtractRaw(`events`.`raw`, 'collector'), NULL)"
        );
        assert_eq!(
            schema.qualified_column_expr("collector", crate::compiler::Target::PostgreSQL),
            "CASE WHEN json_typeof(\"events\".\"raw\"::json -> 'collector') = 'object' THEN (\"events\".\"raw\"::json -> 'collector')::text END"
        );
        assert_eq!(
            schema.qualified_column_expr("collector.slug", crate::compiler::Target::DuckDB),
            "json_extract_string(\"events\".\"raw\", '$.collector.slug')"
        );
        assert_eq!(
            schema.qualified_column_expr("collector.slug", crate::compiler::Target::ClickHouse),
            "JSONExtract(`events`.`raw`, 'collector', 'slug', 'Nullable(String)')"
        );
        assert_eq!(
            schema.qualified_column_expr("collector.slug", crate::compiler::Target::PostgreSQL),
            "(\"events\".\"raw\"::jsonb -> 'collector' ->> 'slug')"
        );
    }

    #[test]
    fn custom_schema_document_preserves_structured_object_collector() {
        let custom_without_revision = json!({
            "schema_version": "v1",
            "sources": {
                "events": {
                    "physical": "events",
                    "fields": [
                        {
                            "name": "collector",
                            "field_type": "object",
                            "nullable": true,
                            "structured": true,
                            "physical": { "column": "raw", "storage": "raw" }
                        }
                    ]
                }
            }
        });
        let schema =
            Schema::from_document(&custom_without_revision, "events").expect("valid custom schema");
        let collector = schema.columns.get("collector").expect("collector field");
        assert_eq!(collector.field_type, FieldType::Object);
        assert!(collector.is_nested);
        assert_eq!(
            schema.qualified_column_expr("collector", crate::compiler::Target::DuckDB),
            "CASE WHEN json_type(json_extract(\"events\".\"raw\", '$.collector')) = 'OBJECT' THEN json_extract(\"events\".\"raw\", '$.collector') END"
        );
        assert_eq!(
            schema.qualified_column_expr("collector", crate::compiler::Target::ClickHouse),
            "if(JSONType(`events`.`raw`, 'collector') = 'Object', JSONExtractRaw(`events`.`raw`, 'collector'), NULL)"
        );
        assert_eq!(
            schema.qualified_column_expr("collector", crate::compiler::Target::PostgreSQL),
            "CASE WHEN json_typeof(\"events\".\"raw\"::json -> 'collector') = 'object' THEN (\"events\".\"raw\"::json -> 'collector')::text END"
        );

        let custom_other_revision = json!({
            "schema_version": "v1",
            "source_revision": "https://example.com/custom/event.schema.json",
            "sources": {
                "events": {
                    "physical": "events",
                    "fields": [
                        {
                            "name": "collector",
                            "field_type": "object",
                            "nullable": true,
                            "structured": true,
                            "physical": { "column": "raw", "storage": "raw" }
                        }
                    ]
                }
            }
        });
        let other_schema = Schema::from_document(&custom_other_revision, "events")
            .expect("valid custom schema with other revision");
        let other_collector = other_schema
            .columns
            .get("collector")
            .expect("collector field");
        assert_eq!(other_collector.field_type, FieldType::Object);
        assert!(other_collector.is_nested);

        let custom_other_source = json!({
            "schema_version": "v1",
            "source_revision": "https://github.com/Astraive/loza/spec/schemas/json/event.schema.json",
            "sources": {
                "audit": {
                    "physical": "audit_rows",
                    "fields": [
                        {
                            "name": "collector",
                            "field_type": "object",
                            "nullable": true,
                            "structured": true,
                            "physical": { "column": "raw", "storage": "raw" }
                        }
                    ]
                }
            }
        });
        let audit_schema = Schema::from_document(&custom_other_source, "audit")
            .expect("valid custom non-events source");
        let audit_collector = audit_schema
            .columns
            .get("collector")
            .expect("collector field");
        assert_eq!(audit_collector.field_type, FieldType::Object);
        assert!(audit_collector.is_nested);
    }

    #[test]
    fn raw_decrypt_function_wraps_duckdb_raw_expressions_only() {
        let document = json!({
            "schema_version": "v1",
            "sources": {
                "events": {
                    "physical": "events",
                    "raw_decrypt_function": "loza_decrypt_raw",
                    "fields": [
                        {
                            "name": "service",
                            "field_type": "string",
                            "physical": { "column": "service", "storage": "projection" }
                        },
                        {
                            "name": "message",
                            "field_type": "string",
                            "physical": { "column": "raw", "storage": "raw" }
                        },
                        {
                            "name": "error.type",
                            "field_type": "string",
                            "physical": { "column": "raw", "storage": "raw" }
                        }
                    ]
                }
            }
        });
        let schema = Schema::from_document(&document, "events").expect("valid decrypt schema");
        assert_eq!(schema.raw_decrypt_function(), Some("loza_decrypt_raw"));
        assert_eq!(
            schema.column_expr("service", crate::compiler::Target::DuckDB),
            "\"service\""
        );
        assert_eq!(
            schema.qualified_column_expr("service", crate::compiler::Target::DuckDB),
            "\"events\".\"service\""
        );
        assert_eq!(
            schema.column_expr("message", crate::compiler::Target::DuckDB),
            "json_extract_string(loza_decrypt_raw(\"raw\"), '$.message')"
        );
        assert_eq!(
            schema.qualified_column_expr("error.type", crate::compiler::Target::DuckDB),
            "json_extract_string(loza_decrypt_raw(\"events\".\"raw\"), '$.error.type')"
        );
        // Non-DuckDB targets remain unchanged.
        assert_eq!(
            schema.column_expr("message", crate::compiler::Target::ClickHouse),
            "JSONExtract(`raw`, 'message', 'Nullable(String)')"
        );
        assert_eq!(
            schema.qualified_column_expr("message", crate::compiler::Target::PostgreSQL),
            "(\"events\".\"raw\"::jsonb ->> 'message')"
        );
    }

    #[test]
    fn invalid_raw_decrypt_function_is_rejected() {
        for payload in [
            "",
            "1bad",
            "fn()",
            "fn; DROP TABLE events",
            "fn' OR 1=1 --",
            "schema.fn",
            "fn name",
        ] {
            let document = json!({
                "schema_version": "v1",
                "sources": {
                    "events": {
                        "physical": "events",
                        "raw_decrypt_function": payload,
                        "fields": [{
                            "name": "message",
                            "field_type": "string",
                            "physical": { "column": "raw", "storage": "raw" }
                        }]
                    }
                }
            });
            let err = Schema::from_document(&document, "events").unwrap_err();
            assert!(
                err.contains("invalid raw_decrypt_function"),
                "payload {payload:?} -> {err}"
            );
        }

        let non_string = json!({
            "schema_version": "v1",
            "sources": {
                "events": {
                    "physical": "events",
                    "raw_decrypt_function": 42,
                    "fields": [{
                        "name": "message",
                        "field_type": "string",
                        "physical": { "column": "raw", "storage": "raw" }
                    }]
                }
            }
        });
        assert!(Schema::from_document(&non_string, "events")
            .unwrap_err()
            .contains("must be a string"));
    }

    #[test]
    fn loza_v1_uses_loza_events_table_for_postgres_and_clickhouse() {
        assert_eq!(
            Schema::loza_v1(crate::compiler::Target::DuckDB).table,
            "events"
        );
        assert_eq!(
            Schema::loza_v1(crate::compiler::Target::PostgreSQL).table,
            "loza_events"
        );
        assert_eq!(
            Schema::loza_v1(crate::compiler::Target::ClickHouse).table,
            "loza_events"
        );
    }
}
