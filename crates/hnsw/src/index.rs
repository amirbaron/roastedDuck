//! The index over keyed vectors: a graph, where each key is in it, and the slots of removed
//! keys, which later vectors take over.

use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::{BuildHasherDefault, Hasher};
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::{Mutex, PoisonError};

use roastedduck_common::{Error, Result};

use crate::graph::{Graph, REMOVED, Scratch};
use crate::levels::LevelGenerator;
use crate::metric::{Cosine, InnerProduct, L2Squared, Metric};
use crate::usage::Arenas;
use crate::{Config, stream};

/// Calls a generic method with the kernel of a metric.
macro_rules! with_kernel {
    ($metric:expr, $kernel:ident => $call:expr) => {
        match $metric {
            Metric::L2Squared => {
                type $kernel = L2Squared;
                $call
            }
            Metric::Cosine => {
                type $kernel = Cosine;
                $call
            }
            Metric::InnerProduct => {
                type $kernel = InnerProduct;
                $call
            }
        }
    };
}

/// Row identifiers are dense integers: one multiplication spreads them.
#[derive(Default)]
struct KeyHasher(u64);

impl Hasher for KeyHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.write_u64(u64::from(byte));
        }
    }

    fn write_u64(&mut self, value: u64) {
        let product = u128::from(self.0 ^ value).wrapping_mul(0x9E37_79B9_7F4A_7C15_F39C_C060_5CED_C835);
        self.0 = (product >> 64) as u64 ^ product as u64;
    }

    fn write_i64(&mut self, value: i64) {
        self.write_u64(value as u64);
    }
}

type Slots = HashMap<i64, u32, BuildHasherDefault<KeyHasher>>;

/// The numbers of one level, or of the whole graph.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LevelStats {
    pub nodes: usize,
    pub edges: usize,
    pub max_edges: usize,
    pub allocated_bytes: usize,
}

/// What `pragma_hnsw_index_info` reports of an index.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stats {
    pub count: usize,
    pub capacity: usize,
    pub memory_usage: usize,
    pub max_level: usize,
    /// The levels below the highest one.
    pub levels: Vec<LevelStats>,
}

/// A key that a search found.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Neighbor {
    pub key: i64,
    /// As [`Metric::distance`] gives it.
    pub distance: f32,
}

/// The threads an index is prepared for. Each has its own level generator, and single
/// insertions and queries take turns with them, so the level of a node depends on how many
/// of both came before it.
#[derive(Debug)]
struct Workers {
    generators: Vec<LevelGenerator>,
    threads: usize,
    turn: AtomicUsize,
}

impl Workers {
    fn take_turn(&self) -> Option<usize> {
        let turn = self.turn.fetch_add(1, Ordering::Relaxed);
        turn.checked_rem(self.threads)
    }
}

#[derive(Debug)]
pub struct Hnsw {
    config: Config,
    graph: Graph,
    slots: Slots,
    free: VecDeque<u32>,
    workers: Workers,
    /// Nodes and threads reserved so far.
    capacity: usize,
    threads: usize,
    node_arenas: Arenas,
    vector_arenas: Arenas,
    scratch: Mutex<Vec<Scratch>>,
}

impl Hnsw {
    pub fn new(config: Config) -> Result<Self> {
        config.validate()?;
        Ok(Self::empty(config))
    }

    fn empty(config: Config) -> Self {
        Self {
            graph: Graph::new(&config),
            config,
            slots: Slots::default(),
            free: VecDeque::new(),
            workers: Workers {
                generators: Vec::new(),
                threads: 0,
                turn: AtomicUsize::new(0),
            },
            capacity: 0,
            threads: 0,
            node_arenas: Arenas::new(64),
            vector_arenas: Arenas::new(8),
            scratch: Mutex::new(Vec::new()),
        }
    }

