//! Statements that change the catalog.
use roastedduck_ast::{
    AlterInfo, AlterInfoKind, AlterTableInfo, CatalogType as AstType, CreateInfo, CreateInfoKind,
    CreateTableInfo, CreateViewInfo, DropInfo, DropNotNullInfo, OnCreateConflict, OnEntryNotFound, QueryNode,
    RemoveColumnInfo, RenameColumnInfo, RenameTableInfo, SetNotNullInfo, SqlStatementKind, TypeExpression,
};
use roastedduck_catalog::CatalogType;
use roastedduck_common::{ByteString, Error};
use roastedduck_planner::remote_pushdown::{bind_new_table, bind_query};
use roastedduck_postgres::types::{stored_type, type_sql};
use roastedduck_types::{LogicalType, SchemaKey};

use super::names::Table;
use super::qualify::each_table;
use super::{Changed, Failure, Statement, Writer, Written, qualify_tables, text, unsupported};
use crate::postgres::catalog::ddl;
use crate::postgres::identifier;
use crate::postgres::pushdown::constants::builtin_type;

/// A name in a schema of the server.
struct EntryName {
    schema: String,
    name: String,
}

impl EntryName {
    fn sql(&self) -> String {
        format!("{}.{}", identifier(&self.schema), identifier(&self.name))
    }
}

impl<'q> Writer<'q> {
    pub(super) fn definition(&mut self, statement: &'q SqlStatementKind) -> Written<Statement> {
        match statement {
            SqlStatementKind::Create(create) => match &create.kind {
                CreateInfoKind::Table(table) => self.create_table(create, table),
                CreateInfoKind::View(view) => self.create_view(create, view),
                _ => unsupported("a kind of entry"),
            },
            SqlStatementKind::Drop(drop) => self.drop_entry(drop),
            SqlStatementKind::Alter(alter) => self.alter_table(alter),
            _ => unsupported("a kind of statement"),
        }
    }

    /// The name of an entry as the server has it, if it is a table that exists.
    fn entry_name(
        &mut self,
        schema: &SchemaKey,
        name: &[u8],
    ) -> Written<(EntryName, Option<std::sync::Arc<Table>>)> {
        let mut qualified = roastedduck_ast::QualifiedName::new(name);
        if !schema.is_empty() {
            qualified = roastedduck_ast::QualifiedName::from_parts(ByteString::new(), schema, name);
        }
        let table = self.table(&qualified)?;
        let name = match &table {
            Some(table) => EntryName {
                schema: table.schema.clone(),
                name: table.name.clone(),
            },
            None => EntryName {
                schema: self.schema_name(schema)?,
                name: text(name)?.to_owned(),
            },
        };
        Ok((name, table))
    }

    fn schema_name(&self, schema: &SchemaKey) -> Written {
        if schema.is_empty() {
            Ok(self.catalog.default_schema_name().to_owned())
        } else {
            Ok(text(&schema.leaf())?.to_owned())
        }
    }

    /// Fails as the statement would here if there is no such entry.
    fn check_exists(&self, kind: CatalogType, schema: &SchemaKey, name: &[u8]) -> Result<(), Failure> {
        let catalog = self.catalog.name()?;
        if kind == CatalogType::Schema {
            if !self.context.has_schema(&catalog, &SchemaKey::new(name)) {
                return Err(
                    Error::catalog(format!("Schema with name {} does not exist!", text(name)?)).into(),
                );
            }
        } else {
            let schema = SchemaKey::new(self.schema_name(schema)?);
            self.context.get_entry(&catalog, &schema, kind, name, false)?;
        }
        Ok(())
    }

