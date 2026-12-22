//! `ALTER TABLE` and `ALTER VIEW` (DuckDB's `Binder::Bind(AlterStatement &)` and the
//! checks of `DuckTableEntry::AlterEntry`, which are done here so that execution only
//! changes storage and the catalog).

use std::sync::Arc;

use roastedduck_ast::visit::{VisitorMut, walk_expression};
use roastedduck_ast::{
    AlterInfo, AlterInfoKind, AlterTableInfo, AlterViewInfo, Constraint, ForeignKeyType, NotNullConstraint,
    OnEntryNotFound, ParsedExpression, ParsedExpressionKind, TableColumnType, UniqueConstraint,
};
use roastedduck_catalog::{CatalogType, EntryKind, TableColumn, TableEntry};
use roastedduck_common::{ByteString, Error, LogicalIndex, Result};
use roastedduck_types::{LogicalType, LogicalTypeId};

use super::super::expression::bind_logical_type_in_schema;
use super::super::{BindScope, BoundStatement};
use super::table::{
    bind_constraints, bind_default_value, bind_schema_or_catalog, check_columns, missing_column_error,
    unique_keys,
};
use crate::expression_binder::{AlterBinder, ExpressionBinder};
use crate::operator::{
    AlterAction, AlterDependencies, BoundConstraint, LogicalAlter, LogicalKind, LogicalOperator,
};
use crate::prepared::StatementReturnType;

/// `ALTER SCHEMA ... SET / RESET (options)` (DuckDB 2.0.1's `Bind(AlterStatement &)` for
/// `ALTER_SCHEMA` and `Catalog::Alter`): the schema path resolves as `CREATE SCHEMA`'s does;
/// a missing schema is an error unless `IF EXISTS`, and DuckDB schemas have no options, which
/// the alter refuses when it runs.
fn bind_alter_schema(scope: &mut BindScope<'_>, info: &AlterInfo, reset: bool) -> Result<BoundStatement> {
    let mut path = info.schema.path();
    if path.is_empty() {
        return Err(Error::internal("ALTER SCHEMA without a name"));
    }
    let leading_is_catalog = match path.len() {
        1 => false,
        2 => !scope
            .context
            .bind_schema_or_catalog(b"", &roastedduck_ast::SchemaKey::new(&path[0]))?
            .0
            .is_empty(),
        _ => scope.context.is_database(&path[0]),
    };
    let catalog = if leading_is_catalog {
        path.remove(0)
    } else if path.len() > 1 {
        scope.context.catalog_of_schema(&path[0])
    } else {
        scope.context.default_catalog()
    };
    let schema = roastedduck_ast::SchemaKey::from_path(&path);
    let entry = scope
        .context
        .catalog(&catalog)
        .and_then(|found| found.schema(&scope.context.transaction, &schema));
    let entry = match entry {
        Some(entry) => Some(entry),
        None if info.if_not_found == OnEntryNotFound::ReturnNull => None,
        None => {
            return Err(Error::catalog(roastedduck_common::byte_format!(
                "Schema with name {} does not exist!",
                schema.leaf()
            )));
        }
    };
    let plan = LogicalAlter {
        catalog,
        schema,
        action: if entry.is_some() {
            AlterAction::SchemaOptions { reset }
        } else {
            AlterAction::Nothing
        },
        entry,
        dependents_allowed: true,
        info: None,
        dependencies: None,
    };
    Ok(BoundStatement::new(
        LogicalOperator::new(LogicalKind::Alter(Box::new(plan))),
        vec!["Success".into()],
        vec![LogicalType::BOOLEAN],
    ))
}

