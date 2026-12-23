//! The rows of a chunk gathered by their group (DuckDB's `ClusteredAggr`).

use roastedduck_types::STANDARD_VECTOR_SIZE;

use crate::row::RowPtr;

/// What stands for the group of a row.
pub trait RunKey: Copy + Default + PartialEq {
    /// Bits that tell most keys apart.
    fn bits(self) -> u64;
}

/// The number of the group.
impl RunKey for u64 {
    #[inline]
    fn bits(self) -> u64 {
        self
    }
}

/// The row with the states of the group.
impl RunKey for RowPtr {
    #[inline]
    fn bits(self) -> u64 {
        self.as_ptr().addr() as u64
    }
}

/// The rows of a chunk that have one key, or some of them: `rows[start..end]`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct RowRun<K> {
    pub key: K,
    pub start: u32,
    pub end: u32,
}

/// Each half of a chunk is split on its own, so that two rows can be in flight at once.
const HALF: usize = STANDARD_VECTOR_SIZE / 2;
/// How many keys of a half can have a slot of their own (`MAX_HOTKEYS / 2`).
const HOT_KEYS: usize = 16;
/// Room for the rows of a half: `HALF` for every hot key, and `HALF` for the other runs.
const HALF_ROWS: usize = (HOT_KEYS + 1) * HALF;
const TABLE_BITS: u32 = 11;
/// An empty slot of the table of hot keys.
const FREE: u16 = u16::MAX;
const _: () = assert!(HALF < FREE as usize);

/// Splits the rows of a chunk into runs of rows with the same key.
///
/// It pays off when the runs are long: a state then stays in registers while its rows are added,
/// where consecutive updates of the same few states in memory would wait for each other. That is
/// the case for few groups, for sorted keys, and for a few keys that most rows have.
///
/// - The first rows go to the runs of their keys, found with a small hash table.
/// - If these keys were (nearly) sorted, every change of the key begins a new run from there on.
/// - Otherwise a key that is in the table by then keeps its run, and a change to any other key
///   begins a new one.
pub(crate) struct RowRuns<K> {
    halves: [Half<K>; 2],
    /// Whether the rows of a run follow each other in the chunk.
    sorted: bool,
    /// The rows of the first half's runs, then those of the second's.
    rows: Box<[u32]>,
}

impl<K> std::fmt::Debug for RowRuns<K> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RowRuns").finish_non_exhaustive()
    }
}

struct Half<K> {
    /// The run of a hot key by its hash.
    table: Box<[u16; 1 << TABLE_BITS]>,
    /// The first `len` are in use.
    runs: Box<[RowRun<K>; HALF]>,
    len: usize,
    /// The run of the last row.
    last: usize,
}

impl<K: RunKey> Default for RowRuns<K> {
    fn default() -> Self {
        let half = || Half {
            table: Box::new([FREE; 1 << TABLE_BITS]),
            runs: Box::new([RowRun::default(); HALF]),
            len: 0,
            last: 0,
        };
        Self {
            halves: [half(), half()],
            sorted: false,
            rows: vec![0; 2 * HALF_ROWS].into_boxed_slice(),
        }
    }
}

#[inline]
fn slot(key: impl RunKey) -> usize {
    (key.bits().wrapping_mul(0x9E37_79B9_7F4A_7C15) >> (u64::BITS - TABLE_BITS)) as usize
}

impl<K: RunKey> Half<K> {
    /// Adds a row to the run its key has in the table, or to a new one.
    #[inline]
    fn push_hot(&mut self, rows: &mut [u32; HALF_ROWS], key: K, row: u32) {
        let entry = &mut self.table[slot(key)];
        let mut index = usize::from(*entry);
        if index == usize::from(FREE) || self.runs[index].key != key {
            // Another key with the same hash ends its run, and the new one continues behind it.
            let start = if index == usize::from(FREE) {
                (self.len * HALF) as u32
            } else {
                self.runs[index].end
            };
            index = self.len;
            self.len += 1;
            self.runs[index] = RowRun {
                key,
                start,
                end: start,
            };
            #[allow(clippy::cast_possible_truncation, reason = "there are at most HALF runs")]
            {
                *entry = index as u16;
            }
        }
        let run = &mut self.runs[index];
        rows[run.end as usize] = row;
        run.end += 1;
        self.last = index;
    }

