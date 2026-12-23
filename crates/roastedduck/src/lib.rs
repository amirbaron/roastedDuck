//! roastedduck: an in-process analytical SQL database, a 1:1 Rust port of DuckDB 2.0.1.
//!
//! The public API mirrors DuckDB's C++ `DuckDB` / `Connection` / `MaterializedQueryResult`.
//!
//! ```
//! let db = roastedduck::Database::open_in_memory().unwrap();
//! let mut con = db.connect().unwrap();
//! let result = con.query("SELECT 42").unwrap();
//! assert_eq!(result.value(0, 0).to_varchar().unwrap(), "42");
//! ```

mod action_function;
mod attached;
mod available_metrics;
mod avro;
mod aws;
#[cfg(test)]
mod catalog_backend_tests;
mod catalog_scan;
mod checkpoint;
mod config;
mod database;
mod default_functions;
mod default_settings;
mod default_views;
mod extension_http;
mod extension_keys;
mod extension_repositories;
mod excel;
mod extensions;
pub mod external_extensions;
mod external_resources;
mod fts;
mod function_lists;
mod function_registration;
mod index_key;
mod instance_cache;
mod log_functions;
mod logging;
mod platform;
mod postgres;
pub mod progress_bar;
mod quack;
mod query_profiler;
mod read_duckdb;
mod read_file;
mod result;
mod secrets;
mod sequence;
mod settings;
mod storage;
mod switch;
mod system_functions;
mod temp_catalog;
mod transaction;
mod vss;
mod wal;

pub use config::{AccessMode, Config, ConfigurationSnapshot, config_flags};
pub use database::{
    Appender, ClientHandle, ClientSessionSnapshot, ColumnDescription, Connection, ConnectionCasts, Database, ExtensionLoad, FetchStep,
    MemoryStatus, ParameterValues, PendingExecutionResult, PendingQuery, PlannerHook, PreparedStatement, QueryId,
    QueryProgress, QueryResult, StatementIterator, StatementParameter, StatementSignature, StreamQueryResult,
    Streaming, TableDescription,
};
pub use instance_cache::InstanceCache;
pub use logging::LogStorage;
pub use roastedduck_serde::profile_result::{ProfileResult, ProfileValue};
pub use result::{MaterializedResult, ResultChunks};
pub use roastedduck_ast::{SqlStatement, StatementType};
pub use roastedduck_common::{Error, ErrorKind, Result};
pub use roastedduck_execution::operators::QueryResultMemoryType;
pub use roastedduck_execution::operators::result_unit::{FormattedUnit, ResultFormat, ResultUnit, UnitWriter};
pub use roastedduck_function::logging::LogLevel;
pub use roastedduck_planner::StatementReturnType;
pub use roastedduck_types::{DataChunk, LogicalType, LogicalTypeId, Value, Vector};
