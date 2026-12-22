//! The bytes of a saved index: the format of `USearch`, for `f32` vectors, 64-bit keys and
//! 32-bit slots.
//!
//! First the vectors of all nodes in slot order, after their number and their size. Then a
//! head with the version and the types, and the graph: its shape, the level of each node, and
//! for each node its key, its level and its lists. A list takes the room of a full one.

use std::collections::HashSet;

use roastedduck_common::{Error, Result};

use crate::Config;
use crate::graph::{Entry, Graph, REMOVED};
use crate::metric::Metric;
use crate::vectors::Vectors;

const MAGIC: &[u8] = b"usearch";
const VERSION: [u16; 3] = [2, 26, 1];
const HEAD: usize = 64;
/// The kinds of the scalars in a head.
const FLOAT: u8 = 11;
const SLOT: u8 = 15;
const KEY: u8 = 20;
/// The kinds before version 2.10.
const OLD_FLOAT: u8 = 5;
const OLD_SLOT: u8 = 9;
const OLD_KEY: u8 = 11;

const METRICS: [(u8, Metric); 3] = [
    (b'e', Metric::L2Squared),
    (b'c', Metric::Cosine),
    (b'i', Metric::InnerProduct),
];

type Output<'a> = dyn FnMut(&[u8]) -> Result<()> + 'a;
type Input<'a> = dyn FnMut(&mut [u8]) -> Result<()> + 'a;

pub(crate) fn save(
    config: &Config,
    graph: &Graph,
    present: usize,
    hidden: &HashSet<i64>,
    output: &mut Output<'_>,
) -> Result<()> {
    let present = present - hidden.len();
    let nodes = graph.len();
    output(&(nodes as u32).to_le_bytes())?;
    output(&(4 * config.dimensions as u32).to_le_bytes())?;
    let mut buffer = Vec::new();
    for vector in graph.vectors.iter() {
        buffer.clear();
        buffer.extend(vector.iter().flat_map(|value| value.to_le_bytes()));
        output(&buffer)?;
    }
    output(&head(config, present, nodes - present))?;

    let entry = graph.entry();
    let shape = [
        nodes as u64,
        config.m as u64,
        config.m0 as u64,
        i64::from(entry.level) as u64,
        u64::from(entry.slot),
    ];
    output(&shape.map(u64::to_le_bytes).concat())?;
    for slot in 0..nodes as u32 {
        output(&graph.links.level(slot).to_le_bytes())?;
    }
    for slot in 0..nodes as u32 {
        let highest = graph.links.level(slot);
        buffer.clear();
        let key = graph.keys[slot as usize];
        let key = if hidden.contains(&key) { REMOVED } else { key };
        buffer.extend(key.to_le_bytes());
        buffer.extend(highest.to_le_bytes());
        for level in 0..=highest {
            buffer.extend(graph.links.list(slot, level).words().flat_map(u32::to_le_bytes));
        }
        output(&buffer)?;
    }
    Ok(())
}

fn head(config: &Config, present: usize, removed: usize) -> [u8; HEAD] {
    let mut head = [0; HEAD];
    head[..MAGIC.len()].copy_from_slice(MAGIC);
    for (part, bytes) in VERSION.iter().zip(head[MAGIC.len()..].as_chunks_mut::<2>().0) {
        bytes.copy_from_slice(&part.to_le_bytes());
    }
    head[13] = METRICS
        .iter()
        .find(|(_, metric)| *metric == config.metric)
        .map_or(0, |(kind, _)| *kind);
    head[14..17].copy_from_slice(&[FLOAT, KEY, SLOT]);
    let counts = [present, removed, config.dimensions];
    for (count, bytes) in counts.iter().zip(head[17..].as_chunks_mut::<8>().0) {
        bytes.copy_from_slice(&(*count as u64).to_le_bytes());
    }
    head
}

/// The shape of an index: what a head says of it.
struct Head {
    metric: Metric,
    dimensions: usize,
}

fn parse_head(head: &[u8; HEAD]) -> Result<Head> {
    if !head.starts_with(MAGIC) {
        return Err(damaged("Magic header mismatch - the file isn't an index"));
    }
    let version =
        |part: usize| u16::from_le_bytes([head[MAGIC.len() + 2 * part], head[MAGIC.len() + 2 * part + 1]]);
    let kinds = if version(0) == 2 && version(1) < 10 {
        [OLD_FLOAT, OLD_KEY, OLD_SLOT]
    } else {
        [FLOAT, KEY, SLOT]
    };
    if version(0) != VERSION[0] {
        return Err(damaged("File format may be different, please rebuild"));
    }
    if head[15] != kinds[1] {
        return Err(damaged("Key type doesn't match, consider rebuilding"));
    }
    if head[16] != kinds[2] {
        return Err(damaged("Slot type doesn't match, consider rebuilding"));
    }
    let metric = METRICS.iter().find(|(kind, _)| *kind == head[13]);
    match metric {
        Some(&(_, metric)) if head[14] == kinds[0] => Ok(Head {
            metric,
            dimensions: read_u64(&head[33..]) as usize,
        }),
        _ => Err(damaged("Vector type doesn't match, consider rebuilding")),
    }
}

