//! Render parsed schema changes before binding, preserving the existence
//! guard, qualified names, field paths, constraint kinds and column defaults.

use crate::create_sql::{compression_type_to_string, qualifier_to_string};
use crate::display::logical_type_to_string;
use crate::keyword::sql_identifier_bytes as ident;
use crate::{
    AlterInfo, AlterInfoKind, AlterSchemaInfo, AlterTableInfo, CatalogType, ColumnDefinition,
    CompressionType, DropInfo, ExtraDropInfo, OnEntryNotFound, SecretPersistType,
};
use roastedduck_common::{ByteString, byte_format as format};

fn path(parts: &[ByteString]) -> ByteString {
    let components: Vec<_> = parts.iter().map(|name| ident(name)).collect();
    ByteString::join(&components, ".")
}

fn guard(mode: OnEntryNotFound) -> &'static str {
    if mode == OnEntryNotFound::ReturnNull {
        "IF EXISTS "
    } else {
        ""
    }
}

fn kind_sql(kind: CatalogType) -> Option<&'static str> {
    use CatalogType as K;
    Some(match kind {
        K::TableEntry => "TABLE",
        K::ViewEntry => "VIEW",
        K::IndexEntry => "INDEX",
        K::SchemaEntry => "SCHEMA",
        K::DatabaseEntry => "DATABASE",
        K::TypeEntry => "TYPE",
        K::SequenceEntry => "SEQUENCE",
        K::MacroEntry => "MACRO",
        K::TableMacroEntry => "MACRO TABLE",
        K::SecretEntry => "SECRET",
        K::TriggerEntry => "TRIGGER",
        _ => return None,
    })
}

impl DropInfo {
    pub fn to_sql_bytes(&self) -> Option<ByteString> {
        if self.catalog_type == CatalogType::PreparedStatement {
            return Some(format!("DEALLOCATE {}", ident(&self.name)));
        }
        let mut text = ByteString::from("DROP ");
        if let Some(ExtraDropInfo::Secret(secret)) = self.extra_drop_info.as_deref() {
            text.push_bytes(match secret.persist_mode {
                SecretPersistType::Default => "",
                SecretPersistType::Persistent => "PERSISTENT ",
                SecretPersistType::Temporary => "TEMPORARY ",
            });
        }
        text.push_bytes(kind_sql(self.catalog_type)?);
        text.push(b' ');
        text.push_bytes(guard(self.if_not_found));
        text.push_bytes(qualifier_to_string(&self.catalog, &self.schema, &self.name));
        match self.extra_drop_info.as_deref() {
            Some(ExtraDropInfo::Secret(secret)) if !secret.secret_storage.is_empty() => {
                text.push_bytes(" FROM ");
                text.push_bytes(ident(&secret.secret_storage));
            }
            Some(ExtraDropInfo::Trigger(trigger)) => {
                if let Some(base) = &trigger.base_table {
                    text.push_bytes(" ON ");
                    text.push_bytes(base.to_sql_bytes());
                }
            }
            _ => {}
        }
        if self.cascade {
            text.push_bytes(" CASCADE");
        }
        Some(text)
    }
}

fn add_column(
    name: ByteString,
    column: &ColumnDefinition,
    if_missing: bool,
    not_null: bool,
    unique: bool,
) -> ByteString {
    let mut result = ByteString::from("ADD COLUMN ");
    if if_missing {
        result.push_bytes("IF NOT EXISTS ");
    }
    result.push_bytes(name);
    result.push(b' ');
    result.push_bytes(logical_type_to_string(&column.logical_type));
    if let Some(expr) = &column.expression {
        if column.category == crate::TableColumnType::Generated {
            result.push_bytes(format!(" GENERATED ALWAYS AS ({expr})"));
        } else {
            result.push_bytes(format!(" DEFAULT ({expr})"));
        }
    }
    if not_null {
        result.push_bytes(" NOT NULL");
    }
    if unique {
        result.push_bytes(" UNIQUE");
    }
    if column.compression_type != CompressionType::CompressionAuto {
        result.push_bytes(" USING COMPRESSION ");
        result.push_bytes(compression_type_to_string(column.compression_type));
    }
    result
}

fn remove_column(name: &ByteString, if_exists: bool, cascade: bool) -> ByteString {
    let guard = if if_exists { "IF EXISTS " } else { "" };
    let mode = if cascade { " CASCADE" } else { "" };
    format!("DROP COLUMN {guard}{name}{mode}")
}

fn option_list(command: &str, entries: impl Iterator<Item = ByteString>) -> ByteString {
    format!(
        "{command} ({})",
        ByteString::join(&entries.collect::<Vec<_>>(), ", ")
    )
}

