//! `fts_near_tf`: how often the terms of a query are near each other in a field.

use roastedduck_common::{Error, Result};
use roastedduck_function::{FunctionState, ScalarFunction};
use roastedduck_functions::scalar::executor::addressable;
use roastedduck_types::{DataChunk, ListEntry, LogicalType, Vector};

/// The smallest count, over the terms, of the positions within `width` of the end of a match. A match is
/// a stretch of at most `width` tokens with all `terms` terms. `postings` are positions with the id of
/// the term there, in any order.
fn near_tf(postings: &mut [(i64, i64)], terms: i64, width: i64) -> i64 {
    if terms <= 0 || width < 0 {
        return 0;
    }
    postings.sort_unstable();
    let mut ids = Vec::new();
    let slots: Vec<usize> = postings
        .iter()
        .map(|&(_, id)| {
            ids.iter().position(|&known| known == id).unwrap_or_else(|| {
                ids.push(id);
                ids.len() - 1
            })
        })
        .collect();
    if (ids.len() as i64) < terms {
        return 0;
    }
    let mut last: Vec<Option<i64>> = vec![None; ids.len()];
    let mut ends = Vec::new();
    for (&(position, _), &slot) in postings.iter().zip(&slots) {
        last[slot] = Some(position);
        // `None` sorts first: a term that did not occur yet.
        if let Some(Some(first)) = last.iter().min()
            && *first >= position.saturating_sub(width)
        {
            ends.push(position);
        }
    }
    let mut counts = vec![0; ids.len()];
    let mut next_end = None;
    for (&(position, _), &slot) in postings.iter().zip(&slots).rev() {
        while let Some(&end) = ends.last()
            && end >= position
        {
            next_end = Some(end);
            ends.pop();
        }
        if next_end.is_some_and(|end| end - position <= width) {
            counts[slot] += 1;
        }
    }
    counts.into_iter().min().unwrap_or(0)
}

/// The values of a list, or `None` if one is NULL.
fn list_values(list: ListEntry, child: &Vector) -> Option<impl ExactSizeIterator<Item = i64> + '_> {
    let values = child.unified::<i64>();
    let rows = list.offset as usize..(list.offset + list.length) as usize;
    rows.clone()
        .all(|row| values.is_valid(row))
        .then(|| rows.map(move |row| values.values[values.slot(row)]))
}

fn execute(args: &DataChunk, _: &mut FunctionState, result: &mut Vector) -> Result<()> {
    let columns: Vec<_> = args
        .columns()
        .iter()
        .map(|column| addressable(column, args.len()))
        .collect();
    let [positions, ids, terms, widths] = columns.as_slice() else {
        return Err(Error::internal("fts_near_tf takes four arguments"));
    };
    let child = |list: &Vector| -> Result<Vector> {
        let (child, size) = list
            .list_child()
            .ok_or_else(|| Error::internal("fts_near_tf called on a non-list vector"))?;
        Ok(addressable(child, size).into_owned())
    };
    let (position_values, id_values) = (child(positions)?, child(ids)?);
    let (positions, ids) = (positions.unified::<ListEntry>(), ids.unified::<ListEntry>());
    let (terms, widths) = (terms.unified::<i64>(), widths.unified::<i64>());
    let mut postings = Vec::new();
    let mut frequency = |row: usize| {
        let (terms, width) = (terms.get(row)?, widths.get(row)?);
        let positions = list_values(positions.get(row)?, &position_values)?;
        let ids = list_values(ids.get(row)?, &id_values)?;
        if positions.len() != ids.len() {
            return None;
        }
        postings.clear();
        postings.extend(positions.zip(ids));
        Some(near_tf(&mut postings, terms, width))
    };
    result.reset_flat(args.len());
    for row in 0..args.len() {
        match frequency(row) {
            Some(value) => result.values_mut::<i64>()[row] = value,
            None => result.set_null(row),
        }
    }
    Ok(())
}

pub(super) fn function() -> ScalarFunction {
    let list = LogicalType::list(LogicalType::BIGINT);
    ScalarFunction::new(
        "fts_near_tf",
        vec![list.clone(), list, LogicalType::BIGINT, LogicalType::BIGINT],
        LogicalType::BIGINT,
        execute,
    )
}

#[cfg(test)]
mod tests {
    fn near_tf(postings: &[(i64, i64)], terms: i64, width: i64) -> i64 {
        super::near_tf(&mut postings.to_vec(), terms, width)
    }

    #[test]
    fn counts_the_rarest_term_near_a_match() {
        let postings = [(9, 1), (1, 1), (2, 2), (3, 1), (30, 2)];
        assert_eq!(near_tf(&postings, 2, 1), 1);
        assert_eq!(near_tf(&postings, 2, 0), 0);
        assert_eq!(near_tf(&postings, 2, 100), 2);
        assert_eq!(near_tf(&postings, 3, 100), 0);
        assert_eq!(near_tf(&postings, 0, 100), 0);
        assert_eq!(near_tf(&postings, 2, -1), 0);
        assert_eq!(near_tf(&[(5, 1), (6, 1)], 1, 0), 2);
    }
}