    /// Adds the rows from `row` on, whose keys are `keys`. A key that differs from that of the row
    /// before begins a new run, unless `find_hot` and it is in the table.
    fn push_rest(&mut self, rows: &mut [u32; HALF_ROWS], keys: &[K], mut row: u32, find_hot: bool) {
        // A row begins at most one run, and the runs that are not in the table follow each other in
        // the last `HALF` rows. Both therefore have room for `HALF` rows in total.
        assert!(self.len > 0 && self.len <= HOT_KEYS && keys.len() + self.len <= HALF);
        let hot = self.len;
        let mut next = (HOT_KEYS * HALF) as u32;
        let mut index = self.last;
        let mut run = self.runs[index];
        for &key in keys {
            if key != run.key {
                self.runs[index] = run;
                if index >= hot {
                    next = run.end;
                }
                let found = if find_hot {
                    usize::from(self.table[slot(key)])
                } else {
                    usize::from(FREE)
                };
                if found != usize::from(FREE) && self.runs[found].key == key {
                    index = found;
                    run = self.runs[found];
                } else {
                    index = self.len;
                    self.len += 1;
                    run = RowRun {
                        key,
                        start: next,
                        end: next,
                    };
                }
            }
            // SAFETY: a run in the table has a region of `HALF` rows and this half has no more
            // rows than that; for the other runs see above.
            unsafe { *rows.get_unchecked_mut(run.end as usize) = row };
            run.end += 1;
            row += 1;
        }
        self.runs[index] = run;
        for run in &self.runs[..hot] {
            self.table[slot(run.key)] = FREE;
        }
    }
}

impl<K: RunKey> RowRuns<K> {
    /// The shortest run worth a loop of its own (`RUNLENGTH_THRESHOLD`).
    const LONG_RUN: u32 = 6;
    /// With more groups than this, it is faster to add rows one by one if an aggregate takes longer
    /// than a cycle or two for each.
    const FEW_GROUPS: usize = 8;
    /// How many rows decide whether the keys are sorted (`SAMPLE_SIZE`). Smaller chunks are not
    /// split.
    const SAMPLE: usize = 128;

    /// Splits the rows of `keys`, and returns whether most of them are in long runs
    /// (`ClusteredAggr::TryClustered`). Rows with the same key stay in order.
    pub fn split(&mut self, keys: &[K]) -> bool {
        for half in &mut self.halves {
            half.len = 0;
        }
        let count = keys.len();
        if !(Self::SAMPLE..=STANDARD_VECTOR_SIZE).contains(&count) {
            return false;
        }
        let (low, high) = keys.split_at(count / 2);
        let (low_rows, high_rows) = self.rows.split_at_mut(HALF_ROWS);
        let low_rows: &mut [u32; HALF_ROWS] = low_rows.try_into().expect("half of the rows");
        let high_rows: &mut [u32; HALF_ROWS] = high_rows.try_into().expect("half of the rows");
        let [first, second] = &mut self.halves;
        // Adds the rows from `row` to `end` of both halves, or fewer if the table gets full.
        let mut push = |first: &mut Half<K>, second: &mut Half<K>, mut row: usize, end: usize| {
            while row < end && first.len < HOT_KEYS && second.len < HOT_KEYS {
                first.push_hot(low_rows, low[row], row as u32);
                second.push_hot(high_rows, high[row], (low.len() + row) as u32);
                row += 1;
            }
            row
        };
        let mut row = push(first, second, 0, Self::SAMPLE / 2);
        let changes = |keys: &[K]| keys[..row].windows(2).filter(|pair| pair[0] != pair[1]).count();
        self.sorted = changes(low) + changes(high) <= first.len + second.len;
        if !self.sorted {
            row = push(first, second, row, low.len());
        }
        first.push_rest(low_rows, &low[row..], row as u32, !self.sorted);
        second.push_rest(high_rows, &high[row..], (low.len() + row) as u32, !self.sorted);
        let long: u32 = self
            .runs()
            .map(|run| run.end - run.start)
            .filter(|&rows| rows >= Self::LONG_RUN)
            .sum();
        5 * long as usize >= 4 * count
    }

