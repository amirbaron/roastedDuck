//! Raw row access: row pointers, validity bits and unaligned loads/stores.
//!
//! Everything here is `unsafe` at the boundary: callers guarantee that row pointers
//! point into pinned blocks laid out per the [`crate::TupleDataLayout`] in use.

/// The address of a row in a pinned block (DuckDB's `data_ptr_t` row locations).
///
/// Row pointers are plain values; dereferencing them is up to the row-format code, which
/// keeps the blocks pinned while their rows are in use. Hash tables store them as-is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(transparent)]
pub struct RowPtr(*mut u8);

// SAFETY: a row pointer is an address; synchronisation of the memory behind it is the
// responsibility of the code that dereferences it (as with DuckDB's raw row pointers).
unsafe impl Send for RowPtr {}
// SAFETY: see above.
unsafe impl Sync for RowPtr {}

impl Default for RowPtr {
    fn default() -> Self {
        Self::NULL
    }
}

impl RowPtr {
    /// No row.
    pub const NULL: Self = Self(std::ptr::null_mut());

    #[inline]
    pub fn from_ptr(ptr: *mut u8) -> Self {
        Self(ptr)
    }

    #[inline]
    pub fn as_ptr(self) -> *mut u8 {
        self.0
    }

    #[inline]
    pub fn is_null(self) -> bool {
        self.0.is_null()
    }

    /// The address `offset` bytes further.
    #[inline]
    #[must_use]
    pub fn offset(self, offset: usize) -> Self {
        Self(self.0.wrapping_add(offset))
    }
}

/// Loads a `T` from a possibly unaligned address.
///
/// # Safety
/// `ptr` must be valid for reading `size_of::<T>()` bytes holding a valid `T`.
#[inline]
pub(crate) unsafe fn load<T: Copy>(ptr: *const u8) -> T {
    // SAFETY: guaranteed by the caller.
    unsafe { ptr.cast::<T>().read_unaligned() }
}

/// Stores a `T` at a possibly unaligned address.
///
/// # Safety
/// `ptr` must be valid for writing `size_of::<T>()` bytes.
#[inline]
pub(crate) unsafe fn store<T: Copy>(value: T, ptr: *mut u8) {
    // SAFETY: guaranteed by the caller.
    unsafe { ptr.cast::<T>().write_unaligned(value) };
}

/// Whether column `col` of the row at `row` is valid (bit `col` of the validity bytes).
///
/// # Safety
/// `row` must point to a row with at least `col + 1` validity bits.
#[inline]
pub(crate) unsafe fn is_valid(row: *const u8, col: usize) -> bool {
    // SAFETY: guaranteed by the caller.
    unsafe { (*row.add(col / 8) >> (col % 8)) & 1 == 1 }
}

/// Whether the first `count` columns of the row at `row` are valid.
///
/// # Safety
/// `row` must point to a row with at least `count` validity bits.
pub(crate) unsafe fn is_all_valid(row: *const u8, count: usize) -> bool {
    // SAFETY: guaranteed by the caller.
    let (bytes, rest) = unsafe { (std::slice::from_raw_parts(row, count / 8), count / 8 * 8..count) };
    // SAFETY: as above.
    bytes.iter().all(|&byte| byte == u8::MAX) && rest.into_iter().all(|col| unsafe { is_valid(row, col) })
}

/// Marks column `col` of the row at `row` NULL.
///
/// # Safety
/// `row` must point to a writable row with at least `col + 1` validity bits.
#[inline]
pub(crate) unsafe fn set_invalid(row: *mut u8, col: usize) {
    // SAFETY: guaranteed by the caller.
    unsafe { *row.add(col / 8) &= !(1 << (col % 8)) };
}

/// Marks the first `bytes * 8` columns of the row at `row` valid.
///
/// # Safety
/// `row` must be writable for `bytes` bytes.
#[inline]
pub(crate) unsafe fn set_all_valid(row: *mut u8, bytes: usize) {
    // SAFETY: guaranteed by the caller.
    unsafe {
        // Rows rarely have more than 64 columns: one store instead of a `memset` call
        // per row (DuckDB's `InitializeValidityMask`).
        // Other widths up to 16 bytes take two overlapping stores.
        match bytes {
            1 => row.write(0xFF),
            2 => row.cast::<u16>().write_unaligned(u16::MAX),
            3 => {
                row.cast::<u16>().write_unaligned(u16::MAX);
                row.add(1).cast::<u16>().write_unaligned(u16::MAX);
            }
            4 => row.cast::<u32>().write_unaligned(u32::MAX),
            5..=7 => {
                row.cast::<u32>().write_unaligned(u32::MAX);
                row.add(bytes - 4).cast::<u32>().write_unaligned(u32::MAX);
            }
            8 => row.cast::<u64>().write_unaligned(u64::MAX),
            9..=16 => {
                row.cast::<u64>().write_unaligned(u64::MAX);
                row.add(bytes - 8).cast::<u64>().write_unaligned(u64::MAX);
            }
            _ => std::ptr::write_bytes(row, 0xFF, bytes),
        }
    }
}

/// Copies `len` bytes. Short copies (strings, mostly) use two overlapping loads and
/// stores instead of a `memcpy` call (DuckDB's `FastMemcpy`).
///
/// # Safety
/// Both ranges must be valid and must not overlap.
#[inline]
pub(crate) unsafe fn copy(source: *const u8, target: *mut u8, len: usize) {
    // SAFETY (whole function): every access lies within the first `len` bytes of the
    // ranges, which the caller guarantees are valid and disjoint: a head and a tail word
    // of `W` bytes need `W <= len`, and the byte loop stays below `len`.
    unsafe {
        if len > 32 {
            std::ptr::copy_nonoverlapping(source, target, len);
        } else if len >= 16 {
            let head = source.cast::<u128>().read_unaligned();
            let tail = source.add(len - 16).cast::<u128>().read_unaligned();
            target.cast::<u128>().write_unaligned(head);
            target.add(len - 16).cast::<u128>().write_unaligned(tail);
        } else if len >= 8 {
            let head = source.cast::<u64>().read_unaligned();
            let tail = source.add(len - 8).cast::<u64>().read_unaligned();
            target.cast::<u64>().write_unaligned(head);
            target.add(len - 8).cast::<u64>().write_unaligned(tail);
        } else if len >= 4 {
            let head = source.cast::<u32>().read_unaligned();
            let tail = source.add(len - 4).cast::<u32>().read_unaligned();
            target.cast::<u32>().write_unaligned(head);
            target.add(len - 4).cast::<u32>().write_unaligned(tail);
        } else {
            for index in 0..len {
                *target.add(index) = *source.add(index);
            }
        }
    }
}
