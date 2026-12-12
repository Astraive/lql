pub mod clickhouse;
pub mod duckdb;
pub mod postgres;

use crate::corpus::LozaEventRow;
use crate::normalize::QueryResult;
use lql::{CompiledQuery, Target};

pub trait EngineDriver {
    fn target(&self) -> Target;
    fn name(&self) -> &'static str;
    fn seed_loza_events(&mut self, rows: &[LozaEventRow]) -> Result<(), String>;
    fn execute_plan(&mut self, plan: &CompiledQuery) -> Result<QueryResult, String>;
}
