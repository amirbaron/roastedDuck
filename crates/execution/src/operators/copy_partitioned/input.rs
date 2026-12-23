//! How a partitioned copy groups its input (DuckDB's `PartitionedCopyInput`).
//!
//! An unordered copy with few partitions keeps the rows of each partition apart as they
//! arrive ([`DirectRows`]): nothing is sorted, and the partitions are written from the
//! columns they were appended to. This takes the place of DuckDB's `IntegerPartitionInput`,
//! which needs an integer key with known bounds. A copy with `ORDER_BY`, or one that turns
//! out to have many partitions, goes through the window operator's [`SortStrategy`]
//! (`SortStrategyInput`): rows are hashed into groups, each sorted by the partition and
//! ORDER BY columns.

use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};

use roastedduck_buffer::BufferManager;
use roastedduck_common::{Error, Result, STANDARD_VECTOR_SIZE};
use roastedduck_planner::Expression;
use roastedduck_planner::expression::ExpressionKind;
use roastedduck_row::ColumnDataCollection;
use roastedduck_row::hash::hash_columns;
use roastedduck_row::sort::{
    GroupData, NullOrder, OrderModifiers, OrderType, SortColumn, SortConfig, SortStrategy,
    StrategyGlobalState, StrategyLocalState,
};
use roastedduck_storage::statistics::HyperLogLog;
use roastedduck_types::{DataChunk, LogicalType, SelectionVector, Value, Vector, VectorKind};

use super::key::PartitionKey;
use super::plan::slice_chunk;
use crate::ExecutionContext;
use crate::expression_executor::ExpressionExecutor;
use crate::operators::copy_to_file::{CopyToFileOptions, RawBatch};
use crate::window::collection::mark_column;

/// The most partitions a thread keeps apart, and the memory their unfinished chunks may
/// take.
const MAX_DIRECT_PARTITIONS: usize = 64;
const MIN_DIRECT_PARTITIONS: usize = 8;
const DIRECT_MEMORY: usize = 4 << 20;

/// A partition with this many bytes of rows gets blocks of its own. Small partitions share
/// blocks, as one each would take far more memory than their rows. Large ones must not: each is
/// written on its own, and would read back the spilled blocks of all.
const SHARED_BYTES: usize = 1 << 17;

/// Hashes keys that are hashes already.
#[derive(Debug, Default)]
struct HashOfHash(u64);

impl Hasher for HashOfHash {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.0 = self.0.rotate_left(8) ^ u64::from(byte);
        }
    }
    fn write_u64(&mut self, hash: u64) {
        self.0 = hash;
    }
}

/// What the rows of a copy look like and how they are grouped.
#[derive(Debug)]
pub(super) struct PartitionInput {
    buffer_manager: BufferManager,
    strategy: SortStrategy,
    sort_config: SortConfig,
    partition_columns: Vec<usize>,
    /// The types of the input (`expected_types`).
    raw_types: Vec<LogicalType>,
    /// The columns written (`write_columns`) and their types (`write_types`).
    pub(super) write_columns: Vec<usize>,
    pub(super) write_types: Vec<LogicalType>,
    /// The ORDER BY terms that are no input column: sorted rows carry them behind the input
    /// columns.
    order_expressions: Vec<Expression>,
    orders: Vec<SortColumn>,
    /// The types of sorted rows.
    pub(super) sorted_types: Vec<LogicalType>,
    /// The partitions a thread keeps apart, 0 for a copy that is always sorted.
    direct_partitions: usize,
}

