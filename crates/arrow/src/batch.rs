//! Reads ranges of rows of Arrow batches (the Python client's `arrow_importer.cpp`).
//!
//! Batches come from producers that are not checked by anything else, so [`ArrowBatchImporter::check`]
//! looks at every length, offset and child pointer the conversion relies on. A batch may be
//! sliced and may have a validity bitmap of its own, whose NULL rows are NULL in every column.

use std::collections::HashMap;
use std::ops::Range;
use std::sync::Arc;

use roastedduck_common::{ByteString, Error, Result, STANDARD_VECTOR_SIZE};
use roastedduck_types::{DataChunk, LogicalTypeId, ValidityMask, Vector};

use crate::conversion::{ArrowArrayScanState, convert_batch_column};
use crate::duck_schema::{ArrowArrayPhysicalType, ArrowTableSchema, ArrowType, ArrowVariableSizeType};
use crate::ffi::{ArrowArray, ArrowArrayWrapper};

/// Turns row ranges of batches of one schema into data chunks of some of its columns.
#[derive(Debug)]
pub struct ArrowBatchImporter {
    schema: Arc<ArrowTableSchema>,
    /// The columns to read, by their position in the schema.
    columns: Vec<usize>,
    batch: Option<Arc<ArrowArrayWrapper>>,
    /// The rows of `batch` still to convert.
    rows: Range<usize>,
    /// Whether nothing of `batch` is read after `rows`.
    last: bool,
    /// What the conversion of a column keeps between ranges of one batch.
    states: HashMap<usize, ArrowArrayScanState>,
}

impl ArrowBatchImporter {
    pub fn new(schema: Arc<ArrowTableSchema>, columns: Vec<usize>) -> Self {
        Self {
            schema,
            columns,
            batch: None,
            rows: 0..0,
            last: true,
            states: HashMap::new(),
        }
    }

    /// Fails for a batch whose buffers the conversion cannot read.
    ///
    /// # Safety
    /// The batch must follow the C data interface: pointers that are not NULL must be valid, and
    /// the columns must be of the types of the schema.
    pub unsafe fn check(&self, batch: &ArrowArray) -> Result<()> {
        // SAFETY: guaranteed by the caller.
        unsafe { check_batch(batch, &self.schema, &self.columns) }
    }

    /// Continues with `rows` of a batch that [`Self::check`] accepted. What the conversion made
    /// of the batch, such as its dictionary, is kept for its later ranges unless this is the
    /// `last`.
    pub fn read(&mut self, batch: Arc<ArrowArrayWrapper>, rows: Range<usize>, last: bool) {
        if !self
            .batch
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, &batch))
        {
            self.states.clear();
            self.batch = Some(batch);
        }
        self.rows = rows;
        self.last = last;
    }

    /// The next rows, at most [`STANDARD_VECTOR_SIZE`]; `None` at the end of the range. After
    /// the last range only the vectors that point into the batch keep it alive.
    pub fn next_chunk(&mut self) -> Result<Option<DataChunk>> {
        let Some(batch) = self.batch.as_ref().filter(|_| !self.rows.is_empty()) else {
            if self.last {
                self.states.clear();
                self.batch = None;
            }
            return Ok(None);
        };
        let array = &batch.arrow_array;
        let count = self.rows.len().min(STANDARD_VECTOR_SIZE);
        // The offset of a batch shifts its rows as the start of a range does.
        let position = array.offset as usize + self.rows.start;
        // SAFETY: `check` accepted the bitmap.
        let validity = unsafe { batch_validity(array, position, count) };
        let mut vectors = Vec::with_capacity(self.columns.len());
        for &column in &self.columns {
            let state = self.states.entry(column).or_default();
            state.owned_data.get_or_insert_with(|| Arc::clone(batch));
            let mut vector = Vector::flat(self.schema.types()[column].clone(), count);
            // SAFETY: `check` accepted the column.
            unsafe {
                convert_batch_column(
                    &mut vector,
                    &**array.children.add(column),
                    position,
                    state,
                    count,
                    &self.schema.columns()[column],
                    validity.as_ref(),
                )
            }?;
            vectors.push(vector);
        }
        self.rows.start += count;
        Ok(Some(DataChunk::new(vectors, count)))
    }
}

