//! Building a tree from sorted keys (DuckDB's `ARTBuilder`).
//!
//! A `CREATE INDEX` knows all its keys, so it sorts them and makes every node once, with all
//! its children. DuckDB builds a tree of every sorted chunk and merges the trees
//! (`ARTMerger`). Here the nodes at the top, which cover many keys, come first; what is below
//! them are ranges of keys that do not touch each other, which threads build independently.

use std::cmp::Ordering;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering as Atomic};

use roastedduck_common::{Error, ErrorKind, Result};

use super::key::{ROW_ID_SIZE, row_id_key};
use super::node::{
    GateStatus, NODE4_CAPACITY, NODE7_LEAF_CAPACITY, NODE15_LEAF_CAPACITY, NODE16_CAPACITY, NODE48_CAPACITY,
    NODE48_CHILDREN, NODE256_CHILDREN, NType, Node, Slot, base_node_children, write_node, write_u16,
};
use super::nodes::{base_capacity, mask_set, slot_of};
use super::{Art, ConflictType};
use crate::index::{IndexAppendMode, Workers};

/// The keys below which a thread builds a range rather than splitting it further.
const MIN_TASK_ROWS: usize = 4096;
/// The keys for which another thread is worth the memory its last buffers leave unused.
const ROWS_PER_THREAD: usize = 500_000;

/// Where the bytes of keys are that do not fit in a [`KeyRow`].
#[derive(Debug, Default)]
pub(crate) struct KeyBytes {
    /// The size of every [`ShortKey`].
    pub(crate) short_size: usize,
    /// The bytes of each run's [`LongKey`]s.
    pub(crate) runs: Vec<Vec<u8>>,
}

/// A key and its row id, as they are sorted.
pub(crate) trait KeyRow: Copy + Send + Sync + 'static {
    /// The part of the memory that may be filled with keys and leaves enough for the index they
    /// make, as a divisor. A random key of eight bytes needs about 50 bytes in the index.
    const MEMORY_SHARE: u64;

    /// A row of the run whose keys are in `bytes`.
    fn new(key: &[u8], row_id: i64, bytes: &mut Vec<u8>) -> Result<Self>;
    /// Notes the position of the row's run in [`KeyBytes::runs`], which is 0 until then.
    fn set_run(&mut self, run: u32);
    fn key<'a>(&'a self, bytes: &'a KeyBytes) -> &'a [u8];
    fn row_id(&self) -> i64;
    /// The order of the keys, and of the row ids of equal keys.
    fn compare(&self, other: &Self, bytes: &KeyBytes) -> Ordering;
}

/// A key of at most eight bytes, in an index whose keys all have the same size.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ShortKey {
    key: [u8; 8],
    row_id: i64,
}

impl KeyRow for ShortKey {
    const MEMORY_SHARE: u64 = 8;

    fn new(key: &[u8], row_id: i64, _: &mut Vec<u8>) -> Result<Self> {
        let mut bytes = [0; 8];
        bytes
            .get_mut(..key.len())
            .ok_or_else(|| Error::internal("index key longer than its type"))?
            .copy_from_slice(key);
        Ok(Self { key: bytes, row_id })
    }

    fn set_run(&mut self, _: u32) {}

    fn key<'a>(&'a self, bytes: &'a KeyBytes) -> &'a [u8] {
        &self.key[..bytes.short_size]
    }

    fn row_id(&self) -> i64 {
        self.row_id
    }

    fn compare(&self, other: &Self, _: &KeyBytes) -> Ordering {
        let sort_key = |row: &Self| (u64::from_be_bytes(row.key), row.row_id);
        sort_key(self).cmp(&sort_key(other))
    }
}

/// A key of any size.
#[derive(Clone, Copy, Debug)]
pub(crate) struct LongKey {
    /// The first bytes of the key, which mostly decide a comparison.
    head: u64,
    start: usize,
    size: u32,
    run: u32,
    row_id: i64,
}

impl KeyRow for LongKey {
    const MEMORY_SHARE: u64 = 4;

    fn new(key: &[u8], row_id: i64, bytes: &mut Vec<u8>) -> Result<Self> {
        let mut head = [0; 8];
        let shared = key.len().min(head.len());
        head[..shared].copy_from_slice(&key[..shared]);
        let start = bytes.len();
        bytes.extend_from_slice(key);
        Ok(Self {
            head: u64::from_be_bytes(head),
            start,
            size: u32::try_from(key.len()).map_err(|_| Error::invalid_input("index key too long"))?,
            run: 0,
            row_id,
        })
    }

