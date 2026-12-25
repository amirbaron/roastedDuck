//! The transform functions of DuckDB's `transform_alter.cpp`: `ALTER TABLE / VIEW /
//! SEQUENCE / DATABASE / SCHEMA`.
//!
//! DuckDB's `AlterTableInfo` subclasses are [`AlterInfo`]s here; the table-level
//! options build them with an empty `AlterEntryData` that `TransformAlterTableStmt`
//! fills in.

use crate::hash_order::CiHashMap;
use roastedduck_common::LogicalIndex;

use super::common::{simple_type_expression, type_expression_of, unbound_type};
use super::create_table::{INVALID_INDEX, base_table_ref, column_definition, on_entry_not_found};

/// `ApplyColumnCollation`: the type with a collation; only the builtin VARCHAR type (or one
/// of its aliases, `DefaultTypeGenerator::GetDefaultType`) takes one.
pub(super) fn apply_column_collation(ty: Option<&LogicalType>, collation: ParsedExpression) -> Result<LogicalType> {
    let Some(ty) = ty else {
        return Err(Error::parser("Specify the VARCHAR type to set a collation"));
    };
    if ty.id() != LogicalTypeId::Unbound {
        return Err(Error::internal("Expected only unbound types here"));
    }
    let expr = type_expression_of(ty)?;
    let ParsedExpressionKind::Type(type_expr) = &expr.kind else {
        return Err(Error::internal("Expected a type expression"));
    };
    if roastedduck_types::builtin_type_id(type_expr.type_name().clone().as_bytes())
        != Some(LogicalTypeId::Varchar)
    {
        return Err(Error::parser("Only VARCHAR columns can have collations!"));
    }
    unbound_type(simple_type_expression("VARCHAR", vec![collation]))
}
use super::prelude::*;

/// `DEFAULT_SCHEMA`.
const DEFAULT_SCHEMA: &str = "main";

/// DuckDB's `AlterEntryData`: the entry an `ALTER` applies to.
#[derive(Clone, Debug)]
struct AlterEntryData {
    catalog: ByteString,
    schema: SchemaKey,
    name: ByteString,
    if_not_found: OnEntryNotFound,
}

impl AlterEntryData {
    /// `AlterInfo::GetAlterEntryData`.
    fn of(info: &AlterInfo) -> Self {
        Self {
            catalog: info.catalog.clone(),
            schema: info.schema.clone(),
            name: info.name.clone(),
            if_not_found: info.if_not_found,
        }
    }

    /// An `AlterInfo` of `kind` on this entry.
    fn alter_info(&self, kind: AlterInfoKind) -> AlterInfo {
        AlterInfo {
            catalog: self.catalog.clone(),
            schema: self.schema.clone(),
            name: self.name.clone(),
            if_not_found: self.if_not_found,
            allow_internal: false,
            kind,
        }
    }
}

/// An `AlterInfo` of `kind` with DuckDB's `AlterEntryData()`: no entry yet (its
/// uninitialized `if_not_found` is always overwritten by the callers).
fn unnamed_alter_info(kind: AlterInfoKind) -> AlterInfo {
    AlterInfo {
        catalog: String::new().into(),
        schema: SchemaKey::default(),
        name: String::new().into(),
        if_not_found: OnEntryNotFound::ThrowException,
        allow_internal: false,
        kind,
    }
}

/// An `AlterTableInfo` with DuckDB's `AlterEntryData()`.
fn alter_table_info(info: AlterTableInfo) -> AlterInfo {
    unnamed_alter_info(AlterInfoKind::AlterTable(info))
}

/// An `AlterStatement`.
fn alter_statement(info: AlterInfo) -> SqlStatement {
    SqlStatement::new(SqlStatementKind::Alter(Box::new(info)))
}

/// `PEGTransformerFactory::AddToMultiStatement`.
fn add_to_multi_statement(multi_statement: &mut Vec<SqlStatement>, alter_info: AlterInfo) {
    multi_statement.push(alter_statement(alter_info));
}

