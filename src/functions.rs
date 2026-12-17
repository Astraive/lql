use crate::ast::{AggFunction, Duration, DurationUnit, Expr};
use crate::compiler::Target;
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

/// Target dialect capability matrix for a catalog entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TargetSupport {
    pub duckdb: bool,
    pub clickhouse: bool,
    pub postgresql: bool,
}

impl TargetSupport {
    pub const ALL: Self = Self {
        duckdb: true,
        clickhouse: true,
        postgresql: true,
    };

    pub const fn supports(self, target: Target) -> bool {
        match target {
            Target::DuckDB => self.duckdb,
            Target::ClickHouse => self.clickhouse,
            Target::PostgreSQL => self.postgresql,
        }
    }
}

/// Argument-count requirement for a shared LQL function or aggregate.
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

/// Declarative argument type requirement for aggregate catalog validation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArgType {
    /// Any value type is accepted.
    Any,
    /// Requires `ValueType::Bool`.
    Bool,
    /// Requires a numeric type (`Int`, `Float`, or `Decimal`).
    Numeric,
    /// Requires `ValueType::String`.
    String,
    /// Requires `ValueType::Timestamp`.
    Timestamp,
    /// Requires `ValueType::Duration`.
    Duration,
    /// Requires an object, JSON, or dynamic container (`Object`, `Dynamic`, or `Json`).
    ObjectOrDynamic,
    /// Requires an orderable scalar (`Numeric`, `String`, `Timestamp`, `Duration`, or `Bool`).
    Orderable,
    /// Requires an approved date part string literal (e.g. `"hour"`, `"day"`).
    DatePartLiteral,
    /// Requires a numeric literal in `0..=100` (for `percentile`).
    PercentileLiteral,
    /// Requires a positive integer literal (`> 0`) (for `histogram` bucket count).
    PositiveIntLiteral,
}

impl ArgType {
    /// Check whether a resolved `ValueType` satisfies this constraint.
    pub fn accepts_value_type(self, ty: &ValueType) -> bool {
        match self {
            Self::Any => true,
            Self::Bool => *ty == ValueType::Bool,
            Self::Numeric | Self::PercentileLiteral => ty.is_numeric(),
            Self::String | Self::DatePartLiteral => *ty == ValueType::String,
            Self::Timestamp => matches!(ty, ValueType::Timestamp | ValueType::String),
            Self::Duration => *ty == ValueType::Duration,
            Self::ObjectOrDynamic => {
                matches!(ty, ValueType::Object | ValueType::Dynamic | ValueType::Json)
            }
            Self::Orderable => {
                ty.is_numeric()
                    || matches!(
                        ty,
                        ValueType::String
                            | ValueType::Timestamp
                            | ValueType::Duration
                            | ValueType::Bool
                    )
            }
            Self::PositiveIntLiteral => *ty == ValueType::Int,
        }
    }

    pub const fn description(self) -> &'static str {
        match self {
            Self::Any => "any value",
            Self::Bool => "a bool argument",
            Self::Numeric => "a numeric argument",
            Self::String => "a string argument",
            Self::Timestamp => "a timestamp argument",
            Self::Duration => "a duration argument",
            Self::ObjectOrDynamic => "an object or dynamic argument",
            Self::Orderable => "an orderable (non-dynamic) argument",
            Self::DatePartLiteral => "an approved date_part string literal",
            Self::PercentileLiteral => "a numeric percentile between 0 and 100",
            Self::PositiveIntLiteral => "a positive integer bucket count",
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
    /// Object, JSON, or dynamic container (`object`, `dynamic`, or `json`).
    ObjectOrDynamic,
    /// Approved `date_part` unit string literal (e.g. `"hour"`, `"day"`).
    DatePartLiteral,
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
            Self::ObjectOrDynamic => "an object or dynamic argument",
            Self::DatePartLiteral => "an approved date_part string literal",
        }
    }
}

/// Nullability contract for an aggregate catalog entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Nullability {
    /// Result is never null (e.g. `count`, `countif`, `dcount`).
    Never,
    /// Result is always nullable (e.g. `sum`, `avg`).
    Always,
    /// Result is nullable if any argument is nullable.
    IfAnyArgNullable,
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
    /// Always nullable regardless of argument nullability (e.g., `get`).
    Always,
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
    pub targets: TargetSupport,
}

