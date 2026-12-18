use crate::functions::{Arity, ReturnType, AGGREGATE_CATALOG, FUNCTION_CATALOG};
use crate::ir::ValueType;
use crate::lexer::{
    SymbolicOperatorCategory, WordCategory, DURATION_UNIT_SPECS, LINE_COMMENT_PREFIX,
    PARAMETER_PREFIX, SYMBOLIC_OPERATOR_SPECS, WORD_SPECS,
};
use crate::schema::LOZA_V1_SCHEMA_JSON;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Machine-readable LQL language manifest exported from compiler tables.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LanguageManifest {
    pub schema_version: String,
    pub lql_version: String,
    pub comments: CommentRules,
    pub parameters: ParameterRules,
    pub keywords: Vec<String>,
    pub aggregates: Vec<String>,
    pub operators: OperatorManifest,
    pub aliases: Vec<AliasEntry>,
    pub duration_units: Vec<String>,
    pub functions: Vec<FunctionManifest>,
    pub canonical_fields: Vec<CanonicalFieldManifest>,
}

/// Comment syntax rules supported by the LQL lexer.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CommentRules {
    pub line: String,
    pub block: Option<(String, String)>,
}

/// Named parameter syntax rules supported by the LQL lexer.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ParameterRules {
    pub prefix: String,
    pub pattern: String,
}

/// Infix word and symbolic operators supported by the LQL lexer.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct OperatorManifest {
    pub infix: Vec<String>,
    pub comparison: Vec<String>,
    pub logical: Vec<String>,
    pub arithmetic: Vec<String>,
    pub pipe: String,
}

/// Mapping from a lexer alias to its canonical token name and category.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AliasEntry {
    pub alias: String,
    pub canonical: String,
    pub category: String,
}

/// Scalar function metadata derived from [`FUNCTION_CATALOG`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FunctionManifest {
    pub name: String,
    pub arity: ArityManifest,
    pub returns: ReturnTypeManifest,
}

/// Serializable representation of [`Arity`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ArityManifest {
    Exact { count: usize },
    Range { min: usize, max: usize },
    AtLeast { min: usize },
}

/// Serializable representation of [`ReturnType`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ReturnTypeManifest {
    Fixed { value_type: String },
    Arg { index: usize },
    CommonFrom { start_index: usize },
}

/// Canonical event field metadata derived from `schemas/loza-v1.json`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CanonicalFieldManifest {
    pub name: String,
    pub field_type: String,
    pub nullable: bool,
    pub structured: bool,
    pub physical: PhysicalStorageManifest,
}

/// Physical storage mode for a canonical field.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PhysicalStorageManifest {
    pub storage: String,
}

fn value_type_name(value_type: &ValueType) -> &'static str {
    match value_type {
        ValueType::Bool => "bool",
        ValueType::Int => "int",
        ValueType::Float => "float",
        ValueType::Decimal => "decimal",
        ValueType::String => "string",
        ValueType::Timestamp => "timestamp",
        ValueType::Duration => "duration",
        ValueType::Json => "json",
        ValueType::Array => "array",
        ValueType::Object => "object",
        ValueType::Dynamic => "dynamic",
        ValueType::Unknown => "unknown",
    }
}

fn category_name(category: WordCategory) -> &'static str {
    match category {
        WordCategory::Keyword => "keyword",
        WordCategory::Operator => "operator",
        WordCategory::Aggregate => "aggregate",
    }
}

fn canonical_fields_from_schema() -> Vec<CanonicalFieldManifest> {
    let document: Value =
        serde_json::from_str(LOZA_V1_SCHEMA_JSON).expect("valid bundled LOZA v1 schema");
    let fields = document
        .get("sources")
        .and_then(|sources| sources.get("events"))
        .and_then(|events| events.get("fields"))
        .and_then(Value::as_array)
        .expect("bundled LOZA v1 events fields");

    let mut result: Vec<CanonicalFieldManifest> = fields
        .iter()
        .map(|field| {
            let name = field
                .get("name")
                .and_then(Value::as_str)
                .expect("field name")
                .to_string();
            let field_type = field
                .get("field_type")
                .and_then(Value::as_str)
                .expect("field_type")
                .to_string();
            let nullable = field
                .get("nullable")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let structured = field
                .get("structured")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let storage = field
                .get("physical")
                .and_then(|physical| physical.get("storage"))
                .and_then(Value::as_str)
                .expect("physical.storage")
                .to_string();

            CanonicalFieldManifest {
                name,
                field_type,
                nullable,
                structured,
                physical: PhysicalStorageManifest { storage },
            }
        })
        .collect();

    result.sort_by(|a, b| a.name.cmp(&b.name));
    result
}