    fn set_run(&mut self, run: u32) {
        self.run = run;
    }

    fn key<'a>(&'a self, bytes: &'a KeyBytes) -> &'a [u8] {
        &bytes.runs[self.run as usize][self.start..self.start + self.size as usize]
    }

    fn row_id(&self) -> i64 {
        self.row_id
    }

    fn compare(&self, other: &Self, bytes: &KeyBytes) -> Ordering {
        self.head
            .cmp(&other.head)
            .then_with(|| self.key(bytes).cmp(other.key(bytes)))
            .then_with(|| self.row_id.cmp(&other.row_id))
    }
}

/// Sorted rows, in parts that follow each other.
#[derive(Debug)]
pub(crate) struct SortedRows<R> {
    pub(crate) bytes: Arc<KeyBytes>,
    parts: Vec<Vec<R>>,
    /// The position of each part's first row, and the number of rows.
    starts: Vec<usize>,
}

impl<R: KeyRow> SortedRows<R> {
    /// The rows of `parts`, each of which has rows and ends before the next one begins.
    pub(crate) fn new(bytes: Arc<KeyBytes>, parts: Vec<Vec<R>>) -> Self {
        let mut starts = Vec::with_capacity(parts.len() + 1);
        let mut end = 0;
        starts.push(end);
        for part in &parts {
            end += part.len();
            starts.push(end);
        }
        Self { bytes, parts, starts }
    }

