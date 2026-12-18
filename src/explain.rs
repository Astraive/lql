use crate::ast::{
    AggFunction, BinOp, Duration, DurationUnit, Expr, Literal, SpannedParsedPipeline, UnaryOp,
};
use crate::compiler::Target;
use crate::error::DiagnosticBundle;
use crate::ir::{AnalysisOptions, RelationNode, TypedColumn, TypedExpr, ValueType};
use crate::limits::{CompileBudget, CompileLimits};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};

/// One logical stage in an [`ExplainPlan`].
///
/// All literal and parameter values are redacted so no user-supplied secrets or
/// literals appear in the summary.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExplainStage {
    pub kind: String,
    pub summary: String,
    pub output_columns: Vec<String>,
}

/// Target capability decision for a feature required by the query.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilityDecision {
    pub capability: String,
    pub target: Target,
    pub supported: bool,
    pub lowering: String,
}

/// Redacted parameter metadata — exposes type information only, never values.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RedactedParameter {
    pub index: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub logical_type: ValueType,
}

/// Logical explain output for a validated LQL query.
///
/// Never includes database execution plans, raw SQL plans, or unredacted
/// parameter/literal values.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExplainPlan {
    pub target: Target,
    pub language_version: String,
    pub stages: Vec<ExplainStage>,
    pub output_schema: Vec<TypedColumn>,
    pub capabilities: Vec<CapabilityDecision>,
    pub parameters: Vec<RedactedParameter>,
}

impl ExplainPlan {
    /// Render a human-readable text summary of the logical plan.
    pub fn render_text(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!(
            "Target: {} (LQL {})\n",
            self.target.canonical_name(),
            self.language_version
        ));
        out.push_str("Stages:\n");
        for (i, stage) in self.stages.iter().enumerate() {
            out.push_str(&format!(
                "  {}. [{}] {}\n",
                i + 1,
                stage.kind,
                stage.summary
            ));
        }
        out.push_str("Output schema:\n");
        for col in &self.output_schema {
            out.push_str(&format!(
                "  - {}: {:?}{}\n",
                col.name,
                col.field_type,
                if col.nullable { "?" } else { "" }
            ));
        }
        if !self.capabilities.is_empty() {
            out.push_str("Capabilities:\n");
            for cap in &self.capabilities {
                out.push_str(&format!(
                    "  - {} ({}): {}\n",
                    cap.capability,
                    if cap.supported {
                        "supported"
                    } else {
                        "unsupported"
                    },
                    cap.lowering
                ));
            }
        }
        if !self.parameters.is_empty() {
            out.push_str("Parameters (redacted):\n");
            for param in &self.parameters {
                match &param.name {
                    Some(name) => out.push_str(&format!(
                        "  - #{} ${}: {:?}\n",
                        param.index, name, param.logical_type
                    )),
                    None => {
                        out.push_str(&format!("  - #{}: {:?}\n", param.index, param.logical_type))
                    }
                }
            }
        }
        out.trim_end().to_string()
    }
}

/// Produce a redacted logical [`ExplainPlan`] for `input` under `options`.
pub fn explain_query(
    input: &str,
    options: &AnalysisOptions,
) -> Result<ExplainPlan, DiagnosticBundle> {
    explain_query_with_parameters(input, options, &Value::Null)
}

/// Produce a redacted logical [`ExplainPlan`] for `input` under `options` and
/// explicit [`CompileLimits`].
pub fn explain_query_with_limits(
    input: &str,
    options: &AnalysisOptions,
    limits: &CompileLimits,
) -> Result<ExplainPlan, DiagnosticBundle> {
    explain_query_with_parameters_and_limits(input, options, &Value::Null, limits)
}

/// Produce a redacted logical [`ExplainPlan`] with optional typed parameter
/// declarations. Raw parameter values are never included in the output.
pub fn explain_query_with_parameters(
    input: &str,
    options: &AnalysisOptions,
    parameters: &Value,
) -> Result<ExplainPlan, DiagnosticBundle> {
    explain_query_with_parameters_and_limits(input, options, parameters, &CompileLimits::default())
}