/// Approved date_part unit names (lowercase).
pub const APPROVED_DATE_PARTS: &[&str] = &[
    "year", "quarter", "month", "week", "day", "hour", "minute", "second", "dow", "doy", "epoch",
];

/// Return whether `part` is an approved `date_part` unit name (case-insensitive).
pub fn is_valid_date_part(part: &str) -> bool {
    let lower = part.to_ascii_lowercase();
    APPROVED_DATE_PARTS.contains(&lower.as_str())
}

/// The single source of truth for LQL scalar functions. All built-in checks,
/// arity validation, parameter checks, nullability, target capabilities,
/// and result-type inference derive from this catalog.
pub static FUNCTION_CATALOG: &[FunctionSignature] = &[
    FunctionSignature {
        name: "ago",
        arity: Arity::Exact(1),
        params: ParamRule::Positional(&[ParamType::Duration]),
        returns: ReturnType::Fixed(ValueType::Timestamp),
        nullability: NullabilityRule::AnyArg,
        targets: TargetSupport::ALL,
    },
    FunctionSignature {
        name: "bin",
        arity: Arity::Exact(2),
        params: ParamRule::Positional(&[ParamType::Timestamp, ParamType::Duration]),
        returns: ReturnType::Fixed(ValueType::Timestamp),
        nullability: NullabilityRule::AnyArg,
        targets: TargetSupport::ALL,
    },
    FunctionSignature {
        name: "now",
        arity: Arity::Exact(0),
        params: ParamRule::Positional(&[]),
        returns: ReturnType::Fixed(ValueType::Timestamp),
        nullability: NullabilityRule::NonNull,
        targets: TargetSupport::ALL,
    },
    FunctionSignature {
        name: "date_part",
        arity: Arity::Exact(2),
        params: ParamRule::Positional(&[ParamType::DatePartLiteral, ParamType::Timestamp]),
        returns: ReturnType::Fixed(ValueType::Int),
        nullability: NullabilityRule::AnyArg,
        targets: TargetSupport::ALL,
    },
    FunctionSignature {
        name: "is_null",
        arity: Arity::Exact(1),
        params: ParamRule::Positional(&[ParamType::Any]),
        returns: ReturnType::Fixed(ValueType::Bool),
        nullability: NullabilityRule::NonNull,
        targets: TargetSupport::ALL,
    },
    FunctionSignature {
        name: "is_not_null",
        arity: Arity::Exact(1),
        params: ParamRule::Positional(&[ParamType::Any]),
        returns: ReturnType::Fixed(ValueType::Bool),
        nullability: NullabilityRule::NonNull,
        targets: TargetSupport::ALL,
    },
    FunctionSignature {
        name: "get",
        arity: Arity::Exact(2),
        params: ParamRule::Positional(&[ParamType::ObjectOrDynamic, ParamType::String]),
        returns: ReturnType::Fixed(ValueType::Dynamic),
        nullability: NullabilityRule::Always,
        targets: TargetSupport::ALL,
    },
    FunctionSignature {
        name: "coalesce",
        arity: Arity::AtLeast(1),
        params: ParamRule::Variadic(ParamType::Any),
        returns: ReturnType::CommonFrom(0),
        nullability: NullabilityRule::AllArgs,
        targets: TargetSupport::ALL,
    },
    FunctionSignature {
        name: "if",
        arity: Arity::Exact(3),
        params: ParamRule::Positional(&[ParamType::Bool, ParamType::Any, ParamType::Any]),
        returns: ReturnType::CommonFrom(1),
        nullability: NullabilityRule::AnyArgFrom(1),
        targets: TargetSupport::ALL,
    },
    FunctionSignature {
        name: "isempty",
        arity: Arity::Exact(1),
        params: ParamRule::Positional(&[ParamType::String]),
        returns: ReturnType::Fixed(ValueType::Bool),
        nullability: NullabilityRule::NonNull,
        targets: TargetSupport::ALL,
    },
    FunctionSignature {
        name: "isnotempty",
        arity: Arity::Exact(1),
        params: ParamRule::Positional(&[ParamType::String]),
        returns: ReturnType::Fixed(ValueType::Bool),
        nullability: NullabilityRule::NonNull,
        targets: TargetSupport::ALL,
    },
    FunctionSignature {
        name: "strlen",
        arity: Arity::Exact(1),
        params: ParamRule::Positional(&[ParamType::String]),
        returns: ReturnType::Fixed(ValueType::Int),
        nullability: NullabilityRule::AnyArg,
        targets: TargetSupport::ALL,
    },
    FunctionSignature {
        name: "tolower",
        arity: Arity::Exact(1),
        params: ParamRule::Positional(&[ParamType::String]),
        returns: ReturnType::Fixed(ValueType::String),
        nullability: NullabilityRule::AnyArg,
        targets: TargetSupport::ALL,
    },
    FunctionSignature {
        name: "toupper",
        arity: Arity::Exact(1),
        params: ParamRule::Positional(&[ParamType::String]),
        returns: ReturnType::Fixed(ValueType::String),
        nullability: NullabilityRule::AnyArg,
        targets: TargetSupport::ALL,
    },
    FunctionSignature {
        name: "trim",
        arity: Arity::Exact(1),
        params: ParamRule::Positional(&[ParamType::String]),
        returns: ReturnType::Fixed(ValueType::String),
        nullability: NullabilityRule::AnyArg,
        targets: TargetSupport::ALL,
    },
    FunctionSignature {
        name: "substring",
        arity: Arity::Exact(3),
        params: ParamRule::Positional(&[ParamType::String, ParamType::Int, ParamType::Int]),
        returns: ReturnType::Fixed(ValueType::String),
        nullability: NullabilityRule::AnyArg,
        targets: TargetSupport::ALL,
    },
    FunctionSignature {
        name: "replace",
        arity: Arity::Exact(3),
        params: ParamRule::Positional(&[ParamType::String, ParamType::String, ParamType::String]),
        returns: ReturnType::Fixed(ValueType::String),
        nullability: NullabilityRule::AnyArg,
        targets: TargetSupport::ALL,
    },
    FunctionSignature {
        name: "split",
        arity: Arity::Exact(2),
        params: ParamRule::Positional(&[ParamType::String, ParamType::String]),
        returns: ReturnType::Fixed(ValueType::Array),
        nullability: NullabilityRule::AnyArg,
        targets: TargetSupport::ALL,
    },
    FunctionSignature {
        name: "array_length",
        arity: Arity::Exact(1),
        params: ParamRule::Positional(&[ParamType::Array]),
        returns: ReturnType::Fixed(ValueType::Int),
        nullability: NullabilityRule::AnyArg,
        targets: TargetSupport::ALL,
    },
    FunctionSignature {
        name: "typeof",
        arity: Arity::Exact(1),
        params: ParamRule::Positional(&[ParamType::Any]),
        returns: ReturnType::Fixed(ValueType::String),
        nullability: NullabilityRule::NonNull,
        targets: TargetSupport::ALL,
    },
    FunctionSignature {
        name: "to_string",
        arity: Arity::Exact(1),
        params: ParamRule::Positional(&[ParamType::Any]),
        returns: ReturnType::Fixed(ValueType::String),
        nullability: NullabilityRule::AnyArg,
        targets: TargetSupport::ALL,
    },
    FunctionSignature {
        name: "to_int",
        arity: Arity::Exact(1),
        params: ParamRule::Positional(&[ParamType::Any]),
        returns: ReturnType::Fixed(ValueType::Int),
        nullability: NullabilityRule::AnyArg,
        targets: TargetSupport::ALL,
    },
    FunctionSignature {
        name: "to_float",
        arity: Arity::Exact(1),
        params: ParamRule::Positional(&[ParamType::Any]),
        returns: ReturnType::Fixed(ValueType::Float),
        nullability: NullabilityRule::AnyArg,
        targets: TargetSupport::ALL,
    },
    FunctionSignature {
        name: "abs",
        arity: Arity::Exact(1),
        params: ParamRule::Positional(&[ParamType::Numeric]),
        returns: ReturnType::Arg(0),
        nullability: NullabilityRule::AnyArg,
        targets: TargetSupport::ALL,
    },
    FunctionSignature {
        name: "round",
        arity: Arity::Range(1, 2),
        params: ParamRule::Positional(&[ParamType::Numeric, ParamType::Int]),
        returns: ReturnType::Arg(0),
        nullability: NullabilityRule::AnyArg,
        targets: TargetSupport::ALL,
    },
    FunctionSignature {
        name: "floor",
        arity: Arity::Exact(1),
        params: ParamRule::Positional(&[ParamType::Numeric]),
        returns: ReturnType::Arg(0),
        nullability: NullabilityRule::AnyArg,
        targets: TargetSupport::ALL,
    },
    FunctionSignature {
        name: "ceil",
        arity: Arity::Exact(1),
        params: ParamRule::Positional(&[ParamType::Numeric]),
        returns: ReturnType::Arg(0),
        nullability: NullabilityRule::AnyArg,
        targets: TargetSupport::ALL,
    },
    FunctionSignature {
        name: "log",
        arity: Arity::Exact(1),
        params: ParamRule::Positional(&[ParamType::Numeric]),
        returns: ReturnType::Fixed(ValueType::Float),
        nullability: NullabilityRule::AnyArg,
        targets: TargetSupport::ALL,
    },
    FunctionSignature {
        name: "sqrt",
        arity: Arity::Exact(1),
        params: ParamRule::Positional(&[ParamType::Numeric]),
        returns: ReturnType::Fixed(ValueType::Float),
        nullability: NullabilityRule::AnyArg,
        targets: TargetSupport::ALL,
    },
];

