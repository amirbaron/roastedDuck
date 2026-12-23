//! Spillable storage shared by compact base updates and transaction undo
//! records. Page references retain the block, but only active readers and
//! writers pin it. No references into the pin escape the page lock.

use std::sync::{Arc, Mutex, PoisonError};

use roastedduck_buffer::{BlockHandle, BufferHandle, BufferManager, MemoryTag};
use roastedduck_common::{Error, Result, STANDARD_VECTOR_SIZE};
use roastedduck_types::{Interval, PhysicalType, StringT};

use super::{UpdateNode, Values};
use crate::compression::primitive::Primitive;

#[derive(Debug)]
struct Page {
    manager: BufferManager,
    block: Arc<BlockHandle>,
    access: Mutex<()>,
}

#[derive(Clone, Debug)]
struct Slot {
    page: Arc<Page>,
    range: std::ops::Range<usize>,
}

impl Slot {
    fn pin(&self) -> Result<UpdatePin> {
        Ok(UpdatePin {
            pin: self.page.manager.pin(&self.page.block)?,
            slot: self.clone(),
        })
    }
}

#[derive(Debug)]
pub(crate) struct UpdatePin {
    slot: Slot,
    pin: BufferHandle,
}

/// The allocation policy of DuckDB's `UndoBufferAllocator`. A compact
/// first record can share a 4 KiB page. Larger pages are evictable.
#[derive(Debug, Default)]
pub(crate) struct UpdatePages {
    head: Option<Arc<Page>>,
    position: usize,
}

impl UpdatePages {
    pub(crate) fn reserve(&mut self, manager: &BufferManager, size: u64) -> Result<UpdatePin> {
        let size = usize::try_from(size).map_err(|_| Error::internal("oversized update record"))?;
        let end = self.position + size;
        if let Some(page) = &self.head
            && end <= page.block.memory_usage() as usize
        {
            let pin = page.manager.pin(&page.block)?;
            if end <= pin.len() {
                let slot = Slot {
                    page: Arc::clone(page),
                    range: self.position..end,
                };
                self.position = end;
                return Ok(UpdatePin { slot, pin });
            }
        }
        let pin = if self.head.is_none() && size <= 4096 {
            let block = manager.register_small_memory(MemoryTag::Transaction, 4096)?;
            manager.pin(&block)?
        } else {
            let capacity = if size <= manager.block_size() {
                manager.block_size()
            } else {
                size.next_power_of_two()
            };
            manager.allocate(MemoryTag::Transaction, capacity, false)?
        };
        let page = Arc::new(Page {
            block: Arc::clone(pin.block()),
            manager: manager.clone(),
            access: Mutex::new(()),
        });
        let slot = Slot {
            page: Arc::clone(&page),
            range: 0..size,
        };
        self.head = Some(page);
        self.position = size;
        Ok(UpdatePin { slot, pin })
    }
}

/// Standalone segments (without a database) use owned nodes. Native
/// storage keeps only a slot and a count between accesses. Long strings
/// already live in the segment heap. Keep their handles in memory so a
/// spill file can never provide a pointer.
#[derive(Debug)]
pub(super) struct StoredNode(Storage);

#[derive(Debug)]
enum Storage {
    Owned(UpdateNode),
    Buffered {
        slot: Slot,
        count: usize,
        strings: Vec<StringT>,
    },
}

impl StoredNode {
    pub(super) fn pin(&self) -> Result<Option<UpdatePin>> {
        match &self.0 {
            Storage::Owned(_) => Ok(None),
            Storage::Buffered { slot, .. } => slot.pin().map(Some),
        }
    }

    pub(super) fn count(&self) -> usize {
        match &self.0 {
            Storage::Owned(node) => node.tuples.len(),
            Storage::Buffered { count, .. } => *count,
        }
    }

    pub(super) fn store(pin: Option<UpdatePin>, node: UpdateNode) -> Self {
        let Some(UpdatePin { slot, pin }) = pin else {
            return Self(Storage::Owned(node));
        };
        let count = node.tuples.len();
        let strings = {
            let _guard = slot.page.access.lock().unwrap_or_else(PoisonError::into_inner);
            // SAFETY: the block is pinned and all access to its contents is
            // through this page under the same exclusive lock.
            let bytes = &mut unsafe { pin.as_mut_slice() }[slot.range.clone()];
            let (ids, values) = bytes.split_at_mut(4 * count);
            for (chunk, id) in ids.as_chunks_mut::<4>().0.iter_mut().zip(node.tuples) {
                u32::from(id).store(chunk);
            }
            write_values(&node.values, values)
        };
        Self(Storage::Buffered { slot, count, strings })
    }

