//! Loza Query Language (LQL)
//!
//! Public compilation follows one explicit sequence:
//! `parse` -> `analyze` -> `optimize` -> `compiler::render`.

pub mod ast;
pub mod catalog;
pub mod compiler;
pub mod complete;
pub mod error;
pub mod escape;
pub mod explain;
pub mod format;
pub mod functions;
pub mod ir;
pub mod lexer;
pub mod limits;
pub mod manifest;
pub mod optimize;
pub mod parser;
pub mod protocol;
pub mod schema;
pub mod validate;

use crate::ast::Literal;
use std::collections::HashSet;

pub use ast::{
    AggExpr, Expr, NullsOrder, Order, ParsedPipeline, Pipeline, Source, SpannedParsedPipeline,
    Statement,
};
pub use catalog::{
    language_catalog, language_catalog_json, AritySpec, FunctionCatalogEntry, LanguageCatalog,
    ReturnTypeSpec, CONTRACT_VERSION,
};
pub use compiler::{BoundValue, CompiledQuery, Target};
pub use complete::{CompletionItem, CompletionKind, CompletionResult};
pub use error::{
    Diagnostic, DiagnosticBundle, DiagnosticCode, DiagnosticCodeVersion, LineIndex, LqlError,
    Severity, Span, WireDiagnostic,
};
pub use explain::{CapabilityDecision, ExplainPlan, ExplainStage, RedactedParameter};
pub use format::FormatResult;
pub use functions::FunctionMetadata;
pub use ir::{
    analyze, AnalysisOptions, QueryPolicy, RelationNode, TypedColumn, TypedExpr, TypedPipeline,
    ValueType,
};
pub use limits::{CompileBudget, CompileLimits};
pub use optimize::optimize;
pub use schema::Schema;

/// Default maximum expression nesting depth (see [`parser::DEFAULT_MAX_DEPTH`]).
pub use parser::DEFAULT_MAX_DEPTH;
/// Default maximum pipeline stage count (see [`parser::DEFAULT_MAX_STAGES`]).
pub use parser::DEFAULT_MAX_STAGES;

/// Parse LQL input into an AST pipeline using the default expression nesting
/// budget of [`DEFAULT_MAX_DEPTH`].
pub fn parse(input: &str) -> Result<Pipeline, LqlError> {
    parse_with_max_depth(input, DEFAULT_MAX_DEPTH)
}

/// Parse LQL input into an AST pipeline with an explicit expression nesting
/// budget. Exceeding `max_depth` returns [`LqlError::RecursionLimitExceeded`]
/// instead of overflowing the stack.
pub fn parse_with_max_depth(input: &str, max_depth: usize) -> Result<Pipeline, LqlError> {
    let limits = CompileLimits {
        max_expression_depth: max_depth,
        ..CompileLimits::default()
    };
    parse_with_limits(input, &limits)
}

/// Parse LQL input into an AST pipeline using explicit [`CompileLimits`].
pub fn parse_with_limits(input: &str, limits: &CompileLimits) -> Result<Pipeline, LqlError> {
    let mut lexer = lexer::Lexer::with_limits(input, *limits);
    let tokens = lexer.tokenize_spanned()?;
    let budget = lexer.into_budget();
    parser::Parser::from_spanned_tokens_with_budget(tokens, limits.max_expression_depth, budget)
        .with_source_len(input.len())
        .parse()
}

/// Parse LQL input and retain token and statement byte ranges.
pub fn parse_spanned(input: &str) -> Result<ParsedPipeline, LqlError> {
    parse_spanned_with_max_depth(input, DEFAULT_MAX_DEPTH)
}

/// Parse with retained token and statement ranges and an explicit depth budget.
pub fn parse_spanned_with_max_depth(
    input: &str,
    max_depth: usize,
) -> Result<ParsedPipeline, LqlError> {
    parse_with_node_spans_and_max_depth(input, max_depth).map(|parsed| ParsedPipeline {
        pipeline: parsed.pipeline,
        token_spans: parsed.token_spans,
        statement_spans: parsed.statement_spans,
    })
}

/// Parse input and retain structural semantic node spans.
pub fn parse_with_node_spans(input: &str) -> Result<ast::SpannedParsedPipeline, LqlError> {
    parse_with_node_spans_and_max_depth(input, DEFAULT_MAX_DEPTH)
}

/// Structural-span counterpart with an explicit expression nesting budget.
pub fn parse_with_node_spans_and_max_depth(
    input: &str,
    max_depth: usize,
) -> Result<ast::SpannedParsedPipeline, LqlError> {
    let limits = CompileLimits {
        max_expression_depth: max_depth,
        ..CompileLimits::default()
    };
    parse_with_node_spans_and_limits(input, &limits)
}

/// Parse input and retain structural semantic node spans under explicit [`CompileLimits`].
pub fn parse_with_node_spans_and_limits(
    input: &str,
    limits: &CompileLimits,
) -> Result<ast::SpannedParsedPipeline, LqlError> {
    let (parsed, _) = parse_with_node_spans_and_budget(input, limits, limits.budget())?;
    Ok(parsed)
}

pub(crate) fn parse_with_node_spans_and_budget(
    input: &str,
    limits: &CompileLimits,
    budget: CompileBudget,
) -> Result<(ast::SpannedParsedPipeline, CompileBudget), LqlError> {
    let mut lexer = lexer::Lexer::with_limits_and_budget(input, *limits, budget);
    let tokens = lexer.tokenize_spanned()?;
    let budget = lexer.into_budget();
    let mut parser = parser::Parser::from_spanned_tokens_with_budget(
        tokens,
        limits.max_expression_depth,
        budget,
    )
    .with_source_len(input.len());
    let parsed = parser.parse_spanned()?;
    Ok((parsed, parser.into_budget()))
}

fn parse_recovering_with_max_depth(
    input: &str,
    max_depth: usize,
) -> (ast::SpannedParsedPipeline, DiagnosticBundle) {
    let limits = CompileLimits {
        max_expression_depth: max_depth,
        ..CompileLimits::default()
    };
    let (parsed, bundle, _) =
        parse_recovering_with_limits_and_budget(input, &limits, limits.budget());
    (parsed, bundle)
}

fn parse_recovering_with_limits_and_budget(
    input: &str,
    limits: &CompileLimits,
    budget: CompileBudget,
) -> (ast::SpannedParsedPipeline, DiagnosticBundle, CompileBudget) {
    let mut lexer = lexer::Lexer::with_limits_and_budget(input, *limits, budget);
    let lexed = lexer.tokenize_recovering();
    let budget = lexer.into_budget();
    let lex_had_errors = !lexed.diagnostics.is_empty();
    let lex_tokens_empty = lexed.tokens.is_empty();
    let lex_hit_resource_limit = lexed.diagnostics.iter().any(|d| {
        matches!(
            d.code,
            DiagnosticCode::InputTooLarge
                | DiagnosticCode::TokenLimitExceeded
                | DiagnosticCode::CompileTimeout
        )
    });
    let mut parser = parser::Parser::from_spanned_tokens_with_budget(
        lexed.tokens,
        limits.max_expression_depth,
        budget,
    )
    .with_source_len(input.len());
    let parsed = if lex_hit_resource_limit || (lex_tokens_empty && lex_had_errors) {
        parser::RecoveringParseResult {
            parsed: ast::SpannedParsedPipeline {
                pipeline: Pipeline {
                    statements: Vec::new(),
                },
                token_spans: Vec::new(),
                statement_spans: Vec::new(),
                node_spans: ast::NodeSpans::default(),
            },
            diagnostics: Vec::new(),
        }
    } else {
        parser.parse_recovering()
    };
    let mut diagnostics = lexed.diagnostics;
    diagnostics.extend(parsed.diagnostics);
    let bundle = DiagnosticBundle::new(diagnostics).with_locations(input);
    (parsed.parsed, bundle, parser.into_budget())
}

/// Parse and return structured diagnostics with source-relative byte spans,
/// using the default expression nesting budget.
pub fn parse_diagnostics(input: &str) -> Result<Pipeline, DiagnosticBundle> {
    parse_diagnostics_with_max_depth(input, DEFAULT_MAX_DEPTH)
}

/// Parse into structured diagnostics with an explicit expression nesting budget.
pub fn parse_diagnostics_with_max_depth(
    input: &str,
    max_depth: usize,
) -> Result<Pipeline, DiagnosticBundle> {
    let (parsed, bundle) = parse_recovering_with_max_depth(input, max_depth);
    if bundle.has_errors() {
        Err(bundle)
    } else {
        Ok(parsed.pipeline)
    }
}

/// Analyze an AST against explicit schema, target and policy options.
pub fn analyze_pipeline(
    pipeline: &Pipeline,
    options: &AnalysisOptions,
) -> Result<TypedPipeline, DiagnosticBundle> {
    ir::analyze(pipeline, options)
}

/// Default LQL language version used by [`CompileOptions`].
pub const DEFAULT_LANGUAGE_VERSION: &str = "0.1";

/// Schema source accepted by [`CompileOptions`].
#[derive(Debug, Clone, Default)]
pub enum SchemaSource {
    /// Use the canonical default schema for the configured target.
    #[default]
    Default,
    /// Use a pre-resolved [`Schema`] instance.
    Resolved(Box<Schema>),
    /// Resolve a schema for the query's `from` source from a JSON schema document.
    Document(serde_json::Value),
}

impl From<Schema> for SchemaSource {
    fn from(schema: Schema) -> Self {
        Self::Resolved(Box::new(schema))
    }
}

impl serde::Serialize for SchemaSource {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Default | Self::Resolved(_) => serializer.serialize_none(),
            Self::Document(value) => value.serialize(serializer),
        }
    }
}

impl<'de> serde::Deserialize<'de> for SchemaSource {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = serde_json::Value::deserialize(deserializer)?;
        if value.is_null() {
            Ok(Self::Default)
        } else {
            Ok(Self::Document(value))
        }
    }
}

/// Canonical compilation and validation options shared across Rust, CLI,
/// JSON-RPC, and WASM interfaces.
#[derive(Debug, Clone)]
pub struct CompileOptions {
    pub target: Target,
    pub schema: SchemaSource,
    pub policy: QueryPolicy,
    pub parameters: serde_json::Value,
    pub scope: serde_json::Value,
    pub language_version: String,
    pub offset: Option<usize>,
}

impl Default for CompileOptions {
    fn default() -> Self {
        Self::new(Target::DuckDB)
    }
}

impl CompileOptions {
    pub fn new(target: Target) -> Self {
        Self {
            target,
            schema: SchemaSource::Default,
            policy: QueryPolicy::default(),
            parameters: serde_json::Value::Null,
            scope: serde_json::Value::Null,
            language_version: DEFAULT_LANGUAGE_VERSION.to_string(),
            offset: None,
        }
    }

    pub fn duckdb() -> Self {
        Self::new(Target::DuckDB)
    }

    pub fn clickhouse() -> Self {
        Self::new(Target::ClickHouse)
    }

    pub fn postgres() -> Self {
        Self::new(Target::PostgreSQL)
    }

    /// Parse [`CompileOptions`] from a JSON/JS object representation.
    pub fn from_value(value: &serde_json::Value) -> Result<Self, DiagnosticBundle> {
        if value.is_null() {
            return Ok(Self::default());
        }
        #[derive(Debug, Default, serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct RawCompileOptions {
            #[serde(default)]
            target: Option<String>,
            #[serde(default)]
            schema: serde_json::Value,
            #[serde(default)]
            policy: serde_json::Value,
            #[serde(default)]
            parameters: serde_json::Value,
            #[serde(default)]
            scope: serde_json::Value,
            #[serde(default)]
            language_version: Option<String>,
            #[serde(default)]
            offset: Option<usize>,
        }
        let raw: RawCompileOptions = serde_json::from_value(value.clone()).map_err(|error| {
            DiagnosticBundle::one(Diagnostic::error(
                DiagnosticCode::CompileError,
                format!("invalid compile options: {error}"),
                None,
            ))
        })?;
        let target = match raw.target.as_deref() {
            Some(name) => Target::parse(name).map_err(|error| {
                DiagnosticBundle::one(Diagnostic::error(DiagnosticCode::CompileError, error, None))
            })?,
            None => Target::DuckDB,
        };
        let policy = QueryPolicy::from_value(&raw.policy).map_err(|error| {
            DiagnosticBundle::one(Diagnostic::error(DiagnosticCode::CompileError, error, None))
        })?;
        let schema = if raw.schema.is_null() {
            SchemaSource::Default
        } else {
            SchemaSource::Document(raw.schema)
        };
        let language_version = raw
            .language_version
            .filter(|version| !version.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_LANGUAGE_VERSION.to_string());
        Ok(Self {
            target,
            schema,
            policy,
            parameters: raw.parameters,
            scope: raw.scope,
            language_version,
            offset: raw.offset,
        })
    }
}