/// The rows from `position` on that the batch's own bitmap calls NULL; `None` if there are none.
///
/// # Safety
/// A validity buffer that is not NULL must cover the rows.
unsafe fn batch_validity(batch: &ArrowArray, position: usize, count: usize) -> Option<ValidityMask> {
    // SAFETY: guaranteed by the caller.
    let bits = unsafe { buffer(batch, 0) }
        .filter(|_| batch.null_count != 0)?
        .cast::<u8>();
    let mut words = vec![u64::MAX; count.div_ceil(64)];
    let mut any_null = false;
    for row in 0..count {
        let bit = position + row;
        // SAFETY: as above.
        if unsafe { *bits.add(bit / 8) } >> (bit % 8) & 1 == 0 {
            words[row / 64] &= !(1 << (row % 64));
            any_null = true;
        }
    }
    any_null.then(|| ValidityMask::from_words(words))
}

/// Buffer `index`, if the array has it and it is not NULL.
///
/// # Safety
/// `array` must follow the C data interface.
unsafe fn buffer(array: &ArrowArray, index: usize) -> Option<*const std::ffi::c_void> {
    if array.buffers.is_null() || usize::try_from(array.n_buffers).is_ok_and(|count| count <= index) {
        return None;
    }
    // SAFETY: guaranteed by the caller.
    let buffer = unsafe { *array.buffers.add(index) };
    (!buffer.is_null()).then_some(buffer)
}

fn is_range(offset: i64, length: i64) -> bool {
    offset >= 0 && length >= 0 && offset.checked_add(length).is_some()
}

/// # Safety
/// As for [`ArrowBatchImporter::check`].
unsafe fn check_batch(batch: &ArrowArray, schema: &ArrowTableSchema, columns: &[usize]) -> Result<()> {
    let names = schema.names();
    if usize::try_from(batch.n_children) != Ok(names.len()) {
        return Err(Error::invalid_input(format!(
            "an Arrow batch carried {} columns where {} were expected",
            batch.n_children,
            names.len()
        )));
    }
    if !is_range(batch.offset, batch.length) {
        return Err(Error::invalid_input(format!(
            "an Arrow batch has offset {} and length {}, which do not describe a range of rows",
            batch.offset, batch.length
        )));
    }
    if !names.is_empty() && batch.children.is_null() {
        return Err(Error::invalid_input("an Arrow batch has no column arrays"));
    }
    // The columns of a sliced batch keep their full length; its offset applies to all of them.
    let needed = batch.offset + batch.length;
    for (index, name) in names.iter().enumerate() {
        let name = || String::from_utf8_lossy(name);
        // SAFETY: guaranteed by the caller.
        let child = unsafe { (*batch.children.add(index)).as_ref() }
            .filter(|child| child.release.is_some())
            .ok_or_else(|| {
                Error::invalid_input(format!(
                    "an Arrow batch carried column '{}' missing or released already",
                    name()
                ))
            })?;
        if !is_range(child.offset, child.length) {
            return Err(Error::invalid_input(format!(
                "an Arrow batch carried column '{}' with offset {} and length {}, which do not describe a \
                 range of rows",
                name(),
                child.offset,
                child.length
            )));
        }
        if child.length < needed {
            return Err(Error::invalid_input(format!(
                "Arrow array child length does not match the array length: column '{}' holds {} rows where \
                 {needed} were expected",
                name(),
                child.length
            )));
        }
    }
    // SAFETY: guaranteed by the caller.
    if batch.null_count > 0 && unsafe { buffer(batch, 0) }.is_none() {
        return Err(Error::invalid_input(
            "an Arrow batch has a non-zero null count but no validity bitmap",
        ));
    }
    for &column in columns {
        let check = ColumnCheck { name: &names[column] };
        // SAFETY: checked above to be there.
        unsafe { check.array(&**batch.children.add(column), &schema.columns()[column]) }?;
    }
    Ok(())
}

/// Checks what the conversion reads of one column, at every depth.
struct ColumnCheck<'a> {
    name: &'a ByteString,
}

