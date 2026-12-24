//! Locks that keep other processes off a file, DuckDB's too (`TryAcquireFileLock`).
//!
//! They are POSIX record locks, as DuckDB's: they do not stop a second open in this process, and
//! the process loses them as soon as it closes any descriptor of the file. [`LockedFile`] takes
//! care of that among the handles of database files.

use std::collections::BTreeMap;
use std::fs::{File, Metadata};
use std::io::Seek as _;
use std::mem::ManuallyDrop;
use std::ops::{Deref, DerefMut};
use std::path::Path;
use std::sync::{Mutex, MutexGuard, PoisonError};

use crate::{Error, ErrorKind, Result, byte_format, os_error_text};

/// DuckDB's `FileLockType`, without `NO_LOCK`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileLock {
    /// Shared with other readers.
    Read,
    /// Excludes every other process.
    Write,
}

/// How a file is open. A handle can stand in for another one that is open in the same way.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Access {
    pub read: bool,
    pub write: bool,
    /// Without the cache of the operating system.
    pub direct: bool,
}

/// An open file, which may be locked. While the process has a locked handle of the same file,
/// closing another one is put off, as it would give up the lock.
#[derive(Debug)]
pub struct LockedFile {
    /// Taken only when dropped.
    file: ManuallyDrop<File>,
    /// The file it is, unless that does not matter.
    id: Option<FileId>,
    access: Access,
    locked: bool,
}

/// The device and the number of a file.
type FileId = (u64, u64);

/// The handles of a file that is locked.
#[derive(Debug, Default)]
struct Handles {
    /// How many locked handles are open.
    locked: usize,
    /// Those to close with the last locked one, unless they are needed again.
    closed: Vec<(Access, File)>,
}

/// The files this process has locked. Files are locked and closed only while it is held.
static LOCKED: Mutex<BTreeMap<FileId, Handles>> = Mutex::new(BTreeMap::new());

fn locked_files() -> MutexGuard<'static, BTreeMap<FileId, Handles>> {
    LOCKED.lock().unwrap_or_else(PoisonError::into_inner)
}

impl LockedFile {
    /// Opens the file at `native`, which errors call `path`, and locks it if `lock` is given (see
    /// [`lock_file`]). `open` opens it for `access`, unless a handle is left whose closing was put
    /// off.
    pub fn open(
        native: &Path,
        path: impl AsRef<[u8]>,
        access: Access,
        lock: Option<FileLock>,
        open: impl FnOnce() -> std::io::Result<File>,
    ) -> std::io::Result<Self> {
        let (file, reused) = match left_open(native, access) {
            Some(file) => (file, true),
            None => (open()?, false),
        };
        let mut file = Self {
            id: file.metadata().ok().and_then(|metadata| file_id(&metadata)),
            file: ManuallyDrop::new(file),
            access,
            locked: false,
        };
        if reused {
            file.rewind()?;
        }
        if let Some(lock) = lock {
            file.lock(path, lock).map_err(std::io::Error::other)?;
        }
        Ok(file)
    }

    fn lock(&mut self, path: impl AsRef<[u8]>, lock: FileLock) -> Result<()> {
        let mut files = locked_files();
        lock_file(&self.file, path, lock)?;
        if let Some(id) = self.id {
            files.entry(id).or_default().locked += 1;
            self.locked = true;
        }
        Ok(())
    }
}

/// Takes a handle of the file at `path` that is open for `access` and not in use any more.
fn left_open(path: &Path, access: Access) -> Option<File> {
    let id = file_id(&std::fs::metadata(path).ok()?)?;
    let mut files = locked_files();
    let closed = &mut files.get_mut(&id)?.closed;
    let index = closed.iter().position(|(other, _)| *other == access)?;
    Some(closed.swap_remove(index).1)
}

/// A file that is never locked, nor opened elsewhere to be locked.
impl From<File> for LockedFile {
    fn from(file: File) -> Self {
        Self {
            file: ManuallyDrop::new(file),
            id: None,
            access: Access {
                read: false,
                write: false,
                direct: false,
            },
            locked: false,
        }
    }
}

