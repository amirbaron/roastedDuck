//! The proximity graph over slots: how nodes are linked and how queries walk the links.

use std::sync::{Mutex, PoisonError};

use crate::Config;
use crate::candidates::{Candidate, Frontier, Nearest};
use crate::links::Links;
use crate::metric::Kernel;
use crate::vectors::{Point, Vectors};
use crate::visits::Visits;

/// The key of a removed node. The node stays in the graph, because others are reached through
/// it, until a new vector takes its slot.
pub(crate) const REMOVED: i64 = i64::MAX;

/// Where every traversal starts: a node of the highest level.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Entry {
    pub slot: u32,
    /// Negative while the graph is empty.
    pub level: i16,
}

#[derive(Debug)]
pub(crate) struct Graph {
    m: usize,
    m0: usize,
    pub ef_construction: usize,
    pub links: Links,
    pub keys: Vec<i64>,
    pub vectors: Vectors,
    /// Held while a node of a new highest level is linked.
    entry: Mutex<Entry>,
}

/// The working memory of one traversal.
#[derive(Debug, Default)]
pub(crate) struct Scratch {
    visits: Visits,
    frontier: Frontier,
    nearest: Nearest,
    refined: Nearest,
    /// The neighbors a node was given, with their levels.
    linked: Vec<(i16, u32)>,
}

/// The node being linked. Its vector is kept separately, because the stored one is still
/// that of the removed node whose slot it takes.
#[derive(Clone, Copy)]
struct Linked<'a> {
    slot: u32,
    point: Point<'a>,
}

impl Graph {
    pub fn new(config: &Config) -> Self {
        Self {
            m: config.m,
            m0: config.m0,
            ef_construction: config.ef_construction,
            links: Links::new(config.m, config.m0),
            keys: Vec::new(),
            vectors: Vectors::new(config.dimensions),
            entry: Mutex::new(Entry { slot: 0, level: -1 }),
        }
    }

    /// The number of nodes, removed ones included.
    pub fn len(&self) -> usize {
        self.keys.len()
    }