impl PartitionInput {
    pub(super) fn new(options: &CopyToFileOptions, ctx: &ExecutionContext) -> Result<Self> {
        let mut write_columns = Vec::new();
        let mut write_types = Vec::new();
        for (index, ty) in options.expected_types.iter().enumerate() {
            if options.write_partition_columns || !options.partition_columns.contains(&index) {
                write_columns.push(index);
                write_types.push(ty.clone());
            }
        }
        let mut sorted_types = options.expected_types.clone();
        let mut order_expressions = Vec::new();
        let mut orders = Vec::with_capacity(options.order_columns.len());
        for order in &options.order_columns {
            let column = if let ExpressionKind::Reference(reference) = &order.expression.kind {
                reference.index as usize
            } else {
                sorted_types.push(order.expression.return_type.clone());
                order_expressions.push(order.expression.clone());
                sorted_types.len() - 1
            };
            orders.push(SortColumn {
                column,
                modifiers: OrderModifiers::new(
                    if order.descending {
                        OrderType::Descending
                    } else {
                        OrderType::Ascending
                    },
                    if order.nulls_first {
                        NullOrder::NullsFirst
                    } else {
                        NullOrder::NullsLast
                    },
                ),
                stats: None,
            });
        }
        let buffer_manager = ctx.env.buffer_manager.clone();
        let row_size: usize = write_types.iter().map(|ty| ty.physical_type().size()).sum();
        let direct_partitions = if options.order_columns.is_empty() {
            (DIRECT_MEMORY / (row_size.max(1) * STANDARD_VECTOR_SIZE))
                .clamp(MIN_DIRECT_PARTITIONS, MAX_DIRECT_PARTITIONS)
        } else {
            0
        };
        Ok(Self {
            strategy: SortStrategy::new(
                buffer_manager.clone(),
                options.partition_columns.clone(),
                &[],
                orders.clone(),
                sorted_types.clone(),
                0,
                false,
            )?,
            sort_config: SortConfig {
                threads: ctx.env.threads(),
                connections: 1,
                force_external: ctx.force_external(),
                verify_parallelism: ctx.verify_parallelism(),
                ..SortConfig::default()
            },
            buffer_manager,
            partition_columns: options.partition_columns.clone(),
            raw_types: options.expected_types.clone(),
            write_columns,
            write_types,
            order_expressions,
            orders,
            sorted_types,
            direct_partitions,
        })
    }

    pub(super) fn strategy(&self) -> &SortStrategy {
        &self.strategy
    }

    /// The shared state of the rows sorted in one flush generation.
    pub(super) fn sorted_state(&self) -> Result<StrategyGlobalState> {
        self.strategy.global_state(self.sort_config.clone())
    }

    /// Whether a thread starts by keeping partitions apart.
    pub(super) fn starts_direct(&self) -> bool {
        self.direct_partitions > 0
    }

    pub(super) fn new_rows(&self, types: &[LogicalType]) -> Result<RawBatch> {
        RawBatch::new(self.buffer_manager.clone(), types.to_vec())
    }

    pub(super) fn direct_rows(&self) -> Result<DirectRows> {
        Ok(DirectRows {
            allocator: self.new_rows(&self.write_types)?,
            index: HashMap::default(),
            keys: self
                .partition_columns
                .iter()
                .map(|&column| Vector::flat(self.raw_types[column].clone(), self.direct_partitions))
                .collect(),
            partitions: Vec::new(),
            positions: Vec::new(),
        })
    }

    pub(super) fn sorting_rows(&self) -> SortingRows {
        SortingRows {
            state: self.strategy.local_state(),
            keys: (!self.order_expressions.is_empty())
                .then(|| ExpressionExecutor::new(self.order_expressions.clone())),
        }
    }

    /// Rows of partition `key` as they came in: the written columns of `chunk` and the
    /// partition's values.
    fn restore_partition_columns(&self, chunk: &DataChunk, key: &PartitionKey) -> Result<DataChunk> {
        let mut columns = Vec::with_capacity(self.raw_types.len());
        for (index, _) in self.raw_types.iter().enumerate() {
            let written = self.write_columns.iter().position(|&column| column == index);
            let value = self.partition_columns.iter().position(|&column| column == index);
            columns.push(match (written, value) {
                (Some(written), _) => chunk.column(written).clone(),
                (None, Some(value)) => Vector::constant(&key.values[value])?,
                (None, None) => return Err(Error::internal("partitioned COPY lost a column")),
            });
        }
        Ok(DataChunk::new(columns, chunk.len()))
    }

    /// Hands rows kept apart to the sort after all.
    pub(super) fn sort_direct_rows(
        &self,
        direct: DirectRows,
        global: &StrategyGlobalState,
        local: &mut SortingRows,
    ) -> Result<()> {
        for partition in direct.finish() {
            let (key, rows) = partition?;
            let mut scan = rows.initialize_scan();
            while let Some(chunk) = rows.scan(&mut scan)? {
                let chunk = self.restore_partition_columns(&chunk, &key)?;
                self.sort_chunk(&chunk, global, local, None)?;
            }
        }
        Ok(())
    }

