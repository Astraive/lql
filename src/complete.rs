use crate::compiler::Target;
use crate::error::{DiagnosticBundle, Span};
use crate::functions::FUNCTION_CATALOG;
use crate::limits::{CompileBudget, CompileLimits};
use crate::schema::Schema;
use crate::{CompileOptions, SchemaSource};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Classification of a completion suggestion.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompletionKind {
    Source,
    Field,
    Alias,
    Function,
    Aggregate,
    Keyword,
}

/// A single context-aware completion suggestion.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompletionItem {
    pub label: String,
    pub kind: CompletionKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub insert_text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub documentation: Option<String>,
}

/// Response returned by the context-aware completion engine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompletionResult {
    /// Clamped UTF-8 byte offset where completion was requested.
    pub position: usize,
    /// Identifier/token prefix immediately before `position`.
    pub prefix: String,
    /// Span in the input that the selected completion should replace.
    pub replace_span: Span,
    /// Deterministically sorted suggestions valid for the cursor context.
    pub items: Vec<CompletionItem>,
}

const STAGE_KEYWORDS: &[(&str, &str)] = &[
    ("distinct", "Deduplicate rows by expression list"),
    ("extend", "Add a computed alias column"),
    ("limit", "Limit the number of output rows"),
    ("offset", "Skip the first N rows"),
    ("project", "Select and rename output columns"),
    ("sort", "Order rows by one or more keys"),
    ("summarize", "Aggregate rows with optional grouping"),
    ("take", "Alias for limit"),
    ("timeseries", "Bucket events into time intervals"),
    ("top", "Return the top N rows ordered by key"),
    ("where", "Filter rows matching a predicate"),
];

const AGGREGATE_FUNCTIONS: &[(&str, &str)] = &[
    ("avg", "avg(expr)"),
    ("count", "count([expr])"),
    ("dcount", "dcount(expr)"),
    ("first", "first(expr)"),
    ("last", "last(expr)"),
    ("max", "max(expr)"),
    ("min", "min(expr)"),
    ("p50", "p50(expr)"),
    ("p95", "p95(expr)"),
    ("p99", "p99(expr)"),
    ("percentile", "percentile(expr, p)"),
    ("sum", "sum(expr)"),
];

const WHERE_OPERATOR_KEYWORDS: &[&str] = &[
    "and",
    "between",
    "contains",
    "endswith",
    "has",
    "in",
    "matches",
    "not",
    "or",
    "startswith",
];

const VALUE_KEYWORDS: &[&str] = &["false", "not", "null", "true"];

/// Compute context-aware completion suggestions at `position` (UTF-8 byte offset)
/// under [`CompileLimits::default()`].
///
/// Never panics on incomplete, invalid, or out-of-bounds queries/offsets. If the
/// input exceeds [`CompileLimits::default()`], returns an empty bounded
/// [`CompletionResult`] without performing unbounded scanning.
pub fn complete(input: &str, position: usize, target: Target, schema: &Schema) -> CompletionResult {
    complete_with_limits(input, position, target, schema, &CompileLimits::default()).unwrap_or_else(
        |_| {
            let clamped = Span::empty(position).clamp_to(input).start;
            CompletionResult {
                position: clamped,
                prefix: String::new(),
                replace_span: Span::empty(clamped),
                items: Vec::new(),
            }
        },
    )
}

/// Compute context-aware completion suggestions at `position` (UTF-8 byte offset)
/// under explicit [`CompileLimits`].
///
/// Enforces `max_query_bytes` before scanning and threads a single cooperative
/// [`CompileBudget`] through stage splitting, prior-stage analysis, and lexical
/// fallback.
pub fn complete_with_limits(
    input: &str,
    position: usize,
    target: Target,
    schema: &Schema,
    limits: &CompileLimits,
) -> Result<CompletionResult, DiagnosticBundle> {
    complete_with_limits_and_budget(input, position, target, schema, limits, limits.budget())
}