impl AlterTableInfo {
    fn action_sql(&self) -> Option<ByteString> {
        use AlterTableInfo as A;
        Some(match self {
            A::RenameColumn(r) => format!("RENAME COLUMN {} TO {}", ident(&r.old_name), ident(&r.new_name)),
            A::RenameField(r) => format!("RENAME COLUMN {} TO {}", path(&r.column_path), ident(&r.new_name)),
            A::RenameTable(r) => format!("RENAME TO {}", ident(&r.new_table_name)),
            A::AddColumn(a) => add_column(
                ident(&a.new_column.name),
                &a.new_column,
                a.if_column_not_exists,
                a.add_not_null,
                a.add_unique,
            ),
            A::AddField(a) => add_column(
                format!("{}.{}", path(&a.column_path), ident(&a.new_field.name)),
                &a.new_field,
                a.if_field_not_exists,
                false,
                false,
            ),
            A::RemoveColumn(r) => remove_column(&ident(&r.removed_column), r.if_column_exists, r.cascade),
            A::RemoveField(r) => remove_column(&path(&r.column_path), r.if_column_exists, r.cascade),
            A::SetDefault(d) => {
                if let Some(expr) = &d.expression {
                    format!("ALTER COLUMN {} SET DEFAULT {expr}", path(&d.column_path))
                } else {
                    format!("ALTER COLUMN {} DROP DEFAULT", path(&d.column_path))
                }
            }
            A::AlterColumnType(change) => {
                let mut result = format!(
                    "ALTER COLUMN {} TYPE {}",
                    path(&change.column_path),
                    logical_type_to_string(&change.target_type)
                );
                if let Some(roastedduck_types::TypeInfo::String(info)) = change.target_type.info()
                    && !info.collation.is_empty()
                {
                    result.push_bytes(format!(" COLLATE {}", info.collation));
                }
                if let Some(expr) = &change.expression {
                    result.push_bytes(format!(" USING {expr}"));
                }
                result
            }
            A::SetNotNull(n) => format!("ALTER COLUMN {} SET NOT NULL", path(&n.column_path)),
            A::DropNotNull(n) => format!("ALTER COLUMN {} DROP NOT NULL", path(&n.column_path)),
            A::AddConstraint(add) => format!("ADD {}", add.constraint.to_sql()),
            A::SetPartitionedBy(p) if p.partition_keys.is_empty() => "RESET PARTITIONED BY".into(),
            A::SetPartitionedBy(p) => option_list(
                "SET PARTITIONED BY",
                p.partition_keys.iter().map(crate::ParsedExpression::to_sql_bytes),
            ),
            A::SetSortedBy(s) if s.orders.is_empty() => "RESET SORTED BY".into(),
            A::SetSortedBy(s) => option_list("SET SORTED BY", s.orders.iter().map(|o| format!("{o}"))),
            A::SetTableOptions(s) => option_list(
                "SET",
                s.table_options.iter().map(|(k, v)| format!("{}={v}", ident(k))),
            ),
            A::ResetTableOptions(s) => option_list("RESET", s.table_options.iter().map(|k| ident(k))),
            A::ForeignKeyConstraint(_) => return None,
        })
    }
}

impl AlterInfo {
    pub fn to_sql_bytes(&self) -> Option<ByteString> {
        use AlterInfoKind as A;
        let guard = guard(self.if_not_found);
        let name = if matches!(self.kind, A::AlterDatabase(_)) {
            ident(&self.catalog)
        } else if matches!(self.kind, A::AlterSchema(_)) {
            let schema = path(&self.schema.path());
            if self.catalog.is_empty() {
                schema
            } else {
                format!("{}.{}", ident(&self.catalog), schema)
            }
        } else {
            qualifier_to_string(&self.catalog, &self.schema, &self.name)
        };
        Some(match &self.kind {
            A::AlterTable(t) => format!("ALTER TABLE {guard}{name} {}", t.action_sql()?),
            A::AlterView(crate::AlterViewInfo::RenameView(r)) => {
                format!("ALTER VIEW {guard}{name} RENAME TO {}", ident(&r.new_view_name))
            }
            A::AlterDatabase(crate::AlterDatabaseInfo::RenameDatabase(r)) => {
                format!("ALTER DATABASE {guard}{name} SET ALIAS TO {}", ident(&r.new_name))
            }
            A::AlterSchema(s) => {
                let options = match s {
                    AlterSchemaInfo::SetSchemaOptions(o) => option_list(
                        "SET",
                        o.options
                            .iter()
                            .map(|(k, v)| format!("{}={v}", ident(k.as_bytes()))),
                    ),
                    AlterSchemaInfo::ResetSchemaOptions(o) => {
                        option_list("RESET", o.options.iter().map(|k| ident(k)))
                    }
                };
                format!("ALTER SCHEMA {guard}{name} {options}")
            }
            A::ChangeOwnership(o) => format!(
                "ALTER {} {guard}{name} OWNED BY {}",
                kind_sql(o.entry_catalog_type)?,
                qualifier_to_string("", &o.owner_schema, &o.owner_name)
            ),
            A::SetComment(c) => format!(
                "COMMENT ON {} {name} IS {}",
                kind_sql(c.entry_catalog_type)?,
                c.comment_value.to_sql_string()
            ),
            A::SetColumnComment(c) => format!(
                "COMMENT ON COLUMN {name}.{} IS {}",
                ident(&c.column_name),
                c.comment_value.to_sql_string()
            ),
        })
    }
}