    pub(super) fn load(&self, physical: PhysicalType) -> Result<UpdateNode> {
        match &self.0 {
            Storage::Owned(node) => Ok(node.clone()),
            Storage::Buffered { slot, count, strings } => {
                let pin = slot.page.manager.pin(&slot.page.block)?;
                let _guard = slot.page.access.lock().unwrap_or_else(PoisonError::into_inner);
                // SAFETY: the pin and page lock outlive all reads of bytes.
                let bytes = &unsafe { pin.as_slice() }[slot.range.clone()];
                let (ids, values) = bytes.split_at(4 * count);
                let ids = ids.as_chunks::<4>().0;
                let tuples: Vec<u16> = ids.iter().map(|id| u32::load(id) as u16).collect();
                // All of them, without an early exit, so that the loops vectorise.
                let largest = ids.iter().fold(0, |largest, id| u32::load(id).max(largest));
                let ascending = tuples
                    .windows(2)
                    .fold(true, |ascending, pair| ascending & (pair[0] < pair[1]));
                if largest as usize >= STANDARD_VECTOR_SIZE || !ascending {
                    return Err(Error::new(
                        roastedduck_common::ErrorKind::Io,
                        "Invalid tuple index in temporary update page",
                    ));
                }
                Ok(UpdateNode {
                    tuples,
                    values: read_values(physical, values, *count, strings)?,
                })
            }
        }
    }
}

fn write_values(values: &Values, bytes: &mut [u8]) -> Vec<StringT> {
    let mut strings = Vec::new();
    macro_rules! numeric {
        ($($variant:ident => $ty:ty),*) => {
            match values {
                $(Values::$variant(items) => {
                    for (&item, chunk) in items.iter().zip(bytes.chunks_exact_mut(<$ty>::SIZE)) {
                        item.store(chunk);
                    }
                },)*
                Values::Bool(items) => {
                    for (&item, dst) in items.iter().zip(bytes) { *dst = u8::from(item); }
                }
                Values::Interval(items) => {
                    for (item, chunk) in items.iter().zip(bytes.chunks_exact_mut(16)) {
                        item.months.store(chunk);
                        item.days.store(&mut chunk[4..]);
                        item.micros.store(&mut chunk[8..]);
                    }
                }
                Values::Str(items) => {
                    for (item, chunk) in items.iter().zip(bytes.chunks_exact_mut(16)) {
                        if item.is_inlined() {
                            (item.len() as u32).store(chunk);
                            chunk[4..].copy_from_slice(&item.inlined_bits().to_le_bytes()[..12]);
                        } else {
                            u32::MAX.store(chunk);
                            strings.push(*item);
                        }
                    }
                }
            }
        };
    }
    numeric!(I8 => i8,I16 => i16,I32 => i32,I64 => i64,I128 => i128,U8 => u8,U16 => u16,U32 => u32,U64 => u64,U128 => u128,F32 => f32,F64 => f64);
    strings
}