impl Deref for LockedFile {
    type Target = File;

    fn deref(&self) -> &File {
        &self.file
    }
}

impl DerefMut for LockedFile {
    fn deref_mut(&mut self) -> &mut File {
        &mut self.file
    }
}

impl Drop for LockedFile {
    fn drop(&mut self) {
        // SAFETY: the file is taken only here, and not used afterwards.
        let file = unsafe { ManuallyDrop::take(&mut self.file) };
        let Some(id) = self.id else {
            return;
        };
        let mut files = locked_files();
        let Some(handles) = files.get_mut(&id) else {
            // Before another thread can lock it.
            drop(file);
            return;
        };
        handles.closed.push((self.access, file));
        if self.locked {
            handles.locked -= 1;
            if handles.locked == 0 {
                files.remove(&id);
            }
        }
    }
}

#[cfg(unix)]
fn file_id(metadata: &Metadata) -> Option<FileId> {
    use std::os::unix::fs::MetadataExt;
    Some((metadata.dev(), metadata.ino()))
}

#[cfg(not(unix))]
fn file_id(_: &Metadata) -> Option<FileId> {
    None
}

/// Creates the file at `native`, which errors call `path`, for writing, and locks it if `lock` is
/// given. A file that is there is emptied once it is locked, so another process still writing to it
/// keeps its content.
pub fn create(native: impl AsRef<Path>, path: impl AsRef<[u8]>, lock: Option<FileLock>) -> Result<File> {
    let path = path.as_ref();
    let error = |error: std::io::Error| {
        Error::new_bytes(
            ErrorKind::Io,
            byte_format!("Cannot open file \"{path}\": {}", os_error_text(&error)),
        )
    };
    let file = File::options()
        .write(true)
        .create(true)
        .truncate(false)
        .open(native)
        .map_err(error)?;
    if let Some(lock) = lock {
        lock_file(&file, path, lock)?;
    }
    truncate(&file).map_err(error)?;
    Ok(file)
}

/// Empties `file` unless it is a device or a pipe.
pub fn truncate(file: &File) -> std::io::Result<()> {
    if file.metadata()?.is_file() {
        file.set_len(0)?;
    }
    Ok(())
}

/// Locks `file`, which errors call `path`, until it is closed. Fails at once if another process
/// holds a conflicting lock.
#[cfg(unix)]
pub fn lock_file(file: &File, path: impl AsRef<[u8]>, lock: FileLock) -> Result<()> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::FileTypeExt;

    let path = path.as_ref();
    let fd = file.as_raw_fd();
    let kind = file
        .metadata()
        .map_err(|error| {
            Error::new_bytes(
                ErrorKind::Io,
                byte_format!(
                    "Failed to get stats for file \"{path}\": {}",
                    os_error_text(&error)
                ),
            )
        })?
        .file_type();
    if kind.is_fifo() || kind.is_socket() {
        return Ok(());
    }
    let kind = match lock {
        FileLock::Read => libc::F_RDLCK,
        FileLock::Write => libc::F_WRLCK,
    };
    let Err(error) = record_lock(fd, libc::F_SETLK, kind) else {
        return Ok(());
    };
    let mut reason = if error.raw_os_error() == Some(libc::ENOTSUP) {
        if lock == FileLock::Read {
            return Ok(());
        }
        "File locks are not supported for this file system, cannot open the file in read-write mode. \
         Try opening the file in read-only mode"
            .to_owned()
    } else {
        let mut reason = match record_lock(fd, libc::F_GETLK, kind) {
            Err(error) => os_error_text(&error),
            // Given up in the meantime.
            Ok(holder) if i32::from(holder.l_type) == i32::from(libc::F_UNLCK) => String::new(),
            Ok(holder) => process_description(holder.l_pid)
                .map(|process| format!("Conflicting lock is held in {process}"))
                .unwrap_or_default(),
        };
        if lock == FileLock::Write && record_lock(fd, libc::F_SETLK, libc::F_RDLCK).is_ok() {
            reason += ". However, you would be able to open this database in read-only mode, e.g. by \
                       using the -readonly parameter in the CLI";
        }
        reason
    };
    reason += ". See also https://duckdb.org/docs/current/connect/concurrency";
    let result = Error::new_bytes(
        ErrorKind::Io,
        byte_format!("Could not set lock on file \"{path}\": {reason}"),
    );
    Err(match error.raw_os_error() {
        Some(code) => result.with_extra_info("errno", code.to_string()),
        None => result,
    })
}

