//! The smallest and largest string a pattern can match in full (RE2's
//! `RE2::PossibleMatchRange`), which the optimizer turns into a range filter.

use std::collections::HashSet;

use regex_automata::nfa::thompson::{NFA, State};
use regex_automata::util::look::Look;
use regex_automata::util::primitives::StateID;
use regex_syntax::hir::{Class, ClassBytes, ClassBytesRange, Hir, HirKind};

/// The longest bound to look for (what DuckDB passes to `PossibleMatchRange`).
const MAX_BOUND_LENGTH: usize = 1000;

/// Where a walk through the automaton is. RE2 tells states apart in the same way, which decides
/// where a repetition ends the walk.
#[derive(Clone, PartialEq, Eq, Hash)]
struct Position {
    /// The states that are active together, sorted.
    active: Vec<StateID>,
    /// Whether the string was a match before its last byte.
    after_match: bool,
}

/// The pattern as an automaton that follows all matches at once, like RE2's longest-match DFA.
struct Automaton(NFA);

impl Automaton {
    /// The position with `targets` active. An assertion other than `^` and `$` counts as true,
    /// which can only widen the range.
    fn position(
        &self,
        targets: impl IntoIterator<Item = StateID>,
        at_start: bool,
        after_match: bool,
    ) -> Position {
        let mut pending: Vec<StateID> = targets.into_iter().collect();
        let mut seen = HashSet::new();
        let mut active = Vec::new();
        while let Some(id) = pending.pop() {
            if !seen.insert(id) {
                continue;
            }
            match self.0.state(id) {
                State::Look {
                    look: Look::Start, ..
                } if !at_start => active.push(id),
                State::Look { look: Look::End, .. } => active.push(id),
                State::ByteRange { .. } | State::Sparse(_) | State::Dense(_) | State::Match { .. } => {
                    active.push(id);
                }
                state => successors(state, &mut pending),
            }
        }
        active.sort_unstable();
        Position { active, after_match }
    }

    /// Whether the string so far is a match, at its end if `at_end`.
    fn is_match(&self, position: &Position, at_end: bool) -> bool {
        let mut pending = position.active.clone();
        let mut seen = HashSet::new();
        while let Some(id) = pending.pop() {
            if !seen.insert(id) {
                continue;
            }
            match self.0.state(id) {
                State::Match { .. } => return true,
                State::Look {
                    look: Look::Start, ..
                } => {}
                state if at_end => successors(state, &mut pending),
                _ => {}
            }
        }
        false
    }

    /// The first of `bytes` that can follow, and where it leads.
    fn advance(&self, position: &Position, mut bytes: impl Iterator<Item = u8>) -> Option<(u8, Position)> {
        let after_match = self.is_match(position, false);
        bytes.find_map(|byte| {
            let targets = position.active.iter().filter_map(|&id| match self.0.state(id) {
                State::ByteRange { trans } => trans.matches_byte(byte).then_some(trans.next),
                State::Sparse(transitions) => transitions.matches_byte(byte),
                State::Dense(transitions) => transitions.matches_byte(byte),
                _ => None,
            });
            let next = self.position(targets, false, after_match);
            (!next.active.is_empty()).then_some((byte, next))
        })
    }
}

/// Adds the states `state` leads to without reading a byte.
fn successors(state: &State, pending: &mut Vec<StateID>) {
    match state {
        State::Look { next, .. } | State::Capture { next, .. } => pending.push(*next),
        State::Union { alternates } => pending.extend(alternates.iter().copied()),
        State::BinaryUnion { alt1, alt2 } => pending.extend([*alt1, *alt2]),
        _ => {}
    }
}