/// `PEGTransformerFactory::AddUpdateToMultiStatement`: `UPDATE table SET column =
/// expression`.
fn add_update_to_multi_statement(
    multi_statement: &mut Vec<SqlStatement>,
    column_name: &[u8],
    table_data: &AlterEntryData,
    original_expression: &ParsedExpression,
) {
    let table_ref = crate::build::table_ref(TableRefKind::BaseTable(Box::new(BaseTableRef::new(
        table_data.catalog.clone(),
        &table_data.schema,
        table_data.name.clone(),
    ))));
    let update_statement = UpdateStatement {
        table: Box::new(table_ref),
        from_table: None,
        set_info: Box::new(UpdateSetInfo {
            condition: None,
            columns: vec![column_name.to_owned().into()],
            expressions: vec![original_expression.clone()],
        }),
        returning_list: Vec::new(),
        cte_map: CommonTableExpressionMap::default(),
        prioritize_table_when_binding: true,
    };
    multi_statement.push(SqlStatement::new(SqlStatementKind::Update(Box::new(
        update_statement,
    ))));
}

/// `IsSimpleDefaultValue`: a constant, possibly under a cast that is not a `TRY_CAST`.
fn is_simple_default_value(value: &ParsedExpression) -> bool {
    let constant = match &value.kind {
        ParsedExpressionKind::Cast(cast) if cast.try_cast => return false,
        ParsedExpressionKind::Cast(cast) => cast.child.as_ref(),
        _ => value,
    };
    constant.expression_class() == ExpressionClass::Constant
}

/// `PEGTransformerFactory::TransformAndMaterializeAlter`: `ADD COLUMN c DEFAULT
/// <non-constant>` becomes `ALTER TABLE t ADD COLUMN c DEFAULT NULL; UPDATE t SET c =
/// <expr>; ALTER TABLE t ALTER c SET DEFAULT <expr>`, so that the values are
/// materialized once and WAL replays see the same values.
fn transform_and_materialize_alter(
    data: &AlterEntryData,
    info_with_null_placeholder: AlterInfo,
    column_name: &[u8],
    expression: ParsedExpression,
) -> Vec<SqlStatement> {
    let mut multi_statement = Vec::new();
    // 1. `ALTER TABLE t ADD COLUMN col <type> DEFAULT NULL;`
    add_to_multi_statement(&mut multi_statement, info_with_null_placeholder);
    // 2. `UPDATE t SET col = <expression>;`
    add_update_to_multi_statement(&mut multi_statement, column_name, data, &expression);
    // 3. `ALTER TABLE t ALTER col SET DEFAULT <expression>;`
    add_to_multi_statement(
        &mut multi_statement,
        data.alter_info(AlterInfoKind::AlterTable(AlterTableInfo::SetDefault(
            SetDefaultInfo {
                column_path: vec![column_name.to_owned().into()],
                expression: Some(Box::new(expression)),
            },
        ))),
    );
    multi_statement
}

impl PegTransformer {
    /// Expand ADD COLUMN in one transaction. Materialize the default before
    /// validating the rows, and apply NOT NULL before building a unique index.
    pub(super) fn transform_alter_statement(&mut self, parse_result: &ParseResult) -> Result<SqlStatement> {
        let mut info: AlterInfo = self.transform_child(parse_result.list()?, 1)?;
        let AlterInfoKind::AlterTable(AlterTableInfo::AddColumn(add)) = &mut info.kind else {
            return Ok(alter_statement(info));
        };
        let not_null = std::mem::take(&mut add.add_not_null);
        let unique = std::mem::take(&mut add.add_unique);
        if add.if_column_not_exists {
            if not_null {
                return Err(Error::not_implemented(
                    "Adding a NOT NULL column with IF NOT EXISTS is not supported",
                ));
            }
            if unique {
                return Err(Error::not_implemented(
                    "Adding a UNIQUE column with IF NOT EXISTS is not supported",
                ));
            }
            return Ok(alter_statement(info));
        }
        let column = &mut add.new_column;
        let materialize = column.category != TableColumnType::Generated
            && column
                .expression
                .as_deref()
                .is_some_and(|expr| !is_simple_default_value(expr));
        if !materialize && !not_null && !unique {
            return Ok(alter_statement(info));
        }
        let name = column.name.clone();
        let default = if materialize {
            column
                .expression
                .replace(Box::new(ParsedExpression::constant(Value::default())))
        } else {
            None
        };
        let data = AlterEntryData::of(&info);
        let mut statements = if let Some(expression) = default {
            transform_and_materialize_alter(&data, info, &name, *expression)
        } else {
            vec![alter_statement(info)]
        };
        if not_null {
            let alter = AlterTableInfo::SetNotNull(SetNotNullInfo { column_path: vec![name.clone()] });
            add_to_multi_statement(&mut statements, data.alter_info(AlterInfoKind::AlterTable(alter)));
        }
        if unique {
            let alter = AlterTableInfo::AddConstraint(AddConstraintInfo {
                constraint: Box::new(Constraint::Unique(UniqueConstraint {
                    is_primary_key: false,
                    index: LogicalIndex(INVALID_INDEX),
                    columns: vec![name],
                })),
            });
            add_to_multi_statement(&mut statements, data.alter_info(AlterInfoKind::AlterTable(alter)));
        }
        Ok(SqlStatement::new(SqlStatementKind::Multi(statements)))
    }

