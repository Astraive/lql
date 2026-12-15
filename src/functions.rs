use crate::ast::{Duration, DurationUnit, Expr};
use crate::error::LqlError;
use crate::ir::ValueType;
use serde::{Deserialize, Serialize};
use std::time::{SystemTime, UNIX_EPOCH};

/// Compute the timestamp for `ago(duration)` — current time minus the duration.
pub fn ago_millis(d: &Duration) -> u64 {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    now.saturating_sub(d.to_millis())
}

/// Format a duration as a DuckDB INTERVAL literal.
pub fn duration_to_duckdb_interval(d: &Duration) -> String {
    match d.unit {
        DurationUnit::Milliseconds => format!("INTERVAL '{}' MILLISECOND", d.value),
        DurationUnit::Seconds => format!("INTERVAL '{}' SECOND", d.value),
        DurationUnit::Minutes => format!("INTERVAL '{}' MINUTE", d.value),
        DurationUnit::Hours => format!("INTERVAL '{}' HOUR", d.value),
        DurationUnit::Days => format!("INTERVAL '{}' DAY", d.value),
        DurationUnit::Weeks => format!("INTERVAL '{}' DAY", d.value.saturating_mul(7)),
    }
}

/// Format a duration as a ClickHouse INTERVAL literal.
pub fn duration_to_clickhouse_interval(d: &Duration) -> String {
    match d.unit {
        DurationUnit::Milliseconds => format!("toIntervalMillisecond({})", d.value),
        DurationUnit::Seconds => format!("toIntervalSecond({})", d.value),
        DurationUnit::Minutes => format!("toIntervalMinute({})", d.value),
        DurationUnit::Hours => format!("toIntervalHour({})", d.value),
        DurationUnit::Days => format!("toIntervalDay({})", d.value),
        DurationUnit::Weeks => format!("toIntervalDay({})", d.value.saturating_mul(7)),
    }
}

/// Argument-count requirement for a shared LQL scalar function.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Arity {
    /// Exactly `n` arguments.
    Exact(usize),
    /// Any argument count in the inclusive range `min..=max`.
    Range(usize, usize),
    /// At least `n` arguments.
    AtLeast(usize),
}

impl Arity {
    /// Return whether `count` satisfies this requirement.
    pub fn accepts(self, count: usize) -> bool {
        match self {
            Self::Exact(n) => count == n,
            Self::Range(min, max) => (min..=max).contains(&count),
            Self::AtLeast(min) => count >= min,
        }
    }
}

/// Expected type constraint for a scalar function parameter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParamType {
    /// Any value type.
    Any,
    /// Boolean value (`bool`).
    Bool,
    /// Integer value (`int`).
    Int,
    /// Any numeric value (`int`, `float`, `decimal`).
    Numeric,
    /// String value (`string`).
    String,
    /// Timestamp value (`timestamp`).
    Timestamp,
    /// Duration value (`duration`).
    Duration,
    /// Array value (`array`).
    Array,
}

impl ParamType {
    /// Human-readable label used in type diagnostics.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Any => "any",
            Self::Bool => "bool",
            Self::Int => "int",
            Self::Numeric => "numeric",
            Self::String => "string",
            Self::Timestamp => "timestamp",
            Self::Duration => "duration",
            Self::Array => "array",
        }
    }
}

/// Parameter type specification for a shared LQL scalar function.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParamRule {
    /// Positional parameter types (for `Exact` or `Range` arity).
    Positional(&'static [ParamType]),
    /// Every argument must satisfy the same parameter type (for `AtLeast` arity).
    Variadic(ParamType),
}

impl ParamRule {
    /// Return the expected parameter type at zero-based argument position `index`.
    pub fn expected_at(self, index: usize) -> ParamType {
        match self {
            Self::Positional(params) => params.get(index).copied().unwrap_or(ParamType::Any),
            Self::Variadic(param) => param,
        }
    }
}

