//! Helpers shared by the statements that work on a table: finding the table entry,
//! binding its constraints and default values, and `RETURNING` (DuckDB's
//! `Binder::BindConstraints`, `BindDefaultValues` and `BindReturning`).

use std::sync::Arc;

use roastedduck_ast::{Constraint, ParsedExpression, ParsedExpressionKind};
use roastedduck_catalog::{CatalogEntry, CatalogType, EntryKind, TableEntry};
use roastedduck_common::{Error, Result};
use roastedduck_types::{LogicalType, Value};

use super::super::expression::expand_star_expression;
use super::super::{BindScope, Binder, Binding, BindingAlias, BindingKind, BoundStatement};
use crate::expression::Expression;
use crate::expression_binder::{CheckBinder, CheckColumn, ConstantBinder, ExpressionBinder, ReturningBinder};
use crate::operator::{BoundConstraint, BoundForeignKeyInfo, ColumnIndex, LogicalOperator, SharedColumnIds};
use crate::prepared::StatementReturnType;

/// The table entry of a catalog entry.
pub fn table_of(entry: &CatalogEntry) -> Result<&TableEntry> {
    match &entry.kind {
        EntryKind::Table(table) => Ok(table),
        _ => Err(Error::internal("expected a table entry")),
    }
}

/// A table looked up for INSERT/UPDATE/DELETE, with the schema it was found in.
pub struct FoundTable {
    pub catalog: roastedduck_common::ByteString,
    pub schema: roastedduck_ast::SchemaKey,
    pub entry: Arc<CatalogEntry>,
}

/// `Catalog::GetEntry<TableCatalogEntry>`: the table called `name`; a view is an error.
pub fn find_table(
    scope: &BindScope<'_>,
    catalog: impl AsRef<[u8]>,
    schema: &roastedduck_ast::SchemaKey,
    name: impl AsRef<[u8]>,
) -> Result<FoundTable> {
    let name = name.as_ref();
    let catalog = catalog.as_ref();

    let (catalog, schema) = bind_schema_or_catalog(scope, catalog, schema)?;
    let found = scope
        .context
        .get_entry(&catalog, &schema, CatalogType::Table, name, false)?
        .ok_or_else(|| Error::internal("table lookup"))?;
    if !matches!(found.entry.kind, EntryKind::Table(_)) {
        return Err(Error::catalog(roastedduck_common::byte_format!(
            "{name} is not an table"
        )));
    }
    Ok(FoundTable {
        catalog: found.catalog,
        schema: found.schema,
        entry: found.entry,
    })
}

/// `Binder::BindSchemaOrCatalog`: a schema name that names a catalog becomes the
/// catalog (see [`crate::ClientContext::bind_schema_or_catalog`]).
pub fn bind_schema_or_catalog(
    scope: &BindScope<'_>,
    catalog: impl AsRef<[u8]>,
    schema: &roastedduck_ast::SchemaKey,
) -> Result<(roastedduck_common::ByteString, roastedduck_ast::SchemaKey)> {
    let catalog = catalog.as_ref();

    scope.context.bind_schema_or_catalog(catalog, schema)
}

/// "Table "t" does not have a column with name "x"" (`TableCatalogEntry::GetColumnIndex`).
pub fn missing_column_error(
    table: &TableEntry,
    table_name: impl AsRef<[u8]>,
    name: impl AsRef<[u8]>,
) -> Error {
    let name = name.as_ref();
    let table_name = table_name.as_ref();

    let names: Vec<roastedduck_common::ByteString> =
        table.columns.iter().map(|column| column.name.clone()).collect();
    let candidates =
        roastedduck_common::string_util::candidates_error_message_bytes(&names, name, b"Did you mean");
    Error::binder(roastedduck_common::byte_format!(
        "Table \"{table_name}\" does not have a column with name \"{name}\"\n{candidates}"
    ))
}

/// The columns of `table` as seen by CHECK constraints.
pub fn check_columns(table: &TableEntry) -> Vec<CheckColumn> {
    let mut physical = 0;
    table
        .columns
        .iter()
        .map(|column| {
            let index = if column.generated.is_none() {
                physical += 1;
                Some(physical - 1)
            } else {
                None
            };
            CheckColumn {
                name: column.name.clone(),
                logical_type: column.logical_type.clone(),
                physical: index,
                generated: column.generated.clone(),
            }
        })
        .collect()
}

