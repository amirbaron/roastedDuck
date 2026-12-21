//! Ownership of a result stream and of the arrays buffered when the connection is reused.
use super::*;
use progress::Execution;

const ERROR_TRANSACTION: DuckdbErrorType = 10;

pub(super) struct StreamState {
    result: DuckdbResult,
    /// What draining the result collected, handed out before the error it ran into, if any.
    buffered: VecDeque<ArrowArray>,
    last_error: CString,
    status: u8,
    adbc_error: AdbcError,
    execution: Execution,
}
// SAFETY: the result and exported batches are exclusively owned by this state.
// ADBC permits moving a stream between threads with serialized access. All result
// operations are protected by its Mutex; the underlying runtime connection is shared
// through SharedConnection's synchronization, and callbacks own no thread-local data.
unsafe impl Send for StreamState {}
impl StreamState {
    fn new(result: DuckdbResult, execution: Execution) -> Self {
        Self {
            result,
            buffered: VecDeque::new(),
            last_error: CString::default(),
            status: OK,
            adbc_error: AdbcError::default(),
            execution,
        }
    }
    fn record_error(&mut self, message: &[u8], kind: DuckdbErrorType) {
        self.last_error = to_cstring(message);
        // SAFETY: the full error object lives with this stream; its message borrows last_error.
        unsafe {
            errors::stream_error(
                &raw mut self.adbc_error,
                self.last_error.as_ptr().cast_mut(),
                kind,
            );
        }
        self.status = if self.execution.connection().is_cancellation(kind) {
            CANCELLED
        } else {
            INTERNAL
        };
    }
    /// The next array of the result; at its end or on an error, the execution ends.
    fn fetch(&mut self) -> Option<ArrowArray> {
        if self.status != OK {
            return None;
        }
        let array = self.fetch_result();
        if array.is_none() {
            self.execution.end(self.status == OK);
        }
        array
    }
    fn fetch_result(&mut self) -> Option<ArrowArray> {
        // SAFETY: this state exclusively owns its live result, chunk, options and error handles.
        unsafe {
            let mut chunk = duckdb_fetch_chunk(std::ptr::read(&raw const self.result));
            if chunk.is_null() {
                if let Some(message) =
                    opt_bytes(duckdb_result_error(&raw mut self.result)).filter(|v| !v.is_empty())
                {
                    let kind = duckdb_result_error_type(&raw mut self.result);
                    self.record_error(message, kind);
                }
                return None;
            }
            let mut options = duckdb_result_get_arrow_options(&raw mut self.result);
            let mut array = ArrowArray::empty();
            let mut error = duckdb_data_chunk_to_arrow(options, chunk, &raw mut array);
            duckdb_destroy_arrow_options(&raw mut options);
            duckdb_destroy_data_chunk(&raw mut chunk);
            if !error.is_null() {
                self.record_error(
                    opt_bytes(duckdb_error_data_message(error)).unwrap_or_default(),
                    duckdb_error_data_error_type(error),
                );
                duckdb_destroy_error_data(&raw mut error);
                if let Some(release) = array.release {
                    release(&raw mut array);
                }
                return None;
            }
            Some(array)
        }
    }
    /// Whether the result still runs on the connection; one completed before it was handed
    /// out is not affected by later statements.
    fn is_open(&self) -> bool {
        // SAFETY: the result was filled in by this library and is owned here.
        unsafe { crate::result::result_data(&raw const self.result) }.is_some_and(|data| data.is_streaming())
    }
    /// Reads the rest of an open stream into memory, so that the connection can run another
    /// statement.
    pub fn materialize(&mut self) {
        if !self.is_open() {
            return;
        }
        while let Some(array) = self.fetch() {
            self.buffered.push_back(array);
        }
        self.end_result();
    }
    /// Ends an open stream, which then fails with `reason` once its buffered arrays are read.
    pub fn close(&mut self, reason: &[u8]) {
        if !self.is_open() {
            return;
        }
        // A reader may still hold the pointer get_last_error returned.
        if self.status == OK {
            self.record_error(reason, ERROR_TRANSACTION);
        }
        self.end_result();
        self.execution.end(false);
    }
    /// Closes the query of the result, whose columns stay known.
    fn end_result(&mut self) {
        // SAFETY: as for `is_open`.
        if let Some(data) = unsafe { crate::result::result_data(&raw const self.result) } {
            data.close_stream();
        }
    }
}
impl Drop for StreamState {
    fn drop(&mut self) {
        // SAFETY: all queued arrays and the result remain exclusively owned until release.
        unsafe {
            for array in &mut self.buffered {
                if let Some(release) = array.release {
                    release(array);
                }
            }
            if let Some(release) = self.adbc_error.release {
                release(&raw mut self.adbc_error);
            }
            duckdb_destroy_result(&raw mut self.result);
        }
    }
}
unsafe fn state<'a>(stream: *mut ArrowArrayStream) -> Option<&'a Arc<Mutex<StreamState>>> {
    // SAFETY: the ADBC stream private_data is allocated by export and removed by release.
    unsafe {
        stream
            .as_ref()?
            .private_data
            .cast::<Arc<Mutex<StreamState>>>()
            .as_ref()
    }
}
unsafe extern "C" fn get_next(stream: *mut ArrowArrayStream, out: *mut ArrowArray) -> c_int {
    // SAFETY: caller supplies a live stream and writable output array.
    unsafe {
        if out.is_null() {
            return 1;
        }
        (*out).release = None;
        let Some(shared) = state(stream) else {
            return 1;
        };
        let mut state = lock(shared);
        let next = state.buffered.pop_front();
        if let Some(array) = next.or_else(|| state.fetch()) {
            *out = array;
            0
        } else {
            c_int::from(state.status != OK)
        }
    }
}
unsafe extern "C" fn get_schema(stream: *mut ArrowArrayStream, out: *mut ArrowSchema) -> c_int {
    // SAFETY: result metadata and temporary logical type handles stay live during conversion.
    unsafe {
        if out.is_null() {
            return 1;
        }
        let Some(shared) = state(stream) else {
            return 1;
        };
        let mut state = lock(shared);
        let count = duckdb_column_count(&raw mut state.result);
        let mut types: Vec<_> = (0..count)
            .map(|i| duckdb_column_logical_type(&raw mut state.result, i))
            .collect();
        let names: Vec<_> = (0..count)
            .map(|i| duckdb_column_name(&raw mut state.result, i))
            .collect();
        let mut options = duckdb_result_get_arrow_options(&raw mut state.result);
        let mut error = duckdb_to_arrow_schema(options, types.as_mut_ptr(), names.as_ptr(), count, out);
        for item in &mut types {
            duckdb_destroy_logical_type(item);
        }
        duckdb_destroy_arrow_options(&raw mut options);
        let failed = !error.is_null();
        duckdb_destroy_error_data(&raw mut error);
        c_int::from(failed)
    }
}
unsafe extern "C" fn get_last_error(stream: *mut ArrowArrayStream) -> *const c_char {
    // SAFETY: string storage is owned by the stream and valid until a subsequent stream call.
    unsafe {
        state(stream).map_or(std::ptr::null(), |state| {
            let state = lock(state);
            if state.last_error.as_bytes().is_empty() {
                std::ptr::null()
            } else {
                state.last_error.as_ptr()
            }
        })
    }
}
unsafe extern "C" fn release(stream: *mut ArrowArrayStream) {
    // SAFETY: private_data is an owned Box removed exactly once; repeated release is harmless.
    unsafe {
        if let Some(stream) = stream.as_mut() {
            if !stream.private_data.is_null() {
                drop(Box::from_raw(
                    stream.private_data.cast::<Arc<Mutex<StreamState>>>(),
                ));
            }
            stream.private_data = std::ptr::null_mut();
            stream.release = None;
        }
    }
}
/// Hands `result` out as a stream, which keeps its execution going as long as the result is
/// open; without `out` the result is dropped.
pub(super) unsafe fn export(result: DuckdbResult, execution: Execution, out: *mut ArrowArrayStream) {
    let state = StreamState::new(result, execution);
    if out.is_null() || !state.is_open() {
        state.execution.end(true);
    }
    if !out.is_null() {
        let connection = Arc::clone(state.execution.connection());
        let shared = Arc::new(Mutex::new(state));
        lock(&connection.streams).push(Arc::downgrade(&shared));
        // SAFETY: caller provided writable output, ownership transfers to stream release.
        unsafe {
            *out = ArrowArrayStream {
                get_schema: Some(get_schema),
                get_next: Some(get_next),
                get_last_error: Some(get_last_error),
                release: Some(release),
                private_data: Box::into_raw(Box::new(shared)).cast(),
            };
        }
    }
}

pub(super) unsafe extern "C" fn error_from_stream(
    stream: *mut ArrowArrayStream,
    status: *mut u8,
) -> *const AdbcError {
    // SAFETY: origin is checked through the callback before any driver-specific private_data access.
    unsafe {
        let Some(value) = stream.as_ref() else {
            return std::ptr::null();
        };
        if !value.release.is_some_and(|callback| {
            std::ptr::fn_addr_eq(callback, release as unsafe extern "C" fn(*mut ArrowArrayStream))
        }) {
            return std::ptr::null();
        }
        let Some(shared) = state(stream) else {
            return std::ptr::null();
        };
        let state = lock(shared);
        if state.last_error.as_bytes().is_empty() {
            return std::ptr::null();
        }
        if !status.is_null() {
            *status = state.status;
        }
        &raw const state.adbc_error
    }
}
