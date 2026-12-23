//! Which process and instance a temporary file belongs to (DuckDB's `TemporaryFileOwner`).
//!
//! Every temporary file is named `duckdb_temp_<pid>_<instance>_…`, so instances sharing a
//! `temp_directory` stay off each other's files. An empty marker file,
//! `duckdb_temp_<pid>_<instance>_owner`, claims the name for as long as an instance uses the
//! directory. Files of processes that no longer run are removed by the next one.

use std::collections::{HashMap, HashSet};
use std::fs::OpenOptions;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock, PoisonError};

use roastedduck_common::{Result, os_error_text};

use crate::error::io_error;
use crate::os;

const PREFIX: &str = "duckdb_temp_";

/// The process that created a temporary file, and which instance within that process.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TemporaryFileOwner {
    process: u64,
    instance: u64,
}

impl TemporaryFileOwner {
    /// Claims an unused owner by creating its marker (`ClaimOwner`). Only that step is atomic
    /// against an instance with our process id but another counter: two copies of the library
    /// in one process each count from zero.
    pub(crate) fn claim(directory: &Path) -> Result<Self> {
        static NEXT_INSTANCE: AtomicU64 = AtomicU64::new(0);
        loop {
            let owner = Self {
                process: u64::from(std::process::id()),
                instance: NEXT_INSTANCE.fetch_add(1, Ordering::Relaxed),
            };
            let marker = directory.join(owner.marker_name());
            let Err(error) = OpenOptions::new().write(true).create_new(true).open(&marker) else {
                return Ok(owner);
            };
            // Taken by a live instance or by one that died holding it: either way not ours.
            if !marker.exists() {
                let text = format!(
                    "Cannot open file \"{}\": {}",
                    marker.display(),
                    os_error_text(&error)
                );
                let result = io_error(text);
                return Err(match error.raw_os_error() {
                    Some(code) => result.with_extra_info("errno", code.to_string()),
                    None => result,
                });
            }
        }
    }

    /// The start of the names of this owner's files (`TemporaryFilePrefix`).
    pub(crate) fn file_prefix(self) -> String {
        format!("{PREFIX}{}_{}_", self.process, self.instance)
    }

    /// `TemporaryOwnerMarkerName`.
    fn marker_name(self) -> String {
        self.file_prefix() + "owner"
    }

    /// The owner a file name carries (`TryParseTemporaryFileOwner`). Names of versions that did
    /// not name files after their owner carry none: such a version may still use them.
    fn parse(name: &str) -> Option<Self> {
        let mut parts = name.strip_prefix(PREFIX)?.splitn(3, '_');
        let owner = Self {
            process: parse_decimal(parts.next()?)?,
            instance: parse_decimal(parts.next()?)?,
        };
        parts.next().map(|_| owner)
    }

    /// Removes this owner's files, and its marker last: while it stands, nobody can take our
    /// name and create a file that we would then delete.
    pub(crate) fn remove_files(self, directory: &Path) {
        let marker = directory.join(self.marker_name());
        for (owner, path) in owned_files(directory) {
            if owner == self && path != marker {
                let _ = std::fs::remove_file(path);
            }
        }
        let _ = std::fs::remove_file(marker);
    }
}

/// Only unsigned decimal digits, so that no name of another scheme (a UUID) parses.
fn parse_decimal(text: &str) -> Option<u64> {
    let valid = text.len() <= 19 && text.bytes().all(|byte| byte.is_ascii_digit());
    valid.then(|| text.parse().ok()).flatten()
}

fn owned_files(directory: &Path) -> Vec<(TemporaryFileOwner, PathBuf)> {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
        .filter_map(|entry| {
            let owner = TemporaryFileOwner::parse(entry.file_name().to_str()?)?;
            Some((owner, entry.path()))
        })
        .collect()
}

/// Removes what processes that no longer run left in `directory`, once per process and
/// directory (`SweepAbandonedInstances`). Repeating it per instance would only multiply the
/// chances of misjudging a live process. Failures leave the files to a later process.
pub(crate) fn sweep_abandoned_files(directory: &Path) {
    static SWEPT: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();
    let mut swept = SWEPT
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if !swept.insert(directory.to_path_buf()) {
        return;
    }
    drop(swept);
    let mut running = HashMap::new();
    for (owner, path) in owned_files(directory) {
        let runs = running
            .entry(owner.process)
            .or_insert_with(|| os::process_is_running(owner.process));
        if !*runs {
            let _ = std::fs::remove_file(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_round_trips_through_its_owner() {
        let mut prefixes = HashSet::new();
        for process in 1..64 {
            for instance in 0..64 {
                let owner = TemporaryFileOwner { process, instance };
                let prefix = owner.file_prefix();
                for name in [
                    format!("{prefix}storage_DEFAULT-0.tmp"),
                    format!("{prefix}block-7.block"),
                    owner.marker_name(),
                ] {
                    assert_eq!(TemporaryFileOwner::parse(&name), Some(owner), "{name}");
                }
                prefixes.insert(prefix);
            }
        }
        assert_eq!(prefixes.len(), 63 * 64);
    }

    #[test]
    fn names_that_do_not_carry_an_owner_are_not_claimed() {
        for name in [
            "duckdb_temp_5ee2fed7-f0e1-4e7f-9399-d813d74cee53_storage_DEFAULT-0.tmp",
            "duckdb_temp_storage_DEFAULT-0.tmp",
            "duckdb_temp_block-1.block",
            "duckdb_temp_-1_0_storage_DEFAULT-0.tmp",
            "duckdb_temp_1_ _storage_DEFAULT-0.tmp",
            "duckdb_temp_1_2",
            "duckdb_temp__2_owner",
            "something_else.tmp",
        ] {
            assert_eq!(TemporaryFileOwner::parse(name), None, "{name}");
        }
    }

    #[test]
    fn only_files_of_processes_that_ended_are_swept() {
        let directory = std::env::temp_dir().join(format!("roastedduck-sweep-{}", std::process::id()));
        std::fs::create_dir(&directory).unwrap();
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let ended = child.id();
        child.wait().unwrap();
        let running = std::process::id();
        let abandoned = [
            format!("duckdb_temp_{ended}_0_owner"),
            format!("duckdb_temp_{ended}_0_storage_DEFAULT-0.tmp"),
        ];
        let kept = [
            format!("duckdb_temp_{running}_999999_storage_DEFAULT-0.tmp"),
            "duckdb_temp_1_0_block-4.block".to_owned(),
            "duckdb_temp_storage_DEFAULT-0.tmp".to_owned(),
            "notes.txt".to_owned(),
        ];
        for name in abandoned.iter().chain(&kept) {
            std::fs::write(directory.join(name), b"x").unwrap();
        }
        sweep_abandoned_files(&directory);
        let exists = |name: &String| directory.join(name).exists();
        let (abandoned_left, all_kept) = (abandoned.iter().any(exists), kept.iter().all(exists));
        std::fs::remove_dir_all(&directory).unwrap();
        assert!(!abandoned_left, "files of an ended process stay");
        assert!(all_kept, "a file that may be in use was removed");
    }
}
