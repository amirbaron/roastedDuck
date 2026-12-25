//! Combining the small chunks a filter or join returns (DuckDB's `CachingPhysicalOperator`).
//!
//! Operators work on a chunk at a time, so chunks of a few rows cost the rest of the pipeline almost
//! as much as full ones. The pipeline executor holds such chunks back and passes them on as one.

use std::sync::Arc;

use roastedduck_common::{Error, Result};
use roastedduck_types::{
    DataChunk, DictionaryInfo, LogicalType, LogicalTypeId, PhysicalType, STANDARD_VECTOR_SIZE,
    SelectionVector, StringT, Vector, VectorKind, kernels, vector_ops,
};

use crate::operator::OperatorResult;

/// Chunks of up to this many rows are held back (`CachingPhysicalOperator::CACHE_THRESHOLD`).
const CACHE_THRESHOLD: usize = 64;

/// The rows held back between one operator and the next, for one thread (`CachingOperatorState`).
pub(super) struct ChunkCache {
    types: Vec<LogicalType>,
    /// Whether the rows must keep their order (`OperatorCachingMode::ORDERED`).
    ordered: bool,
    /// The columns of the cached rows; empty if there are none.
    columns: Vec<CachedColumn>,
    rows: usize,
    /// The chunk to return after the cached rows, with what the operator returned
    /// (`must_return_continuation_chunk`).
    continuation: Option<(DataChunk, OperatorResult)>,
    /// `0..n`, the longest needed so far.
    positions: Vec<u32>,
}

enum CachedColumn {
    Flat(Vector),
    /// All rows come from one dictionary: only their entry numbers are collected
    /// (`CachedDictColumn`).
    Dictionary {
        entries: Arc<Vector>,
        info: Arc<DictionaryInfo>,
        sel: Vec<u32>,
    },
}

impl ChunkCache {
    /// A cache for an operator that returns `types`; none if a type is not worth copying
    /// (`CanCacheType`).
    pub fn new(types: &[LogicalType], ordered: bool) -> Option<Self> {
        types.iter().all(can_cache).then(|| Self {
            types: types.to_vec(),
            ordered,
            columns: Vec::new(),
            rows: 0,
            continuation: None,
            positions: Vec::new(),
        })
    }

    pub fn is_empty(&self) -> bool {
        self.rows == 0
    }

    /// The chunk that [`Self::apply`] put off, with the operator's result for it.
    pub fn take_continuation(&mut self) -> Option<(DataChunk, OperatorResult)> {
        self.continuation.take()
    }

    /// Replaces `chunk`, which the operator returned with `result`, by what the next operator
    /// gets now: nothing if the chunk is held back, or the cached rows with or without it
    /// (`CachingPhysicalOperator::Execute`).
    pub fn apply(&mut self, chunk: &mut DataChunk, result: OperatorResult) -> Result<OperatorResult> {
        let last = result == OperatorResult::Finished;
        if chunk.is_empty() {
            if last && !self.is_empty() {
                self.flush(chunk);
            }
            return Ok(result);
        }
        let small = chunk.len() <= CACHE_THRESHOLD;
        let fits = self.rows + chunk.len() <= STANDARD_VECTOR_SIZE;
        if small && !last {
            if fits {
                self.append(chunk)?;
                chunk.reset();
            } else {
                let next = std::mem::take(chunk);
                self.flush(chunk);
                self.append(&next)?;
            }
            return Ok(result);
        }
        if self.is_empty() || (!self.ordered && !last) {
            return Ok(result);
        }
        if small && fits {
            self.append(chunk)?;
            self.flush(chunk);
            return Ok(result);
        }
        // Two chunks: the cached rows now, `chunk` when the operator is asked for more.
        let next = std::mem::take(chunk);
        self.flush(chunk);
        self.continuation = Some((next, result));
        Ok(OperatorResult::HaveMoreOutput)
    }

    /// Moves the cached rows into `chunk` (`FlushCacheToChunk`).
    pub fn flush(&mut self, chunk: &mut DataChunk) {
        let columns = self
            .columns
            .drain(..)
            .map(|column| match column {
                CachedColumn::Flat(vector) => vector,
                CachedColumn::Dictionary { entries, info, sel } => {
                    Vector::storage_dictionary(entries, SelectionVector::new(sel), info)
                }
            })
            .collect();
        chunk.set_columns(columns, std::mem::take(&mut self.rows));
    }

