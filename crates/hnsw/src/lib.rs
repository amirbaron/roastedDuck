//! The hierarchical navigable small world graph behind `USING HNSW`.
//!
//! A port of the parts of `USearch` 2.26.1 (<https://github.com/unum-cloud/usearch>, Apache
//! License 2.0) that `DuckDB`'s `vss` extension uses. A graph built by one thread is the same,
//! node for node, as the one the extension builds, so both engines find the same neighbors and
//! can go on with each other's indexes. The algorithm is Malkov and Yashunin's:
//! <https://arxiv.org/abs/1603.09320>.

mod candidates;
mod graph;
mod index;
mod levels;
mod links;
mod metric;
mod stream;
mod usage;
mod vectors;
mod visits;

#[cfg(test)]
mod tests;

use roastedduck_common::{Error, ErrorKind, Result};

pub use index::{Build, Hnsw, LevelStats, Neighbor, Stats};
pub use metric::Metric;

/// The shape of an index.
#[derive(Clone, Debug, PartialEq)]
pub struct Config {
    pub dimensions: usize,
    pub metric: Metric,
    /// Neighbors per node above the base level.
    pub m: usize,
    /// Neighbors per node on the base level.
    pub m0: usize,
    /// Candidates considered when a node is linked.
    pub ef_construction: usize,
    /// Candidates considered by a query.
    pub ef_search: usize,
}

/// DuckDB reports an exception of `USearch` without a type.
fn invalid(message: &'static str) -> Error {
    Error::new(ErrorKind::Invalid, message)
}

impl Config {
    pub const fn new(dimensions: usize, metric: Metric) -> Self {
        Self {
            dimensions,
            metric,
            m: 16,
            m0: 32,
            ef_construction: 128,
            ef_search: 64,
        }
    }

    pub fn validate(&self) -> Result<()> {
        // A list is a 32-bit count and its slots, and all of them are addressed in bytes.
        const LARGEST: usize = u32::MAX as usize / 4;
        if self.dimensions == 0 {
            return Err(invalid("Vectors must have at least one dimension"));
        }
        if self.m < 2 {
            return Err(invalid(
                "Connectivity must be at least 2, otherwise the index degenerates into ropes",
            ));
        }
        if self.m0 < self.m {
            return Err(invalid(
                "Base layer should be at least as connected as the rest of the graph",
            ));
        }
        if self.m0 > LARGEST {
            return Err(invalid("Connectivity is too large"));
        }
        Ok(())
    }
}
