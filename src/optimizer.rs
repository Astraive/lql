//! Rule-based IR optimizer for LQL [`TypedPipeline`] trees.
//!
//! Runs between `ir::analyze` and `compiler::render`. All transformations are
//! strictly semantics-preserving under three-valued SQL NULL logic across
//! DuckDB, ClickHouse, and PostgreSQL:
//!
//! - Merges adjacent `Filter` nodes into one conjunctive `AND` predicate while
//!   preserving left-to-right evaluation and parameter binding order.
//! - Folds adjacent `Limit` nodes into `min(outer, inner)` when no `Offset`
//!   separates them (including `policy.max_result_rows`).
//! - Splits top-level `AND` conjuncts and pushes safe conjuncts below `Sort`,
//!   `Distinct`, `Extend`, `Project`, and `Aggregate` nodes while respecting
//!   `Limit`/`Offset` barriers and never reordering a potentially erroring
//!   expression ahead of a guarding filter.

use crate::ast::{BinOp, Expr};
use crate::error::Span;
use crate::ir::{RelationNode, TypedColumn, TypedExpr, TypedPipeline, ValueType};
use std::collections::HashSet;

/// Optimize a typed IR pipeline without altering its output schema or query
/// semantics.
pub fn optimize(mut pipeline: TypedPipeline) -> TypedPipeline {
    pipeline.root = optimize_node(pipeline.root);
    pipeline
}

/// Optimize a [`RelationNode`] tree bottom-up.
pub fn optimize_node(node: RelationNode) -> RelationNode {
    match node {
        RelationNode::Scan { .. } => node,
        RelationNode::Filter {
            input,
            predicate,
            columns,
        } => {
            let optimized_input = optimize_node(*input);
            optimize_filter(optimized_input, predicate, columns)
        }
        RelationNode::Extend {
            input,
            name,
            expr,
            columns,
        } => RelationNode::Extend {
            input: Box::new(optimize_node(*input)),
            name,
            expr,
            columns,
        },
        RelationNode::Project {
            input,
            expressions,
            columns,
        } => RelationNode::Project {
            input: Box::new(optimize_node(*input)),
            expressions,
            columns,
        },
        RelationNode::Aggregate {
            input,
            aggregations,
            groups,
            columns,
        } => RelationNode::Aggregate {
            input: Box::new(optimize_node(*input)),
            aggregations,
            groups,
            columns,
        },
        RelationNode::Distinct {
            input,
            expressions,
            columns,
        } => RelationNode::Distinct {
            input: Box::new(optimize_node(*input)),
            expressions,
            columns,
        },
        RelationNode::Sort {
            input,
            keys,
            columns,
        } => RelationNode::Sort {
            input: Box::new(optimize_node(*input)),
            keys,
            columns,
        },
        RelationNode::Limit {
            input,
            count,
            columns,
        } => {
            let optimized_input = optimize_node(*input);
            match optimized_input {
                RelationNode::Limit {
                    input: inner_input,
                    count: inner_count,
                    ..
                } => RelationNode::Limit {
                    input: inner_input,
                    count: count.min(inner_count),
                    columns,
                },
                other => RelationNode::Limit {
                    input: Box::new(other),
                    count,
                    columns,
                },
            }
        }
        RelationNode::Offset {
            input,
            count,
            columns,
        } => RelationNode::Offset {
            input: Box::new(optimize_node(*input)),
            count,
            columns,
        },
        RelationNode::TimeSeries {
            input,
            interval,
            columns,
        } => RelationNode::TimeSeries {
            input: Box::new(optimize_node(*input)),
            interval,
            columns,
        },
    }
}