    pub(crate) fn len(&self) -> usize {
        self.starts.last().copied().unwrap_or(0)
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = &R> {
        self.parts.iter().flatten()
    }

    fn part_of(&self, position: usize) -> usize {
        self.starts.partition_point(|&start| start <= position) - 1
    }

    /// Runs `work` with the rows `start..end`, which are copied if they are in several parts.
    fn with_range<T>(&self, start: usize, end: usize, work: impl FnOnce(&[R]) -> T) -> T {
        let part = self.part_of(start);
        if end <= self.starts[part + 1] {
            return work(&self.parts[part][start - self.starts[part]..end - self.starts[part]]);
        }
        let rows: Vec<R> = (start..end).map(|position| *self.at(position)).collect();
        work(&rows)
    }
}

/// Sorted rows by their position.
trait RowsAt<R> {
    fn at(&self, position: usize) -> &R;
}

impl<R> RowsAt<R> for [R] {
    fn at(&self, position: usize) -> &R {
        &self[position]
    }
}

impl<R: KeyRow> RowsAt<R> for SortedRows<R> {
    fn at(&self, position: usize) -> &R {
        let part = self.part_of(position);
        &self.parts[part][position - self.starts[part]]
    }
}

/// A node to build: the rows `start..end`, whose keys agree up to `depth`, go to `slot`.
#[derive(Clone, Copy, Debug)]
struct Entry {
    slot: Slot,
    start: usize,
    end: usize,
    depth: usize,
    /// The node is in the tree of the row ids of one key.
    nested: bool,
    /// The node is the root of that tree.
    gate: bool,
}

/// The bytes by which a tree orders `row`: its key, or in a nested tree its row id.
fn with_bytes<R: KeyRow, T>(row: &R, bytes: &KeyBytes, nested: bool, work: impl FnOnce(&[u8]) -> T) -> T {
    if nested {
        work(&row_id_key(row.row_id()))
    } else {
        work(row.key(bytes))
    }
}

/// The position after the last row of `start..end` that has the byte of the first at `depth`.
fn end_of_byte(start: usize, end: usize, byte_at: impl Fn(usize) -> u8) -> usize {
    let byte = byte_at(start);
    // Most nodes have few rows below each child, the ones at the top have many.
    let (mut same, mut step) = (start, 1);
    while same + step < end && byte_at(same + step) == byte {
        same += step;
        step *= 2;
    }
    let mut other = end.min(same + step);
    while other - same > 1 {
        let middle = same + (other - same) / 2;
        if byte_at(middle) == byte {
            same = middle;
        } else {
            other = middle;
        }
    }
    other
}

/// Builds the nodes of `stack` and all below them (`ARTBuilder::Build`). Nodes of at most
/// `defer.0` rows are left to `defer.1`.
fn build_entries<R: KeyRow, Rows: RowsAt<R> + ?Sized>(
    art: &mut Art,
    bytes: &KeyBytes,
    rows: &Rows,
    stack: &mut Vec<Entry>,
    mut defer: Option<(usize, &mut Vec<Entry>)>,
) -> Result<ConflictType> {
    let mut children: Vec<(u8, Node)> = Vec::new();
    while let Some(entry) = stack.pop() {
        let Entry {
            slot,
            start,
            end,
            depth,
            nested,
            gate,
        } = entry;
        if let Some((limit, deferred)) = &mut defer
            && end - start <= *limit
        {
            deferred.push(entry);
            continue;
        }
        let first = rows.at(start);
        if end - start == 1 {
            let leaf = leaf(art, bytes, first, depth, nested)?;
            art.set(slot, leaf)?;
            continue;
        }
        // The keys are sorted, so what the first and the last share, all do.
        let (shared, size, tail) = with_bytes(first, bytes, nested, |first| {
            with_bytes(rows.at(end - 1), bytes, nested, |last| {
                let equal = first[depth..]
                    .iter()
                    .zip(&last[depth..])
                    .take_while(|(a, b)| a == b);
                let shared = depth + equal.count();
                let tail = art.new_prefix_chain(slot, first, depth, shared - depth)?;
                Ok::<_, Error>((shared, first.len(), tail))
            })
        })?;
        if shared == size {
            if nested {
                return Err(Error::new(
                    ErrorKind::Fatal,
                    "Corrupted ART index - likely the same row id was inserted twice into the same ART",
                ));
            }
            if art.is_unique() {
                return Ok(ConflictType::Constraint);
            }
            stack.push(Entry {
                slot: tail,
                start,
                end,
                depth: 0,
                nested: true,
                gate: true,
            });
            continue;
        }
        let byte_at = |position| with_bytes(rows.at(position), bytes, nested, |key| key[shared]);
        let node = if nested && shared == ROW_ID_SIZE - 1 {
            nested_leaf(art, (start..end).map(byte_at))?
        } else {
            children.clear();
            let below = stack.len();
            let mut child = start;
            while child < end {
                let next = end_of_byte(child, end, byte_at);
                let node = if next - child == 1 {
                    leaf(art, bytes, rows.at(child), shared + 1, nested)?
                } else {
                    // Its slot is known once the node is there.
                    stack.push(Entry {
                        slot: Slot::Dummy,
                        start: child,
                        end: next,
                        depth: shared + 1,
                        nested,
                        gate: false,
                    });
                    Node::default()
                };
                children.push((byte_at(child), node));
                child = next;
            }
            inner_node(art, &children, &mut stack[below..])?
        };
        art.set(tail, node)?;
        if gate {
            art.set_gate(slot, GateStatus::Set)?;
        }
    }
    Ok(ConflictType::NoConflict)
}

/// The leaf of `row`, with the bytes from `depth` on in front of it. In a nested tree the
/// leaf is the row id, wherever it is.
fn leaf<R: KeyRow>(art: &mut Art, bytes: &KeyBytes, row: &R, depth: usize, nested: bool) -> Result<Node> {
    let leaf = Node::inlined_leaf(row.row_id());
    if nested {
        return Ok(leaf);
    }
    art.prefixed(&row.key(bytes)[depth..], leaf)
}

/// A node with `children` in the order of their bytes (`Node::GetInternalNodeType` and
/// `Node::New`). The slots of the children that are still empty go to `entries`.
fn inner_node(art: &mut Art, children: &[(u8, Node)], entries: &mut [Entry]) -> Result<Node> {
    let ty = match children.len() {
        count if count <= NODE4_CAPACITY => NType::Node4,
        count if count <= NODE16_CAPACITY => NType::Node16,
        count if count <= NODE48_CAPACITY => NType::Node48,
        _ => NType::Node256,
    };
    let node = art.new_node(ty)?;
    let segment = art.seg_mut(node)?;
    let mut entries = entries.iter_mut();
    if ty == NType::Node256 {
        write_u16(segment, 0, children.len() as u16);
    } else {
        segment[0] = children.len() as u8;
    }
    for (i, &(byte, child)) in children.iter().enumerate() {
        let offset = match ty {
            NType::Node48 => {
                segment[1 + usize::from(byte)] = i as u8;
                NODE48_CHILDREN + 8 * i
            }
            NType::Node256 => NODE256_CHILDREN + 8 * usize::from(byte),
            _ => {
                segment[1 + i] = byte;
                base_node_children(base_capacity(ty)) + 8 * i
            }
        };
        write_node(segment, offset, child);
        if !child.has_metadata()
            && let Some(entry) = entries.next()
        {
            entry.slot = slot_of(node, offset);
        }
    }
    Ok(node)
}

/// A nested leaf with the last bytes of row ids, in their order.
fn nested_leaf(art: &mut Art, bytes: impl ExactSizeIterator<Item = u8>) -> Result<Node> {
    let count = bytes.len();
    let ty = match count {
        count if count <= NODE7_LEAF_CAPACITY => NType::Node7Leaf,
        count if count <= NODE15_LEAF_CAPACITY => NType::Node15Leaf,
        _ => NType::Node256Leaf,
    };
    let node = art.new_node(ty)?;
    let segment = art.seg_mut(node)?;
    if ty == NType::Node256Leaf {
        write_u16(segment, 0, count as u16);
        bytes.for_each(|byte| mask_set(segment, byte, true));
    } else {
        segment[0] = count as u8;
        segment[1..=count]
            .iter_mut()
            .zip(bytes)
            .for_each(|(slot, byte)| *slot = byte);
    }
    Ok(node)
}

impl Art {
    /// Inserts `rows` (`ART::Build`): into an empty index by building the tree from them.
    /// On a conflict the index is left with some of the rows.
    pub(crate) fn insert_sorted<R: KeyRow>(
        &mut self,
        rows: SortedRows<R>,
        workers: &Workers,
    ) -> Result<ConflictType> {
        if self.tree.has_metadata() {
            for row in rows.iter() {
                let row_id = row_id_key(row.row_id());
                let key = row.key(&rows.bytes);
                let mode = IndexAppendMode::Default;
                if self.insert_key(Slot::Root, key, 0, row_id, GateStatus::NotSet, &[], mode)?
                    == ConflictType::Constraint
                {
                    return Ok(ConflictType::Constraint);
                }
            }
            return Ok(ConflictType::NoConflict);
        }
        if rows.len() == 0 {
            return Ok(ConflictType::NoConflict);
        }
        let mut stack = vec![Entry {
            slot: Slot::Root,
            start: 0,
            end: rows.len(),
            depth: 0,
            nested: false,
            gate: false,
        }];
        let threads = workers.count().min(rows.len() / ROWS_PER_THREAD + 1);
        if threads == 1 {
            return build_entries(self, &rows.bytes, &rows, &mut stack, None);
        }
        let limit = (rows.len() / (threads * 16)).max(MIN_TASK_ROWS);
        let mut deferred = Vec::new();
        let conflict = build_entries(self, &rows.bytes, &rows, &mut stack, Some((limit, &mut deferred)))?;
        if conflict == ConflictType::Constraint {
            return Ok(conflict);
        }
        self.build_deferred(rows, deferred, &workers.at_most(threads))
    }

