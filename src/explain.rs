use crate::ast::{AggFunction, BinOp, Duration, DurationUnit, Expr, Literal, UnaryOp};
use crate::compiler::Target;
use crate::error::DiagnosticBundle;
use crate::ir::{AnalysisOptions, RelationNode, TypedColumn, TypedExpr, ValueType};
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

/// Produce a redacted logical [`ExplainPlan`] with optional typed parameter
/// declarations. Raw parameter values are never included in the output.
pub fn explain_query_with_parameters(
    input: &str,
    options: &AnalysisOptions,
    parameters: &Value,
) -> Result<ExplainPlan, DiagnosticBundle> {
    let parsed = crate::parse_with_node_spans(input)
        .map_err(|error| crate::structured_error(input, error))?;
    let param_types = extract_declared_parameter_types(parameters);
    let typed = crate::ir::analyze_with_node_spans(
        &parsed.pipeline,
        options,
        input,
        &parsed.token_spans,
        &parsed.node_spans,
        None,
    )?;

    let mut ctx = ExplainCollector {
        target: options.target,
        param_types,
        stages: Vec::new(),
        capabilities: BTreeMap::new(),
        parameters: Vec::new(),
    };
    ctx.record_capability(
        "parameterized_queries",
        match options.target {
            Target::DuckDB | Target::ClickHouse => "positional_placeholder(?)",
            Target::PostgreSQL => "numbered_placeholder($N)",
        },
    );
    ctx.visit_node(&typed.root);

    Ok(ExplainPlan {
        target: options.target,
        language_version: typed.language_version,
        stages: ctx.stages,
        output_schema: typed.output_schema,
        capabilities: ctx.capabilities.into_values().collect(),
        parameters: ctx.parameters,
    })
}

fn extract_declared_parameter_types(parameters: &Value) -> HashMap<String, ValueType> {
    let mut map = HashMap::new();
    let Some(obj) = parameters.as_object() else {
        return map;
    };
    for (name, val) in obj {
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
    map
}

struct ExplainCollector {
    target: Target,
    param_types: HashMap<String, ValueType>,
    stages: Vec<ExplainStage>,
    capabilities: BTreeMap<String, CapabilityDecision>,
    parameters: Vec<RedactedParameter>,
}

impl ExplainCollector {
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

    fn visit_node(&mut self, node: &RelationNode) {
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
                self.visit_node(input);
                let pred = self.redact_typed_expr(predicate);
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
                self.visit_node(input);
                let parts: Vec<String> = assignments
                    .iter()
                    .map(|a| format!("{} = {}", a.name, self.redact_typed_expr(&a.expr)))
                    .collect();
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
                self.visit_node(input);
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
                self.visit_node(input);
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
                self.visit_node(input);
                let rhs = self.redact_typed_expr(expr);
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
                self.visit_node(input);
                let items: Vec<String> = expressions
                    .iter()
                    .map(|e| self.redact_typed_expr(e))
                    .collect();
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
                self.visit_node(input);
                let items: Vec<String> = expressions
                    .iter()
                    .map(|e| self.redact_typed_expr(e))
                    .collect();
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
                self.visit_node(input);
                let mut agg_parts = Vec::new();
                for agg in aggregations {
                    let args: Vec<String> =
                        agg.args.iter().map(|e| self.redact_typed_expr(e)).collect();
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
                let group_parts: Vec<String> =
                    groups.iter().map(|g| self.redact_typed_expr(g)).collect();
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
                self.visit_node(input);
                let parts: Vec<String> = keys
                    .iter()
                    .map(|key| {
                        let nulls = match key.nulls {
                            Some(crate::ast::NullsOrder::First) => " nulls first",
                            Some(crate::ast::NullsOrder::Last) => " nulls last",
                            None => "",
                        };
                        format!(
                            "{} {}{}",
                            self.redact_typed_expr(&key.expr),
                            key.order.to_string().to_ascii_lowercase(),
                            nulls
                        )
                    })
                    .collect();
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
                self.visit_node(input);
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
                self.visit_node(input);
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
                self.visit_node(input);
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

    fn redact_typed_expr(&mut self, typed: &TypedExpr) -> String {
        self.redact_expr(&typed.expr, &typed.field_type)
    }

    fn redact_expr(&mut self, expr: &Expr, hint_type: &ValueType) -> String {
        match expr {
            Expr::Column(name) => name.clone(),
            Expr::Wildcard => "*".to_string(),
            Expr::Parameter(name) => {
                let vt = self
                    .param_types
                    .get(name)
                    .cloned()
                    .unwrap_or_else(|| hint_type.clone());
                self.record_param(Some(name.clone()), vt)
            }
            Expr::Literal(lit) => {
                let vt = literal_value_type(lit);
                self.record_param(None, vt)
            }
            Expr::Alias { name, expr } => {
                let inner = self.redact_expr(expr, hint_type);
                format!("{name} = {inner}")
            }
            Expr::UnaryOp { op, expr } => {
                let inner = self.redact_expr(expr, &ValueType::Unknown);
                match op {
                    UnaryOp::Not => format!("not ({inner})"),
                    UnaryOp::Neg => format!("-({inner})"),
                }
            }
            Expr::BinaryOp { left, op, right } => {
                self.record_binop_capability(*op);
                let l = self.redact_expr(left, &ValueType::Unknown);
                let r = self.redact_expr(right, &ValueType::Unknown);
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
                format!("({l} {op_str} {r})")
            }
            Expr::InList {
                expr,
                values,
                negated,
            } => {
                let lhs = self.redact_expr(expr, &ValueType::Unknown);
                let items: Vec<String> = values
                    .iter()
                    .map(|v| self.redact_expr(v, &ValueType::Unknown))
                    .collect();
                format!(
                    "({lhs} {}in ({}))",
                    if *negated { "not " } else { "" },
                    items.join(", ")
                )
            }
            Expr::Between {
                expr,
                low,
                high,
                negated,
            } => {
                let lhs = self.redact_expr(expr, &ValueType::Unknown);
                let lo = self.redact_expr(low, &ValueType::Unknown);
                let hi = self.redact_expr(high, &ValueType::Unknown);
                format!(
                    "({lhs} {}between {lo} and {hi})",
                    if *negated { "not " } else { "" }
                )
            }
            Expr::Function { name, args } => {
                let lower = name.to_ascii_lowercase();
                self.record_function_capability(&lower);
                let rendered: Vec<String> = args
                    .iter()
                    .map(|a| self.redact_expr(a, &ValueType::Unknown))
                    .collect();
                format!("{lower}({})", rendered.join(", "))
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
}
