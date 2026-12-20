use crate::functions::{Arity, ReturnType, AGGREGATE_CATALOG, FUNCTION_CATALOG};
use crate::ir::ValueType;
use serde::{Deserialize, Serialize};

/// Authoritative LQL query contract version exported with the language catalog.
pub const CONTRACT_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Serializable argument-count specification for a scalar function.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AritySpec {
    Exact { count: usize },
    Range { min: usize, max: usize },
    AtLeast { min: usize },
}

impl From<Arity> for AritySpec {
    fn from(arity: Arity) -> Self {
        match arity {
            Arity::Exact(count) => Self::Exact { count },
            Arity::Range(min, max) => Self::Range { min, max },
            Arity::AtLeast(min) => Self::AtLeast { min },
        }
    }
}

/// Serializable return-type specification for a scalar function.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ReturnTypeSpec {
    Fixed { value_type: ValueType },
    Arg { index: usize },
    CommonFrom { start_index: usize },
}

impl From<&ReturnType> for ReturnTypeSpec {
    fn from(returns: &ReturnType) -> Self {
        match returns {
            ReturnType::Fixed(value_type) => Self::Fixed {
                value_type: value_type.clone(),
            },
            ReturnType::Arg(index) => Self::Arg { index: *index },
            ReturnType::CommonFrom(start_index) => Self::CommonFrom {
                start_index: *start_index,
            },
        }
    }
}

/// Metadata for a single built-in LQL scalar function.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FunctionCatalogEntry {
    pub name: String,
    pub arity: AritySpec,
    pub returns: ReturnTypeSpec,
    pub description: String,
}

/// Structured language metadata exported by the LQL compiler for editor tooling.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LanguageCatalog {
    pub contract_version: String,
    pub keywords: Vec<String>,
    pub aggregates: Vec<String>,
    pub operators: Vec<String>,
    pub comparison_operators: Vec<String>,
    pub duration_units: Vec<String>,
    pub functions: Vec<FunctionCatalogEntry>,
    pub fields: Vec<String>,
}

fn function_description(name: &str) -> &'static str {
    match name {
        "ago" => "Subtracts the given duration from the current UTC timestamp.",
        "bin" => "Rounds a timestamp or numeric value down to a multiple of the given bin size.",
        "now" => "Returns the current UTC timestamp.",
        "coalesce" => "Returns the first non-null argument.",
        "if" => "Evaluates a boolean condition and returns the second argument if true, otherwise the third.",
        "isempty" => "Returns true if the string is null or empty.",
        "isnotempty" => "Returns true if the string is non-null and non-empty.",
        "strlen" => "Returns the character length of a string.",
        "tolower" => "Converts a string to lowercase.",
        "toupper" => "Converts a string to uppercase.",
        "trim" => "Removes leading and trailing whitespace from a string.",
        "substring" => "Extracts a substring starting at the given offset with the given length.",
        "replace" => "Replaces occurrences of a target substring with a replacement string.",
        "split" => "Splits a string into an array using the given delimiter.",
        "array_length" => "Returns the number of elements in an array.",
        "typeof" => "Returns the runtime type name of an expression.",
        "to_string" => "Converts a value to its string representation.",
        "to_int" => "Converts a value to a 64-bit integer.",
        "to_float" => "Converts a value to a floating-point number.",
        "abs" => "Returns the absolute value of a number.",
        "round" => "Rounds a number to the nearest integer or specified decimal places.",
        "floor" => "Rounds a number down to the nearest integer.",
        "ceil" => "Rounds a number up to the nearest integer.",
        "is_null" => "Returns true if the expression evaluates to null.",
        "is_not_null" => "Returns true if the expression does not evaluate to null.",
        "date_part" => "Extracts a named date/time component from a timestamp.",
        "get" => "Extracts a field value from an object or dynamic attribute map.",
        "log" => "Returns the natural logarithm of a positive number.",
        "sqrt" => "Returns the square root of a non-negative number.",
        _ => "Built-in LQL scalar function.",
    }
}

