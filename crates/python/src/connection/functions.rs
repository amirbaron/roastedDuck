//! The functions of the module that work on a connection, the default one unless given, with the names,
//! signatures and descriptions of duckdb-python.

use super::{PyConnection, api, default};
use crate::error::Result;
use crate::function::{Arguments, add, native_functions};
use pyo3::prelude::*;

/// The connection of the call, or the default one.
fn chosen<'py>(call: &Arguments<'_, 'py>, index: usize) -> Result<Bound<'py, PyConnection>> {
    match call.some(index) {
        Some(connection) => Ok(connection
            .cast::<PyConnection>()
            .map_err(|_| call.mismatch())?
            .clone()),
        None => default(call.py),
    }
}

native_functions! {
    cursor = c"cursor" "(*, connection: _duckdb.DuckDBPyConnection | None = None) -> _duckdb.DuckDBPyConnection" "Create a duplicate of the current connection" => |call| api::cursor(&chosen(call, 0)?, call);
    register_filesystem = c"register_filesystem" "(filesystem: object, *, connection: _duckdb.DuckDBPyConnection | None = None) -> None" "Register a fsspec compliant filesystem" => |call| api::register_filesystem(&chosen(call, 1)?, call);
    unregister_filesystem = c"unregister_filesystem" "(name: str, *, connection: _duckdb.DuckDBPyConnection | None = None) -> None" "Unregister a filesystem" => |call| api::unregister_filesystem(&chosen(call, 1)?, call);
    list_filesystems = c"list_filesystems" "(*, connection: _duckdb.DuckDBPyConnection | None = None) -> list" "List registered filesystems, including builtin ones" => |call| api::list_filesystems(&chosen(call, 0)?, call);
    filesystem_is_registered = c"filesystem_is_registered" "(name: str, *, connection: _duckdb.DuckDBPyConnection | None = None) -> bool" "Check if a filesystem with the provided name is currently registered" => |call| api::filesystem_is_registered(&chosen(call, 1)?, call);
    get_profiling_information = c"get_profiling_information" "(*, format: str = 'json', connection: _duckdb.DuckDBPyConnection | None = None) -> str" "Get profiling information from a query" => |call| api::get_profiling_information(&chosen(call, 1)?, call);
    enable_profiling = c"enable_profiling" "(*, connection: _duckdb.DuckDBPyConnection | None = None) -> None" "Enable profiling for the current connection" => |call| api::enable_profiling(&chosen(call, 0)?, call);
    disable_profiling = c"disable_profiling" "(*, connection: _duckdb.DuckDBPyConnection | None = None) -> None" "Disable profiling for the current connection" => |call| api::disable_profiling(&chosen(call, 0)?, call);
    create_function = c"create_function" "(name: str, function: collections.abc.Callable, parameters: object | None = None, return_type: object | None = None, *, type: PythonUDFType = PythonUDFType.NATIVE, null_handling: FunctionNullHandling = FunctionNullHandling.DEFAULT, exception_handling: PythonExceptionHandling = PythonExceptionHandling.DEFAULT, side_effects: bool = False, connection: _duckdb.DuckDBPyConnection | None = None) -> _duckdb.DuckDBPyConnection" "Create a DuckDB function out of the passing in Python function so it can be used in queries" => |call| api::create_function(&chosen(call, 8)?, call);
    remove_function = c"remove_function" "(name: str, *, connection: _duckdb.DuckDBPyConnection | None = None) -> _duckdb.DuckDBPyConnection" "Remove a previously created function" => |call| api::remove_function(&chosen(call, 1)?, call);
    sqltype = c"sqltype" "(type_str: str, *, connection: _duckdb.DuckDBPyConnection | None = None) -> _duckdb._sqltypes.DuckDBPyType" "Create a type object by parsing the 'type_str' string" => |call| api::sqltype(&chosen(call, 1)?, call);
    dtype = c"dtype" "(type_str: str, *, connection: _duckdb.DuckDBPyConnection | None = None) -> _duckdb._sqltypes.DuckDBPyType" "Create a type object by parsing the 'type_str' string" => |call| api::sqltype(&chosen(call, 1)?, call);
    type_ = c"type" "(type_str: str, *, connection: _duckdb.DuckDBPyConnection | None = None) -> _duckdb._sqltypes.DuckDBPyType" "Create a type object by parsing the 'type_str' string" => |call| api::sqltype(&chosen(call, 1)?, call);
    array_type = c"array_type" "(type: _duckdb._sqltypes.DuckDBPyType, size: int, *, connection: _duckdb.DuckDBPyConnection | None = None) -> _duckdb._sqltypes.DuckDBPyType" "Create an array type object of 'type'" => |call| api::array_type(&chosen(call, 2)?, call);
    list_type = c"list_type" "(type: _duckdb._sqltypes.DuckDBPyType, *, connection: _duckdb.DuckDBPyConnection | None = None) -> _duckdb._sqltypes.DuckDBPyType" "Create a list type object of 'type'" => |call| api::list_type(&chosen(call, 1)?, call);
    union_type = c"union_type" "(members: object, *, connection: _duckdb.DuckDBPyConnection | None = None) -> _duckdb._sqltypes.DuckDBPyType" "Create a union type object from 'members'" => |call| api::union_type(&chosen(call, 1)?, call);
    string_type = c"string_type" "(collation: str = '', *, connection: _duckdb.DuckDBPyConnection | None = None) -> _duckdb._sqltypes.DuckDBPyType" "Create a string type with an optional collation" => |call| api::string_type(&chosen(call, 1)?, call);
    enum_type = c"enum_type" "(name: str, type: _duckdb._sqltypes.DuckDBPyType, values: list, *, connection: _duckdb.DuckDBPyConnection | None = None) -> _duckdb._sqltypes.DuckDBPyType" "Create an enum type of underlying 'type', consisting of the list of 'values'" => |call| api::enum_type(&chosen(call, 3)?, call);
    decimal_type = c"decimal_type" "(width: int, scale: int, *, connection: _duckdb.DuckDBPyConnection | None = None) -> _duckdb._sqltypes.DuckDBPyType" "Create a decimal type with 'width' and 'scale'" => |call| api::decimal_type(&chosen(call, 2)?, call);
    struct_type = c"struct_type" "(fields: object, *, connection: _duckdb.DuckDBPyConnection | None = None) -> _duckdb._sqltypes.DuckDBPyType" "Create a struct type object from 'fields'" => |call| api::struct_type(&chosen(call, 1)?, call);
    row_type = c"row_type" "(fields: object, *, connection: _duckdb.DuckDBPyConnection | None = None) -> _duckdb._sqltypes.DuckDBPyType" "Create a struct type object from 'fields'" => |call| api::struct_type(&chosen(call, 1)?, call);
    map_type = c"map_type" "(key: _duckdb._sqltypes.DuckDBPyType, value: _duckdb._sqltypes.DuckDBPyType, *, connection: _duckdb.DuckDBPyConnection | None = None) -> _duckdb._sqltypes.DuckDBPyType" "Create a map type object from 'key_type' and 'value_type'" => |call| api::map_type(&chosen(call, 2)?, call);
    duplicate = c"duplicate" "(*, connection: _duckdb.DuckDBPyConnection | None = None) -> _duckdb.DuckDBPyConnection" "Create a duplicate of the current connection" => |call| api::cursor(&chosen(call, 0)?, call);
    execute = c"execute" "(query: object, parameters: object | None = None, *, connection: _duckdb.DuckDBPyConnection | None = None) -> _duckdb.DuckDBPyConnection" "Execute the given SQL query, optionally using prepared statements with parameters set. A query runs until its first rows are ready, so an error there raises here; every other statement runs to its end" => |call| api::execute(&chosen(call, 2)?, call);
    executemany = c"executemany" "(query: object, parameters: object | None = None, *, connection: _duckdb.DuckDBPyConnection | None = None) -> _duckdb.DuckDBPyConnection" "Execute the given prepared statement multiple times using the list of parameter sets in parameters" => |call| api::executemany(&chosen(call, 2)?, call);
    close = c"close" "(*, connection: _duckdb.DuckDBPyConnection | None = None) -> None" "Close the connection" => |call| api::close(&chosen(call, 0)?, call);
    interrupt = c"interrupt" "(*, connection: _duckdb.DuckDBPyConnection | None = None) -> None" "Interrupt pending operations" => |call| api::interrupt(&chosen(call, 0)?, call);
    complete = c"complete" "(*, connection: _duckdb.DuckDBPyConnection | None = None) -> None" "Run the result of execute() to its end without reading its rows" => |call| api::complete(&chosen(call, 0)?, call);
    abort = c"abort" "(*, connection: _duckdb.DuckDBPyConnection | None = None) -> None" "Cancel the rest of the result of execute(); a statement that may write fails an open transaction" => |call| api::abort(&chosen(call, 0)?, call);
    query_progress = c"query_progress" "(*, connection: _duckdb.DuckDBPyConnection | None = None) -> float" "Query progress of pending operation" => |call| api::query_progress(&chosen(call, 0)?, call);
    fetchone = c"fetchone" "(*, connection: _duckdb.DuckDBPyConnection | None = None) -> object" "Fetch a single row from a result following execute" => |call| api::fetchone(&chosen(call, 0)?, call);
    fetchmany = c"fetchmany" "(size: int = 1, *, connection: _duckdb.DuckDBPyConnection | None = None) -> list" "Fetch the next set of rows from a result following execute" => |call| api::fetchmany(&chosen(call, 1)?, call);
    fetchall = c"fetchall" "(*, connection: _duckdb.DuckDBPyConnection | None = None) -> list" "Fetch all rows from a result following execute" => |call| api::fetchall(&chosen(call, 0)?, call);
    fetchnumpy = c"fetchnumpy" "(*, connection: _duckdb.DuckDBPyConnection | None = None) -> dict" "Fetch a result as list of NumPy arrays following execute" => |call| api::fetchnumpy(&chosen(call, 0)?, call);
    fetchdf = c"fetchdf" "(*, date_as_object: bool = False, connection: _duckdb.DuckDBPyConnection | None = None) -> object" "Fetch a result as DataFrame following execute()" => |call| api::fetchdf(&chosen(call, 1)?, call);
    fetch_df = c"fetch_df" "(*, date_as_object: bool = False, connection: _duckdb.DuckDBPyConnection | None = None) -> object" "Fetch a result as DataFrame following execute()" => |call| api::fetchdf(&chosen(call, 1)?, call);
    df = c"df" "(*, date_as_object: bool = False, connection: _duckdb.DuckDBPyConnection | None = None) -> object" "Fetch a result as DataFrame following execute()" => |call| api::fetchdf(&chosen(call, 1)?, call);
    fetch_df_chunk = c"fetch_df_chunk" "(vectors_per_chunk: int = 1, *, date_as_object: bool = False, connection: _duckdb.DuckDBPyConnection | None = None) -> object" "Fetch a chunk of the result as DataFrame following execute()" => |call| api::fetch_df_chunk(&chosen(call, 2)?, call);
    torch = c"torch" "(*, connection: _duckdb.DuckDBPyConnection | None = None) -> dict" "Fetch a result as dict of PyTorch Tensors following execute()" => |call| api::torch(&chosen(call, 0)?, call);
    tf = c"tf" "(*, connection: _duckdb.DuckDBPyConnection | None = None) -> dict" "Fetch a result as dict of TensorFlow Tensors following execute()" => |call| api::tf(&chosen(call, 0)?, call);
    begin = c"begin" "(*, connection: _duckdb.DuckDBPyConnection | None = None) -> _duckdb.DuckDBPyConnection" "Start a new transaction" => |call| api::begin(&chosen(call, 0)?, call);
    commit = c"commit" "(*, connection: _duckdb.DuckDBPyConnection | None = None) -> _duckdb.DuckDBPyConnection" "Commit changes performed within a transaction" => |call| api::commit(&chosen(call, 0)?, call);
    rollback = c"rollback" "(*, connection: _duckdb.DuckDBPyConnection | None = None) -> _duckdb.DuckDBPyConnection" "Roll back changes performed within a transaction" => |call| api::rollback(&chosen(call, 0)?, call);
    checkpoint = c"checkpoint" "(*, connection: _duckdb.DuckDBPyConnection | None = None) -> _duckdb.DuckDBPyConnection" "Synchronizes data in the write-ahead log (WAL) to the database data file (no-op for in-memory connections)" => |call| api::checkpoint(&chosen(call, 0)?, call);
    append = c"append" "(table_name: str, df: object, *, by_name: bool = False, connection: _duckdb.DuckDBPyConnection | None = None) -> _duckdb.DuckDBPyConnection" "Append the passed DataFrame to the named table" => |call| api::append(&chosen(call, 3)?, call);
    appender = c"appender" "(table: str, *, columns: list | None = None, action: str = 'insert', key: list | None = None, connection: _duckdb.DuckDBPyConnection | None = None) -> _duckdb.Appender" "Create an appender that buffers rows and inserts, upserts, updates or deletes them in the named table at each flush" => |call| api::appender(&chosen(call, 4)?, call);
    query_appender = c"query_appender" "(dml: str, columns: dict, *, source: str | None = None, connection: _duckdb.DuckDBPyConnection | None = None) -> _duckdb.Appender" "Create an appender that buffers rows of the declared columns and runs the DML over them at each flush" => |call| api::query_appender(&chosen(call, 3)?, call);
    register = c"register" "(view_name: str, python_object: object, *, connection: _duckdb.DuckDBPyConnection | None = None) -> _duckdb.DuckDBPyConnection" "Register the passed Python Object value for querying with a view" => |call| api::register(&chosen(call, 2)?, call);
    unregister = c"unregister" "(view_name: str, *, connection: _duckdb.DuckDBPyConnection | None = None) -> _duckdb.DuckDBPyConnection" "Unregister the view name" => |call| api::unregister(&chosen(call, 1)?, call);
    extract_statements = c"extract_statements" "(query: str, *, connection: _duckdb.DuckDBPyConnection | None = None) -> list" "Parse the query string and extract the Statement object(s) produced" => |call| api::extract_statements(&chosen(call, 1)?, call);
    get_table_names = c"get_table_names" "(query: str, *, qualified: bool = False, connection: _duckdb.DuckDBPyConnection | None = None) -> set[str]" "Extract the required table names from a query" => |call| api::get_table_names(&chosen(call, 2)?, call);
    install_extension = c"install_extension" "(extension: str, *, force_install: bool = False, repository: object | None = None, repository_url: object | None = None, version: object | None = None, connection: _duckdb.DuckDBPyConnection | None = None) -> None" "Install an extension by name, with an optional version and/or repository to get the extension from" => |call| api::install_extension(&chosen(call, 5)?, call);
    load_extension = c"load_extension" "(extension: str, *, connection: _duckdb.DuckDBPyConnection | None = None) -> None" "Load an installed extension" => |call| api::load_extension(&chosen(call, 1)?, call);
    description = c"description" "(*, connection: _duckdb.DuckDBPyConnection | None = None) -> object" "Get result set attributes, mainly column names" => |call| api::description(&chosen(call, 0)?, call);
    rowcount = c"rowcount" "(*, connection: _duckdb.DuckDBPyConnection | None = None) -> int" "Get result set row count" => |call| api::rowcount(&chosen(call, 0)?, call);
}

pub fn add_to_module(module: &Bound<'_, PyModule>) -> PyResult<()> {
    macro_rules! functions {
        ($($name:ident)*) => { $(add::<$name>(module)?;)* };
    }
    functions! {
        cursor register_filesystem unregister_filesystem list_filesystems filesystem_is_registered
        get_profiling_information enable_profiling disable_profiling create_function remove_function
        sqltype dtype type_ array_type list_type union_type string_type enum_type decimal_type
        struct_type row_type map_type duplicate execute executemany close interrupt complete abort
        query_progress fetchone fetchmany fetchall fetchnumpy fetchdf fetch_df df fetch_df_chunk
        torch tf begin commit rollback checkpoint append appender query_appender register unregister
        extract_statements get_table_names install_extension load_extension description rowcount
    }
    Ok(())
}
