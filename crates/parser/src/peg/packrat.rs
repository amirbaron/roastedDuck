//! The packrat cache (DuckDB's `ParserPackratCache`, `src/parser/peg/parser_packrat.cpp`): the
//! outcome of memoized rules at the tokens where they were tried.

use super::parse_result::ParseResultRef;

/// The outcome of a rule at a token (DuckDB's `ParserPackratEntry`).
#[derive(Debug)]
pub struct PackratEntry<'a> {
    pub success: bool,
    pub token_index_after: usize,
    pub max_token_index_seen: usize,
    pub result: Option<ParseResultRef<'a>>,
}

#[derive(Debug)]
struct Node<'a> {
    rule: u32,
    entry: PackratEntry<'a>,
    /// The node stored before this one for the same token.
    next: Option<u32>,
}

/// Few rules are tried at one token, so each token has a list.
#[derive(Debug, Default)]
pub struct PackratCache<'a> {
    /// The token of the first list. One vector holds the tokens of all statements.
    start: usize,
    lists: Vec<Option<u32>>,
    nodes: Vec<Node<'a>>,
}

impl<'a> PackratCache<'a> {
    /// Matching starts at token `position`.
    pub fn start_at(&mut self, position: usize) {
        if self.nodes.is_empty() {
            self.start = position;
        }
    }

    pub fn get(&self, rule: u32, position: usize) -> Option<&PackratEntry<'a>> {
        let mut next = *self.lists.get(position.checked_sub(self.start)?)?;
        while let Some(node) = next {
            let node = &self.nodes[node as usize];
            if node.rule == rule {
                return Some(&node.entry);
            }
            next = node.next;
        }
        None
    }

    /// Keeps `entry` for a rule that has none at `position`.
    pub fn insert(&mut self, rule: u32, position: usize, entry: PackratEntry<'a>) {
        let Some(index) = position.checked_sub(self.start) else {
            return;
        };
        if self.get(rule, position).is_some() {
            return;
        }
        if index >= self.lists.len() {
            self.lists.resize(index + 1, None);
        }
        let next = self.lists[index].replace(self.nodes.len() as u32);
        self.nodes.push(Node { rule, entry, next });
    }
}