/// Produce a redacted logical [`ExplainPlan`] with optional typed parameter
/// declarations under explicit [`CompileLimits`], carrying a single cooperative
/// timeout budget across lexing, parsing, analysis, and explain traversal.
pub fn explain_query_with_parameters_and_limits(
    input: &str,
    options: &AnalysisOptions,
    parameters: &Value,
    limits: &CompileLimits,
) -> Result<ExplainPlan, DiagnosticBundle> {
    let effective_limits = limits.with_policy(&options.policy);
    explain_query_with_parameters_and_budget(
        input,
        options,
        parameters,
        &effective_limits,
        effective_limits.budget(),
    )
}

pub(crate) fn explain_query_with_parameters_and_budget(
    input: &str,
    options: &AnalysisOptions,
    parameters: &Value,
    limits: &CompileLimits,
    budget: CompileBudget,
) -> Result<ExplainPlan, DiagnosticBundle> {
    let effective_limits = limits.with_policy(&options.policy);
    let (parsed, mut budget) =
        crate::parse_with_node_spans_and_budget(input, &effective_limits, budget)
            .map_err(|error| crate::structured_error(input, error))?;
    explain_parsed_with_parameters_and_budget(
        &parsed,
        input,
        options,
        parameters,
        &effective_limits,
        &mut budget,
    )
}

pub(crate) fn explain_parsed_with_parameters_and_budget(
    parsed: &SpannedParsedPipeline,
    input: &str,
    options: &AnalysisOptions,
    parameters: &Value,
    limits: &CompileLimits,
    budget: &mut CompileBudget,
) -> Result<ExplainPlan, DiagnosticBundle> {
    crate::check_provided_parameter_keys(parameters, &options.policy, limits)?;
    let mut used = std::collections::HashSet::new();
    let mut total_references = 0usize;
    for statement in &parsed.pipeline.statements {
        crate::collect_statement_parameters(statement, &mut used, &mut total_references, budget)?;
    }
    crate::check_parameter_reference_count(total_references, limits)?;
    let param_types = extract_declared_parameter_types(parameters, budget)?;
    let typed = crate::ir::analyze_with_node_spans_and_budget(
        &parsed.pipeline,
        options,
        input,
        &parsed.token_spans,
        &parsed.node_spans,
        None,
        budget,
    )?;

    let mut ctx = ExplainCollector {
        target: options.target,
        param_types,
        stages: Vec::new(),
        capabilities: BTreeMap::new(),
        parameters: Vec::new(),
        budget,
    };
    ctx.record_capability(
        "parameterized_queries",
        match options.target {
            Target::DuckDB | Target::ClickHouse => "positional_placeholder(?)",
            Target::PostgreSQL => "numbered_placeholder($N)",
        },
    );
    ctx.visit_node(&typed.root)?;

    Ok(ExplainPlan {
        target: options.target,
        language_version: typed.language_version,
        stages: ctx.stages,
        output_schema: typed.output_schema,
        capabilities: ctx.capabilities.into_values().collect(),
        parameters: ctx.parameters,
    })
}

fn extract_declared_parameter_types(
    parameters: &Value,
    budget: &mut CompileBudget,
) -> Result<HashMap<String, ValueType>, DiagnosticBundle> {
    let mut map = HashMap::new();
    let Some(obj) = parameters.as_object() else {
        return Ok(map);
    };
    for (name, val) in obj {
        budget.check().map_err(|error| error.bundle())?;
        let declared = val.get("type").and_then(Value::as_str).unwrap_or("dynamic");
        let vt = match declared {
            "string" => ValueType::String,
            "timestamp" => ValueType::Timestamp,
            "int" => ValueType::Int,
            "float" => ValueType::Float,
            "decimal" => ValueType::Decimal,
            "bool" => ValueType::Bool,
            "duration" => ValueType::Duration,
            "json" => ValueType::Json,
            "array" => ValueType::Array,
            "object" => ValueType::Object,
            _ => ValueType::Dynamic,
        };
        map.insert(name.clone(), vt);
    }
    Ok(map)
}