/// Binds `ALTER TABLE` / `ALTER VIEW`.
pub fn bind_alter(scope: &mut BindScope<'_>, info: &mut AlterInfo) -> Result<BoundStatement> {
    scope.with_properties(|properties| properties.return_type = StatementReturnType::Nothing);
    let ty = match &info.kind {
        // `SetColumnCommentInfo::TryResolveCatalogEntry` looks up a table or a view.
        AlterInfoKind::AlterTable(_) | AlterInfoKind::SetColumnComment(_) => CatalogType::Table,
        AlterInfoKind::AlterView(_) => CatalogType::View,
        AlterInfoKind::ChangeOwnership(change) => CatalogType::from_ast(change.entry_catalog_type)
            .ok_or_else(|| Error::internal("ALTER OWNED BY of an unexpected entry"))?,
        AlterInfoKind::SetComment(comment) => CatalogType::from_ast(comment.entry_catalog_type)
            .ok_or_else(|| Error::internal("COMMENT ON an unexpected entry"))?,
        AlterInfoKind::AlterSchema(schema_info) => {
            let reset = matches!(schema_info, roastedduck_ast::AlterSchemaInfo::ResetSchemaOptions(_));
            return bind_alter_schema(scope, info, reset);
        }
        // `ALTER DATABASE` changes the database manager, not a catalog.
        AlterInfoKind::AlterDatabase(_) => {
            return Ok(BoundStatement::new(
                LogicalOperator::new(LogicalKind::AlterDatabase(info.clone())),
                vec!["Success".into()],
                vec![LogicalType::BOOLEAN],
            ));
        }
    };
    let (catalog, schema) = bind_schema_or_catalog(scope, &info.catalog, &info.schema)?;
    // `ResolveCatalog`: a nested schema path names its catalog.
    let (catalog, schema) = scope.context.resolve_qualification(&catalog, &schema);
    let if_exists = info.if_not_found == OnEntryNotFound::ReturnNull;
    let found = scope
        .context
        .get_entry(&catalog, &schema, ty, &info.name, if_exists)?;
    let plan = match found {
        None => LogicalAlter {
            catalog,
            schema,
            entry: None,
            action: AlterAction::Nothing,
            dependents_allowed: true,
            info: None,
            dependencies: None,
        },
        Some(found) => {
            if found.catalog.eq_ignore_ascii_case("system") {
                return Err(Error::binder("Can not comment on System Catalog entries"));
            }
            if scope
                .context
                .catalog(&found.catalog)
                .is_some_and(|catalog| catalog.backend().is_some())
            {
                // Remote catalogs bind/execute their own schema change. Do not
                // rebuild their table entry as a native storage definition.
                let mut logged = info.clone();
                logged.catalog.clone_from(&found.catalog);
                logged.schema.clone_from(&found.schema);
                logged.name.clone_from(found.entry.name());
                if let AlterInfoKind::AlterTable(AlterTableInfo::AddColumn(add)) = &mut logged.kind {
                    add.new_column.logical_type = bind_logical_type_in_schema(
                        &scope.context,
                        &add.new_column.logical_type,
                        &found.catalog,
                        &found.schema,
                    )?;
                }
                let plan = LogicalAlter {
                    catalog: found.catalog,
                    schema: found.schema,
                    entry: Some(found.entry),
                    action: AlterAction::Nothing,
                    dependents_allowed: true,
                    info: Some(Box::new(logged)),
                    dependencies: None,
                };
                return Ok(BoundStatement::new(
                    LogicalOperator::new(LogicalKind::Alter(Box::new(plan))),
                    vec!["Success".into()],
                    vec![LogicalType::BOOLEAN],
                ));
            }
            let action = match &info.kind {
                AlterInfoKind::AlterView(AlterViewInfo::RenameView(rename)) => {
                    if !matches!(found.entry.kind, EntryKind::View(_)) {
                        return Err(Error::catalog("Can only modify table with ALTER TABLE statement"));
                    }
                    AlterAction::Rename(rename.new_view_name.clone())
                }
                AlterInfoKind::SetComment(comment) => AlterAction::SetComment(comment.comment_value.clone()),
                AlterInfoKind::SetColumnComment(comment) => {
                    // The comment is kept by the name of the column in the view's query.
                    if let EntryKind::View(view) = &found.entry.kind
                        && view.columns.get().is_none()
                    {
                        super::bind_view(&scope.context, &found.entry, view, &found.catalog, &found.schema)?;
                    }
                    AlterAction::SetColumnComment {
                        column: comment.column_name.clone(),
                        comment: comment.comment_value.clone(),
                    }
                }
                AlterInfoKind::ChangeOwnership(change) => AlterAction::ChangeOwnership {
                    owner_schema: change.owner_schema.clone(),
                    owner_name: change.owner_name.clone(),
                },
                AlterInfoKind::AlterTable(AlterTableInfo::RenameTable(rename))
                    if matches!(found.entry.kind, EntryKind::View(_)) =>
                {
                    AlterAction::Rename(rename.new_table_name.clone())
                }
                AlterInfoKind::AlterTable(alter) => {
                    let EntryKind::Table(table) = &found.entry.kind else {
                        if is_add_unique_constraint(alter) {
                            // `Binder::BindAlterAddIndex`.
                            return Err(Error::binder(roastedduck_common::byte_format!(
                                "Cannot execute the `ALTER TABLE` statement on `{}`, only `Table` entries are accepted.",
                                found.entry.catalog_type().display_name()
                            )));
                        }
                        return Err(Error::catalog("Can only modify view with ALTER VIEW statement"));
                    };
                    bind_alter_table(
                        scope,
                        (&found.catalog, &found.schema),
                        found.entry.name(),
                        table,
                        alter,
                    )?
                }
                _ => return Err(Error::internal("unexpected ALTER")),
            };
            let dependents_allowed = matches!(
                &info.kind,
                AlterInfoKind::AlterTable(AlterTableInfo::AddColumn(_) | AlterTableInfo::SetDefault(_))
            );
            let mut logged = info.clone();
            logged.catalog.clone_from(&found.catalog);
            logged.schema.clone_from(&found.schema);
            bind_alter_types(scope, (&found.catalog, &found.schema), &mut logged)?;
            if let AlterInfoKind::SetColumnComment(comment) = &mut logged.kind {
                // `SetColumnCommentInfo::TryResolveCatalogEntry`: the logged entry type is
                // the table or view found; DuckDB cannot replay an unresolved one.
                comment.catalog_entry_type = found.entry.dependency_type();
            }
            let dependencies =
                alter_dependencies(scope, (&found.catalog, &found.schema), &found.entry, &action)?;
            LogicalAlter {
                catalog: found.catalog,
                schema: found.schema,
                entry: Some(Arc::clone(&found.entry)),
                action,
                dependents_allowed,
                info: Some(Box::new(logged)),
                dependencies,
            }
        }
    };
    Ok(BoundStatement::new(
        LogicalOperator::new(LogicalKind::Alter(Box::new(plan))),
        vec!["Success".into()],
        vec![LogicalType::BOOLEAN],
    ))
}