impl ColumnCheck<'_> {
    fn refuse<T>(&self, what: impl std::fmt::Display) -> Result<T> {
        Err(Error::invalid_input(format!(
            "an Arrow batch carried column '{}' {what}",
            String::from_utf8_lossy(self.name)
        )))
    }

    /// Child `index`, which the format names.
    ///
    /// # Safety
    /// As for [`ArrowBatchImporter::check`].
    unsafe fn child<'a>(&self, array: &'a ArrowArray, index: usize) -> Result<&'a ArrowArray> {
        let present = !array.children.is_null() && usize::try_from(array.n_children).is_ok_and(|n| n > index);
        // SAFETY: guaranteed by the caller.
        let child = present
            .then(|| unsafe { (*array.children.add(index)).as_ref() })
            .flatten();
        match child {
            None => self.refuse(format_args!("with a nested array missing its child {index}")),
            Some(child) if child.release.is_none() => self.refuse(format_args!(
                "with a nested array whose child {index} is released already"
            )),
            Some(child) => Ok(child),
        }
    }

    /// The integer at `index` of a buffer of 16, 32 or 64 bit integers, which need not be aligned.
    ///
    /// # Safety
    /// The buffer must hold the integer, if a buffer can.
    unsafe fn integer(&self, buffer: *const std::ffi::c_void, index: i64, width: usize) -> Result<i64> {
        let Some(offset) = usize::try_from(index)
            .ok()
            .filter(|&index| index <= isize::MAX as usize / width)
            .map(|index| index * width)
        else {
            return self.refuse(format_args!(
                "that addresses row {index} of a buffer, beyond what a buffer can hold"
            ));
        };
        // SAFETY: guaranteed by the caller.
        unsafe {
            let value = buffer.cast::<u8>().add(offset);
            Ok(match width {
                2 => i64::from(value.cast::<i16>().read_unaligned()),
                4 => i64::from(value.cast::<i32>().read_unaligned()),
                _ => value.cast::<i64>().read_unaligned(),
            })
        }
    }

    /// The children of a struct, a sparse union or an array cover its offset and its length.
    fn covers(&self, array: &ArrowArray, child: &ArrowArray, factor: usize) -> Result<()> {
        let needed = i64::try_from(factor)
            .ok()
            .and_then(|factor| (array.offset + array.length).checked_mul(factor));
        let Some(needed) = needed else {
            return self.refuse("with a nested array too long to address");
        };
        if child.length < needed {
            return Err(Error::invalid_input(format!(
                "Arrow array child length does not match the array length: column '{}' holds a nested array of {} \
                 rows where {needed} were expected",
                String::from_utf8_lossy(self.name),
                child.length
            )));
        }
        Ok(())
    }

    /// # Safety
    /// As for [`ArrowBatchImporter::check`].
    unsafe fn array(&self, array: &ArrowArray, ty: &ArrowType) -> Result<()> {
        if !is_range(array.offset, array.length) {
            return self.refuse(format_args!(
                "with a nested array of offset {} and length {}, which do not describe a range of rows",
                array.offset, array.length
            ));
        }
        // The conversion sees NULLs only through the bitmap.
        // SAFETY: guaranteed by the caller, here and below.
        if array.null_count > 0 && array.n_buffers > 0 && unsafe { buffer(array, 0) }.is_none() {
            return self.refuse("with a non-zero null count but no validity bitmap");
        }
        match ty.physical_type() {
            ArrowArrayPhysicalType::DictionaryEncoded => {
                // SAFETY: as above.
                let Some(dictionary) = (unsafe { array.dictionary.as_ref() }) else {
                    return self.refuse("with a dictionary-encoded array that has no dictionary");
                };
                if dictionary.release.is_none() {
                    return self
                        .refuse("with a dictionary-encoded array whose dictionary is released already");
                }
                let values = ty
                    .dictionary()
                    .ok_or_else(|| Error::internal("dictionary-encoded Arrow type without a dictionary"))?;
                // SAFETY: as above.
                unsafe { self.array(dictionary, values) }
            }
            // SAFETY: as above.
            ArrowArrayPhysicalType::RunEndEncoded => unsafe { self.run_end_encoded(array, ty) },
            ArrowArrayPhysicalType::Default => match ty.duck_type(false).id() {
                // A VARIANT is converted as the struct it is stored as.
                LogicalTypeId::Variant
                | LogicalTypeId::Struct
                | LogicalTypeId::Tuple
                | LogicalTypeId::Union => {
                    let children = ty.struct_children()?;
                    // The conversion reads every child the array has.
                    if usize::try_from(array.n_children) != Ok(children.len()) {
                        return self.refuse(format_args!(
                            "with a struct or union of {} child arrays where its type has {}",
                            array.n_children,
                            children.len()
                        ));
                    }
                    for (index, ty) in children.iter().enumerate() {
                        // SAFETY: as above.
                        let child = unsafe { self.child(array, index) }?;
                        self.covers(array, child, 1)?;
                        // SAFETY: as above.
                        unsafe { self.array(child, ty) }?;
                    }
                    Ok(())
                }
                // SAFETY: as above.
                LogicalTypeId::List | LogicalTypeId::Map => unsafe { self.list(array, ty) },
                LogicalTypeId::Array => {
                    let (child_type, width) = ty.array_info()?;
                    // SAFETY: as above.
                    let child = unsafe { self.child(array, 0) }?;
                    // SAFETY: as above.
                    unsafe { self.array(child, child_type) }?;
                    self.covers(array, child, width)
                }
                _ => Ok(()),
            },
        }
    }

    /// # Safety
    /// As for [`ArrowBatchImporter::check`].
    unsafe fn run_end_encoded(&self, array: &ArrowArray, ty: &ArrowType) -> Result<()> {
        let [run_ends_type, values_type] = ty.struct_children()? else {
            return Err(Error::internal(
                "run-end encoded type without run ends and values",
            ));
        };
        // SAFETY: guaranteed by the caller, here and below.
        let (run_ends, values) = unsafe { (self.child(array, 0)?, self.child(array, 1)?) };
        if run_ends.length != values.length {
            return self.refuse(format_args!(
                "with a run end encoded array of {} run ends and {} values",
                run_ends.length, values.length
            ));
        }
        // SAFETY: as above.
        unsafe {
            self.array(run_ends, run_ends_type)?;
            self.array(values, values_type)?;
        }
        // Rows after the last run end would be left unwritten.
        let mut last_end = 0;
        if run_ends.length > 0 {
            // SAFETY: as above.
            let Some(ends) = (unsafe { buffer(run_ends, 1) }) else {
                return self.refuse("with a run end encoded array whose run ends have no values");
            };
            let width = match run_ends_type.duck_type(false).id() {
                LogicalTypeId::SmallInt => 2,
                LogicalTypeId::Integer => 4,
                LogicalTypeId::BigInt => 8,
                _ => {
                    return self.refuse(format_args!(
                        "with a run end encoded array whose run ends are {}, not SMALLINT, INTEGER or BIGINT",
                        run_ends_type.duck_type(false)
                    ));
                }
            };
            // SAFETY: as above.
            last_end = unsafe { self.integer(ends, run_ends.offset + run_ends.length - 1, width) }?;
        }
        let rows = array.offset + array.length;
        if array.length > 0 && last_end < rows {
            return self.refuse(format_args!(
                "with a run end encoded array whose runs end at {last_end} before its {rows} rows"
            ));
        }
        Ok(())
    }

    /// # Safety
    /// As for [`ArrowBatchImporter::check`].
    unsafe fn list(&self, array: &ArrowArray, ty: &ArrowType) -> Result<()> {
        let (child_type, size_type, is_view) = ty.list_info()?;
        let width = if size_type == ArrowVariableSizeType::SuperSize {
            8
        } else {
            4
        };
        // SAFETY: guaranteed by the caller, here and below.
        let child = unsafe { self.child(array, 0) }?;
        // First, so that the offsets below are compared with a length that is one.
        // SAFETY: as above.
        unsafe { self.array(child, child_type) }?;
        if array.length == 0 {
            return Ok(());
        }
        let rows = array.offset..array.offset + array.length;
        // SAFETY: as above.
        let (offsets, sizes) = unsafe { (buffer(array, 1), buffer(array, 2)) };
        if is_view {
            let (Some(offsets), Some(sizes)) = (offsets, sizes) else {
                return self.refuse("with a list view that has no offsets or sizes");
            };
            for row in rows.clone() {
                // SAFETY: as above.
                let (size, start) = unsafe {
                    (
                        self.integer(sizes, row, width)?,
                        self.integer(offsets, row, width)?,
                    )
                };
                if size != 0 && (size < 0 || start < 0 || start > child.length - size) {
                    return self.refuse(format_args!(
                        "with a list view whose list at row {} reaches past its child of {} rows",
                        row - array.offset,
                        child.length
                    ));
                }
            }
            return Ok(());
        }
        let Some(offsets) = offsets else {
            return self.refuse("with a list that has no offsets");
        };
        // The child rows read are those from the first offset to the last.
        // SAFETY: as above.
        let (first, last) = unsafe {
            (
                self.integer(offsets, rows.start, width)?,
                self.integer(offsets, rows.end, width)?,
            )
        };
        if first < 0 || first > last || last > child.length {
            return self.refuse(format_args!(
                "with a list whose offsets {first} to {last} do not fit its child of {} rows",
                child.length
            ));
        }
        Ok(())
    }
}