/// Canonical aggregate kind mapped from `AGGREGATE_CATALOG`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AggregateKind {
    Count,
    CountIf,
    Sum,
    SumIf,
    Avg,
    Min,
    Max,
    DCount,
    P50,
    P95,
    P99,
    Percentile,
    ArgMin,
    ArgMax,
    First,
    Last,
    Histogram,
}

/// How the result type of an aggregate function is resolved.
#[derive(Debug, Clone, PartialEq)]
pub enum AggregateReturnType {
    /// Fixed output type regardless of target.
    Fixed(ValueType),
    /// Matches the type of argument `index` (zero based).
    Arg(usize),
    /// `Decimal` on PostgreSQL for `Int`/`Decimal` inputs, `Float` otherwise.
    AvgNumeric,
}

/// One entry in the shared LQL aggregate catalog.
#[derive(Debug, Clone)]
pub struct AggregateSignature {
    pub name: &'static str,
    pub aliases: &'static [&'static str],
    pub kind: AggregateKind,
    pub arity: Arity,
    pub args: &'static [ArgType],
    pub returns: AggregateReturnType,
    pub nullability: Nullability,
    pub targets: TargetSupport,
}

/// The single source of truth for all 14 approved LQL 0.1 aggregates
/// (plus convenience percentile shorthands `p50`/`p95`/`p99`).
pub static AGGREGATE_CATALOG: &[AggregateSignature] = &[
    AggregateSignature {
        name: "count",
        aliases: &[],
        kind: AggregateKind::Count,
        arity: Arity::Range(0, 1),
        args: &[ArgType::Any],
        returns: AggregateReturnType::Fixed(ValueType::Int),
        nullability: Nullability::Never,
        targets: TargetSupport::ALL,
    },
    AggregateSignature {
        name: "countif",
        aliases: &[],
        kind: AggregateKind::CountIf,
        arity: Arity::Exact(1),
        args: &[ArgType::Bool],
        returns: AggregateReturnType::Fixed(ValueType::Int),
        nullability: Nullability::Never,
        targets: TargetSupport::ALL,
    },
    AggregateSignature {
        name: "sum",
        aliases: &[],
        kind: AggregateKind::Sum,
        arity: Arity::Exact(1),
        args: &[ArgType::Numeric],
        returns: AggregateReturnType::Arg(0),
        nullability: Nullability::Always,
        targets: TargetSupport::ALL,
    },
    AggregateSignature {
        name: "sumif",
        aliases: &[],
        kind: AggregateKind::SumIf,
        arity: Arity::Exact(2),
        args: &[ArgType::Numeric, ArgType::Bool],
        returns: AggregateReturnType::Arg(0),
        nullability: Nullability::Always,
        targets: TargetSupport::ALL,
    },
    AggregateSignature {
        name: "avg",
        aliases: &["average"],
        kind: AggregateKind::Avg,
        arity: Arity::Exact(1),
        args: &[ArgType::Numeric],
        returns: AggregateReturnType::AvgNumeric,
        nullability: Nullability::Always,
        targets: TargetSupport::ALL,
    },
    AggregateSignature {
        name: "min",
        aliases: &[],
        kind: AggregateKind::Min,
        arity: Arity::Exact(1),
        args: &[ArgType::Orderable],
        returns: AggregateReturnType::Arg(0),
        nullability: Nullability::Always,
        targets: TargetSupport::ALL,
    },
    AggregateSignature {
        name: "max",
        aliases: &[],
        kind: AggregateKind::Max,
        arity: Arity::Exact(1),
        args: &[ArgType::Orderable],
        returns: AggregateReturnType::Arg(0),
        nullability: Nullability::Always,
        targets: TargetSupport::ALL,
    },
    AggregateSignature {
        name: "dcount",
        aliases: &[],
        kind: AggregateKind::DCount,
        arity: Arity::Exact(1),
        args: &[ArgType::Any],
        returns: AggregateReturnType::Fixed(ValueType::Int),
        nullability: Nullability::Never,
        targets: TargetSupport::ALL,
    },
    AggregateSignature {
        name: "p50",
        aliases: &["median"],
        kind: AggregateKind::P50,
        arity: Arity::Exact(1),
        args: &[ArgType::Numeric],
        returns: AggregateReturnType::Fixed(ValueType::Float),
        nullability: Nullability::Always,
        targets: TargetSupport::ALL,
    },
    AggregateSignature {
        name: "p95",
        aliases: &[],
        kind: AggregateKind::P95,
        arity: Arity::Exact(1),
        args: &[ArgType::Numeric],
        returns: AggregateReturnType::Fixed(ValueType::Float),
        nullability: Nullability::Always,
        targets: TargetSupport::ALL,
    },
    AggregateSignature {
        name: "p99",
        aliases: &[],
        kind: AggregateKind::P99,
        arity: Arity::Exact(1),
        args: &[ArgType::Numeric],
        returns: AggregateReturnType::Fixed(ValueType::Float),
        nullability: Nullability::Always,
        targets: TargetSupport::ALL,
    },
    AggregateSignature {
        name: "percentile",
        aliases: &["quantile"],
        kind: AggregateKind::Percentile,
        arity: Arity::Exact(2),
        args: &[ArgType::Numeric, ArgType::PercentileLiteral],
        returns: AggregateReturnType::Fixed(ValueType::Float),
        nullability: Nullability::Always,
        targets: TargetSupport::ALL,
    },
    AggregateSignature {
        name: "arg_min",
        aliases: &[],
        kind: AggregateKind::ArgMin,
        arity: Arity::Exact(2),
        args: &[ArgType::Any, ArgType::Orderable],
        returns: AggregateReturnType::Arg(0),
        nullability: Nullability::Always,
        targets: TargetSupport::ALL,
    },
    AggregateSignature {
        name: "arg_max",
        aliases: &[],
        kind: AggregateKind::ArgMax,
        arity: Arity::Exact(2),
        args: &[ArgType::Any, ArgType::Orderable],
        returns: AggregateReturnType::Arg(0),
        nullability: Nullability::Always,
        targets: TargetSupport::ALL,
    },
    AggregateSignature {
        name: "first",
        aliases: &[],
        kind: AggregateKind::First,
        arity: Arity::Exact(1),
        args: &[ArgType::Any],
        returns: AggregateReturnType::Arg(0),
        nullability: Nullability::Always,
        targets: TargetSupport::ALL,
    },
    AggregateSignature {
        name: "last",
        aliases: &[],
        kind: AggregateKind::Last,
        arity: Arity::Exact(1),
        args: &[ArgType::Any],
        returns: AggregateReturnType::Arg(0),
        nullability: Nullability::Always,
        targets: TargetSupport::ALL,
    },
    AggregateSignature {
        name: "histogram",
        aliases: &[],
        kind: AggregateKind::Histogram,
        arity: Arity::Range(1, 2),
        args: &[ArgType::Numeric, ArgType::PositiveIntLiteral],
        returns: AggregateReturnType::Fixed(ValueType::Array),
        nullability: Nullability::Always,
        targets: TargetSupport {
            duckdb: true,
            clickhouse: true,
            postgresql: false,
        },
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

/// Look up a built-in scalar function's signature by (case-insensitive) name.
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

/// Look up a built-in aggregate's signature by (case-insensitive) name or alias.
pub fn aggregate_signature(name: &str) -> Option<&'static AggregateSignature> {
    let lower = name.to_ascii_lowercase();
    AGGREGATE_CATALOG
        .iter()
        .find(|signature| signature.name == lower || signature.aliases.contains(&lower.as_str()))
}

/// Look up an aggregate's catalog signature from its AST `AggFunction` variant.
pub fn aggregate_signature_by_function(func: &AggFunction) -> Option<&'static AggregateSignature> {
    let kind = match func {
        AggFunction::Count => AggregateKind::Count,
        AggFunction::CountIf => AggregateKind::CountIf,
        AggFunction::Sum => AggregateKind::Sum,
        AggFunction::SumIf => AggregateKind::SumIf,
        AggFunction::Avg => AggregateKind::Avg,
        AggFunction::Min => AggregateKind::Min,
        AggFunction::Max => AggregateKind::Max,
        AggFunction::DCount => AggregateKind::DCount,
        AggFunction::P50 => AggregateKind::P50,
        AggFunction::P95 => AggregateKind::P95,
        AggFunction::P99 => AggregateKind::P99,
        AggFunction::Percentile(_) => AggregateKind::Percentile,
        AggFunction::ArgMin => AggregateKind::ArgMin,
        AggFunction::ArgMax => AggregateKind::ArgMax,
        AggFunction::First => AggregateKind::First,
        AggFunction::Last => AggregateKind::Last,
        AggFunction::Histogram => AggregateKind::Histogram,
        AggFunction::Unknown(_) => return None,
    };
    AGGREGATE_CATALOG
        .iter()
        .find(|signature| signature.kind == kind)
}

