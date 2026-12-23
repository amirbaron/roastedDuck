//! Reading a few rows of an ARRAY column (`ArrayColumnData::Select` and `FetchRows`): with long
//! arrays, most of the work of a scan is in the elements.

use roastedduck_common::{Error, Result};
use roastedduck_types::{PhysicalType, SelectionVector, Vector};

use super::{ColumnData, ColumnKind, ColumnScanState};

impl ColumnScanState {
    /// Keeps the blocks that the next rows are in, like a fetch of a single row.
    pub(in crate::table) fn keep_cached(&self) {
        if let Some((_, node)) = &self.current {
            node.node.keep_cached();
        }
        self.child_states.iter().for_each(Self::keep_cached);
    }
}

impl ColumnData {
    /// Scans only the rows of `sel`, if that takes less time than a scan of the vector with its
    /// `count` rows. Otherwise the state stays where it is.
    pub(super) fn select_arrays(
        &self,
        state: &mut ColumnScanState,
        count: usize,
        result: &mut Vector,
        sel: &SelectionVector,
    ) -> Result<bool> {
        let ColumnKind::Array { child, .. } = &self.kind else {
            return Ok(false);
        };
        let is_flat = matches!(child.kind, ColumnKind::Standard { .. })
            && child.ty.physical_type() != PhysicalType::Varchar;
        let rows = sel.as_slice();
        let ranges = rows.chunk_by(|row, next| *next == row + 1);
        // DuckDB measured that one range for two elements is the limit.
        if !is_flat || !rows.is_sorted() || ranges.clone().count() > self.array_size() as usize / 2 {
            return Ok(false);
        }
        *result = Vector::flat_for_overwrite(result.logical_type().clone(), rows.len().max(1));
        let (mut position, mut selected) = (0, 0);
        for range in ranges {
            let start = range[0] as usize;
            self.skip(state, (start - position) as u64)?;
            state.keep_cached();
            self.scan_into(None, state, result, range.len(), selected)?;
            position = start + range.len();
            selected += range.len();
        }
        self.skip(state, (count - position) as u64)?;
        Ok(true)
    }

    /// Reads row `row` into `result[result_index]`. Arrays are not updated in place, so there are no
    /// updates to merge. `false` for elements that can only be scanned into the start of a vector.
    pub(super) fn fetch_array(&self, row: u64, result: &mut Vector, result_index: usize) -> Result<bool> {
        let ColumnKind::Array { child, .. } = &self.kind else {
            return Err(Error::internal("fetch of an array from another column"));
        };
        if child.has_lists() {
            return Ok(false);
        }
        let mut state = ColumnScanState::for_type(&self.ty);
        self.initialize_scan_with_offset(&mut state, row)?;
        state.keep_cached();
        if result.row_capacity() <= result_index {
            result.resize(result_index + 1);
        }
        self.scan_into(None, &mut state, result, 1, result_index)?;
        Ok(true)
    }

    pub(super) fn has_lists(&self) -> bool {
        match &self.kind {
            ColumnKind::Validity | ColumnKind::Standard { .. } => false,
            ColumnKind::Array { child, .. } => child.has_lists(),
            ColumnKind::Struct { fields, .. } => fields.iter().any(Self::has_lists),
            ColumnKind::List { .. } | ColumnKind::Geometry { .. } | ColumnKind::Variant { .. } => true,
        }
    }
}
