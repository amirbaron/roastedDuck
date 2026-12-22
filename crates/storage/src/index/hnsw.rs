//! `USING HNSW`: the index behind the vss extension (`HNSWIndex`).
//!
//! The graph is in memory. Its stored form, a stream in [`linked_blocks`], is written when a
//! checkpoint or the WAL needs it.

mod linked_blocks;
mod options;

use std::any::Any;
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};

use roastedduck_common::{CaseInsensitiveMap, Error, Result, byte_format};
use roastedduck_function::SettingsSource;
use roastedduck_hnsw::{Build, Config, Hnsw};
use roastedduck_types::{DataChunk, Value, Vector};

use self::linked_blocks::LinkedBlocks;
use super::art::ArtStorageInfo;
use super::{
    BufferLoader, BuildOptions, IndexBufferWriter, IndexConstraintType, IndexRemovalType, IndexType,
    SecondaryIndex, SecondaryIndexSpec,
};

pub use roastedduck_hnsw::{LevelStats, Metric, Neighbor, Stats};

const FAILED_TO_ADD: &str = "Failed to add to the HNSW index";

/// Registered by each database that loads the vss extension.
#[derive(Debug, Default)]
pub struct HnswIndexType;

impl IndexType for HnswIndexType {
    fn name(&self) -> &'static str {
        "HNSW"
    }

    fn create(&self, spec: SecondaryIndexSpec) -> Result<Box<dyn SecondaryIndex>> {
        Ok(Box::new(HnswIndex::new(spec)?))
    }

    fn check(&self, spec: &SecondaryIndexSpec, settings: Option<&dyn SettingsSource>) -> Result<()> {
        let enabled = settings
            .and_then(|settings| {
                settings
                    .current_setting("hnsw_enable_experimental_persistence")
                    .ok()
            })
            .and_then(|value| value.as_bool())
            .unwrap_or(false);
        if spec.blocks.is_some() && !enabled {
            return Err(Error::binder(
                "HNSW indexes can only be created in in-memory databases, or when the configuration option 'hnsw_enable_experimental_persistence' is set to true.",
            ));
        }
        options::parse_config(spec).map(drop)
    }
}

#[derive(Debug)]
struct Graph {
    index: Hnsw,
    /// Rows of the graph whose deletion is committed, while an older transaction may see them.
    retired: HashSet<i64>,
}

impl Graph {
    fn remove(&mut self, rows: &[i64]) -> usize {
        rows.iter()
            .filter(|row| {
                self.retired.remove(row);
                self.index.remove(**row)
            })
            .count()
    }
}

/// The searches of an index. Any number of them run at the same time, without the lock of the
/// index entry.
#[derive(Clone, Debug)]
pub struct HnswSearcher(Arc<RwLock<Graph>>);

impl HnswSearcher {
    fn new(index: Hnsw) -> Self {
        Self(Arc::new(RwLock::new(Graph {
            index,
            retired: HashSet::new(),
        })))
    }

    fn read(&self) -> RwLockReadGuard<'_, Graph> {
        self.0.read().unwrap_or_else(PoisonError::into_inner)
    }

    fn write(&self) -> RwLockWriteGuard<'_, Graph> {
        self.0.write().unwrap_or_else(PoisonError::into_inner)
    }

    /// The vectors nearest to `query` among the rows that `allowed` accepts, nearest first.
    /// The keys are row identifiers. Rows that the transaction does not see may be among them.
    pub fn search(
        &self,
        query: &[f32],
        limit: usize,
        ef_search: Option<usize>,
        allowed: impl FnMut(i64) -> bool,
    ) -> Result<Vec<Neighbor>> {
        let graph = self.read();
        let ef_search = ef_search.unwrap_or(graph.index.config().ef_search);
        graph.index.search(query, limit, ef_search, allowed)
    }
}

/// The vectors of a new index, until all of them are known.
#[derive(Debug, Default)]
struct Staged {
    rows: Vec<i64>,
    vectors: Vec<f32>,
}

impl Staged {
    fn retain(&mut self, dimensions: usize, keep: impl Fn(i64) -> bool) {
        let mut kept = Self::default();
        for (&row, vector) in self.rows.iter().zip(self.vectors.chunks_exact(dimensions)) {
            if keep(row) {
                kept.rows.push(row);
                kept.vectors.extend_from_slice(vector);
            }
        }
        *self = kept;
    }
}

#[derive(Debug)]
pub struct HnswIndex {
    spec: SecondaryIndexSpec,
    config: Config,
    graph: HnswSearcher,
    staged: Option<Staged>,
    /// For a database in a file.
    blocks: Option<LinkedBlocks>,
    /// Whether the graph differs from the one in `blocks`.
    is_dirty: bool,
}

impl HnswIndex {
    pub fn new(spec: SecondaryIndexSpec) -> Result<Self> {
        let config = options::parse_config(&spec)?;
        if spec.constraint != IndexConstraintType::None {
            return Err(Error::not_implemented(
                "HNSW indexes do not support unique or primary key constraints",
            ));
        }
        let mut index = Hnsw::new(config.clone())?;
        index.reserve(spec.estimated_rows.min(32), hardware_threads());
        let blocks = spec.blocks.as_ref().map(LinkedBlocks::new).transpose()?;
        Ok(Self {
            spec,
            config,
            graph: HnswSearcher::new(index),
            staged: None,
            blocks,
            is_dirty: false,
        })
    }

