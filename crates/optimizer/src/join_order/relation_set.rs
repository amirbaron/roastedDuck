//! Sets of join relations (DuckDB's `JoinRelationSet` and `JoinRelationSetManager`).
//!
//! Every set exists once, so that sets compare and index tables by their [`SetId`], as
//! DuckDB's do by address. A set is a bit mask, wide enough for all relations of the tree.

use std::collections::HashMap;

/// An interned set of relations.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SetId(u32);

impl SetId {
    pub const EMPTY: Self = Self(0);

    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    const fn index(self) -> usize {
        self.0 as usize
    }
}

/// All sets of the relations of one join tree.
#[derive(Debug)]
pub struct RelationSets {
    /// The words of one mask.
    width: usize,
    masks: Vec<u64>,
    ids: HashMap<Box<[u64]>, SetId>,
    /// The mask of the set being looked up.
    scratch: Vec<u64>,
}

impl RelationSets {
    pub fn new(relation_count: usize) -> Self {
        let width = relation_count.div_ceil(64).max(1);
        let mut sets = Self {
            width,
            masks: Vec::new(),
            ids: HashMap::new(),
            scratch: vec![0; width],
        };
        let empty = sets.intern();
        debug_assert_eq!(empty, SetId::EMPTY);
        sets
    }

    fn intern(&mut self) -> SetId {
        if let Some(&id) = self.ids.get(self.scratch.as_slice()) {
            return id;
        }
        let id = SetId((self.masks.len() / self.width) as u32);
        self.masks.extend_from_slice(&self.scratch);
        self.ids.insert(self.scratch.as_slice().into(), id);
        id
    }

    fn mask(&self, set: SetId) -> &[u64] {
        &self.masks[set.index() * self.width..][..self.width]
    }

    fn combine(&mut self, a: SetId, b: SetId, operation: impl Fn(u64, u64) -> u64) -> SetId {
        for word in 0..self.width {
            self.scratch[word] = operation(
                self.masks[a.index() * self.width + word],
                self.masks[b.index() * self.width + word],
            );
        }
        self.intern()
    }

    /// The set of the given relations.
    pub fn of(&mut self, relations: impl IntoIterator<Item = usize>) -> SetId {
        self.scratch.fill(0);
        for relation in relations {
            self.scratch[relation / 64] |= 1 << (relation % 64);
        }
        self.intern()
    }

    pub fn single(&mut self, relation: usize) -> SetId {
        self.of([relation])
    }

    pub fn union(&mut self, a: SetId, b: SetId) -> SetId {
        self.combine(a, b, |a, b| a | b)
    }

    pub fn intersection(&mut self, a: SetId, b: SetId) -> SetId {
        self.combine(a, b, |a, b| a & b)
    }

    pub fn difference(&mut self, a: SetId, b: SetId) -> SetId {
        self.combine(a, b, |a, b| a & !b)
    }

    /// Whether all relations of `subset` are in `set`, also if there are none.
    pub fn contains(&self, set: SetId, subset: SetId) -> bool {
        self.mask(set)
            .iter()
            .zip(self.mask(subset))
            .all(|(set, subset)| subset & !set == 0)
    }

    pub fn contains_relation(&self, set: SetId, relation: usize) -> bool {
        self.mask(set)[relation / 64] & (1 << (relation % 64)) != 0
    }

    pub fn intersects(&self, a: SetId, b: SetId) -> bool {
        self.mask(a).iter().zip(self.mask(b)).any(|(a, b)| a & b != 0)
    }

    pub fn count(&self, set: SetId) -> usize {
        self.mask(set).iter().map(|word| word.count_ones() as usize).sum()
    }

    /// The relations of a set, in increasing order.
    pub fn relations(&self, set: SetId) -> impl DoubleEndedIterator<Item = usize> + '_ {
        self.mask(set).iter().enumerate().flat_map(|(index, &word)| {
            let mut rest = word;
            let mut bits = [0u8; 64];
            let mut count = 0;
            while rest != 0 {
                bits[count] = rest.trailing_zeros() as u8;
                count += 1;
                rest &= rest - 1;
            }
            bits.into_iter()
                .take(count)
                .map(move |bit| index * 64 + bit as usize)
        })
    }

    /// The smallest relation of a set.
    pub fn first(&self, set: SetId) -> Option<usize> {
        self.mask(set)
            .iter()
            .position(|&word| word != 0)
            .map(|index| index * 64 + self.mask(set)[index].trailing_zeros() as usize)
    }
}

/// A value for some of the sets.
#[derive(Debug)]
pub struct SetMap<T>(Vec<Option<T>>);

impl<T> Default for SetMap<T> {
    fn default() -> Self {
        Self(Vec::new())
    }
}

impl<T> SetMap<T> {
    pub fn get(&self, set: SetId) -> Option<&T> {
        self.0.get(set.index())?.as_ref()
    }

    pub fn insert(&mut self, set: SetId, value: T) {
        if self.0.len() <= set.index() {
            self.0.resize_with(set.index() + 1, || None);
        }
        self.0[set.index()] = Some(value);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sets_are_interned() {
        for offset in [0, 62, 100] {
            let mut sets = RelationSets::new(offset + 4);
            let left = sets.of([offset + 3, offset + 1]);
            let right = sets.of([offset + 2, offset + 3]);
            let union = sets.union(left, right);
            assert_eq!(
                sets.relations(union).collect::<Vec<_>>(),
                [offset + 1, offset + 2, offset + 3]
            );
            assert_eq!(union, sets.of([offset + 1, offset + 2, offset + 3]));
            assert_eq!(sets.intersection(left, right), sets.single(offset + 3));
            assert_eq!(sets.difference(left, right), sets.single(offset + 1));
            assert!(sets.contains(union, left) && !sets.contains(left, union));
            assert!(sets.contains(left, SetId::EMPTY));
            assert!(sets.intersects(left, right) && !sets.intersects(left, SetId::EMPTY));
            assert_eq!((sets.count(union), sets.first(union)), (3, Some(offset + 1)));
        }
    }
}