    /// `TransformAlterOptions`: what is altered.
    pub(super) fn transform_alter_options(&mut self, parse_result: &ParseResult) -> Result<AlterInfo> {
        self.transform(parse_result.list()?.choice(0)?)
    }

    /// `TransformAlterTableStmt`: `TABLE [IF EXISTS] table option`; one option only.
    pub(super) fn transform_alter_table_stmt(&mut self, parse_result: &ParseResult) -> Result<AlterInfo> {
        let list = parse_result.list()?;
        let if_exists = list.has(1)?;
        let table = base_table_ref(self.transform_child(list, 2)?)?;
        let alter_option_list = list.child(3)?.list_elements()?;
        if alter_option_list.len() > 1 {
            return Err(Error::parser("Only one ALTER command per statement is supported"));
        }
        let alter_option = alter_option_list
            .first()
            .ok_or_else(|| Error::internal("ALTER TABLE without an option"))?;
        let mut result: AlterInfo = self.transform(alter_option)?;
        result.if_not_found = on_entry_not_found(if_exists);
        result.catalog = table.catalog_name().clone();
        result.schema = table.schema_name().clone();
        result.name = table.table_name().clone();
        Ok(result)
    }

    /// `TransformAlterDatabaseStmt`: `DATABASE [IF EXISTS] name SET ALIAS TO new_name`.
    pub(super) fn transform_alter_database_stmt(&mut self, parse_result: &ParseResult) -> Result<AlterInfo> {
        let list = parse_result.list()?;
        let if_exists = list.has(1)?;
        let not_found = on_entry_not_found(if_exists);
        let catalog_name = list.identifier(2)?.to_owned();
        let new_name = list.identifier(6)?.to_owned();
        let data = AlterEntryData {
            catalog: catalog_name.into(),
            schema: SchemaKey::default(),
            name: String::new().into(),
            if_not_found: not_found,
        };
        Ok(
            data.alter_info(AlterInfoKind::AlterDatabase(AlterDatabaseInfo::RenameDatabase(
                RenameDatabaseInfo {
                    new_name: new_name.into(),
                },
            ))),
        )
    }

    /// `TransformAlterViewStmt`: `VIEW [IF EXISTS] view RENAME TO name`.
    pub(super) fn transform_alter_view_stmt(&mut self, parse_result: &ParseResult) -> Result<AlterInfo> {
        let list = parse_result.list()?;
        let if_exists = list.has(1)?;
        let base_table = base_table_ref(self.transform_child(list, 2)?)?;
        let alter_table_info: AlterInfo = self.transform_child(list, 3)?;
        let AlterInfoKind::AlterTable(AlterTableInfo::RenameTable(rename_table)) = alter_table_info.kind
        else {
            return Err(Error::internal("Expected a RENAME TO in ALTER VIEW"));
        };
        let data = AlterEntryData {
            catalog: base_table.catalog_name().clone(),
            schema: base_table.schema_name(),
            name: base_table.table_name().clone(),
            if_not_found: on_entry_not_found(if_exists),
        };
        Ok(
            data.alter_info(AlterInfoKind::AlterView(AlterViewInfo::RenameView(
                RenameViewInfo {
                    new_view_name: rename_table.new_table_name,
                },
            ))),
        )
    }