    pub fn entry(&self) -> Entry {
        *self.entry.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn set_entry(&mut self, entry: Entry) {
        *self.entry.get_mut().unwrap_or_else(PoisonError::into_inner) = entry;
    }

    pub fn reserve(&mut self, nodes: usize) {
        let more = nodes.saturating_sub(self.len());
        self.links.reserve(nodes);
        self.keys.reserve_exact(more);
        self.vectors.reserve(nodes);
    }

    #[inline]
    fn distance<K: Kernel>(&self, query: Point<'_>, slot: u32) -> f32 {
        K::distance(query, self.vectors.get(slot))
    }

    /// Links a node whose key, vector and level are stored already.
    pub fn link_new<K: Kernel>(&self, slot: u32, scratch: &mut Scratch) {
        let level = self.links.level(slot);
        let guard = self.entry.lock().unwrap_or_else(PoisonError::into_inner);
        let entry = *guard;
        let mut highest = None;
        if level > entry.level {
            highest = Some(guard);
        } else {
            drop(guard);
        }
        let node = Linked {
            slot,
            point: self.vectors.get(slot),
        };
        if entry.level >= 0 {
            let closest = self.descend::<K>(node.point, entry, level);
            self.link_levels::<K>(node, closest, level.min(entry.level), scratch);
        }
        if let Some(mut guard) = highest {
            *guard = Entry { slot, level };
        }
    }

    /// Links a new vector in the slot of a removed node, which keeps its level.
    pub fn relink<K: Kernel>(&self, slot: u32, point: Point<'_>, scratch: &mut Scratch) {
        let level = self.links.level(slot);
        let entry = self.entry();
        // The entry has no neighbors of its own to start from once it is cleared, so a node
        // of the highest level starts at the entry itself.
        let closest = if level == entry.level {
            entry.slot
        } else {
            self.descend::<K>(point, entry, level)
        };
        self.link_levels::<K>(Linked { slot, point }, closest, level.min(entry.level), scratch);
    }

    /// Gives the node its lists on all levels before others link to it, so that another thread
    /// never walks to a node that leads nowhere yet.
    fn link_levels<K: Kernel>(
        &self,
        node: Linked<'_>,
        mut closest: u32,
        highest: i16,
        scratch: &mut Scratch,
    ) {
        scratch.linked.clear();
        for level in (0..=highest).rev() {
            self.search_neighbors::<K>(node, closest, level, scratch);
            self.keep_diverse::<K>(node, &mut scratch.nearest, self.m);
            let slots = scratch.nearest.as_slice().iter().map(|candidate| candidate.slot);
            self.links.list(node.slot, level).replace(slots.clone());
            scratch.linked.extend(slots.map(|slot| (level, slot)));
            if let Some(nearest) = scratch.nearest.as_slice().first() {
                closest = nearest.slot;
            }
        }
        for &(level, neighbor) in &scratch.linked {
            self.link_back::<K>(node, neighbor, level, &mut scratch.refined);
        }
    }

    /// Adds the node to the list of a neighbor. A full list keeps the most diverse ones.
    fn link_back<K: Kernel>(&self, node: Linked<'_>, neighbor: u32, level: i16, refined: &mut Nearest) {
        let _lock = self.links.lock(neighbor);
        let list = self.links.list(neighbor, level);
        if list.iter().any(|slot| slot == node.slot) {
            return;
        }
        if list.len() < list.capacity() {
            list.push(node.slot);
            return;
        }
        let center = self.vectors.get(neighbor);
        refined.clear();
        refined.insert(Candidate {
            distance: K::distance(node.point, center),
            slot: node.slot,
        });
        for slot in list.iter() {
            refined.insert(Candidate {
                distance: self.distance::<K>(center, slot),
                slot,
            });
        }
        self.keep_diverse::<K>(node, refined, list.capacity());
        list.replace(refined.as_slice().iter().map(|candidate| candidate.slot));
    }

    fn keep_diverse<K: Kernel>(&self, node: Linked<'_>, candidates: &mut Nearest, needed: usize) {
        let point = |slot| {
            if slot == node.slot {
                node.point
            } else {
                self.vectors.get(slot)
            }
        };
        candidates.keep_diverse(needed, |left, right| K::distance(point(left), point(right)));
    }

    /// Walks the upper levels greedily, from the entry down to the level above `level`.
    pub fn descend<K: Kernel>(&self, query: Point<'_>, entry: Entry, level: i16) -> u32 {
        let mut closest = entry.slot;
        let mut distance = self.distance::<K>(query, closest);
        for level in (level + 1..=entry.level).rev() {
            loop {
                let from = closest;
                for slot in self.links.list(from, level).iter() {
                    let candidate = self.distance::<K>(query, slot);
                    if candidate < distance {
                        (closest, distance) = (slot, candidate);
                    }
                }
                if closest == from {
                    break;
                }
            }
        }
        closest
    }

    /// Collects the candidates a node is linked to on one level. The node itself is walked
    /// through when it takes the slot of a removed one, but is not a candidate.
    fn search_neighbors<K: Kernel>(&self, node: Linked<'_>, start: u32, level: i16, scratch: &mut Scratch) {
        let limit = self.ef_construction;
        let Scratch {
            visits,
            frontier,
            nearest,
            ..
        } = scratch;
        visits.start(self.len());
        frontier.clear();
        nearest.clear();
        let mut radius = self.distance::<K>(node.point, start);
        let first = Candidate {
            distance: radius,
            slot: start,
        };
        visits.insert(start);
        frontier.push(first);
        if start != node.slot {
            nearest.insert(first);
        }
        while let Some(candidate) = frontier.nearest() {
            if candidate.distance > radius && nearest.len() == limit {
                break;
            }
            frontier.pop();
            for slot in self.links.list(candidate.slot, level).iter() {
                if !visits.insert(slot) {
                    continue;
                }
                let distance = self.distance::<K>(node.point, slot);
                if nearest.len() < limit || distance < radius {
                    let successor = Candidate { distance, slot };
                    frontier.push(successor);
                    if slot != node.slot {
                        nearest.insert_bounded(successor, limit);
                    }
                    radius = nearest.radius().unwrap_or(radius);
                }
            }
        }
    }

    /// The nearest nodes whose keys are allowed, at most `limit` of them. Others are walked
    /// through all the same.
    pub fn search<'a, K: Kernel>(
        &self,
        query: Point<'_>,
        limit: usize,
        mut allowed: impl FnMut(i64) -> bool,
        scratch: &'a mut Scratch,
    ) -> &'a [Candidate] {
        let Scratch {
            visits,
            frontier,
            nearest,
            ..
        } = scratch;
        frontier.clear();
        nearest.clear();
        if self.len() == 0 {
            return nearest.as_slice();
        }
        let start = self.descend::<K>(query, self.entry(), 0);
        visits.start(self.len());
        let mut radius = self.distance::<K>(query, start);
        let first = Candidate {
            distance: radius,
            slot: start,
        };
        visits.insert(start);
        frontier.push(first);
        if allowed(self.keys[start as usize]) {
            nearest.insert(first);
        }
        while let Some(candidate) = frontier.nearest() {
            if candidate.distance > radius && nearest.len() == limit {
                break;
            }
            frontier.pop();
            for slot in self.links.list(candidate.slot, 0).iter() {
                if !visits.insert(slot) {
                    continue;
                }
                let distance = self.distance::<K>(query, slot);
                if nearest.len() < limit || distance < radius {
                    let successor = Candidate { distance, slot };
                    frontier.push(successor);
                    if allowed(self.keys[slot as usize]) {
                        nearest.insert_bounded(successor, limit);
                        radius = nearest.radius().unwrap_or(radius);
                    }
                }
            }
        }
        nearest.as_slice()
    }

    /// The order that places nodes of a level and a region of the graph next to each other.
    pub fn clustered_order<K: Kernel>(&self) -> Vec<u32> {
        let entry = self.entry();
        let mut order: Vec<(i16, u32, u32)> = (0..self.len() as u32)
            .map(|slot| {
                let cluster = self.descend::<K>(self.vectors.get(slot), entry, 0);
                (self.links.level(slot), cluster, slot)
            })
            .collect();
        order.sort_by(|left, right| right.0.cmp(&left.0).then_with(|| left.1.cmp(&right.1)));
        order.into_iter().map(|(_, _, slot)| slot).collect()
    }

    /// Moves every node to the position of its slot in `order`.
    pub fn permute(&mut self, order: &[u32]) {
        let mut positions = vec![0; order.len()];
        for (position, &slot) in order.iter().enumerate() {
            positions[slot as usize] = position as u32;
        }
        let mut links = Links::new(self.m, self.m0);
        links.reserve(order.len());
        let mut keys = Vec::with_capacity(self.keys.capacity());
        let mut vectors = self.vectors.like();
        vectors.reserve(self.keys.capacity());
        for (position, &slot) in order.iter().enumerate() {
            let level = self.links.level(slot);
            links.add(level);
            for level in 0..=level {
                let slots = self.links.list(slot, level).iter();
                links
                    .list(position as u32, level)
                    .replace(slots.map(|slot| positions[slot as usize]));
            }
            keys.push(self.keys[slot as usize]);
            vectors.push(self.vectors.get(slot));
        }
        let entry = self.entry();
        self.set_entry(Entry {
            slot: positions[entry.slot as usize],
            level: entry.level,
        });
        (self.links, self.keys, self.vectors) = (links, keys, vectors);
    }
}
