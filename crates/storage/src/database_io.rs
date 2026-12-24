//! Local file access modes for native database blocks. WAL files and
//! external formats keep their own handles and access policies.

use std::fs::File;
use std::io;
use std::ptr::NonNull;

use roastedduck_common::{Error, ErrorKind, Result};

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum FileIoMode {
    #[default]
    Buffered,
    Direct,
    Mmap,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct FileIoOptions {
    pub mode: FileIoMode,
    pub mmap_reserve_size: Option<u64>,
}

const DEFAULT_RESERVE: u64 = 256 * 1024 * 1024 * 1024;

/// A shared mapping of a local database. The handle serializes reads,
/// writes and sync with a mutex. No reference into mapped bytes escapes.
#[derive(Debug)]
pub(crate) struct Mapping {
    base: NonNull<u8>,
    len: usize,
    writable: bool,
}

// SAFETY: ownership of a mapping is independent of the creating thread.
// Access through FileHandle requires holding its mapping lock.
unsafe impl Send for Mapping {}

impl Mapping {
    pub(crate) fn open(file: &File, read_only: bool, reserve: Option<u64>) -> io::Result<Self> {
        let initial = file.metadata()?.len();
        let size = if read_only {
            initial
        } else {
            initial.max(reserve.unwrap_or(DEFAULT_RESERVE))
        };
        let len = usize::try_from(size)
            .ok()
            .filter(|&len| len > 0 && isize::try_from(len).is_ok())
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "Invalid mapping size"))?;
        // Elsewhere the file was locked when it was opened.
        #[cfg(not(unix))]
        if read_only {
            file.try_lock_shared()?;
        } else {
            file.try_lock()?;
        }
        if initial < size {
            #[cfg(windows)]
            platform::make_sparse(file)?;
            file.set_len(size)?;
        }
        match platform::map(file, len, !read_only) {
            Ok(base) => Ok(Self {
                base,
                len,
                writable: !read_only,
            }),
            Err(error) => {
                if initial < size {
                    file.set_len(initial)?;
                }
                Err(error)
            }
        }
    }

    pub(crate) fn read(&self, offset: u64, out: &mut [u8]) -> io::Result<()> {
        if offset
            .checked_add(out.len() as u64)
            .is_none_or(|end| end > self.len as u64)
        {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "Read beyond mapped database",
            ));
        }
        // SAFETY: the whole range is inside the live mapping. The output
        // is a separate buffer. In particular it never aliases the map.
        unsafe {
            std::ptr::copy_nonoverlapping(
                self.base.as_ptr().add(offset as usize),
                out.as_mut_ptr(),
                out.len(),
            );
        }
        Ok(())
    }

    pub(crate) fn write(&mut self, path: &[u8], offset: u64, header: &[u8], data: &[u8]) -> Result<()> {
        if !self.writable {
            return Err(Error::new(ErrorKind::Io, "Cannot write to a read-only mapping"));
        }
        let required = offset
            .checked_add(header.len() as u64)
            .and_then(|pos| pos.checked_add(data.len() as u64))
            .ok_or_else(|| Error::new(ErrorKind::Io, "Mapped file offset overflow"))?;
        if required > self.len as u64 {
            return Err(Error::new_bytes(
                ErrorKind::Io,
                roastedduck_common::byte_format!(
                    "Database file \"{path}\" would grow to {required} bytes, which exceeds the memory-mapped reserved size of {} bytes. Re-attach with a larger MMAP_RESERVE_SIZE, or without IO_MODE='MMAP', to allow further growth.",
                    self.len
                ),
            ));
        }
        // SAFETY: both ranges were checked before either copy. The
        // exclusive mapping lock prevents a reader observing a torn block.
        unsafe {
            let dst = self.base.as_ptr().add(offset as usize);
            std::ptr::copy_nonoverlapping(header.as_ptr(), dst, header.len());
            std::ptr::copy_nonoverlapping(data.as_ptr(), dst.add(header.len()), data.len());
        }
        Ok(())
    }

    pub(crate) fn sync(&self) -> io::Result<()> {
        if !self.writable {
            return Ok(());
        }
        platform::sync(self.base, self.len)
    }

    /// Keep the reserved range mapped. On Linux release physical blocks
    /// in the unused suffix without shortening the backing file.
    pub(crate) fn trim(&self, file: &File, offset: u64) {
        if !self.writable || offset >= self.len as u64 {
            return;
        }
        #[cfg(target_os = "linux")]
        {
            use std::os::fd::AsRawFd;
            if let (Ok(start), Ok(count)) = (
                libc::off_t::try_from(offset),
                libc::off_t::try_from(self.len as u64 - offset),
            ) {
                // SAFETY: fd is open and both offsets fit the file. Trimming
                // is optional on filesystems that cannot punch holes.
                unsafe {
                    libc::fallocate(
                        file.as_raw_fd(),
                        libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE,
                        start,
                        count,
                    );
                }
            }
        }
        #[cfg(not(target_os = "linux"))]
        let _ = file;
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        platform::unmap(self.base, self.len);
    }
}

