//! `Statement`: a statement `extract_statements()` parsed.

use crate::class::{self, opaque_class};
use crate::enums;
use crate::error::Result;
use crate::function::{Target, native_functions};
use crate::python::text;
use pyo3::prelude::*;
use pyo3::types::{PyList, PySet};
use roastedduck::{SqlStatement, StatementReturnType, StatementType};
use roastedduck_common::Error;

#[pyclass(module = "_duckdb", name = "Statement", frozen, weakref)]
#[derive(Debug)]
pub struct PyStatement {
    pub statement: SqlStatement,
}

opaque_class!(PyStatement, "Statement");

/// What a statement of this type may return, before the engine bound it.
fn expected_results(kind: StatementType) -> Result<&'static [StatementReturnType]> {
    use StatementReturnType::{ChangedRows, Nothing, QueryResult};
    use StatementType as Kind;
    Ok(match kind {
        Kind::PrepareStatement
        | Kind::VacuumStatement
        | Kind::AlterStatement
        | Kind::TransactionStatement
        | Kind::SetStatement
        | Kind::LoadStatement
        | Kind::ExportStatement
        | Kind::DropStatement
        | Kind::DetachStatement
        | Kind::CreateFuncStatement
        | Kind::CopyDatabaseStatement
        | Kind::AttachStatement => &[Nothing],
        Kind::PragmaStatement
        | Kind::ExplainStatement
        | Kind::LogicalPlanStatement
        | Kind::CallStatement
        | Kind::SelectStatement
        | Kind::ExecuteStatement => &[QueryResult],
        Kind::CopyStatement | Kind::DeleteStatement | Kind::UpdateStatement | Kind::InsertStatement => {
            &[ChangedRows, QueryResult]
        }
        Kind::AnalyzeStatement
        | Kind::VariableSetStatement
        | Kind::RelationStatement
        | Kind::ExtensionStatement
        | Kind::CreateStatement
        | Kind::MultiStatement
        | Kind::MergeIntoStatement => &[ChangedRows, QueryResult, Nothing],
        _ => {
            return Err(Error::internal(format!(
                "Unrecognized StatementType in ExpectedResultType: {}",
                kind.name().trim_end_matches("_STATEMENT")
            ))
            .into());
        }
    })
}

native_functions! {
    query = c"query" "(self) -> str" "Get the query equivalent to this statement." => |call| {
        let statement = &call.this::<PyStatement>().statement;
        let start = statement.location as usize;
        let own = statement.query.as_bytes().get(start..start + statement.length as usize);
        Ok(text(call.py, own.unwrap_or(&statement.query))?)
    };
    named_parameters = c"named_parameters" "(self) -> set" "Get the map of named parameters this statement has." => |call| {
        let set = PySet::empty(call.py)?;
        for (name, _) in call.this::<PyStatement>().statement.named_param_map.iter() {
            set.add(text(call.py, name)?)?;
        }
        Ok(set)
    };
    expected_result_type = c"expected_result_type" "(self) -> list" "Get the expected type of result produced by this statement, actual type may vary depending on the statement." => |call| {
        let list = PyList::empty(call.py);
        for kind in expected_results(call.this::<PyStatement>().statement.statement_type())? {
            list.append(enums::member(call.py, "ExpectedResultType", *kind as i64)?)?;
        }
        Ok(list)
    };
    type_ = c"type" "(self) -> _duckdb.StatementType" "Get the type of the statement." => |call| {
        Ok(enums::member(call.py, "StatementType", call.this::<PyStatement>().statement.statement_type() as i64)?)
    };
}

pub fn register(module: &Bound<'_, PyModule>) -> PyResult<()> {
    let class = module.py().get_type::<PyStatement>();
    class.property::<query>()?;
    class.property::<named_parameters>()?;
    class.property::<expected_result_type>()?;
    class.property::<type_>()?;
    class::add(module, &class)
}
