//! Where a row group keeps its version information (DuckDB's `RowGroup::version_info`,
//! `deletes_pointers` and `deletes_is_loaded`).

use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use roastedduck_common::Result;

use super::row_version_manager::RowVersionManager;
use crate::checkpoint::table_reader::read_deletes;
use crate::metadata::{MetaBlockPointer, MetadataManager};

/// Deletes in the database file.
#[derive(Debug)]
struct StoredDeletes {
    metadata: Arc<MetadataManager>,
    /// The metadata blocks of the deletes, starting with their first one.
    pointers: Vec<MetaBlockPointer>,
}

/// The version information of a row group, shared by the row groups made from it. Deletes
/// stored in the file are read when first needed.
#[derive(Debug, Default)]
pub(super) struct RowVersions {
    loaded: OnceLock<Arc<RowVersionManager>>,
    stored: Option<StoredDeletes>,
    /// Held while the stored deletes are read, so that they are read once.
    load_lock: Mutex<()>,
}

impl RowVersions {
    /// The deletes stored at `pointers`, not read yet.
    pub fn stored(metadata: Arc<MetadataManager>, pointers: Vec<MetaBlockPointer>) -> Self {
        Self {
            stored: (!pointers.is_empty()).then_some(StoredDeletes { metadata, pointers }),
            ..Self::default()
        }
    }

    /// Whether the file has deletes that were not read (`HasUnloadedDeletes`).
    pub fn has_unloaded_deletes(&self) -> bool {
        self.stored.is_some() && self.loaded.get().is_none()
    }

    /// The version information, if any was read or created (`GetVersionInfoIfLoaded`).
    pub fn if_loaded(&self) -> Option<&Arc<RowVersionManager>> {
        self.loaded.get()
    }

    /// The version information, if any row has some; reads the stored deletes
    /// (`GetVersionInfo`).
    pub fn get(&self) -> Result<Option<&Arc<RowVersionManager>>> {
        if let Some(info) = self.loaded.get() {
            return Ok(Some(info));
        }
        let Some(stored) = &self.stored else {
            return Ok(None);
        };
        let _guard = self.load_lock.lock().unwrap_or_else(PoisonError::into_inner);
        if self.loaded.get().is_none() {
            let info = read_deletes(&stored.metadata, stored.pointers[0])?;
            // Only set under the lock: stored deletes are read before anything else here.
            let _ = self.loaded.set(Arc::new(info));
        }
        Ok(self.loaded.get())
    }

    /// The version information, created if no row has any (`GetOrCreateVersionInfo`).
    pub fn get_or_create(&self) -> Result<&Arc<RowVersionManager>> {
        self.get()?;
        Ok(self.loaded.get_or_init(Arc::default))
    }

    /// The metadata blocks of the stored deletes, when they were not read.
    pub fn unloaded_pointers(&self) -> Option<&[MetaBlockPointer]> {
        self.stored
            .as_ref()
            .filter(|_| self.has_unloaded_deletes())
            .map(|stored| stored.pointers.as_slice())
    }
}