/// Binds the constraints of `table` (DuckDB's `Binder::BindConstraints`).
pub fn bind_constraints(
    scope: &mut BindScope<'_>,
    table_name: impl AsRef<[u8]>,
    table: &TableEntry,
) -> Result<Vec<BoundConstraint>> {
    let table_name = table_name.as_ref();

    let columns = check_columns(table);
    let mut bound = Vec::with_capacity(table.constraints.len());
    for constraint in &table.constraints {
        bound.push(bind_constraint(scope, constraint, table_name, table, &columns)?);
    }
    // The generated columns are verified against appended rows (`VerifyAppendConstraints`).
    for column in &table.columns {
        let Some(generated) = &column.generated else {
            continue;
        };
        let mut expression = generated.clone();
        let mut binder = scope.binder.child()?;
        let mut generated_binder =
            crate::expression_binder::CheckBinder::generated(&mut binder, None, table_name, &columns)
                .with_target_type(column.logical_type.clone());
        let bound_expression = generated_binder.bind(&mut expression, true)?;
        bound.push(BoundConstraint::Generated {
            expression: bound_expression,
            text: roastedduck_common::byte_format!(
                "{} {} AS ({generated})",
                column.name,
                column.logical_type
            ),
        });
    }
    Ok(bound)
}

/// `Binder::BindConstraint`.
pub fn bind_constraint(
    scope: &mut BindScope<'_>,
    constraint: &Constraint,
    table_name: impl AsRef<[u8]>,
    table: &TableEntry,
    columns: &[CheckColumn],
) -> Result<BoundConstraint> {
    let table_name = table_name.as_ref();

    Ok(match constraint {
        Constraint::Check(check) => {
            let mut expression = (*check.expression).clone();
            let mut binder = scope.binder.child()?;
            let mut check_binder = CheckBinder::new(&mut binder, None, table_name, columns);
            let bound = check_binder.bind(&mut expression, true)?;
            BoundConstraint::Check {
                expression: bound,
                bound_columns: check_binder.bound_columns.clone(),
                text: roastedduck_common::byte_format!("CHECK({})", check.expression),
            }
        }
        Constraint::NotNull(not_null) => {
            let physical = table
                .logical_to_physical(not_null.index.0 as usize)
                .ok_or_else(|| Error::internal("NOT NULL constraint on a generated column"))?;
            BoundConstraint::NotNull(physical)
        }
        Constraint::Unique(unique) => {
            let keys = unique_keys(table_name, table, unique)?;
            BoundConstraint::Unique {
                keys,
                is_primary_key: unique.is_primary_key,
            }
        }
        Constraint::ForeignKey(fk) => BoundConstraint::ForeignKey(BoundForeignKeyInfo {
            fk_type: fk.fk_type,
            schema: fk.schema.clone(),
            table: fk.table.clone(),
            pk_keys: fk.pk_keys.iter().map(|k| k.0 as usize).collect(),
            fk_keys: fk.fk_keys.iter().map(|k| k.0 as usize).collect(),
        }),
    })
}

/// The physical key columns of a UNIQUE / PRIMARY KEY constraint
/// (`Binder::BindUniqueConstraint`).
pub fn unique_keys(
    table_name: impl AsRef<[u8]>,
    table: &TableEntry,
    unique: &roastedduck_ast::UniqueConstraint,
) -> Result<Vec<usize>> {
    let table_name = table_name.as_ref();

    if unique.index.0 != u64::MAX {
        let physical = table
            .logical_to_physical(unique.index.0 as usize)
            .ok_or_else(|| Error::internal("UNIQUE constraint on a generated column"))?;
        return Ok(vec![physical]);
    }
    let mut keys = Vec::with_capacity(unique.columns.len());
    for name in &unique.columns {
        let Some((logical, column)) = table.column(name) else {
            return Err(Error::catalog(roastedduck_common::byte_format!(
                "table \"{table_name}\" does not have a column named \"{name}\""
            )));
        };
        if column.generated.is_some() {
            return Err(generated_key_error(unique.is_primary_key, &column.name));
        }
        let physical = table
            .logical_to_physical(logical)
            .ok_or_else(|| Error::internal("generated column in a key"))?;
        if keys.contains(&physical) {
            return Err(Error::parser(roastedduck_common::byte_format!(
                "column \"{name}\" appears twice in primary key constraint"
            )));
        }
        keys.push(physical);
    }
    Ok(keys)
}