    /// Whether the rows of the last split's runs followed each other.
    pub fn sorted(&self) -> bool {
        self.sorted
    }

    /// Whether the chunk of the last split has few groups.
    pub fn few_groups(&self) -> bool {
        self.halves.iter().all(|half| half.len <= Self::FEW_GROUPS)
    }

    /// The runs of the last split. Those of one key are in the order of their rows.
    pub fn runs(&self) -> impl Iterator<Item = RowRun<K>> {
        let [first, second] = &self.halves;
        let offset = HALF_ROWS as u32;
        first.runs[..first.len]
            .iter()
            .copied()
            .chain(second.runs[..second.len].iter().map(move |run| RowRun {
                key: run.key,
                start: run.start + offset,
                end: run.end + offset,
            }))
    }

    /// The rows the runs refer to.
    pub fn rows(&self) -> &[u32] {
        &self.rows
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Splits `keys` and checks that every row is in exactly one run, with its key and in order.
    fn split(runs: &mut RowRuns<u64>, keys: &[u64]) -> (bool, usize) {
        let long = runs.split(keys);
        let mut last = std::collections::HashMap::new();
        let mut seen = 0;
        for run in runs.runs() {
            assert!(run.start < run.end);
            for &row in &runs.rows()[run.start as usize..run.end as usize] {
                assert_eq!(keys[row as usize], run.key);
                assert!(last.insert(run.key, row).is_none_or(|last| last < row));
                seen += 1;
            }
        }
        if (RowRuns::<u64>::SAMPLE..=STANDARD_VECTOR_SIZE).contains(&keys.len()) {
            assert_eq!(seen, keys.len());
        }
        (long, runs.runs().count())
    }

    /// A few pseudorandom bits for row `row`.
    fn random(row: u64) -> u64 {
        row.wrapping_mul(0xD134_2543_DE82_EF95).rotate_left(29) >> 3
    }

    #[test]
    fn every_row_is_in_a_run_of_its_key() {
        let mut runs = RowRuns::default();
        for count in [0, 1, 127, 128, 129, 1000, 2047, 2048] {
            let keys = |key: &dyn Fn(u64) -> u64| (0..count).map(key).collect::<Vec<_>>();
            for groups in [1, 2, 4, 15, 16, 17, 31, 40, 500, 100_000] {
                split(&mut runs, &keys(&|row| random(row) % groups));
                // Keys that share slots of the table.
                split(&mut runs, &keys(&|row| (random(row) % groups) << 53));
                split(&mut runs, &keys(&|row| row / groups));
            }
            split(&mut runs, &keys(&|row| row));
            split(&mut runs, &keys(&|row| if random(row) % 4 > 0 { 0 } else { row }));
            // Sorted, and random from the middle of a half on.
            split(
                &mut runs,
                &keys(&|row| if row % 1024 < 500 { 7 } else { random(row) }),
            );
        }
    }

    #[test]
    fn long_runs_are_found() {
        let mut runs = RowRuns::default();
        let keys = |key: fn(u64) -> u64| (0..2048).map(key).collect::<Vec<_>>();
        assert_eq!(split(&mut runs, &keys(|_| 5)), (true, 2));
        assert_eq!(split(&mut runs, &keys(|row| random(row) % 4)), (true, 8));
        assert!(split(&mut runs, &keys(|row| row / 8)).0);
        assert!(!split(&mut runs, &keys(|row| row / 4)).0);
        assert!(!split(&mut runs, &keys(random)).0);
        assert!(!split(&mut runs, &vec![0; 4096]).0);
    }
}
