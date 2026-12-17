//! Target-agnostic IR optimization passes.
//!
//! Currently implements top-down projection pruning and dead-`Extend`
//! elimination over [`RelationNode`] trees while preserving
//! [`TypedPipeline::output_schema`], wildcard/duplicate-column contracts,
//! `attrs.*` dynamic references, and error-preserving semantics.

use crate::ast::{BinOp, Expr};
use crate::ir::{RelationNode, TypedPipeline};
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
    let root = optimize_node(&pipeline.root, RequiredColumns::All);
    TypedPipeline {
        root,
        output_schema: pipeline.output_schema.clone(),
        language_version: pipeline.language_version.clone(),
        target: pipeline.target,
    }
}

fn optimize_node(node: &RelationNode, required: RequiredColumns) -> RelationNode {
    match node {
        RelationNode::Scan {
            source,
            columns,
            physical_columns,
            filtered,
        } => {
            let mut columns = columns.clone();
            let mut physical_columns = physical_columns.clone();
            if let RequiredColumns::Subset(req) = required {
                columns.retain(|column| req.contains(&column.name));
                physical_columns.retain(|mapping| req.contains(&mapping.logical));
            }
            RelationNode::Scan {
                source: source.clone(),
                columns,
                physical_columns,
                filtered: *filtered,
            }
        }
        RelationNode::Filter {
            input, predicate, ..
        } => {
            let child_required = match required {
                RequiredColumns::All => RequiredColumns::All,
                RequiredColumns::Subset(mut req) => {
                    if collect_expr_columns(&predicate.expr, &mut req) {
                        RequiredColumns::All
                    } else {
                        RequiredColumns::Subset(req)
                    }
                }
            };
            let optimized_input = optimize_node(input, child_required);
            let columns = optimized_input.columns().to_vec();
            RelationNode::Filter {
                input: Box::new(optimized_input),
                predicate: predicate.clone(),
                columns,
            }
        }
        RelationNode::Sort { input, keys, .. } => {
            let child_required = match required {
                RequiredColumns::All => RequiredColumns::All,
                RequiredColumns::Subset(mut req) => {
                    let mut needs_all = false;
                    for (expr, _, _) in keys {
                        if collect_expr_columns(&expr.expr, &mut req) {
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
            let optimized_input = optimize_node(input, child_required);
            let columns = optimized_input.columns().to_vec();
            RelationNode::Sort {
                input: Box::new(optimized_input),
                keys: keys.clone(),
                columns,
            }
        }
        RelationNode::Limit { input, count, .. } => {
            let optimized_input = optimize_node(input, required);
            let columns = optimized_input.columns().to_vec();
            RelationNode::Limit {
                input: Box::new(optimized_input),
                count: *count,
                columns,
            }
        }
        RelationNode::Offset { input, count, .. } => {
            let optimized_input = optimize_node(input, required);
            let columns = optimized_input.columns().to_vec();
            RelationNode::Offset {
                input: Box::new(optimized_input),
                count: *count,
                columns,
            }
        }
        RelationNode::TimeSeries {
            input,
            interval,
            columns,
        } => {
            // `compiler::render_relation` implicitly reads `q."timestamp"`.
            let mut req = HashSet::with_capacity(1);
            req.insert("timestamp".to_string());
            let optimized_input = optimize_node(input, RequiredColumns::Subset(req));
            RelationNode::TimeSeries {
                input: Box::new(optimized_input),
                interval: interval.clone(),
                columns: columns.clone(),
            }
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
                if collect_expr_columns(&group.expr, &mut req) {
                    needs_all = true;
                }
            }
            for agg in aggregations {
                for arg in &agg.args {
                    if collect_expr_columns(&arg.expr, &mut req) {
                        needs_all = true;
                    }
                }
            }
            let child_required = if needs_all {
                RequiredColumns::All
            } else {
                RequiredColumns::Subset(req)
            };
            let optimized_input = optimize_node(input, child_required);
            RelationNode::Aggregate {
                input: Box::new(optimized_input),
                aggregations: aggregations.clone(),
                groups: groups.clone(),
                columns: columns.clone(),
            }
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
            let child_required = if has_wildcard {
                RequiredColumns::All
            } else {
                let mut req = HashSet::new();
                let mut needs_all = false;
                for expression in expressions {
                    if collect_expr_columns(&expression.expr, &mut req) {
                        needs_all = true;
                    }
                }
                if needs_all {
                    RequiredColumns::All
                } else {
                    RequiredColumns::Subset(req)
                }
            };
            let optimized_input = optimize_node(input, child_required);
            RelationNode::Distinct {
                input: Box::new(optimized_input),
                expressions: expressions.clone(),
                columns: columns.clone(),
            }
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
                let optimized_input = optimize_node(input, RequiredColumns::All);
                return RelationNode::Project {
                    input: Box::new(optimized_input),
                    expressions: expressions.clone(),
                    columns: columns.clone(),
                };
            }

            let (kept_expressions, kept_columns) = match &required {
                RequiredColumns::Subset(req) if expressions.len() == columns.len() => {
                    let mut kept_exprs = Vec::with_capacity(expressions.len());
                    let mut kept_cols = Vec::with_capacity(columns.len());
                    for (expression, column) in expressions.iter().zip(columns.iter()) {
                        if req.contains(&column.name) || !is_safe_to_eliminate(&expression.expr) {
                            kept_exprs.push(expression.clone());
                            kept_cols.push(column.clone());
                        }
                    }
                    if kept_exprs.is_empty() {
                        // All expressions were unreferenced and safe to drop;
                        // bypass this projection completely.
                        return optimize_node(input, required);
                    }
                    (kept_exprs, kept_cols)
                }
                _ => (expressions.clone(), columns.clone()),
            };

            let mut req = HashSet::new();
            let mut needs_all = false;
            for expression in &kept_expressions {
                if collect_expr_columns(&expression.expr, &mut req) {
                    needs_all = true;
                }
            }
            let child_required = if needs_all {
                RequiredColumns::All
            } else {
                RequiredColumns::Subset(req)
            };
            let optimized_input = optimize_node(input, child_required);
            RelationNode::Project {
                input: Box::new(optimized_input),
                expressions: kept_expressions,
                columns: kept_columns,
            }
        }
        RelationNode::ProjectAway {
            input,
            excluded,
            columns,
        } => match required {
            RequiredColumns::All => {
                let child_req: HashSet<String> =
                    columns.iter().map(|column| column.name.clone()).collect();
                let optimized_input = optimize_node(input, RequiredColumns::Subset(child_req));
                RelationNode::ProjectAway {
                    input: Box::new(optimized_input),
                    excluded: excluded.clone(),
                    columns: columns.clone(),
                }
            }
            RequiredColumns::Subset(req) => {
                let mut kept_columns = columns.clone();
                kept_columns.retain(|column| req.contains(&column.name));
                if kept_columns.is_empty() {
                    return optimize_node(input, RequiredColumns::Subset(req));
                }
                let optimized_input = optimize_node(input, RequiredColumns::Subset(req));
                RelationNode::ProjectAway {
                    input: Box::new(optimized_input),
                    excluded: excluded.clone(),
                    columns: kept_columns,
                }
            }
        },
        RelationNode::ProjectRename {
            input,
            renames,
            columns,
        } => match required {
            RequiredColumns::All => {
                let optimized_input = optimize_node(input, RequiredColumns::All);
                RelationNode::ProjectRename {
                    input: Box::new(optimized_input),
                    renames: renames.clone(),
                    columns: columns.clone(),
                }
            }
            RequiredColumns::Subset(req) => {
                let mut kept_columns = columns.clone();
                kept_columns.retain(|column| req.contains(&column.name));
                if kept_columns.is_empty() {
                    return optimize_node(input, RequiredColumns::Subset(HashSet::new()));
                }
                let mut child_req = HashSet::with_capacity(kept_columns.len());
                for column in &kept_columns {
                    let source_name = renames
                        .iter()
                        .find(|(new_name, _)| *new_name == column.name)
                        .map(|(_, old_name)| old_name.as_str())
                        .unwrap_or(column.name.as_str());
                    child_req.insert(source_name.to_string());
                }
                let optimized_input = optimize_node(input, RequiredColumns::Subset(child_req));
                RelationNode::ProjectRename {
                    input: Box::new(optimized_input),
                    renames: renames.clone(),
                    columns: kept_columns,
                }
            }
        },
        RelationNode::Let {
            input, name, expr, ..
        } => {
            let optimized_input = optimize_node(input, required);
            let columns = optimized_input.columns().to_vec();
            RelationNode::Let {
                input: Box::new(optimized_input),
                name: name.clone(),
                expr: expr.clone(),
                columns,
            }
        }
        RelationNode::Extend {
            input,
            assignments,
            columns,
        } => match required {
            RequiredColumns::All => {
                let optimized_input = optimize_node(input, RequiredColumns::All);
                RelationNode::Extend {
                    input: Box::new(optimized_input),
                    assignments: assignments.clone(),
                    columns: columns.clone(),
                }
            }
            RequiredColumns::Subset(req) => {
                let mut needed = req.clone();
                let mut needs_all = false;
                let mut kept_rev = Vec::with_capacity(assignments.len());

                for assignment in assignments.iter().rev() {
                    let is_required = needed.contains(&assignment.name);
                    if !is_required && is_safe_to_eliminate(&assignment.expr.expr) {
                        continue;
                    }
                    // Shadowing: this assignment defines `assignment.name`, so
                    // upstream stages do not need `assignment.name` unless its
                    // own expression references it.
                    needed.remove(&assignment.name);
                    if collect_expr_columns(&assignment.expr.expr, &mut needed) {
                        needs_all = true;
                    }
                    kept_rev.push(assignment.clone());
                }

                if kept_rev.is_empty() {
                    return optimize_node(input, RequiredColumns::Subset(req));
                }

                kept_rev.reverse();
                let kept_assignments = kept_rev;

                let child_required = if needs_all {
                    RequiredColumns::All
                } else {
                    RequiredColumns::Subset(needed)
                };
                let optimized_input = optimize_node(input, child_required);

                let preserves_wildcard = optimized_input.preserves_wildcard_output()
                    && !kept_assignments.iter().any(|assignment| {
                        optimized_input
                            .columns()
                            .iter()
                            .any(|column| column.name == assignment.name)
                    });
                let mut kept_columns = columns.clone();
                if !preserves_wildcard {
                    kept_columns.retain(|column| {
                        req.contains(&column.name)
                            || kept_assignments
                                .iter()
                                .any(|assignment| assignment.name == column.name)
                    });
                }

                RelationNode::Extend {
                    input: Box::new(optimized_input),
                    assignments: kept_assignments,
                    columns: kept_columns,
                }
            }
        },
    }
}

/// Collect all column names referenced by `expr` into `out`.
///
/// Returns `true` if a wildcard (`*`) was encountered, indicating that all
/// upstream columns are required.
fn collect_expr_columns(expr: &Expr, out: &mut HashSet<String>) -> bool {
    match expr {
        Expr::Wildcard => true,
        Expr::Column(name) => {
            if name == "*" {
                return true;
            }
            out.insert(name.clone());
            // Keep dynamic `attrs.*` references working by also preserving the
            // `"attrs"` root column when referenced.
            if name.split('.').next() == Some("attrs") && name != "attrs" {
                out.insert("attrs".to_string());
            }
            false
        }
        Expr::Alias { expr, .. } | Expr::UnaryOp { expr, .. } => collect_expr_columns(expr, out),
        Expr::BinaryOp { left, right, .. } => {
            let l = collect_expr_columns(left, out);
            let r = collect_expr_columns(right, out);
            l || r
        }
        Expr::Function { args, .. } => {
            let mut wildcard = false;
            for arg in args {
                if collect_expr_columns(arg, out) {
                    wildcard = true;
                }
            }
            wildcard
        }
        Expr::InList { expr, values, .. } => {
            let mut wildcard = collect_expr_columns(expr, out);
            for value in values {
                if collect_expr_columns(value, out) {
                    wildcard = true;
                }
            }
            wildcard
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            let a = collect_expr_columns(expr, out);
            let b = collect_expr_columns(low, out);
            let c = collect_expr_columns(high, out);
            a || b || c
        }
        Expr::Literal(_) | Expr::Parameter(_) => false,
    }
}

/// Conservatively determines whether an expression is pure, cannot change row
/// count, and cannot raise a runtime error on valid typed input across DuckDB,
/// ClickHouse, and PostgreSQL.
///
/// Expressions containing division/modulo, regex matching, type casts,
/// domain-restricted math (`log`, `sqrt`), `substring`, `bin`, `round`, or
/// unknown functions are conservatively treated as fallible and preserved.
pub(crate) fn is_safe_to_eliminate(expr: &Expr) -> bool {
    match expr {
        Expr::Column(_) | Expr::Literal(_) | Expr::Parameter(_) => true,
        Expr::Wildcard => false,
        Expr::Alias { expr, .. } | Expr::UnaryOp { expr, .. } => is_safe_to_eliminate(expr),
        Expr::BinaryOp { left, op, right } => {
            if matches!(
                op,
                BinOp::Div | BinOp::Mod | BinOp::Matches | BinOp::NotMatches
            ) {
                return false;
            }
            is_safe_to_eliminate(left) && is_safe_to_eliminate(right)
        }
        Expr::InList { expr, values, .. } => {
            is_safe_to_eliminate(expr) && values.iter().all(is_safe_to_eliminate)
        }
        Expr::Between {
            expr, low, high, ..
        } => is_safe_to_eliminate(expr) && is_safe_to_eliminate(low) && is_safe_to_eliminate(high),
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
                    | "is_null"
                    | "is_not_null"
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
            is_total && args.iter().all(is_safe_to_eliminate)
        }
    }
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
            | RelationNode::ProjectAway { input, .. }
            | RelationNode::ProjectRename { input, .. }
            | RelationNode::Let { input, .. }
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