/// Return whether a name is an approved LQL aggregate function.
pub fn is_builtin_aggregate(name: &str) -> bool {
    aggregate_signature(name).is_some()
}

/// Validate the argument count for a shared LQL scalar function.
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

/// Validate the argument count for a shared LQL aggregate function.
pub fn validate_aggregate_arity(name: &str, args: &[Expr]) -> Result<(), LqlError> {
    match aggregate_signature(name) {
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
            message: format!("unknown aggregate function '{}'", name),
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
    fn aggregate_catalog_contains_all_approved_aggregates_and_excludes_dcountif() {
        let approved = [
            "count",
            "countif",
            "sum",
            "sumif",
            "avg",
            "min",
            "max",
            "dcount",
            "percentile",
            "arg_min",
            "arg_max",
            "first",
            "last",
            "histogram",
        ];
        for name in approved {
            let sig = aggregate_signature(name)
                .unwrap_or_else(|| panic!("missing approved aggregate '{name}'"));
            assert_eq!(sig.name, name);
            assert!(is_builtin_aggregate(&name.to_ascii_uppercase()));
        }
        assert!(aggregate_signature("dcountif").is_none());
        assert!(!is_builtin_aggregate("dcountif"));
        assert!(!is_builtin_function("dcountif"));

        let hist = aggregate_signature("histogram").unwrap();
        assert!(hist.targets.supports(Target::DuckDB));
        assert!(hist.targets.supports(Target::ClickHouse));
        assert!(!hist.targets.supports(Target::PostgreSQL));
    }

    #[test]
    fn scalar_catalog_includes_new_helpers_and_date_part_validation() {
        for name in ["is_null", "is_not_null", "date_part", "get"] {
            assert!(
                function_signature(name).is_some(),
                "missing approved scalar helper '{name}'"
            );
        }
        for part in APPROVED_DATE_PARTS {
            assert!(is_valid_date_part(part));
            assert!(is_valid_date_part(&part.to_ascii_uppercase()));
        }
        assert!(!is_valid_date_part("century"));
        assert!(!is_valid_date_part(""));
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