    /// Adds the rows of `chunk`, which fit, to the cached ones (`AppendToCache`).
    fn append(&mut self, chunk: &DataChunk) -> Result<()> {
        let (start, count) = (self.rows, chunk.len());
        if chunk.column_count() != self.types.len() {
            return Err(Error::internal("an operator returned a chunk with other columns"));
        }
        if start == 0 {
            self.columns = chunk
                .columns()
                .iter()
                .zip(&self.types)
                .map(|(source, ty)| CachedColumn::new(source, ty))
                .collect();
        }
        for (column, source) in self.columns.iter_mut().zip(chunk.columns()) {
            column.append(source, start, count, &mut self.positions)?;
        }
        self.rows = start + count;
        Ok(())
    }
}

impl CachedColumn {
    /// An empty column for rows like those of `source` (`SeedDictCache`).
    fn new(source: &Vector, ty: &LogicalType) -> Self {
        match source.storage_dictionary_parts() {
            Some((entries, _, info)) => Self::Dictionary {
                entries: Arc::clone(entries),
                info: Arc::clone(info),
                sel: Vec::with_capacity(STANDARD_VECTOR_SIZE),
            },
            None => Self::Flat(Vector::flat(ty.clone(), STANDARD_VECTOR_SIZE)),
        }
    }

    fn append(
        &mut self,
        source: &Vector,
        start: usize,
        count: usize,
        positions: &mut Vec<u32>,
    ) -> Result<()> {
        if let Self::Dictionary { entries, info, sel } = self {
            if let Some((_, rows, other)) = source.storage_dictionary_parts()
                && Arc::ptr_eq(info, other)
            {
                sel.extend_from_slice(&rows.as_slice()[..count]);
                return Ok(());
            }
            // Another dictionary: this column goes on as values (`FlattenDictColumn`).
            let rows = Vector::storage_dictionary(
                Arc::clone(entries),
                SelectionVector::new(std::mem::take(sel)),
                Arc::clone(info),
            );
            let mut values = Vector::flat(rows.logical_type().clone(), STANDARD_VECTOR_SIZE);
            append_rows(&rows, &mut values, 0, start, positions)?;
            *self = Self::Flat(values);
        }
        match self {
            Self::Flat(values) => append_rows(source, values, start, count, positions),
            Self::Dictionary { .. } => Err(Error::internal("the cached column is still a dictionary")),
        }
    }
}

/// Copies the first `count` rows of `source` to the rows of `target` from `start` on, which are
/// valid so far. Strings are copied too, so that a few rows do not keep the memory of the whole
/// chunk they come from.
fn append_rows(
    source: &Vector,
    target: &mut Vector,
    start: usize,
    count: usize,
    positions: &mut Vec<u32>,
) -> Result<()> {
    if !matches!(
        source.kind(),
        VectorKind::Flat | VectorKind::Constant | VectorKind::Dictionary
    ) {
        return append_rows(&source.flattened(count), target, start, count, positions);
    }
    match source.logical_type().physical_type() {
        PhysicalType::Varchar => {
            let unified = source.unified::<StringT>();
            for row in 0..count {
                match unified.get(row) {
                    Some(value) => {
                        let value = if value.is_inlined() {
                            value
                        } else {
                            target.add_string(source.string_value(&value))
                        };
                        target.values_mut::<StringT>()[start + row] = value;
                    }
                    None => target.set_null(start + row),
                }
            }
        }
        PhysicalType::Struct => {
            let source = source.flattened(count);
            for row in (0..count).filter(|&row| source.is_null(row)) {
                target.set_null(start + row);
            }
            let missing = || Error::internal("STRUCT vector without children");
            let children = source.struct_children().ok_or_else(missing)?;
            let targets = target.struct_children_mut().ok_or_else(missing)?;
            for (source, target) in children.iter().zip(targets) {
                append_rows(source, target, start, count, positions)?;
            }
        }
        PhysicalType::Interval => vector_ops::copy_rows(source, 0, count, target, start)?,
        _ => {
            positions.clear();
            positions.extend(start as u32..(start + count) as u32);
            kernels::scatter(source, target, positions)?;
        }
    }
    Ok(())
}

/// DuckDB's `CanCacheType`: lists and VARIANT values are not worth copying.
fn can_cache(ty: &LogicalType) -> bool {
    match ty.physical_type() {
        PhysicalType::List | PhysicalType::Array => false,
        PhysicalType::Struct => {
            ty.id() != LogicalTypeId::Variant
                && ty
                    .struct_children()
                    .is_some_and(|children| children.iter().all(|(_, child)| can_cache(child)))
        }
        _ => true,
    }
}