struct ExplainCollector<'a> {
    target: Target,
    param_types: HashMap<String, ValueType>,
    stages: Vec<ExplainStage>,
    capabilities: BTreeMap<String, CapabilityDecision>,
    parameters: Vec<RedactedParameter>,
    budget: &'a mut CompileBudget,
}

impl ExplainCollector<'_> {
    fn record_capability(&mut self, capability: &str, lowering: &str) {
        self.capabilities
            .entry(capability.to_string())
            .or_insert_with(|| CapabilityDecision {
                capability: capability.to_string(),
                target: self.target,
                supported: true,
                lowering: lowering.to_string(),
            });
    }

    fn record_param(&mut self, name: Option<String>, logical_type: ValueType) -> String {
        let index = self.parameters.len();
        let type_tag = format!("{:?}", logical_type).to_ascii_lowercase();
        self.parameters.push(RedactedParameter {
            index,
            name: name.clone(),
            logical_type,
        });
        match name {
            Some(name) => format!("${name}:<{type_tag}>"),
            None => format!("<{type_tag}>"),
        }
    }

    fn visit_node(&mut self, node: &RelationNode) -> Result<(), DiagnosticBundle> {
        self.budget.check().map_err(|error| error.bundle())?;
        match node {
            RelationNode::Scan {
                source, columns, ..
            } => {
                self.stages.push(ExplainStage {
                    kind: "scan".to_string(),
                    summary: format!("scan {source}"),
                    output_columns: columns.iter().map(|c| c.name.clone()).collect(),
                });
            }
            RelationNode::Filter {
                input,
                predicate,
                columns,
            } => {
                self.visit_node(input)?;
                let pred = self.redact_typed_expr(predicate)?;
                self.stages.push(ExplainStage {
                    kind: "filter".to_string(),
                    summary: format!("filter {pred}"),
                    output_columns: columns.iter().map(|c| c.name.clone()).collect(),
                });
            }
            RelationNode::Extend {
                input,
                assignments,
                columns,
            } => {
                self.visit_node(input)?;
                let mut parts = Vec::with_capacity(assignments.len());
                for a in assignments {
                    parts.push(format!("{} = {}", a.name, self.redact_typed_expr(&a.expr)?));
                }
                self.stages.push(ExplainStage {
                    kind: "extend".to_string(),
                    summary: format!("extend {}", parts.join(", ")),
                    output_columns: columns.iter().map(|c| c.name.clone()).collect(),
                });
            }
            RelationNode::ProjectAway {
                input,
                excluded,
                columns,
            } => {
                self.visit_node(input)?;
                self.stages.push(ExplainStage {
                    kind: "project_away".to_string(),
                    summary: format!("project-away {}", excluded.join(", ")),
                    output_columns: columns.iter().map(|c| c.name.clone()).collect(),
                });
            }
            RelationNode::ProjectRename {
                input,
                renames,
                columns,
            } => {
                self.visit_node(input)?;
                let items: Vec<String> = renames
                    .iter()
                    .map(|(new_name, old_name)| format!("{new_name} = {old_name}"))
                    .collect();
                self.stages.push(ExplainStage {
                    kind: "project_rename".to_string(),
                    summary: format!("project-rename {}", items.join(", ")),
                    output_columns: columns.iter().map(|c| c.name.clone()).collect(),
                });
            }
            RelationNode::Let {
                input,
                name,
                expr,
                columns,
            } => {
                self.visit_node(input)?;
                let rhs = self.redact_typed_expr(expr)?;
                self.stages.push(ExplainStage {
                    kind: "let".to_string(),
                    summary: format!("let {name} = {rhs}"),
                    output_columns: columns.iter().map(|c| c.name.clone()).collect(),
                });
            }
            RelationNode::Project {
                input,
                expressions,
                columns,
            } => {
                self.visit_node(input)?;
                let mut items = Vec::with_capacity(expressions.len());
                for e in expressions {
                    items.push(self.redact_typed_expr(e)?);
                }
                self.stages.push(ExplainStage {
                    kind: "project".to_string(),
                    summary: format!("project {}", items.join(", ")),
                    output_columns: columns.iter().map(|c| c.name.clone()).collect(),
                });
            }
            RelationNode::Distinct {
                input,
                expressions,
                columns,
            } => {
                self.visit_node(input)?;
                let mut items = Vec::with_capacity(expressions.len());
                for e in expressions {
                    items.push(self.redact_typed_expr(e)?);
                }
                self.stages.push(ExplainStage {
                    kind: "distinct".to_string(),
                    summary: format!("distinct {}", items.join(", ")),
                    output_columns: columns.iter().map(|c| c.name.clone()).collect(),
                });
            }
            RelationNode::Aggregate {
                input,
                aggregations,
                groups,
                columns,
            } => {
                self.visit_node(input)?;
                let mut agg_parts = Vec::new();
                for agg in aggregations {
                    let args: Vec<String> = agg
                        .args
                        .iter()
                        .map(|e| self.redact_typed_expr(e))
                        .collect::<Result<Vec<_>, _>>()?;
                    self.record_aggregate_capability(&agg.function);
                    let call = match &agg.function {
                        AggFunction::Count => format!("count({})", args.join(", ")),
                        AggFunction::CountIf => format!("countif({})", args.join(", ")),
                        AggFunction::Sum => format!("sum({})", args.join(", ")),
                        AggFunction::SumIf => format!("sumif({})", args.join(", ")),
                        AggFunction::Avg => format!("avg({})", args.join(", ")),
                        AggFunction::Min => format!("min({})", args.join(", ")),
                        AggFunction::Max => format!("max({})", args.join(", ")),
                        AggFunction::P50 => format!("p50({})", args.join(", ")),
                        AggFunction::P95 => format!("p95({})", args.join(", ")),
                        AggFunction::P99 => format!("p99({})", args.join(", ")),
                        AggFunction::DCount => format!("dcount({})", args.join(", ")),
                        AggFunction::First => format!("first({})", args.join(", ")),
                        AggFunction::Last => format!("last({})", args.join(", ")),
                        AggFunction::ArgMin => format!("arg_min({})", args.join(", ")),
                        AggFunction::ArgMax => format!("arg_max({})", args.join(", ")),
                        AggFunction::Histogram => format!("histogram({})", args.join(", ")),
                        AggFunction::Percentile(_) => {
                            if args.len() >= 2 {
                                format!("percentile({})", args.join(", "))
                            } else {
                                let tag = self.record_param(None, ValueType::Float);
                                format!(
                                    "percentile({}, {tag})",
                                    args.first().map(String::as_str).unwrap_or_default()
                                )
                            }
                        }
                        AggFunction::Unknown(name) => format!("{name}({})", args.join(", ")),
                    };
                    agg_parts.push(format!("{} = {call}", agg.alias));
                }
                let mut group_parts = Vec::with_capacity(groups.len());
                for g in groups {
                    group_parts.push(self.redact_typed_expr(g)?);
                }
                let summary = if group_parts.is_empty() {
                    format!("aggregate {}", agg_parts.join(", "))
                } else {
                    format!(
                        "aggregate {} by {}",
                        agg_parts.join(", "),
                        group_parts.join(", ")
                    )
                };
                self.stages.push(ExplainStage {
                    kind: "aggregate".to_string(),
                    summary,
                    output_columns: columns.iter().map(|c| c.name.clone()).collect(),
                });
            }
            RelationNode::Sort {
                input,
                keys,
                columns,
            } => {
                self.visit_node(input)?;
                let mut parts = Vec::with_capacity(keys.len());
                for (expr, order, nulls) in keys {
                    parts.push(format!(
                        "{} {} {}",
                        self.redact_typed_expr(expr)?,
                        order.to_string().to_ascii_lowercase(),
                        nulls.to_string().to_ascii_lowercase()
                    ));
                }
                self.stages.push(ExplainStage {
                    kind: "sort".to_string(),
                    summary: format!("sort {}", parts.join(", ")),
                    output_columns: columns.iter().map(|c| c.name.clone()).collect(),
                });
            }
            RelationNode::Limit {
                input,
                count: _,
                columns,
            } => {
                self.visit_node(input)?;
                let tag = self.record_param(None, ValueType::Int);
                self.stages.push(ExplainStage {
                    kind: "limit".to_string(),
                    summary: format!("limit {tag}"),
                    output_columns: columns.iter().map(|c| c.name.clone()).collect(),
                });
            }
            RelationNode::Offset {
                input,
                count: _,
                columns,
            } => {
                self.visit_node(input)?;
                let tag = self.record_param(None, ValueType::Int);
                self.stages.push(ExplainStage {
                    kind: "offset".to_string(),
                    summary: format!("offset {tag}"),
                    output_columns: columns.iter().map(|c| c.name.clone()).collect(),
                });
            }
            RelationNode::TimeSeries {
                input,
                interval,
                columns,
            } => {
                self.visit_node(input)?;
                self.record_capability(
                    "timeseries",
                    match self.target {
                        Target::DuckDB => "time_bucket",
                        Target::ClickHouse => "toStartOfInterval",
                        Target::PostgreSQL => "date_bin",
                    },
                );
                let tag = self.record_param(None, ValueType::Duration);
                let _ = format_duration_unit(interval);
                self.stages.push(ExplainStage {
                    kind: "timeseries".to_string(),
                    summary: format!("timeseries {tag}"),
                    output_columns: columns.iter().map(|c| c.name.clone()).collect(),
                });
            }
        }
        Ok(())
    }

    fn record_aggregate_capability(&mut self, func: &AggFunction) {
        match func {
            AggFunction::P50 | AggFunction::P95 | AggFunction::P99 | AggFunction::Percentile(_) => {
                self.record_capability(
                    "percentile",
                    match self.target {
                        Target::DuckDB => "quantile_cont",
                        Target::ClickHouse => "quantile",
                        Target::PostgreSQL => "percentile_cont",
                    },
                );
            }
            AggFunction::First | AggFunction::Last => {
                self.record_capability(
                    "first_last_agg",
                    match self.target {
                        Target::DuckDB => "FIRST/LAST",
                        Target::ClickHouse => "any/anyLast",
                        Target::PostgreSQL => "array_agg",
                    },
                );
            }
            _ => {}
        }
    }

    fn redact_typed_expr(&mut self, typed: &TypedExpr) -> Result<String, DiagnosticBundle> {
        self.redact_expr(&typed.expr, &typed.field_type)
    }

    fn redact_expr(
        &mut self,
        expr: &Expr,
        hint_type: &ValueType,
    ) -> Result<String, DiagnosticBundle> {
        self.budget.check().map_err(|error| error.bundle())?;
        match expr {
            Expr::Column(name) => Ok(name.clone()),
            Expr::Wildcard => Ok("*".to_string()),
            Expr::Parameter(name) => {
                let vt = self
                    .param_types
                    .get(name)
                    .cloned()
                    .unwrap_or_else(|| hint_type.clone());
                Ok(self.record_param(Some(name.clone()), vt))
            }
            Expr::Literal(lit) => {
                let vt = literal_value_type(lit);
                Ok(self.record_param(None, vt))
            }
            Expr::Alias { name, expr } => {
                let inner = self.redact_expr(expr, hint_type)?;
                Ok(format!("{name} = {inner}"))
            }
            Expr::UnaryOp { op, expr } => {
                let inner = self.redact_expr(expr, &ValueType::Unknown)?;
                Ok(match op {
                    UnaryOp::Not => format!("not ({inner})"),
                    UnaryOp::Neg => format!("-({inner})"),
                })
            }
            Expr::BinaryOp { left, op, right } => {
                self.record_binop_capability(*op);
                let l = self.redact_expr(left, &ValueType::Unknown)?;
                let r = self.redact_expr(right, &ValueType::Unknown)?;
                let op_str = match op {
                    BinOp::Eq => "=",
                    BinOp::Neq => "!=",
                    BinOp::Gt => ">",
                    BinOp::Lt => "<",
                    BinOp::Gte => ">=",
                    BinOp::Lte => "<=",
                    BinOp::Like => "=~",
                    BinOp::NotLike => "!~",
                    BinOp::Contains => "contains",
                    BinOp::Has => "has",
                    BinOp::StartsWith => "startswith",
                    BinOp::EndsWith => "endswith",
                    BinOp::Matches => "matches",
                    BinOp::NotMatches => "not matches",
                    BinOp::And => "and",
                    BinOp::Or => "or",
                    BinOp::Add => "+",
                    BinOp::Sub => "-",
                    BinOp::Mul => "*",
                    BinOp::Div => "/",
                    BinOp::Mod => "%",
                };
                Ok(format!("({l} {op_str} {r})"))
            }
            Expr::InList {
                expr,
                values,
                negated,
            } => {
                let lhs = self.redact_expr(expr, &ValueType::Unknown)?;
                let mut items = Vec::with_capacity(values.len());
                for v in values {
                    items.push(self.redact_expr(v, &ValueType::Unknown)?);
                }
                Ok(format!(
                    "({lhs} {}in ({}))",
                    if *negated { "not " } else { "" },
                    items.join(", ")
                ))
            }
            Expr::Between {
                expr,
                low,
                high,
                negated,
            } => {
                let lhs = self.redact_expr(expr, &ValueType::Unknown)?;
                let lo = self.redact_expr(low, &ValueType::Unknown)?;
                let hi = self.redact_expr(high, &ValueType::Unknown)?;
                Ok(format!(
                    "({lhs} {}between {lo} and {hi})",
                    if *negated { "not " } else { "" }
                ))
            }
            Expr::Function { name, args } => {
                let lower = name.to_ascii_lowercase();
                self.record_function_capability(&lower);
                let mut rendered = Vec::with_capacity(args.len());
                for a in args {
                    rendered.push(self.redact_expr(a, &ValueType::Unknown)?);
                }
                Ok(format!("{lower}({})", rendered.join(", ")))
            }
        }
    }

    fn record_binop_capability(&mut self, op: BinOp) {
        match op {
            BinOp::Matches | BinOp::NotMatches => {
                self.record_capability(
                    "regex_match",
                    match self.target {
                        Target::DuckDB => "regexp_matches",
                        Target::ClickHouse => "match",
                        Target::PostgreSQL => "~ / !~",
                    },
                );
            }
            BinOp::Contains | BinOp::Has => {
                self.record_capability(
                    "string_contains",
                    match self.target {
                        Target::DuckDB => "contains",
                        Target::ClickHouse => "position",
                        Target::PostgreSQL => "POSITION",
                    },
                );
            }
            BinOp::StartsWith | BinOp::EndsWith => {
                self.record_capability(
                    "string_prefix_suffix",
                    match self.target {
                        Target::DuckDB => "starts_with/ends_with",
                        Target::ClickHouse => "startsWith/endsWith",
                        Target::PostgreSQL => "LIKE",
                    },
                );
            }
            _ => {}
        }
    }

    fn record_function_capability(&mut self, lower: &str) {
        let lowering = match lower {
            "bin" => Some(match self.target {
                Target::DuckDB => "time_bucket",
                Target::ClickHouse => "toStartOfInterval",
                Target::PostgreSQL => "date_bin",
            }),
            "split" => Some(match self.target {
                Target::DuckDB => "STRING_SPLIT",
                Target::ClickHouse => "splitByString",
                Target::PostgreSQL => "string_to_array",
            }),
            "array_length" => Some(match self.target {
                Target::DuckDB => "ARRAY_LENGTH",
                Target::ClickHouse => "length",
                Target::PostgreSQL => "CARDINALITY",
            }),
            "typeof" => Some(match self.target {
                Target::DuckDB => "TYPEOF",
                Target::ClickHouse => "toTypeName",
                Target::PostgreSQL => "pg_typeof",
            }),
            "replace" => Some(match self.target {
                Target::DuckDB | Target::PostgreSQL => "REPLACE",
                Target::ClickHouse => "replaceAll",
            }),
            _ => None,
        };
        if let Some(lowering) = lowering {
            self.record_capability(&format!("function:{lower}"), lowering);
        }
    }
}

