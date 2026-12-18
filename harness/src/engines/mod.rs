pub mod clickhouse;
pub mod duckdb;
pub mod postgres;

use crate::compare::QueryResult;
use crate::dataset::WideEvent;
use lql::{CompiledQuery, Target};
use std::time::Duration;

/// Single timed execution with engine-reported memory usage.
#[derive(Debug, Clone)]
pub struct MeasuredExecution {
    pub elapsed: Duration,
    pub memory_bytes: u64,
    pub row_count: usize,
}

/// Common execution interface implemented by DuckDB, ClickHouse, and PostgreSQL.
pub trait Engine {
    fn target(&self) -> Target;
    fn version(&mut self) -> Result<String, String>;
    fn reset_and_load(&mut self, events: &[WideEvent]) -> Result<(), String>;
    fn execute(&mut self, plan: &CompiledQuery) -> Result<QueryResult, String>;
    fn explain(&mut self, plan: &CompiledQuery) -> Result<String, String>;
    fn execute_measured(&mut self, plan: &CompiledQuery) -> Result<MeasuredExecution, String>;
}