/// `BindAlterTypes`: the statement logged to the WAL carries the bound types of a new
/// column or field and of an `ALTER COLUMN ... TYPE`, which without `USING` casts the column.
/// The types resolve in the altered table's schema first.
fn bind_alter_types(
    scope: &BindScope<'_>,
    (catalog, schema): (&[u8], &roastedduck_ast::SchemaKey),
    info: &mut AlterInfo,
) -> Result<()> {
    let AlterInfoKind::AlterTable(alter) = &mut info.kind else {
        return Ok(());
    };
    let bind = |ty: &LogicalType| bind_logical_type_in_schema(&scope.context, ty, catalog, schema);
    match alter {
        AlterTableInfo::AddColumn(add) => {
            add.new_column.logical_type = bind(&add.new_column.logical_type)?;
        }
        AlterTableInfo::AddField(add) => {
            add.new_field.logical_type = bind(&add.new_field.logical_type)?;
        }
        AlterTableInfo::AlterColumnType(change) => {
            // The logged cast names the type as written; replay binds it in the table's
            // schema again.
            let written = change.target_type.clone();
            change.target_type = bind(&change.target_type)?;
            if change.expression.is_none() && change.target_type.id() != LogicalTypeId::Unknown {
                change.expression = Some(Box::new(ParsedExpression::cast(
                    ParsedExpression::column_ref(change.column_path.clone()),
                    &written,
                )));
            }
        }
        _ => {}
    }
    Ok(())
}

/// The dependencies an `ALTER` of a table makes it store. The changes of its definition
/// bind the new definition again (`BindCreateTableInfo` on the altered `GetInfo()`) and the
/// dependency manager takes the result (`SetAlterDependencies`); a column comment binds the
/// table again too, but neither adds the referenced tables of its foreign keys nor changes
/// the dependency manager's (`DuckTableEntry::SetColumnComment`). Renames and comments copy
/// the table with its dependencies (`None`). An `ALTER` replayed from the WAL does not bind
/// the defaults (`AlterBindMode::SKIP_BINDING`).
fn alter_dependencies(
    scope: &mut BindScope<'_>,
    (catalog, schema): (&[u8], &roastedduck_ast::SchemaKey),
    entry: &roastedduck_catalog::CatalogEntry,
    action: &AlterAction,
) -> Result<Option<AlterDependencies>> {
    let (definition, replace_manager) = match (action, &entry.kind) {
        (AlterAction::SetColumnComment { .. }, EntryKind::Table(table)) => (table, false),
        // A duplicate constraint fails before the table is bound again (`AddConstraint`).
        (
            AlterAction::AddUniqueConstraint {
                existing: Some(_), ..
            },
            _,
        ) => return Ok(None),
        _ => match action.definition() {
            Some(definition) => (definition, true),
            None => return Ok(None),
        },
    };
    let skip_defaults = scope.context.config.replaying_wal;
    let stored = super::create::rebound_table_dependencies(
        scope,
        catalog,
        schema,
        entry.name(),
        definition,
        entry.temporary,
        skip_defaults,
        replace_manager,
    )?;
    Ok(Some(AlterDependencies {
        stored,
        replace_manager,
    }))
}

/// The logical index of column `name`; a missing column is an error.
fn column_index(table: &TableEntry, table_name: &[u8], name: &[u8]) -> Result<usize> {
    table
        .column(name)
        .map(|(index, _)| index)
        .ok_or_else(|| missing_column_error(table, table_name, name))
}

/// A table definition with `columns` and `constraints` (DuckDB re-binds the
/// `CreateTableInfo`); the NOT NULL columns follow from the constraints.
fn definition(columns: Vec<TableColumn>, constraints: Vec<Constraint>) -> TableEntry {
    let not_null_columns = constraints
        .iter()
        .filter_map(|constraint| match constraint {
            Constraint::NotNull(not_null) => usize::try_from(not_null.index.0).ok(),
            _ => None,
        })
        .collect();
    TableEntry {
        columns,
        not_null_columns,
        constraints,
        storage: None,
        backend: None,
        triggers: roastedduck_catalog::TableTriggers::default(),
    }
}

/// The key column names of a foreign key on this table's side.
fn foreign_key_columns(fk: &roastedduck_ast::ForeignKeyConstraint) -> Vec<ByteString> {
    match fk.fk_type {
        ForeignKeyType::FkTypeForeignKeyTable => fk.fk_columns.clone(),
        ForeignKeyType::FkTypeSelfReferenceTable => {
            let mut columns = fk.pk_columns.clone();
            columns.extend(fk.fk_columns.iter().cloned());
            columns
        }
        ForeignKeyType::FkTypePrimaryKeyTable => fk.pk_columns.clone(),
    }
}