fn damaged(message: &str) -> Error {
    Error::invalid_input(message)
}

fn read_u64(bytes: &[u8]) -> u64 {
    bytes.first_chunk().map_or(0, |bytes| u64::from_le_bytes(*bytes))
}

/// Fills the buffer with `size` bytes. It grows with what was read, because the size comes from the
/// file, which may be damaged.
fn read(input: &mut Input<'_>, buffer: &mut Vec<u8>, size: usize) -> Result<()> {
    const STEP: usize = 1 << 16;
    buffer.clear();
    while buffer.len() < size {
        let start = buffer.len();
        buffer.resize(size.min(start + STEP), 0);
        input(&mut buffer[start..])?;
    }
    Ok(())
}

/// Reads an index. The stored metric and connectivity replace those of `config`. The
/// dimensions are those of the indexed column and have to be the same.
pub(crate) fn load(config: &Config, input: &mut Input<'_>) -> Result<(Config, Graph)> {
    let mut size = [0; 8];
    input(&mut size)?;
    let size = read_u64(&size);
    let (nodes, width) = (size as u32 as usize, (size >> 32) as usize);
    if width != 4 * config.dimensions {
        return Err(damaged("The index has vectors of another size"));
    }
    let mut vectors = Vec::new();
    let mut buffer = vec![0; width];
    for _ in 0..nodes {
        input(&mut buffer)?;
        vectors.extend(
            buffer
                .as_chunks()
                .0
                .iter()
                .map(|bytes| f32::from_le_bytes(*bytes)),
        );
    }

    let mut bytes = [0; HEAD];
    input(&mut bytes)?;
    let head = parse_head(&bytes)?;
    if head.dimensions != config.dimensions {
        return Err(damaged("The index has vectors of another size"));
    }
    let mut shape = [0; 40];
    input(&mut shape)?;
    let shape: Vec<u64> = shape.chunks(8).map(read_u64).collect();
    let mut config = Config {
        metric: head.metric,
        ..config.clone()
    };
    if shape[0] != nodes as u64 {
        return Err(damaged("Index size and the number of vectors doesn't match"));
    }
    if nodes == 0 {
        let graph = Graph::new(&config);
        return Ok((config, graph));
    }
    config.m = shape[1] as usize;
    config.m0 = shape[2] as usize;
    config.validate()?;

    let mut graph = Graph::new(&config);
    graph.vectors = Vectors::from_values(config.dimensions, vectors, config.metric);
    let mut levels = vec![0; 2 * nodes];
    input(&mut levels)?;
    let levels: Vec<i16> = levels
        .as_chunks()
        .0
        .iter()
        .map(|bytes| i16::from_le_bytes(*bytes))
        .collect();
    let entry = Entry {
        slot: shape[4] as u32,
        level: shape[3] as i16,
    };
    let is_entry = |level: Option<&i16>| level == Some(&entry.level);
    if levels.iter().any(|level| !(0..=entry.level).contains(level))
        || !is_entry(levels.get(entry.slot as usize))
    {
        return Err(damaged("The levels of the index are damaged"));
    }
    for (slot, &level) in levels.iter().enumerate() {
        read(
            input,
            &mut buffer,
            10 + 4 * (config.m0 + 1 + level as usize * (config.m + 1)),
        )?;
        if slot == 0 {
            graph.links.reserve(nodes);
        }
        graph.links.add(level);
        graph.keys.push(read_u64(&buffer) as i64);
        let mut lists = &buffer[10..];
        for level in 0..=level {
            let list = graph.links.list(slot as u32, level);
            let (words, rest) = lists.split_at(4 * (list.capacity() + 1));
            lists = rest;
            let mut words = words.as_chunks().0.iter().map(|bytes| u32::from_le_bytes(*bytes));
            let count = words.next().unwrap_or(0) as usize;
            let reachable = |slot: u32| levels.get(slot as usize).is_some_and(|highest| *highest >= level);
            if count > list.capacity() || !words.clone().take(count).all(reachable) {
                return Err(damaged("The links of the index are damaged"));
            }
            list.replace(words.take(count));
        }
    }
    graph.set_entry(entry);
    Ok((config, graph))
}
