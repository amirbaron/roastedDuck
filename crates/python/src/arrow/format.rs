//! Results in Arrow's form, made by the threads of the query (DuckDB's `ArrowFormat`).

use roastedduck::{DataChunk, FormattedUnit, LogicalType, ResultFormat, UnitWriter};
use roastedduck_arrow::ffi::ArrowArrayWrapper;
use roastedduck_arrow::{ArrowAppender, ClientProperties};
use roastedduck_common::Error;
use std::collections::VecDeque;

#[derive(Debug)]
pub struct ArrowFormat {
    pub batch_size: usize,
    pub properties: ClientProperties,
}

impl ResultFormat for ArrowFormat {
    fn writer(&self, types: &[LogicalType]) -> Box<dyn UnitWriter> {
        Box::new(BatchWriter::new(
            types.to_vec(),
            self.batch_size,
            self.properties.clone(),
        ))
    }
}

/// Builds arrays of a number of rows, the last one of fewer.
#[derive(Debug)]
pub struct BatchWriter {
    types: Vec<LogicalType>,
    batch_size: usize,
    properties: ClientProperties,
    appender: Option<ArrowAppender>,
    complete: VecDeque<FormattedUnit>,
}

impl BatchWriter {
    pub fn new(types: Vec<LogicalType>, batch_size: usize, properties: ClientProperties) -> Self {
        Self {
            types,
            batch_size,
            properties,
            appender: None,
            complete: VecDeque::new(),
        }
    }

    fn finish(appender: ArrowAppender) -> Result<FormattedUnit, Error> {
        let bytes = appender.byte_size();
        let array = ArrowArrayWrapper {
            arrow_array: appender.finalize()?,
        };
        Ok(FormattedUnit {
            payload: Box::new(array),
            bytes,
        })
    }
}

impl UnitWriter for BatchWriter {
    fn append(&mut self, chunk: &DataChunk) -> Result<(), Error> {
        let mut start = 0;
        while start < chunk.len() {
            let mut appender = if let Some(appender) = self.appender.take() {
                appender
            } else {
                let capacity = self.batch_size.min(chunk.len() - start);
                ArrowAppender::new(self.types.clone(), capacity, self.properties.clone())?
            };
            let end = chunk.len().min(start + self.batch_size - appender.row_count());
            appender.append(chunk, start, end, chunk.len())?;
            start = end;
            if appender.row_count() < self.batch_size {
                self.appender = Some(appender);
            } else {
                self.complete.push_back(Self::finish(appender)?);
            }
        }
        Ok(())
    }

    fn next_complete(&mut self) -> Option<FormattedUnit> {
        self.complete.pop_front()
    }

    fn flush(&mut self) -> Result<Option<FormattedUnit>, Error> {
        match self.next_complete() {
            Some(unit) => Ok(Some(unit)),
            None => self.appender.take().map(Self::finish).transpose(),
        }
    }
}

/// The array of a unit an [`ArrowFormat`] made.
pub fn array(unit: FormattedUnit) -> Result<ArrowArrayWrapper, Error> {
    unit.payload
        .downcast()
        .map(|array| *array)
        .map_err(|_| Error::internal("An Arrow result with a unit of another format"))
}