pub(super) fn generated_key_error(primary: bool, name: &[u8]) -> Error {
    let kind = if primary {
        "PRIMARY KEY"
    } else {
        "UNIQUE constraint"
    };
    Error::binder(roastedduck_common::byte_format!(
        "cannot create a {kind} on a generated column: {}",
        roastedduck_ast::keyword::write_optionally_quoted_bytes(name)
    ))
}

/// Binds the default value of every stored column (DuckDB's `BindDefaultValues`); columns
/// without a default get a typed NULL.
pub fn bind_default_values(scope: &mut BindScope<'_>, table: &TableEntry) -> Result<Vec<Expression>> {
    let path = table_catalog_schema(scope, table);
    let mut defaults = Vec::new();
    for (_, _, column) in table.physical_columns() {
        defaults.push(bind_default_value_in(
            scope,
            column.default_value.as_ref(),
            &column.logical_type,
            path.as_ref(),
        )?);
    }
    Ok(defaults)
}

/// The catalog and schema of a table, found through its storage.
pub fn table_catalog_schema(
    scope: &BindScope<'_>,
    table: &TableEntry,
) -> Option<(roastedduck_common::ByteString, roastedduck_ast::SchemaKey)> {
    let storage = table.storage.as_ref()?;
    let catalog = scope
        .context
        .catalogs
        .iter()
        .find(|catalog| catalog.io().is_ok_and(|io| Arc::ptr_eq(io, storage.io())))?;
    Some((
        roastedduck_common::ByteString::from(catalog.name().as_ref()),
        storage.info().schema_name(),
    ))
}

/// Binds one `DEFAULT` expression with target type `ty`.
pub fn bind_default_value(
    scope: &mut BindScope<'_>,
    default: Option<&ParsedExpression>,
    ty: &LogicalType,
) -> Result<Expression> {
    bind_default_value_in(scope, default, ty, None)
}

/// Binds one `DEFAULT` expression with target type `ty`; names resolve in `path`
/// (`catalog`, `schema`) first, then its catalog's `main` (`Binder::BindDefaultValues`).
pub fn bind_default_value_in(
    scope: &mut BindScope<'_>,
    default: Option<&ParsedExpression>,
    ty: &LogicalType,
    path: Option<&(roastedduck_common::ByteString, roastedduck_ast::SchemaKey)>,
) -> Result<Expression> {
    let Some(default) = default else {
        return Ok(Expression::constant(Value::null(ty.clone())));
    };
    let mut copy = default.clone();
    if crate::expression_binder::parsed_has_parameter(&mut copy) {
        return Err(Error::binder("DEFAULT values cannot contain parameters"));
    }
    let mut binder = scope.binder.child()?;
    if let Some((catalog, schema)) = path {
        // `Binder::SetSearchPath(catalog, schema)`: the table's schema comes before the
        // client's search path.
        binder.context = Arc::new(binder.context.with_view_search_path(catalog, schema));
    }
    let mut constant_binder = ConstantBinder::new(&mut binder, None, "DEFAULT value");
    constant_binder.state().target_type = Some(ty.clone());
    constant_binder.bind(&mut copy, true)
}

/// Replaces `DEFAULT` in an expression by the column's default (DuckDB's
/// `TryReplaceDefaultExpression`).
pub fn expand_default(expr: &mut ParsedExpression, default: Option<&ParsedExpression>, ty: &LogicalType) {
    if !matches!(expr.kind, ParsedExpressionKind::Default) {
        return;
    }
    *expr = default
        .cloned()
        .unwrap_or_else(|| roastedduck_ast::ParsedExpression::constant(Value::null(ty.clone())));
}

/// `RETURNING` (DuckDB's `Binder::BindReturning`): a projection over the modifying
/// operator, whose output columns are the table's stored columns.
pub fn bind_returning(
    scope: &mut BindScope<'_>,
    returning_list: Vec<ParsedExpression>,
    table_name: impl AsRef<[u8]>,
    table: &Arc<CatalogEntry>,
    alias: impl AsRef<[u8]>,
    table_index: u64,
    child: LogicalOperator,
) -> Result<BoundStatement> {
    let alias = alias.as_ref();
    let table_name = table_name.as_ref();

    bind_returning_with_virtual(
        scope,
        returning_list,
        table_name,
        table,
        alias,
        table_index,
        child,
        None,
    )
}

