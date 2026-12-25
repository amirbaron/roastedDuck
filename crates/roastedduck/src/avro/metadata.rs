//! `avro_metadata`: the key-value metadata in the header of a file.

use std::any::Any;
use std::sync::Arc;

use roastedduck_common::{ByteString, Error, Result, STANDARD_VECTOR_SIZE};
use roastedduck_function::{
    FunctionData, TableFunction, TableFunctionBindInput, TableFunctionBindOutput, TableFunctionSet,
    TableScanState,
};
use roastedduck_types::{DataChunk, LogicalType, StringT, Vector};

use super::decode::prefixed;
use super::file::AvroFile;

#[derive(Debug)]
struct MetadataData {
    path: ByteString,
}

impl FunctionData for MetadataData {
    fn as_any(&self) -> &dyn Any {
        self
    }

    fn supports_statement_cache(&self) -> bool {
        false
    }
}

/// The entries of the header and how many of them are returned.
type State = (Vec<(Vec<u8>, Vec<u8>)>, usize);

fn bind(input: &TableFunctionBindInput<'_>) -> Result<TableFunctionBindOutput> {
    let path = input
        .inputs
        .first()
        .and_then(|value| value.as_bytes())
        .ok_or_else(|| Error::invalid_input("value is NULL"))?;
    Ok(TableFunctionBindOutput {
        names: vec!["key".into(), "value".into()],
        return_types: vec![LogicalType::VARCHAR; 2],
        bind_data: Some(Arc::new(MetadataData { path: path.into() })),
    })
}

fn scan(
    data: Option<&dyn FunctionData>,
    _: &[u64],
    state: &mut TableScanState,
    chunk: &mut DataChunk,
) -> Result<bool> {
    let data = data
        .and_then(|data| data.as_any().downcast_ref::<MetadataData>())
        .ok_or_else(|| Error::internal("avro_metadata without bind data"))?;
    if state.local.is_none() {
        let file = AvroFile::open(&data.path, None).map_err(|error| {
            if error.kind() == roastedduck_common::ErrorKind::InvalidInput {
                *prefixed("Failed to read Avro file: ", Box::new(error))
            } else {
                error
            }
        })?;
        let state_of_file: State = (file.metadata, 0);
        state.local = Some(Box::new(state_of_file));
    }
    let (entries, position) = state
        .local
        .as_mut()
        .and_then(|state| state.downcast_mut::<State>())
        .ok_or_else(|| Error::internal("avro_metadata without its state"))?;
    let rows = &entries[*position..];
    let count = rows.len().min(STANDARD_VECTOR_SIZE);
    let mut keys = Vector::flat(LogicalType::VARCHAR, count.max(1));
    let mut values = Vector::flat(LogicalType::VARCHAR, count.max(1));
    for (row, (key, value)) in rows[..count].iter().enumerate() {
        for (vector, bytes) in [(&mut keys, key), (&mut values, value)] {
            if std::str::from_utf8(bytes).is_err() {
                return Err(Error::invalid_input("Avro file contains invalid unicode string"));
            }
            let text = vector.add_string(bytes);
            vector.values_mut::<StringT>()[row] = text;
        }
    }
    *position += count;
    *chunk = DataChunk::new(vec![keys, values], count);
    Ok(count > 0)
}

pub(super) fn functions() -> TableFunctionSet {
    let mut set = TableFunctionSet::new("avro_metadata");
    set.add(
        TableFunction::new("avro_metadata", vec![LogicalType::VARCHAR])
            .with_bind(bind)
            .with_scan(scan),
    );
    set
}