    pub fn searcher(&self) -> HnswSearcher {
        self.graph.clone()
    }

    pub fn dimensions(&self) -> usize {
        self.config.dimensions
    }

    /// A stored index keeps its metric, whatever its options say.
    pub fn metric(&self) -> Metric {
        self.graph.read().index.config().metric
    }

    /// The numbers of `pragma_hnsw_index_info`.
    pub fn stats(&self) -> Stats {
        let graph = self.graph.read();
        let mut stats = graph.index.stats();
        stats.count -= graph.retired.len();
        stats
    }

    pub fn compact(&mut self) {
        self.is_dirty = true;
        self.graph.write().index.compact();
    }

    /// The rows of a chunk that have a vector, and their vectors.
    fn keys(&self, table_chunk: &DataChunk, row_ids: &[i64]) -> Result<Staged> {
        if table_chunk.len() != row_ids.len() {
            return Err(Error::internal(
                "HNSW index row identifier count does not match input",
            ));
        }
        let keys = self.spec.execute_expressions(table_chunk)?;
        if keys.column_count() != 1 || keys.column(0).logical_type() != &self.spec.key_types[0] {
            return Err(Error::internal(
                "HNSW key executor returned an incompatible chunk",
            ));
        }
        let mut staged = Staged::default();
        vectors(
            keys.column(0),
            row_ids.len(),
            self.config.dimensions,
            &mut |row, vector| {
                staged.rows.push(row_ids[row]);
                staged.vectors.extend_from_slice(vector);
            },
        )?;
        Ok(staged)
    }

    fn insert(&mut self, keys: &Staged) -> Result<()> {
        if keys.rows.is_empty() {
            return Ok(());
        }
        self.is_dirty = true;
        let mut graph = self.graph.write();
        let size = graph.index.len() + keys.rows.len();
        if size > graph.index.capacity() {
            graph.index.reserve(size.next_power_of_two(), hardware_threads());
        }
        for (position, (vector, &row)) in keys
            .vectors
            .chunks_exact(self.config.dimensions)
            .zip(&keys.rows)
            .enumerate()
        {
            if let Err(error) = graph.index.add(row, vector) {
                graph.remove(&keys.rows[..position]);
                return Err(Error::internal(byte_format!(
                    "{}: {}",
                    FAILED_TO_ADD,
                    error.raw_message_bytes()
                )));
            }
        }
        Ok(())
    }

    /// `PersistToDisk`: brings the stored form up to date.
    fn persist(&mut self) -> Result<&mut LinkedBlocks> {
        let blocks = self
            .blocks
            .as_mut()
            .ok_or_else(|| Error::internal("an HNSW index of an in-memory database is not stored"))?;
        if self.is_dirty {
            let graph = self.graph.read();
            let mut writer = blocks.writer()?;
            graph.index.save(&graph.retired, &mut |data| writer.write(data))?;
            self.is_dirty = false;
        }
        Ok(blocks)
    }
}

/// The threads an index is prepared for when no task says otherwise.
fn hardware_threads() -> usize {
    std::thread::available_parallelism().map_or(1, usize::from)
}

/// Calls `visit` with the row number and the coordinates of every vector that is not NULL.
/// A NULL coordinate has the value its slot has, as in the extension.
pub fn vectors(
    column: &Vector,
    count: usize,
    dimensions: usize,
    visit: &mut dyn FnMut(usize, &[f32]),
) -> Result<()> {
    let arrays = column.flattened(count);
    let coordinates = coordinates(&arrays, count, dimensions)?;
    for (row, vector) in coordinates
        .values::<f32>()
        .chunks_exact(dimensions)
        .take(count)
        .enumerate()
    {
        if !arrays.is_null(row) {
            visit(row, vector);
        }
    }
    Ok(())
}

/// The coordinates of `count` vectors, one vector after the other.
pub fn coordinates(column: &Vector, count: usize, dimensions: usize) -> Result<Vector> {
    let child = column
        .flattened(count)
        .array_child()
        .ok_or_else(|| Error::internal("HNSW array child is missing"))?
        .flattened(count * dimensions);
    if child.values::<f32>().len() < count * dimensions {
        return Err(Error::internal(
            "HNSW array payload is shorter than its declared shape",
        ));
    }
    Ok(child)
}

impl SecondaryIndex for HnswIndex {
    fn spec(&self) -> &SecondaryIndexSpec {
        &self.spec
    }

