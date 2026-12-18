//! Target-agnostic IR optimization passes.
//!
//! Currently implements top-down projection pruning and dead-`Extend`
//! elimination over [`RelationNode`] trees while preserving
//! [`TypedPipeline::output_schema`], wildcard/duplicate-column contracts,
//! `attrs.*` dynamic references, and error-preserving semantics.

use crate::ast::{BinOp, Expr};
use crate::error::DiagnosticBundle;
use crate::ir::{RelationNode, TypedPipeline};
use crate::limits::CompileBudget;
use std::collections::HashSet;

#[derive(Debug, Clone)]
enum RequiredColumns {
    /// Every column produced by this node is required downstream.
    All,
    /// Only the listed column names are required downstream.
    Subset(HashSet<String>),
}

/// Optimize a typed pipeline by pruning unused columns and eliminating dead,
/// provably non-failing `Extend` stages.
///
/// `pipeline.output_schema`, `pipeline.language_version`, and `pipeline.target`
/// are preserved unchanged.
pub fn optimize(pipeline: &TypedPipeline) -> TypedPipeline {
    let mut unlimited = CompileBudget::unlimited();
    optimize_with_budget(pipeline, &mut unlimited)
        .expect("unbounded optimization budget cannot fail")
}

/// Optimize a typed pipeline while cooperatively checking a shared [`CompileBudget`].
pub(crate) fn optimize_with_budget(
    pipeline: &TypedPipeline,
    budget: &mut CompileBudget,
) -> Result<TypedPipeline, DiagnosticBundle> {
    let root = optimize_node(&pipeline.root, RequiredColumns::All, budget)?;
    Ok(TypedPipeline {
        root,
        output_schema: pipeline.output_schema.clone(),
        language_version: pipeline.language_version.clone(),
        target: pipeline.target,
    })
}

enum OptimizeFrame<'a> {
    Filter {
        predicate: &'a crate::ir::TypedExpr,
    },
    Sort {
        keys: &'a [(
            crate::ir::TypedExpr,
            crate::ast::Order,
            crate::ast::NullsOrder,
        )],
    },
    Limit {
        count: usize,
    },
    Offset {
        count: usize,
    },
    TimeSeries {
        interval: &'a crate::ast::Duration,
        columns: &'a [crate::ir::TypedColumn],
    },
    Aggregate {
        aggregations: &'a [crate::ir::TypedAggregation],
        groups: &'a [crate::ir::TypedExpr],
        columns: &'a [crate::ir::TypedColumn],
    },
    Distinct {
        expressions: &'a [crate::ir::TypedExpr],
        columns: &'a [crate::ir::TypedColumn],
        has_wildcard: bool,
    },
    Project {
        expressions: Vec<crate::ir::TypedExpr>,
        columns: Vec<crate::ir::TypedColumn>,
        has_wildcard: bool,
    },
    Extend {
        name: &'a str,
        expr: &'a crate::ir::TypedExpr,
        columns: &'a [crate::ir::TypedColumn],
        prune_req: Option<HashSet<String>>,
    },
}