/// How the result type of a shared LQL scalar function is resolved.
#[derive(Debug, Clone, PartialEq)]
pub enum ReturnType {
    /// The same type for every call.
    Fixed(ValueType),
    /// The type of argument `index` (zero based).
    Arg(usize),
    /// The common compatible type across all arguments starting at `index`.
    CommonFrom(usize),
}

/// How the nullability of a shared LQL scalar function result is resolved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NullabilityRule {
    /// Never produces `null` regardless of argument nullability.
    NonNull,
    /// Nullable when any argument is nullable.
    AnyArg,
    /// Nullable only when all arguments are nullable (e.g., `coalesce`).
    AllArgs,
    /// Nullable when any argument from `index` onward is nullable (e.g., `if`).
    AnyArgFrom(usize),
}

/// One entry in the shared LQL scalar function catalog.
#[derive(Debug, Clone)]
pub struct FunctionSignature {
    pub name: &'static str,
    pub arity: Arity,
    pub params: ParamRule,
    pub returns: ReturnType,
    pub nullability: NullabilityRule,
}

/// The single source of truth for LQL scalar functions. All built-in checks,
/// arity validation, parameter checks, nullability and result-type inference
/// derive from this catalog.
pub static FUNCTION_CATALOG: &[FunctionSignature] = &[
    FunctionSignature {
        name: "ago",
        arity: Arity::Exact(1),
        params: ParamRule::Positional(&[ParamType::Duration]),
        returns: ReturnType::Fixed(ValueType::Timestamp),
        nullability: NullabilityRule::AnyArg,
    },
    FunctionSignature {
        name: "bin",
        arity: Arity::Exact(2),
        params: ParamRule::Positional(&[ParamType::Timestamp, ParamType::Duration]),
        returns: ReturnType::Fixed(ValueType::Timestamp),
        nullability: NullabilityRule::AnyArg,
    },
    FunctionSignature {
        name: "now",
        arity: Arity::Exact(0),
        params: ParamRule::Positional(&[]),
        returns: ReturnType::Fixed(ValueType::Timestamp),
        nullability: NullabilityRule::NonNull,
    },
    FunctionSignature {
        name: "coalesce",
        arity: Arity::AtLeast(1),
        params: ParamRule::Variadic(ParamType::Any),
        returns: ReturnType::CommonFrom(0),
        nullability: NullabilityRule::AllArgs,
    },
    FunctionSignature {
        name: "if",
        arity: Arity::Exact(3),
        params: ParamRule::Positional(&[ParamType::Bool, ParamType::Any, ParamType::Any]),
        returns: ReturnType::CommonFrom(1),
        nullability: NullabilityRule::AnyArgFrom(1),
    },
    FunctionSignature {
        name: "isempty",
        arity: Arity::Exact(1),
        params: ParamRule::Positional(&[ParamType::String]),
        returns: ReturnType::Fixed(ValueType::Bool),
        nullability: NullabilityRule::NonNull,
    },
    FunctionSignature {
        name: "isnotempty",
        arity: Arity::Exact(1),
        params: ParamRule::Positional(&[ParamType::String]),
        returns: ReturnType::Fixed(ValueType::Bool),
        nullability: NullabilityRule::NonNull,
    },
    FunctionSignature {
        name: "strlen",
        arity: Arity::Exact(1),
        params: ParamRule::Positional(&[ParamType::String]),
        returns: ReturnType::Fixed(ValueType::Int),
        nullability: NullabilityRule::AnyArg,
    },
    FunctionSignature {
        name: "tolower",
        arity: Arity::Exact(1),
        params: ParamRule::Positional(&[ParamType::String]),
        returns: ReturnType::Fixed(ValueType::String),
        nullability: NullabilityRule::AnyArg,
    },
    FunctionSignature {
        name: "toupper",
        arity: Arity::Exact(1),
        params: ParamRule::Positional(&[ParamType::String]),
        returns: ReturnType::Fixed(ValueType::String),
        nullability: NullabilityRule::AnyArg,
    },
    FunctionSignature {
        name: "trim",
        arity: Arity::Exact(1),
        params: ParamRule::Positional(&[ParamType::String]),
        returns: ReturnType::Fixed(ValueType::String),
        nullability: NullabilityRule::AnyArg,
    },
    FunctionSignature {
        name: "substring",
        arity: Arity::Exact(3),
        params: ParamRule::Positional(&[ParamType::String, ParamType::Int, ParamType::Int]),
        returns: ReturnType::Fixed(ValueType::String),
        nullability: NullabilityRule::AnyArg,
    },
    FunctionSignature {
        name: "replace",
        arity: Arity::Exact(3),
        params: ParamRule::Positional(&[ParamType::String, ParamType::String, ParamType::String]),
        returns: ReturnType::Fixed(ValueType::String),
        nullability: NullabilityRule::AnyArg,
    },
    FunctionSignature {
        name: "split",
        arity: Arity::Exact(2),
        params: ParamRule::Positional(&[ParamType::String, ParamType::String]),
        returns: ReturnType::Fixed(ValueType::Array),
        nullability: NullabilityRule::AnyArg,
    },
    FunctionSignature {
        name: "array_length",
        arity: Arity::Exact(1),
        params: ParamRule::Positional(&[ParamType::Array]),
        returns: ReturnType::Fixed(ValueType::Int),
        nullability: NullabilityRule::AnyArg,
    },
    FunctionSignature {
        name: "typeof",
        arity: Arity::Exact(1),
        params: ParamRule::Positional(&[ParamType::Any]),
        returns: ReturnType::Fixed(ValueType::String),
        nullability: NullabilityRule::NonNull,
    },
    FunctionSignature {
        name: "to_string",
        arity: Arity::Exact(1),
        params: ParamRule::Positional(&[ParamType::Any]),
        returns: ReturnType::Fixed(ValueType::String),
        nullability: NullabilityRule::AnyArg,
    },
    FunctionSignature {
        name: "to_int",
        arity: Arity::Exact(1),
        params: ParamRule::Positional(&[ParamType::Any]),
        returns: ReturnType::Fixed(ValueType::Int),
        nullability: NullabilityRule::AnyArg,
    },
    FunctionSignature {
        name: "to_float",
        arity: Arity::Exact(1),
        params: ParamRule::Positional(&[ParamType::Any]),
        returns: ReturnType::Fixed(ValueType::Float),
        nullability: NullabilityRule::AnyArg,
    },
    FunctionSignature {
        name: "abs",
        arity: Arity::Exact(1),
        params: ParamRule::Positional(&[ParamType::Numeric]),
        returns: ReturnType::Arg(0),
        nullability: NullabilityRule::AnyArg,
    },
    FunctionSignature {
        name: "round",
        arity: Arity::Range(1, 2),
        params: ParamRule::Positional(&[ParamType::Numeric, ParamType::Int]),
        returns: ReturnType::Arg(0),
        nullability: NullabilityRule::AnyArg,
    },
    FunctionSignature {
        name: "floor",
        arity: Arity::Exact(1),
        params: ParamRule::Positional(&[ParamType::Numeric]),
        returns: ReturnType::Arg(0),
        nullability: NullabilityRule::AnyArg,
    },
    FunctionSignature {
        name: "ceil",
        arity: Arity::Exact(1),
        params: ParamRule::Positional(&[ParamType::Numeric]),
        returns: ReturnType::Arg(0),
        nullability: NullabilityRule::AnyArg,
    },
    FunctionSignature {
        name: "log",
        arity: Arity::Exact(1),
        params: ParamRule::Positional(&[ParamType::Numeric]),
        returns: ReturnType::Fixed(ValueType::Float),
        nullability: NullabilityRule::AnyArg,
    },
    FunctionSignature {
        name: "sqrt",
        arity: Arity::Exact(1),
        params: ParamRule::Positional(&[ParamType::Numeric]),
        returns: ReturnType::Fixed(ValueType::Float),
        nullability: NullabilityRule::AnyArg,
    },
];