/// Structured validation result returned by check adapters (e.g. WASM `check`).
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct CheckResult {
    pub ok: bool,
    pub valid: bool,
    pub target: Target,
    pub output_schema: Vec<TypedColumn>,
    pub language_version: String,
}

impl CheckResult {
    pub fn from_typed(typed: &TypedPipeline) -> Self {
        Self {
            ok: true,
            valid: true,
            target: typed.target,
            output_schema: typed.output_schema.clone(),
            language_version: typed.language_version.clone(),
        }
    }
}

fn resolve_schema<'a>(
    pipeline: &Pipeline,
    node_spans: &ast::NodeSpans,
    schema_source: &'a SchemaSource,
    target: Target,
) -> Result<std::borrow::Cow<'a, Schema>, DiagnosticBundle> {
    match schema_source {
        SchemaSource::Default => Ok(std::borrow::Cow::Borrowed(Schema::default_ref(target))),
        SchemaSource::Resolved(schema) => Ok(std::borrow::Cow::Borrowed(schema.as_ref())),
        SchemaSource::Document(document) if document.is_null() => {
            Ok(std::borrow::Cow::Borrowed(Schema::default_ref(target)))
        }
        SchemaSource::Document(document) => {
            let first_statement_span = node_spans
                .statements
                .first()
                .map_or_else(|| Span::empty(0), |statement| statement.span);
            let Some(Statement::From(source)) = pipeline.statements.first() else {
                return Err(DiagnosticBundle::one(Diagnostic::error(
                    DiagnosticCode::MissingSource,
                    "query must start with a source",
                    Some(first_statement_span),
                )));
            };
            let source_name = match source {
                Source::Events => "events",
                Source::Traces => "traces",
                Source::Incidents => "incidents",
                Source::Table(name) => name.as_str(),
            };
            let source_span = node_spans
                .statements
                .first()
                .and_then(|statement| statement.source)
                .unwrap_or(first_statement_span);
            Schema::from_document(document, source_name)
                .map(std::borrow::Cow::Owned)
                .map_err(|error| {
                    DiagnosticBundle::one(Diagnostic::error(
                        DiagnosticCode::DisallowedSource,
                        error,
                        Some(source_span),
                    ))
                })
        }
    }
}

/// Parse, resolve schema, bind parameters, apply scope filtering, and analyze
/// an LQL query using the canonical [`CompileOptions`] pipeline.
pub fn check_with_options(
    input: &str,
    options: &CompileOptions,
) -> Result<TypedPipeline, DiagnosticBundle> {
    check_with_options_and_limits(input, options, &CompileLimits::default())
}

/// Parse, resolve schema, bind parameters, apply scope filtering, and analyze
/// an LQL query using [`CompileOptions`] under explicit [`CompileLimits`].
pub fn check_with_options_and_limits(
    input: &str,
    options: &CompileOptions,
    limits: &CompileLimits,
) -> Result<TypedPipeline, DiagnosticBundle> {
    let effective_limits = limits.with_policy(&options.policy);
    let (parsed, mut parse_bundle, mut budget) = parse_recovering_with_limits_and_budget(
        input,
        &effective_limits,
        effective_limits.budget(),
    );
    if parse_bundle.has_errors() {
        let hit_resource_limit = parse_bundle.diagnostics.iter().any(|d| {
            matches!(
                d.code,
                DiagnosticCode::InputTooLarge
                    | DiagnosticCode::TokenLimitExceeded
                    | DiagnosticCode::CompileTimeout
            )
        });
        if !hit_resource_limit
            && matches!(parsed.pipeline.statements.first(), Some(Statement::From(_)))
        {
            if let Ok(schema) = resolve_schema(
                &parsed.pipeline,
                &parsed.node_spans,
                &options.schema,
                options.target,
            ) {
                if let Err(analysis_bundle) = ir::analyze_with_node_spans_and_schema(
                    &parsed.pipeline,
                    schema.as_ref(),
                    options.target,
                    &options.policy,
                    &options.language_version,
                    options.offset,
                    input,
                    &parsed.token_spans,
                    &parsed.node_spans,
                    None,
                    &mut budget,
                ) {
                    parse_bundle.diagnostics.extend(analysis_bundle.diagnostics);
                    parse_bundle.populate_locations(input);
                }
            }
        }
        return Err(parse_bundle);
    }
    check_parsed_with_options_and_budget(parsed, input, options, &effective_limits, &mut budget)
}

pub(crate) fn check_parsed_with_options_and_budget(
    parsed: ast::SpannedParsedPipeline,
    input: &str,
    options: &CompileOptions,
    limits: &CompileLimits,
    budget: &mut CompileBudget,
) -> Result<TypedPipeline, DiagnosticBundle> {
    let mut pipeline = parsed.pipeline;
    let mut node_spans = parsed.node_spans;
    let schema = resolve_schema(&pipeline, &node_spans, &options.schema, options.target)
        .map_err(|bundle| bundle.with_locations(input))?;
    let synthetic_statement_index = prepare_pipeline(
        &mut pipeline,
        &options.parameters,
        &options.scope,
        &options.policy,
        limits,
        budget,
        input,
        &parsed.token_spans,
    )
    .map_err(|bundle| bundle.with_locations(input))?;
    if let Some(index) = synthetic_statement_index {
        node_spans
            .statements
            .insert(index, ast::StatementNodeSpans::default());
    }
    ir::analyze_with_node_spans_and_schema(
        &pipeline,
        schema.as_ref(),
        options.target,
        &options.policy,
        &options.language_version,
        options.offset,
        input,
        &parsed.token_spans,
        &node_spans,
        synthetic_statement_index,
        budget,
    )
}

/// Parse, resolve schema, bind parameters, apply scope filtering, analyze,
/// optimize, and render a parameterized query plan using [`CompileOptions`].
pub fn compile_with_options(
    input: &str,
    options: &CompileOptions,
) -> Result<CompiledQuery, DiagnosticBundle> {
    compile_with_options_and_limits(input, options, &CompileLimits::default())
}

/// Parse, resolve schema, bind parameters, apply scope filtering, analyze,
/// optimize, and render a parameterized query plan using [`CompileOptions`]
/// under explicit [`CompileLimits`].
pub fn compile_with_options_and_limits(
    input: &str,
    options: &CompileOptions,
    limits: &CompileLimits,
) -> Result<CompiledQuery, DiagnosticBundle> {
    let effective_limits = limits.with_policy(&options.policy);
    compile_with_options_and_budget(input, options, &effective_limits, effective_limits.budget())
}

pub(crate) fn compile_with_options_and_budget(
    input: &str,
    options: &CompileOptions,
    limits: &CompileLimits,
    budget: CompileBudget,
) -> Result<CompiledQuery, DiagnosticBundle> {
    let effective_limits = limits.with_policy(&options.policy);
    let (parsed, mut parse_bundle, mut budget) =
        parse_recovering_with_limits_and_budget(input, &effective_limits, budget);
    if parse_bundle.has_errors() {
        let hit_resource_limit = parse_bundle.diagnostics.iter().any(|d| {
            matches!(
                d.code,
                DiagnosticCode::InputTooLarge
                    | DiagnosticCode::TokenLimitExceeded
                    | DiagnosticCode::CompileTimeout
            )
        });
        if !hit_resource_limit
            && matches!(parsed.pipeline.statements.first(), Some(Statement::From(_)))
        {
            if let Ok(schema) = resolve_schema(
                &parsed.pipeline,
                &parsed.node_spans,
                &options.schema,
                options.target,
            ) {
                if let Err(analysis_bundle) = ir::analyze_with_node_spans_and_schema(
                    &parsed.pipeline,
                    schema.as_ref(),
                    options.target,
                    &options.policy,
                    &options.language_version,
                    options.offset,
                    input,
                    &parsed.token_spans,
                    &parsed.node_spans,
                    None,
                    &mut budget,
                ) {
                    parse_bundle.diagnostics.extend(analysis_bundle.diagnostics);
                    parse_bundle.populate_locations(input);
                }
            }
        }
        return Err(parse_bundle);
    }
    let typed = check_parsed_with_options_and_budget(
        parsed,
        input,
        options,
        &effective_limits,
        &mut budget,
    )?;
    let optimized = optimize::optimize_with_budget(&typed, &mut budget)?;
    compiler::render_with_budget(&optimized, options.target, &mut budget)
        .map_err(|bundle| bundle.with_locations(input))
}

/// Parse and analyze source using structurally retained semantic spans.
pub fn analyze_source(
    input: &str,
    options: &AnalysisOptions,
) -> Result<TypedPipeline, DiagnosticBundle> {
    analyze_source_with_limits(input, options, &CompileLimits::default())
}

/// Parse and analyze source under explicit [`CompileLimits`].
pub fn analyze_source_with_limits(
    input: &str,
    options: &AnalysisOptions,
    limits: &CompileLimits,
) -> Result<TypedPipeline, DiagnosticBundle> {
    check_with_options_and_limits(
        input,
        &CompileOptions {
            target: options.target,
            schema: SchemaSource::from(options.schema.clone()),
            policy: options.policy.clone(),
            parameters: serde_json::Value::Null,
            scope: serde_json::Value::Null,
            language_version: options.language_version.clone(),
            offset: options.offset,
        },
        limits,
    )
}

/// Parse, analyze and render a parameterized query plan.
pub fn render_query(input: &str, target: Target) -> Result<CompiledQuery, DiagnosticBundle> {
    render_query_with_limits(input, target, &CompileLimits::default())
}

/// Parse, analyze and render a parameterized query plan under explicit [`CompileLimits`].
pub fn render_query_with_limits(
    input: &str,
    target: Target,
    limits: &CompileLimits,
) -> Result<CompiledQuery, DiagnosticBundle> {
    compile_with_options_and_limits(input, &CompileOptions::new(target), limits)
}

/// Parse, bind named `$name` parameters, and render with trusted scope.
pub fn render_query_with_parameters(
    input: &str,
    target: Target,
    parameters: &serde_json::Value,
) -> Result<CompiledQuery, DiagnosticBundle> {
    render_query_with_context(input, target, parameters, &serde_json::Value::Null)
}

pub fn render_query_with_context(
    input: &str,
    target: Target,
    parameters: &serde_json::Value,
    scope: &serde_json::Value,
) -> Result<CompiledQuery, DiagnosticBundle> {
    compile_with_options(
        input,
        &CompileOptions {
            target,
            schema: SchemaSource::Default,
            policy: QueryPolicy::default(),
            parameters: parameters.clone(),
            scope: scope.clone(),
            language_version: DEFAULT_LANGUAGE_VERSION.to_string(),
            offset: None,
        },
    )
}

/// Controls whether IR optimization passes run before SQL rendering.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OptimizationLevel {
    /// Skip IR optimization passes and render the analyzed pipeline directly.
    Disabled,
    /// Run the default IR optimization passes before rendering.
    #[default]
    Default,
}

/// Parse, bind parameters, apply scope, and analyze against policy without rendering SQL.
pub fn check_query_with_options(
    input: &str,
    target: Target,
    parameters: &serde_json::Value,
    scope: &serde_json::Value,
    schema: Schema,
    policy: QueryPolicy,
) -> Result<TypedPipeline, DiagnosticBundle> {
    check_with_options(
        input,
        &CompileOptions {
            target,
            schema: SchemaSource::from(schema),
            policy,
            parameters: parameters.clone(),
            scope: scope.clone(),
            language_version: DEFAULT_LANGUAGE_VERSION.to_string(),
            offset: None,
        },
    )
}