/// `VerifyNotExcluded`: `excluded.column` (of `ON CONFLICT`) cannot be returned.
pub(crate) fn verify_not_excluded(expression: &mut ParsedExpression) -> Result<()> {
    if let ParsedExpressionKind::ColumnRef(column) = &expression.kind {
        let names = &column.column_names;
        let table_name = match names.len() {
            2 => Some(&names[0]),
            3 => Some(&names[1]),
            4 => Some(&names[2]),
            _ => None,
        };
        if table_name.is_some_and(|name| name.eq_ignore_ascii_case("excluded")) {
            return Err(Error::not_implemented(
                "'excluded' qualified columns are not supported in the RETURNING clause yet",
            ));
        }
        return Ok(());
    }
    crate::expression_binder::for_each_child(expression, &mut verify_not_excluded)
}

/// The virtual `merge_action` column of `MERGE INTO ... RETURNING` (DuckDB's
/// `VIRTUAL_COLUMN_START`).
pub const VIRTUAL_COLUMN_START: u64 = 1 << 63;

/// [`bind_returning`] with an extra virtual column `(name, type)` that the child outputs
/// after the table's columns.
#[allow(clippy::too_many_arguments, reason = "mirrors Binder::BindReturning")]
pub fn bind_returning_with_virtual(
    scope: &mut BindScope<'_>,
    mut returning_list: Vec<ParsedExpression>,
    table_name: impl AsRef<[u8]>,
    table: &Arc<CatalogEntry>,
    alias: impl AsRef<[u8]>,
    table_index: u64,
    child: LogicalOperator,
    extra_virtual: Option<(&str, LogicalType)>,
) -> Result<BoundStatement> {
    let alias = alias.as_ref();
    let table_name = table_name.as_ref();

    let entry = table_of(table)?;
    let mut binder = Binder::new(Arc::clone(&scope.context))?;
    // Every stored column is output by the child in order: pre-register them so that the
    // binding positions are the physical column indexes.
    let shared: SharedColumnIds = SharedColumnIds::default();
    {
        let mut ids = shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        for (_, logical, _) in entry.physical_columns() {
            ids.push(ColumnIndex::new(logical as u64));
        }
        if extra_virtual.is_some() {
            ids.push(ColumnIndex::new(VIRTUAL_COLUMN_START));
        }
    }
    // `rowid` is not a column of the returned rows; only MERGE adds `merge_action`.
    let virtual_columns: Vec<(u64, roastedduck_common::ByteString, LogicalType)> = extra_virtual
        .map(|(name, ty)| (VIRTUAL_COLUMN_START, name.into(), ty))
        .into_iter()
        .collect();
    let names: Vec<roastedduck_common::ByteString> = entry.columns.iter().map(|c| c.name.clone()).collect();
    let types: Vec<LogicalType> = entry.columns.iter().map(|c| c.logical_type.clone()).collect();
    let binding_alias = if alias.is_empty() {
        BindingAlias::new(table_name)
    } else {
        BindingAlias::new(alias)
    };
    binder.bind_context.add_binding(Binding::new(
        BindingKind::Table {
            bound_column_ids: shared,
            entry: Some(Arc::clone(table)),
            virtual_columns,
        },
        binding_alias,
        types,
        names,
        table_index,
    )?);
    let mut expanded = Vec::new();
    {
        let mut returning_scope = BindScope::root(&mut binder);
        for expression in std::mem::take(&mut returning_list) {
            expand_star_expression(&mut returning_scope, expression, &mut expanded)?;
        }
    }
    if expanded.is_empty() {
        return Err(Error::binder("RETURNING list is empty!"));
    }
    let mut result_names = Vec::new();
    let mut result_types = Vec::new();
    let mut projections = Vec::new();
    for mut expression in expanded {
        verify_not_excluded(&mut expression)?;
        let mut returning_binder = ReturningBinder::new(&mut binder, None);
        let bound = returning_binder.bind(&mut expression, true)?;
        result_names.push(bound.name());
        result_types.push(bound.return_type.clone());
        projections.push(bound);
    }
    let projection = LogicalOperator::projection(scope.generate_table_index(), projections, child);
    scope.with_properties(|properties| properties.return_type = StatementReturnType::QueryResult);
    Ok(BoundStatement::new(projection, result_names, result_types))
}
