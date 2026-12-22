//! `http://` and `https://` paths (`HTTPFileSystem`).
use std::sync::Arc;

use roastedduck_common::{ByteString, Error, Result};
use roastedduck_function::registered_files::{FileHandle, FileSystem, OpenFlags};

use crate::file::{self, Plain};
use crate::io_error;
use crate::parameters::Parameters;

/// `open_with_flags` of the HTTP filesystems. Database files are read through it; they
/// are opened for parallel access, which skips the handle's read buffer.
pub(crate) fn open_with_flags(
    filesystem: &dyn FileSystem,
    path: &[u8],
    flags: OpenFlags,
) -> Result<Arc<dyn FileHandle>> {
    if !flags.write {
        filesystem.open_read_direct(path)
    } else if flags.create && flags.truncate && !flags.read {
        filesystem.open(path, true)
    } else {
        Err(Error::not_implemented(
            "Registered filesystem does not support the requested file open flags",
        ))
    }
}

/// What was opened, or `None` if the server says that there is no such file.
pub(crate) fn unless_missing<T>(opened: Result<T>) -> Result<Option<T>> {
    match opened {
        Err(error) if error.extra_info_value("status_code") == Some(b"404") => Ok(None),
        opened => opened.map(Some),
    }
}

/// Register one instance per database with the existing filesystem registry.
#[derive(Debug, Default)]
pub struct HttpFileSystem;

impl HttpFileSystem {
    fn open_file(path: &[u8], buffered: bool) -> Result<Arc<dyn FileHandle>> {
        let path = std::str::from_utf8(path).map_err(io_error)?;
        let service = Plain::new(path, path.to_owned(), Parameters::current(path)?);
        file::open("HTTPFileSystem", path, Arc::new(service), buffered)
    }
}

impl FileSystem for HttpFileSystem {
    fn name(&self) -> &'static str {
        "HTTPFileSystem"
    }
    fn is_remote(&self) -> bool {
        true
    }
    fn handles(&self, path: &[u8]) -> bool {
        path.starts_with(b"http://") || path.starts_with(b"https://")
    }
    fn open(&self, path: &[u8], write: bool) -> Result<Arc<dyn FileHandle>> {
        if write {
            return Err(Error::not_implemented("Writing to HTTP files not implemented"));
        }
        Self::open_file(path, true)
    }
    fn open_read_direct(&self, path: &[u8]) -> Result<Arc<dyn FileHandle>> {
        Self::open_file(path, false)
    }
    fn open_with_flags(&self, path: &[u8], flags: OpenFlags) -> Result<Arc<dyn FileHandle>> {
        open_with_flags(self, path, flags)
    }
    fn open_if_exists(&self, path: &[u8], flags: OpenFlags) -> Result<Option<Arc<dyn FileHandle>>> {
        unless_missing(self.open_with_flags(path, flags))
    }
    fn glob(&self, path: &[u8]) -> Result<Vec<ByteString>> {
        let allow = roastedduck_function::file_system::opener()
            .and_then(|c| c.settings())
            .and_then(|s| s.current_setting("allow_asterisks_in_http_paths").ok())
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if path.contains(&b'*') && !allow {
            return Err(Error::invalid_input(
                "Globs (`*`) for generic HTTP file is are not supported.\nConsider `SET allow_asterisks_in_http_paths = true;` to allow this behaviour",
            ));
        }
        Ok(vec![path.into()])
    }
    fn is_file(&self, path: &[u8]) -> Result<bool> {
        // HTTPFileSystem::FileExists catches failed probes. In particular a
        // presigned database URL does not authorize its optional WAL sidecar.
        Ok(self.open(path, false).is_ok())
    }
    fn is_dir(&self, _: &[u8]) -> Result<bool> {
        Ok(false)
    }
    fn mkdir(&self, _: &[u8]) -> Result<()> {
        Err(Error::not_implemented("HTTP directories are not supported"))
    }
    fn remove(&self, _: &[u8]) -> Result<()> {
        Err(Error::not_implemented("Removing HTTP files is not supported"))
    }
    fn rename(&self, _: &[u8], _: &[u8]) -> Result<()> {
        Err(Error::not_implemented("Moving HTTP files is not supported"))
    }
}
