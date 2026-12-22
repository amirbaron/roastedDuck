//! The columns of a view (DuckDB's `ViewColumnInfo` and the bind state of `ViewCatalogEntry`).

use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::thread::ThreadId;

use roastedduck_ast::CreateViewInfo;
use roastedduck_common::{ByteString, Error, Result};
use roastedduck_types::LogicalType;

/// The result types and names of a view's query, one of each per column.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ViewColumnInfo {
    pub types: Vec<LogicalType>,
    pub names: Vec<ByteString>,
}

/// The columns a view was last bound to. A view stored without them (a built-in one, or one
/// created `WITH (DEFER_BINDING)`) is unbound until something asks for its columns.
#[derive(Debug, Default)]
pub struct ViewColumns {
    bound: RwLock<Option<Arc<ViewColumnInfo>>>,
    /// The threads binding the view now: a view that needs its own columns cannot be bound.
    binding: Mutex<Vec<ThreadId>>,
}

impl Clone for ViewColumns {
    fn clone(&self) -> Self {
        Self {
            bound: RwLock::new(self.get()),
            binding: Mutex::default(),
        }
    }
}

impl ViewColumns {
    /// The columns stored in a `CREATE VIEW` (`ViewCatalogEntry::Initialize`).
    pub fn from_info(info: &CreateViewInfo) -> Result<Self> {
        if info.types.is_empty() {
            return Ok(Self::default());
        }
        // DuckDB v0.9.2 and below stored the names as the aliases.
        let names = if info.names.is_empty() {
            &info.aliases
        } else {
            &info.names
        };
        if info.types.len() != names.len() {
            return Err(Error::invalid_input(roastedduck_common::byte_format!(
                "Error creating view \"{}\" - view types / names size mismatch ({} types, {} names)",
                info.view_name,
                info.types.len(),
                names.len()
            )));
        }
        let columns = Self::default();
        columns.set(ViewColumnInfo {
            types: info.types.clone(),
            names: names.clone(),
        });
        Ok(columns)
    }

    /// The columns, if the view is bound.
    pub fn get(&self) -> Option<Arc<ViewColumnInfo>> {
        self.bound.read().unwrap_or_else(PoisonError::into_inner).clone()
    }

    fn set(&self, columns: ViewColumnInfo) {
        *self.bound.write().unwrap_or_else(PoisonError::into_inner) = Some(Arc::new(columns));
    }

    /// Keeps the columns a query that read the view bound it to (`UpdateBinding`): they
    /// change with the tables and files the view reads.
    pub fn update(&self, types: &[LogicalType], names: &[ByteString]) {
        if self
            .get()
            .is_none_or(|columns| columns.types != types || columns.names != names)
        {
            self.set(ViewColumnInfo {
                types: types.to_vec(),
                names: names.to_vec(),
            });
        }
    }

    /// Binds view `name` with `bind` and keeps its columns.
    pub fn bind(
        &self,
        name: &[u8],
        bind: impl FnOnce() -> Result<ViewColumnInfo>,
    ) -> Result<Arc<ViewColumnInfo>> {
        let _guard = BindingGuard::new(&self.binding).ok_or_else(|| {
            Error::invalid_input(roastedduck_common::byte_format!(
                "View \"{name}\" was requested to be bound but this thread is already binding that view - this likely \
                 means the view was attempted to be bound recursively"
            ))
        })?;
        self.set(bind()?);
        self.get()
            .ok_or_else(|| Error::internal("view bound without columns"))
    }
}

/// Marks the current thread as binding a view.
struct BindingGuard<'a>(&'a Mutex<Vec<ThreadId>>);

impl<'a> BindingGuard<'a> {
    /// `None` if this thread is binding the view already.
    fn new(threads: &'a Mutex<Vec<ThreadId>>) -> Option<Self> {
        let current = std::thread::current().id();
        let mut binding = threads.lock().unwrap_or_else(PoisonError::into_inner);
        if binding.contains(&current) {
            return None;
        }
        binding.push(current);
        Some(Self(threads))
    }
}

impl Drop for BindingGuard<'_> {
    fn drop(&mut self) {
        let current = std::thread::current().id();
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|thread| *thread != current);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn one_column() -> ViewColumnInfo {
        ViewColumnInfo {
            types: vec![LogicalType::INTEGER],
            names: vec!["i".into()],
        }
    }

    #[test]
    fn binding_keeps_the_columns() {
        let columns = ViewColumns::default();
        assert!(columns.get().is_none());
        assert_eq!(*columns.bind(b"v", || Ok(one_column())).unwrap(), one_column());
        assert_eq!(columns.clone().get(), columns.get());
        // A failed bind keeps the previous columns.
        assert!(columns.bind(b"v", || Err(Error::binder("gone"))).is_err());
        assert_eq!(columns.get().as_deref(), Some(&one_column()));
    }

    #[test]
    fn a_view_cannot_need_its_own_columns() {
        let columns = ViewColumns::default();
        let error = columns
            .bind(b"v", || {
                columns.bind(b"v", || Ok(one_column()))?;
                Ok(one_column())
            })
            .unwrap_err();
        assert!(error.to_string().contains("already binding that view"), "{error}");
        assert!(columns.bind(b"v", || Ok(one_column())).is_ok());
    }
}
