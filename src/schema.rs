use crate::escape::{
    escape_string_literal, is_safe_schema_name, quote_identifier, MAX_SCHEMA_FIELDS,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;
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
                    is_nested: field
                        .get("structured")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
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
        let (column, storage) = self
            .physical_columns
            .get(field)
            .map(|(column, storage)| (column.as_str(), storage.as_str()))
            .unwrap_or((self.raw_column.as_str(), "raw"));
        let column = quote_identifier(column, target);
        if storage == "projection" {
            return column;
        }
        self.raw_column_expr(&column, field, target)
    }

    /// Get the table-qualified SQL expression for a field. Qualifying the
    /// physical column with its table identifier prevents DuckDB from binding
    /// an unqualified `raw` reference inside a SELECT list to a later `AS "raw"`
    /// alias.
    pub fn qualified_column_expr(&self, field: &str, target: crate::compiler::Target) -> String {
        let table = quote_identifier(&self.table, target);
        let (column, storage) = self
            .physical_columns
            .get(field)
            .map(|(column, storage)| (column.as_str(), storage.as_str()))
            .unwrap_or((self.raw_column.as_str(), "raw"));
        let qualified = format!("{table}.{}", quote_identifier(column, target));
        if storage == "projection" {
            return qualified;
        }
        self.raw_column_expr(&qualified, field, target)
    }

    fn raw_column_expr(
        &self,
        column: &str,
        field: &str,
        target: crate::compiler::Target,
    ) -> String {
        use crate::compiler::Target;
        // Trusted scope predicates (`apply_scope_filter`) always compare
        // `collector` against a bound string literal, even though the canonical
        // LOZA event schema (`schemas/loza-v1.json`) declares `collector` as
        // `object`. Extract `collector` as text so scope predicates remain
        // valid across DuckDB, ClickHouse, and PostgreSQL without diverging
        // from the generated LOZA schema.
        let field_type = if field == "collector" {
            &FieldType::String
        } else {
            self.columns
                .get(field)
                .map(|info| &info.field_type)
                .unwrap_or(&FieldType::String)
        };
        let segments: Vec<String> = field
            .split('.')
            .map(|segment| escape_string_literal(segment, target))
            .collect();

        match target {
            Target::DuckDB => {
                let raw_expr = match self.raw_decrypt_function.as_deref() {
                    Some(decrypt_fn) => format!("{decrypt_fn}({column})"),
                    None => column.to_string(),
                };
                let path = segments.join(".");
                match field_type {
                    FieldType::String => format!("json_extract_string({raw_expr}, '$.{path}')"),
                    FieldType::Integer | FieldType::Duration => {
                        format!("CAST(json_extract({raw_expr}, '$.{path}') AS BIGINT)")
                    }
                    FieldType::Float => {
                        format!("CAST(json_extract({raw_expr}, '$.{path}') AS DOUBLE)")
                    }
                    FieldType::Decimal => {
                        format!("CAST(json_extract({raw_expr}, '$.{path}') AS DECIMAL(38, 10))")
                    }
                    FieldType::Boolean => {
                        format!("CAST(json_extract({raw_expr}, '$.{path}') AS BOOLEAN)")
                    }
                    FieldType::Timestamp => {
                        format!("CAST(json_extract_string({raw_expr}, '$.{path}') AS TIMESTAMP)")
                    }
                    FieldType::Object | FieldType::Array | FieldType::Any => {
                        format!("json_extract({raw_expr}, '$.{path}')")
                    }
                }
            }
            Target::ClickHouse => {
                let path_args = segments
                    .iter()
                    .map(|segment| format!("'{segment}'"))
                    .collect::<Vec<_>>()
                    .join(", ");
                match field_type {
                    FieldType::String => format!("JSONExtractString({column}, {path_args})"),
                    FieldType::Integer | FieldType::Duration => {
                        format!("JSONExtract({column}, {path_args}, 'Nullable(Int64)')")
                    }
                    FieldType::Float | FieldType::Decimal => {
                        format!("JSONExtract({column}, {path_args}, 'Nullable(Float64)')")
                    }
                    FieldType::Boolean => {
                        format!("JSONExtract({column}, {path_args}, 'Nullable(Bool)')")
                    }
                    FieldType::Timestamp => format!(
                        "parseDateTime64BestEffortOrNull(JSONExtractString({column}, {path_args}), 3)"
                    ),
                    FieldType::Object | FieldType::Array | FieldType::Any => {
                        format!("JSONExtractRaw({column}, {path_args})")
                    }
                }
            }
            Target::PostgreSQL => {
                let text_expr = postgres_jsonb_path(column, &segments, true);
                match field_type {
                    FieldType::String => text_expr,
                    FieldType::Integer | FieldType::Duration => format!("({text_expr}::bigint)"),
                    FieldType::Float => format!("({text_expr}::double precision)"),
                    FieldType::Decimal => format!("({text_expr}::numeric)"),
                    FieldType::Boolean => format!("({text_expr}::boolean)"),
                    FieldType::Timestamp => format!("({text_expr}::timestamptz)"),
                    FieldType::Object | FieldType::Array | FieldType::Any => {
                        postgres_jsonb_path(column, &segments, false)
                    }
                }
            }
        }
    }

    /// Return all known field names for autocomplete/validation.
    pub fn field_names(&self) -> Vec<&str> {
        self.columns.keys().map(|s| s.as_str()).collect()
    }
}

