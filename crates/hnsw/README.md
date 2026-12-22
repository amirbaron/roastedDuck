# HNSW graph

The index behind `USING HNSW` in roastedDuck's vss extension: a Rust port of the parts of
[USearch](https://github.com/unum-cloud/usearch) 2.26.1 that DuckDB's extension uses. It has no C/C++
code and depends only on `roastedduck-common`.

The algorithm is Malkov and Yashunin's [HNSW](https://arxiv.org/abs/1603.09320). The port keeps what
decides the graph: the random levels, the order of equally distant candidates, and the rounding of the
distances. One thread therefore builds the same graph as USearch, and a saved index has the same bytes.

| File | Content |
| --- | --- |
| `index.rs` | Keys, free slots, and the calls the storage layer makes |
| `graph.rs` | Linking nodes, searching, and reordering the graph |
| `links.rs` | Neighbor lists that several threads can change |
| `candidates.rs` | The two queues of a traversal, and the choice of diverse neighbors |
| `metric.rs` | Distances |
| `vectors.rs` | The vectors and their lengths |
| `levels.rs`, `visits.rs` | Random levels, and the nodes a traversal has seen |
| `stream.rs` | The saved form |
| `usage.rs` | The memory USearch would report |

Removing a key leaves its node in the graph, because other nodes are reached through it. A later vector
takes the slot. A build with several threads links nodes concurrently, so its graph differs from
run to run.
