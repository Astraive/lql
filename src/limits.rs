use crate::error::{LqlError, DEFAULT_MAX_DIAGNOSTIC_SNIPPET_BYTES};
use crate::ir::QueryPolicy;
use crate::parser::DEFAULT_MAX_DEPTH;
#[cfg(not(target_arch = "wasm32"))]
use std::time::{Duration, Instant};

/// Default maximum query size in UTF-8 bytes accepted by LQL entry points.
pub const DEFAULT_MAX_QUERY_BYTES: usize = 256 * 1024;

/// Default maximum number of tokens produced by the lexer for a single query.
pub const DEFAULT_MAX_TOKENS: usize = 32_768;

/// Default maximum number of `$param` references (and distinct parameter keys)
/// allowed in a single query.
pub const DEFAULT_MAX_PARAMETER_REFERENCES: usize = 1_024;

/// Default maximum number of columns allowed in any intermediate or output
/// relation produced during semantic analysis.
pub const DEFAULT_MAX_RELATION_COLUMNS: usize = 1_024;

/// Number of cooperative checkpoints between wall-clock checks on native targets.
#[cfg(not(target_arch = "wasm32"))]
const DEADLINE_CHECK_INTERVAL: usize = 64;

/// Deterministic step budget per millisecond on `wasm32` targets where
/// `std::time::Instant` is unavailable.
#[cfg(target_arch = "wasm32")]
const WASM_STEPS_PER_MS: usize = 1_000;

/// Shared resource and safety limits enforced uniformly across lexing, parsing,
/// parameter binding, analysis, CLI, JSON-RPC, and WASM entry points.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompileLimits {
    /// Maximum query input size in UTF-8 bytes.
    pub max_query_bytes: usize,
    /// Maximum number of tokens emitted by the lexer.
    pub max_tokens: usize,
    /// Maximum number of parameter references (`$name`) and distinct parameter keys.
    pub max_parameter_references: usize,
    /// Maximum expression nesting depth in the parser.
    pub max_expression_depth: usize,
    /// Maximum number of columns allowed in any intermediate or output relation
    /// produced by a pipeline stage during semantic analysis.
    pub max_relation_columns: usize,
    /// Maximum byte length of a rendered diagnostic source snippet before truncation
    /// when rendering diagnostics via [`crate::Diagnostic::render_with_limits`] or
    /// [`crate::DiagnosticBundle::render_with_limits`] (and CLI text diagnostic output).
    pub max_diagnostic_snippet_bytes: usize,
    /// Optional cooperative compilation time limit in milliseconds.
    pub max_time_ms: Option<u64>,
}

impl Default for CompileLimits {
    fn default() -> Self {
        Self {
            max_query_bytes: DEFAULT_MAX_QUERY_BYTES,
            max_tokens: DEFAULT_MAX_TOKENS,
            max_parameter_references: DEFAULT_MAX_PARAMETER_REFERENCES,
            max_expression_depth: DEFAULT_MAX_DEPTH,
            max_relation_columns: DEFAULT_MAX_RELATION_COLUMNS,
            max_diagnostic_snippet_bytes: DEFAULT_MAX_DIAGNOSTIC_SNIPPET_BYTES,
            max_time_ms: None,
        }
    }
}

impl CompileLimits {
    /// Return a copy of `self` tightened with any stricter limits from `policy`.
    ///
    /// [`QueryPolicy::max_parameters`] caps supplied parameter keys independently
    /// of [`CompileLimits::max_parameter_references`], so `max_parameter_references`
    /// is preserved unchanged.
    pub fn with_policy(&self, policy: &QueryPolicy) -> Self {
        let max_time_ms = match (self.max_time_ms, policy.max_time_ms) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
        Self {
            max_time_ms,
            ..*self
        }
    }

    /// Validate that `input` does not exceed `self.max_query_bytes`.
    pub fn check_query_bytes(&self, input: &str) -> Result<(), LqlError> {
        if input.len() > self.max_query_bytes {
            return Err(LqlError::InputTooLarge {
                bytes: input.len(),
                max_bytes: self.max_query_bytes,
            });
        }
        Ok(())
    }