    /// `TransformAlterSchemaStmt`: `SCHEMA [IF EXISTS] name SET (...) | RESET (...)`, the
    /// schema options (bound in a later milestone); renaming is not supported in 2.0.1
    /// either. The schema is in the `Schema()` slot, as for `CreateSchemaInfo`.
    pub(super) fn transform_alter_schema_stmt(&mut self, parse_result: &ParseResult) -> Result<AlterInfo> {
        // 'SCHEMA' IfExists? QualifiedName AlterSchemaOptions
        let list = parse_result.list()?;
        let if_exists = list.has(1)?;
        let qualified_name: QualifiedName = self.transform_child(list, 2)?;
        let options: AlterInfo = self.transform_child(list, 3)?;
        let kind = match options.kind {
            AlterInfoKind::AlterTable(AlterTableInfo::SetTableOptions(set)) => {
                let mut options = CaseInsensitiveMap::default();
                for (name, value) in set.table_options.iter() {
                    options.insert(
                        String::from_utf8_lossy(name.as_bytes()).into_owned(),
                        value.clone(),
                    );
                }
                AlterSchemaInfo::SetSchemaOptions(SetSchemaOptionsInfo { options })
            }
            AlterInfoKind::AlterTable(AlterTableInfo::ResetTableOptions(reset)) => {
                AlterSchemaInfo::ResetSchemaOptions(ResetSchemaOptionsInfo {
                    options: reset.table_options,
                })
            }
            _ => return Err(Error::not_implemented("Altering schemas is not yet supported")),
        };
        // The schema's whole path, resolved by the binder as `CREATE SCHEMA` resolves it
        // (`ResolveCatalog`): its first part may be a catalog.
        let path: Vec<ByteString> = std::iter::once(qualified_name.catalog)
            .chain(qualified_name.schema.path())
            .chain(std::iter::once(qualified_name.name))
            .filter(|part| !part.is_empty())
            .collect();
        Ok(AlterInfo {
            catalog: ByteString::new(),
            schema: SchemaKey::from_path(&path),
            name: ByteString::new(),
            if_not_found: on_entry_not_found(if_exists),
            allow_internal: false,
            kind: AlterInfoKind::AlterSchema(kind),
        })
    }

    /// `TransformAlterSequenceStmt`: `SEQUENCE [IF EXISTS] name options`.
    pub(super) fn transform_alter_sequence_stmt(&mut self, parse_result: &ParseResult) -> Result<AlterInfo> {
        let list = parse_result.list()?;
        let if_exists = list.has(1)?;
        let sequence_name: QualifiedName = self.transform_child(list, 2)?;
        let mut alter_info: AlterInfo = self.transform_child(list, 3)?;
        if sequence_name.schema.is_empty() {
            alter_info.schema = SchemaKey::new(sequence_name.catalog);
        } else {
            alter_info.catalog = sequence_name.catalog;
            alter_info.schema = sequence_name.schema;
        }
        alter_info.name = sequence_name.name;
        alter_info.if_not_found = on_entry_not_found(if_exists);
        Ok(alter_info)
    }

    /// `TransformQualifiedSequenceName`: `[catalog.][schema.]name`.
    pub(super) fn transform_qualified_sequence_name(
        &mut self,
        parse_result: &ParseResult,
    ) -> Result<QualifiedName> {
        // The grammar fills the catalog qualifier first, so "a.b" arrives as catalog "a":
        // the qualifiers are a schema path (the binder promotes a lone qualifier naming an
        // attached database to the catalog).
        let list = parse_result.list()?;
        let mut path: Vec<String> = Vec::new();
        if let Some(catalog) = list.optional(0)? {
            path.push(self.transform(catalog)?);
        }
        if let Some(schemas) = list.optional(1)? {
            for schema in schemas.repeat()? {
                path.push(self.transform(schema)?);
            }
        }
        path.push(list.identifier(2)?.to_owned());
        QualifiedName::from_path(path)
    }

    /// `TransformAlterSequenceOptions`: `RENAME TO name` or sequence options.
    pub(super) fn transform_alter_sequence_options(
        &mut self,
        parse_result: &ParseResult,
    ) -> Result<AlterInfo> {
        self.transform(parse_result.list()?.choice(0)?)
    }

    /// `TransformRenameAlterSequenceOptions`: `RENAME TO name`.
    pub(super) fn transform_rename_alter_sequence_options(
        &mut self,
        _parse_result: &ParseResult,
    ) -> Result<AlterInfo> {
        Err(Error::not_implemented("Renaming sequences is not yet supported"))
    }

