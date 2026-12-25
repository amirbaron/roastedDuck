//! What opening a file found out, so that the next one needs no request (`HTTPMetadataCache`):
//! for the statement, or for the database with `enable_http_metadata_cache`.
use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use roastedduck_function::external_file_cache::Freshness;

use crate::file::Version;

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Entry {
    pub size: u64,
    /// Microseconds since the epoch.
    pub modified: i64,
    pub etag: String,
    pub version: Option<Version>,
    /// The region of the bucket, if the server had to say it.
    pub region: Option<String>,
    pub freshness: Option<Freshness>,
}

#[derive(Debug, Default)]
struct Entries(Mutex<HashMap<String, Entry>>);

impl Entries {
    fn lock(&self) -> MutexGuard<'_, HashMap<String, Entry>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Cache {
    entries: Arc<Entries>,
    /// Whether the user asked for a cache that outlives statements. It keeps entries whatever
    /// the caching headers of the server say.
    shared: bool,
}

const KEY: &str = "httpfs.metadata_cache";

impl Cache {
    /// The metadata that the listings of this statement came with.
    pub(crate) fn listing() -> Option<Self> {
        let client = roastedduck_function::file_system::opener()?;
        let entries = client
            .query_cache()
            .get_or_insert_with("httpfs.listing_metadata", Entries::default);
        Some(Self {
            entries,
            shared: true,
        })
    }

    pub(crate) fn current() -> Option<Self> {
        let client = roastedduck_function::file_system::opener()?;
        let shared = client
            .settings()
            .and_then(|settings| settings.current_setting("enable_http_metadata_cache").ok())
            .and_then(|value| value.as_bool())
            .unwrap_or(false);
        let objects = if shared {
            client.object_cache()?
        } else {
            client.query_cache()
        };
        let entries = objects.get_or_insert_with(KEY, Entries::default);
        Some(Self { entries, shared })
    }

    /// Forgets `path` in the cache of the database: the file has changed.
    pub(crate) fn erase_shared(path: &str) {
        let entries = roastedduck_function::file_system::opener()
            .and_then(|client| client.object_cache())
            .and_then(|objects| objects.get::<Entries>(KEY));
        if let Some(entries) = entries {
            entries.lock().remove(path);
        }
    }

    /// Forgets `path`, which is about to be written.
    pub(crate) fn erase(path: &str) {
        for cache in [Self::listing(), Self::current()].into_iter().flatten() {
            cache.entries.lock().remove(path);
        }
    }

    pub(crate) fn find(&self, path: &str) -> Option<Entry> {
        let mut entries = self.entries.lock();
        let entry = entries.get(path)?;
        if !self.shared && entry.freshness.is_some_and(Freshness::is_over) {
            entries.remove(path);
            return None;
        }
        Some(entry.clone())
    }

    pub(crate) fn insert(&self, path: &str, entry: Entry) {
        if self.shared || !entry.freshness.is_some_and(Freshness::is_over) {
            self.entries.lock().insert(path.to_owned(), entry);
        }
    }
}