/// Other systems open database files without a lock.
#[cfg(not(unix))]
pub fn lock_file(_: &File, _: impl AsRef<[u8]>, _: FileLock) -> Result<()> {
    Ok(())
}

/// Runs a `fcntl` command for a lock of the whole file, and returns the lock it describes.
#[cfg(unix)]
#[allow(
    clippy::unnecessary_cast,
    clippy::cast_possible_truncation,
    reason = "the constants have another type on each system"
)]
fn record_lock(
    fd: std::os::fd::RawFd,
    command: libc::c_int,
    kind: impl TryInto<libc::c_short>,
) -> std::io::Result<libc::flock> {
    // SAFETY: a zeroed `flock` is a valid one; its zero start and length mean the whole file.
    let mut lock: libc::flock = unsafe { std::mem::zeroed() };
    lock.l_type = kind
        .try_into()
        .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
    lock.l_whence = libc::SEEK_SET as libc::c_short;
    // SAFETY: both commands take a pointer to a `flock`, which outlives the call.
    if unsafe { libc::fcntl(fd, command, std::ptr::from_mut(&mut lock)) } == -1 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(lock)
}

/// `ProcessUtil::GetProcessDescription`: the program, id and user of a process.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn process_description(pid: libc::pid_t) -> Option<String> {
    let (name, owner) = process_name_and_owner(pid);
    let mut description = match name {
        Some(name) => format!("{name} (PID {pid})"),
        None => format!("PID {pid}"),
    };
    if let Some(owner) = owner.and_then(user_name) {
        description += " by user ";
        description += &owner;
    }
    Some(description)
}

#[cfg(all(unix, not(any(target_os = "macos", target_os = "linux"))))]
fn process_description(_: libc::pid_t) -> Option<String> {
    None
}

