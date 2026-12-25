//! Entries by the name that they have at the server.
use std::collections::{BTreeMap, HashMap};

/// The server can have `"t"` and `"T"` at once. The exact name wins, and without one the
/// spelling that was there first.
#[derive(Debug)]
pub(super) struct Names<T> {
    entries: BTreeMap<String, T>,
    /// The spelling to use for a name in lower case.
    folded: HashMap<String, String>,
}

impl<T> Default for Names<T> {
    fn default() -> Self {
        Self {
            entries: BTreeMap::new(),
            folded: HashMap::new(),
        }
    }
}

impl<T> Names<T> {
    fn spelling<'a>(&'a self, name: &'a str) -> Option<&'a str> {
        if self.entries.contains_key(name) {
            return Some(name);
        }
        self.folded.get(&name.to_ascii_lowercase()).map(String::as_str)
    }

    pub fn get(&self, name: &str) -> Option<&T> {
        self.spelling(name).and_then(|name| self.entries.get(name))
    }

    /// Adds an entry unless there is one with this very name.
    pub fn insert(&mut self, name: String, entry: T) {
        self.folded
            .entry(name.to_ascii_lowercase())
            .or_insert_with(|| name.clone());
        self.entries.entry(name).or_insert(entry);
    }

    pub fn remove(&mut self, name: &str) {
        let Some(name) = self.spelling(name).map(str::to_owned) else {
            return;
        };
        self.entries.remove(&name);
        let folded = name.to_ascii_lowercase();
        let other = self
            .entries
            .keys()
            .find(|other| other.eq_ignore_ascii_case(&name));
        match other {
            Some(other) => self.folded.insert(folded, other.clone()),
            None => self.folded.remove(&folded),
        };
    }

    pub fn values(&self) -> impl Iterator<Item = &T> {
        self.entries.values()
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.folded.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::Names;

    #[test]
    fn the_exact_name_wins_and_the_other_spelling_stays() {
        let mut names = Names::default();
        names.insert("T".into(), 1);
        names.insert("t".into(), 2);
        assert_eq!(names.get("T"), Some(&1));
        assert_eq!(names.get("t"), Some(&2));
        names.remove("T");
        assert_eq!(names.get("T"), Some(&2));
        names.remove("T");
        assert_eq!(names.get("t"), None);
    }
}