pub(crate) fn complete_with_limits_and_budget(
    input: &str,
    position: usize,
    target: Target,
    schema: &Schema,
    limits: &CompileLimits,
    mut budget: CompileBudget,
) -> Result<CompletionResult, DiagnosticBundle> {
    limits
        .check_query_bytes(input)
        .map_err(|error| crate::structured_error(input, error))?;
    budget.check().map_err(|error| error.bundle())?;

    let clamped = Span::empty(position).clamp_to(input).start;
    let before = &input[..clamped];

    let (prefix, prefix_start) = extract_prefix(before);
    let replace_span = Span::new(prefix_start, clamped);
    let before_prefix = &before[..prefix_start];

    let (stages, last_pipe_offset) = split_pipeline_stages(before_prefix, &mut budget)?;
    let (prior_stages, active_stage) = if stages.is_empty() {
        (&[][..], "")
    } else {
        (&stages[..stages.len() - 1], stages[stages.len() - 1])
    };
    let prior_source = last_pipe_offset.map(|offset| &before_prefix[..offset]);

    let visible = resolve_visible_columns(
        prior_source,
        prior_stages,
        target,
        schema,
        limits,
        &mut budget,
    )?;
    let context = classify_context(prior_stages.is_empty(), active_stage);

    let mut items = Vec::new();
    match context {
        CursorContext::StartOfQuery => {
            push_keyword(&mut items, "from", Some("Select a logical source"));
        }
        CursorContext::AfterFrom => {
            let mut sources: BTreeSet<String> = ["events", "traces", "incidents"]
                .into_iter()
                .map(String::from)
                .collect();
            if !schema.source.is_empty() {
                sources.insert(schema.source.clone());
            }
            for source in sources {
                items.push(CompletionItem {
                    label: source,
                    kind: CompletionKind::Source,
                    detail: Some("source".to_string()),
                    insert_text: None,
                    documentation: None,
                });
            }
        }
        CursorContext::StageStart => {
            for (kw, doc) in STAGE_KEYWORDS {
                push_keyword(&mut items, kw, Some(doc));
            }
        }
        CursorContext::Expression { include_value_kws } => {
            push_visible_columns(&mut items, &visible);
            push_scalar_functions(&mut items);
            if include_value_kws {
                for kw in VALUE_KEYWORDS {
                    push_keyword(&mut items, kw, None);
                }
            }
        }
        CursorContext::WhereOperator => {
            for kw in WHERE_OPERATOR_KEYWORDS {
                push_keyword(&mut items, kw, None);
            }
        }
        CursorContext::SummarizeAgg { allow_by } => {
            for (name, sig) in AGGREGATE_FUNCTIONS {
                items.push(CompletionItem {
                    label: (*name).to_string(),
                    kind: CompletionKind::Aggregate,
                    detail: Some((*sig).to_string()),
                    insert_text: Some(format!("{name}()")),
                    documentation: None,
                });
            }
            push_visible_columns(&mut items, &visible);
            push_scalar_functions(&mut items);
            if allow_by {
                push_keyword(&mut items, "by", Some("Group aggregations by expression"));
            }
        }
        CursorContext::SortOrder => {
            push_keyword(&mut items, "asc", Some("Sort ascending"));
            push_keyword(&mut items, "desc", Some("Sort descending"));
        }
        CursorContext::TopHeader => {
            push_keyword(&mut items, "asc", Some("Sort ascending"));
            push_keyword(&mut items, "desc", Some("Sort descending"));
            push_keyword(&mut items, "by", Some("Specify ordering expression"));
        }
        CursorContext::ExtendAliasName | CursorContext::LiteralOnly => {}
    }

    let prefix_lower = prefix.to_ascii_lowercase();
    if !prefix_lower.is_empty() {
        items.retain(|item| item.label.to_ascii_lowercase().starts_with(&prefix_lower));
    }

    items.sort_by(|a, b| (a.kind, &a.label).cmp(&(b.kind, &b.label)));
    items.dedup_by(|a, b| a.kind == b.kind && a.label == b.label);

    Ok(CompletionResult {
        position: clamped,
        prefix: prefix.to_string(),
        replace_span,
        items,
    })
}