fn postgres_jsonb_path(column: &str, segments: &[String], as_text: bool) -> String {
    let mut expr = format!("{column}::jsonb");
    let last_index = segments.len().saturating_sub(1);
    for (index, segment) in segments.iter().enumerate() {
        let operator = if as_text && index == last_index {
            "->>"
        } else {
            "->"
        };
        expr.push_str(&format!(" {operator} '{segment}'"));
    }
    format!("({expr})")
}

fn bundled_loza_v1_events() -> &'static Schema {
    static SCHEMA: OnceLock<Schema> = OnceLock::new();
    SCHEMA.get_or_init(|| {
        let document: Value = serde_json::from_str(include_str!("../schemas/loza-v1.json"))
            .expect("valid bundled LOZA schema");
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
        assert_eq!(expr, "JSONExtractString(`raw`, 'service')");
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
            "JSONExtractString(`raw`, 'x\\' OR 1=1 --')"
        );
        assert_eq!(
            schema.column_expr(payload, crate::compiler::Target::PostgreSQL),
            "(\"raw\"::jsonb ->> 'x'' OR 1=1 --')"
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
            r"JSONExtractString(`raw`, 'x\' OR \'1\'=\'1')"
        );
        assert_eq!(
            schema.column_expr(field, crate::compiler::Target::PostgreSQL),
            r#"("raw"::jsonb ->> 'x'' OR ''1''=''1')"#
        );
    }

    #[test]
    fn clickhouse_escapes_backslashes_in_field() {
        let schema = Schema::clickhouse_default();
        assert_eq!(
            schema.column_expr(r"a\b", crate::compiler::Target::ClickHouse),
            r"JSONExtractString(`raw`, 'a\\b')"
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
            "JSONExtractString(`payload`, 'error', 'code')"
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
            r"JSONExtractString(`raw`, 'a', 'b\' OR \'1\'=\'1')"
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
            "CAST(json_extract(\"raw\", '$.delivery_attempts') AS BIGINT)"
        );
        assert_eq!(
            schema.column_expr("delivery_attempts", crate::compiler::Target::ClickHouse),
            "JSONExtract(`raw`, 'delivery_attempts', 'Nullable(Int64)')"
        );
        assert_eq!(
            schema.column_expr("delivery_attempts", crate::compiler::Target::PostgreSQL),
            "((\"raw\"::jsonb ->> 'delivery_attempts')::bigint)"
        );

        assert_eq!(
            schema.column_expr("error.retriable", crate::compiler::Target::DuckDB),
            "CAST(json_extract(\"raw\", '$.error.retriable') AS BOOLEAN)"
        );
        assert_eq!(
            schema.column_expr("error.retriable", crate::compiler::Target::ClickHouse),
            "JSONExtract(`raw`, 'error', 'retriable', 'Nullable(Bool)')"
        );
        assert_eq!(
            schema.column_expr("error.retriable", crate::compiler::Target::PostgreSQL),
            "((\"raw\"::jsonb -> 'error' ->> 'retriable')::boolean)"
        );

        // Scope fields (`collector`, `environment`) must extract as strings
        // so trusted scope predicates compare text against bound string params.
        assert_eq!(
            schema.column_expr("collector", crate::compiler::Target::DuckDB),
            "json_extract_string(\"raw\", '$.collector')"
        );
        assert_eq!(
            schema.column_expr("collector", crate::compiler::Target::ClickHouse),
            "JSONExtractString(`raw`, 'collector')"
        );
        assert_eq!(
            schema.column_expr("collector", crate::compiler::Target::PostgreSQL),
            "(\"raw\"::jsonb ->> 'collector')"
        );

        // Structured and dynamic fields must not be silently stringified.
        assert_eq!(
            schema.column_expr("attrs", crate::compiler::Target::DuckDB),
            "json_extract(\"raw\", '$.attrs')"
        );
        assert_eq!(
            schema.column_expr("attrs", crate::compiler::Target::ClickHouse),
            "JSONExtractRaw(`raw`, 'attrs')"
        );
        assert_eq!(
            schema.column_expr("attrs", crate::compiler::Target::PostgreSQL),
            "(\"raw\"::jsonb -> 'attrs')"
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
            "JSONExtractString(`events`.`raw`, 'message')"
        );
        assert_eq!(
            schema.qualified_column_expr("message", crate::compiler::Target::PostgreSQL),
            "(\"events\".\"raw\"::jsonb ->> 'message')"
        );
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
            "JSONExtractString(`raw`, 'message')"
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