/// Optimize a `Filter` node whose `input` has already been optimized.
fn optimize_filter(
    input: RelationNode,
    predicate: TypedExpr,
    columns: Vec<TypedColumn>,
) -> RelationNode {
    match input {
        // Merge adjacent filters in O(1) when below a barrier, preserving
        // inner-then-outer evaluation and bind parameter order.
        RelationNode::Filter {
            input: inner_input,
            predicate: inner_predicate,
            ..
        } => {
            let merged = combine_and(inner_predicate, predicate);
            if matches!(
                inner_input.as_ref(),
                RelationNode::Scan { .. }
                    | RelationNode::Limit { .. }
                    | RelationNode::Offset { .. }
            ) {
                RelationNode::Filter {
                    input: inner_input,
                    predicate: merged,
                    columns,
                }
            } else {
                optimize_filter(*inner_input, merged, columns)
            }
        }

        // Barriers: Scan, Limit, Offset, and TimeSeries (whose only output
        // columns are the computed time bucket `timestamp` and aggregate `count`).
        RelationNode::Scan { .. }
        | RelationNode::Limit { .. }
        | RelationNode::Offset { .. }
        | RelationNode::TimeSeries { .. } => RelationNode::Filter {
            input: Box::new(input),
            predicate,
            columns,
        },

        // Sort does not change the row set or column values; all conjuncts can
        // safely push below Sort.
        RelationNode::Sort {
            input: sort_input,
            keys,
            columns: sort_columns,
        } => {
            let inner_cols = sort_input.columns().to_vec();
            let pushed_input = optimize_filter(*sort_input, predicate, inner_cols);
            RelationNode::Sort {
                input: Box::new(pushed_input),
                keys,
                columns: sort_columns,
            }
        }

        // Extend: push conjuncts that do not reference the extended/shadowed
        // column and only reference columns available in `extend_input`.
        RelationNode::Extend {
            input: extend_input,
            name,
            expr,
            columns: extend_columns,
        } => {
            let input_col_names: HashSet<&str> = extend_input
                .columns()
                .iter()
                .map(|c| c.name.as_str())
                .collect();
            let (pushed, kept) = partition_conjuncts(predicate, |conjunct| {
                let Some(refs) = collect_column_refs(&conjunct.expr) else {
                    return false;
                };
                !refs.contains(name.as_str())
                    && refs
                        .iter()
                        .all(|col| input_col_names.contains(col.as_str()))
            });
            let new_input = match pushed {
                Some(pushed_pred) => {
                    let inner_cols = extend_input.columns().to_vec();
                    optimize_filter(*extend_input, pushed_pred, inner_cols)
                }
                None => *extend_input,
            };
            let rebuilt = RelationNode::Extend {
                input: Box::new(new_input),
                name,
                expr,
                columns: extend_columns,
            };
            wrap_optional_filter(rebuilt, kept, columns)
        }

        // Project: push conjuncts that only reference unambiguous direct
        // pass-through columns.
        RelationNode::Project {
            input: proj_input,
            expressions,
            columns: proj_columns,
        } => {
            let passthrough =
                passthrough_columns(&expressions, &proj_columns, proj_input.columns());
            let (pushed, kept) = partition_conjuncts(predicate, |conjunct| {
                let Some(refs) = collect_column_refs(&conjunct.expr) else {
                    return false;
                };
                refs.iter().all(|col| passthrough.contains(col.as_str()))
            });
            let new_input = match pushed {
                Some(pushed_pred) => {
                    let inner_cols = proj_input.columns().to_vec();
                    optimize_filter(*proj_input, pushed_pred, inner_cols)
                }
                None => *proj_input,
            };
            let rebuilt = RelationNode::Project {
                input: Box::new(new_input),
                expressions,
                columns: proj_columns,
            };
            wrap_optional_filter(rebuilt, kept, columns)
        }

        // Distinct: row-level deterministic filtering commutes with DISTINCT
        // for unambiguous direct pass-through columns.
        RelationNode::Distinct {
            input: dist_input,
            expressions,
            columns: dist_columns,
        } => {
            let passthrough =
                passthrough_columns(&expressions, &dist_columns, dist_input.columns());
            let (pushed, kept) = partition_conjuncts(predicate, |conjunct| {
                let Some(refs) = collect_column_refs(&conjunct.expr) else {
                    return false;
                };
                refs.iter().all(|col| passthrough.contains(col.as_str()))
            });
            let new_input = match pushed {
                Some(pushed_pred) => {
                    let inner_cols = dist_input.columns().to_vec();
                    optimize_filter(*dist_input, pushed_pred, inner_cols)
                }
                None => *dist_input,
            };
            let rebuilt = RelationNode::Distinct {
                input: Box::new(new_input),
                expressions,
                columns: dist_columns,
            };
            wrap_optional_filter(rebuilt, kept, columns)
        }

        // Aggregate: push conjuncts only when `groups` is non-empty and every
        // referenced column is an unaliased raw-column group key.
        RelationNode::Aggregate {
            input: agg_input,
            aggregations,
            groups,
            columns: agg_columns,
        } => {
            if groups.is_empty() {
                // Ungrouped aggregation always emits 1 row even on an empty
                // input, so pushing a predicate below it would change 0 rows
                // into 1 row.
                return RelationNode::Filter {
                    input: Box::new(RelationNode::Aggregate {
                        input: agg_input,
                        aggregations,
                        groups,
                        columns: agg_columns,
                    }),
                    predicate,
                    columns,
                };
            }
            let group_keys = unaliased_group_keys(&groups, &agg_columns);
            let (pushed, kept) = partition_conjuncts(predicate, |conjunct| {
                let Some(refs) = collect_column_refs(&conjunct.expr) else {
                    return false;
                };
                !refs.is_empty() && refs.iter().all(|col| group_keys.contains(col.as_str()))
            });
            let new_input = match pushed {
                Some(pushed_pred) => {
                    let inner_cols = agg_input.columns().to_vec();
                    optimize_filter(*agg_input, pushed_pred, inner_cols)
                }
                None => *agg_input,
            };
            let rebuilt = RelationNode::Aggregate {
                input: Box::new(new_input),
                aggregations,
                groups,
                columns: agg_columns,
            };
            wrap_optional_filter(rebuilt, kept, columns)
        }
    }
}