    /// Construct a cooperative compilation budget for these limits.
    pub fn budget(&self) -> CompileBudget {
        CompileBudget::from_timeout_ms(self.max_time_ms)
    }
}

/// Cooperative compilation timeout budget shared across lexing, parsing,
/// parameter binding, and semantic analysis.
///
/// Uses `std::time::Instant` on native targets and a deterministic step budget
/// on `wasm32` targets so LQL never requires threads or an async runtime.
#[derive(Debug, Clone)]
pub struct CompileBudget {
    max_time_ms: Option<u64>,
    #[cfg(not(target_arch = "wasm32"))]
    deadline: Option<Instant>,
    step_budget: Option<usize>,
    steps: usize,
}

impl CompileBudget {
    /// Create an unbounded budget.
    pub fn unlimited() -> Self {
        Self {
            max_time_ms: None,
            #[cfg(not(target_arch = "wasm32"))]
            deadline: None,
            step_budget: None,
            steps: 0,
        }
    }

    /// Create a budget from an optional timeout in milliseconds.
    pub fn from_timeout_ms(max_time_ms: Option<u64>) -> Self {
        match max_time_ms {
            None => Self::unlimited(),
            Some(ms) => {
                #[cfg(not(target_arch = "wasm32"))]
                {
                    let deadline = Instant::now().checked_add(Duration::from_millis(ms));
                    Self {
                        max_time_ms: Some(ms),
                        deadline,
                        step_budget: None,
                        steps: 0,
                    }
                }
                #[cfg(target_arch = "wasm32")]
                {
                    let budget = if ms == 0 {
                        0
                    } else {
                        usize::try_from(ms)
                            .unwrap_or(usize::MAX)
                            .saturating_mul(WASM_STEPS_PER_MS)
                            .max(1)
                    };
                    Self {
                        max_time_ms: Some(ms),
                        step_budget: Some(budget),
                        steps: 0,
                    }
                }
            }
        }
    }

    /// Create a deterministic step-bounded budget (useful for `wasm32` parity
    /// and deterministic unit tests on native targets).
    pub fn with_step_budget(max_time_ms: u64, max_steps: usize) -> Self {
        Self {
            max_time_ms: Some(max_time_ms),
            #[cfg(not(target_arch = "wasm32"))]
            deadline: None,
            step_budget: Some(max_steps),
            steps: 0,
        }
    }

    /// Record one cooperative checkpoint and return `LqlError::CompileTimeout`
    /// if the budget has been exhausted.
    #[inline]
    pub fn check(&mut self) -> Result<(), LqlError> {
        let Some(max_time_ms) = self.max_time_ms else {
            return Ok(());
        };
        self.steps = self.steps.saturating_add(1);
        if let Some(limit) = self.step_budget {
            if self.steps > limit {
                return Err(LqlError::CompileTimeout { max_time_ms });
            }
        }
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(deadline) = self.deadline {
            if (max_time_ms == 0 || self.steps.is_multiple_of(DEADLINE_CHECK_INTERVAL))
                && Instant::now() >= deadline
            {
                return Err(LqlError::CompileTimeout { max_time_ms });
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn with_policy_tightens_timeout_and_preserves_parameter_reference_cap() {
        let base = CompileLimits {
            max_parameter_references: 50,
            max_relation_columns: 256,
            max_time_ms: Some(100),
            ..CompileLimits::default()
        };
        let stricter = QueryPolicy {
            max_parameters: Some(10),
            max_time_ms: Some(25),
            ..QueryPolicy::default()
        };
        let merged = base.with_policy(&stricter);
        assert_eq!(merged.max_parameter_references, 50);
        assert_eq!(merged.max_relation_columns, 256);
        assert_eq!(merged.max_time_ms, Some(25));

        let looser = QueryPolicy {
            max_parameters: Some(500),
            max_time_ms: Some(500),
            ..QueryPolicy::default()
        };
        let merged = base.with_policy(&looser);
        assert_eq!(merged.max_parameter_references, 50);
        assert_eq!(merged.max_relation_columns, 256);
        assert_eq!(merged.max_time_ms, Some(100));
    }
}
