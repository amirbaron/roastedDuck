//! Builds a vector of lists of strings.

use roastedduck_types::{ListEntry, LogicalType, StringHeap, StringT, Vector};

/// The rows of a `VARCHAR[]` result, filled one string at a time.
#[derive(Debug, Default)]
pub struct StringLists {
    entries: Vec<ListEntry>,
    nulls: Vec<usize>,
    strings: Vec<StringT>,
    heap: StringHeap,
    start: usize,
}

impl StringLists {
    /// Adds a string to the current list.
    pub fn push(&mut self, string: &[u8]) {
        self.strings.push(self.heap.add(string));
    }

    /// Ends the current list, which becomes the next row.
    pub fn finish_list(&mut self) {
        self.entries
            .push(ListEntry::new(self.start, self.strings.len() - self.start));
        self.start = self.strings.len();
    }

    /// Makes the next row NULL.
    pub fn push_null_list(&mut self) {
        self.nulls.push(self.entries.len());
        self.finish_list();
    }

    /// The vector of the rows, or with `constant` of the single row.
    pub fn into_vector(self, constant: bool) -> Vector {
        let mut child = Vector::flat(LogicalType::VARCHAR, self.strings.len().max(1));
        child.values_mut::<StringT>()[..self.strings.len()].copy_from_slice(&self.strings);
        child.add_heap(self.heap);
        let rows = self.entries.len();
        let mut result = Vector::flat(LogicalType::list(LogicalType::VARCHAR), rows.max(1));
        result.values_mut::<ListEntry>()[..rows].copy_from_slice(&self.entries);
        result.set_list_child(child, self.strings.len());
        for row in self.nulls {
            result.validity_mut().set_invalid(row, rows);
        }
        if constant {
            result.make_constant();
        }
        result
    }
}