fn literal_value_type(lit: &Literal) -> ValueType {
    match lit {
        Literal::String(_) => ValueType::String,
        Literal::Timestamp(_) => ValueType::Timestamp,
        Literal::Dynamic(_) => ValueType::Dynamic,
        Literal::Integer(_) => ValueType::Int,
        Literal::Float(_) => ValueType::Float,
        Literal::Bool(_) => ValueType::Bool,
        Literal::Null => ValueType::Unknown,
        Literal::Duration(_) => ValueType::Duration,
    }
}

fn format_duration_unit(d: &Duration) -> &'static str {
    match d.unit {
        DurationUnit::Milliseconds => "ms",
        DurationUnit::Seconds => "s",
        DurationUnit::Minutes => "m",
        DurationUnit::Hours => "h",
        DurationUnit::Days => "d",
        DurationUnit::Weeks => "w",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn explain_returns_stages_schema_and_target_capabilities_for_all_targets() {
        let query = r#"from events | where level = "error" and message matches "^timeout" | summarize p95_ms = p95(duration_ms) by service | limit 10"#;
        for (target, expected_pct, expected_regex) in [
            (Target::DuckDB, "quantile_cont", "regexp_matches"),
            (Target::ClickHouse, "quantile", "match"),
            (Target::PostgreSQL, "percentile_cont", "~ / !~"),
        ] {
            let options = match target {
                Target::DuckDB => AnalysisOptions::duckdb(),
                Target::ClickHouse => AnalysisOptions::clickhouse(),
                Target::PostgreSQL => AnalysisOptions::postgres(),
            };
            let plan = explain_query(query, &options).expect("explain should succeed");
            assert_eq!(plan.target, target);
            assert_eq!(plan.stages.len(), 4);
            assert_eq!(plan.stages[0].kind, "scan");
            assert_eq!(plan.stages[1].kind, "filter");
            assert_eq!(plan.stages[2].kind, "aggregate");
            assert_eq!(plan.stages[3].kind, "limit");
            assert_eq!(plan.output_schema.len(), 2);

            let pct = plan
                .capabilities
                .iter()
                .find(|c| c.capability == "percentile")
                .expect("percentile capability");
            assert_eq!(pct.lowering, expected_pct);
            assert!(pct.supported);

            let regex = plan
                .capabilities
                .iter()
                .find(|c| c.capability == "regex_match")
                .expect("regex capability");
            assert_eq!(regex.lowering, expected_regex);
        }
    }

    #[test]
    fn explain_redacts_all_literal_and_named_parameter_values() {
        let secret_literal = "SUPER_SECRET_API_KEY_99999";
        let secret_param = "TOP_SECRET_TENANT_TOKEN_77777";
        let query = format!(
            r#"from events | where message = "{secret_literal}" and event_id = $tok | limit 42"#
        );
        let params = json!({
            "tok": { "type": "string", "value": secret_param }
        });
        let plan =
            explain_query_with_parameters(&query, &AnalysisOptions::duckdb(), &params).unwrap();

        let serialized = serde_json::to_string(&plan).unwrap();
        let text = plan.render_text();
        for output in [&serialized, &text] {
            assert!(
                !output.contains(secret_literal),
                "explain leaked literal value: {output}"
            );
            assert!(
                !output.contains(secret_param),
                "explain leaked parameter value: {output}"
            );
            assert!(
                !output.contains("42"),
                "explain leaked limit literal value: {output}"
            );
        }

        assert_eq!(plan.parameters.len(), 3);
        assert_eq!(plan.parameters[0].logical_type, ValueType::String);
        assert_eq!(plan.parameters[0].name, None);
        assert_eq!(plan.parameters[1].logical_type, ValueType::String);
        assert_eq!(plan.parameters[1].name.as_deref(), Some("tok"));
        assert_eq!(plan.parameters[2].logical_type, ValueType::Int);
        assert_eq!(plan.parameters[2].name, None);
    }

    #[test]
    fn explain_with_limits_enforces_query_bytes_and_policy_timeout() {
        let query = r#"from events | where level = "error" | limit 10"#;
        let limits = CompileLimits {
            max_query_bytes: 16,
            ..CompileLimits::default()
        };
        let err = explain_query_with_limits(query, &AnalysisOptions::duckdb(), &limits)
            .expect_err("oversized query must fail explain with LQL005");
        assert_eq!(err.diagnostics[0].code, "LQL005");

        let mut options = AnalysisOptions::duckdb();
        options.policy.max_time_ms = Some(0);
        let err = explain_query(query, &options)
            .expect_err("zero policy timeout must fail explain with LQL124");
        assert_eq!(err.diagnostics[0].code, "LQL124");
    }

    #[test]
    fn explain_carries_single_budget_through_lex_parse_analyze_and_explain() {
        let query = r#"from events | where level = "error" and status_code = 500 | extend doubled = duration_ms * 2 | project service, doubled | limit 10"#;
        let options = AnalysisOptions::duckdb();
        let limits = CompileLimits::default();

        // Find the smallest step budget that succeeds through lex + parse + analyze,
        // then verify that explain traversal consumes the same carried budget and
        // still times out with LQL124 until enough steps remain for ExplainCollector.
        let mut analyze_pass_steps = None;
        for steps in 1..2_000 {
            let budget = CompileBudget::with_step_budget(5, steps);
            if let Ok((parsed, mut budget)) =
                crate::parse_with_node_spans_and_budget(query, &limits, budget)
            {
                if crate::ir::analyze_with_node_spans_and_budget(
                    &parsed.pipeline,
                    &options,
                    query,
                    &parsed.token_spans,
                    &parsed.node_spans,
                    None,
                    &mut budget,
                )
                .is_ok()
                {
                    analyze_pass_steps = Some(steps);
                    break;
                }
            }
        }
        let analyze_steps =
            analyze_pass_steps.expect("query should pass parse + analyze within 2000 steps");

        // With the exact budget that barely passes parse + analyze, full explain must
        // fail in ExplainCollector with LQL124 using the same carried budget.
        let err = explain_query_with_parameters_and_budget(
            query,
            &options,
            &Value::Null,
            &limits,
            CompileBudget::with_step_budget(5, analyze_steps),
        )
        .expect_err("carried budget must expire inside ExplainCollector");
        assert_eq!(err.diagnostics[0].code, "LQL124");

        // With a generous budget, the same query succeeds.
        let plan = explain_query_with_parameters_and_budget(
            query,
            &options,
            &Value::Null,
            &limits,
            CompileBudget::with_step_budget(5, analyze_steps + 500),
        )
        .expect("sufficient budget should succeed");
        assert_eq!(plan.stages.len(), 5);
    }

    #[test]
    fn explain_enforces_parameter_key_and_reference_limits() {
        // One supplied key reused multiple times is allowed by policy.max_parameters = 1.
        let mut policy_options = AnalysisOptions::duckdb();
        policy_options.policy.max_parameters = Some(1);
        let one_key = serde_json::json!({ "a": { "type": "string" } });
        let plan = explain_query_with_parameters(
            "from events | where service = $a or level = $a",
            &policy_options,
            &one_key,
        )
        .expect("one supplied key reused should pass policy.max_parameters = 1 in explain");
        assert_eq!(plan.parameters.len(), 2);

        // Legacy provided-key cap via policy.max_parameters
        let two_keys = serde_json::json!({
            "a": { "type": "string" },
            "b": { "type": "string" }
        });
        let err = explain_query_with_parameters("from events", &policy_options, &two_keys)
            .expect_err("provided keys above policy.max_parameters must fail explain");
        assert_eq!(err.diagnostics[0].code, "LQL122");
        assert!(err
            .to_string()
            .contains("parameter count exceeds policy limit"));

        // CompileLimits.max_parameter_references on provided keys
        let tight_limits = CompileLimits {
            max_parameter_references: 1,
            ..CompileLimits::default()
        };
        let err = explain_query_with_parameters_and_limits(
            "from events",
            &AnalysisOptions::duckdb(),
            &two_keys,
            &tight_limits,
        )
        .expect_err("provided keys above CompileLimits.max_parameter_references must fail explain");
        assert_eq!(err.diagnostics[0].code, "LQL122");

        // CompileLimits.max_parameter_references on repeated $param references
        let err = explain_query_with_parameters_and_limits(
            "from events | where service = $a or level = $a",
            &AnalysisOptions::duckdb(),
            &one_key,
            &tight_limits,
        )
        .expect_err("repeated $param references above max_parameter_references must fail explain");
        assert_eq!(err.diagnostics[0].code, "LQL122");
    }
}