    /// `TransformSetSequenceOption`: only `OWNED BY` is supported.
    pub(super) fn transform_set_sequence_option(&mut self, parse_result: &ParseResult) -> Result<AlterInfo> {
        let mut owned_info = None;
        for seq_option_pr in parse_result.list()?.repeat(0)? {
            let (name, option): (String, SequenceOption) = self.transform(seq_option_pr)?;
            if name == "owned" {
                if owned_info.is_some() {
                    return Err(Error::parser("Owned by value should be passed at most once"));
                }
                let SequenceOption::Qualified(_, owned_by) = option else {
                    return Err(Error::internal("Expected a qualified name for OWNED BY"));
                };
                let schema = if owned_by.schema.is_empty() {
                    SchemaKey::new(DEFAULT_SCHEMA)
                } else {
                    owned_by.schema
                };
                owned_info = Some(unnamed_alter_info(AlterInfoKind::ChangeOwnership(
                    ChangeOwnershipInfo {
                        entry_catalog_type: CatalogType::SequenceEntry,
                        owner_schema: schema,
                        owner_name: owned_by.name,
                    },
                )));
            }
        }
        owned_info.ok_or_else(|| Error::not_implemented("ALTER SEQUENCE option not yet supported"))
    }

    /// `TransformAlterTableOptions`.
    pub(super) fn transform_alter_table_options(&mut self, parse_result: &ParseResult) -> Result<AlterInfo> {
        self.transform(parse_result.list()?.choice(0)?)
    }

    /// `TransformAddColumn`: `ADD [COLUMN] [IF NOT EXISTS] column`; a dotted name adds a
    /// struct field.
    pub(super) fn transform_add_column(&mut self, parse_result: &ParseResult) -> Result<AlterInfo> {
        let list = parse_result.list()?;
        let new_column: AddColumnEntry = self.transform_child(list, 3)?;
        let if_not_exists = list.has(2)?;
        let Some((name, parent_path)) = new_column.column_path.split_last() else {
            return Err(Error::internal("ADD COLUMN without a column name"));
        };
        let mut column = column_definition(name.clone(), new_column.ty);
        if let Some(default_value) = new_column.default_value {
            column.expression = Some(Box::new(default_value));
        }
        column.compression_type = new_column.compression_type;
        if !parent_path.is_empty() && new_column.add_not_null {
            return Err(Error::not_implemented(
                "Adding NOT NULL constraints to nested fields is not supported",
            ));
        }
        if !parent_path.is_empty() && new_column.add_unique {
            return Err(Error::not_implemented(
                "Adding UNIQUE constraints to nested fields is not supported",
            ));
        }
        if !parent_path.is_empty() && new_column.compression_type != CompressionType::CompressionAuto {
            return Err(Error::not_implemented("Adding compression to nested fields is not supported"));
        }
        if parent_path.is_empty() {
            return Ok(alter_table_info(AlterTableInfo::AddColumn(Box::new(
                AddColumnInfo {
                    new_column: column,
                    if_column_not_exists: if_not_exists,
                    add_not_null: new_column.add_not_null,
                    add_unique: new_column.add_unique,
                },
            ))));
        }
        Ok(alter_table_info(AlterTableInfo::AddField(Box::new(
            AddFieldInfo {
                new_field: column,
                if_field_not_exists: if_not_exists,
                column_path: parent_path.to_vec(),
            },
        ))))
    }