pub fn render_query_with_options(
    input: &str,
    target: Target,
    parameters: &serde_json::Value,
    scope: &serde_json::Value,
    schema: Schema,
    policy: QueryPolicy,
) -> Result<CompiledQuery, DiagnosticBundle> {
    render_query_with_options_and_limits(
        input,
        target,
        parameters,
        scope,
        schema,
        policy,
        &CompileLimits::default(),
    )
}

pub fn render_query_with_options_and_limits(
    input: &str,
    target: Target,
    parameters: &serde_json::Value,
    scope: &serde_json::Value,
    schema: Schema,
    policy: QueryPolicy,
    limits: &CompileLimits,
) -> Result<CompiledQuery, DiagnosticBundle> {
    render_query_with_compile_options_and_limits(
        input,
        target,
        parameters,
        scope,
        schema,
        policy,
        OptimizationLevel::Default,
        limits,
    )
}

pub fn render_query_with_offset(
    input: &str,
    target: Target,
    parameters: &serde_json::Value,
    scope: &serde_json::Value,
    schema: Schema,
    policy: QueryPolicy,
    offset: Option<usize>,
) -> Result<CompiledQuery, DiagnosticBundle> {
    compile_with_options(
        input,
        &CompileOptions {
            target,
            schema: SchemaSource::from(schema),
            policy,
            parameters: parameters.clone(),
            scope: scope.clone(),
            language_version: DEFAULT_LANGUAGE_VERSION.to_string(),
            offset,
        },
    )
}

/// Parse, bind parameters, apply trusted scope, analyze, optionally optimize,
/// and render a parameterized query plan.
pub fn render_query_with_compile_options(
    input: &str,
    target: Target,
    parameters: &serde_json::Value,
    scope: &serde_json::Value,
    schema: Schema,
    policy: QueryPolicy,
    optimization: OptimizationLevel,
) -> Result<CompiledQuery, DiagnosticBundle> {
    render_query_with_compile_options_and_limits(
        input,
        target,
        parameters,
        scope,
        schema,
        policy,
        optimization,
        &CompileLimits::default(),
    )
}

#[allow(clippy::too_many_arguments)]
pub fn render_query_with_compile_options_and_limits(
    input: &str,
    target: Target,
    parameters: &serde_json::Value,
    scope: &serde_json::Value,
    schema: Schema,
    policy: QueryPolicy,
    optimization: OptimizationLevel,
    limits: &CompileLimits,
) -> Result<CompiledQuery, DiagnosticBundle> {
    let options = CompileOptions {
        target,
        schema: SchemaSource::from(schema),
        policy,
        parameters: parameters.clone(),
        scope: scope.clone(),
        language_version: DEFAULT_LANGUAGE_VERSION.to_string(),
        offset: None,
    };
    let effective_limits = limits.with_policy(&options.policy);
    let (parsed, mut budget) =
        parse_with_node_spans_and_budget(input, &effective_limits, effective_limits.budget())
            .map_err(|error| structured_error(input, error))?;
    let typed = check_parsed_with_options_and_budget(
        parsed,
        input,
        &options,
        &effective_limits,
        &mut budget,
    )?;
    let rendered = match optimization {
        OptimizationLevel::Disabled => compiler::render_with_budget(&typed, target, &mut budget),
        OptimizationLevel::Default => {
            let optimized = optimize::optimize_with_budget(&typed, &mut budget)?;
            compiler::render_with_budget(&optimized, target, &mut budget)
        }
    };
    rendered.map_err(|bundle| bundle.with_locations(input))
}

pub(crate) fn check_provided_parameter_keys(
    parameters: &serde_json::Value,
    policy: &QueryPolicy,
    limits: &CompileLimits,
) -> Result<(), DiagnosticBundle> {
    let provided_keys = parameters
        .as_object()
        .map(|values| values.len())
        .unwrap_or(0);
    if let Some(max_parameters) = policy.max_parameters {
        if provided_keys > max_parameters {
            return Err(DiagnosticBundle::one(Diagnostic::error(
                DiagnosticCode::ParameterLimitExceeded,
                "parameter count exceeds policy limit",
                Some(Span::empty(0)),
            )));
        }
    }
    if provided_keys > limits.max_parameter_references {
        return Err(DiagnosticBundle::one(Diagnostic::error(
            DiagnosticCode::ParameterLimitExceeded,
            format!(
                "parameter count exceeds compile limit of {}",
                limits.max_parameter_references
            ),
            Some(Span::empty(0)),
        )));
    }
    Ok(())
}