/// `DuckTableEntry::AlterEntry` for `ALTER TABLE`.
fn bind_alter_table(
    scope: &mut BindScope<'_>,
    table_schema: (&[u8], &roastedduck_ast::SchemaKey),
    table_name: &[u8],
    table: &TableEntry,
    alter: &AlterTableInfo,
) -> Result<AlterAction> {
    match alter {
        AlterTableInfo::RenameColumn(rename) => {
            rename_column(table, table_name, &rename.old_name, &rename.new_name)
        }
        AlterTableInfo::RenameTable(rename) => Ok(AlterAction::Rename(rename.new_table_name.clone())),
        AlterTableInfo::AddColumn(add) => add_column(
            scope,
            table_schema,
            table,
            &add.new_column,
            add.if_column_not_exists,
        ),
        AlterTableInfo::RemoveColumn(remove) => remove_column(scope, table, table_name, remove),
        AlterTableInfo::SetDefault(set) => {
            let column_name = single_column(
                &set.column_path,
                "Setting a default value on a nested field is not yet supported",
            )?;
            let index = column_index(table, table_name, column_name)?;
            let mut columns = table.columns.clone();
            let column = &mut columns[index];
            if column.generated.is_some() {
                return Err(Error::new_bytes(
                    roastedduck_common::ErrorKind::Binder,
                    [
                        "Cannot SET DEFAULT for generated column \"".as_bytes(),
                        column.name.as_bytes(),
                        "\"".as_bytes(),
                    ]
                    .concat(),
                ));
            }
            column.default_value = set.expression.as_deref().cloned();
            let ty = column.logical_type.clone();
            let path = super::table::table_catalog_schema(scope, table);
            super::table::bind_default_value_in(scope, column.default_value.as_ref(), &ty, path.as_ref())?;
            Ok(AlterAction::Definition(definition(
                columns,
                table.constraints.clone(),
            )))
        }
        AlterTableInfo::SetNotNull(set) => {
            let column_name = single_column(
                &set.column_path,
                "Setting a NOT NULL constraint on a nested field is not yet supported",
            )?;
            let index = column_index(table, table_name, column_name)?;
            if table.columns[index].generated.is_some() {
                return Err(Error::binder("Unsupported constraint for generated column!"));
            }
            if table.not_null_columns.contains(&index) {
                return Ok(AlterAction::Definition(definition(
                    table.columns.clone(),
                    table.constraints.clone(),
                )));
            }
            let mut constraints = table.constraints.clone();
            constraints.push(Constraint::NotNull(NotNullConstraint {
                index: LogicalIndex(index as u64),
            }));
            let column = table
                .logical_to_physical(index)
                .ok_or_else(|| Error::internal("NOT NULL on a generated column"))?;
            Ok(AlterAction::SetNotNull {
                definition: definition(table.columns.clone(), constraints),
                column,
            })
        }
        AlterTableInfo::DropNotNull(drop) => {
            let column_name = single_column(
                &drop.column_path,
                "Dropping a NOT NULL constraint on a nested field is not yet supported",
            )?;
            let index = column_index(table, table_name, column_name)?;
            for constraint in &table.constraints {
                if let Constraint::Unique(key) = constraint
                    && key.is_primary_key
                    && (key.index.0 == index as u64
                        || key
                            .columns
                            .iter()
                            .any(|name| name.eq_ignore_ascii_case(column_name)))
                {
                    return Err(Error::catalog(roastedduck_common::byte_format!(
                        "column {} is in a primary key",
                        roastedduck_types::identifier::write_quoted_bytes(column_name, b'"')
                    )));
                }
            }
            let mut constraints = table.constraints.clone();
            if let Some(position) = constraints
                .iter()
                .position(|c| matches!(c, Constraint::NotNull(not_null) if not_null.index.0 == index as u64))
            {
                constraints.remove(position);
            }
            Ok(AlterAction::Definition(definition(
                table.columns.clone(),
                constraints,
            )))
        }
        AlterTableInfo::AlterColumnType(change) => alter_column_type(
            scope,
            table_schema,
            table,
            table_name,
            single_column(
                &change.column_path,
                "Changing the type of a nested field is not yet supported",
            )?,
            &change.target_type,
            change.expression.as_deref(),
        ),
        AlterTableInfo::AddConstraint(add) => add_constraint(table, table_name, &add.constraint),
        AlterTableInfo::AddField(add) => {
            let mut add = (**add).clone();
            add.new_field.logical_type = bind_logical_type_in_schema(
                &scope.context,
                &add.new_field.logical_type,
                table_schema.0,
                table_schema.1,
            )?;
            column_index(table, table_name, &add.column_path[0])?;
            let change = super::alter_struct::add_field(table, &add)?;
            field_change(scope, table_schema, table, table_name, change)
        }
        AlterTableInfo::RemoveField(remove) => field_change(
            scope,
            table_schema,
            table,
            table_name,
            super::alter_struct::remove_field(table, remove)?,
        ),
        AlterTableInfo::RenameField(rename) => field_change(
            scope,
            table_schema,
            table,
            table_name,
            Some(super::alter_struct::rename_field(table, rename)?),
        ),
        AlterTableInfo::SetPartitionedBy(_) => Err(Error::not_implemented(
            "SET PARTITIONED BY is not supported for DuckDB tables",
        )),
        AlterTableInfo::SetSortedBy(_) => Err(Error::not_implemented(
            "SET SORTED BY is not supported for DuckDB tables",
        )),
        AlterTableInfo::SetTableOptions(_) => Err(Error::not_implemented(
            "SET (<options>) is not supported for DuckDB tables",
        )),
        AlterTableInfo::ResetTableOptions(_) => Err(Error::not_implemented(
            "RESET (<options>) is not supported for DuckDB tables",
        )),
        other @ AlterTableInfo::ForeignKeyConstraint(_) => Err(Error::not_implemented(
            roastedduck_common::byte_format!("ALTER TABLE {}", other.alter_table_type().name()),
        )),
    }
}