#[cfg(target_os = "macos")]
fn process_name_and_owner(pid: libc::pid_t) -> (Option<String>, Option<libc::uid_t>) {
    /// `proc_bsdshortinfo` of `sys/proc_info.h`, which `libc` lacks. Unlike `proc_bsdinfo`, it
    /// may be read for the processes of other users.
    #[repr(C)]
    struct ShortInfo {
        ids: [u32; 4],
        command: [u8; 16],
        flags: u32,
        uid: libc::uid_t,
        other_ids: [u32; 5],
        reserved: u32,
    }
    const PROC_PIDT_SHORTBSDINFO: libc::c_int = 13;

    let size = size_of::<ShortInfo>() as libc::c_int;
    let mut info = std::mem::MaybeUninit::<ShortInfo>::uninit();
    // SAFETY: the call writes at most `size` bytes to the buffer.
    let written =
        unsafe { libc::proc_pidinfo(pid, PROC_PIDT_SHORTBSDINFO, 0, info.as_mut_ptr().cast(), size) };
    let (command, owner) = if written == size {
        // SAFETY: the call filled the whole struct.
        let info = unsafe { info.assume_init() };
        let command = info.command.split(|&byte| byte == 0).next().unwrap_or_default();
        (
            Some(String::from_utf8_lossy(command).into_owned()),
            Some(info.uid),
        )
    } else {
        (None, None)
    };
    let mut path = [0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    // SAFETY: the call writes at most the length of the buffer.
    let length = unsafe { libc::proc_pidpath(pid, path.as_mut_ptr().cast(), path.len() as u32) };
    match usize::try_from(length) {
        Ok(length @ 1..) => (Some(String::from_utf8_lossy(&path[..length]).into_owned()), owner),
        _ => (command.filter(|command| !command.is_empty()), owner),
    }
}

#[cfg(target_os = "linux")]
fn process_name_and_owner(pid: libc::pid_t) -> (Option<String>, Option<libc::uid_t>) {
    // The link needs more rights than the command line.
    let name = std::fs::read_link(format!("/proc/{pid}/exe"))
        .map(|program| program.to_string_lossy().into_owned())
        .or_else(|_| {
            std::fs::read(format!("/proc/{pid}/cmdline")).map(|line| {
                let program = line.split(|&byte| byte == 0).next().unwrap_or_default();
                let name = program.rsplit(|&byte| byte == b'/').next().unwrap_or_default();
                String::from_utf8_lossy(name).into_owned()
            })
        })
        .ok()
        .filter(|name| !name.is_empty());
    let owner = std::fs::read_to_string(format!("/proc/{pid}/loginuid"))
        .ok()
        .and_then(|uid| uid.trim().parse().ok());
    (name, owner)
}

/// The name of a user (`getpwuid`).
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn user_name(uid: libc::uid_t) -> Option<String> {
    let mut entry = std::mem::MaybeUninit::<libc::passwd>::uninit();
    let mut buffer = vec![0u8; 16 * 1024];
    let mut found = std::ptr::null_mut();
    // SAFETY: the call writes the entry, its strings into the buffer of the given length, and to
    // `found` either null or the address of the entry.
    let code = unsafe {
        libc::getpwuid_r(
            uid,
            entry.as_mut_ptr(),
            buffer.as_mut_ptr().cast(),
            buffer.len(),
            &raw mut found,
        )
    };
    if code != 0 || found.is_null() {
        return None;
    }
    // SAFETY: the entry was found, so its name is a C string in `buffer`, which is still alive.
    let name = unsafe { std::ffi::CStr::from_ptr(entry.assume_init_ref().pw_name) };
    Some(name.to_string_lossy().into_owned())
}

#[cfg(all(test, unix))]
#[allow(clippy::unwrap_used, reason = "tests")]
mod tests {
    use std::io::Read as _;

    use super::*;

    /// Whether `path` is locked, as another process sees it: `F_GETLK` does not report the locks
    /// of its own process.
    fn is_locked(path: &Path) -> bool {
        // SAFETY: the child only makes system calls before it exits.
        let child = unsafe { libc::fork() };
        if child == 0 {
            let locked = File::options().write(true).open(path).map(|file| {
                use std::os::fd::AsRawFd;
                record_lock(file.as_raw_fd(), libc::F_GETLK, libc::F_WRLCK)
                    .is_ok_and(|lock| i32::from(lock.l_type) != i32::from(libc::F_UNLCK))
            });
            // SAFETY: ends the child at once.
            unsafe { libc::_exit(i32::from(locked.unwrap_or(false))) };
        }
        let mut status = 0;
        // SAFETY: the child is this process's own.
        assert_eq!(unsafe { libc::waitpid(child, &raw mut status, 0) }, child);
        libc::WEXITSTATUS(status) == 1
    }

    #[test]
    fn a_lock_lasts_until_the_last_handle_is_closed() {
        let path = std::env::temp_dir().join(format!("roastedduck-lock-{}", std::process::id()));
        std::fs::write(&path, "content").unwrap();
        let open = |write, lock| {
            let access = Access {
                read: true,
                write,
                direct: false,
            };
            LockedFile::open(&path, "f", access, lock, || {
                File::options().read(true).write(write).open(&path)
            })
            .unwrap()
        };
        let first = open(true, Some(FileLock::Write));
        let second = open(true, Some(FileLock::Write));
        drop(first);
        assert!(is_locked(&path));
        // One that is not locked does not take the lock with it either, and handles that were
        // closed are used again.
        for _ in 0..10 {
            let mut unlocked = open(false, None);
            let mut content = String::new();
            unlocked.read_to_string(&mut content).unwrap();
            assert_eq!(content, "content");
        }
        assert!(is_locked(&path));
        assert_eq!(locked_files().values().next().unwrap().closed.len(), 2);
        let third = open(false, Some(FileLock::Read));
        drop(second);
        assert!(is_locked(&path));
        drop(third);
        assert!(!is_locked(&path));
        assert!(locked_files().is_empty());
        std::fs::remove_file(&path).unwrap();
    }
}