/// Serializable catalog entry describing a built-in scalar function.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FunctionMetadata {
    pub name: String,
    pub arity: String,
    pub min_args: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_args: Option<usize>,
    pub return_type: String,
}

/// Convert a single [`FunctionSignature`] into serializable [`FunctionMetadata`].
pub fn signature_metadata(signature: &FunctionSignature) -> FunctionMetadata {
    let (arity, min_args, max_args) = match signature.arity {
        Arity::Exact(n) => (format!("{n}"), n, Some(n)),
        Arity::Range(min, max) => (format!("{min}..={max}"), min, Some(max)),
        Arity::AtLeast(min) => (format!("{min}+"), min, None),
    };
    let return_type = match &signature.returns {
        ReturnType::Fixed(vt) => format!("{vt:?}").to_ascii_lowercase(),
        ReturnType::Arg(idx) => format!("arg({idx})"),
        ReturnType::CommonFrom(idx) => format!("common({idx}..)"),
    };
    FunctionMetadata {
        name: signature.name.to_string(),
        arity,
        min_args,
        max_args,
        return_type,
    }
}

/// Return structured metadata for every function in [`FUNCTION_CATALOG`],
/// sorted deterministically by function name.
pub fn catalog_metadata() -> Vec<FunctionMetadata> {
    let mut entries: Vec<FunctionMetadata> =
        FUNCTION_CATALOG.iter().map(signature_metadata).collect();
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    entries
}