#[derive(Debug, Clone)]
struct VisibleColumn {
    name: String,
    kind: CompletionKind,
    detail: Option<String>,
    documentation: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CursorContext {
    StartOfQuery,
    AfterFrom,
    StageStart,
    Expression { include_value_kws: bool },
    WhereOperator,
    SummarizeAgg { allow_by: bool },
    SortOrder,
    TopHeader,
    ExtendAliasName,
    LiteralOnly,
}

fn push_keyword(items: &mut Vec<CompletionItem>, kw: &str, doc: Option<&str>) {
    items.push(CompletionItem {
        label: kw.to_string(),
        kind: CompletionKind::Keyword,
        detail: Some("keyword".to_string()),
        insert_text: None,
        documentation: doc.map(String::from),
    });
}

fn push_visible_columns(items: &mut Vec<CompletionItem>, visible: &[VisibleColumn]) {
    for col in visible {
        items.push(CompletionItem {
            label: col.name.clone(),
            kind: col.kind,
            detail: col.detail.clone(),
            insert_text: None,
            documentation: col.documentation.clone(),
        });
    }
}

fn push_scalar_functions(items: &mut Vec<CompletionItem>) {
    for sig in FUNCTION_CATALOG {
        let meta = crate::functions::signature_metadata(sig);
        items.push(CompletionItem {
            label: meta.name.clone(),
            kind: CompletionKind::Function,
            detail: Some(format!("{} -> {}", meta.arity, meta.return_type)),
            insert_text: Some(format!("{}()", meta.name)),
            documentation: None,
        });
    }
}

/// Extract the identifier/dotted-field prefix immediately before the cursor.
fn extract_prefix(before: &str) -> (&str, usize) {
    let mut start = before.len();
    for (idx, ch) in before.char_indices().rev() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '.' {
            start = idx;
        } else {
            break;
        }
    }
    (&before[start..], start)
}