/// A struct field change as the `ALTER COLUMN TYPE` DuckDB turns it into
/// (`ChangeColumnType` with the `remap_struct` expression); `None` changes nothing.
fn field_change(
    scope: &mut BindScope<'_>,
    table_schema: (&[u8], &roastedduck_ast::SchemaKey),
    table: &TableEntry,
    table_name: &[u8],
    change: Option<super::alter_struct::FieldChange>,
) -> Result<AlterAction> {
    let Some(change) = change else {
        return Ok(AlterAction::Nothing);
    };
    let mut action = alter_column_type(
        scope,
        table_schema,
        table,
        table_name,
        &change.column,
        &change.new_type,
        Some(&change.expression),
    )?;
    if let Some(default) = change.default
        && let AlterAction::AlterType { definition, .. } = &mut action
    {
        let index = column_index(table, table_name, &change.column)?;
        definition.columns[index].default_value = Some(default);
    }
    Ok(action)
}

/// The generated columns whose expressions reference column `index`, directly or through
/// other generated columns (`ColumnDependencyManager::GetDependents`).
fn generated_dependents(table: &TableEntry, table_name: &[u8], index: usize) -> Vec<usize> {
    let name_of = |i: usize| table.columns[i].name.as_bytes();
    let mut dependents: Vec<usize> = Vec::new();
    let mut frontier = vec![index];
    while let Some(current) = frontier.pop() {
        let name = name_of(current).to_owned();
        for (i, column) in table.columns.iter().enumerate() {
            let Some(generated) = &column.generated else {
                continue;
            };
            if dependents.contains(&i) || i == index {
                continue;
            }
            let mut finder = FindColumnRef {
                table_name,
                name: &name,
                found: false,
            };
            let mut copy = generated.clone();
            finder.visit_expression(&mut copy);
            if finder.found {
                dependents.push(i);
                frontier.push(i);
            }
        }
    }
    dependents
}

/// Whether an expression references column `name`.
struct FindColumnRef<'a> {
    table_name: &'a [u8],
    name: &'a [u8],
    found: bool,
}

impl VisitorMut for FindColumnRef<'_> {
    fn visit_expression(&mut self, expression: &mut ParsedExpression) {
        if let ParsedExpressionKind::ColumnRef(column) = &expression.kind
            && column
                .column_names
                .get(column.column_name_index(self.table_name))
                .is_some_and(|name| name.as_bytes().eq_ignore_ascii_case(self.name))
        {
            self.found = true;
        }
        walk_expression(self, expression);
    }
}

/// Renames column references to `old` in parsed expressions (`RenameExpression`).
struct RenameColumnRefs<'a> {
    table_name: &'a [u8],
    old: &'a [u8],
    new: &'a [u8],
}

impl VisitorMut for RenameColumnRefs<'_> {
    fn visit_expression(&mut self, expression: &mut ParsedExpression) {
        if let ParsedExpressionKind::ColumnRef(column) = &mut expression.kind {
            let index = column.column_name_index(self.table_name);
            if let Some(name) = column.column_names.get_mut(index)
                && name.eq_ignore_ascii_case(self.old)
            {
                *name = self.new.into();
            }
        }
        walk_expression(self, expression);
    }
}