fn read_values(physical: PhysicalType, bytes: &[u8], count: usize, strings: &[StringT]) -> Result<Values> {
    macro_rules! numeric {
        ($ty:ty, $variant:ident) => {
            Values::$variant(
                bytes
                    .chunks_exact(<$ty>::SIZE)
                    .take(count)
                    .map(<$ty>::load)
                    .collect(),
            )
        };
    }
    use PhysicalType as P;
    Ok(match physical {
        P::Bit | P::Bool => Values::Bool(bytes[..count].iter().map(|b| *b != 0).collect()),
        P::Int8 => numeric!(i8, I8),
        P::Int16 => numeric!(i16, I16),
        P::Int32 => numeric!(i32, I32),
        P::Int64 => numeric!(i64, I64),
        P::Int128 => numeric!(i128, I128),
        P::UInt8 => numeric!(u8, U8),
        P::UInt16 => numeric!(u16, U16),
        P::UInt32 => numeric!(u32, U32),
        P::UInt64 => numeric!(u64, U64),
        P::UInt128 => numeric!(u128, U128),
        P::Float => numeric!(f32, F32),
        P::Double => numeric!(f64, F64),
        P::Interval => Values::Interval(
            bytes
                .as_chunks::<16>()
                .0
                .iter()
                .take(count)
                .map(|v| Interval {
                    months: i32::load(v),
                    days: i32::load(&v[4..]),
                    micros: i64::load(&v[8..]),
                })
                .collect(),
        ),
        P::Varchar => {
            let mut external = strings.iter();
            let mut result = Vec::with_capacity(count);
            for chunk in bytes.as_chunks::<16>().0.iter().take(count) {
                let len = u32::load(chunk);
                let item = match len {
                    0..=12 => StringT::inline(&chunk[4..4 + len as usize]),
                    u32::MAX => *external.next().ok_or_else(|| {
                        Error::new(roastedduck_common::ErrorKind::Io, "Missing update string")
                    })?,
                    _ => {
                        return Err(Error::new(
                            roastedduck_common::ErrorKind::Io,
                            "Invalid string length in update page",
                        ));
                    }
                };
                result.push(item);
            }
            Values::Str(result)
        }
        _ => return Err(super::unsupported(physical)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use roastedduck_buffer::BufferManagerConfig;
    use roastedduck_types::StringHeap;

    #[test]
    fn update_pages_spill_and_reload_typed_records() -> Result<()> {
        let path = std::env::temp_dir().join(format!("update-pages-{}", std::process::id()));
        let manager = BufferManager::new(BufferManagerConfig {
            memory_limit: Some(2 * 262_144),
            temp_directory: Some(path),
            ..BufferManagerConfig::default()
        })?;
        let mut pages = UpdatePages::default();
        // Each successive record starts a page. Reading back in order
        // makes every page pass through temporary storage.
        let mut store = |values| -> Result<StoredNode> {
            let pin = pages.reserve(&manager, manager.block_size() as u64)?;
            Ok(StoredNode::store(
                Some(pin),
                UpdateNode {
                    tuples: vec![0, 15, 511],
                    values,
                },
            ))
        };
        let mut heap = StringHeap::default();
        let large = b"long string retained in the update heap";
        let strings = store(Values::Str(vec![
            StringT::inline(b""),
            StringT::inline(b"abcdefghijkl"),
            heap.add(large),
        ]))?;
        let numbers = store(Values::I128(vec![i128::MIN, 0, i128::MAX]))?;
        let validity = store(Values::Bool(vec![false, true, false]))?;
        let iv = Interval {
            months: -2,
            days: 3,
            micros: -1,
        };
        let intervals = store(Values::Interval(vec![iv, iv, iv]))?;
        let floats = store(Values::F64(vec![-0.0, f64::INFINITY, f64::NAN]))?;
        assert!(manager.used_swap() > 0);
        let decoded = strings.load(PhysicalType::Varchar)?;
        assert_eq!(decoded.tuples, [0, 15, 511]);
        let Values::Str(data) = decoded.values else {
            panic!("expected strings")
        };
        // SAFETY: inline values are borrowed from data, and heap still
        // owns the only non-inline string referenced by these handles.
        unsafe {
            assert_eq!(data[0].as_bytes(), b"");
            assert_eq!(data[1].as_bytes(), b"abcdefghijkl");
            assert_eq!(data[2].as_bytes(), large);
        }
        assert!(
            matches!(numbers.load(PhysicalType::Int128)?.values, Values::I128(v) if v == [i128::MIN, 0, i128::MAX])
        );
        assert!(
            matches!(validity.load(PhysicalType::Bit)?.values, Values::Bool(v) if v == [false, true, false])
        );
        assert!(
            matches!(intervals.load(PhysicalType::Interval)?.values, Values::Interval(v) if v == [iv; 3])
        );
        assert!(
            matches!(floats.load(PhysicalType::Double)?.values, Values::F64(v) if v[0].is_sign_negative() && v[1].is_infinite() && v[2].is_nan())
        );
        drop((strings, numbers, validity, intervals, floats, pages));
        assert_eq!(manager.used_swap(), 0);
        Ok(())
    }
}
