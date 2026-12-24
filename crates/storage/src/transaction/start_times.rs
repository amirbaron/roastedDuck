//! When a transaction started in each database.

use std::sync::OnceLock;

use super::DatabaseId;

/// The start time of a transaction in each database it looked into. Scans read it for every
/// chunk on every thread, so reading takes no lock: a tree that only ever grows, with the
/// bits of the database ids as the way to their nodes. Its depth stays small however many
/// databases there are.
#[derive(Debug, Default)]
pub(super) struct StartTimes {
    root: Child,
}

type Child = OnceLock<Box<StartTime>>;

/// The bits of a database id that choose the child at every level.
const BITS_PER_LEVEL: u32 = 2;

#[derive(Debug)]
struct StartTime {
    database: DatabaseId,
    start: u64,
    children: [Child; 1 << BITS_PER_LEVEL],
}

impl StartTimes {
    /// The start time in `database`, if the transaction looked into it.
    pub fn get(&self, database: DatabaseId) -> Option<u64> {
        self.find(database).ok().map(|time| time.start)
    }

    /// The node of `database`, or the place for it.
    fn find(&self, database: DatabaseId) -> Result<&StartTime, &Child> {
        let mut child = &self.root;
        let mut path = database.0;
        while let Some(time) = child.get() {
            if time.database == database {
                return Ok(time);
            }
            child = &time.children[path as usize % (1 << BITS_PER_LEVEL)];
            path >>= BITS_PER_LEVEL;
        }
        Err(child)
    }

    /// Adds the start time in another database; the caller makes sure that nobody else adds
    /// one now.
    pub fn insert(&self, database: DatabaseId, start: u64) {
        if let Err(place) = self.find(database) {
            let _ = place.set(Box::new(StartTime {
                database,
                start,
                children: Default::default(),
            }));
        }
    }

    /// Calls `visit` for each database the transaction looked into.
    pub fn for_each_database(&self, mut visit: impl FnMut(DatabaseId)) {
        fn descend(child: &Child, visit: &mut impl FnMut(DatabaseId)) {
            if let Some(time) = child.get() {
                visit(time.database);
                for child in &time.children {
                    descend(child, visit);
                }
            }
        }
        descend(&self.root, &mut visit);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_are_found_by_database() {
        let times = StartTimes::default();
        let ids: Vec<u64> = (0..2000)
            .chain([u64::MAX, u64::MAX >> 1, 1 << 63, 1 << 40])
            .collect();
        for (start, &id) in ids.iter().enumerate() {
            assert_eq!(times.get(DatabaseId(id)), None);
            times.insert(DatabaseId(id), start as u64);
        }
        for (start, &id) in ids.iter().enumerate() {
            assert_eq!(times.get(DatabaseId(id)), Some(start as u64));
        }
        assert_eq!(times.get(DatabaseId(2000)), None);
        let mut visited = Vec::new();
        times.for_each_database(|database| visited.push(database.0));
        visited.sort_unstable();
        let mut expected = ids;
        expected.sort_unstable();
        assert_eq!(visited, expected);
    }
}