pub(crate) fn check_parameter_reference_count(
    total_references: usize,
    limits: &CompileLimits,
) -> Result<(), DiagnosticBundle> {
    if total_references > limits.max_parameter_references {
        return Err(DiagnosticBundle::one(Diagnostic::error(
            DiagnosticCode::ParameterLimitExceeded,
            format!(
                "parameter reference count ({total_references}) exceeds compile limit of {}",
                limits.max_parameter_references
            ),
            Some(Span::empty(0)),
        )));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn prepare_pipeline(
    pipeline: &mut Pipeline,
    parameters: &serde_json::Value,
    scope: &serde_json::Value,
    policy: &QueryPolicy,
    limits: &CompileLimits,
    budget: &mut CompileBudget,
    input: &str,
    token_spans: &[Span],
) -> Result<Option<usize>, DiagnosticBundle> {
    check_provided_parameter_keys(parameters, policy, limits)?;
    bind_pipeline(pipeline, parameters, limits, budget, input, token_spans)?;
    apply_scope_filter(pipeline, scope)
}

/// Apply trusted scope predicates at the source stage of the pipeline.
///
/// The filter is inserted immediately after the `from` source, before any
/// `where`, `summarize`, `project`, `sort` or other transformation. This
/// guarantees the predicates always run against the raw source columns
/// (`collector` and `environment`), which:
/// - keeps scoping effective for every pipeline shape, and
/// - avoids analysis failures when those columns are removed or renamed by a
///   later projection or aggregation.
///
/// Appending the filter after aggregation/projection (the previous behavior)
/// could either fail closed or silently apply tenant scope to the wrong
/// relation.
fn apply_scope_filter(
    pipeline: &mut Pipeline,
    scope: &serde_json::Value,
) -> Result<Option<usize>, DiagnosticBundle> {
    let Some(scope) = scope.as_object() else {
        return Ok(None);
    };
    let mut predicates = Vec::new();
    for (field, key) in [("collector", "collector"), ("environment", "environment")] {
        if let Some(value) = scope.get(key).and_then(serde_json::Value::as_str) {
            if field == "environment" && value.trim().is_empty() {
                continue;
            }
            predicates.push(Expr::BinaryOp {
                left: Box::new(Expr::Column(field.to_string())),
                op: ast::BinOp::Eq,
                right: Box::new(Expr::Literal(Literal::String(value.to_string()))),
            });
        }
    }
    if let Some(predicate) = predicates.into_iter().reduce(|left, right| Expr::BinaryOp {
        left: Box::new(left),
        op: ast::BinOp::And,
        right: Box::new(right),
    }) {
        // The scope predicate references base-table columns (`collector`,
        // `environment`). Transforms such as Project/Summarize/Timeseries
        // replace the column set, so a trailing `Where` would either fail
        // type checking with "unknown field 'collector'" or filter after
        // aggregation. Insert it immediately after `From` so it filters at
        // scan time, before any transform runs.
        let insert_at = pipeline
            .statements
            .iter()
            .position(|statement| matches!(statement, Statement::From(_)))
            .map(|index| index + 1)
            .unwrap_or(pipeline.statements.len());
        pipeline
            .statements
            .insert(insert_at, Statement::Where(predicate));
        return Ok(Some(insert_at));
    }
    Ok(None)
}

struct ParameterSpanCursor<'a> {
    source: &'a str,
    token_spans: &'a [Span],
    next: usize,
}

impl<'a> ParameterSpanCursor<'a> {
    fn new(source: &'a str, token_spans: &'a [Span]) -> Self {
        Self {
            source,
            token_spans,
            next: 0,
        }
    }

    fn next_parameter(&mut self, name: &str) -> Span {
        let needle = format!("${name}");
        while let Some(span) = self.token_spans.get(self.next).copied() {
            self.next += 1;
            if self.source.get(span.start..span.end) == Some(needle.as_str()) {
                return span;
            }
        }
        Span::empty(0)
    }
}

fn bind_pipeline(
    pipeline: &mut Pipeline,
    parameters: &serde_json::Value,
    limits: &CompileLimits,
    budget: &mut CompileBudget,
    input: &str,
    token_spans: &[Span],
) -> Result<(), DiagnosticBundle> {
    let mut span_cursor = ParameterSpanCursor::new(input, token_spans);
    let mut used = HashSet::new();
    let mut total_references = 0usize;
    for statement in &pipeline.statements {
        collect_statement_parameters(statement, &mut used, &mut total_references, budget)?;
    }
    check_parameter_reference_count(total_references, limits)?;
    if let Some(values) = parameters.as_object() {
        if let Some(unknown) = values.keys().find(|name| !used.contains(*name)) {
            let unknown_parameter = format!("${unknown}");
            let span = token_spans
                .iter()
                .copied()
                .find(|span| input.get(span.start..span.end) == Some(unknown_parameter.as_str()))
                .unwrap_or_else(|| Span::empty(0));
            return Err(DiagnosticBundle::one(Diagnostic::error(
                DiagnosticCode::UnknownParameter,
                format!("unknown parameter '${unknown}'"),
                Some(span),
            )));
        }
    }
    for statement in &mut pipeline.statements {
        match statement {
            Statement::Where(expr) => bind_expr(expr, parameters, &mut span_cursor, budget)?,
            Statement::Summarize { aggregations, by } => {
                for aggregation in aggregations {
                    if let Some(expr) = &mut aggregation.arg {
                        bind_expr(expr, parameters, &mut span_cursor, budget)?;
                    }
                }
                for expr in by {
                    bind_expr(expr, parameters, &mut span_cursor, budget)?;
                }
            }
            Statement::Sort { field, .. } => {
                bind_expr(field, parameters, &mut span_cursor, budget)?
            }
            Statement::SortBy { keys } => {
                for (field, _, _) in keys {
                    bind_expr(field, parameters, &mut span_cursor, budget)?;
                }
            }
            Statement::Distinct(exprs) | Statement::Project(exprs) => {
                for expr in exprs {
                    bind_expr(expr, parameters, &mut span_cursor, budget)?;
                }
            }
            Statement::Extend { expr, .. } => {
                bind_expr(expr, parameters, &mut span_cursor, budget)?
            }
            Statement::Top { by, .. } => {
                for expr in by {
                    bind_expr(expr, parameters, &mut span_cursor, budget)?;
                }
            }
            Statement::From(_)
            | Statement::Limit(_)
            | Statement::Offset(_)
            | Statement::Timeseries { .. } => {}
        }
    }
    Ok(())
}

pub(crate) fn collect_statement_parameters(
    statement: &Statement,
    used: &mut HashSet<String>,
    total_references: &mut usize,
    budget: &mut CompileBudget,
) -> Result<(), DiagnosticBundle> {
    match statement {
        Statement::Where(expr) | Statement::Sort { field: expr, .. } => {
            collect_expr_parameters(expr, used, total_references, budget)?;
        }
        Statement::SortBy { keys } => {
            for (expr, _, _) in keys {
                collect_expr_parameters(expr, used, total_references, budget)?;
            }
        }
        Statement::Summarize { aggregations, by } => {
            for aggregation in aggregations {
                if let Some(expr) = &aggregation.arg {
                    collect_expr_parameters(expr, used, total_references, budget)?;
                }
            }
            for expr in by {
                collect_expr_parameters(expr, used, total_references, budget)?;
            }
        }
        Statement::Distinct(exprs) | Statement::Project(exprs) => {
            for expr in exprs {
                collect_expr_parameters(expr, used, total_references, budget)?;
            }
        }
        Statement::Extend { expr, .. } => {
            collect_expr_parameters(expr, used, total_references, budget)?;
        }
        Statement::Top { by, .. } => {
            for expr in by {
                collect_expr_parameters(expr, used, total_references, budget)?;
            }
        }
        Statement::From(_)
        | Statement::Limit(_)
        | Statement::Offset(_)
        | Statement::Timeseries { .. } => {}
    }
    Ok(())
}

fn collect_expr_parameters(
    root: &Expr,
    used: &mut HashSet<String>,
    total_references: &mut usize,
    budget: &mut CompileBudget,
) -> Result<(), DiagnosticBundle> {
    let mut stack = vec![root];
    while let Some(expr) = stack.pop() {
        budget.check().map_err(|error| error.bundle())?;
        match expr {
            Expr::Alias { expr, .. } | Expr::UnaryOp { expr, .. } => {
                stack.push(expr);
            }
            Expr::Parameter(name) => {
                *total_references = total_references.saturating_add(1);
                used.insert(name.clone());
            }
            Expr::BinaryOp { left, right, .. } => {
                stack.push(right);
                stack.push(left);
            }
            Expr::Function { args, .. } => {
                for arg in args.iter().rev() {
                    stack.push(arg);
                }
            }
            Expr::InList { expr, values, .. } => {
                for value in values.iter().rev() {
                    stack.push(value);
                }
                stack.push(expr);
            }
            Expr::Between {
                expr, low, high, ..
            } => {
                stack.push(high);
                stack.push(low);
                stack.push(expr);
            }
            Expr::Column(_) | Expr::Literal(_) | Expr::Wildcard => {}
        }
    }
    Ok(())
}

fn bind_expr(
    root: &mut Expr,
    parameters: &serde_json::Value,
    spans: &mut ParameterSpanCursor<'_>,
    budget: &mut CompileBudget,
) -> Result<(), DiagnosticBundle> {
    let mut stack = vec![root];
    while let Some(expr) = stack.pop() {
        budget.check().map_err(|error| error.bundle())?;
        match expr {
            Expr::Alias { expr, .. } | Expr::UnaryOp { expr, .. } => {
                stack.push(expr.as_mut());
            }
            Expr::Parameter(name) => {
                let span = spans.next_parameter(name);
                let Some(value) = parameters.get(name.as_str()) else {
                    return Err(DiagnosticBundle::one(Diagnostic::error(
                        DiagnosticCode::MissingParameter,
                        format!("missing parameter '${name}'"),
                        Some(span),
                    )));
                };
                *expr = parameter_literal(name, value, span)?;
            }
            Expr::BinaryOp { left, right, .. } => {
                stack.push(right.as_mut());
                stack.push(left.as_mut());
            }
            Expr::Function { args, .. } => {
                for arg in args.iter_mut().rev() {
                    stack.push(arg);
                }
            }
            Expr::InList {
                expr: value,
                values,
                ..
            } => {
                for arg in values.iter_mut().rev() {
                    stack.push(arg);
                }
                stack.push(value.as_mut());
            }
            Expr::Between {
                expr: value,
                low,
                high,
                ..
            } => {
                stack.push(high.as_mut());
                stack.push(low.as_mut());
                stack.push(value.as_mut());
            }
            Expr::Column(_) | Expr::Literal(_) | Expr::Wildcard => {}
        }
    }
    Ok(())
}

fn parameter_literal(
    name: &str,
    value: &serde_json::Value,
    span: Span,
) -> Result<Expr, DiagnosticBundle> {
    let typed = value
        .get("type")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    let raw = value.get("value").unwrap_or(&serde_json::Value::Null);
    let literal = match typed {
        "string" => raw.as_str().map(|v| Literal::String(v.to_string())),
        "timestamp" => raw.as_str().map(|v| Literal::Timestamp(v.to_string())),
        "int" => raw.as_i64().map(Literal::Integer),
        "float" => raw.as_f64().map(Literal::Float),
        "bool" => raw.as_bool().map(Literal::Bool),
        "null" => Some(Literal::Null),
        "duration" => raw.as_u64().map(|v| {
            Literal::Duration(ast::Duration {
                value: v,
                unit: ast::DurationUnit::Milliseconds,
            })
        }),
        "dynamic" => Some(Literal::Dynamic(raw.clone())),
        _ => None,
    };
    literal.map(Expr::Literal).ok_or_else(|| {
        DiagnosticBundle::one(Diagnostic::error(
            DiagnosticCode::InvalidParameterValue,
            format!("parameter '${name}' has an invalid or incompatible value"),
            Some(span),
        ))
    })
}

fn bundle_to_lql_error(bundle: DiagnosticBundle) -> LqlError {
    LqlError::Compile {
        message: bundle.to_string(),
        span: bundle
            .diagnostics
            .first()
            .and_then(|diagnostic| diagnostic.primary_span),
    }
}

/// Compile with an explicit policy, scope and parameters, then inline bind
/// values into a SQL string.
///
/// This is the policy-aware counterpart of the compatibility `compile_to_*`
/// wrappers. It shares the full [`compile_with_options`] pipeline
/// (parameter binding, scope filtering, and policy-aware analysis) before
/// inlining parameter values into the returned SQL text.
///
/// # Security
/// Because this helper inlines values directly into the SQL string, it is
/// intended for **trusted tooling and static queries only**. For untrusted
/// input, use [`compile_with_options`] or [`render_query_with_options`] with
/// an explicit [`QueryPolicy`] and scope, and pass the returned bind
/// parameters to your database driver instead of inlining them.
pub fn compile_with_policy(
    input: &str,
    target: Target,
    parameters: &serde_json::Value,
    scope: &serde_json::Value,
    schema: Schema,
    policy: QueryPolicy,
) -> Result<String, LqlError> {
    let plan = render_query_with_options(input, target, parameters, scope, schema, policy)
        .map_err(bundle_to_lql_error)?;
    Ok(compiler::inline_parameters(&plan))
}

/// Compile a query through the same analyze + policy + parameter-binding path
/// used by [`compile_with_options`], then inline the bind values for the legacy
/// string-returning API. This is the single path behind the legacy compile
/// wrappers, so none can bypass policy or use a different schema.
fn compile_compat(input: &str, target: Target) -> Result<String, LqlError> {
    let plan =
        compile_with_options(input, &CompileOptions::new(target)).map_err(bundle_to_lql_error)?;
    Ok(compiler::inline_parameters(&plan))
}

/// Compile a query using the legacy compatibility SQL-only wrapper for DuckDB.
///
/// Uses [`QueryPolicy::default()`], which is permissive.
///
/// # Security
/// This wrapper inlines values directly into the SQL string. It escapes string
/// literals for the target dialect, but it is intended for **trusted tooling
/// and static queries only**. For untrusted input, use
/// [`render_query_with_options`] (or [`render_query`] /
/// [`render_query_with_parameters`]) and pass the returned bind parameters to
/// your driver instead of inlining them.
pub fn compile_to_duckdb(input: &str) -> Result<String, LqlError> {
    compile_compat(input, Target::DuckDB)
}

/// Compile a query using the legacy compatibility SQL-only wrapper for ClickHouse.
///
/// Uses [`QueryPolicy::default()`], which is permissive.
///
/// # Security
/// This wrapper inlines values directly into the SQL string. It escapes string
/// literals for the target dialect (including ClickHouse backslash escaping),
/// but it is intended for **trusted tooling and static queries only**. For
/// untrusted input, use [`render_query_with_options`] (or [`render_query`] /
/// [`render_query_with_parameters`]) and pass the returned bind parameters to
/// your driver instead of inlining them.
pub fn compile_to_clickhouse(input: &str) -> Result<String, LqlError> {
    compile_compat(input, Target::ClickHouse)
}

/// Compile a query using the legacy compatibility SQL-only wrapper for PostgreSQL.
///
/// Uses [`QueryPolicy::default()`], which is permissive.
///
/// # Security
/// This wrapper inlines values directly into the SQL string. It escapes string
/// literals for the target dialect, but it is intended for **trusted tooling
/// and static queries only**. For untrusted input, use
/// [`render_query_with_options`] (or [`render_query`] /
/// [`render_query_with_parameters`]) and pass the returned bind parameters to
/// your driver instead of inlining them.
pub fn compile_to_postgres(input: &str) -> Result<String, LqlError> {
    compile_compat(input, Target::PostgreSQL)
}

/// Validate a query with explicit parameters, scope, schema and policy.
/// This runs [`check_with_options`] and retains every diagnostic from the full
/// analysis pipeline.
pub fn validate_query_with_options(
    input: &str,
    target: Target,
    parameters: &serde_json::Value,
    scope: &serde_json::Value,
    schema: Schema,
    policy: QueryPolicy,
) -> Result<(), DiagnosticBundle> {
    check_with_options(
        input,
        &CompileOptions {
            target,
            schema: SchemaSource::from(schema),
            policy,
            parameters: parameters.clone(),
            scope: scope.clone(),
            language_version: DEFAULT_LANGUAGE_VERSION.to_string(),
            offset: None,
        },
    )
    .map(|_| ())
}

/// Validate a query against the canonical DuckDB defaults, retaining all
/// diagnostics.
pub fn validate_query_diagnostics(input: &str) -> Result<(), DiagnosticBundle> {
    check_with_options(input, &CompileOptions::duckdb()).map(|_| ())
}

/// Validate a LQL query against the canonical default event schema.
pub fn validate_query(input: &str) -> Result<(), LqlError> {
    validate_query_diagnostics(input).map_err(bundle_to_lql_error)
}

/// Compatibility SQL-only compile entry point using [`QueryPolicy::default()`].
///
/// # Security
/// This helper inlines values directly into the SQL string and is intended for
/// **trusted tooling and static queries only**. For untrusted input, use
/// [`render_query_with_options`] with an explicit [`QueryPolicy`] and scope,
/// and bind the returned parameters through your database driver instead.
pub fn compile(input: &str, target: Target) -> Result<String, LqlError> {
    compile_compat(input, target)
}

/// Format a valid LQL query into canonical text and report whether it changed.
pub fn format(input: &str) -> Result<FormatResult, DiagnosticBundle> {
    format::format_query(input)
}

/// Return deterministically sorted, context-aware completion suggestions at
/// `position` (UTF-8 byte offset) under [`CompileLimits::default()`].
pub fn complete(input: &str, position: usize, target: Target, schema: &Schema) -> CompletionResult {
    complete::complete(input, position, target, schema)
}

/// Return deterministically sorted, context-aware completion suggestions at
/// `position` (UTF-8 byte offset) under explicit [`CompileLimits`].
pub fn complete_with_limits(
    input: &str,
    position: usize,
    target: Target,
    schema: &Schema,
    limits: &CompileLimits,
) -> Result<CompletionResult, DiagnosticBundle> {
    complete::complete_with_limits(input, position, target, schema, limits)
}

/// Produce a redacted logical explain plan for a query.
pub fn explain(input: &str, options: &AnalysisOptions) -> Result<ExplainPlan, DiagnosticBundle> {
    explain::explain_query(input, options)
}

/// Produce a redacted logical explain plan for a query under explicit [`CompileLimits`].
pub fn explain_with_limits(
    input: &str,
    options: &AnalysisOptions,
    limits: &CompileLimits,
) -> Result<ExplainPlan, DiagnosticBundle> {
    explain::explain_query_with_limits(input, options, limits)
}

/// Produce a redacted logical explain plan with optional typed parameter declarations.
pub fn explain_with_parameters(
    input: &str,
    options: &AnalysisOptions,
    parameters: &serde_json::Value,
) -> Result<ExplainPlan, DiagnosticBundle> {
    explain::explain_query_with_parameters(input, options, parameters)
}

/// Produce a redacted logical explain plan with optional typed parameter declarations
/// under explicit [`CompileLimits`].
pub fn explain_with_parameters_and_limits(
    input: &str,
    options: &AnalysisOptions,
    parameters: &serde_json::Value,
    limits: &CompileLimits,
) -> Result<ExplainPlan, DiagnosticBundle> {
    explain::explain_query_with_parameters_and_limits(input, options, parameters, limits)
}

/// Return structured metadata for all built-in scalar functions, sorted by name.
pub fn functions() -> Vec<FunctionMetadata> {
    functions::catalog_metadata()
}

/// Parse LQL source and return its serializable AST [`Pipeline`].
pub fn ast(input: &str) -> Result<Pipeline, DiagnosticBundle> {
    parse_with_node_spans(input)
        .map(|parsed| parsed.pipeline)
        .map_err(|error| structured_error(input, error))
}
/// Get all known field names for autocomplete, sorted deterministically.
pub fn known_fields() -> Vec<String> {
    let mut fields: Vec<String> = Schema::default_ref(Target::DuckDB)
        .columns
        .keys()
        .cloned()
        .collect();
    fields.sort();
    fields
}

pub(crate) fn structured_error(input: &str, error: LqlError) -> DiagnosticBundle {
    DiagnosticBundle::one(error.diagnostic()).with_locations(input)
}

fn extract_wasm_options(
    options: &serde_json::Value,
) -> Result<(CompileOptions, DiagnosticCodeVersion), Vec<WireDiagnostic>> {
    if options.is_null() {
        return Ok((CompileOptions::default(), DiagnosticCodeVersion::V1));
    }
    let Some(map) = options.as_object() else {
        return Err(DiagnosticBundle::one(Diagnostic::error(
            DiagnosticCode::CompileError,
            "invalid compile options: expected a JSON object",
            None,
        ))
        .to_wire(DiagnosticCodeVersion::V1));
    };
    let mut cleaned = map.clone();
    let code_version = match cleaned.remove("diagnostic_codes") {
        None | Some(serde_json::Value::Null) => DiagnosticCodeVersion::V1,
        Some(serde_json::Value::String(raw)) => {
            raw.parse::<DiagnosticCodeVersion>().map_err(|message| {
                DiagnosticBundle::one(Diagnostic::error(
                    DiagnosticCode::CompileError,
                    format!("invalid compile options: {message}"),
                    None,
                ))
                .to_wire(DiagnosticCodeVersion::V1)
            })?
        }
        Some(_) => {
            return Err(DiagnosticBundle::one(Diagnostic::error(
                DiagnosticCode::CompileError,
                "invalid compile options: 'diagnostic_codes' must be 'v1' or 'v2'",
                None,
            ))
            .to_wire(DiagnosticCodeVersion::V1));
        }
    };
    let compile_options = CompileOptions::from_value(&serde_json::Value::Object(cleaned))
        .map_err(|bundle| bundle.to_wire(code_version))?;
    Ok((compile_options, code_version))
}

/// Target-independent adapter backing the WASM exports so input bounds,
/// panic recovery, and uniform structured JSON diagnostic payloads can be
/// exercised and tested on native targets as well as `wasm32`.
pub mod wasm_adapter {
    use crate::{
        compiler, render_query_with_options_and_limits, CompileLimits, Diagnostic,
        DiagnosticBundle, DiagnosticCode, DiagnosticCodeVersion, QueryPolicy, Schema, Target,
    };

    fn format_diagnostics(bundle: &DiagnosticBundle) -> String {
        let wire = bundle.to_wire(DiagnosticCodeVersion::V1);
        serde_json::to_string(&wire).unwrap_or_else(|_| {
            r#"[{"code":"LQL900","canonical_code":"LQL9000","legacy_code":"LQL900","severity":"error","message":"failed to serialize diagnostics","primary_span":null,"line":null,"column":null,"labels":[],"note":null,"fix":null}]"#
                .to_string()
        })
    }

    pub fn panic_diagnostic_bundle(payload: Box<dyn std::any::Any + Send>) -> DiagnosticBundle {
        let detail = if let Some(msg) = payload.downcast_ref::<&str>() {
            (*msg).to_string()
        } else if let Some(msg) = payload.downcast_ref::<String>() {
            msg.clone()
        } else {
            "unknown panic".to_string()
        };
        DiagnosticBundle::one(Diagnostic::error(
            DiagnosticCode::InternalError,
            format!("internal compiler panic: {detail}"),
            None,
        ))
    }

    /// Execute a fallible compiler operation inside a `std::panic::catch_unwind`
    /// boundary, converting any caught unwind panic into a structured `LQL900`
    /// [`DiagnosticBundle`].
    ///
    /// Note: on `wasm32-unknown-unknown` with Rust's default `panic = "abort"`,
    /// an actual Rust panic traps in WebAssembly rather than unwinding; this
    /// boundary provides structured `LQL900` recovery whenever the binary is
    /// compiled with unwind support (including native targets and
    /// `panic = "unwind"` WebAssembly builds).
    pub fn run_guarded_result<T, F>(f: F) -> Result<T, DiagnosticBundle>
    where
        F: FnOnce() -> Result<T, DiagnosticBundle> + std::panic::UnwindSafe,
    {
        match std::panic::catch_unwind(f) {
            Ok(result) => result,
            Err(payload) => Err(panic_diagnostic_bundle(payload)),
        }
    }

    pub fn run_guarded<F>(f: F) -> Result<String, String>
    where
        F: FnOnce() -> Result<String, DiagnosticBundle> + std::panic::UnwindSafe,
    {
        run_guarded_result(f).map_err(|bundle| format_diagnostics(&bundle))
    }

    fn compile_for_target(
        input: &str,
        target: Target,
        limits: &CompileLimits,
    ) -> Result<String, String> {
        let limits = *limits;
        run_guarded(move || {
            let plan = render_query_with_options_and_limits(
                input,
                target,
                &serde_json::Value::Null,
                &serde_json::Value::Null,
                Schema::default_for(target),
                QueryPolicy::default(),
                &limits,
            )?;
            Ok(compiler::inline_parameters(&plan))
        })
    }

    pub fn compile_to_duckdb(input: &str, limits: &CompileLimits) -> Result<String, String> {
        compile_for_target(input, Target::DuckDB, limits)
    }

    pub fn compile_to_clickhouse(input: &str, limits: &CompileLimits) -> Result<String, String> {
        compile_for_target(input, Target::ClickHouse, limits)
    }

    pub fn validate(input: &str, limits: &CompileLimits) -> Result<String, String> {
        let limits = *limits;
        run_guarded(move || {
            render_query_with_options_and_limits(
                input,
                Target::DuckDB,
                &serde_json::Value::Null,
                &serde_json::Value::Null,
                Schema::default_for(Target::DuckDB),
                QueryPolicy::default(),
                &limits,
            )?;
            Ok("{}".to_string())
        })
    }

    pub fn known_fields() -> String {
        match std::panic::catch_unwind(crate::known_fields) {
            Ok(fields) => serde_json::to_string(&fields).unwrap_or_else(|_| "[]".to_string()),
            Err(_) => "[]".to_string(),
        }
    }
}

/// Platform-neutral WASM adapter core used by the `wasm32` bindings and native
/// cross-interface parity tests.
///
/// Emits `v1` (legacy 3-digit `LQLxxx`) wire diagnostic codes by default for
/// backward compatibility, or `v2` (canonical 4-digit `LQLxxxx`) when
/// `options.diagnostic_codes == "v2"`. Both `canonical_code` and `legacy_code`
/// are always populated on every returned [`WireDiagnostic`].
pub fn wasm_compile_value(
    input: &str,
    options: &serde_json::Value,
) -> Result<CompiledQuery, Vec<WireDiagnostic>> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let (options, code_version) = extract_wasm_options(options)?;
        compile_with_options(input, &options).map_err(|bundle| bundle.to_wire(code_version))
    })) {
        Ok(result) => result,
        Err(payload) => {
            Err(wasm_adapter::panic_diagnostic_bundle(payload).to_wire(DiagnosticCodeVersion::V1))
        }
    }
}