    /// Keep NOT NULL and UNIQUE for the top-level ALTER rewrite.
    pub(super) fn transform_add_column_entry(
        &mut self,
        parse_result: &ParseResult,
    ) -> Result<AddColumnEntry> {
        let list = parse_result.list()?;
        let mut new_column = AddColumnEntry {
            add_not_null: false,
            add_unique: false,
            ty: LogicalType::INVALID,
            column_path: self.transform_child(list, 0)?,
            default_value: None,
            compression_type: CompressionType::CompressionAuto,
        };
        let ty: Option<LogicalType> = self.transform_optional(list, 1)?;
        let has_generated = list.has(2)?;
        if ty.is_none() && !has_generated {
            return Err(Error::parser("Column definition requires a type or generated expression"));
        }
        if has_generated {
            return Err(Error::parser(
                "Adding generated columns after table creation is not supported yet",
            ));
        }
        if let Some(ty) = &ty {
            new_column.ty = ty.clone();
        }
        let Some(constraints_repeat) = list.optional(3)? else {
            return Ok(new_column);
        };
        for constraint_entry in constraints_repeat.repeat()? {
            // ColumnConstraint <- NameableColumnConstraint / ColumnCollation
            let alternative = constraint_entry.list()?.choice(0)?;
            let constraint = if alternative.name == "NameableColumnConstraint" {
                alternative.list()?.child(1)?.list()?.choice(0)?
            } else {
                alternative
            };
            match constraint.name {
                "DefaultValue" => {
                    if new_column.default_value.is_some() {
                        return Err(Error::parser("Cannot define a default value twice"));
                    }
                    new_column.default_value = Some(self.transform(constraint)?);
                }
                "NotNullConstraint" => {
                    let (_, constraint_type): (bool, ConstraintType) = self.transform(constraint)?;
                    new_column.add_not_null |= constraint_type == ConstraintType::NotNull;
                }
                "UniqueConstraint" => new_column.add_unique = true,
                "PrimaryKeyConstraint" => {
                    return Err(Error::parser(
                        "Adding columns with PRIMARY KEY constraints is not supported yet",
                    ));
                }
                "CheckConstraint" => {
                    return Err(Error::parser("Adding columns with CHECK constraints is not supported yet"));
                }
                "ForeignKeyConstraint" => {
                    return Err(Error::parser(
                        "Adding columns with FOREIGN KEY constraints is not supported yet",
                    ));
                }
                "ColumnCompression" => {
                    new_column.compression_type = self.transform(constraint)?;
                    if new_column.compression_type == CompressionType::CompressionAuto {
                        return Err(Error::parser("Unrecognized option for column compression"));
                    }
                }
                "ColumnCollation" => {
                    let collation: ParsedExpression = self.transform(constraint)?;
                    new_column.ty = apply_column_collation(ty.as_ref(), collation)?;
                }
                _ => {}
            }
        }
        Ok(new_column)
    }

    /// `TransformDropColumn`: `DROP [COLUMN] [IF EXISTS] column [CASCADE | RESTRICT]`.
    pub(super) fn transform_drop_column(&mut self, parse_result: &ParseResult) -> Result<AlterInfo> {
        let list = parse_result.list()?;
        let cascade = self.transform_optional(list, 4)?.unwrap_or(false);
        let if_exists = list.has(2)?;
        let nested_column: ColumnRefExpression = self.transform_child(list, 3)?;
        if let [column_name] = nested_column.column_names.as_slice() {
            return Ok(alter_table_info(AlterTableInfo::RemoveColumn(RemoveColumnInfo {
                removed_column: column_name.clone(),
                if_column_exists: if_exists,
                cascade,
            })));
        }
        Ok(alter_table_info(AlterTableInfo::RemoveField(RemoveFieldInfo {
            column_path: nested_column.column_names,
            if_column_exists: if_exists,
            cascade,
        })))
    }

    /// `TransformAlterColumn`: `ALTER [COLUMN] column entry`; the column is the first
    /// part of the name.
    pub(super) fn transform_alter_column(&mut self, parse_result: &ParseResult) -> Result<AlterInfo> {
        let list = parse_result.list()?;
        let nested_column_name: ColumnRefExpression = self.transform_child(list, 2)?;
        let mut alter_column_entry: AlterInfo = self.transform_child(list, 3)?;
        // the whole (possibly nested) column path
        let column_path = nested_column_name.column_names.clone();
        if column_path.is_empty() {
            return Err(Error::internal("ALTER COLUMN without a column name"));
        }
        match &mut alter_column_entry.kind {
            AlterInfoKind::AlterTable(AlterTableInfo::SetDefault(set_default)) => {
                set_default.column_path = column_path;
            }
            AlterInfoKind::AlterTable(AlterTableInfo::DropNotNull(drop_not_null)) => {
                drop_not_null.column_path = column_path;
            }
            AlterInfoKind::AlterTable(AlterTableInfo::SetNotNull(set_not_null)) => {
                set_not_null.column_path = column_path;
            }
            // Without USING, the binder casts the column to the target type it binds in the
            // table's schema (`BindAlterTypes`).
            AlterInfoKind::AlterTable(AlterTableInfo::AlterColumnType(change_column_type)) => {
                change_column_type.column_path = column_path;
            }
            _ => {
                return Err(Error::not_implemented(
                    "Unrecognized type for alter column encountered",
                ));
            }
        }
        Ok(alter_column_entry)
    }

    /// `TransformAlterColumnEntry`.
    pub(super) fn transform_alter_column_entry(&mut self, parse_result: &ParseResult) -> Result<AlterInfo> {
        self.transform(parse_result.list()?.choice(0)?)
    }