/// Split query text by pipeline `|` separators while ignoring strings, comments, and `||`.
///
/// Returns the split stage slices along with the byte offset of the last top-level `|`
/// separator (if any).
fn split_pipeline_stages<'a>(
    text: &'a str,
    budget: &mut CompileBudget,
) -> Result<(Vec<&'a str>, Option<usize>), DiagnosticBundle> {
    let bytes = text.as_bytes();
    let mut stages = Vec::new();
    let mut last_pipe = None;
    let mut start = 0usize;
    let mut i = 0usize;
    let mut quote: Option<u8> = None;
    let mut escaped = false;
    let mut in_comment = false;

    while i < bytes.len() {
        if (i & 63) == 0 {
            budget.check().map_err(|error| error.bundle())?;
        }
        let b = bytes[i];
        if in_comment {
            if b == b'\n' {
                in_comment = false;
            }
            i += 1;
            continue;
        }
        if let Some(q) = quote {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        match b {
            b'"' | b'\'' => {
                quote = Some(b);
                i += 1;
            }
            b'#' => {
                in_comment = true;
                i += 1;
            }
            b'|' => {
                if bytes.get(i + 1) == Some(&b'|') {
                    i += 2;
                } else {
                    stages.push(&text[start..i]);
                    last_pipe = Some(i);
                    i += 1;
                    start = i;
                }
            }
            _ => i += 1,
        }
    }
    stages.push(&text[start..]);
    Ok((stages, last_pipe))
}

fn is_resource_limit_error(bundle: &DiagnosticBundle) -> bool {
    bundle
        .diagnostics
        .iter()
        .any(|diag| matches!(diag.code.as_str(), "LQL005" | "LQL006" | "LQL124"))
}

/// Resolve the columns visible to the active stage by analyzing all completed
/// prior stages, falling back to lexical stage tracking when full analysis fails
/// with syntax or semantic errors. Resource limit and timeout errors are propagated.
fn resolve_visible_columns(
    prior_source: Option<&str>,
    prior_stages: &[&str],
    target: Target,
    schema: &Schema,
    limits: &CompileLimits,
    budget: &mut CompileBudget,
) -> Result<Vec<VisibleColumn>, DiagnosticBundle> {
    if let Some(prefix_query) = prior_source {
        if !prefix_query.trim().is_empty() {
            let options = CompileOptions {
                target,
                schema: SchemaSource::from(schema.clone()),
                policy: crate::QueryPolicy::default(),
                parameters: serde_json::Value::Null,
                scope: serde_json::Value::Null,
                language_version: crate::DEFAULT_LANGUAGE_VERSION.to_string(),
                offset: None,
            };
            let effective_limits = limits.with_policy(&options.policy);
            let parsed_result = crate::parse_with_node_spans_and_budget(
                prefix_query,
                &effective_limits,
                budget.clone(),
            )
            .map_err(|error| crate::structured_error(prefix_query, error))
            .and_then(|(parsed, mut next_budget)| {
                let typed = crate::check_parsed_with_options_and_budget(
                    parsed,
                    prefix_query,
                    &options,
                    &effective_limits,
                    &mut next_budget,
                )?;
                Ok((typed, next_budget))
            });
            match parsed_result {
                Ok((typed, next_budget)) => {
                    *budget = next_budget;
                    return Ok(typed
                        .output_schema
                        .into_iter()
                        .map(|col| {
                            let kind = if col.origin == "extend" {
                                CompletionKind::Alias
                            } else {
                                CompletionKind::Field
                            };
                            let doc = schema
                                .columns
                                .get(&col.name)
                                .map(|f| f.description.clone())
                                .filter(|d| !d.is_empty());
                            VisibleColumn {
                                name: col.name,
                                kind,
                                detail: Some(format!("{:?}", col.field_type).to_ascii_lowercase()),
                                documentation: doc,
                            }
                        })
                        .collect());
                }
                Err(bundle) if is_resource_limit_error(&bundle) => {
                    return Err(bundle);
                }
                Err(_) => {
                    // Syntax or semantic error in incomplete prior stages: fall back to
                    // bounded lexical stage tracking while still honoring the budget.
                    budget.check().map_err(|error| error.bundle())?;
                }
            }
        }
    }

    // Lexical fallback: start with schema columns and apply stage transformations.
    let mut columns: BTreeMap<String, VisibleColumn> = schema
        .columns
        .values()
        .map(|f| {
            (
                f.name.clone(),
                VisibleColumn {
                    name: f.name.clone(),
                    kind: CompletionKind::Field,
                    detail: Some(format!("{:?}", f.field_type).to_ascii_lowercase()),
                    documentation: (!f.description.is_empty()).then(|| f.description.clone()),
                },
            )
        })
        .collect();

    for stage in prior_stages {
        budget.check().map_err(|error| error.bundle())?;
        apply_lexical_stage(stage, &mut columns);
    }

    Ok(columns.into_values().collect())
}

fn apply_lexical_stage(stage: &str, columns: &mut BTreeMap<String, VisibleColumn>) {
    let trimmed = stage.trim();
    if trimmed.is_empty() {
        return;
    }
    let mut parts = trimmed.splitn(2, char::is_whitespace);
    let head = parts.next().unwrap_or("").to_ascii_lowercase();
    let rest = parts.next().unwrap_or("").trim();

    match head.as_str() {
        "extend" => {
            if let Some((alias, _)) = rest.split_once('=') {
                let alias = alias.trim();
                if is_ident(alias) {
                    columns.insert(
                        alias.to_string(),
                        VisibleColumn {
                            name: alias.to_string(),
                            kind: CompletionKind::Alias,
                            detail: Some("alias".to_string()),
                            documentation: None,
                        },
                    );
                }
            }
        }
        "project" | "select" | "distinct" => {
            let items: Vec<&str> = split_top_level_commas(rest);
            if items.iter().any(|item| item.trim() == "*") {
                for item in &items {
                    if let Some((alias, _)) = item.split_once('=') {
                        let alias = alias.trim();
                        if is_ident(alias) {
                            columns.insert(
                                alias.to_string(),
                                VisibleColumn {
                                    name: alias.to_string(),
                                    kind: CompletionKind::Alias,
                                    detail: Some("alias".to_string()),
                                    documentation: None,
                                },
                            );
                        }
                    }
                }
                return;
            }
            let mut next = BTreeMap::new();
            for item in items {
                let item = item.trim();
                if item.is_empty() {
                    continue;
                }
                if let Some((alias, _)) = item.split_once('=') {
                    let alias = alias.trim();
                    if is_ident(alias) {
                        next.insert(
                            alias.to_string(),
                            VisibleColumn {
                                name: alias.to_string(),
                                kind: CompletionKind::Alias,
                                detail: Some("alias".to_string()),
                                documentation: None,
                            },
                        );
                    }
                } else if let Some(existing) = columns.get(item) {
                    next.insert(item.to_string(), existing.clone());
                } else if is_ident(item) {
                    next.insert(
                        item.to_string(),
                        VisibleColumn {
                            name: item.to_string(),
                            kind: CompletionKind::Field,
                            detail: None,
                            documentation: None,
                        },
                    );
                }
            }
            if !next.is_empty() {
                *columns = next;
            }
        }
        "summarize" => {
            let mut next = BTreeMap::new();
            let lower = rest.to_ascii_lowercase();
            let (agg_part, by_part) = if let Some(idx) = find_keyword_boundary(&lower, "by") {
                (&rest[..idx], Some(rest[idx + 2..].trim()))
            } else {
                (rest, None)
            };
            if let Some(by) = by_part {
                for item in split_top_level_commas(by) {
                    let item = item.trim();
                    if let Some(existing) = columns.get(item) {
                        next.insert(item.to_string(), existing.clone());
                    } else if is_ident(item) {
                        next.insert(
                            item.to_string(),
                            VisibleColumn {
                                name: item.to_string(),
                                kind: CompletionKind::Field,
                                detail: None,
                                documentation: None,
                            },
                        );
                    }
                }
            }
            for item in split_top_level_commas(agg_part) {
                let item = item.trim();
                if let Some(name) = extract_agg_output_name(item) {
                    next.insert(
                        name.clone(),
                        VisibleColumn {
                            name,
                            kind: CompletionKind::Alias,
                            detail: Some("aggregate".to_string()),
                            documentation: None,
                        },
                    );
                }
            }
            if !next.is_empty() {
                *columns = next;
            }
        }
        "timeseries" | "time_series" => {
            let mut next = BTreeMap::new();
            next.insert(
                "timestamp".to_string(),
                VisibleColumn {
                    name: "timestamp".to_string(),
                    kind: CompletionKind::Field,
                    detail: Some("timestamp".to_string()),
                    documentation: None,
                },
            );
            next.insert(
                "count".to_string(),
                VisibleColumn {
                    name: "count".to_string(),
                    kind: CompletionKind::Field,
                    detail: Some("int".to_string()),
                    documentation: None,
                },
            );
            *columns = next;
        }
        _ => {}
    }
}

fn extract_agg_output_name(item: &str) -> Option<String> {
    if let Some((alias, _)) = item.split_once('=') {
        let alias = alias.trim();
        if is_ident(alias) {
            return Some(alias.to_string());
        }
    }
    let lower = item.to_ascii_lowercase();
    if let Some(idx) = find_keyword_boundary(&lower, "as") {
        let alias = item[idx + 2..].trim();
        if is_ident(alias) {
            return Some(alias.to_string());
        }
    }
    let func_name = item.split('(').next()?.trim().to_ascii_lowercase();
    if !func_name.is_empty() && is_ident(&func_name) {
        return Some(func_name);
    }
    None
}

fn classify_context(is_first_stage: bool, active_stage: &str) -> CursorContext {
    let trimmed = active_stage.trim();
    if trimmed.is_empty() {
        return if is_first_stage {
            CursorContext::StartOfQuery
        } else {
            CursorContext::StageStart
        };
    }

    let mut parts = trimmed.splitn(2, char::is_whitespace);
    let head = parts.next().unwrap_or("").to_ascii_lowercase();
    let rest = parts.next().unwrap_or("").trim();

    if is_first_stage {
        if head == "from" {
            return if rest.is_empty() {
                CursorContext::AfterFrom
            } else {
                CursorContext::LiteralOnly
            };
        }
        return CursorContext::StartOfQuery;
    }

    match head.as_str() {
        "where" => classify_where_context(rest),
        "project" | "select" | "distinct" => CursorContext::Expression {
            include_value_kws: false,
        },
        "extend" => {
            if rest.contains('=') {
                CursorContext::Expression {
                    include_value_kws: true,
                }
            } else {
                CursorContext::ExtendAliasName
            }
        }
        "summarize" => {
            let lower = rest.to_ascii_lowercase();
            if find_keyword_boundary(&lower, "by").is_some()
                || lower == "by"
                || lower.ends_with(" by")
                || open_paren_depth(rest) > 0
            {
                CursorContext::Expression {
                    include_value_kws: false,
                }
            } else {
                CursorContext::SummarizeAgg {
                    allow_by: !rest.is_empty() && !rest.ends_with(','),
                }
            }
        }
        "sort" | "order" => {
            if rest.is_empty() || rest.ends_with(',') {
                CursorContext::Expression {
                    include_value_kws: false,
                }
            } else {
                let last = rest
                    .split_whitespace()
                    .last()
                    .unwrap_or("")
                    .to_ascii_lowercase();
                if matches!(last.as_str(), "asc" | "desc" | "ascending" | "descending") {
                    CursorContext::LiteralOnly
                } else {
                    CursorContext::SortOrder
                }
            }
        }
        "top" => {
            let lower = rest.to_ascii_lowercase();
            if find_keyword_boundary(&lower, "by").is_some()
                || lower == "by"
                || lower.ends_with(" by")
            {
                CursorContext::Expression {
                    include_value_kws: false,
                }
            } else if rest.is_empty() {
                CursorContext::LiteralOnly
            } else {
                CursorContext::TopHeader
            }
        }
        "limit" | "take" | "offset" | "skip" | "timeseries" | "time_series" => {
            CursorContext::LiteralOnly
        }
        _ => CursorContext::StageStart,
    }
}

fn classify_where_context(rest: &str) -> CursorContext {
    let trimmed = rest.trim_end();
    if trimmed.is_empty() {
        return CursorContext::Expression {
            include_value_kws: true,
        };
    }
    if trimmed.ends_with('(')
        || trimmed.ends_with(',')
        || trimmed.ends_with('=')
        || trimmed.ends_with('!')
        || trimmed.ends_with('>')
        || trimmed.ends_with('<')
        || trimmed.ends_with('+')
        || trimmed.ends_with('-')
        || trimmed.ends_with('*')
        || trimmed.ends_with('/')
        || trimmed.ends_with('%')
        || trimmed.ends_with('~')
    {
        return CursorContext::Expression {
            include_value_kws: true,
        };
    }
    let last_word = trimmed
        .split_whitespace()
        .last()
        .unwrap_or("")
        .to_ascii_lowercase();
    if matches!(
        last_word.as_str(),
        "and"
            | "or"
            | "not"
            | "in"
            | "between"
            | "contains"
            | "has"
            | "startswith"
            | "endswith"
            | "matches"
    ) {
        return CursorContext::Expression {
            include_value_kws: true,
        };
    }
    CursorContext::WhereOperator
}

fn open_paren_depth(text: &str) -> usize {
    let mut depth = 0usize;
    let mut quote: Option<char> = None;
    for ch in text.chars() {
        if let Some(q) = quote {
            if ch == q {
                quote = None;
            }
            continue;
        }
        match ch {
            '"' | '\'' => quote = Some(ch),
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    depth
}

fn split_top_level_commas(text: &str) -> Vec<&str> {
    let mut result = Vec::new();
    let mut start = 0usize;
    let mut depth = 0usize;
    let mut quote: Option<char> = None;
    for (idx, ch) in text.char_indices() {
        if let Some(q) = quote {
            if ch == q {
                quote = None;
            }
            continue;
        }
        match ch {
            '"' | '\'' => quote = Some(ch),
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                result.push(&text[start..idx]);
                start = idx + 1;
            }
            _ => {}
        }
    }
    result.push(&text[start..]);
    result
}

fn find_keyword_boundary(lower: &str, kw: &str) -> Option<usize> {
    let kw_bytes = kw.as_bytes();
    if kw_bytes.is_empty() {
        return None;
    }
    let bytes = lower.as_bytes();
    let kw_len = kw_bytes.len();
    let mut i = 0usize;
    let mut depth = 0usize;
    while i + kw_len <= bytes.len() {
        match bytes[i] {
            b'(' => depth += 1,
            b')' => depth = depth.saturating_sub(1),
            _ => {}
        }
        if depth == 0
            && &bytes[i..i + kw_len] == kw_bytes
            && lower.is_char_boundary(i)
            && lower.is_char_boundary(i + kw_len)
        {
            let left_ok = i == 0 || !bytes[i - 1].is_ascii_alphanumeric() && bytes[i - 1] != b'_';
            let right_ok = i + kw_len == bytes.len()
                || !bytes[i + kw_len].is_ascii_alphanumeric() && bytes[i + kw_len] != b'_';
            if left_ok && right_ok {
                return Some(i);
            }
        }
        i += 1;
    }
    None
}

fn is_ident(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn labels(res: &CompletionResult) -> Vec<&str> {
        res.items.iter().map(|i| i.label.as_str()).collect()
    }

    #[test]
    fn suggests_from_and_sources() {
        let schema = Schema::default_for(Target::DuckDB);
        let start = complete("", 0, Target::DuckDB, &schema);
        assert_eq!(labels(&start), vec!["from"]);

        let after_from = complete("from ", 5, Target::DuckDB, &schema);
        assert!(labels(&after_from).contains(&"events"));
        assert!(labels(&after_from).contains(&"traces"));
        assert!(labels(&after_from).contains(&"incidents"));
    }

    #[test]
    fn suggests_stage_keywords_after_pipe() {
        let schema = Schema::default_for(Target::DuckDB);
        let query = "from events | wh";
        let res = complete(query, query.len(), Target::DuckDB, &schema);
        assert_eq!(labels(&res), vec!["where"]);
        assert_eq!(res.prefix, "wh");
        assert_eq!(res.replace_span, Span::new(14, 16));
    }

    #[test]
    fn suggests_extend_aliases_and_respects_project_scope() {
        let schema = Schema::default_for(Target::DuckDB);
        let q1 = "from events | extend latency_s = duration_ms / 1000.0 | where lat";
        let res1 = complete(q1, q1.len(), Target::DuckDB, &schema);
        assert!(res1
            .items
            .iter()
            .any(|i| i.label == "latency_s" && i.kind == CompletionKind::Alias));

        let q2 = "from events | project service | where ";
        let res2 = complete(q2, q2.len(), Target::DuckDB, &schema);
        let field_labels: Vec<&str> = res2
            .items
            .iter()
            .filter(|i| i.kind == CompletionKind::Field)
            .map(|i| i.label.as_str())
            .collect();
        assert_eq!(field_labels, vec!["service"]);
        assert!(res2
            .items
            .iter()
            .any(|i| i.label == "tolower" && i.kind == CompletionKind::Function));
    }

    #[test]
    fn falls_back_lexically_on_invalid_queries_and_never_panics() {
        let schema = Schema::default_for(Target::DuckDB);
        // Earlier stage has broken syntax, but extend alias is still discovered lexically.
        let broken = "from events | where ??? | extend custom_score = 1 | project cust";
        let res = complete(broken, broken.len(), Target::DuckDB, &schema);
        assert!(res
            .items
            .iter()
            .any(|i| i.label == "custom_score" && i.kind == CompletionKind::Alias));

        // Out-of-bounds and mid-UTF-8-char cursor offsets never panic.
        let utf8_query = "from events | where message = \"héllo\" | ";
        let _ = complete(utf8_query, 9999, Target::DuckDB, &schema);
        let _ = complete(utf8_query, 33, Target::DuckDB, &schema);
    }

    #[test]
    fn find_keyword_boundary_handles_multibyte_utf8_and_empty_keyword() {
        assert_eq!(find_keyword_boundary("count() by service", ""), None);
        assert_eq!(find_keyword_boundary("héllo 中 🔥", "by"), None);

        let adjacent_by = "éby中";
        assert_eq!(find_keyword_boundary(adjacent_by, "by"), Some("é".len()));

        let adjacent_as = "🔥asé";
        assert_eq!(find_keyword_boundary(adjacent_as, "as"), Some("🔥".len()));

        let nested = "count(\"🔥\") by service";
        assert_eq!(
            find_keyword_boundary(nested, "by"),
            nested.find(" by ").map(|idx| idx + 1)
        );
    }

    #[test]
    fn complete_never_panics_on_multibyte_utf8_across_stages_and_offsets() {
        let schema = Schema::default_for(Target::DuckDB);
        let queries = [
            "from events | where message = \"é中🔥\" | summarize count() by ser",
            "from events | summarize count(\"é中🔥\") as total_é by service | project tot",
            "from events | where ??? | summarize count(\"é中🔥\") as total_cnt by service | where tot",
            "from events | summarize éby中 | where ser",
            "from events | summarize 🔥asé | where ser",
            "from events | top 10 \"é中🔥\" by dur",
            "from events | top 5 éby🔥 | project ser",
        ];

        for query in queries {
            for pos in 0..=query.len() {
                let res = complete(query, pos, Target::DuckDB, &schema);
                assert!(
                    query.is_char_boundary(res.position),
                    "position {} not on char boundary for {query:?}",
                    res.position
                );
                assert!(
                    query.is_char_boundary(res.replace_span.start)
                        && query.is_char_boundary(res.replace_span.end),
                    "replace_span {:?} not on char boundary for {query:?}",
                    res.replace_span
                );
            }
            let _ = complete(query, query.len() + 10, Target::DuckDB, &schema);
        }

        // Verify lexical fallback still extracts ASCII aggregate alias after multi-byte text.
        let alias_query =
            "from events | where ??? | summarize count(\"é中🔥\") as total_cnt by service | where tot";
        let res = complete(alias_query, alias_query.len(), Target::DuckDB, &schema);
        assert!(res
            .items
            .iter()
            .any(|i| i.label == "total_cnt" && i.kind == CompletionKind::Alias));
    }

    #[test]
    fn results_are_deterministically_sorted() {
        let schema = Schema::default_for(Target::DuckDB);
        let q = "from events | where ";
        let r1 = complete(q, q.len(), Target::DuckDB, &schema);
        let r2 = complete(q, q.len(), Target::DuckDB, &schema);
        assert_eq!(r1, r2);
        let mut sorted = r1.items.clone();
        sorted.sort_by(|a, b| (a.kind, &a.label).cmp(&(b.kind, &b.label)));
        assert_eq!(r1.items, sorted);
    }

    #[test]
    fn complete_with_limits_rejects_oversized_input() {
        let schema = Schema::default_for(Target::DuckDB);
        let limits = CompileLimits {
            max_query_bytes: 16,
            ..CompileLimits::default()
        };
        let q = "from events | where level = \"error\" | project ser";
        let err = complete_with_limits(q, q.len(), Target::DuckDB, &schema, &limits)
            .expect_err("oversized query must be rejected");
        assert_eq!(err.diagnostics[0].code, "LQL005");
    }

    #[test]
    fn complete_with_limits_propagates_token_and_timeout_limits() {
        let schema = Schema::default_for(Target::DuckDB);
        let q = "from events | where level = \"error\" and status_code = 500 | project ser";

        let token_limits = CompileLimits {
            max_tokens: 4,
            ..CompileLimits::default()
        };
        let err = complete_with_limits(q, q.len(), Target::DuckDB, &schema, &token_limits)
            .expect_err("token limit exceeded must propagate instead of lexical fallback");
        assert_eq!(err.diagnostics[0].code, "LQL006");

        let timeout_budget = CompileBudget::with_step_budget(5, 2);
        let err = complete_with_limits_and_budget(
            q,
            q.len(),
            Target::DuckDB,
            &schema,
            &CompileLimits::default(),
            timeout_budget,
        )
        .expect_err("timeout budget exhaustion must return LQL124");
        assert_eq!(err.diagnostics[0].code, "LQL124");
    }

    #[test]
    fn complete_enforces_default_limits_safely_for_compat_api() {
        let schema = Schema::default_for(Target::DuckDB);
        let oversized = format!(
            "from events | where message = \"{}\"",
            "a".repeat(crate::limits::DEFAULT_MAX_QUERY_BYTES + 64)
        );
        let res = complete(&oversized, oversized.len(), Target::DuckDB, &schema);
        assert!(res.items.is_empty());
        assert_eq!(res.position, oversized.len());
        assert_eq!(res.replace_span, Span::empty(oversized.len()));
    }
}