/// `pattern` with classes up to U+10FFFF also accepting the byte sequences above it that RE2
/// lets through (`Compiler::Add_80_10ffff`), so that the bounds are the same bytes.
fn with_re2_classes(pattern: &Hir) -> Hir {
    let map = |children: &[Hir]| children.iter().map(with_re2_classes).collect();
    match pattern.kind() {
        HirKind::Class(Class::Unicode(class))
            if class
                .ranges()
                .last()
                .is_some_and(|range| range.start() <= '\u{80}' && range.end() == char::MAX) =>
        {
            let bytes =
                |low, high| Hir::class(Class::Bytes(ClassBytes::new([ClassBytesRange::new(low, high)])));
            let above = Hir::concat(vec![
                bytes(0xF4, 0xF4),
                bytes(0x80, 0xBF),
                bytes(0x80, 0xBF),
                bytes(0x80, 0xBF),
            ]);
            Hir::alternation(vec![pattern.clone(), above])
        }
        HirKind::Repetition(repetition) => {
            let mut repetition = repetition.clone();
            repetition.sub = Box::new(with_re2_classes(&repetition.sub));
            Hir::repetition(repetition)
        }
        HirKind::Capture(capture) => with_re2_classes(&capture.sub),
        HirKind::Concat(children) => Hir::concat(map(children)),
        HirKind::Alternation(children) => Hir::alternation(map(children)),
        HirKind::Empty | HirKind::Literal(_) | HirKind::Class(_) | HirKind::Look(_) => pattern.clone(),
    }
}

/// A range that holds every string `pattern` matches in full, or `None` if there is no upper
/// bound.
pub(super) fn match_range(pattern: &Hir) -> Option<(Vec<u8>, Vec<u8>)> {
    let nfa = NFA::compiler().build_from_hir(&with_re2_classes(pattern)).ok()?;
    let start_state = nfa.start_anchored();
    let automaton = Automaton(nfa);
    let start = automaton.position([start_state], true, false);

    // The smallest match follows the lowest byte until something matches. Every prefix of it
    // is a lower bound as well, so the walk can stop at a repetition.
    let mut min = Vec::new();
    let mut visited = HashSet::new();
    let mut position = start.clone();
    while min.len() < MAX_BOUND_LENGTH && !automaton.is_match(&position, true) {
        let Some((byte, next)) = automaton.advance(&position, 0..=u8::MAX) else {
            break;
        };
        if !visited.insert(position) {
            break;
        }
        min.push(byte);
        position = next;
    }

    // The largest match follows the highest byte for as long as it can.
    let mut max = Vec::new();
    let mut visited = HashSet::new();
    let mut position = start;
    while max.len() < MAX_BOUND_LENGTH && !visited.contains(&position) {
        let Some((byte, next)) = automaton.advance(&position, (0..=u8::MAX).rev()) else {
            return Some((min, max));
        };
        max.push(byte);
        visited.insert(std::mem::replace(&mut position, next));
    }
    // Longer matches with this prefix exist: round it up.
    while max.last() == Some(&u8::MAX) {
        max.pop();
    }
    *max.last_mut()? += 1;
    Some((min, max))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The bounds DuckDB 2.0.1 shows in the plan of `regexp_full_match(s, pattern)`.
    #[test]
    fn bounds_are_those_of_duckdb() {
        let cases: &[(&str, &[u8], &[u8])] = &[
            ("(abc)+", b"abc", b"abcac"),
            ("(abc)?", b"", b"abc"),
            ("^abc$", b"abc", b"abc"),
            ("abc|def", b"abc", b"def"),
            ("a+hello", b"aa", b"ahello"),
            ("(?i)abc", b"ABC", b"abc"),
            ("a^b", b"a", b"a"),
            (".*", b"", b"\xF4\xBF\xBF\xC0"),
            ("a.c", b"a\x00c", b"a\xF4\xBF\xBF\xBFc"),
            (r"\babc", b"abc", b"abc"),
            ("a*", b"", b"ab"),
            ("a+", b"a", b"aab"),
            ("a*b", b"a", b"b"),
            ("é+", b"\xC3\xA9", b"\xC3\xA9\xC3\xAA"),
            ("(?i)k", b"K", b"\xE2\x84\xAA"),
            ("a{3,5}", b"aaa", b"aaaaa"),
            ("^(?:abc)+$", b"abc", b"abcb"),
            (
                r"[\x{10000}-\x{10ffff}]",
                b"\xF0\x90\x80\x80",
                b"\xF4\x8F\xBF\xBF",
            ),
            ("ab*c?d+", b"ab", b"adde"),
            ("(ab|a)*", b"", b"abb"),
        ];
        for (pattern, min, max) in cases {
            let range = match_range(&regex_syntax::parse(pattern).unwrap());
            assert_eq!(range, Some((min.to_vec(), max.to_vec())), "{pattern}");
        }
    }

    #[test]
    fn any_bytes_have_no_upper_bound() {
        let mut parser = regex_syntax::ParserBuilder::new().utf8(false).build();
        assert_eq!(match_range(&parser.parse(r"(?s-u:.)*").unwrap()), None);
    }
}
