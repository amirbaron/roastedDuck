//! The databases a client opened, by path, so that opening a file again shares its database
//! (DuckDB's `DBInstanceCache`).

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use roastedduck_common::{ByteString, Error, ErrorKind, Result};

use crate::database::OpenDatabase;
use crate::{ConfigurationSnapshot, Database};

const IN_MEMORY_PATH: &[u8] = b":memory:";

#[derive(Debug)]
struct Entry {
    database: OpenDatabase,
    configuration: ConfigurationSnapshot,
}

/// One lock per path, so that opening a database blocks only those who ask for the same one.
type Slot = Arc<Mutex<Option<Entry>>>;

#[derive(Debug, Default)]
pub struct InstanceCache {
    slots: Mutex<HashMap<ByteString, Slot>>,
}

impl InstanceCache {
    /// The database at `path` if it is open, or opened now and passed to `on_create`
    /// (`DBInstanceCache::GetOrCreateInstance`). Unnamed in-memory databases are never shared.
    pub fn get_or_create(
        &self,
        path: &[u8],
        configuration: &ConfigurationSnapshot,
        on_create: impl FnOnce(&Database) -> Result<()>,
    ) -> Result<Database> {
        let create = || {
            // A named in-memory database is an in-memory one that the cache shares.
            let path = if path.starts_with(IN_MEMORY_PATH) {
                IN_MEMORY_PATH
            } else {
                path
            };
            let database = Database::open_from_snapshot(path, configuration)?;
            on_create(&database)?;
            Ok(database)
        };
        let Some(key) = cache_key(path) else {
            return create();
        };
        let slot = {
            let mut slots = self.slots.lock().unwrap_or_else(PoisonError::into_inner);
            // Only the cache itself holds the slot of a database that is gone.
            slots.retain(|_, slot| {
                Arc::strong_count(slot) > 1
                    || slot
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .as_ref()
                        .is_some_and(|entry| !entry.database.has_closed())
            });
            Arc::clone(slots.entry(key).or_default())
        };
        let mut slot = slot.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(entry) = &*slot {
            if let Some(database) = entry.database.upgrade() {
                if !entry.configuration.same_settings(configuration)? {
                    return Err(Error::new(
                        ErrorKind::Connection,
                        "Can't open a connection to same database file with a different configuration than \
                         existing connections",
                    ));
                }
                return Ok(database);
            }
            // Another thread is closing it, and the file is free only once that is done.
            while !entry.database.has_closed() {
                std::thread::sleep(Duration::from_micros(100));
            }
            *slot = None;
        }
        let database = create()?;
        *slot = Some(Entry {
            database: database.open_handle(),
            configuration: configuration.clone(),
        });
        Ok(database)
    }
}

/// `GetCacheKey`: the canonical absolute path, in lower case where file systems ignore case;
/// `None` for an unnamed in-memory database.
fn cache_key(path: &[u8]) -> Option<ByteString> {
    if path.is_empty() || path == IN_MEMORY_PATH {
        return None;
    }
    let key = if path.starts_with(IN_MEMORY_PATH) {
        ByteString::from(path)
    } else {
        ByteString::from(canonical_path(path)?.as_os_str().as_encoded_bytes())
    };
    Some(if cfg!(any(target_vendor = "apple", windows)) {
        key.to_ascii_lowercase()
    } else {
        key
    })
}

/// `FileSystem::CanonicalizePath` of an expanded path: links are resolved as far as it exists.
fn canonical_path(path: &[u8]) -> Option<PathBuf> {
    let home = path.strip_prefix(b"~/").zip(std::env::var_os("HOME"));
    let expanded = match home {
        Some((rest, home)) => Path::new(&home).join(roastedduck_common::native_file_path(rest).ok()?),
        None => roastedduck_common::native_file_path(path).ok()?,
    };
    let absolute = std::env::current_dir().unwrap_or_default().join(expanded);
    if let Ok(resolved) = std::fs::canonicalize(&absolute) {
        return Some(resolved);
    }
    let mut lexical = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                lexical.pop();
            }
            other => lexical.push(other),
        }
    }
    let mut missing = Vec::new();
    let mut existing = lexical.as_path();
    loop {
        if let Ok(resolved) = std::fs::canonicalize(existing) {
            return Some(missing.iter().rev().fold(resolved, |path, part| path.join(part)));
        }
        match (existing.parent(), existing.file_name()) {
            (Some(parent), Some(name)) => {
                missing.push(name.to_owned());
                existing = parent;
            }
            _ => return Some(lexical),
        }
    }
}