    /// `CREATE TABLE … AS`: the table is made as it would be without a query, and then filled.
    fn create_table(&mut self, create: &'q CreateInfo, table: &'q CreateTableInfo) -> Written<Statement> {
        let Some(query) = &table.query else {
            return unsupported("CREATE TABLE without a query");
        };
        if !self.context.config.default_collation.is_empty() {
            // The strings in the query are compared with it here.
            return unsupported("default_collation is set");
        }
        let catalog = self.catalog.name()?;
        let mut info = create.clone();
        info.catalog = catalog.as_str().into();
        if let CreateInfoKind::Table(table) = &mut info.kind
            && let Some(query) = &mut table.query
        {
            qualify_tables(&mut query.node, &catalog);
        }
        let mut info = bind_new_table(self.context, info)?;
        let schema = self.schema_name(&info.schema)?;
        let CreateInfoKind::Table(bound) = &mut info.kind else {
            return Err(Error::internal("a table that is none").into());
        };
        let sources: Vec<LogicalType> = bound
            .columns
            .columns
            .iter()
            .map(|column| column.logical_type.clone())
            .collect();
        let on_conflict = match create.on_conflict {
            OnCreateConflict::IgnoreOnConflict => OnCreateConflict::IgnoreOnConflict,
            _ => OnCreateConflict::ErrorOnConflict,
        };
        let created = ddl::create_table(&schema, bound, on_conflict)?;
        let name = EntryName {
            schema,
            name: text(&bound.table)?.to_owned(),
        };
        let mut before = Vec::new();
        if create.on_conflict == OnCreateConflict::ReplaceOnConflict {
            before.push(format!("DROP TABLE IF EXISTS {}", name.sql()));
        }
        before.push(created.trim_end_matches(';').to_owned());

        self.collect_names(&query.node)?;
        let query = self.node(&query.node)?;
        let mut columns = Vec::with_capacity(sources.len());
        let mut values = Vec::with_capacity(sources.len());
        let mut aliases = Vec::with_capacity(sources.len());
        for (index, (column, source)) in bound.columns.columns.iter().zip(&sources).enumerate() {
            let alias = identifier(&format!("c{index}"));
            columns.push(identifier(text(&column.name)?));
            // The server stores some types as others.
            values.push(if *source == column.logical_type {
                alias.clone()
            } else {
                self.cast(alias.clone(), source, &column.logical_type)?
            });
            aliases.push(alias);
        }
        let columns = columns.join(", ");
        let sql = if values == aliases {
            format!("INSERT INTO {} ({columns}) {query}", name.sql())
        } else {
            format!(
                "INSERT INTO {} ({columns}) SELECT {} FROM ({query}) AS \"insert_values\"({})",
                name.sql(),
                values.join(", "),
                aliases.join(", ")
            )
        };
        Ok(Statement {
            before,
            sql,
            counts_rows: true,
            // All, so that listing the schema shows the new one.
            changed: vec![(Changed::Tables, name.schema, name.name)],
            ..Statement::default()
        })
    }

    fn create_view(&mut self, create: &'q CreateInfo, view: &'q CreateViewInfo) -> Written<Statement> {
        let query = &view.query.node;
        let catalog = self.catalog.name()?;
        let mut bound = query.clone();
        qualify_tables(&mut bound, &catalog);
        self.result_types = bind_query(self.context, *bound)?.types;
        self.collect_names(query)?;
        self.check_tables(query, &catalog)?;
        self.collect_results(query);
        let (name, _) = self.entry_name(&create.schema, &view.view_name)?;
        let mut before = Vec::new();
        if create.on_conflict == OnCreateConflict::ReplaceOnConflict {
            // The server only replaces a view by one with the same columns.
            before.push(format!("DROP VIEW IF EXISTS {}", name.sql()));
        }
        let mut sql = format!("CREATE VIEW {}", name.sql());
        if !view.aliases.is_empty() {
            let mut aliases = Vec::with_capacity(view.aliases.len());
            for alias in &view.aliases {
                aliases.push(identifier(text(alias)?));
            }
            sql += &format!(" ({})", aliases.join(", "));
        }
        sql += &format!(" AS {}", self.node(query)?);
        Ok(Statement {
            before,
            sql,
            changed: vec![(Changed::Tables, name.schema, name.name)],
            ..Statement::default()
        })
    }

    fn check_tables(&mut self, query: &QueryNode, catalog: &str) -> Result<(), Failure> {
        let mut names = Vec::new();
        each_table(&mut query.clone(), &mut |name, _| names.push(name.clone()));
        for name in names {
            if self.table(&name)?.is_none() {
                return Err(Error::binder(format!(
                    "Views in Postgres can only reference tables of the same database - table \"{}\" is not a table \
                     of database \"{catalog}\"",
                    text(name.name())?
                ))
                .into());
            }
        }
        Ok(())
    }