/// `DuckTableEntry::RenameColumn`.
fn rename_column(table: &TableEntry, table_name: &[u8], old: &[u8], new: &[u8]) -> Result<AlterAction> {
    let index = column_index(table, table_name, old)?;
    if table
        .columns
        .iter()
        .enumerate()
        .any(|(i, column)| i != index && column.name.eq_ignore_ascii_case(new))
    {
        return Err(Error::catalog(roastedduck_common::byte_format!(
            "Column with name {} already exists!",
            roastedduck_types::identifier::write_quoted_bytes(new, b'"')
        )));
    }
    let old = table.columns[index].name.clone();
    let dependents = generated_dependents(table, table_name, index);
    let mut columns = table.columns.clone();
    columns[index].name = new.into();
    let mut renamer = RenameColumnRefs { table_name, old: &old, new };
    for dependent in dependents {
        if let Some(generated) = &mut columns[dependent].generated {
            renamer.visit_expression(generated);
        }
    }
    let mut constraints = Vec::with_capacity(table.constraints.len());
    for constraint in &table.constraints {
        let mut copy = constraint.clone();
        match &mut copy {
            Constraint::NotNull(_) => {}
            Constraint::Check(check) => renamer.visit_expression(&mut check.expression),
            Constraint::Unique(unique) => {
                for column in &mut unique.columns {
                    if column.as_bytes() == old.as_bytes() {
                        *column = new.into();
                    }
                }
            }
            Constraint::ForeignKey(fk) => {
                if foreign_key_columns(fk)
                    .iter()
                    .any(|name| name.as_bytes() == old.as_bytes())
                {
                    return Err(Error::new_bytes(
                        roastedduck_common::ErrorKind::Catalog,
                        [
                            "Cannot rename column \"".as_bytes(),
                            old.as_bytes(),
                            "\" because this is involved in the foreign key constraint".as_bytes(),
                        ]
                        .concat(),
                    ));
                }
            }
        }
        constraints.push(copy);
    }
    Ok(AlterAction::Definition(definition(columns, constraints)))
}

/// `DuckTableEntry::AddColumn`.
fn add_column(
    scope: &mut BindScope<'_>,
    (catalog, schema): (&[u8], &roastedduck_ast::SchemaKey),
    table: &TableEntry,
    column: &roastedduck_ast::ColumnDefinition,
    if_not_exists: bool,
) -> Result<AlterAction> {
    if table.column(&column.name).is_some() {
        if if_not_exists {
            return Ok(AlterAction::Nothing);
        }
        return Err(Error::new_bytes(
            roastedduck_common::ErrorKind::Catalog,
            [
                "Column with name ".as_bytes(),
                roastedduck_types::identifier::write_quoted_bytes(column.name.as_bytes(), b'"').as_bytes(),
                " already exists!".as_bytes(),
            ]
            .concat(),
        ));
    }
    if column.category == TableColumnType::Generated {
        return Err(Error::parser(
            "Adding generated columns after table creation is not supported yet",
        ));
    }
    let logical_type = bind_logical_type_in_schema(&scope.context, &column.logical_type, catalog, schema)?;
    let default_value = column.expression.as_deref().cloned();
    let default = bind_default_value(scope, default_value.as_ref(), &logical_type)?;
    let mut columns = table.columns.clone();
    columns.push(TableColumn {
        name: column.name.clone(),
        logical_type: logical_type.clone(),
        default_value,
        generated: None,
        comment: column.comment.clone(),
        compression_type: column.compression_type,
    });
    Ok(AlterAction::AddColumn {
        definition: definition(columns, table.constraints.clone()),
        name: column.name.clone(),
        logical_type,
        default,
    })
}