/// Look up a built-in's signature by (case-insensitive) name.
pub fn function_signature(name: &str) -> Option<&'static FunctionSignature> {
    let lower = name.to_ascii_lowercase();
    FUNCTION_CATALOG
        .iter()
        .find(|signature| signature.name == lower)
}

/// Return whether a function is part of the shared LQL scalar catalog.
pub fn is_builtin_function(name: &str) -> bool {
    function_signature(name).is_some()
}

/// Validate the argument count for a shared LQL scalar function.
///
/// Adding a built-in now requires a single catalog entry, so validation sites
/// can no longer disagree about which functions exist or how many arguments
/// they accept. An unknown name is reported as an error so callers cannot
/// silently skip validation.
pub fn validate_function_arity(name: &str, args: &[Expr]) -> Result<(), LqlError> {
    match function_signature(name) {
        Some(signature) if signature.arity.accepts(args.len()) => Ok(()),
        Some(signature) => Err(LqlError::Compile {
            message: format!(
                "{}() requires a valid argument count; received {}",
                signature.name,
                args.len()
            ),
            span: None,
        }),
        None => Err(LqlError::Compile {
            message: format!("unknown function '{}'", name),
            span: None,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ago_1h() {
        let d = Duration {
            value: 1,
            unit: DurationUnit::Hours,
        };
        let ts = ago_millis(&d);
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        assert!(ts < now);
        assert!(now - ts >= 3_600_000 - 1000); // within 1s tolerance
    }

    #[test]
    fn duration_to_intervals() {
        let d = Duration {
            value: 5,
            unit: DurationUnit::Minutes,
        };
        assert_eq!(duration_to_duckdb_interval(&d), "INTERVAL '5' MINUTE");
        assert_eq!(duration_to_clickhouse_interval(&d), "toIntervalMinute(5)");
    }

    #[test]
    fn shared_catalog_covers_if_and_rejects_bad_arity() {
        assert!(is_builtin_function("IF"));
        assert!(validate_function_arity("if", &[]).is_err());
        assert!(validate_function_arity(
            "if",
            &[
                Expr::Literal(crate::ast::Literal::Bool(true)),
                Expr::Literal(crate::ast::Literal::Integer(1)),
                Expr::Literal(crate::ast::Literal::Integer(0)),
            ],
        )
        .is_ok());
    }

    #[test]
    fn catalog_drives_every_validation_site() {
        let mut names = std::collections::HashSet::new();
        for signature in FUNCTION_CATALOG {
            assert!(
                names.insert(signature.name),
                "duplicate catalog entry: {}",
                signature.name
            );
            assert!(
                is_builtin_function(signature.name),
                "catalog entry missing from builtin lookup: {}",
                signature.name
            );
            assert!(
                is_builtin_function(&signature.name.to_ascii_uppercase()),
                "builtin lookup is not case-insensitive: {}",
                signature.name
            );

            let valid_count = (0..=4)
                .find(|count| signature.arity.accepts(*count))
                .expect("catalog arity must accept at least one argument count");
            let valid_args = vec![Expr::Literal(crate::ast::Literal::Integer(1)); valid_count];
            assert!(
                validate_function_arity(signature.name, &valid_args).is_ok(),
                "valid arity rejected: {}",
                signature.name
            );
            if let Some(invalid_count) = (0..=8).find(|count| !signature.arity.accepts(*count)) {
                let invalid_args =
                    vec![Expr::Literal(crate::ast::Literal::Integer(1)); invalid_count];
                assert!(
                    validate_function_arity(signature.name, &invalid_args).is_err(),
                    "invalid arity accepted: {}",
                    signature.name
                );
            }
        }
        assert!(!is_builtin_function("definitely_not_a_builtin"));
        assert!(validate_function_arity("definitely_not_a_builtin", &[]).is_err());
    }

    #[test]
    fn catalog_signatures_declare_expected_return_types_params_and_nullability() {
        for signature in FUNCTION_CATALOG {
            match (signature.arity, signature.params) {
                (Arity::Exact(n), ParamRule::Positional(params)) => {
                    assert_eq!(
                        params.len(),
                        n,
                        "positional params length must match exact arity for {}",
                        signature.name
                    );
                }
                (Arity::Range(_, max), ParamRule::Positional(params)) => {
                    assert_eq!(
                        params.len(),
                        max,
                        "positional params length must match max arity for {}",
                        signature.name
                    );
                }
                (Arity::AtLeast(_), ParamRule::Variadic(_)) => {}
                other => panic!(
                    "unexpected arity/param rule combination for {}: {:?}",
                    signature.name, other
                ),
            }
        }

        assert_eq!(
            function_signature("split").unwrap().returns,
            ReturnType::Fixed(ValueType::Array)
        );
        assert_eq!(
            function_signature("array_length").unwrap().returns,
            ReturnType::Fixed(ValueType::Int)
        );
        assert_eq!(
            function_signature("log").unwrap().returns,
            ReturnType::Fixed(ValueType::Float)
        );
        assert_eq!(
            function_signature("sqrt").unwrap().returns,
            ReturnType::Fixed(ValueType::Float)
        );
        assert_eq!(
            function_signature("coalesce").unwrap().returns,
            ReturnType::CommonFrom(0)
        );
        assert_eq!(
            function_signature("if").unwrap().returns,
            ReturnType::CommonFrom(1)
        );

        assert_eq!(
            function_signature("isempty").unwrap().params,
            ParamRule::Positional(&[ParamType::String])
        );
        assert_eq!(
            function_signature("isnotempty").unwrap().params,
            ParamRule::Positional(&[ParamType::String])
        );
        assert_eq!(
            function_signature("array_length").unwrap().params,
            ParamRule::Positional(&[ParamType::Array])
        );

        for name in ["now", "isempty", "isnotempty", "typeof"] {
            assert_eq!(
                function_signature(name).unwrap().nullability,
                NullabilityRule::NonNull,
                "{name} must be non-nullable"
            );
        }
        assert_eq!(
            function_signature("coalesce").unwrap().nullability,
            NullabilityRule::AllArgs
        );
        assert_eq!(
            function_signature("if").unwrap().nullability,
            NullabilityRule::AnyArgFrom(1)
        );
    }
}