fn optimize_node(
    root: &RelationNode,
    initial_required: RequiredColumns,
    budget: &mut CompileBudget,
) -> Result<RelationNode, DiagnosticBundle> {
    let mut frames: Vec<OptimizeFrame<'_>> = Vec::new();
    let mut current = root;
    let mut required = initial_required;

    let mut rebuilt = loop {
        budget.check().map_err(|error| error.bundle())?;
        match current {
            RelationNode::Scan {
                source,
                columns,
                physical_columns,
                filtered,
            } => {
                let mut pruned_columns = columns.clone();
                let mut pruned_physical = physical_columns.clone();
                if let RequiredColumns::Subset(req) = &required {
                    pruned_columns.retain(|column| req.contains(&column.name));
                    pruned_physical.retain(|mapping| req.contains(&mapping.logical));
                }
                break RelationNode::Scan {
                    source: source.clone(),
                    columns: pruned_columns,
                    physical_columns: pruned_physical,
                    filtered: *filtered,
                };
            }
            RelationNode::Filter {
                input, predicate, ..
            } => {
                required = match required {
                    RequiredColumns::All => RequiredColumns::All,
                    RequiredColumns::Subset(mut req) => {
                        if collect_expr_columns(&predicate.expr, &mut req, budget)? {
                            RequiredColumns::All
                        } else {
                            RequiredColumns::Subset(req)
                        }
                    }
                };
                frames.push(OptimizeFrame::Filter { predicate });
                current = input.as_ref();
            }
            RelationNode::Sort { input, keys, .. } => {
                required = match required {
                    RequiredColumns::All => RequiredColumns::All,
                    RequiredColumns::Subset(mut req) => {
                        let mut needs_all = false;
                        for (expr, _, _) in keys {
                            if collect_expr_columns(&expr.expr, &mut req, budget)? {
                                needs_all = true;
                            }
                        }
                        if needs_all {
                            RequiredColumns::All
                        } else {
                            RequiredColumns::Subset(req)
                        }
                    }
                };
                frames.push(OptimizeFrame::Sort { keys });
                current = input.as_ref();
            }
            RelationNode::Limit { input, count, .. } => {
                frames.push(OptimizeFrame::Limit { count: *count });
                current = input.as_ref();
            }
            RelationNode::Offset { input, count, .. } => {
                frames.push(OptimizeFrame::Offset { count: *count });
                current = input.as_ref();
            }
            RelationNode::TimeSeries {
                input,
                interval,
                columns,
            } => {
                // `compiler::render_relation_into` implicitly reads `q."timestamp"`.
                let mut req = HashSet::with_capacity(1);
                req.insert("timestamp".to_string());
                required = RequiredColumns::Subset(req);
                frames.push(OptimizeFrame::TimeSeries { interval, columns });
                current = input.as_ref();
            }
            RelationNode::Aggregate {
                input,
                aggregations,
                groups,
                columns,
            } => {
                let mut req = HashSet::new();
                let mut needs_all = false;
                for group in groups {
                    if collect_expr_columns(&group.expr, &mut req, budget)? {
                        needs_all = true;
                    }
                }
                for agg in aggregations {
                    if let Some(arg) = &agg.arg {
                        if collect_expr_columns(&arg.expr, &mut req, budget)? {
                            needs_all = true;
                        }
                    }
                }
                required = if needs_all {
                    RequiredColumns::All
                } else {
                    RequiredColumns::Subset(req)
                };
                frames.push(OptimizeFrame::Aggregate {
                    aggregations,
                    groups,
                    columns,
                });
                current = input.as_ref();
            }
            RelationNode::Distinct {
                input,
                expressions,
                columns,
            } => {
                // Never prune projected columns of `Distinct`: deduplication
                // semantics depend on every projected expression.
                let has_wildcard = expressions
                    .iter()
                    .any(|expression| expression.expr.is_wildcard());
                required = if has_wildcard {
                    RequiredColumns::All
                } else {
                    let mut req = HashSet::new();
                    let mut needs_all = false;
                    for expression in expressions {
                        if collect_expr_columns(&expression.expr, &mut req, budget)? {
                            needs_all = true;
                        }
                    }
                    if needs_all {
                        RequiredColumns::All
                    } else {
                        RequiredColumns::Subset(req)
                    }
                };
                frames.push(OptimizeFrame::Distinct {
                    expressions,
                    columns,
                    has_wildcard,
                });
                current = input.as_ref();
            }
            RelationNode::Project {
                input,
                expressions,
                columns,
            } => {
                let has_wildcard = expressions
                    .iter()
                    .any(|expression| expression.expr.is_wildcard());
                if has_wildcard {
                    required = RequiredColumns::All;
                    frames.push(OptimizeFrame::Project {
                        expressions: expressions.clone(),
                        columns: columns.clone(),
                        has_wildcard: true,
                    });
                    current = input.as_ref();
                    continue;
                }

                let (kept_expressions, kept_columns) = match &required {
                    RequiredColumns::Subset(req) if expressions.len() == columns.len() => {
                        let mut kept_exprs = Vec::with_capacity(expressions.len());
                        let mut kept_cols = Vec::with_capacity(columns.len());
                        for (expression, column) in expressions.iter().zip(columns.iter()) {
                            if req.contains(&column.name)
                                || !is_safe_to_eliminate_with_budget(&expression.expr, budget)?
                            {
                                kept_exprs.push(expression.clone());
                                kept_cols.push(column.clone());
                            }
                        }
                        if kept_exprs.is_empty() {
                            // All expressions were unreferenced and safe to drop;
                            // bypass this projection completely.
                            current = input.as_ref();
                            continue;
                        }
                        (kept_exprs, kept_cols)
                    }
                    _ => (expressions.clone(), columns.clone()),
                };
                let mut req = HashSet::new();
                let mut needs_all = false;
                for expression in &kept_expressions {
                    if collect_expr_columns(&expression.expr, &mut req, budget)? {
                        needs_all = true;
                    }
                }
                required = if needs_all {
                    RequiredColumns::All
                } else {
                    RequiredColumns::Subset(req)
                };
                frames.push(OptimizeFrame::Project {
                    expressions: kept_expressions,
                    columns: kept_columns,
                    has_wildcard: false,
                });
                current = input.as_ref();
            }
            RelationNode::Extend {
                input,
                name,
                expr,
                columns,
            } => match required {
                RequiredColumns::All => {
                    frames.push(OptimizeFrame::Extend {
                        name,
                        expr,
                        columns,
                        prune_req: None,
                    });
                    required = RequiredColumns::All;
                    current = input.as_ref();
                }
                RequiredColumns::Subset(req) => {
                    let is_name_required = req.contains(name);
                    if !is_name_required && is_safe_to_eliminate_with_budget(&expr.expr, budget)? {
                        required = RequiredColumns::Subset(req);
                        current = input.as_ref();
                        continue;
                    }

                    // Shadowing: this `Extend` defines `name`, so downstream
                    // references to `name` do not require `name` from `input`
                    // unless `expr` itself references `name`.
                    let mut child_req = req.clone();
                    child_req.remove(name);
                    let needs_all = collect_expr_columns(&expr.expr, &mut child_req, budget)?;
                    required = if needs_all {
                        RequiredColumns::All
                    } else {
                        RequiredColumns::Subset(child_req)
                    };
                    frames.push(OptimizeFrame::Extend {
                        name,
                        expr,
                        columns,
                        prune_req: Some(req),
                    });
                    current = input.as_ref();
                }
            },
        }
    };

    let mut preserves_wildcard = false;
    for frame in frames.into_iter().rev() {
        budget.check().map_err(|error| error.bundle())?;
        rebuilt = match frame {
            OptimizeFrame::Filter { predicate } => {
                let columns = rebuilt.columns().to_vec();
                RelationNode::Filter {
                    input: Box::new(rebuilt),
                    predicate: predicate.clone(),
                    columns,
                }
            }
            OptimizeFrame::Sort { keys } => {
                let columns = rebuilt.columns().to_vec();
                RelationNode::Sort {
                    input: Box::new(rebuilt),
                    keys: keys.to_vec(),
                    columns,
                }
            }
            OptimizeFrame::Limit { count } => {
                let columns = rebuilt.columns().to_vec();
                RelationNode::Limit {
                    input: Box::new(rebuilt),
                    count,
                    columns,
                }
            }
            OptimizeFrame::Offset { count } => {
                let columns = rebuilt.columns().to_vec();
                RelationNode::Offset {
                    input: Box::new(rebuilt),
                    count,
                    columns,
                }
            }
            OptimizeFrame::TimeSeries { interval, columns } => {
                preserves_wildcard = false;
                RelationNode::TimeSeries {
                    input: Box::new(rebuilt),
                    interval: interval.clone(),
                    columns: columns.to_vec(),
                }
            }
            OptimizeFrame::Aggregate {
                aggregations,
                groups,
                columns,
            } => {
                preserves_wildcard = false;
                RelationNode::Aggregate {
                    input: Box::new(rebuilt),
                    aggregations: aggregations.to_vec(),
                    groups: groups.to_vec(),
                    columns: columns.to_vec(),
                }
            }
            OptimizeFrame::Distinct {
                expressions,
                columns,
                has_wildcard,
            } => {
                preserves_wildcard = has_wildcard;
                RelationNode::Distinct {
                    input: Box::new(rebuilt),
                    expressions: expressions.to_vec(),
                    columns: columns.to_vec(),
                }
            }
            OptimizeFrame::Project {
                expressions,
                columns,
                has_wildcard,
            } => {
                preserves_wildcard = has_wildcard;
                RelationNode::Project {
                    input: Box::new(rebuilt),
                    expressions,
                    columns,
                }
            }
            OptimizeFrame::Extend {
                name,
                expr,
                columns,
                prune_req,
            } => {
                let replaces_existing = rebuilt.columns().iter().any(|column| column.name == name);
                preserves_wildcard = preserves_wildcard && !replaces_existing;
                let mut next_columns = columns.to_vec();
                if let Some(req) = prune_req {
                    if !preserves_wildcard {
                        next_columns
                            .retain(|column| req.contains(&column.name) || column.name == name);
                    }
                }
                RelationNode::Extend {
                    input: Box::new(rebuilt),
                    name: name.to_string(),
                    expr: expr.clone(),
                    columns: next_columns,
                }
            }
        };
    }

    Ok(rebuilt)
}

