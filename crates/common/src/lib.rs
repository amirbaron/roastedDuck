//! Foundations shared by every roastedduck crate.
//!
//! The error model mirrors DuckDB's `ExceptionType` + `ErrorData` so that user-visible
//! error text is byte-identical to the reference engine.

extern crate self as roastedduck_common;

pub mod blob;
pub mod byte_format;
mod byte_string;
pub mod collections;
mod contracted;
mod error;
pub mod glob;
pub mod hash;
mod index;
pub mod json_number;
pub mod libcxx;
pub mod libcxx_sort;
pub mod libstdcxx;
pub mod libstdcxx_sort;
pub mod path;
pub mod platform_order;
pub mod profiling;
mod query_context;
pub mod stack;
pub mod string_util;
pub mod threads;
pub mod tree_renderer;
pub mod utf8;

pub use byte_string::ByteString;
pub use collections::{CaseInsensitiveMap, CaseInsensitiveSet, OrderedMap};
pub use contracted::ContractedMulAdd;
pub use error::{Error, ErrorKind, QueryLocation, Result, os_error_text};
pub use index::{LogicalIndex, PhysicalIndex};
pub use roastedduck_byte_format::{byte_format, byte_write};

/// DuckDB's `idx_t`: the index/count type used throughout the engine.
pub type Idx = u64;

/// DuckDB's `DConstants::INVALID_INDEX`.
pub const INVALID_INDEX: Idx = Idx::MAX;

/// Number of rows processed per vector, identical to DuckDB's `STANDARD_VECTOR_SIZE`.
pub const STANDARD_VECTOR_SIZE: usize = 2048;

/// The DuckDB release this library reproduces (`DUCKDB_VERSION`, `DuckDB::LibraryVersion`).
pub const LIBRARY_VERSION: &str = "v2.0.1";
/// The commit of that release as DuckDB prints it (`DUCKDB_SOURCE_ID`, `DuckDB::SourceID`).
pub const SOURCE_ID: &str = "8d78114e90";
/// `LIBRARY_VERSION` as a C string, for the C API.
pub const LIBRARY_VERSION_C: &std::ffi::CStr = c"v2.0.1";

/// The codename of the release (`DuckDB::ReleaseCodename`).
pub fn release_codename() -> &'static str {
    let version = LIBRARY_VERSION;
    // `VersioningUtils::IsReleaseVersion`: dev releases have no name
    if version.contains("-dev") {
        "Development Version"
    } else if version.starts_with("v1.2.") {
        "Histrionicus"
    } else if version.starts_with("v1.3.") {
        "Ossivalis"
    } else if version.starts_with("v1.4.") {
        "Andium"
    } else if version.starts_with("v1.5.") {
        "Variegata"
    } else if version.starts_with("v2.0.") {
        "Cyanoptera"
    } else {
        "Unknown Version"
    }
}

/// Process soft limit on concurrently open files, when the OS exposes it.
pub fn file_descriptor_limit() -> Option<u64> {
    #[cfg(unix)]
    {
        let mut limit = std::mem::MaybeUninit::<libc::rlimit>::uninit();
        // SAFETY: getrlimit writes one rlimit on success and retains no pointer.
        if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, limit.as_mut_ptr()) } == 0 {
            // SAFETY: getrlimit just initialized the struct.
            let soft = unsafe { limit.assume_init() }.rlim_cur;
            #[allow(clippy::unnecessary_cast, reason = "rlim_t can be narrower than u64")]
            return (soft != libc::RLIM_INFINITY).then_some(soft as u64);
        }
    }
    None
}

/// Local file path at the native OS boundary. POSIX APIs receive `path.c_str()`.
pub fn native_file_path(bytes: &[u8]) -> Result<std::path::PathBuf> {
    let bytes = bytes.split(|byte| *byte == 0).next().unwrap_or_default();
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        Ok(std::path::PathBuf::from(std::ffi::OsStr::from_bytes(bytes)))
    }
    #[cfg(not(unix))]
    {
        Ok(std::str::from_utf8(bytes)
            .map_err(|_| Error::invalid_input("Invalid UTF-8 in filesystem path"))?
            .into())
    }
}