/// `DuckTableEntry::RemoveColumn` with `UpdateConstraintsOnColumnDrop`.
fn remove_column(
    scope: &mut BindScope<'_>,
    table: &TableEntry,
    table_name: &[u8],
    remove: &roastedduck_ast::RemoveColumnInfo,
) -> Result<AlterAction> {
    let Some((removed, _)) = table.column(&remove.removed_column) else {
        if remove.if_column_exists {
            return Ok(AlterAction::Nothing);
        }
        return Err(missing_column_error(table, table_name, &remove.removed_column));
    };
    if table.columns.len() == 1 {
        return Err(Error::catalog(
            "Cannot drop column: table only has one column remaining!",
        ));
    }
    let removed_name = &remove.removed_column;
    let dependents = generated_dependents(table, table_name, removed);
    if !dependents.is_empty() && !remove.cascade {
        return Err(Error::catalog(
            "Cannot drop column: column is a dependency of 1 or more generated column(s)",
        ));
    }
    let mut removed_columns = dependents;
    removed_columns.push(removed);
    if removed_columns.len() >= table.columns.len() {
        return Err(Error::catalog(
            "Cannot drop column: table only has one column remaining!",
        ));
    }
    let adjust = |index: usize| index - removed_columns.iter().filter(|&&r| r < index).count();
    let Some(physical) = table.logical_to_physical(removed) else {
        // A generated column has no storage: only the definition changes.
        let mut constraints = Vec::with_capacity(table.constraints.len());
        for constraint in &table.constraints {
            let mut copy = constraint.clone();
            match &mut copy {
                Constraint::NotNull(not_null) => {
                    not_null.index = LogicalIndex(adjust(not_null.index.0 as usize) as u64);
                }
                Constraint::Unique(unique) if unique.index.0 != u64::MAX => {
                    unique.index = LogicalIndex(adjust(unique.index.0 as usize) as u64);
                }
                _ => {}
            }
            constraints.push(copy);
        }
        let columns = table
            .columns
            .iter()
            .enumerate()
            .filter(|(i, _)| !removed_columns.contains(i))
            .map(|(_, column)| column.clone())
            .collect();
        return Ok(AlterAction::Definition(definition(columns, constraints)));
    };
    let bound = bind_constraints(scope, table_name, table)?;
    let mut constraints = Vec::with_capacity(table.constraints.len());
    for (constraint, bound) in table.constraints.iter().zip(&bound) {
        match (constraint, bound) {
            (Constraint::NotNull(not_null), _) => {
                let index = usize::try_from(not_null.index.0).unwrap_or(usize::MAX);
                if index != removed {
                    constraints.push(Constraint::NotNull(NotNullConstraint {
                        index: LogicalIndex(adjust(index) as u64),
                    }));
                }
            }
            (Constraint::Check(_), BoundConstraint::Check { bound_columns, .. }) => {
                if bound_columns.contains(&physical) {
                    if bound_columns.len() > 1 {
                        return Err(Error::catalog(roastedduck_common::byte_format!(
                            "Cannot drop column \"{removed_name}\" because there is a CHECK constraint that depends on it"
                        )));
                    }
                } else {
                    constraints.push(constraint.clone());
                }
            }
            (Constraint::Unique(unique), _) => {
                let mut copy = unique.clone();
                if unique.index.0 != u64::MAX {
                    let index = usize::try_from(unique.index.0).unwrap_or(usize::MAX);
                    if index == removed {
                        let kind = if unique.is_primary_key {
                            "PRIMARY KEY"
                        } else {
                            "UNIQUE"
                        };
                        return Err(Error::catalog(roastedduck_common::byte_format!(
                            "Cannot drop column \"{removed_name}\" because there is a {kind} constraint that depends on it"
                        )));
                    }
                    copy.index = LogicalIndex(adjust(index) as u64);
                } else if unique
                    .columns
                    .iter()
                    .any(|name| name.eq_ignore_ascii_case(removed_name))
                {
                    let kind = if unique.is_primary_key {
                        "primary key"
                    } else {
                        "unique"
                    };
                    return Err(Error::catalog(roastedduck_common::byte_format!(
                        "Cannot drop column \"{removed_name}\" because it is referenced in {kind} constraint {}",
                        unique_to_string(table, unique)
                    )));
                }
                constraints.push(Constraint::Unique(copy));
            }
            (Constraint::ForeignKey(fk), _) => {
                if foreign_key_columns(fk).iter().any(|name| name == removed_name) {
                    return Err(Error::catalog(roastedduck_common::byte_format!(
                        "Cannot drop column \"{removed_name}\" because there is a FOREIGN KEY constraint that depends on it"
                    )));
                }
                constraints.push(constraint.clone());
            }
            (Constraint::Check(_), _) => return Err(Error::internal("unbound CHECK constraint")),
        }
    }
    let columns = table
        .columns
        .iter()
        .enumerate()
        .filter(|(i, _)| !removed_columns.contains(i))
        .map(|(_, column)| column.clone())
        .collect();
    Ok(AlterAction::RemoveColumn {
        definition: definition(columns, constraints),
        column: physical,
    })
}

/// `DuckTableEntry::ChangeColumnType`.
fn alter_column_type(
    scope: &mut BindScope<'_>,
    (catalog, schema): (&[u8], &roastedduck_ast::SchemaKey),
    table: &TableEntry,
    table_name: &[u8],
    column_name: &[u8],
    target_type: &LogicalType,
    expression: Option<&ParsedExpression>,
) -> Result<AlterAction> {
    let mut target = if target_type.id() == LogicalTypeId::Unknown {
        None
    } else {
        Some(bind_logical_type_in_schema(
            &scope.context,
            target_type,
            catalog,
            schema,
        )?)
    };
    let index = column_index(table, table_name, column_name)?;
    // `BindAlterTypes`: without USING, the column is cast to the target type, bound in the
    // table's schema.
    let mut expression = match (expression, &target) {
        (Some(expression), _) => expression.clone(),
        (None, Some(target)) => ParsedExpression::cast(
            ParsedExpression::column_ref(vec![table.columns[index].name.clone()]),
            target,
        ),
        (None, None) => ParsedExpression::column_ref(vec![table.columns[index].name.clone()]),
    };
    let columns = check_columns(table);
    let mut binder = scope.binder.child()?;
    let mut alter_binder = AlterBinder::new(&mut binder, table_name, &columns, target.clone());
    let bound = alter_binder.bind(&mut expression, true)?;
    let bound_columns = alter_binder.bound_columns.clone();
    if table.columns[index].generated.is_some() {
        return Err(Error::not_implemented(
            "Changing types of generated columns is not supported yet",
        ));
    }
    if let Some(&dependent) = generated_dependents(table, table_name, index).first() {
        return Err(Error::new_bytes(
            roastedduck_common::ErrorKind::Binder,
            [
                "This column is referenced by the generated column \"".as_bytes(),
                table.columns[dependent].name.as_bytes(),
                "\", so its type can not be changed".as_bytes(),
            ]
            .concat(),
        ));
    }
    let target = match target.take() {
        Some(target) => target,
        None => bound.return_type.clone(),
    };
    let physical = table
        .logical_to_physical(index)
        .ok_or_else(|| Error::not_implemented("Changing types of generated columns is not supported yet"))?;
    let bound_constraints = bind_constraints(scope, table_name, table)?;
    for (constraint, bound_constraint) in table.constraints.iter().zip(&bound_constraints) {
        match (constraint, bound_constraint) {
            (_, BoundConstraint::Check { bound_columns, .. }) if bound_columns.contains(&physical) => {
                return Err(Error::binder(
                    "Cannot change the type of a column that has a CHECK constraint specified",
                ));
            }
            (_, BoundConstraint::Unique { keys, .. }) if keys.contains(&physical) => {
                return Err(Error::binder(
                    "Cannot change the type of a column that has a UNIQUE or PRIMARY KEY constraint specified",
                ));
            }
            (Constraint::ForeignKey(fk), _) => {
                let keys: Vec<u64> = match fk.fk_type {
                    ForeignKeyType::FkTypeForeignKeyTable => fk.fk_keys.iter().map(|k| k.0).collect(),
                    ForeignKeyType::FkTypePrimaryKeyTable => fk.pk_keys.iter().map(|k| k.0).collect(),
                    ForeignKeyType::FkTypeSelfReferenceTable => {
                        fk.pk_keys.iter().chain(&fk.fk_keys).map(|k| k.0).collect()
                    }
                };
                if keys.contains(&(physical as u64)) {
                    return Err(Error::binder(
                        "Cannot change the type of a column that has a FOREIGN KEY constraint specified",
                    ));
                }
            }
            _ => {}
        }
    }
    let mut new_columns = table.columns.clone();
    new_columns[index].logical_type = target.clone();
    Ok(AlterAction::AlterType {
        definition: definition(new_columns, table.constraints.clone()),
        column: physical,
        target,
        expression: bound,
        bound_columns,
    })
}

