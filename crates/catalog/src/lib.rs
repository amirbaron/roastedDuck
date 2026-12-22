//! The catalog (DuckDB's `Catalog`, `CatalogSet`, `CatalogEntry`).
//!
//! Every named object lives in a [`CatalogSet`] as a chain of versions. A transaction sees
//! the newest version it created itself or that was committed before it started, which
//! gives snapshot isolation for DDL exactly like DuckDB.

pub mod backend;
mod catalog;
mod catalog_set;
pub mod checkpoint;
pub mod dependencies;
mod dependency_manager;
mod entry;
mod transaction;
mod view_columns;
mod wal;
mod window_function;

pub use catalog::{AttachedInfo, Catalog, DEFAULT_SCHEMA, ReferencedDependencies, TEMP_CATALOG, base_table_name};
pub use catalog_set::{CatalogName, CatalogSet, Lookup};
pub use entry::{
    CatalogEntry, CatalogType, CollationEntry, EntryKind, IndexEntry, MacroEntry, OidAllocator, SchemaEntry,
    SequenceData, SequenceEntry, TableColumn, TableEntry, TableTriggers, TypeEntry, ViewEntry, next_oid,
};
pub use transaction::{
    MAX_TRANSACTION_ID, StorageHook, TRANSACTION_ID_START, Transaction, TransactionManager,
};
pub use view_columns::{ViewColumnInfo, ViewColumns};
pub use wal::WalRecord;
pub use window_function::{WINDOW_FUNCTIONS, WindowFunction, WindowType};
