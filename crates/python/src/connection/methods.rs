//! The methods of a connection and the functions of the module that take one, with the names,
//! signatures and descriptions of duckdb-python.

use super::{PyConnection, api};
use crate::function::{Arguments, Target, native_functions};
use crate::seam::connection as seam;
use pyo3::prelude::*;

fn own<'a, 'py>(call: &'a Arguments<'_, 'py>) -> &'a Bound<'py, PyConnection> {
    // SAFETY: the method descriptor accepts instances of its class only.
    unsafe { call.this_object().cast_unchecked() }
}

native_functions! {
    __enter__ = c"__enter__" "(self) -> _duckdb.DuckDBPyConnection" "" => |call| Ok(own(call).clone());
    __exit__ = c"__exit__" "(self, exc_type: object | None, exc: object | None, traceback: object | None) -> None" "" => |call| api::exit(own(call), call);
    cursor = c"cursor" "(self) -> _duckdb.DuckDBPyConnection" "Create a duplicate of the current connection" => |call| api::cursor(own(call), call);
    register_filesystem = c"register_filesystem" "(self, filesystem: object | None) -> None" "Register a fsspec compliant filesystem" => |call| api::register_filesystem(own(call), call);
    unregister_filesystem = c"unregister_filesystem" "(self, name: str) -> None" "Unregister a filesystem" => |call| api::unregister_filesystem(own(call), call);
    list_filesystems = c"list_filesystems" "(self) -> list" "List registered filesystems, including builtin ones" => |call| api::list_filesystems(own(call), call);
    filesystem_is_registered = c"filesystem_is_registered" "(self, name: str) -> bool" "Check if a filesystem with the provided name is currently registered" => |call| api::filesystem_is_registered(own(call), call);
    create_function = c"create_function" "(self, name: str, function: collections.abc.Callable, parameters: object | None = None, return_type: object | None = None, *, type: PythonUDFType = PythonUDFType.NATIVE, null_handling: FunctionNullHandling = FunctionNullHandling.DEFAULT, exception_handling: PythonExceptionHandling = PythonExceptionHandling.DEFAULT, side_effects: bool = False) -> _duckdb.DuckDBPyConnection" "Create a DuckDB function out of the passing in Python function so it can be used in queries" => |call| api::create_function(own(call), call);
    remove_function = c"remove_function" "(self, name: str) -> _duckdb.DuckDBPyConnection" "Remove a previously created function" => |call| api::remove_function(own(call), call);
    sqltype = c"sqltype" "(self, type_str: str) -> _duckdb._sqltypes.DuckDBPyType" "Create a type object by parsing the 'type_str' string" => |call| api::sqltype(own(call), call);
    dtype = c"dtype" "(self, type_str: str) -> _duckdb._sqltypes.DuckDBPyType" "Create a type object by parsing the 'type_str' string" => |call| api::sqltype(own(call), call);
    type_ = c"type" "(self, type_str: str) -> _duckdb._sqltypes.DuckDBPyType" "Create a type object by parsing the 'type_str' string" => |call| api::sqltype(own(call), call);
    array_type = c"array_type" "(self, type: _duckdb._sqltypes.DuckDBPyType, size: int) -> _duckdb._sqltypes.DuckDBPyType" "Create an array type object of 'type'" => |call| api::array_type(own(call), call);
    list_type = c"list_type" "(self, type: _duckdb._sqltypes.DuckDBPyType) -> _duckdb._sqltypes.DuckDBPyType" "Create a list type object of 'type'" => |call| api::list_type(own(call), call);
    union_type = c"union_type" "(self, members: object) -> _duckdb._sqltypes.DuckDBPyType" "Create a union type object from 'members'" => |call| api::union_type(own(call), call);
    string_type = c"string_type" "(self, collation: str = '') -> _duckdb._sqltypes.DuckDBPyType" "Create a string type with an optional collation" => |call| api::string_type(own(call), call);
    enum_type = c"enum_type" "(self, name: str, type: _duckdb._sqltypes.DuckDBPyType, values: list) -> _duckdb._sqltypes.DuckDBPyType" "Create an enum type of underlying 'type', consisting of the list of 'values'" => |call| api::enum_type(own(call), call);
    decimal_type = c"decimal_type" "(self, width: int, scale: int) -> _duckdb._sqltypes.DuckDBPyType" "Create a decimal type with 'width' and 'scale'" => |call| api::decimal_type(own(call), call);
    struct_type = c"struct_type" "(self, fields: object) -> _duckdb._sqltypes.DuckDBPyType" "Create a struct type object from 'fields'" => |call| api::struct_type(own(call), call);
    row_type = c"row_type" "(self, fields: object) -> _duckdb._sqltypes.DuckDBPyType" "Create a struct type object from 'fields'" => |call| api::struct_type(own(call), call);
    map_type = c"map_type" "(self, key: _duckdb._sqltypes.DuckDBPyType, value: _duckdb._sqltypes.DuckDBPyType) -> _duckdb._sqltypes.DuckDBPyType" "Create a map type object from 'key_type' and 'value_type'" => |call| api::map_type(own(call), call);
    duplicate = c"duplicate" "(self) -> _duckdb.DuckDBPyConnection" "Create a duplicate of the current connection" => |call| api::cursor(own(call), call);
    execute = c"execute" "(self, query: object, parameters: object | None = None) -> _duckdb.DuckDBPyConnection" "Execute the given SQL query, optionally using prepared statements with parameters set. A query runs until its first rows are ready, so an error there raises here; every other statement runs to its end" => |call| api::execute(own(call), call);
    executemany = c"executemany" "(self, query: object, parameters: object | None = None) -> _duckdb.DuckDBPyConnection" "Execute the given prepared statement multiple times using the list of parameter sets in parameters" => |call| api::executemany(own(call), call);
    close = c"close" "(self) -> None" "Close the connection" => |call| api::close(own(call), call);
    interrupt = c"interrupt" "(self) -> None" "Interrupt pending operations" => |call| api::interrupt(own(call), call);
    complete = c"complete" "(self) -> None" "Run the result of execute() to its end without reading its rows" => |call| api::complete(own(call), call);
    abort = c"abort" "(self) -> None" "Cancel the rest of the result of execute(); a statement that may write fails an open transaction" => |call| api::abort(own(call), call);
    query_progress = c"query_progress" "(self) -> float" "Query progress of pending operation" => |call| api::query_progress(own(call), call);
    fetchone = c"fetchone" "(self) -> object" "Fetch a single row from a result following execute" => |call| api::fetchone(own(call), call);
    fetchmany = c"fetchmany" "(self, size: int = 1) -> list" "Fetch the next set of rows from a result following execute" => |call| api::fetchmany(own(call), call);
    fetchall = c"fetchall" "(self) -> list" "Fetch all rows from a result following execute" => |call| api::fetchall(own(call), call);
    fetchnumpy = c"fetchnumpy" "(self) -> dict" "Fetch a result as list of NumPy arrays following execute" => |call| api::fetchnumpy(own(call), call);
    fetchdf = c"fetchdf" "(self, *, date_as_object: bool = False) -> object" "Fetch a result as DataFrame following execute()" => |call| api::fetchdf(own(call), call);
    fetch_df = c"fetch_df" "(self, *, date_as_object: bool = False) -> object" "Fetch a result as DataFrame following execute()" => |call| api::fetchdf(own(call), call);
    df = c"df" "(self, *, date_as_object: bool = False) -> object" "Fetch a result as DataFrame following execute()" => |call| api::fetchdf(own(call), call);
    fetch_df_chunk = c"fetch_df_chunk" "(self, vectors_per_chunk: int = 1, *, date_as_object: bool = False) -> object" "Fetch a chunk of the result as DataFrame following execute()" => |call| api::fetch_df_chunk(own(call), call);
    torch = c"torch" "(self) -> dict" "Fetch a result as dict of PyTorch Tensors following execute()" => |call| api::torch(own(call), call);
    tf = c"tf" "(self) -> dict" "Fetch a result as dict of TensorFlow Tensors following execute()" => |call| api::tf(own(call), call);
    begin = c"begin" "(self) -> _duckdb.DuckDBPyConnection" "Start a new transaction" => |call| api::begin(own(call), call);
    commit = c"commit" "(self) -> _duckdb.DuckDBPyConnection" "Commit changes performed within a transaction" => |call| api::commit(own(call), call);
    rollback = c"rollback" "(self) -> _duckdb.DuckDBPyConnection" "Roll back changes performed within a transaction" => |call| api::rollback(own(call), call);
    checkpoint = c"checkpoint" "(self) -> _duckdb.DuckDBPyConnection" "Synchronizes data in the write-ahead log (WAL) to the database data file (no-op for in-memory connections)" => |call| api::checkpoint(own(call), call);
    append = c"append" "(self, table_name: str, df: object, *, by_name: bool = False) -> _duckdb.DuckDBPyConnection" "Append the passed DataFrame to the named table" => |call| api::append(own(call), call);
    _register_declared = c"_register_declared" "(self, view_name: str, df: object, types: list) -> _duckdb.DuckDBPyConnection" "Register a DataFrame as a view whose object columns take the given types instead of types sampled from the values" => |call| api::register_declared(own(call), call);
    appender = c"appender" "(self, table: str, *, columns: list | None = None, action: str = 'insert', key: list | None = None) -> _duckdb.Appender" "Create an appender that buffers rows and inserts, upserts, updates or deletes them in the named table at each flush" => |call| api::appender(own(call), call);
    query_appender = c"query_appender" "(self, dml: str, columns: dict, *, source: str | None = None) -> _duckdb.Appender" "Create an appender that buffers rows of the declared columns and runs the DML over them at each flush" => |call| api::query_appender(own(call), call);
    register = c"register" "(self, view_name: str, python_object: object) -> _duckdb.DuckDBPyConnection" "Register the passed Python Object value for querying with a view" => |call| api::register(own(call), call);
    _register_arrow_source = c"_register_arrow_source" "(self, view_name: str, source: object) -> _duckdb.DuckDBPyConnection" "Register a source from duckdb._sources for querying with a view" => |call| api::register_arrow_source(own(call), call);
    unregister = c"unregister" "(self, view_name: str) -> _duckdb.DuckDBPyConnection" "Unregister the view name" => |call| api::unregister(own(call), call);
    extract_statements = c"extract_statements" "(self, query: str) -> list" "Parse the query string and extract the Statement object(s) produced" => |call| api::extract_statements(own(call), call);
    get_table_names = c"get_table_names" "(self, query: str, *, qualified: bool = False) -> set[str]" "Extract the required table names from a query" => |call| api::get_table_names(own(call), call);
    install_extension = c"install_extension" "(self, extension: str, *, force_install: bool = False, repository: object | None = None, repository_url: object | None = None, version: object | None = None) -> None" "Install an extension by name, with an optional version and/or repository to get the extension from" => |call| api::install_extension(own(call), call);
    load_extension = c"load_extension" "(self, extension: str) -> None" "Load an installed extension" => |call| api::load_extension(own(call), call);
    get_profiling_information = c"get_profiling_information" "(self, format: str = 'json') -> str" "Get profiling information for a query" => |call| api::get_profiling_information(own(call), call);
    enable_profiling = c"enable_profiling" "(self) -> None" "Enable profiling for subsequent queries" => |call| api::enable_profiling(own(call), call);
    disable_profiling = c"disable_profiling" "(self) -> None" "Disable profiling for subsequent queries" => |call| api::disable_profiling(own(call), call);
    _bind = c"_bind" "(self, sql: object, *, capture: bool = False, with_type: bool = False, with_writes: bool = False, values: object | None = None) -> tuple" "Bind one statement without running it: (names, types, parameters, return_type, deferred), then the sources captured from Python variables when capture is set, then the parsed statement type when with_type is, then whether the statement changes a database when with_writes is; with values, its parameters are typed from them" => |call| seam::bind(own(call), call);
    _statement_count = c"_statement_count" "(self, sql: str) -> int" "How many statements a text holds, as the parser splits it" => |call| seam::statement_count(own(call), call);
    _check_text = c"_check_text" "(self, text: str, shape: str) -> int" "Check a verb's SQL text for its shape; the number of items it holds" => |call| seam::check_text(own(call), call);
    _prepare_script = c"_prepare_script" "(self, sql: object, values: object | None = None, *, with_statement: bool = False) -> tuple" "Run every statement but the last: (the kept rows result or None, the last statement's text, its type), then the parsed last statement when with_statement is set" => |call| api::prepare_script(own(call), call);
    _submit = c"_submit" "(self, sql: str, values: object | None = None, format: str = 'rows', batch_size: int = 131072) -> _duckdb.RelationResult" "Run one statement with parameter values to a result in the given format" => |call| seam::submit(own(call), call);
    _result_as_arrow = c"_result_as_arrow" "(self, batch_size: int, *, reader: bool) -> object" "The rows the connection's open result still holds, read back as a pyarrow Table, or as a RecordBatchReader when reader is set; None once the rows are used up" => |call| api::result_as_arrow(own(call), call);
    _register_source = c"_register_source" "(self, obj: object, name: str | None = None) -> _duckdb.SourceHandle" "Register a Python object as a source statements can read" => |call| seam::register_source(own(call), call);
    _register_collection = c"_register_collection" "(self, result: _duckdb.RelationResult) -> _duckdb.SourceHandle" "Register the rows of a retained result as a source" => |call| seam::register_collection(own(call), call);
    _register_values = c"_register_values" "(self, rows: collections.abc.Sequence) -> _duckdb.SourceHandle" "Register rows of Python values, converted once, as a source" => |call| seam::register_values(own(call), call);
    _register_map = c"_register_map" "(self, function: collections.abc.Callable, schema: object | None, input_sql: str) -> _duckdb.SourceHandle" "Register a map of a Python function over the rows of a query" => |call| seam::register_map(own(call), call);
    _register_filelike = c"_register_filelike" "(self, obj: object) -> _duckdb.SourceHandle" "Put a file-like object on the connection's object store" => |call| seam::register_filelike(own(call), call);
    _table_kind = c"_table_kind" "(self, name: object | None) -> str" "Whether the name is a 'table', a 'view' or 'none' of the two, read from the catalog without running a statement; a string is one identifier and a tuple is the parts of a qualified name" => |call| seam::table_kind(own(call), call);
    _name_scope = c"_name_scope" "(self, name: str) -> str" "Whether one identifier names a 'database', a 'schema' of the search path, or 'none' of the two, which says whether a dotted name is qualified" => |call| seam::name_scope(own(call), call);
    _create_view = c"_create_view" "(self, name: object, sql: str, *, temporary: bool = False, replace: bool = False, sources: list = []) -> None" "Create a view of the SELECT in sql, the Python objects it reads held by the view itself, so the view reads them for as long as it exists and its transaction decides when they go" => |call| seam::create_view(own(call), call);
    _catalog_version = c"_catalog_version" "(self) -> int" "How many statements that can change what a name binds to have run on this connection's database" => |call| seam::catalog_version(own(call), call);
    _own_sources = c"_own_sources" "(self, name: str, handles: collections.abc.Sequence[_duckdb.SourceHandle]) -> None" "Keep the handles alive under the name until unregister(name) or the next _own_sources of the name" => |call| seam::own_sources(own(call), call);
    description = c"description" "(self) -> object" "Get result set attributes, mainly column names" => |call| api::description(own(call), call);
    rowcount = c"rowcount" "(self) -> int" "Get result set row count" => |call| api::rowcount(own(call), call);
}

pub fn add_to_class(class: &Bound<'_, pyo3::types::PyType>) -> PyResult<()> {
    macro_rules! methods {
        ($($name:ident)*) => { $(class.method::<$name>()?;)* };
    }
    methods! {
        __enter__ __exit__ cursor register_filesystem unregister_filesystem list_filesystems
        filesystem_is_registered create_function remove_function sqltype dtype type_ array_type
        list_type union_type string_type enum_type decimal_type struct_type row_type map_type
        duplicate execute executemany close interrupt complete abort query_progress fetchone
        fetchmany fetchall fetchnumpy fetchdf fetch_df df fetch_df_chunk torch tf begin commit
        rollback checkpoint append _register_declared appender query_appender register
        _register_arrow_source unregister extract_statements get_table_names install_extension
        load_extension get_profiling_information enable_profiling disable_profiling _bind
        _statement_count _check_text _prepare_script _submit _result_as_arrow _register_source
        _register_collection _register_values _register_map _register_filelike _table_kind
        _name_scope _create_view _catalog_version _own_sources
    }
    class.property::<description>()?;
    class.property::<rowcount>()
}
