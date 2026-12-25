//! `RelationResult`: the result a relation of the package reads.

use super::{ClientResult, Use};
use crate::arrow::export;
use crate::class::{self, opaque_class};
use crate::engine::connection::CallbackScope;
use crate::engine::result::{Format, StatementResult};
use crate::enums::{self, Choice};
use crate::environment;
use crate::error::{Result, invalid_input};
use crate::function::{Arguments, Nothing, Target, native_functions};
use crate::numpy::result as arrays;
use crate::python::text;
use pyo3::prelude::*;
use roastedduck::{LogicalType, StatementReturnType};
use roastedduck_cli::box_renderer::{BaseResultRenderer, BoxRenderMode, BoxRendererConfig, BoxRendererState};
use roastedduck_common::Error;
use std::sync::Arc;

#[pyclass(module = "_duckdb", name = "RelationResult", frozen, weakref)]
#[derive(Debug)]
pub struct RelationResult(pub ClientResult);

opaque_class!(RelationResult, "RelationResult");

impl RelationResult {
    pub fn new(result: Arc<StatementResult>) -> Self {
        Self(ClientResult::new(result))
    }
}

pub fn return_type_name(kind: StatementReturnType) -> &'static str {
    match kind {
        StatementReturnType::QueryResult => "query_result",
        StatementReturnType::ChangedRows => "changed_rows",
        StatementReturnType::Nothing => "nothing",
    }
}

pub fn require_format(result: &StatementResult, arrow: bool, method: &str) -> Result<()> {
    if (result.format() != Format::Chunks) == arrow {
        return Ok(());
    }
    let formats = if arrow { "'arrow' or 'stream'" } else { "'rows'" };
    Err(invalid_input(format!(
        "{method} needs a result submitted with format {formats}"
    )))
}

/// The result, pinned for a call that reads rows, or Arrow arrays.
fn pinned<'a>(call: &Arguments<'a, '_>, arrow: bool, method: &str) -> Result<(&'a ClientResult, Use<'a>)> {
    let result = &call.this::<RelationResult>().0;
    let pinned = result.pin()?;
    require_format(&pinned.pinned, arrow, method)?;
    Ok((result, pinned))
}

native_functions! {
    fetchall = c"fetchall" "(self) -> list" "Every remaining row as a list of tuples" => |call| {
        let (result, _pinned) = pinned(call, false, "fetchall")?;
        result.fetch_all(call.py)
    };
    fetchmany = c"fetchmany" "(self, size: int = 1) -> list" "The next rows of the result as a list of tuples, at most size of them" => |call| {
        let size = call.index_or(0, 1)?;
        let (result, _pinned) = pinned(call, false, "fetchmany")?;
        result.fetch_many(call.py, size)
    };
    fetchnumpy = c"fetchnumpy" "(self) -> dict" "Every remaining row as a dict of NumPy arrays" => |call| {
        let (result, _pinned) = pinned(call, false, "fetchnumpy")?;
        arrays::fetch_numpy(call.py, result)
    };
    df = c"df" "(self, *, date_as_object: bool = False) -> object" "Every remaining row as a pandas DataFrame" => |call| {
        let date_as_object = call.flag(0, false)?;
        let (result, _pinned) = pinned(call, false, "df")?;
        arrays::fetch_data_frame(call.py, result, None, date_as_object)
    };
    torch = c"torch" "(self) -> dict" "Every remaining row as a dict of PyTorch tensors" => |call| {
        let (result, _pinned) = pinned(call, false, "torch")?;
        arrays::fetch_torch(call.py, result)
    };
    tf = c"tf" "(self) -> dict" "Every remaining row as a dict of TensorFlow tensors" => |call| {
        let (result, _pinned) = pinned(call, false, "tf")?;
        arrays::fetch_tensorflow(call.py, result)
    };
    arrow_table = c"arrow_table" "(self, *, to_polars: bool = False) -> object" "Every remaining row as a pyarrow Table; to_polars makes duplicate column names unique" => |call| {
        let to_polars = call.flag(0, false)?;
        let (result, _pinned) = pinned(call, true, "arrow_table")?;
        export::table(call.py, result, to_polars)
    };
    arrow_reader = c"arrow_reader" "(self) -> object" "A pyarrow RecordBatchReader over the remaining rows" => |call| {
        let (result, _pinned) = pinned(call, true, "arrow_reader")?;
        export::reader(call.py, result)
    };
    arrow_capsule = c"arrow_capsule" "(self) -> object" "An arrow_array_stream PyCapsule over the remaining rows" => |call| {
        let (result, _pinned) = pinned(call, true, "arrow_capsule")?;
        export::capsule(call.py, result)
    };
    description = c"description" "(self) -> list" "The DB-API description of the result's columns" => |call| {
        let result = &call.this::<RelationResult>().0;
        let _pinned = result.pin()?;
        result.description(call.py)
    };
    return_type = c"return_type" "(self) -> str" "What the statement that ran returns: 'query_result', 'changed_rows' or 'nothing'" => |call| {
        // What a statement that expanded into several returns, its bind could only guess.
        let pinned = call.this::<RelationResult>().0.pin()?;
        Ok(return_type_name(pinned.pinned.metadata()?.return_type))
    };
    rowcount = c"rowcount" "(self) -> int" "The rows a write changed, -1 for any other statement" => |call| {
        let result = &call.this::<RelationResult>().0;
        let _pinned = result.pin()?;
        result.rowcount()
    };
    to_box = c"to_box" "(self, max_width: int | None = None, max_rows: int | None = None, *, max_col_width: int | None = None, null_value: str | None = None, render_mode: object | None = None) -> str" "The rows rendered as the box text show() prints" => |call| {
        let config = box_config(call)?;
        let (_, pinned) = pinned(call, false, "to_box")?;
        text(call.py, &render_box(call.py, &pinned.pinned, config)?).map_err(Into::into)
    };
    drain = c"drain" "(self) -> None" "Run the statement to its end without reading its rows, then close" => |call| {
        let result = &call.this::<RelationResult>().0;
        let _pinned = result.pin()?;
        result.complete(call.py)?;
        Ok(Nothing)
    };
    close = c"close" "(self) -> None" "End the statement and drop its rows" => |call| {
        let result = &call.this::<RelationResult>().0;
        let _pinned = result.pin()?;
        result.close(call.py);
        Ok(Nothing)
    };
}