/// Build the complete LQL language manifest directly from compiler tables.
pub fn language_manifest() -> LanguageManifest {
    let keywords: Vec<String> = WORD_SPECS
        .iter()
        .filter(|spec| spec.category == WordCategory::Keyword)
        .map(|spec| spec.canonical.to_string())
        .collect();

    let aggregates: Vec<String> = AGGREGATE_CATALOG
        .iter()
        .map(|sig| sig.name.to_string())
        .collect();

    let infix_operators: Vec<String> = WORD_SPECS
        .iter()
        .filter(|spec| spec.category == WordCategory::Operator)
        .map(|spec| spec.canonical.to_string())
        .collect();

    let aliases: Vec<AliasEntry> = WORD_SPECS
        .iter()
        .flat_map(|spec| {
            spec.aliases.iter().map(move |alias| AliasEntry {
                alias: (*alias).to_string(),
                canonical: spec.canonical.to_string(),
                category: category_name(spec.category).to_string(),
            })
        })
        .chain(AGGREGATE_CATALOG.iter().flat_map(|sig| {
            sig.aliases.iter().map(move |alias| AliasEntry {
                alias: (*alias).to_string(),
                canonical: sig.name.to_string(),
                category: "aggregate".to_string(),
            })
        }))
        .collect();

    let duration_units: Vec<String> = DURATION_UNIT_SPECS
        .iter()
        .flat_map(|spec| {
            std::iter::once(spec.canonical)
                .chain(spec.aliases.iter().copied())
                .map(String::from)
        })
        .collect();

    let functions: Vec<FunctionManifest> = FUNCTION_CATALOG
        .iter()
        .map(|sig| FunctionManifest {
            name: sig.name.to_string(),
            arity: match sig.arity {
                Arity::Exact(count) => ArityManifest::Exact { count },
                Arity::Range(min, max) => ArityManifest::Range { min, max },
                Arity::AtLeast(min) => ArityManifest::AtLeast { min },
            },
            returns: match &sig.returns {
                ReturnType::Fixed(vt) => ReturnTypeManifest::Fixed {
                    value_type: value_type_name(vt).to_string(),
                },
                ReturnType::Arg(index) => ReturnTypeManifest::Arg { index: *index },
                ReturnType::CommonFrom(start_index) => ReturnTypeManifest::CommonFrom {
                    start_index: *start_index,
                },
            },
        })
        .collect();

    let comparison_operators: Vec<String> = SYMBOLIC_OPERATOR_SPECS
        .iter()
        .filter(|spec| spec.category == SymbolicOperatorCategory::Comparison)
        .map(|spec| spec.symbol.to_string())
        .collect();

    let logical_operators: Vec<String> = SYMBOLIC_OPERATOR_SPECS
        .iter()
        .filter(|spec| spec.category == SymbolicOperatorCategory::Logical)
        .map(|spec| spec.symbol.to_string())
        .collect();

    let arithmetic_operators: Vec<String> = SYMBOLIC_OPERATOR_SPECS
        .iter()
        .filter(|spec| spec.category == SymbolicOperatorCategory::Arithmetic)
        .map(|spec| spec.symbol.to_string())
        .collect();

    let pipe_operator = SYMBOLIC_OPERATOR_SPECS
        .iter()
        .find(|spec| spec.category == SymbolicOperatorCategory::Pipe)
        .expect("pipe operator spec")
        .symbol
        .to_string();

    LanguageManifest {
        schema_version: "1".to_string(),
        lql_version: env!("CARGO_PKG_VERSION").to_string(),
        comments: CommentRules {
            line: LINE_COMMENT_PREFIX.to_string(),
            block: None,
        },
        parameters: ParameterRules {
            prefix: PARAMETER_PREFIX.to_string(),
            pattern: r"\$[a-zA-Z0-9_]+".to_string(),
        },
        keywords,
        aggregates,
        operators: OperatorManifest {
            infix: infix_operators,
            comparison: comparison_operators,
            logical: logical_operators,
            arithmetic: arithmetic_operators,
            pipe: pipe_operator,
        },
        aliases,
        duration_units,
        functions,
        canonical_fields: canonical_fields_from_schema(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_exports_complete_compiler_tables() {
        let manifest = language_manifest();

        assert_eq!(manifest.functions.len(), FUNCTION_CATALOG.len());
        assert_eq!(manifest.aggregates.len(), AGGREGATE_CATALOG.len());
        assert_eq!(manifest.canonical_fields.len(), 85);
        assert_eq!(manifest.aliases.len(), 15);
        assert_eq!(manifest.comments.line, "#");
        assert!(manifest.comments.block.is_none());
        assert_eq!(manifest.parameters.prefix, "$");
        assert!(
            manifest.keywords.contains(&"ago".to_string()),
            "reserved word 'ago' must be present in manifest keywords"
        );
        assert!(
            manifest.keywords.contains(&"let".to_string()),
            "reserved word 'let' must be present in manifest keywords"
        );
        assert!(
            !manifest.aliases.iter().any(|a| a.alias == "dcountif"),
            "removed alias 'dcountif' must not be present in manifest aliases"
        );

        // Verify all functions match FUNCTION_CATALOG
        let fn_names: Vec<&str> = manifest.functions.iter().map(|f| f.name.as_str()).collect();
        for sig in FUNCTION_CATALOG {
            assert!(
                fn_names.contains(&sig.name),
                "missing function {}",
                sig.name
            );
        }

        // Verify all aggregates match AGGREGATE_CATALOG
        for sig in AGGREGATE_CATALOG {
            assert!(
                manifest.aggregates.iter().any(|name| name == sig.name),
                "missing aggregate {}",
                sig.name
            );
        }

        // Verify unsupported functions/operators are absent
        for forbidden in ["lower", "upper", "concat", "format"] {
            assert!(!fn_names.contains(&forbidden));
        }
        assert!(!manifest.operators.infix.contains(&"like".to_string()));
        assert!(!manifest.operators.comparison.contains(&"==".to_string()));

        // Verify symbolic operators
        for op in ["=~", "!~", "!=", "<=", ">=", "=", "<", ">"] {
            assert!(manifest.operators.comparison.contains(&op.to_string()));
        }
        assert!(manifest.operators.logical.contains(&"&&".to_string()));
        assert!(manifest.operators.logical.contains(&"||".to_string()));
        assert_eq!(manifest.operators.pipe, "|");

        // Verify long duration units
        for unit in [
            "ms", "s", "seconds", "m", "minutes", "h", "hours", "d", "days", "w", "weeks",
        ] {
            assert!(
                manifest.duration_units.contains(&unit.to_string()),
                "missing duration unit {unit}"
            );
        }

        // Verify canonical field metadata from loza-v1.json
        let error_type = manifest
            .canonical_fields
            .iter()
            .find(|f| f.name == "error.type")
            .expect("error.type field");
        assert_eq!(error_type.field_type, "string");
        assert!(error_type.nullable);
        assert!(!error_type.structured);
        assert_eq!(error_type.physical.storage, "raw");

        let error_message = manifest
            .canonical_fields
            .iter()
            .find(|f| f.name == "error.message")
            .expect("error.message field");
        assert_eq!(error_message.field_type, "string");
        assert!(error_message.nullable);
        assert!(!error_message.structured);
        assert_eq!(error_message.physical.storage, "raw");

        let http_status = manifest
            .canonical_fields
            .iter()
            .find(|f| f.name == "http.status_code")
            .expect("http.status_code field");
        assert_eq!(http_status.field_type, "int");
        assert_eq!(http_status.physical.storage, "projection");
    }

    #[test]
    fn manifest_round_trips_as_json() {
        let manifest = language_manifest();
        let json = serde_json::to_string_pretty(&manifest).expect("serialize manifest");
        let parsed: LanguageManifest = serde_json::from_str(&json).expect("deserialize manifest");
        assert_eq!(manifest, parsed);
    }

    #[test]
    fn manifest_words_and_symbolic_operators_match_lexer_tables() {
        use crate::lexer::Lexer;

        for spec in WORD_SPECS {
            let expected = (spec.token)();
            let tokens = Lexer::new(spec.canonical)
                .tokenize()
                .expect("canonical word must tokenize");
            assert_eq!(tokens, vec![expected.clone()], "word {}", spec.canonical);
            for alias in spec.aliases {
                let alias_tokens = Lexer::new(alias)
                    .tokenize()
                    .expect("alias word must tokenize");
                assert_eq!(alias_tokens, vec![expected.clone()], "alias {alias}");
            }
        }

        for spec in SYMBOLIC_OPERATOR_SPECS {
            let expected = (spec.token)();
            let tokens = Lexer::new(spec.symbol)
                .tokenize()
                .expect("symbolic operator must tokenize");
            assert_eq!(tokens, vec![expected], "operator {}", spec.symbol);
        }
    }
}