/// Build the authoritative LQL language catalog from the compiler's own tables.
pub fn language_catalog() -> LanguageCatalog {
    let functions = FUNCTION_CATALOG
        .iter()
        .map(|sig| FunctionCatalogEntry {
            name: sig.name.to_string(),
            arity: AritySpec::from(sig.arity),
            returns: ReturnTypeSpec::from(&sig.returns),
            description: function_description(sig.name).to_string(),
        })
        .collect();

    LanguageCatalog {
        contract_version: CONTRACT_VERSION.to_string(),
        keywords: [
            "from",
            "where",
            "summarize",
            "by",
            "sort",
            "order",
            "limit",
            "take",
            "offset",
            "skip",
            "distinct",
            "project",
            "select",
            "extend",
            "let",
            "top",
            "timeseries",
            "as",
            "asc",
            "desc",
            "and",
            "or",
            "not",
            "in",
            "between",
            "true",
            "false",
            "null",
            "nulls",
        ]
        .into_iter()
        .map(String::from)
        .collect(),
        aggregates: AGGREGATE_CATALOG
            .iter()
            .map(|sig| sig.name.to_string())
            .collect(),
        operators: ["contains", "has", "startswith", "endswith", "matches"]
            .into_iter()
            .map(String::from)
            .collect(),
        comparison_operators: ["=", "!=", "=~", "!~", "<", "<=", ">", ">="]
            .into_iter()
            .map(String::from)
            .collect(),
        duration_units: ["ms", "s", "m", "h", "d", "w"]
            .into_iter()
            .map(String::from)
            .collect(),
        functions,
        fields: crate::known_fields(),
    }
}

/// Serialize the authoritative LQL language catalog as pretty-printed JSON.
pub fn language_catalog_json() -> String {
    serde_json::to_string_pretty(&language_catalog()).unwrap_or_else(|_| "{}".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_matches_function_catalog_one_to_one() {
        let catalog = language_catalog();
        assert_eq!(catalog.functions.len(), FUNCTION_CATALOG.len());
        assert_eq!(catalog.functions.len(), 29);

        let names: Vec<&str> = catalog.functions.iter().map(|f| f.name.as_str()).collect();
        for sig in FUNCTION_CATALOG {
            assert!(
                names.contains(&sig.name),
                "missing function {} from language catalog",
                sig.name
            );
        }
        for unsupported in ["lower", "upper", "concat", "format"] {
            assert!(
                !names.contains(&unsupported),
                "unsupported function {} must not appear in catalog",
                unsupported
            );
        }
    }

    #[test]
    fn catalog_excludes_unsupported_operators_and_includes_real_ones() {
        let catalog = language_catalog();
        assert!(!catalog.operators.iter().any(|op| op == "like"));
        assert!(catalog.operators.iter().any(|op| op == "contains"));
        assert!(catalog.operators.iter().any(|op| op == "matches"));
        assert!(catalog.comparison_operators.iter().any(|op| op == "=~"));
        assert!(catalog.comparison_operators.iter().any(|op| op == "!~"));
        assert!(!catalog.comparison_operators.iter().any(|op| op == "=="));
    }

    #[test]
    fn catalog_fields_are_sorted_and_non_empty() {
        let catalog = language_catalog();
        assert!(!catalog.fields.is_empty());
        let mut sorted = catalog.fields.clone();
        sorted.sort();
        assert_eq!(catalog.fields, sorted);
        assert_eq!(catalog.contract_version, env!("CARGO_PKG_VERSION"));
    }

    #[test]
    fn catalog_json_round_trips() {
        let json = language_catalog_json();
        let decoded: LanguageCatalog = serde_json::from_str(&json).expect("valid catalog json");
        assert_eq!(decoded, language_catalog());
    }
}