/// Platform-neutral WASM check adapter core used by the `wasm32` bindings and
/// native cross-interface parity tests.
pub fn wasm_check_value(
    input: &str,
    options: &serde_json::Value,
) -> Result<CheckResult, Vec<WireDiagnostic>> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let (options, code_version) = extract_wasm_options(options)?;
        check_with_options(input, &options)
            .map(|typed| CheckResult::from_typed(&typed))
            .map_err(|bundle| bundle.to_wire(code_version))
    })) {
        Ok(result) => result,
        Err(payload) => {
            Err(wasm_adapter::panic_diagnostic_bundle(payload).to_wire(DiagnosticCodeVersion::V1))
        }
    }
}

// ── WASM bindings ──────────────────────────────────────────────────────────
#[cfg(target_arch = "wasm32")]
pub mod wasm {
    use serde::Serialize;
    use std::panic::AssertUnwindSafe;
    use wasm_bindgen::prelude::*;

    fn to_js_value<T: Serialize>(value: &T) -> JsValue {
        value
            .serialize(&serde_wasm_bindgen::Serializer::json_compatible())
            .unwrap_or(JsValue::NULL)
    }

    fn to_js_diagnostics(diagnostics: &[super::WireDiagnostic]) -> JsValue {
        to_js_value(&diagnostics)
    }

    fn parse_options_value(options: JsValue) -> Result<serde_json::Value, super::DiagnosticBundle> {
        if options.is_undefined() || options.is_null() {
            Ok(serde_json::Value::Null)
        } else {
            serde_wasm_bindgen::from_value(options).map_err(|error| {
                super::DiagnosticBundle::one(super::Diagnostic::error(
                    super::DiagnosticCode::CompileError,
                    format!("invalid compile options: {error}"),
                    None,
                ))
            })
        }
    }

    fn parse_target_opt(target: Option<String>) -> Result<super::Target, super::DiagnosticBundle> {
        super::Target::parse(target.as_deref().unwrap_or("duckdb")).map_err(|message| {
            super::DiagnosticBundle::one(super::Diagnostic::error(
                super::DiagnosticCode::CompileError,
                message,
                None,
            ))
        })
    }

    fn analysis_options(target: super::Target) -> super::AnalysisOptions {
        match target {
            super::Target::DuckDB => super::AnalysisOptions::duckdb(),
            super::Target::ClickHouse => super::AnalysisOptions::clickhouse(),
            super::Target::PostgreSQL => super::AnalysisOptions::postgres(),
        }
    }

    fn diagnostics_error(bundle: &super::DiagnosticBundle) -> JsValue {
        let wire = bundle.to_wire(super::DiagnosticCodeVersion::V1);
        let message = serde_json::to_string(&wire).unwrap_or_else(|_| {
            r#"[{"code":"LQL900","canonical_code":"LQL9000","legacy_code":"LQL900","severity":"error","message":"failed to serialize diagnostics","primary_span":null,"line":null,"column":null,"labels":[],"note":null,"fix":null}]"#
                .to_string()
        });
        JsValue::from_str(&message)
    }

    fn to_json_result<T: serde::Serialize>(value: &T) -> Result<String, JsValue> {
        serde_json::to_string(value).map_err(|err| {
            let diag = super::DiagnosticBundle::one(super::Diagnostic::error(
                super::DiagnosticCode::InternalError,
                format!("failed to serialize result: {err}"),
                None,
            ));
            diagnostics_error(&diag)
        })
    }

    fn run_js_guarded<T, F>(f: F) -> Result<T, JsValue>
    where
        F: FnOnce() -> Result<T, super::DiagnosticBundle> + std::panic::UnwindSafe,
    {
        super::wasm_adapter::run_guarded_result(f)
            .map_err(|bundle| to_js_diagnostics(&bundle.to_wire(super::DiagnosticCodeVersion::V1)))
    }

    fn run_json_guarded<T, F>(f: F) -> Result<String, JsValue>
    where
        T: Serialize,
        F: FnOnce() -> Result<T, super::DiagnosticBundle> + std::panic::UnwindSafe,
    {
        let value = super::wasm_adapter::run_guarded_result(f)
            .map_err(|bundle| diagnostics_error(&bundle))?;
        to_json_result(&value)
    }

    #[wasm_bindgen]
    pub fn compile(input: &str, options: JsValue) -> Result<JsValue, JsValue> {
        let options_value = parse_options_value(options).map_err(|bundle| {
            to_js_diagnostics(&bundle.to_wire(super::DiagnosticCodeVersion::V1))
        })?;
        super::wasm_compile_value(input, &options_value)
            .map(|plan| to_js_value(&plan))
            .map_err(|diagnostics| to_js_diagnostics(&diagnostics))
    }

    #[wasm_bindgen]
    pub fn check(input: &str, options: JsValue) -> Result<JsValue, JsValue> {
        let options_value = parse_options_value(options).map_err(|bundle| {
            to_js_diagnostics(&bundle.to_wire(super::DiagnosticCodeVersion::V1))
        })?;
        super::wasm_check_value(input, &options_value)
            .map(|result| to_js_value(&result))
            .map_err(|diagnostics| to_js_diagnostics(&diagnostics))
    }