    /// Adds a chunk to the sort. `distinct` collects the hashes of the partitions.
    pub(super) fn sort_chunk(
        &self,
        chunk: &DataChunk,
        global: &StrategyGlobalState,
        local: &mut SortingRows,
        distinct: Option<&mut HyperLogLog>,
    ) -> Result<()> {
        let payload;
        let chunk = match &mut local.keys {
            None => chunk,
            Some(executor) => {
                let mut keys = DataChunk::default();
                executor.execute(chunk, &mut keys)?;
                let mut columns = chunk.columns().to_vec();
                columns.extend(keys.into_columns());
                payload = DataChunk::new(columns, chunk.len());
                &payload
            }
        };
        if self.partition_columns.is_empty() {
            return self.strategy.sink(chunk, global, &mut local.state);
        }
        let hashes = hash_rows(&self.key_columns(chunk), chunk.len())?;
        if let Some(distinct) = distinct {
            for &hash in &hashes.values::<u64>()[..chunk.len()] {
                distinct.insert_element(hash);
            }
        }
        self.strategy.sink_hashed(chunk, hashes, global, &mut local.state)
    }

    fn key_columns<'a>(&self, chunk: &'a DataChunk) -> Vec<&'a Vector> {
        self.partition_columns
            .iter()
            .map(|&column| chunk.column(column))
            .collect()
    }

    /// Adds a chunk to the rows kept apart by partition; `false`, with nothing added, if
    /// there are too many partitions for that.
    pub(super) fn split_chunk(
        &self,
        chunk: &DataChunk,
        direct: &mut DirectRows,
        distinct: &mut HyperLogLog,
    ) -> Result<bool> {
        let count = chunk.len();
        let key_columns = self.key_columns(chunk);
        let hashes = hash_rows(&key_columns, count)?;
        let hashes = &hashes.values::<u64>()[..count];
        let DirectRows {
            allocator,
            index,
            keys,
            partitions,
            positions,
        } = direct;
        // The partition of each row, and the rows of each partition.
        positions.iter_mut().for_each(Vec::clear);
        let mut last = None;
        for (row, &hash) in hashes.iter().enumerate() {
            let partition = match last {
                Some((last_hash, partition)) if last_hash == hash => partition,
                _ => {
                    if let Some(&partition) = index.get(&hash) {
                        partition
                    } else {
                        let partition = partitions.len();
                        if partition == self.direct_partitions {
                            return Ok(false);
                        }
                        let values: Vec<Value> =
                            key_columns.iter().map(|column| column.get_value(row)).collect();
                        for (column, value) in keys.iter_mut().zip(&values) {
                            column.set_value(partition, value)?;
                        }
                        partitions.push(DirectPartition {
                            key: PartitionKey::new(values)?,
                            rows: allocator.share(),
                            shared: None,
                            shared_bytes: 0,
                        });
                        positions.push(Vec::with_capacity(STANDARD_VECTOR_SIZE));
                        index.insert(hash, partition);
                        distinct.insert_element(hash);
                        partition
                    }
                }
            };
            last = Some((hash, partition));
            positions[partition].push(row as u32);
        }
        let selections: Vec<(usize, SelectionVector)> = positions
            .iter()
            .enumerate()
            .filter(|(_, rows)| !rows.is_empty())
            .map(|(partition, rows)| (partition, SelectionVector::new(rows.clone())))
            .collect();
        // Partitions are told apart by hash: make sure that no two of them share one.
        let mut differs = [false; STANDARD_VECTOR_SIZE];
        for (partition, rows) in &selections {
            for (column, values) in key_columns.iter().zip(&*keys) {
                let differs = &mut differs[..rows.len()];
                mark_column(
                    &column.slice(rows),
                    rows.len(),
                    Some((values, *partition)),
                    differs,
                )?;
                if differs.contains(&true) {
                    return Ok(false);
                }
            }
        }
        for (partition, rows) in &selections {
            let columns = self
                .write_columns
                .iter()
                .map(|&column| {
                    let column = chunk.column(column);
                    if rows.len() == count {
                        column.clone()
                    } else {
                        column.slice(rows)
                    }
                })
                .collect();
            partitions[*partition].append(&DataChunk::new(columns, rows.len()), self)?;
        }
        Ok(true)
    }

    /// Sorts the rows of one partition again after sorted runs of it were put together
    /// (`SortPartitionCollection`).
    pub(super) fn sort_partition(&self, rows: &ColumnDataCollection) -> Result<ColumnDataCollection> {
        let sort = SortStrategy::new(
            self.buffer_manager.clone(),
            Vec::new(),
            &[],
            self.orders.clone(),
            self.sorted_types.clone(),
            rows.count(),
            false,
        )?;
        let mut global = sort.global_state(self.sort_config.clone())?;
        let mut local = sort.local_state();
        let mut scan = rows.initialize_scan();
        while let Some(chunk) = rows.scan(&mut scan)? {
            sort.sink(&chunk, &global, &mut local)?;
        }
        sort.combine(&global, local)?;
        sort.finalize(&mut global)?;
        sort.group_rows(&global, 0)?
            .map(into_columns)
            .transpose()?
            .ok_or_else(|| Error::internal("partitioned COPY lost the rows of a partition"))
    }
}