fn wrap_optional_filter(
    input: RelationNode,
    predicate: Option<TypedExpr>,
    columns: Vec<TypedColumn>,
) -> RelationNode {
    match predicate {
        Some(pred) => RelationNode::Filter {
            input: Box::new(input),
            predicate: pred,
            columns,
        },
        None => input,
    }
}

/// Partition top-level `AND` conjuncts into `(pushed, kept)` while preserving
/// relative order and never reordering a potentially erroring expression ahead
/// of an earlier unpushed guarding conjunct.
fn partition_conjuncts<F>(
    predicate: TypedExpr,
    can_push: F,
) -> (Option<TypedExpr>, Option<TypedExpr>)
where
    F: Fn(&TypedExpr) -> bool,
{
    let mut conjuncts = Vec::new();
    split_and_conjuncts(predicate, &mut conjuncts);

    let mut pushed = Vec::new();
    let mut kept = Vec::new();
    let mut seen_unpushed = false;

    for conjunct in conjuncts {
        let unsafe_to_reorder = seen_unpushed && is_potentially_erroring(&conjunct.expr);
        if !unsafe_to_reorder && can_push(&conjunct) {
            pushed.push(conjunct);
        } else {
            seen_unpushed = true;
            kept.push(conjunct);
        }
    }

    (join_and_conjuncts(pushed), join_and_conjuncts(kept))
}

fn split_and_conjuncts(expr: TypedExpr, out: &mut Vec<TypedExpr>) {
    match expr.expr {
        Expr::BinaryOp {
            left,
            op: BinOp::And,
            right,
        } => {
            let left_typed = TypedExpr {
                expr: *left,
                field_type: ValueType::Bool,
                nullable: expr.nullable,
                symbol: None,
                span: expr.span,
            };
            let right_typed = TypedExpr {
                expr: *right,
                field_type: ValueType::Bool,
                nullable: expr.nullable,
                symbol: None,
                span: expr.span,
            };
            split_and_conjuncts(left_typed, out);
            split_and_conjuncts(right_typed, out);
        }
        other => {
            out.push(TypedExpr {
                expr: other,
                ..expr
            });
        }
    }
}

fn join_and_conjuncts(conjuncts: Vec<TypedExpr>) -> Option<TypedExpr> {
    conjuncts.into_iter().reduce(combine_and)
}

pub(crate) fn combine_and(left: TypedExpr, right: TypedExpr) -> TypedExpr {
    let span = Span::new(
        left.span.start.min(right.span.start),
        left.span.end.max(right.span.end),
    );
    TypedExpr {
        expr: Expr::BinaryOp {
            left: Box::new(left.expr),
            op: BinOp::And,
            right: Box::new(right.expr),
        },
        field_type: ValueType::Bool,
        nullable: left.nullable || right.nullable,
        symbol: None,
        span,
    }
}

/// Returns `Some(set)` of all column names referenced by `expr`, or `None` if
/// `expr` contains a wildcard (`*`) that cannot be safely reasoned about.
pub(crate) fn collect_column_refs(expr: &Expr) -> Option<HashSet<String>> {
    let mut refs = HashSet::new();
    if collect_column_refs_inner(expr, &mut refs) {
        Some(refs)
    } else {
        None
    }
}