    #[wasm_bindgen]
    pub fn compile_to_duckdb(input: &str) -> Result<String, JsValue> {
        run_js_guarded(AssertUnwindSafe(|| {
            let plan = super::compile_with_options(input, &super::CompileOptions::duckdb())?;
            Ok(super::compiler::inline_parameters(&plan))
        }))
    }

    #[wasm_bindgen]
    pub fn compile_to_clickhouse(input: &str) -> Result<String, JsValue> {
        run_js_guarded(AssertUnwindSafe(|| {
            let plan = super::compile_with_options(input, &super::CompileOptions::clickhouse())?;
            Ok(super::compiler::inline_parameters(&plan))
        }))
    }

    #[wasm_bindgen]
    pub fn compile_to_postgres(input: &str) -> Result<String, JsValue> {
        run_js_guarded(AssertUnwindSafe(|| {
            let plan = super::compile_with_options(input, &super::CompileOptions::postgres())?;
            Ok(super::compiler::inline_parameters(&plan))
        }))
    }

    #[wasm_bindgen]
    pub fn validate(input: &str) -> Result<JsValue, JsValue> {
        check(input, JsValue::UNDEFINED)
    }

    #[wasm_bindgen]
    pub fn known_fields() -> JsValue {
        match std::panic::catch_unwind(super::known_fields) {
            Ok(fields) => to_js_value(&fields),
            Err(_) => to_js_value(&Vec::<String>::new()),
        }
    }

    #[wasm_bindgen]
    pub fn language_catalog() -> String {
        std::panic::catch_unwind(super::language_catalog_json).unwrap_or_else(|_| "{}".to_string())
    }

    #[wasm_bindgen]
    pub fn parse(input: &str) -> Result<String, JsValue> {
        run_json_guarded(AssertUnwindSafe(|| super::ast(input)))
    }

    #[wasm_bindgen]
    pub fn ast(input: &str) -> Result<String, JsValue> {
        parse(input)
    }

    #[wasm_bindgen]
    pub fn analyze(input: &str, target: Option<String>) -> Result<String, JsValue> {
        run_json_guarded(AssertUnwindSafe(|| {
            let target = parse_target_opt(target)?;
            super::analyze_source(input, &analysis_options(target))
        }))
    }

    #[wasm_bindgen]
    pub fn format(input: &str) -> Result<String, JsValue> {
        run_json_guarded(AssertUnwindSafe(|| super::format(input)))
    }

    #[wasm_bindgen]
    pub fn complete(
        input: &str,
        position: usize,
        target: Option<String>,
        schema_json: Option<String>,
    ) -> Result<String, JsValue> {
        run_json_guarded(AssertUnwindSafe(|| {
            let limits = super::CompileLimits::default();
            limits
                .check_query_bytes(input)
                .map_err(|error| super::structured_error(input, error))?;
            let target = parse_target_opt(target)?;
            let schema = match schema_json {
                Some(raw) if !raw.trim().is_empty() => {
                    let doc: serde_json::Value = serde_json::from_str(&raw).map_err(|err| {
                        super::DiagnosticBundle::one(super::Diagnostic::error(
                            super::DiagnosticCode::CompileError,
                            format!("invalid schema json: {err}"),
                            None,
                        ))
                    })?;
                    super::protocol::schema_for_completion(input, &doc, target).map_err(|err| {
                        super::DiagnosticBundle::one(super::Diagnostic::error(
                            super::DiagnosticCode::CompileError,
                            err,
                            None,
                        ))
                    })?
                }
                _ => super::Schema::default_for(target),
            };
            super::complete_with_limits(input, position, target, &schema, &limits)
        }))
    }

    #[wasm_bindgen]
    pub fn explain(
        input: &str,
        target: Option<String>,
        parameters_json: Option<String>,
    ) -> Result<String, JsValue> {
        run_json_guarded(AssertUnwindSafe(|| {
            let target = parse_target_opt(target)?;
            let parameters = match parameters_json {
                Some(raw) if !raw.trim().is_empty() => {
                    serde_json::from_str(&raw).map_err(|err| {
                        super::DiagnosticBundle::one(super::Diagnostic::error(
                            super::DiagnosticCode::CompileError,
                            format!("invalid parameters json: {err}"),
                            None,
                        ))
                    })?
                }
                _ => serde_json::Value::Null,
            };
            super::explain_with_parameters(input, &analysis_options(target), &parameters)
        }))
    }