/// The hash of every row, also of constant columns.
fn hash_rows(columns: &[&Vector], count: usize) -> Result<Vector> {
    let hashes = hash_columns(columns, count)?;
    Ok(if hashes.kind() == VectorKind::Flat {
        hashes
    } else {
        hashes.flattened(count)
    })
}

/// The rows of a sorted group. Every column a copy writes can be stored in a column data
/// collection.
pub(super) fn into_columns(rows: GroupData) -> Result<ColumnDataCollection> {
    match rows {
        GroupData::Columns(columns) => Ok(columns),
        GroupData::Rows(_) => Err(Error::internal(
            "partitioned COPY of a column that cannot be buffered",
        )),
    }
}

/// A thread's part of the sort.
#[derive(Debug)]
pub(super) struct SortingRows {
    pub(super) state: StrategyLocalState,
    keys: Option<ExpressionExecutor>,
}

/// One partition of a thread's rows: the written columns.
#[derive(Debug)]
struct DirectPartition {
    key: PartitionKey,
    rows: RawBatch,
    /// The first rows, in blocks shared with the other partitions, once `rows` has its own.
    shared: Option<ColumnDataCollection>,
    /// The bytes `rows` takes in shared blocks.
    shared_bytes: usize,
}

impl DirectPartition {
    fn append(&mut self, chunk: &DataChunk, input: &PartitionInput) -> Result<()> {
        if self.shared.is_some() {
            return self.rows.append(chunk);
        }
        if self.shared_bytes >= SHARED_BYTES {
            // The last chunk in shared blocks is filled first: batches end with chunks.
            let filled = self.rows.count() % STANDARD_VECTOR_SIZE;
            let room = if filled == 0 {
                0
            } else {
                STANDARD_VECTOR_SIZE - filled
            };
            if room < chunk.len() {
                if room > 0 {
                    self.rows.append(&slice_chunk(chunk, 0, room))?;
                }
                let own = input.new_rows(&input.write_types)?;
                let mut shared = std::mem::replace(&mut self.rows, own);
                shared.finish_append();
                self.shared = Some(shared.collection);
                return self.rows.append(&slice_chunk(chunk, room, chunk.len() - room));
            }
        }
        let before = self.rows.collection.size_in_bytes();
        self.rows.append(chunk)?;
        self.shared_bytes += self.rows.collection.size_in_bytes() - before;
        Ok(())
    }

    fn finish(mut self) -> Result<(PartitionKey, ColumnDataCollection)> {
        self.rows.finish_append();
        let rows = match self.shared {
            Some(mut shared) => {
                shared.combine(self.rows.collection)?;
                shared
            }
            None => self.rows.collection,
        };
        Ok((self.key, rows))
    }
}

/// A thread's rows, kept apart by partition.
#[derive(Debug)]
pub(super) struct DirectRows {
    /// The blocks partitions share until they have `SHARED_BYTES` of rows.
    allocator: RawBatch,
    /// The partition of each hash.
    index: HashMap<u64, usize, BuildHasherDefault<HashOfHash>>,
    /// The values of the partitions, as columns.
    keys: Vec<Vector>,
    partitions: Vec<DirectPartition>,
    /// The rows of each partition in the current chunk.
    positions: Vec<Vec<u32>>,
}

impl DirectRows {
    /// The partitions and their rows, in the order they were first seen.
    pub(super) fn finish(self) -> impl Iterator<Item = Result<(PartitionKey, ColumnDataCollection)>> {
        self.partitions
            .into_iter()
            .filter(|partition| partition.rows.count() > 0 || partition.shared.is_some())
            .map(DirectPartition::finish)
    }
}