    fn type_name(&self) -> &'static str {
        "HNSW"
    }

    fn begin_build(&mut self) {
        self.staged = Some(Staged::default());
    }

    fn append(&mut self, table_chunk: &DataChunk, row_ids: &[i64]) -> Result<()> {
        let keys = self.keys(table_chunk, row_ids)?;
        if let Some(staged) = &mut self.staged {
            staged.rows.extend(keys.rows);
            staged.vectors.extend(keys.vectors);
            return Ok(());
        }
        self.insert(&keys)
    }

    fn finish_build(&mut self, options: &BuildOptions) -> Result<()> {
        let Some(staged) = self.staged.take() else {
            return Ok(());
        };
        self.is_dirty = true;
        let threads = options
            .scheduler
            .as_ref()
            .map_or(1, |scheduler| scheduler.parallelism());
        let mut graph = self.graph.write();
        let index = std::mem::replace(&mut graph.index, Hnsw::new(self.config.clone())?);
        let build = Arc::new(index.build(&staged.rows, &staged.vectors, threads)?);
        drop(staged);
        let link = |build: &Build, interrupt: Option<&AtomicBool>| {
            build.run(&|| interrupt.is_some_and(|flag| flag.load(Ordering::Relaxed)));
        };
        match &options.scheduler {
            Some(scheduler) if threads > 1 => {
                let mut tasks = scheduler.task_group();
                for _ in 0..threads {
                    let (build, interrupt) = (Arc::clone(&build), options.interrupt.clone());
                    tasks.schedule(Box::new(move || {
                        link(&build, interrupt.as_deref());
                        Ok(())
                    }));
                }
                tasks.work_on_tasks()?;
            }
            _ => link(&build, options.interrupt.as_deref()),
        }
        graph.index = Arc::into_inner(build)
            .ok_or_else(|| Error::internal("a finished HNSW build is still in use"))?
            .finish();
        Ok(())
    }

    fn revert_append(&mut self, _table_chunk: &DataChunk, row_ids: &[i64]) -> Result<usize> {
        self.is_dirty = true;
        Ok(self.graph.write().remove(row_ids))
    }

    fn remove(&mut self, table_chunk: &DataChunk, row_ids: &[i64], removal: IndexRemovalType) -> Result<()> {
        self.is_dirty |= removal != IndexRemovalType::DeletedRowsInUse;
        match removal {
            IndexRemovalType::MainIndex => {
                let graph = &mut *self.graph.write();
                let present = row_ids.iter().filter(|row| graph.index.contains(**row));
                graph.retired.extend(present);
            }
            IndexRemovalType::MainIndexOnly => {
                self.graph.write().remove(row_ids);
            }
            IndexRemovalType::RevertMainIndex => {
                let mut graph = self.graph.write();
                for row in row_ids {
                    graph.retired.remove(row);
                }
            }
            IndexRemovalType::RevertMainIndexOnly => {
                let mut keys = self.keys(table_chunk, row_ids)?;
                keys.retain(self.config.dimensions, |row| {
                    !self.graph.read().index.contains(row)
                });
                self.insert(&keys)?;
            }
            IndexRemovalType::DeletedRowsInUse => {
                let mut graph = self.graph.write();
                for row in row_ids {
                    if graph.retired.remove(row) {
                        graph.index.remove(*row);
                    }
                }
            }
        }
        Ok(())
    }

    fn removes_by_value(&self, removal: IndexRemovalType) -> bool {
        removal == IndexRemovalType::RevertMainIndexOnly
    }

    fn empty_like(&self) -> Result<Box<dyn SecondaryIndex>> {
        Ok(Box::new(Self::new(self.spec.clone())?))
    }

    fn reset(&mut self) {
        // A search that runs meanwhile keeps the old graph.
        let index = self.graph.read().index.empty_like();
        self.graph = HnswSearcher::new(index);
        if let Some(blocks) = &mut self.blocks {
            blocks.clear();
        }
    }

    fn in_memory_size(&self) -> usize {
        self.graph.read().index.stats().memory_usage
    }

    fn load_from_storage(&mut self, info: &ArtStorageInfo, loader: Arc<dyn BufferLoader>) -> Result<()> {
        let blocks = self
            .blocks
            .as_mut()
            .ok_or_else(|| Error::internal("an HNSW index of an in-memory database is not stored"))?;
        blocks.load(info, loader)?;
        if !blocks.is_empty() {
            let mut reader = blocks.reader();
            self.graph
                .write()
                .index
                .load(hardware_threads(), &mut |bytes| reader.read(bytes))?;
        }
        self.is_dirty = false;
        Ok(())
    }

    fn serialize_to_disk(
        &mut self,
        _options: &CaseInsensitiveMap<Value>,
        writer: &mut dyn IndexBufferWriter,
        keep: &mut dyn FnMut(roastedduck_buffer::BlockId),
    ) -> Result<ArtStorageInfo> {
        let mut info = self.persist()?.serialize_to_disk(writer, keep)?;
        info.name.clone_from(&self.spec.name);
        Ok(info)
    }

    fn serialize_to_wal(
        &mut self,
        _options: &CaseInsensitiveMap<Value>,
    ) -> Result<(ArtStorageInfo, Vec<Vec<Vec<u8>>>)> {
        let (mut info, buffers) = self.persist()?.serialize_to_wal()?;
        info.name.clone_from(&self.spec.name);
        Ok((info, buffers))
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}
