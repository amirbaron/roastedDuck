//! The collation elements of a text (`ElementGenerator` of `collation_collator.cpp`).

use super::collator::Collator;
use super::data::{Context, ElementRange, Entry, Mapping, Root, Table};
use super::sort_key::{COMMON_WEIGHT, NO_CE};

// Han characters have primary weights assigned sequentially from the Han primary range.
const HAN_FIRST_LEAD_BYTE: u32 = 0xFA;
const HAN_THIRD_BYTE_COUNT: u32 = 127;
const HAN_PER_LEAD_BYTE: u32 = HAN_THIRD_BYTE_COUNT * 254;
/// Code points without a mapping get a primary weight computed from the code point.
const UNASSIGNED_IMPLICIT_LEAD_BYTE: u32 = 0xFE;

/// The element of a code point that has no mapping (`ImplicitElement`).
fn implicit_element(root: &Root, codepoint: u32) -> u64 {
    let primary = if let Some(index) = root.han_index(codepoint) {
        let lead = HAN_FIRST_LEAD_BYTE + index / HAN_PER_LEAD_BYTE;
        let rest = index % HAN_PER_LEAD_BYTE;
        (lead << 24)
            | ((0x02 + rest / HAN_THIRD_BYTE_COUNT) << 16)
            | ((0x02 + 2 * (rest % HAN_THIRD_BYTE_COUNT)) << 8)
    } else {
        let value = codepoint + 1;
        let fourth = 2 + (value % 18) * 14;
        let value = value / 18;
        let third = 2 + value % 254;
        let value = value / 254;
        let second = 4 + value % 251;
        (UNASSIGNED_IMPLICIT_LEAD_BYTE << 24) | (second << 16) | (third << 8) | fourth
    };
    (u64::from(primary) << 32) | (u64::from(COMMON_WEIGHT) << 16) | u64::from(COMMON_WEIGHT)
}

/// Appends the elements of the text and the sentinel that terminates the levels
/// (`ElementGenerator::Generate`). A discontiguous contraction removes the characters it
/// matched from the text.
pub(super) fn generate(collator: &Collator, text: &mut Vec<u32>, elements: &mut Vec<u64>) {
    let mut skipped = Vec::new();
    let mut position = 0;
    while let Some(&codepoint) = text.get(position) {
        if let Some([element, expansion]) = collator.fast_elements(codepoint) {
            // The character has these elements no matter what surrounds it.
            elements.push(element);
            if expansion != 0 {
                elements.push(expansion);
            }
            position += 1;
            continue;
        }
        let (table, value) = collator.lookup(codepoint);
        match table.mapping(value) {
            Mapping::Elements(mapped) => push_elements(mapped, elements),
            Mapping::None => elements.push(implicit_element(collator.root, codepoint)),
            Mapping::Contexts(entry) => {
                skipped.clear();
                if let Some((matched, consumed)) =
                    match_context(collator, table, entry, text, position, &mut skipped)
                {
                    push_elements(table.elements(matched), elements);
                    // The other characters keep their relative order.
                    for &position in skipped.iter().rev() {
                        text.remove(position);
                    }
                    position += consumed;
                    continue;
                }
                if entry.elements.count > 0 {
                    push_elements(table.elements(entry.elements), elements);
                } else {
                    elements.push(implicit_element(collator.root, codepoint));
                }
            }
        }
        position += 1;
    }
    elements.push(NO_CE);
}

/// Appends elements without the completely ignorable ones (`AppendElements`).
fn push_elements(mapped: &[u64], elements: &mut Vec<u64>) {
    elements.extend(mapped.iter().filter(|&&element| element != 0));
}

/// The first context of an entry that the text at `position` matches: its elements and the
/// number of characters it consumes there (`MatchContext`).
fn match_context(
    collator: &Collator,
    table: &Table,
    entry: &Entry,
    text: &[u32],
    position: usize,
    skipped: &mut Vec<usize>,
) -> Option<(ElementRange, usize)> {
    table.contexts(entry).iter().find_map(|context| {
        let consumed = if context.is_prefix {
            match_prefix(table, context, &text[..position]).then_some(1)
        } else {
            match_contraction(collator, table, context, text, position, skipped)
        }?;
        Some((context.elements, consumed))
    })
}

/// Whether the text before a character ends with a context (`MatchPrefix`).
fn match_prefix(table: &Table, context: &Context, before: &[u32]) -> bool {
    let chars = table.context_chars(context);
    // The context is stored in reverse order, closest character first.
    before.len() >= chars.len() && before.iter().rev().zip(chars).all(|(left, right)| left == right)
}

/// Whether the text after a character continues with a context (`MatchContraction`): the
/// number of characters it consumes. A contraction can skip combining marks that do not
/// block the character it continues with, which is the case when their class is lower; the
/// characters it matched after those are left in `skipped`.
fn match_contraction(
    collator: &Collator,
    table: &Table,
    context: &Context,
    text: &[u32],
    position: usize,
    skipped: &mut Vec<usize>,
) -> Option<usize> {
    let chars = table.context_chars(context);
    let combining_class = |codepoint| collator.normalization.combining_class(codepoint);
    skipped.clear();
    let mut expected = chars.iter().copied().peekable();
    let mut discontiguous = false;
    for (index, &codepoint) in text.iter().enumerate().skip(position + 1) {
        let Some(&next) = expected.peek() else { break };
        if codepoint == next {
            if discontiguous {
                if combining_class(codepoint) == 0 {
                    // Only combining marks can be moved out of order.
                    return None;
                }
                skipped.push(index);
            }
            expected.next();
            continue;
        }
        let class = combining_class(codepoint);
        if class == 0 || class >= combining_class(next) {
            // The character blocks the rest of the contraction.
            return None;
        }
        discontiguous = true;
    }
    if expected.peek().is_some() {
        return None;
    }
    Some(if skipped.is_empty() { chars.len() + 1 } else { 1 })
}