/// Collect all column names referenced by `expr` into `out`.
///
/// Returns `true` if a wildcard (`*`) was encountered, indicating that all
/// upstream columns are required.
fn collect_expr_columns(
    root: &Expr,
    out: &mut HashSet<String>,
    budget: &mut CompileBudget,
) -> Result<bool, DiagnosticBundle> {
    let mut wildcard = false;
    let mut stack = vec![root];
    while let Some(expr) = stack.pop() {
        budget.check().map_err(|error| error.bundle())?;
        match expr {
            Expr::Wildcard => {
                wildcard = true;
            }
            Expr::Column(name) => {
                if name == "*" {
                    wildcard = true;
                } else {
                    out.insert(name.clone());
                    // Keep dynamic `attrs.*` references working by also preserving the
                    // `"attrs"` root column when referenced.
                    if name.split('.').next() == Some("attrs") && name != "attrs" {
                        out.insert("attrs".to_string());
                    }
                }
            }
            Expr::Alias { expr, .. } | Expr::UnaryOp { expr, .. } => {
                stack.push(expr);
            }
            Expr::BinaryOp { left, right, .. } => {
                stack.push(right);
                stack.push(left);
            }
            Expr::Function { args, .. } => {
                stack.extend(args.iter());
            }
            Expr::InList { expr, values, .. } => {
                stack.push(expr);
                stack.extend(values.iter());
            }
            Expr::Between {
                expr, low, high, ..
            } => {
                stack.push(expr);
                stack.push(low);
                stack.push(high);
            }
            Expr::Literal(_) | Expr::Parameter(_) => {}
        }
    }
    Ok(wildcard)
}