fn collect_column_refs_inner(expr: &Expr, out: &mut HashSet<String>) -> bool {
    match expr {
        Expr::Column(name) => {
            if name == "*" {
                return false;
            }
            out.insert(name.clone());
            true
        }
        Expr::Wildcard => false,
        Expr::Literal(_) | Expr::Parameter(_) => true,
        Expr::Alias { expr, .. } | Expr::UnaryOp { expr, .. } => {
            collect_column_refs_inner(expr, out)
        }
        Expr::BinaryOp { left, right, .. } => {
            collect_column_refs_inner(left, out) && collect_column_refs_inner(right, out)
        }
        Expr::Function { args, .. } => args.iter().all(|a| collect_column_refs_inner(a, out)),
        Expr::InList { expr, values, .. } => {
            collect_column_refs_inner(expr, out)
                && values.iter().all(|v| collect_column_refs_inner(v, out))
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            collect_column_refs_inner(expr, out)
                && collect_column_refs_inner(low, out)
                && collect_column_refs_inner(high, out)
        }
    }
}

/// Returns `true` if evaluating `expr` could raise a runtime error (e.g.,
/// division/modulo by zero, invalid cast, math domain error, regex error).
fn is_potentially_erroring(expr: &Expr) -> bool {
    match expr {
        Expr::BinaryOp { left, op, right } => {
            matches!(
                op,
                BinOp::Div | BinOp::Mod | BinOp::Matches | BinOp::NotMatches
            ) || is_potentially_erroring(left)
                || is_potentially_erroring(right)
        }
        Expr::UnaryOp { expr, .. } | Expr::Alias { expr, .. } => is_potentially_erroring(expr),
        Expr::Function { name, args } => {
            let lower = name.to_ascii_lowercase();
            matches!(
                lower.as_str(),
                "to_int" | "to_float" | "log" | "sqrt" | "substring"
            ) || args.iter().any(is_potentially_erroring)
        }
        Expr::InList { expr, values, .. } => {
            is_potentially_erroring(expr) || values.iter().any(is_potentially_erroring)
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            is_potentially_erroring(expr)
                || is_potentially_erroring(low)
                || is_potentially_erroring(high)
        }
        Expr::Column(_) | Expr::Literal(_) | Expr::Parameter(_) | Expr::Wildcard => false,
    }
}

/// Compute the set of column names that pass through a `Project` or `Distinct`
/// stage unmodified and unambiguously.
pub(crate) fn passthrough_columns<'a>(
    expressions: &'a [TypedExpr],
    output_columns: &'a [TypedColumn],
    input_columns: &'a [TypedColumn],
) -> HashSet<&'a str> {
    let input_names: HashSet<&str> = input_columns.iter().map(|c| c.name.as_str()).collect();
    let mut passthrough = HashSet::new();
    let mut non_passthrough: HashSet<&str> = HashSet::new();

    let mut column_index = 0usize;
    for expr in expressions {
        if matches!(&expr.expr, Expr::Wildcard)
            || matches!(&expr.expr, Expr::Column(name) if name == "*")
        {
            for input_col in input_columns {
                passthrough.insert(input_col.name.as_str());
            }
            column_index = column_index.saturating_add(input_columns.len());
        } else {
            let out_name = output_columns.get(column_index).map(|c| c.name.as_str());
            if let Some(out_name) = out_name {
                let is_direct = match &expr.expr {
                    Expr::Column(name) => name == out_name && input_names.contains(name.as_str()),
                    Expr::Alias { name, expr: inner } => {
                        name == out_name
                            && matches!(inner.as_ref(), Expr::Column(src) if src == out_name)
                            && input_names.contains(out_name)
                    }
                    _ => false,
                };
                if is_direct {
                    passthrough.insert(out_name);
                } else {
                    non_passthrough.insert(out_name);
                }
            }
            column_index = column_index.saturating_add(1);
        }
    }

    // Remove any column that is also produced by a non-passthrough expression
    // or appears ambiguously with conflicting definitions.
    for name in non_passthrough {
        passthrough.remove(name);
    }
    passthrough
}

/// Compute the set of unaliased raw-column group keys of an `Aggregate` node.
pub(crate) fn unaliased_group_keys<'a>(
    groups: &'a [TypedExpr],
    output_columns: &'a [TypedColumn],
) -> HashSet<&'a str> {
    let mut keys = HashSet::new();
    for (idx, group) in groups.iter().enumerate() {
        if let Expr::Column(name) = &group.expr {
            if name != "*" && output_columns.get(idx).is_some_and(|col| col.name == *name) {
                keys.insert(name.as_str());
            }
        }
    }
    keys
}