    #[wasm_bindgen]
    pub fn functions() -> String {
        match std::panic::catch_unwind(super::functions) {
            Ok(fns) => serde_json::to_string(&fns).unwrap_or_else(|_| "[]".to_string()),
            Err(_) => "[]".to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parsed_pipeline_retains_legacy_struct_literal_shape() {
        let parsed = ParsedPipeline {
            pipeline: Pipeline {
                statements: Vec::new(),
            },
            token_spans: Vec::new(),
            statement_spans: Vec::new(),
        };
        assert!(parsed.pipeline.statements.is_empty());
    }

    #[test]
    fn full_pipeline_duckdb() {
        let sql = compile_to_duckdb(
            r#"from events | where level = "error" and service = "checkout" | summarize count(), avg(duration_ms) by event | sort count desc | limit 20"#,
        ).unwrap();
        assert!(sql.contains("SELECT"));
        assert!(sql.contains("events"));
        assert!(sql.contains("WHERE"));
        assert!(sql.contains("GROUP BY"));
        assert!(sql.contains("ORDER BY"));
        assert!(sql.contains("LIMIT 20"));
    }

    #[test]
    fn full_pipeline_clickhouse() {
        let sql = compile_to_clickhouse(
            r#"from events | where level = "error" | summarize p95(duration_ms) by service"#,
        )
        .unwrap();
        assert!(sql.contains("quantile(0.95)"));
    }

    #[test]
    fn parse_only() {
        let pipeline = parse(r#"from events | where level = "error" | limit 10"#).unwrap();
        assert_eq!(pipeline.statements.len(), 3);
    }

    #[test]
    fn timeseries_query() {
        let sql = compile_to_duckdb("from events | timeseries 5m").unwrap();
        assert!(sql.contains("time_bucket((5 * INTERVAL '1 minute')"));
        assert!(sql.contains("COUNT(*)"));
    }

    #[test]
    fn known_fields_returns_values() {
        let fields = known_fields();
        assert!(fields.contains(&"service".to_string()));
        assert!(fields.contains(&"level".to_string()));
        assert!(fields.contains(&"event_id".to_string()));
    }

    #[test]
    fn analysis_diagnostics_carry_real_source_spans() {
        let input = "from events | project missing_field";
        let error = analyze_source(input, &AnalysisOptions::duckdb()).unwrap_err();
        let span = error.diagnostics[0]
            .primary_span
            .expect("semantic diagnostic must have a real span");
        assert_eq!(&input[span.start..span.end], "missing_field");
    }

    #[test]
    fn parameter_diagnostics_carry_real_source_spans() {
        let input = "from events | where event_id = $id";
        let error = render_query_with_parameters(input, Target::DuckDB, &serde_json::json!({}))
            .unwrap_err();
        let span = error.diagnostics[0]
            .primary_span
            .expect("parameter diagnostic must have a real span");
        assert_eq!(&input[span.start..span.end], "$id");
    }

    #[test]
    fn custom_render_entry_points_keep_semantic_diagnostic_spans() {
        let input = "# missing_field\nfrom events | where event_id = \"missing_field\" | project missing_field";
        let expected_start = input.rfind("missing_field").unwrap();
        let errors = [
            render_query_with_options(
                input,
                Target::DuckDB,
                &serde_json::Value::Null,
                &serde_json::Value::Null,
                Schema::loza_v1(Target::DuckDB),
                QueryPolicy::default(),
            )
            .unwrap_err(),
            render_query_with_parameters(input, Target::DuckDB, &serde_json::Value::Null)
                .unwrap_err(),
            render_query_with_context(
                input,
                Target::DuckDB,
                &serde_json::Value::Null,
                &serde_json::Value::Null,
            )
            .unwrap_err(),
        ];
        for error in errors {
            let span = error.diagnostics[0]
                .primary_span
                .expect("semantic diagnostic must have a source span");
            assert_eq!(span.start, expected_start);
            assert_eq!(span.end, expected_start + "missing_field".len());
            assert_eq!(&input[span.start..span.end], "missing_field");
        }
    }
    #[test]
    fn parsed_ast_retains_statement_and_token_spans() {
        let input = "from events | where service = coalesce(event_id, 1)";
        let parsed = parse_spanned(input).unwrap();
        assert_eq!(parsed.pipeline, parse(input).unwrap());
        assert_eq!(parsed.statement_spans.len(), 2);
        let statement = parsed.statement_spans[1];
        assert_eq!(
            &input[statement.start..statement.end],
            "where service = coalesce(event_id, 1)"
        );
        assert!(parsed.token_spans.iter().all(|span| {
            input.is_char_boundary(span.start) && input.is_char_boundary(span.end)
        }));
    }

    #[test]
    fn nested_expression_diagnostic_points_to_exact_identifier() {
        let input = "from events | where service = coalesce(1, coalesce(event_id, missing_inner))";
        let error = analyze_source(input, &AnalysisOptions::duckdb()).unwrap_err();
        let span = error.diagnostics[0].primary_span.unwrap();
        assert_eq!(&input[span.start..span.end], "missing_inner");
    }

    #[test]
    fn repeated_identifier_diagnostic_uses_later_occurrence() {
        let input = "from events | where service = 1 | project message | where service = 2";
        let error = analyze_source(input, &AnalysisOptions::duckdb()).unwrap_err();
        let span = error.diagnostics[0].primary_span.unwrap();
        let expected_start = input.rfind("service").unwrap();
        assert_eq!(span.start, expected_start);
        assert_eq!(&input[span.start..span.end], "service");
    }

    #[test]
    fn synthetic_scope_filter_does_not_steal_user_field_span() {
        let input = "from events | project message | where collector = \"x\"";
        let error = render_query_with_context(
            input,
            Target::DuckDB,
            &serde_json::Value::Null,
            &serde_json::json!({"collector": "trusted"}),
        )
        .unwrap_err();
        let span = error.diagnostics[0].primary_span.unwrap();
        let expected_start = input.rfind("collector").unwrap();
        assert_eq!(span.start, expected_start);
        assert_eq!(&input[span.start..span.end], "collector");
    }

    #[test]
    fn semantic_operator_diagnostic_covers_exact_nested_expression() {
        let input = "from events | where service + \"x\" = 1";
        let error = analyze_source(input, &AnalysisOptions::duckdb()).unwrap_err();
        let span = error.diagnostics[0].primary_span.unwrap();
        assert_eq!(&input[span.start..span.end], "service + \"x\"");
    }

    #[test]
    fn policy_diagnostic_points_to_disallowed_field() {
        let input = "from events | project service";
        let policy = QueryPolicy {
            allowed_fields: vec!["event_id".to_string()],
            ..QueryPolicy::default()
        };
        let error = render_query_with_options(
            input,
            Target::DuckDB,
            &serde_json::Value::Null,
            &serde_json::Value::Null,
            Schema::loza_v1(Target::DuckDB),
            policy,
        )
        .unwrap_err();
        let span = error.diagnostics[0].primary_span.unwrap();
        assert_eq!(&input[span.start..span.end], "service");
    }
    #[test]
    fn function_name_diagnostic_uses_structural_name_span() {
        let input = "from events | project missing_fn(event_id)";
        let error = analyze_source(input, &AnalysisOptions::duckdb()).unwrap_err();
        let span = error.diagnostics[0].primary_span.unwrap();
        assert_eq!(&input[span.start..span.end], "missing_fn");
    }

    #[test]
    fn aggregate_type_diagnostic_uses_argument_span() {
        let input = "from events | summarize sum(service)";
        let error = analyze_source(input, &AnalysisOptions::duckdb()).unwrap_err();
        let span = error.diagnostics[0].primary_span.unwrap();
        assert_eq!(&input[span.start..span.end], "service");
    }

    #[test]
    fn duplicate_aggregate_alias_uses_second_alias_span() {
        let input = "from events | summarize count() as value, sum(duration_ms) as value";
        let error = analyze_source(input, &AnalysisOptions::duckdb()).unwrap_err();
        let span = error.diagnostics[0].primary_span.unwrap();
        assert_eq!(span.start, input.rfind("value").unwrap());
        assert_eq!(&input[span.start..span.end], "value");
    }

    #[test]
    fn semantic_spans_are_utf8_byte_offsets() {
        let input = "# café\nfrom events | project absent_field";
        let error = analyze_source(input, &AnalysisOptions::duckdb()).unwrap_err();
        let span = error.diagnostics[0].primary_span.unwrap();
        assert_eq!(&input[span.start..span.end], "absent_field");
        assert!(input.is_char_boundary(span.start) && input.is_char_boundary(span.end));
    }

    #[test]
    fn parameter_binding_survives_structural_analysis() {
        let query = render_query_with_parameters(
            "from events | where service = $service",
            Target::DuckDB,
            &serde_json::json!({"service": {"type": "string", "value": "checkout"}}),
        )
        .unwrap();
        assert_eq!(query.parameters.len(), 1);
        assert_eq!(query.parameters[0].value, serde_json::json!("checkout"));
    }

    #[test]
    fn compile_with_policy_preserves_repeated_parameter_spans_with_scope_insertion() {
        let input =
            "from events | where service = $service | project message | where service = $service";
        let error = compile_with_policy(
            input,
            Target::DuckDB,
            &serde_json::json!({"service": {"type": "string", "value": "checkout"}}),
            &serde_json::json!({"collector": "trusted"}),
            Schema::loza_v1(Target::DuckDB),
            QueryPolicy::default(),
        )
        .unwrap_err();
        let span = match error {
            LqlError::Compile {
                span: Some(span), ..
            } => span,
            other => panic!("expected a span-bearing compile error, got {other:?}"),
        };
        let expected_start = input.rfind("where service").unwrap() + "where ".len();
        assert_eq!(span.start, expected_start);
        assert_eq!(&input[span.start..span.end], "service");
    }

    #[test]
    fn duplicate_extend_column_diagnostic_points_to_assigned_alias() {
        let input = "from events | project service, service | extend service = \"replacement\"";
        let error = analyze_source(input, &AnalysisOptions::duckdb()).unwrap_err();
        let span = error.diagnostics[0].primary_span.unwrap();
        assert_eq!(&input[span.start..span.end], "service");
        assert_eq!(span.start, input.rfind("service =").unwrap());
    }

    #[test]
    fn source_policy_diagnostic_points_to_source_name() {
        let input = "from events | project service";
        let mut options = AnalysisOptions::duckdb();
        options.policy.allowed_sources = vec!["traces".to_string()];
        let error = analyze_source(input, &options).unwrap_err();
        let span = error.diagnostics[0].primary_span.unwrap();
        assert_eq!(&input[span.start..span.end], "events");
    }

    #[test]
    fn complexity_limit_diagnostic_points_to_first_excess_statement() {
        let input = "from events | where service = \"x\" | limit 1";
        let mut options = AnalysisOptions::duckdb();
        options.policy.max_complexity = Some(2);
        let error = analyze_source(input, &options).unwrap_err();
        let span = error.diagnostics[0].primary_span.unwrap();
        assert_eq!(&input[span.start..span.end], "limit 1");
    }

    #[test]
    fn multi_error_query_collects_syntax_and_semantic_diagnostics() {
        let input = "from events\n| where unknown_a = 1\n| bogus_stage 42\n| where unknown_b = 2";
        let bundle = analyze_source(input, &AnalysisOptions::duckdb()).unwrap_err();
        assert_eq!(bundle.diagnostics.len(), 3);
        assert_eq!(bundle.diagnostics[0].code, DiagnosticCode::UnexpectedToken);
        assert_eq!(bundle.diagnostics[0].line, Some(3));
        assert_eq!(bundle.diagnostics[1].code, DiagnosticCode::UnknownField);
        assert_eq!(bundle.diagnostics[1].line, Some(2));
        assert_eq!(bundle.diagnostics[2].code, DiagnosticCode::UnknownField);
        assert_eq!(bundle.diagnostics[2].line, Some(4));
    }

    #[test]
    fn unknown_field_and_function_highlight_exact_offending_occurrence() {
        let field_query = "# ghost\nfrom events | where message = \"ghost\" | where ghost = 1";
        let err = analyze_source(field_query, &AnalysisOptions::duckdb()).unwrap_err();
        assert_eq!(err.diagnostics.len(), 1);
        assert_eq!(err.diagnostics[0].code, DiagnosticCode::UnknownField);
        let span = err.diagnostics[0].primary_span.unwrap();
        assert_eq!(span.start, field_query.rfind("ghost").unwrap());
        assert_eq!(&field_query[span.start..span.end], "ghost");
        assert_eq!(err.diagnostics[0].line, Some(2));

        let fn_query =
            "# magic\nfrom events | where message = \"magic\" | where magic(service) = 1";
        let err = analyze_source(fn_query, &AnalysisOptions::duckdb()).unwrap_err();
        assert_eq!(err.diagnostics.len(), 1);
        assert_eq!(err.diagnostics[0].code, DiagnosticCode::UnknownFunction);
        let span = err.diagnostics[0].primary_span.unwrap();
        assert_eq!(span.start, fn_query.rfind("magic").unwrap());
        assert_eq!(&fn_query[span.start..span.end], "magic");
        assert_eq!(err.diagnostics[0].line, Some(2));
    }

    #[test]
    fn strict_compilation_fails_closed_on_recovery_errors() {
        let input = "from events | bogus_stage 1 | where missing_field = 1 | take 5";
        let render_err = render_query(input, Target::DuckDB).unwrap_err();
        assert!(render_err.has_errors());
        assert_eq!(render_err.diagnostics.len(), 2);

        let policy_err = compile_with_policy(
            input,
            Target::DuckDB,
            &serde_json::Value::Null,
            &serde_json::Value::Null,
            Schema::default_for(Target::DuckDB),
            QueryPolicy::default(),
        );
        assert!(policy_err.is_err());
    }

    #[test]
    fn rpc_and_rust_expose_consistent_enriched_diagnostic_schema() {
        let input = "from events\n| where unknown_field = 1";
        let rust_bundle = analyze_source(input, &AnalysisOptions::duckdb()).unwrap_err();
        let rust_diag =
            serde_json::to_value(rust_bundle.diagnostics[0].to_wire(DiagnosticCodeVersion::V1))
                .unwrap();

        let request = serde_json::json!({
            "id": 1,
            "protocol_version": protocol::PROTOCOL_VERSION,
            "language_version": protocol::LANGUAGE_VERSION,
            "method": "check",
            "params": {
                "query": input,
                "target": "duckdb"
            }
        });
        let req_line = format!("{request}\n");
        let mut output = Vec::new();
        protocol::serve_stdio(std::io::Cursor::new(req_line.as_bytes()), &mut output).unwrap();
        let rpc_response: serde_json::Value = serde_json::from_slice(&output).unwrap();
        let rpc_diag = &rpc_response["error"]["diagnostics"][0];
        assert_eq!(rpc_diag, &rust_diag);
        assert_eq!(rpc_diag["code"], "LQL102");
        assert_eq!(rpc_diag["canonical_code"], "LQL1002");
        assert_eq!(rpc_diag["legacy_code"], "LQL102");
        assert_eq!(rpc_diag["line"], 2);
        assert_eq!(rpc_diag["column"], 9);
    }

    #[test]
    fn wasm_adapters_return_structured_diagnostics_with_utf8_spans() {
        let semantic_query = "from events | summarize count() by servce";
        let semantic_start = semantic_query.find("servce").unwrap();
        let semantic_end = semantic_start + "servce".len();

        for diagnostics in [
            wasm_compile_value(semantic_query, &serde_json::json!({ "target": "duckdb" }))
                .expect_err("unknown field should fail for duckdb"),
            wasm_compile_value(
                semantic_query,
                &serde_json::json!({ "target": "clickhouse" }),
            )
            .expect_err("unknown field should fail for clickhouse"),
            wasm_check_value(semantic_query, &serde_json::Value::Null)
                .expect_err("unknown field should fail for check"),
        ] {
            assert!(!diagnostics.is_empty());
            assert_eq!(diagnostics[0].code, "LQL102");
            assert_eq!(diagnostics[0].severity, Severity::Error);
            assert_eq!(
                diagnostics[0].primary_span,
                Some(Span::new(semantic_start, semantic_end))
            );
        }

        let syntax_query = "from events | where message = \"café\" | bogus_stage";
        let syntax_start = syntax_query.find("bogus_stage").unwrap();
        let syntax_end = syntax_start + "bogus_stage".len();

        for diagnostics in [
            wasm_compile_value(syntax_query, &serde_json::json!({ "target": "duckdb" }))
                .expect_err("syntax error should fail for duckdb"),
            wasm_compile_value(syntax_query, &serde_json::json!({ "target": "clickhouse" }))
                .expect_err("syntax error should fail for clickhouse"),
            wasm_check_value(syntax_query, &serde_json::Value::Null)
                .expect_err("syntax error should fail for check"),
        ] {
            assert!(!diagnostics.is_empty());
            assert_eq!(diagnostics[0].code, "LQL003");
            assert_eq!(
                diagnostics[0].primary_span,
                Some(Span::new(syntax_start, syntax_end))
            );
            assert_eq!(&syntax_query[syntax_start..syntax_end], "bogus_stage");
        }
    }

    #[test]
    fn parse_diagnostics_reports_exact_byte_span_for_unexpected_token() {
        let input = "from events | where service = \"café\"\n| limit invalid_limit";
        let bundle = parse_diagnostics(input).unwrap_err();
        assert_eq!(bundle.diagnostics.len(), 1);
        let diag = &bundle.diagnostics[0];
        assert_eq!(diag.code, DiagnosticCode::UnexpectedToken);
        let span = diag.primary_span.expect("expected primary_span");
        assert_eq!(&input[span.start..span.end], "invalid_limit");
    }

    #[test]
    fn wasm_compile_helpers_return_structured_diagnostics_with_spans() {
        let input = "from events | where servce = \"checkout\"";
        for target in ["duckdb", "clickhouse", "postgres"] {
            let diagnostics =
                wasm_compile_value(input, &serde_json::json!({ "target": target })).unwrap_err();
            assert_eq!(diagnostics.len(), 1);
            assert_eq!(diagnostics[0].code, "LQL102");
            assert_eq!(diagnostics[0].canonical_code, DiagnosticCode::UnknownField);
            assert_eq!(diagnostics[0].legacy_code, "LQL102");
            assert_eq!(diagnostics[0].severity, Severity::Error);
            let span = diagnostics[0].primary_span.expect("expected primary_span");
            assert_eq!(&input[span.start..span.end], "servce");

            let v2_diagnostics = wasm_compile_value(
                input,
                &serde_json::json!({ "target": target, "diagnostic_codes": "v2" }),
            )
            .unwrap_err();
            assert_eq!(v2_diagnostics[0].code, "LQL1002");
            assert_eq!(
                v2_diagnostics[0].canonical_code,
                DiagnosticCode::UnknownField
            );
            assert_eq!(v2_diagnostics[0].legacy_code, "LQL102");
        }
    }

    #[test]
    fn wasm_compile_helpers_preserve_syntax_error_spans() {
        let input = "from events\n| limit not_a_number";
        for target in ["duckdb", "clickhouse", "postgres"] {
            let diagnostics =
                wasm_compile_value(input, &serde_json::json!({ "target": target })).unwrap_err();
            assert_eq!(diagnostics.len(), 1);
            assert_eq!(diagnostics[0].code, "LQL003");
            assert_eq!(
                diagnostics[0].canonical_code,
                DiagnosticCode::UnexpectedToken
            );
            let span = diagnostics[0].primary_span.expect("expected primary_span");
            assert_eq!(&input[span.start..span.end], "not_a_number");
        }
    }

    #[test]
    fn invalid_queries_return_identical_diagnostics_across_entry_points() {
        for input in ["from events | where @#$%", "from events | where level = "] {
            let expected = parse_diagnostics(input).unwrap_err();
            for target in Target::ALL {
                assert_eq!(render_query(input, target).unwrap_err(), expected);
                assert_eq!(
                    render_query_with_context(
                        input,
                        target,
                        &serde_json::Value::Null,
                        &serde_json::Value::Null,
                    )
                    .unwrap_err(),
                    expected
                );
                let compat_err = compile(input, target).unwrap_err();
                assert_eq!(compat_err.to_string(), expected.to_string());
            }
            assert_eq!(validate_query_diagnostics(input).unwrap_err(), expected);
        }
    }

    #[test]
    fn parse_diagnostics_reports_utf8_byte_spans_for_unexpected_char_and_token() {
        for (input, bad_char) in [
            ("from events | where message = \"a\" and é", "é"),
            ("from events | where message = \"a\" and 日", "日"),
            ("from events | where message = \"a\" and 💡", "💡"),
        ] {
            let bundle = parse_diagnostics(input).unwrap_err();
            let span = bundle.diagnostics[0].primary_span.unwrap();
            assert!(input.is_char_boundary(span.start));
            assert!(input.is_char_boundary(span.end));
            assert_eq!(&input[span.start..span.end], bad_char);
        }

        let input = "from events | where message = \"café💡\" | limit \"bad\"";
        let expected_start = input.find("\"bad\"").unwrap();
        let bundle = parse_diagnostics_with_max_depth(input, DEFAULT_MAX_DEPTH).unwrap_err();
        let span = bundle.diagnostics[0].primary_span.unwrap();
        assert!(input.is_char_boundary(span.start));
        assert!(input.is_char_boundary(span.end));
        assert_eq!(
            span,
            Span::new(expected_start, expected_start + "\"bad\"".len())
        );
    }

    #[test]
    fn public_tooling_apis_work_across_all_targets() {
        let fields = known_fields();
        let mut sorted_fields = fields.clone();
        sorted_fields.sort();
        assert_eq!(fields, sorted_fields);
        assert!(!fields.is_empty());

        let funcs = functions();
        let mut func_names: Vec<&str> = funcs.iter().map(|f| f.name.as_str()).collect();
        let mut sorted_names = func_names.clone();
        sorted_names.sort();
        assert_eq!(func_names, sorted_names);
        assert_eq!(funcs.len(), functions::FUNCTION_CATALOG.len());
        func_names.retain(|name| *name == "tolower");
        assert_eq!(func_names.len(), 1);

        let parsed = ast(r#"from events | where level = "error" | take 5"#).unwrap();
        assert_eq!(parsed.statements.len(), 3);
        let ast_json = serde_json::to_value(&parsed).unwrap();
        assert!(ast_json["statements"].is_array());

        let fmt = format(r#"FROM events | WHERE level = 'error' | TAKE 5"#).unwrap();
        assert!(fmt.changed);
        assert_eq!(
            fmt.formatted,
            "from events\n| where level = \"error\"\n| limit 5"
        );
        let fmt2 = format(&fmt.formatted).unwrap();
        assert!(!fmt2.changed);
        assert_eq!(fmt2.formatted, fmt.formatted);

        for target in Target::ALL {
            let schema = Schema::default_for(target);
            let q = "from events | extend latency_s = duration_ms / 1000.0 | where lat";
            let completion = complete(q, q.len(), target, &schema);
            assert!(completion
                .items
                .iter()
                .any(|item| item.label == "latency_s" && item.kind == CompletionKind::Alias));

            let options = match target {
                Target::DuckDB => AnalysisOptions::duckdb(),
                Target::ClickHouse => AnalysisOptions::clickhouse(),
                Target::PostgreSQL => AnalysisOptions::postgres(),
            };
            let plan = explain(
                r#"from events | where level = "secret-val" | summarize p95(duration_ms) by service | limit 5"#,
                &options,
            )
            .unwrap();
            assert_eq!(plan.target, target);
            assert!(!serde_json::to_string(&plan).unwrap().contains("secret-val"));
        }
    }

    #[test]
    fn syntax_diagnostics_report_exact_utf8_spans_and_lql_tokens_across_entry_points() {
        // Missing `|` before `where` on line 2 after multi-byte UTF-8 comment & string.
        let missing_pipe = "from events # café\nwhere message = \"é\"";
        let expected_start = missing_pipe.find("where").unwrap();
        let expected_span = Span::new(expected_start, expected_start + "where".len());

        for bundle in [
            parse_diagnostics(missing_pipe).unwrap_err(),
            analyze_source(missing_pipe, &AnalysisOptions::duckdb()).unwrap_err(),
            render_query(missing_pipe, Target::DuckDB).unwrap_err(),
        ] {
            let diag = &bundle.diagnostics[0];
            assert_eq!(diag.code, DiagnosticCode::UnexpectedToken);
            assert_eq!(diag.primary_span, Some(expected_span));
            assert_eq!(diag.message, "unexpected token 'where', expected |");
            assert!(!diag.message.contains("Pipe"));
            assert!(!diag.message.contains("Where"));
            assert!(!diag.message.contains("at position"));
            let rendered = diag.render(missing_pipe);
            assert!(rendered.contains("error[LQL0003]: unexpected token 'where', expected |"));
            assert!(rendered.contains("--> 2:1"));
        }

        // Missing `)` before `|`: expected symbol must be `)` instead of `RParen`.
        let missing_rparen = "from events\n| where (message = \"é\" | limit 5";
        let pipe_start = missing_rparen.rfind('|').unwrap();
        let bundle = parse_diagnostics(missing_rparen).unwrap_err();
        let diag = &bundle.diagnostics[0];
        assert_eq!(diag.code, DiagnosticCode::UnexpectedToken);
        assert_eq!(
            diag.primary_span,
            Some(Span::new(pipe_start, pipe_start + 1))
        );
        assert_eq!(diag.message, "unexpected token '|', expected )");
        assert!(!diag.message.contains("RParen"));
        assert!(!diag.message.contains("Pipe"));
        let rendered = diag.render(missing_rparen);
        assert!(rendered.contains("error[LQL0003]: unexpected token '|', expected )"));
        assert!(rendered.contains("--> 2:24"));
    }

    #[test]
    fn unexpected_eof_reports_eof_span_and_coordinates() {
        let input = "from events # café\n| where level =";
        let bundle = parse_diagnostics(input).unwrap_err();
        let diag = &bundle.diagnostics[0];
        assert_eq!(diag.code, DiagnosticCode::UnexpectedEof);
        assert_eq!(diag.primary_span, Some(Span::empty(input.len())));
        let rendered = diag.render(input);
        assert!(rendered.contains("error[LQL0002]: unexpected end of input"));
        assert!(rendered.contains("--> 2:16"));
    }

    #[test]
    fn unclosed_string_and_overflowing_number_render_accurate_coordinates() {
        let unclosed_double = "from events # café\n| where message = \"héllo";
        let quote_offset = unclosed_double.find('"').unwrap();
        let bundle = render_query(unclosed_double, Target::DuckDB).unwrap_err();
        let diag = &bundle.diagnostics[0];
        assert_eq!(diag.code, DiagnosticCode::UnterminatedString);
        assert_eq!(
            diag.primary_span,
            Some(Span::new(quote_offset, quote_offset + 1))
        );
        let rendered = diag.render(unclosed_double);
        assert!(rendered.contains("error[LQL0005]: unclosed string literal"));
        assert!(rendered.contains("--> 2:19"));

        let huge = "999999999999999999999999999999";
        let overflowing = format!("from events | where message = \"café\" and status = {huge}");
        let huge_offset = overflowing.find(huge).unwrap();
        let bundle = analyze_source(&overflowing, &AnalysisOptions::duckdb()).unwrap_err();
        let diag = &bundle.diagnostics[0];
        assert_eq!(diag.code, DiagnosticCode::InvalidNumber);
        assert_eq!(
            diag.primary_span,
            Some(Span::new(huge_offset, huge_offset + huge.len()))
        );
        assert!(!diag.message.contains("'0'"));
        assert!(!diag.message.contains("'.'"));
        let rendered = diag.render(&overflowing);
        assert!(rendered.contains(&format!("error[LQL0006]: invalid numeric literal '{huge}'")));
        assert!(rendered.contains("--> 1:51"));
    }

    #[test]
    fn render_query_with_compile_options_disables_optimization_while_binding_params_and_scope() {
        let query = r#"from events | where service = $svc | extend unused_col = duration_ms * 2 | project event_id, service"#;
        let params = serde_json::json!({ "svc": { "type": "string", "value": "checkout" } });
        let scope = serde_json::json!({ "collector": "col-a", "environment": "prod" });

        for target in Target::ALL {
            let unopt = render_query_with_compile_options(
                query,
                target,
                &params,
                &scope,
                Schema::loza_v1(target),
                QueryPolicy::default(),
                OptimizationLevel::Disabled,
            )
            .expect("unoptimized compile should succeed");
            let opt = render_query_with_compile_options(
                query,
                target,
                &params,
                &scope,
                Schema::loza_v1(target),
                QueryPolicy::default(),
                OptimizationLevel::Default,
            )
            .expect("optimized compile should succeed");

            assert_eq!(unopt.output_schema, opt.output_schema);
            let unopt_values: Vec<&serde_json::Value> =
                unopt.parameters.iter().map(|b| &b.value).collect();
            let opt_values: Vec<&serde_json::Value> =
                opt.parameters.iter().map(|b| &b.value).collect();
            assert_eq!(
                unopt_values,
                vec![
                    &serde_json::json!(2),
                    &serde_json::json!("col-a"),
                    &serde_json::json!("prod"),
                    &serde_json::json!("checkout"),
                ]
            );
            assert_eq!(
                opt_values,
                vec![
                    &serde_json::json!("col-a"),
                    &serde_json::json!("prod"),
                    &serde_json::json!("checkout"),
                ]
            );
            assert!(
                unopt.sql.contains("unused_col"),
                "unoptimized SQL should retain dead extend on {target:?}: {}",
                unopt.sql
            );
            assert!(
                !opt.sql.contains("unused_col"),
                "optimized SQL should eliminate dead extend on {target:?}: {}",
                opt.sql
            );
            assert!(
                unopt.sql.contains("collector") && unopt.sql.contains("environment"),
                "unoptimized SQL should still apply scope filters on {target:?}: {}",
                unopt.sql
            );
            assert_eq!(
                opt.sql,
                render_query_with_options(
                    query,
                    target,
                    &params,
                    &scope,
                    Schema::loza_v1(target),
                    QueryPolicy::default(),
                )
                .unwrap()
                .sql
            );
        }
    }

    #[test]
    fn compile_carries_single_budget_through_optimize_and_render() {
        let query = r#"from events | where level = "error" and status_code = 500 | extend doubled = duration_ms * 2 | extend unused = duration_ms + 1 | project service, doubled | limit 10"#;
        let options = CompileOptions::duckdb();
        let limits = CompileLimits::default();

        // Find the minimum step budget that passes lex -> parse -> bind -> analyze.
        let mut check_pass_steps = None;
        for steps in 1..2_000 {
            let budget = CompileBudget::with_step_budget(5, steps);
            if let Ok((parsed, mut budget)) =
                parse_with_node_spans_and_budget(query, &limits, budget)
            {
                if check_parsed_with_options_and_budget(
                    parsed,
                    query,
                    &options,
                    &limits,
                    &mut budget,
                )
                .is_ok()
                {
                    check_pass_steps = Some(steps);
                    break;
                }
            }
        }
        let check_steps = check_pass_steps.expect("query should pass check within 2000 steps");

        // With the exact budget that barely passes check, full compile must time out
        // in optimize or SQL render with LQL124 using the same carried budget.
        let err = compile_with_options_and_budget(
            query,
            &options,
            &limits,
            CompileBudget::with_step_budget(5, check_steps),
        )
        .expect_err("carried budget must expire during optimize or SQL render");
        assert_eq!(err.diagnostics[0].code, DiagnosticCode::CompileTimeout);
        assert_eq!(err.diagnostics[0].code.legacy_code(), "LQL124");

        // With enough steps for optimize + render, compilation succeeds.
        let compiled = compile_with_options_and_budget(
            query,
            &options,
            &limits,
            CompileBudget::with_step_budget(5, check_steps + 500),
        )
        .expect("sufficient budget should succeed");
        assert!(compiled.sql.contains("SELECT"));
    }
}
