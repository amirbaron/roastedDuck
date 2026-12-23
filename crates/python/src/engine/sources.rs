//! Tables the client registered under generated names, shared by every connection of a database.
//! The client's replacement scan answers these names before any other lookup.

use roastedduck::{Result, StatementType};
use roastedduck_ast::{ParsedExpression, ParsedExpressionKind, TableRef, TableRefKind};
use roastedduck_common::Error;
use roastedduck_function::FunctionClient;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

const NAME_PREFIX: &str = "__duckdb_source_";

/// How many released names are remembered, so that a long session does not grow this without bound.
const RELEASED_MEMORY: usize = 4096;

struct Entry {
    table: TableRef,
    subject: String,
}

/// What a released name held, so that a query that still reads it is told what is gone.
#[derive(Clone)]
struct Released {
    kind: &'static str,
    subject: String,
}

#[derive(Default)]
struct Names {
    sources: HashMap<String, Entry>,
    released: HashMap<String, Released>,
    released_order: VecDeque<String>,
}

#[derive(Default)]
pub struct SourceRegistry {
    catalog_version: AtomicU64,
    names: Mutex<Names>,
}

impl std::fmt::Debug for SourceRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SourceRegistry").finish_non_exhaustive()
    }
}

impl SourceRegistry {
    pub fn of(client: &FunctionClient) -> Arc<Self> {
        const KEY: &str = "python_source_registry";
        match client.object_cache() {
            Some(cache) => cache.get_or_insert_with(KEY, Self::default),
            None => client.connection_cache().get_or_insert_with(KEY, Self::default),
        }
    }

    /// Unique in the process, so that a name never reaches another database's sources or a
    /// table of the user.
    pub fn next_name() -> String {
        static TOKEN: OnceLock<String> = OnceLock::new();
        static COUNT: AtomicU64 = AtomicU64::new(0);
        let token = TOKEN.get_or_init(random_token);
        let count = COUNT.fetch_add(1, Ordering::Relaxed) + 1;
        format!("{NAME_PREFIX}{token}_{count}")
    }

    /// Whether the name has the form every name of the registry has.
    pub fn is_source_name(name: &[u8]) -> bool {
        name.starts_with(NAME_PREFIX.as_bytes())
    }

    /// How many statements that can change what a name binds to the client has run on this
    /// database, so that a schema read earlier can be read again when it changed.
    pub fn catalog_version(&self) -> u64 {
        self.catalog_version.load(Ordering::SeqCst)
    }

    /// Counts a statement the client submitted, unless it only reads.
    pub fn count_statement(&self, kind: StatementType) {
        if kind != StatementType::SelectStatement {
            self.count_change();
        }
    }

    /// Counts a change the client made without a statement of its own: a view it registered for
    /// a Python object.
    pub fn count_change(&self) {
        self.catalog_version.fetch_add(1, Ordering::SeqCst);
    }

    /// `subject` is the name the object was registered under, a view's or a variable's, or empty.
    pub fn register(&self, name: &str, table: TableRef, subject: &str) -> Result<()> {
        let mut names = self.names();
        if names.sources.contains_key(name) {
            return Err(Error::internal(format!(
                "Source name \"{name}\" registered twice"
            )));
        }
        let entry = Entry {
            table,
            subject: subject.to_owned(),
        };
        names.sources.insert(name.to_owned(), entry);
        Ok(())
    }

    /// The removed table, for the caller to drop outside the lock: it can own Python objects.
    pub fn unregister(&self, name: &str) -> Option<TableRef> {
        let mut names = self.names();
        let Entry { table, subject } = names.sources.remove(name)?;
        let released = Released {
            kind: source_kind(&table),
            subject,
        };
        if names.released.insert(name.to_owned(), released).is_none() {
            names.released_order.push_back(name.to_owned());
            if names.released_order.len() > RELEASED_MEMORY
                && let Some(oldest) = names.released_order.pop_front()
            {
                names.released.remove(&oldest);
            }
        }
        Some(table)
    }

    pub fn lookup(&self, name: &str) -> Option<TableRef> {
        self.names().sources.get(name).map(|entry| entry.table.clone())
    }

    /// Fails for a name this registry held and released, saying what was registered under it; a
    /// name it never held is left to the catalog's own error.
    pub fn check_released(&self, name: &str) -> Result<()> {
        let Some(gone) = self.names().released.get(name).cloned() else {
            return Ok(());
        };
        let what = if gone.subject.is_empty() {
            format!("{} that was released", gone.kind)
        } else {
            format!(
                "{} registered as \"{}\", which was released",
                gone.kind, gone.subject
            )
        };
        Err(Error::invalid_input(format!(
            "This query reads {what}. A Python object stays in its database's registry only while the relation or view that registered it is alive; keep that alive, or register the object again."
        )))
    }

    fn names(&self) -> std::sync::MutexGuard<'_, Names> {
        self.names.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

pub fn random_token() -> String {
    use std::fmt::Write as _;
    use std::hash::{BuildHasher, Hasher, RandomState};
    let mut token = String::new();
    while token.len() < 12 {
        let mut hasher = RandomState::new().build_hasher();
        hasher.write_u64(u64::from(std::process::id()));
        let _ = write!(token, "{:016x}", hasher.finish());
    }
    token.truncate(12);
    token
}

/// The kind of object an entry reads, in the words an error shows a user.
fn source_kind(table: &TableRef) -> &'static str {
    match &table.kind {
        TableRefKind::Subquery { .. } => "a relation",
        TableRefKind::ColumnData(_) => "a materialized result",
        TableRefKind::TableFunction(function) => match function_name(&function.function) {
            Some(b"pandas_scan") => "a pandas DataFrame or NumPy array",
            Some(b"python_arrow_scan" | b"scan_arrow_ipc") => "an Arrow object",
            Some(b"python_map_function") => "a map() result",
            _ => "a Python object",
        },
        _ => "a Python object",
    }
}

fn function_name(call: &ParsedExpression) -> Option<&[u8]> {
    match &call.kind {
        ParsedExpressionKind::Function(function) => Some(function.function_name().as_ref()),
        _ => None,
    }
}