    /// `TransformDropDefault`: `DROP DEFAULT`.
    pub(super) fn transform_drop_default(&mut self, _parse_result: &ParseResult) -> Result<AlterInfo> {
        Ok(alter_table_info(AlterTableInfo::SetDefault(SetDefaultInfo {
            column_path: Vec::new(),
            expression: None,
        })))
    }

    /// `TransformChangeNullability`: `DROP | SET NOT NULL`.
    pub(super) fn transform_change_nullability(&mut self, parse_result: &ParseResult) -> Result<AlterInfo> {
        let drop_or_set: String = self.transform_child(parse_result.list()?, 0)?;
        if drop_or_set.eq_ignore_ascii_case("drop") {
            return Ok(alter_table_info(AlterTableInfo::DropNotNull(DropNotNullInfo {
                column_path: Vec::new(),
            })));
        }
        Ok(alter_table_info(AlterTableInfo::SetNotNull(SetNotNullInfo {
            column_path: Vec::new(),
        })))
    }

    /// `TransformAlterType`: `[SET DATA] TYPE [type] [COLLATE c] [USING expr]`.
    pub(super) fn transform_alter_type(&mut self, parse_result: &ParseResult) -> Result<AlterInfo> {
        let list = parse_result.list()?;
        let ty: Option<LogicalType> = self.transform_optional(list, 2)?;
        let collation: Option<ParsedExpression> = self.transform_optional(list, 3)?;
        let expr: Option<ParsedExpression> = self.transform_optional(list, 4)?;
        if ty.is_none() && expr.is_none() {
            return Err(Error::parser(
                "Omitting the type is only possible in combination with USING",
            ));
        }
        let mut target_type = ty.clone().unwrap_or(LogicalType::UNKNOWN);
        if let Some(collation) = collation {
            target_type = apply_column_collation(ty.as_ref(), collation)?;
        }
        Ok(alter_table_info(AlterTableInfo::AlterColumnType(
            ChangeColumnTypeInfo {
                column_path: Vec::new(),
                target_type,
                expression: expr.map(Box::new),
            },
        )))
    }

    /// `TransformUsingExpression`: `USING expr`.
    pub(super) fn transform_using_expression(
        &mut self,
        parse_result: &ParseResult,
    ) -> Result<ParsedExpression> {
        self.transform_child(parse_result.list()?, 1)
    }

    /// `TransformDropOrSet`: the keyword.
    pub(super) fn transform_drop_or_set(&mut self, parse_result: &ParseResult) -> Result<String> {
        Ok(parse_result.list()?.choice(0)?.keyword_text()?.to_owned())
    }

    /// `TransformAddOrDropDefault`.
    pub(super) fn transform_add_or_drop_default(&mut self, parse_result: &ParseResult) -> Result<AlterInfo> {
        self.transform(parse_result.list()?.choice(0)?)
    }

    /// `TransformAddDefault`: `SET DEFAULT expr`.
    pub(super) fn transform_add_default(&mut self, parse_result: &ParseResult) -> Result<AlterInfo> {
        let expr: ParsedExpression = self.transform_child(parse_result.list()?, 2)?;
        Ok(alter_table_info(AlterTableInfo::SetDefault(SetDefaultInfo {
            column_path: Vec::new(),
            expression: Some(Box::new(expr)),
        })))
    }

    /// `TransformRenameColumn`: `RENAME [COLUMN] column TO name`; a dotted name renames
    /// a struct field.
    pub(super) fn transform_rename_column(&mut self, parse_result: &ParseResult) -> Result<AlterInfo> {
        let list = parse_result.list()?;
        let nested_column: ColumnRefExpression = self.transform_child(list, 2)?;
        let new_column_name: String = self.transform_child(list, 4)?;
        if let [old_name] = nested_column.column_names.as_slice() {
            return Ok(alter_table_info(AlterTableInfo::RenameColumn(RenameColumnInfo {
                old_name: old_name.clone(),
                new_name: new_column_name.into(),
            })));
        }
        Ok(alter_table_info(AlterTableInfo::RenameField(RenameFieldInfo {
            column_path: nested_column.column_names,
            new_name: new_column_name.into(),
        })))
    }

    /// `TransformRenameAlter`: `RENAME TO name`.
    pub(super) fn transform_rename_alter(&mut self, parse_result: &ParseResult) -> Result<AlterInfo> {
        let new_table_name: String = self.transform_child(parse_result.list()?, 2)?;
        Ok(alter_table_info(AlterTableInfo::RenameTable(RenameTableInfo {
            new_table_name: new_table_name.into(),
        })))
    }