    fn drop_entry(&mut self, drop: &'q DropInfo) -> Written<Statement> {
        let (kind, keyword, changed) = match drop.catalog_type {
            AstType::TableEntry => (CatalogType::Table, "TABLE", Some(Changed::Table)),
            AstType::ViewEntry => (CatalogType::View, "VIEW", Some(Changed::Table)),
            AstType::SchemaEntry => (CatalogType::Schema, "SCHEMA", Some(Changed::Schema)),
            AstType::IndexEntry => (CatalogType::Index, "INDEX", Some(Changed::Index)),
            AstType::TypeEntry => (CatalogType::Type, "TYPE", Some(Changed::Type)),
            // Sequences are not read into the catalog.
            AstType::SequenceEntry => (CatalogType::Sequence, "SEQUENCE", None),
            _ => return unsupported("a kind of entry"),
        };
        let if_exists = drop.if_not_found == OnEntryNotFound::ReturnNull;
        if !if_exists {
            self.check_exists(kind, &drop.schema, &drop.name)?;
        }
        let (name, sql) = if kind == CatalogType::Schema {
            let name = text(&drop.name)?.to_owned();
            let sql = identifier(&name);
            (
                EntryName {
                    schema: String::new(),
                    name,
                },
                sql,
            )
        } else {
            let (name, _) = self.entry_name(&drop.schema, &drop.name)?;
            let sql = name.sql();
            (name, sql)
        };
        Ok(Statement {
            sql: format!(
                "DROP {keyword} {}{sql}{}",
                if if_exists { "IF EXISTS " } else { "" },
                if drop.cascade { " CASCADE" } else { "" }
            ),
            changed: changed
                .map(|changed| (changed, name.schema, name.name))
                .into_iter()
                .collect(),
            ..Statement::default()
        })
    }

    fn alter_table(&mut self, alter: &'q AlterInfo) -> Written<Statement> {
        let AlterInfoKind::AlterTable(change) = &alter.kind else {
            return unsupported("ALTER of something else than a table");
        };
        let if_exists = alter.if_not_found == OnEntryNotFound::ReturnNull;
        if !if_exists {
            self.check_exists(CatalogType::Table, &alter.schema, &alter.name)?;
        }
        let (name, table) = self.entry_name(&alter.schema, &alter.name)?;
        let column = |name: &ByteString| -> Written {
            let known = table.as_ref().and_then(|table| table.column(name));
            Ok(match known {
                Some(column) => column.sql(),
                None => identifier(text(name)?),
            })
        };
        let change = match change {
            AlterTableInfo::RenameTable(RenameTableInfo { new_table_name }) => {
                format!("RENAME TO {}", identifier(text(new_table_name)?))
            }
            AlterTableInfo::RenameColumn(RenameColumnInfo { old_name, new_name }) => {
                format!(
                    "RENAME COLUMN {} TO {}",
                    column(old_name)?,
                    identifier(text(new_name)?)
                )
            }
            AlterTableInfo::AddColumn(add) => {
                let new_column = &add.new_column;
                let Some(ty) = builtin_type(&TypeExpression::from_logical_type(&new_column.logical_type)?)
                else {
                    return unsupported("a type of the user");
                };
                format!(
                    "ADD COLUMN {}{} {}",
                    if add.if_column_not_exists {
                        "IF NOT EXISTS "
                    } else {
                        ""
                    },
                    identifier(text(&new_column.name)?),
                    type_sql(&stored_type(&ty))?
                )
            }
            AlterTableInfo::RemoveColumn(RemoveColumnInfo {
                removed_column,
                if_column_exists,
                cascade,
            }) => format!(
                "DROP COLUMN {}{}{}",
                if *if_column_exists { "IF EXISTS " } else { "" },
                column(removed_column)?,
                if *cascade { " CASCADE" } else { "" }
            ),
            AlterTableInfo::SetNotNull(SetNotNullInfo { column_path }) if column_path.len() == 1 => {
                format!("ALTER COLUMN {} SET NOT NULL", column(&column_path[0])?)
            }
            AlterTableInfo::DropNotNull(DropNotNullInfo { column_path }) if column_path.len() == 1 => {
                format!("ALTER COLUMN {} DROP NOT NULL", column(&column_path[0])?)
            }
            _ => return unsupported("a kind of ALTER TABLE"),
        };
        Ok(Statement {
            sql: format!(
                "ALTER TABLE {}{} {change}",
                if if_exists { "IF EXISTS " } else { "" },
                name.sql()
            ),
            // The table can have another name now.
            changed: vec![(Changed::Tables, name.schema, name.name)],
            ..Statement::default()
        })
    }
}