    /// Builds the ranges `entries` on several threads, each with allocators of its own.
    fn build_deferred<R: KeyRow>(
        &mut self,
        rows: SortedRows<R>,
        entries: Vec<Entry>,
        workers: &Workers,
    ) -> Result<ConflictType> {
        let ids: Vec<Arc<AtomicU64>> = self
            .allocators
            .iter()
            .map(|allocator| Arc::new(AtomicU64::new(allocator.upper_bound_buffer_id())))
            .collect();
        let template = self.empty_like()?;
        let next = AtomicUsize::new(0);
        let results = workers.run(move |options| {
            let mut art = template.empty_like()?;
            for (allocator, ids) in art.allocators.iter_mut().zip(&ids) {
                *allocator = allocator.worker(Arc::clone(ids))?;
            }
            let mut nodes = Vec::new();
            while let Some(entry) = entries.get(next.fetch_add(1, Atomic::Relaxed)) {
                options.check_interrupt()?;
                let conflict = rows.with_range(entry.start, entry.end, |part| {
                    let root = Entry {
                        slot: Slot::Root,
                        start: 0,
                        end: part.len(),
                        ..*entry
                    };
                    build_entries(&mut art, &rows.bytes, part, &mut vec![root], None)
                })?;
                if conflict == ConflictType::Constraint {
                    // The others need not go on.
                    next.store(entries.len(), Atomic::Relaxed);
                    return Ok((conflict, art, nodes));
                }
                nodes.push((entry.slot, std::mem::take(&mut art.tree)));
            }
            Ok((ConflictType::NoConflict, art, nodes))
        })?;
        for (conflict, art, nodes) in results {
            if conflict == ConflictType::Constraint {
                return Ok(conflict);
            }
            for (allocator, worker) in self.allocators.iter_mut().zip(art.allocators) {
                allocator.absorb(worker)?;
            }
            for (slot, node) in nodes {
                self.set(slot, node)?;
            }
        }
        Ok(ConflictType::NoConflict)
    }
}
