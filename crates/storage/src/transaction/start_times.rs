//! When a transaction started in each database.

use std::sync::OnceLock;

use super::DatabaseId;

/// The start time of a transaction in each database it looked into. Scans read it for every
/// chunk on every thread, so reading takes no lock: times are only ever added at the end.
#[derive(Debug, Default)]
pub(super) struct StartTimes {
    first: Next,
}

type Next = OnceLock<Box<StartTime>>;

#[derive(Debug)]
struct StartTime {
    database: DatabaseId,
    start: u64,
    next: Next,
}

impl StartTimes {
    /// The start time in `database`, if the transaction looked into it.
    pub fn get(&self, database: DatabaseId) -> Option<u64> {
        self.iter()
            .find(|(started, _)| *started == database)
            .map(|(_, start)| start)
    }

    pub fn iter(&self) -> impl Iterator<Item = (DatabaseId, u64)> + '_ {
        std::iter::successors(self.first.get(), |time| time.next.get())
            .map(|time| (time.database, time.start))
    }

    /// Adds the start time in another database; the caller makes sure that nobody else does.
    pub fn push(&self, database: DatabaseId, start: u64) {
        let mut time = Box::new(StartTime {
            database,
            start,
            next: Next::new(),
        });
        let mut end = &self.first;
        while let Err(returned) = end.set(time) {
            time = returned;
            let Some(last) = end.get() else { return };
            end = &last.next;
        }
    }
}

impl Drop for StartTimes {
    /// One after the other: a long list would need a stack frame for each.
    fn drop(&mut self) {
        let mut next = self.first.take();
        while let Some(mut time) = next {
            next = time.next.take();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_are_found_by_database() {
        let times = StartTimes::default();
        let databases: Vec<DatabaseId> = (0..100_000).map(|_| DatabaseId::unique()).collect();
        assert_eq!(times.get(databases[0]), None);
        for (start, &database) in databases.iter().enumerate().take(3) {
            times.push(database, start as u64);
        }
        assert_eq!(times.get(databases[2]), Some(2));
        assert_eq!(times.get(databases[3]), None);
        assert_eq!(times.iter().count(), 3);
        // A long list is dropped without recursion.
        let mut long = StartTimes::default();
        for &database in &databases {
            let rest = std::mem::take(&mut long.first);
            long.push(database, 0);
            if let Some(first) = long.first.get_mut() {
                first.next = rest;
            }
        }
        assert_eq!(long.iter().count(), databases.len());
    }
}