/// `UniqueConstraint::ToString`.
fn unique_to_string(table: &TableEntry, unique: &UniqueConstraint) -> ByteString {
    let mut names = unique.columns.clone();
    if names.is_empty()
        && let Some(column) = usize::try_from(unique.index.0)
            .ok()
            .and_then(|i| table.columns.get(i))
    {
        names.push(column.name.clone());
    }
    let names: Vec<ByteString> = names
        .iter()
        .map(|name| roastedduck_ast::keyword::write_optionally_quoted_bytes(name))
        .collect();
    let base = if unique.is_primary_key {
        "PRIMARY KEY("
    } else {
        "UNIQUE("
    };
    roastedduck_common::byte_format!("{base}{})", ByteString::join(&names, ", "))
}

/// `AlterInfo::IsAddUniqueConstraint`.
fn is_add_unique_constraint(alter: &AlterTableInfo) -> bool {
    matches!(alter, AlterTableInfo::AddConstraint(add)
        if matches!(&*add.constraint, Constraint::Unique(_)))
}

/// `ALTER TABLE ... ADD PRIMARY KEY or ADD UNIQUE` (`Binder::BindAlterAddIndex` with
/// `DuckTableEntry::AddConstraint`).
fn add_constraint(table: &TableEntry, table_name: &[u8], constraint: &Constraint) -> Result<AlterAction> {
    let Constraint::Unique(unique) = constraint else {
        return Err(Error::not_implemented(format!(
            "No support for adding {} constraints with ALTER TABLE",
            constraint.constraint_type().name()
        )));
    };
    let keys = unique_keys(table_name, table, unique)?;
    let mut names = unique.columns.clone();
    if names.is_empty() {
        names = keys
            .iter()
            .filter_map(|&physical| table.physical_to_logical(physical))
            .map(|logical| table.columns[logical].name.clone())
            .collect();
    }
    let kind = if unique.is_primary_key {
        "PRIMARY"
    } else {
        "UNIQUE"
    };
    let index_name =
        roastedduck_common::byte_format!("{kind}_{table_name}_{}", ByteString::join(&names, "_"));
    // Compare the ordered keys, not the index name. A primary key and a
    // UNIQUE constraint may cover the same columns.
    let mut existing = None;
    for constraint in &table.constraints {
        if let Constraint::Unique(other) = constraint
            && other.is_primary_key == unique.is_primary_key
            && (unique.is_primary_key || unique_keys(table_name, table, other)? == keys)
        {
            existing = Some(unique_to_string(table, other));
            break;
        }
    }
    let mut constraints = table.constraints.clone();
    constraints.push(constraint.clone());
    if unique.is_primary_key {
        for &key in &keys {
            let Some(logical) = table.physical_to_logical(key) else {
                continue;
            };
            if !table.not_null_columns.contains(&logical) {
                constraints.push(Constraint::NotNull(NotNullConstraint {
                    index: LogicalIndex(logical as u64),
                }));
            }
        }
    }
    Ok(AlterAction::AddUniqueConstraint {
        is_primary: unique.is_primary_key,
        definition: definition(table.columns.clone(), constraints),
        keys,
        index_name,
        existing,
    })
}

/// The column an `ALTER COLUMN` names: DuckDB 2.0 keeps the whole (nested) path, and
/// rejects a nested field (`DuckTableEntry::SetDefault` and friends).
fn single_column<'a>(path: &'a [roastedduck_common::ByteString], nested: &'static str) -> Result<&'a [u8]> {
    match path {
        [column] => Ok(column.as_bytes()),
        [] => Err(Error::internal("ALTER COLUMN without a column")),
        _ => Err(Error::not_implemented(nested)),
    }
}