    /// `TransformSetPartitionedBy`: `SET PARTITIONED BY (expr, ...)`.
    pub(super) fn transform_set_partitioned_by(&mut self, parse_result: &ParseResult) -> Result<AlterInfo> {
        let partition_keys = parse_result
            .list()?
            .child(3)?
            .parens_content()?
            .list_elements()?
            .into_iter()
            .map(|expr| self.transform(expr))
            .collect::<Result<Vec<ParsedExpression>>>()?;
        Ok(alter_table_info(AlterTableInfo::SetPartitionedBy(
            SetPartitionedByInfo { partition_keys },
        )))
    }

    /// `TransformResetPartitionedBy`: `RESET PARTITIONED BY`.
    pub(super) fn transform_reset_partitioned_by(
        &mut self,
        _parse_result: &ParseResult,
    ) -> Result<AlterInfo> {
        Ok(alter_table_info(AlterTableInfo::SetPartitionedBy(
            SetPartitionedByInfo {
                partition_keys: Vec::new(),
            },
        )))
    }

    /// `TransformAddConstraint`: `ADD constraint`.
    pub(super) fn transform_add_constraint(&mut self, parse_result: &ParseResult) -> Result<AlterInfo> {
        let constraint: Constraint = self.transform_child(parse_result.list()?, 1)?;
        Ok(alter_table_info(AlterTableInfo::AddConstraint(
            AddConstraintInfo {
                constraint: Box::new(constraint),
            },
        )))
    }

    /// `TransformSequenceName`.
    pub(super) fn transform_sequence_name(&mut self, parse_result: &ParseResult) -> Result<String> {
        Ok(parse_result.list()?.identifier(0)?.to_owned())
    }

    /// `TransformSetSortedBy`: `SET SORTED BY (order, ...)`.
    pub(super) fn transform_set_sorted_by(&mut self, parse_result: &ParseResult) -> Result<AlterInfo> {
        let orders: Vec<OrderByNode> = self.transform(parse_result.list()?.child(3)?.parens_content()?)?;
        Ok(alter_table_info(AlterTableInfo::SetSortedBy(SetSortedByInfo {
            orders,
        })))
    }

    /// `TransformResetSortedBy`: `RESET SORTED BY`.
    pub(super) fn transform_reset_sorted_by(&mut self, _parse_result: &ParseResult) -> Result<AlterInfo> {
        Ok(alter_table_info(AlterTableInfo::SetSortedBy(SetSortedByInfo {
            orders: Vec::new(),
        })))
    }

    /// `TransformSetOptions`: `SET (name = value, ...)`.
    pub(super) fn transform_set_options(&mut self, parse_result: &ParseResult) -> Result<AlterInfo> {
        let table_options: CaseInsensitiveMap<ParsedExpression, ByteString> =
            self.transform_child(parse_result.list()?, 1)?;
        Ok(alter_table_info(AlterTableInfo::SetTableOptions(
            SetTableOptionsInfo { table_options },
        )))
    }

    /// `TransformResetOptions`: `RESET (name, ...)`; the options cannot have values.
    pub(super) fn transform_reset_options(&mut self, parse_result: &ParseResult) -> Result<AlterInfo> {
        let options_map: CaseInsensitiveMap<ParsedExpression, ByteString> =
            self.transform_child(parse_result.list()?, 1)?;
        // A `case_insensitive_set_t`, filled in the iteration order of the options.
        let mut option_names: CiHashMap<(), ByteString> = CiHashMap::default();
        for (name, value) in options_map.iter() {
            let ParsedExpressionKind::Constant(const_expr) = &value.kind else {
                return Err(Error::parser(roastedduck_common::byte_format!(
                    "Reset option \"{name}\" cannot set any value. Did you mean to use SET?"
                )));
            };
            if !const_expr.value()?.is_null() {
                return Err(Error::parser(roastedduck_common::byte_format!(
                    "Reset option \"{name}\" cannot set any value. Did you mean to use SET?"
                )));
            }
            option_names.insert(name.to_owned(), ());
        }
        Ok(alter_table_info(AlterTableInfo::ResetTableOptions(
            ResetTableOptionsInfo {
                table_options: option_names
                    .into_ordered()
                    .into_iter()
                    .map(|(name, ())| name)
                    .collect(),
            },
        )))
    }
}