    /// An index of the same shape without vectors.
    #[must_use]
    pub fn empty_like(&self) -> Self {
        Self::empty(self.config.clone())
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    /// The number of keys.
    pub fn len(&self) -> usize {
        self.graph.len() - self.free.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    pub fn contains(&self, key: i64) -> bool {
        self.slots.contains_key(&key)
    }

    /// Makes room for `nodes` vectors in all. More room or threads than before start the
    /// level generators anew.
    pub fn reserve(&mut self, nodes: usize, threads: usize) {
        let nodes = nodes.max(self.capacity);
        self.workers.threads = threads;
        *self.workers.turn.get_mut() = 0;
        if nodes <= self.capacity && threads <= self.threads {
            return;
        }
        self.threads = threads;
        if nodes == 0 {
            return;
        }
        self.capacity = nodes;
        self.workers.generators = vec![LevelGenerator::new(); threads];
        self.graph.reserve(nodes);
        self.slots.reserve(nodes.saturating_sub(self.slots.len()));
    }

    fn new_level(&mut self, worker: usize) -> Result<i16> {
        let inverse_log_m = 1.0 / (self.config.m as f64).ln();
        self.workers
            .generators
            .get_mut(worker)
            .map(|generator| generator.level(inverse_log_m))
            .ok_or_else(|| Error::internal("Reserve capacity ahead of insertions!"))
    }

    /// Stores a node without linking it.
    fn store(&mut self, key: i64, vector: &[f32], level: i16) -> u32 {
        let slot = self.graph.len() as u32;
        self.graph.keys.push(key);
        self.graph.vectors.push(self.config.metric.point(vector));
        self.graph.links.add(level);
        self.slots.insert(key, slot);
        self.vector_arenas.allocate(size_of_val(vector));
        self.node_arenas.allocate(self.node_bytes(level));
        slot
    }

    /// The key, the level and the lists of a node.
    fn node_bytes(&self, level: i16) -> usize {
        10 + self.list_bytes(0) + level.max(0) as usize * self.list_bytes(1)
    }

    fn list_bytes(&self, level: usize) -> usize {
        let capacity = if level == 0 { self.config.m0 } else { self.config.m };
        4 * (capacity + 1)
    }

    fn check(&self, key: i64, vector: &[f32]) -> Result<()> {
        if vector.len() != self.config.dimensions {
            return Err(Error::internal("the vector has other dimensions than the index"));
        }
        if key == REMOVED || self.contains(key) {
            return Err(Error::internal(
                "Duplicate keys not allowed in high-level wrappers",
            ));
        }
        Ok(())
    }

    /// Adds one vector. The caller has reserved room for it.
    pub fn add(&mut self, key: i64, vector: &[f32]) -> Result<()> {
        self.check(key, vector)?;
        let worker = self
            .workers
            .take_turn()
            .ok_or_else(|| Error::internal("Reserve capacity ahead of insertions!"))?;
        let mut scratch = self.take_scratch();
        if let Some(slot) = self.free.pop_front() {
            let point = self.config.metric.point(vector);
            with_kernel!(self.config.metric, K => self.graph.relink::<K>(slot, point, &mut scratch));
            self.graph.vectors.replace(slot, point);
            self.graph.keys[slot as usize] = key;
            self.slots.insert(key, slot);
        } else {
            let level = self.new_level(worker)?;
            if self.graph.len() >= self.capacity {
                return Err(Error::internal("Reserve capacity ahead of insertions!"));
            }
            let slot = self.store(key, vector, level);
            with_kernel!(self.config.metric, K => self.graph.link_new::<K>(slot, &mut scratch));
        }
        self.return_scratch(scratch);
        Ok(())
    }

    /// Starts filling an empty index. The caller runs the build to its end, on as many
    /// threads as it likes; one thread gives the graph of as many calls of [`Self::add`].
    pub fn build(mut self, keys: &[i64], vectors: &[f32], threads: usize) -> Result<Build> {
        if self.graph.len() != 0 || vectors.len() != keys.len() * self.config.dimensions {
            return Err(Error::internal("an index is built once, from one vector per key"));
        }
        self.reserve(keys.len(), threads);
        for (vector, &key) in vectors.chunks_exact(self.config.dimensions).zip(keys) {
            self.check(key, vector)?;
            let level = self.new_level(0)?;
            self.store(key, vector, level);
        }
        Ok(Build {
            index: self,
            next: AtomicU32::new(0),
        })
    }

    /// Removes a key. Its node stays in the graph for a later vector.
    pub fn remove(&mut self, key: i64) -> bool {
        let Some(slot) = self.slots.remove(&key) else {
            return false;
        };
        self.free.push_back(slot);
        self.graph.keys[slot as usize] = REMOVED;
        true
    }

    /// Puts the nodes that are visited together next to each other.
    pub fn compact(&mut self) {
        if self.graph.len() == 0 {
            return;
        }
        let order = with_kernel!(self.config.metric, K => self.graph.clustered_order::<K>());
        self.graph.permute(&order);
        self.measure();
        self.index_keys();
    }

    fn index_keys(&mut self) {
        self.slots.clear();
        self.free.clear();
        for (slot, &key) in self.graph.keys.iter().enumerate() {
            if key == REMOVED {
                self.free.push_back(slot as u32);
            } else {
                self.slots.insert(key, slot as u32);
            }
        }
    }

    /// The nearest vectors, nearest first, among the keys that `allowed` accepts.
    pub fn search(
        &self,
        query: &[f32],
        count: usize,
        ef_search: usize,
        mut allowed: impl FnMut(i64) -> bool,
    ) -> Result<Vec<Neighbor>> {
        if query.len() != self.config.dimensions {
            return Err(Error::internal("the query has other dimensions than the index"));
        }
        self.workers.take_turn();
        if count == 0 {
            return Ok(Vec::new());
        }
        let mut scratch = self.take_scratch();
        let allowed = |key| key != REMOVED && allowed(key);
        let limit = ef_search.max(count);
        let query = self.config.metric.point(query);
        let found = with_kernel!(self.config.metric, K => {
            self.graph.search::<K>(query, limit, allowed, &mut scratch)
        });
        let neighbors = found
            .iter()
            .take(count)
            .map(|candidate| Neighbor {
                key: self.graph.keys[candidate.slot as usize],
                distance: candidate.distance,
            })
            .collect();
        self.return_scratch(scratch);
        Ok(neighbors)
    }

    fn take_scratch(&self) -> Scratch {
        self.scratch
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop()
            .unwrap_or_default()
    }

    fn return_scratch(&self, scratch: Scratch) {
        self.scratch
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(scratch);
    }

    pub fn stats(&self) -> Stats {
        /// `sizeof(context_t)` and `sizeof(node_t)` of the reference.
        const THREAD_BYTES: usize = 192;
        const NODE_BYTES: usize = 8;
        let max_level = self.graph.entry().level.max(0) as usize;
        let mut levels = vec![LevelStats::default(); max_level];
        let mut allocated = 0;
        for slot in 0..self.graph.len() as u32 {
            let highest = self.graph.links.level(slot);
            allocated += self.node_bytes(highest);
            for (level, stats) in levels.iter_mut().enumerate().take(highest as usize + 1) {
                let list = self.graph.links.list(slot, level as i16);
                stats.nodes += 1;
                stats.edges += list.len();
                stats.max_edges += list.capacity();
                stats.allocated_bytes += 10 + self.list_bytes(level);
            }
        }
        Stats {
            count: self.len(),
            capacity: self.capacity,
            memory_usage: allocated
                + self.capacity * NODE_BYTES
                + self.threads * THREAD_BYTES
                + self.node_arenas.wasted
                + self.node_arenas.free()
                + self.vector_arenas.total,
            max_level,
            levels,
        }
    }

    /// Writes the index in the format of `USearch`, as if the keys in `hidden` had been removed.
    pub fn save(&self, hidden: &HashSet<i64>, output: &mut dyn FnMut(&[u8]) -> Result<()>) -> Result<()> {
        stream::save(&self.config, &self.graph, self.len(), hidden, output)
    }

    /// Replaces the index with a saved one, prepared for `threads` threads.
    pub fn load(&mut self, threads: usize, input: &mut dyn FnMut(&mut [u8]) -> Result<()>) -> Result<()> {
        let (config, graph) = stream::load(&self.config, input)?;
        *self = Self::empty(config);
        self.graph = graph;
        self.reserve(self.graph.len(), threads);
        self.measure();
        self.index_keys();
        Ok(())
    }

    /// Allocates the nodes in slot order, as loading and compacting do.
    fn measure(&mut self) {
        self.node_arenas = Arenas::new(64);
        self.vector_arenas = Arenas::new(8);
        for slot in 0..self.graph.len() as u32 {
            self.node_arenas
                .allocate(self.node_bytes(self.graph.links.level(slot)));
            self.vector_arenas.allocate(4 * self.config.dimensions);
        }
    }
}

/// An index whose nodes are stored and are being linked. No node is added meanwhile, so the
/// threads change neighbor lists only.
#[derive(Debug)]
pub struct Build {
    index: Hnsw,
    /// The first node that no thread took yet.
    next: AtomicU32,
}

impl Build {
    /// Links nodes until none is left or `interrupted` says so.
    pub fn run(&self, interrupted: &dyn Fn() -> bool) {
        const BATCH: u32 = 32;
        let graph = &self.index.graph;
        let nodes = graph.len() as u32;
        let mut scratch = Scratch::default();
        while !interrupted() {
            let first = self.next.fetch_add(BATCH, Ordering::Relaxed);
            if first >= nodes {
                return;
            }
            for slot in first..first.saturating_add(BATCH).min(nodes) {
                with_kernel!(self.index.config.metric, K => graph.link_new::<K>(slot, &mut scratch));
            }
        }
    }

    /// The index, once every thread has run to its end.
    pub fn finish(self) -> Hnsw {
        self.index
    }
}
