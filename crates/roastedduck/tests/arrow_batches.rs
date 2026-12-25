//! Batches of the Arrow C data interface read in ranges of rows, and types that need the
//! engine to make their values.
#![allow(clippy::unwrap_used, reason = "arrays of the test's own making")]

use roastedduck::{Database, Result, Value};
use roastedduck_arrow::ffi::{ArrowArray, ArrowArrayWrapper, ArrowSchemaWrapper};
use roastedduck_arrow::{
    ArrowBatchImporter, ArrowFormatVersion, ArrowTableSchema, ClientProperties, populate_arrow_table_schema,
    to_arrow_array, to_arrow_schema,
};
use roastedduck_types::{DataChunk, StringT};
use std::ops::Range;
use std::sync::Arc;

struct Exported {
    schema: Arc<ArrowTableSchema>,
    array: ArrowArrayWrapper,
    rows: Vec<String>,
}

/// The first chunk of a query as an Arrow batch.
fn export(sql: &str, options: &ClientProperties) -> Result<Exported> {
    let mut connection = Database::open_in_memory()?.connect()?;
    let result = connection.query(sql)?;
    let chunk = result.collect_chunks()?.remove(0);
    let types: Vec<_> = chunk
        .columns()
        .iter()
        .map(|column| column.logical_type().clone())
        .collect();
    let names: Vec<_> = (0..types.len()).map(|index| format!("c{index}").into()).collect();
    let mut schema = ArrowSchemaWrapper::default();
    to_arrow_schema(&mut schema.arrow_schema, &types, &names, options)?;
    let mut table = ArrowTableSchema::default();
    // SAFETY: the schema was just exported.
    unsafe { populate_arrow_table_schema(&mut table, &schema.arrow_schema) }?;
    Ok(Exported {
        schema: Arc::new(table),
        array: ArrowArrayWrapper {
            arrow_array: to_arrow_array(&chunk, options)?,
        },
        rows: rows(&chunk),
    })
}

/// The rows of the only column as text, in which equal values of a VARIANT are equal.
fn rows(chunk: &DataChunk) -> Vec<String> {
    (0..chunk.len())
        .map(|row| chunk.column(0).get_value(row).to_varchar().unwrap())
        .collect()
}

fn importer(schema: &Arc<ArrowTableSchema>, batch: &ArrowArray) -> Result<ArrowBatchImporter> {
    let importer = ArrowBatchImporter::new(Arc::clone(schema), (0..schema.types().len()).collect());
    // SAFETY: the engine exported the batch with this schema.
    unsafe { importer.check(batch) }?;
    Ok(importer)
}

fn read(
    importer: &mut ArrowBatchImporter,
    batch: &Arc<ArrowArrayWrapper>,
    range: Range<usize>,
) -> Result<DataChunk> {
    let last = range.end == usize::try_from(batch.arrow_array.length).unwrap();
    importer.read(Arc::clone(batch), range, last);
    let chunk = importer.next_chunk()?.unwrap();
    assert!(importer.next_chunk()?.is_none());
    Ok(chunk)
}

/// The child array of the only column.
fn column(batch: &ArrowArray) -> &ArrowArray {
    // SAFETY: the engine exported a batch of one column.
    unsafe { &**batch.children }
}

#[test]
fn ranges_of_a_batch_have_the_rows_of_the_query() -> Result<()> {
    let options = ClientProperties {
        arrow_lossless_conversion: true,
        ..ClientProperties::default()
    };
    for column in [
        "i::integer",
        "case when i % 3 > 0 then i end",
        "'a string of some length ' || i",
        "timestamptz_ns '2024-05-06 07:08:09.123456789+00' + to_days(i::integer)",
        "[i, i + 1]",
        "case i % 4 when 0 then i::variant when 1 then {'a': i, 'b': ['x', null]}::variant
             when 2 then ('text ' || i)::variant end",
    ] {
        let sql = format!("select {column} from range(1000) t(i)");
        let Exported {
            schema,
            array,
            rows: expected,
        } = export(&sql, &options)?;
        let mut importer = importer(&schema, &array.arrow_array)?;
        let batch = Arc::new(array);
        for range in [0..7, 7..500, 500..1000] {
            let chunk = read(&mut importer, &batch, range.clone())?;
            assert_eq!(rows(&chunk), expected[range], "{column}");
        }
    }
    Ok(())
}

#[test]
fn fixed_width_values_stay_where_the_producer_wrote_them() -> Result<()> {
    let Exported { schema, array, .. } =
        export("select i from range(1000) t(i)", &ClientProperties::default())?;
    let mut importer = importer(&schema, &array.arrow_array)?;
    let batch = Arc::new(array);
    // SAFETY: a BIGINT column has a validity and a data buffer.
    let produced = unsafe { *column(&batch.arrow_array).buffers.add(1) }.cast::<i64>();
    let mut chunk = read(&mut importer, &batch, 10..1000)?;
    assert_eq!(
        chunk.column(0).values::<i64>().as_ptr(),
        produced.wrapping_add(10)
    );

    // The vector alone keeps the batch, and a write goes to a copy.
    let released = Arc::downgrade(&batch);
    drop(batch);
    assert!(released.upgrade().is_some());
    chunk.column_mut(0).values_mut::<i64>()[0] = -1;
    assert!(released.upgrade().is_none());
    assert_eq!(chunk.column(0).get_value(0), Value::bigint(-1));
    assert_eq!(chunk.column(0).get_value(989), Value::bigint(999));
    Ok(())
}

#[test]
fn a_dictionary_is_converted_once_for_all_ranges_of_a_batch() -> Result<()> {
    let sql = "select (case when i % 2 = 0 then 'an even row of the table' else 'odd' end)
                   ::enum('an even row of the table', 'odd') from range(1000) t(i)";
    let Exported {
        schema,
        array,
        rows: expected,
    } = export(sql, &ClientProperties::default())?;
    let mut importer = importer(&schema, &array.arrow_array)?;
    let batch = Arc::new(array);
    let first = read(&mut importer, &batch, 0..500)?;
    let second = read(&mut importer, &batch, 500..1000)?;
    assert_eq!(
        first.column(0).values::<StringT>().as_ptr(),
        second.column(0).values::<StringT>().as_ptr()
    );
    assert_eq!([rows(&first), rows(&second)].concat(), expected);
    Ok(())
}

/// The lists of a view need not be in the order of their elements.
#[test]
fn the_lists_of_a_view_are_in_any_order() -> Result<()> {
    let options = ClientProperties {
        arrow_use_list_view: true,
        arrow_output_version: ArrowFormatVersion::V1_4,
        ..ClientProperties::default()
    };
    let sql = "select list_transform(range(i % 3), lambda x: i * 10 + x) from range(1000) t(i)";
    let Exported { schema, array, rows } = export(sql, &options)?;
    let lists = column(&array.arrow_array);
    for buffer in 1..3 {
        // SAFETY: a list view has 32 bit offsets and sizes, one per row, which nothing else reads yet.
        unsafe {
            std::slice::from_raw_parts_mut((*lists.buffers.add(buffer)).cast_mut().cast::<i32>(), 1000)
        }
        .reverse();
    }
    let expected: Vec<_> = rows.into_iter().rev().collect();
    let mut importer = importer(&schema, &array.arrow_array)?;
    let batch = Arc::new(array);
    for range in [0..400, 400..1000] {
        let chunk = read(&mut importer, &batch, range.clone())?;
        assert_eq!(self::rows(&chunk), expected[range]);
    }
    Ok(())
}