/// Conservatively determines whether an expression is pure, cannot change row
/// count, and cannot raise a runtime error on valid typed input across DuckDB,
/// ClickHouse, and PostgreSQL.
///
/// Expressions containing division/modulo, regex matching, type casts,
/// domain-restricted math (`log`, `sqrt`), `substring`, `bin`, `round`, or
/// unknown functions are conservatively treated as fallible and preserved.
fn is_safe_to_eliminate_with_budget(
    root: &Expr,
    budget: &mut CompileBudget,
) -> Result<bool, DiagnosticBundle> {
    let mut stack = vec![root];
    while let Some(expr) = stack.pop() {
        budget.check().map_err(|error| error.bundle())?;
        match expr {
            Expr::Column(_) | Expr::Literal(_) | Expr::Parameter(_) => {}
            Expr::Wildcard => return Ok(false),
            Expr::Alias { expr, .. } | Expr::UnaryOp { expr, .. } => {
                stack.push(expr);
            }
            Expr::BinaryOp { left, op, right } => {
                if matches!(
                    op,
                    BinOp::Div | BinOp::Mod | BinOp::Matches | BinOp::NotMatches
                ) {
                    return Ok(false);
                }
                stack.push(right);
                stack.push(left);
            }
            Expr::InList { expr, values, .. } => {
                stack.push(expr);
                stack.extend(values.iter());
            }
            Expr::Between {
                expr, low, high, ..
            } => {
                stack.push(expr);
                stack.push(low);
                stack.push(high);
            }
            Expr::Function { name, args } => {
                let lower = name.to_ascii_lowercase();
                let is_total = matches!(
                    lower.as_str(),
                    "tolower"
                        | "toupper"
                        | "trim"
                        | "strlen"
                        | "replace"
                        | "isempty"
                        | "isnotempty"
                        | "coalesce"
                        | "if"
                        | "abs"
                        | "floor"
                        | "ceil"
                        | "now"
                        | "typeof"
                        | "array_length"
                        | "split"
                );
                if !is_total {
                    return Ok(false);
                }
                stack.extend(args.iter());
            }
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::AnalysisOptions;

    fn scan_columns(node: &RelationNode) -> Vec<&str> {
        match node {
            RelationNode::Scan { columns, .. } => columns.iter().map(|c| c.name.as_str()).collect(),
            RelationNode::Filter { input, .. }
            | RelationNode::Extend { input, .. }
            | RelationNode::Project { input, .. }
            | RelationNode::Aggregate { input, .. }
            | RelationNode::Distinct { input, .. }
            | RelationNode::Sort { input, .. }
            | RelationNode::Limit { input, .. }
            | RelationNode::Offset { input, .. }
            | RelationNode::TimeSeries { input, .. } => scan_columns(input),
        }
    }

    #[test]
    fn prunes_scan_and_dead_extends() {
        let typed = crate::analyze_source(
            "from events | extend a = duration_ms * 2 | extend b = duration_ms * 3 | extend c = a + b | project service, a",
            &AnalysisOptions::duckdb(),
        )
        .unwrap();
        let optimized = optimize(&typed);
        assert_eq!(optimized.output_schema, typed.output_schema);
        assert_eq!(
            scan_columns(&optimized.root),
            vec!["duration_ms", "service"]
        );
    }

    #[test]
    fn timeseries_keeps_only_timestamp_and_filter_columns() {
        let typed = crate::analyze_source(
            r#"from events | where level = "error" | timeseries 5m"#,
            &AnalysisOptions::duckdb(),
        )
        .unwrap();
        let optimized = optimize(&typed);
        assert_eq!(optimized.output_schema, typed.output_schema);
        assert_eq!(scan_columns(&optimized.root), vec!["level", "timestamp"]);
    }

    #[test]
    fn summarize_count_scans_zero_columns() {
        let typed = crate::analyze_source(
            "from events | summarize count()",
            &AnalysisOptions::duckdb(),
        )
        .unwrap();
        let optimized = optimize(&typed);
        assert_eq!(optimized.output_schema, typed.output_schema);
        assert!(scan_columns(&optimized.root).is_empty());
    }

    #[test]
    fn extend_shadowing_skips_original_column() {
        let typed = crate::analyze_source(
            r#"from events | extend service = "replacement" | project service"#,
            &AnalysisOptions::duckdb(),
        )
        .unwrap();
        let optimized = optimize(&typed);
        assert_eq!(optimized.output_schema, typed.output_schema);
        assert!(scan_columns(&optimized.root).is_empty());
    }

    #[test]
    fn fallible_dead_extend_is_preserved() {
        let typed = crate::analyze_source(
            "from events | extend ratio = duration_ms / status_code | project service",
            &AnalysisOptions::duckdb(),
        )
        .unwrap();
        let optimized = optimize(&typed);
        assert_eq!(
            scan_columns(&optimized.root),
            vec!["duration_ms", "service", "status_code"]
        );
    }
}