fn box_config(call: &Arguments<'_, '_>) -> Result<BoxRendererConfig> {
    let size = |index| -> Result<Option<usize>> {
        let value = call.optional_index(index)?;
        Ok(value.map(|value| usize::try_from(value).unwrap_or(usize::MAX)))
    };
    let default = BoxRendererConfig::default();
    let default_width = if environment::is_jupyter() {
        10_000
    } else {
        default.max_width
    };
    let config = BoxRendererConfig {
        // The relation submits at most this many rows, so that a result of exactly this size
        // renders as truncated.
        limit: 10_000,
        max_width: size(0)?.unwrap_or(default_width),
        max_rows: size(1)?.unwrap_or(default.max_rows),
        max_col_width: size(2)?.unwrap_or(default.max_col_width),
        null_value: call
            .optional_text(3)?
            .map_or(default.null_value.clone(), Into::into),
        ..default
    };
    let Some(mode) = call.some(4) else {
        return Ok(config);
    };
    let render_mode = match enums::read(mode, "RenderMode")? {
        Some(Choice::Number(0)) => BoxRenderMode::Rows,
        Some(Choice::Number(1)) => BoxRenderMode::Columns,
        Some(Choice::Name(name)) if name.is_empty() || name.eq_ignore_ascii_case("rows") => {
            BoxRenderMode::Rows
        }
        Some(Choice::Name(name)) if name.eq_ignore_ascii_case("columns") => BoxRenderMode::Columns,
        _ => {
            return Err(invalid_input(
                "'render_mode' accepts either a string, RenderMode or int value",
            ));
        }
    };
    Ok(BoxRendererConfig {
        render_mode,
        ..config
    })
}

#[derive(Default)]
struct BoxText(Vec<u8>);

impl BaseResultRenderer for BoxText {
    fn render_layout(&mut self, text: &[u8]) {
        self.0.extend_from_slice(text);
    }

    fn render_column_name(&mut self, text: &[u8]) {
        self.0.extend_from_slice(text);
    }

    fn render_type(&mut self, text: &[u8]) {
        self.0.extend_from_slice(text);
    }

    fn render_value(&mut self, text: &[u8], _: &LogicalType) {
        self.0.extend_from_slice(text);
    }

    fn render_null(&mut self, text: &[u8], _: &LogicalType) {
        self.0.extend_from_slice(text);
    }

    fn render_footer(&mut self, text: &[u8]) {
        self.0.extend_from_slice(text);
    }
}

/// Renders rows that are in the client already. Values are cast to text on the way, and a cast
/// can run Python, which must not use the connection meanwhile.
fn render_box(py: Python<'_>, result: &StatementResult, config: BoxRendererConfig) -> Result<Vec<u8>> {
    let Some(rows) = result.retained_rows() else {
        return Err(Error::internal("A box of a result that is not retained").into());
    };
    let session = result.session()?;
    py.detach(|| {
        let _claim = session.claim()?;
        let _scope = CallbackScope::new(session.state());
        let connection = session.lock();
        let names = &result.metadata()?.names;
        let mut renderer = BoxRendererState::prepare(config, &*connection, names, Arc::new(rows))?;
        let mut output = BoxText::default();
        renderer.render(&mut output, &*connection)?;
        Ok(output.0)
    })
}

pub fn register(module: &Bound<'_, PyModule>) -> PyResult<()> {
    let class = module.py().get_type::<RelationResult>();
    macro_rules! methods {
        ($($name:ident)*) => { $(class.method::<$name>()?;)* };
    }
    methods! {
        fetchall fetchmany fetchnumpy df torch tf arrow_table arrow_reader arrow_capsule to_box drain close
    }
    class.property::<description>()?;
    class.property::<return_type>()?;
    class.property::<rowcount>()?;
    class::add(module, &class)
}