#[cfg(unix)]
mod platform {
    use super::{File, NonNull, io};
    use std::os::fd::AsRawFd;

    pub(super) fn map(file: &File, len: usize, writable: bool) -> io::Result<NonNull<u8>> {
        let protection = libc::PROT_READ | if writable { libc::PROT_WRITE } else { 0 };
        // SAFETY: the file has been extended to len, protection matches
        // its access mode and the kernel chooses the address.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                protection,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        NonNull::new(ptr.cast()).ok_or_else(|| io::Error::other("null database mapping"))
    }

    pub(super) fn sync(base: NonNull<u8>, len: usize) -> io::Result<()> {
        // SAFETY: this is a live mapping held by the caller.
        if unsafe { libc::msync(base.as_ptr().cast(), len, libc::MS_SYNC) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub(super) fn unmap(base: NonNull<u8>, len: usize) {
        // SAFETY: the unique owner is being dropped and no views survive.
        unsafe { libc::munmap(base.as_ptr().cast(), len) };
    }
}

#[cfg(windows)]
mod platform {
    use super::{File, NonNull, io};
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::IO::DeviceIoControl;
    use windows_sys::Win32::System::Ioctl::FSCTL_SET_SPARSE;
    use windows_sys::Win32::System::Memory::{
        CreateFileMappingW, FILE_MAP_READ, FILE_MAP_WRITE, FlushViewOfFile, MEMORY_MAPPED_VIEW_ADDRESS,
        MapViewOfFile, PAGE_READONLY, PAGE_READWRITE, UnmapViewOfFile,
    };

    pub(super) fn make_sparse(file: &File) -> io::Result<()> {
        let mut written = 0;
        // SAFETY: FSCTL_SET_SPARSE needs no input or output buffer.
        let ok = unsafe {
            DeviceIoControl(
                file.as_raw_handle(),
                FSCTL_SET_SPARSE,
                std::ptr::null(),
                0,
                std::ptr::null_mut(),
                0,
                &mut written,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub(super) fn map(file: &File, len: usize, writable: bool) -> io::Result<NonNull<u8>> {
        let (protection, access) = if writable {
            (PAGE_READWRITE, FILE_MAP_WRITE)
        } else {
            (PAGE_READONLY, FILE_MAP_READ)
        };
        // SAFETY: use the open file's length and no optional name or security attributes.
        let mapping = unsafe {
            CreateFileMappingW(
                file.as_raw_handle(),
                std::ptr::null(),
                protection,
                0,
                0,
                std::ptr::null(),
            )
        };
        if mapping.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: mapping is valid. A successful view owns its lifetime
        // independently of the mapping object handle.
        let view = unsafe { MapViewOfFile(mapping, access, 0, 0, len) };
        let result = NonNull::new(view.Value.cast()).ok_or_else(io::Error::last_os_error);
        // SAFETY: we own this handle and release it exactly once.
        unsafe { CloseHandle(mapping) };
        result
    }

    pub(super) fn sync(base: NonNull<u8>, len: usize) -> io::Result<()> {
        // SAFETY: the mapping covers len bytes for this entire call.
        if unsafe { FlushViewOfFile(base.as_ptr().cast(), len) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub(super) fn unmap(base: NonNull<u8>, _len: usize) {
        // SAFETY: the unique owner is being dropped and no views survive.
        unsafe {
            UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS {
                Value: base.as_ptr().cast(),
            })
        };
    }
}

#[cfg(not(any(unix, windows)))]
mod platform {
    use super::{File, NonNull, io};

    pub(super) fn map(_: &File, _: usize, _: bool) -> io::Result<NonNull<u8>> {
        Err(io::Error::new(io::ErrorKind::Unsupported, "MMAP is unavailable"))
    }
    pub(super) fn sync(_: NonNull<u8>, _: usize) -> io::Result<()> {
        Ok(())
    }
    pub(super) fn unmap(_: NonNull<u8>, _: usize) {}
}

/// Direct handles require sector-aligned buffers and offsets on Linux
/// and Windows. Database blocks start on 4 KiB boundaries, but a magic
/// byte probe and the checksum prefix need not be aligned.
#[cfg(any(target_os = "linux", target_os = "android", target_os = "freebsd", windows))]
pub(crate) mod direct {
    use super::{File, io};
    const ALIGNMENT: usize = 4096;

    fn aligned(data: &mut [u8], count: usize) -> &mut [u8] {
        let start = data.as_ptr().align_offset(ALIGNMENT);
        &mut data[start..start + count]
    }

    pub(crate) fn read(file: &File, offset: u64, out: &mut [u8]) -> io::Result<()> {
        let prefix = offset as usize % ALIGNMENT;
        let count = (prefix + out.len()).next_multiple_of(ALIGNMENT);
        let mut storage = vec![0; count + ALIGNMENT];
        let buffer = aligned(&mut storage, count);
        let start = offset - prefix as u64;
        #[cfg(unix)]
        let read = std::os::unix::fs::FileExt::read_at(file, buffer, start)?;
        #[cfg(windows)]
        let read = std::os::windows::fs::FileExt::seek_read(file, buffer, start)?;
        if read < prefix + out.len() {
            return Err(io::Error::from(io::ErrorKind::UnexpectedEof));
        }
        out.copy_from_slice(&buffer[prefix..prefix + out.len()]);
        Ok(())
    }

    pub(crate) fn write(file: &File, offset: u64, header: &[u8], data: &[u8]) -> io::Result<()> {
        let count = header.len() + data.len();
        if !count.is_multiple_of(ALIGNMENT) || !offset.is_multiple_of(ALIGNMENT as u64) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Unaligned direct database write",
            ));
        }
        let mut storage = vec![0; count + ALIGNMENT];
        let buffer = aligned(&mut storage, count);
        buffer[..header.len()].copy_from_slice(header);
        buffer[header.len()..].copy_from_slice(data);
        #[cfg(unix)]
        let written = std::os::unix::fs::FileExt::write_at(file, buffer, offset)?;
        #[cfg(windows)]
        let written = std::os::windows::fs::FileExt::seek_write(file, buffer, offset)?;
        if written != count {
            return Err(io::Error::from(io::ErrorKind::WriteZero));
        }
        Ok(())
    }
}

#[cfg(all(test, any(unix, windows)))]
mod tests {
    use super::*;

    #[test]
    fn reserve_bounds_protect_the_last_bytes_and_read_only_reopen() -> io::Result<()> {
        let path = std::env::temp_dir().join(format!("native-map-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        {
            let file = File::create_new(&path)?;
            let mut map = Mapping::open(&file, false, Some(16384))?;
            assert_eq!(file.metadata()?.len(), 16384);
            map.write(b"m", 16380, &[1, 2], &[3, 4])
                .map_err(io::Error::other)?;
            let error = map
                .write(b"m", 16380, &[9, 9], &[9, 9, 9])
                .expect_err("past reserve");
            assert!(
                error
                    .to_string()
                    .contains("exceeds the memory-mapped reserved size")
            );
            assert!(map.write(b"m", u64::MAX, &[], &[9]).is_err());
            map.sync()?;
        }
        {
            let file = File::open(&path)?;
            let mut map = Mapping::open(&file, true, Some(32768))?;
            assert_eq!(map.len, 16384);
            let mut last = [0; 4];
            map.read(16380, &mut last)?;
            assert_eq!(last, [1, 2, 3, 4]);
            assert!(map.read(16381, &mut last).is_err());
            assert!(map.read(u64::MAX, &mut last).is_err());
            assert!(map.write(b"m", 0, &[], &[1]).is_err());
        }
        std::fs::remove_file(path)
    }
}
