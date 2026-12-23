//! The names of a statement, and how the server spells them.
//!
//! Names here have no case. At the server they do, so each is written as the catalog has it,
//! or if it is not from there, as the statement has it first.
use roastedduck_ast::children::{Part, walk};
use roastedduck_ast::{
    Constraint, ParsedExpressionKind, QualifiedName, QueryNode, QueryNodeKind, TableRefKind,
};
use roastedduck_catalog::{CatalogType, EntryKind};
use roastedduck_common::ByteString;
use roastedduck_postgres::types::{Annotation, PostgresType};
use roastedduck_types::{LogicalType, LogicalTypeId, SchemaKey};
use std::any::Any;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use super::qualify::each_table;
use super::read::Reading;
use super::{Failure, Writer, Written, text, unsupported};
use crate::postgres::catalog::table::{ColumnDefault, PgColumn, PgTable};
use crate::postgres::identifier;

/// The name of the relation of a `VALUES` list that has no other.
pub(super) const VALUES_LIST: &str = "valueslist";

/// A table of the server.
#[derive(Debug)]
pub(super) struct Table {
    pub schema: String,
    pub name: String,
    pub columns: Vec<Column>,
    pub constraints: Vec<Constraint>,
}

#[derive(Debug)]
pub(super) struct Column {
    /// The name here. Those that only differ in case get a number.
    pub name: String,
    /// The name at the server.
    pub server_name: String,
    pub ty: LogicalType,
    pub postgres: PostgresType,
    pub reading: Reading,
    pub default: ColumnDefault,
    /// The type at the server that a value has to be cast to, if it is another one than that
    /// of the value here (`PostgresNativeColumnType`).
    pub native: Native,
}

impl Column {
    pub fn sql(&self) -> String {
        identifier(&self.server_name)
    }
}

/// Whether a column has another type at the server than the one that DuckDB reads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Native {
    Same,
    /// The server's name of it.
    Other(String),
    /// An array of values that DuckDB reads as another type, with the server's name of it.
    OtherElements(String),
    Unknown,
}

impl Native {
    fn of(column: &PgColumn) -> Self {
        let ty = &column.logical_type;
        let annotation = column.postgres.annotation;
        let is_string = ty.id() == LogicalTypeId::Varchar;
        let is_other = !matches!(annotation, Annotation::Standard | Annotation::FixedLengthChar)
            || (is_string && column.type_name.is_some() && !column.is_text())
            || ty.contains_type(|ty| {
                ty.alias().is_some() || matches!(ty.id(), LogicalTypeId::Enum | LogicalTypeId::Struct)
            });
        if !is_other {
            return match &column.type_name {
                Some(name) if column.has_other_elements() => Self::OtherElements(name.clone()),
                _ => Self::Same,
            };
        }
        column.type_name.clone().map_or(Self::Unknown, Self::Other)
    }
}

impl Table {
    pub fn column(&self, name: &[u8]) -> Option<&Column> {
        self.columns
            .iter()
            .find(|column| column.name.as_bytes().eq_ignore_ascii_case(name))
    }

    pub fn sql(&self) -> String {
        format!("{}.{}", identifier(&self.schema), identifier(&self.name))
    }
}

/// Keys are in lower case.
#[derive(Debug, Default)]
pub(super) struct Names {
    spellings: HashMap<String, String>,
    /// Names that the catalog has in several spellings.
    ambiguous: HashSet<String>,
    /// The names of the columns of the tables.
    columns: HashSet<String>,
    /// What can stand in front of the name of a column.
    pub bindings: HashSet<String>,
    /// The tables by what stands in front of the names of their columns.
    pub tables: HashMap<String, Arc<Table>>,
    /// The aliases of table functions, with the names of those. The column has the name of the
    /// function here, and that of the alias at the server.
    pub functions: Vec<(String, String)>,
    known: HashMap<(String, String), Option<Arc<Table>>>,
}

pub(super) fn key(name: &[u8]) -> Written {
    Ok(text(name)?.to_ascii_lowercase())
}

impl Names {
    fn add_catalog(&mut self, name: &str) {
        let key = name.to_ascii_lowercase();
        if self.ambiguous.contains(&key) {
            return;
        }
        match self.spellings.get(&key) {
            Some(known) if known != name => {
                self.spellings.remove(&key);
                self.ambiguous.insert(key);
            }
            Some(_) => {}
            None => {
                self.spellings.insert(key, name.to_owned());
            }
        }
    }

    fn add_query(&mut self, name: &[u8]) -> Result<(), Failure> {
        let key = key(name)?;
        if !key.is_empty() && !self.ambiguous.contains(&key) {
            self.spellings.entry(key).or_insert(text(name)?.to_owned());
        }
        Ok(())
    }

    fn add_table(&mut self, table: &Table) {
        self.add_catalog(&table.schema);
        self.add_catalog(&table.name);
        for column in &table.columns {
            let key = column.name.to_ascii_lowercase();
            self.columns.insert(key.clone());
            if column.name == column.server_name {
                self.add_catalog(&column.name);
            } else {
                self.spellings.insert(key, column.server_name.clone());
            }
        }
    }

    /// Whether a table has a column of this name.
    pub fn is_column(&self, key: &str) -> bool {
        self.columns.contains(key)
    }

    pub fn is_ambiguous(&self, key: &str) -> bool {
        self.ambiguous.contains(key)
    }
}

fn has_time_zone(ty: &LogicalType) -> bool {
    ty.contains_type(|ty| matches!(ty.id(), LogicalTypeId::TimestampTz | LogicalTypeId::TimeTz))
}

impl Writer<'_> {
    /// The table of a name that is no CTE, if the server has it.
    pub(super) fn table(&mut self, name: &QualifiedName) -> Written<Option<Arc<Table>>> {
        // The optimizer has taken the catalog away.
        if name.path.len() > 2 {
            return Ok(None);
        }
        let schema = if name.schema().is_empty() {
            self.catalog.default_schema_name().to_owned()
        } else {
            text(name.schema())?.to_owned()
        };
        let key = (schema.to_ascii_lowercase(), key(name.name())?);
        if let Some(known) = self.names.known.get(&key) {
            return Ok(known.clone());
        }
        let entry = self.context.get_entry(
            self.catalog.name()?,
            &SchemaKey::new(&schema),
            CatalogType::Table,
            name.name(),
            true,
        )?;
        let table = match entry {
            Some(entry) => match &entry.entry.kind {
                EntryKind::Table(entry) => describe(entry)?.map(Arc::new),
                _ => None,
            },
            None => None,
        };
        if let Some(table) = &table {
            self.needs_time_zone |= table.columns.iter().any(|column| has_time_zone(&column.ty));
        }
        self.names.known.insert(key, table.clone());
        Ok(table)
    }

    pub(super) fn is_cte(&self, name: &QualifiedName) -> bool {
        name.path.len() == 1
            && self
                .ctes
                .iter()
                .any(|(cte, _)| cte.eq_ignore_ascii_case(name.name()))
    }

    /// Finds all tables and names of a query. Those of the catalog come first, as they decide
    /// how a name is written.
    pub(super) fn collect_names(&mut self, node: &QueryNode) -> Result<(), Failure> {
        let mut tables = Vec::new();
        each_table(&mut node.clone(), &mut |name, alias| {
            tables.push((name.clone(), alias.clone()));
        });
        for (name, alias) in tables {
            if let Some(table) = self.table(&name)? {
                self.names.add_table(&table);
                let binding = key(if alias.is_empty() { name.name() } else { &alias })?;
                self.names.tables.entry(binding).or_insert(table);
            }
        }
        let mut result = Ok(());
        walk(Part::Query(node), &mut |part| {
            if result.is_ok() {
                result = self.names.add_part(part);
            }
            result.is_ok()
        });
        result
    }

    /// The name as the server spells it, in quotes.
    pub(super) fn identifier(&self, name: &[u8]) -> Written {
        let name = text(name)?;
        let spelling = self.names.spellings.get(&name.to_ascii_lowercase());
        Ok(identifier(spelling.map_or(name, String::as_str)))
    }

    pub(super) fn identifiers<'a>(&self, names: impl IntoIterator<Item = &'a ByteString>) -> Written {
        let mut parts = Vec::new();
        for name in names {
            parts.push(self.identifier(name)?);
        }
        Ok(parts.join(", "))
    }
}

fn describe(entry: &roastedduck_catalog::TableEntry) -> Written<Option<Table>> {
    let Some(table) = entry
        .backend
        .as_ref()
        .and_then(|backend| (&**backend as &dyn Any).downcast_ref::<PgTable>())
    else {
        return Ok(None);
    };
    let mut columns = Vec::with_capacity(table.columns.len());
    for (column, server) in entry.columns.iter().zip(&table.columns) {
        columns.push(Column {
            name: text(&column.name)?.to_owned(),
            server_name: server.name.clone(),
            ty: column.logical_type.clone(),
            postgres: server.postgres.clone(),
            reading: Reading::of_column(server),
            default: server.default,
            native: Native::of(server),
        });
    }
    Ok(Some(Table {
        schema: table.schema.clone(),
        name: table.name.clone(),
        columns,
        constraints: entry.constraints.clone(),
    }))
}

impl Names {
    /// The names that a part of a query gives to something.
    fn add_part(&mut self, part: Part<'_>) -> Result<(), Failure> {
        match part {
            Part::Expression(expression) => self.add_query(&expression.alias),
            Part::Query(node) => {
                if let QueryNodeKind::Insert(insert) = &node.kind {
                    self.bindings.insert(key(insert.qualified_name.name())?);
                    self.bindings.insert("excluded".into());
                }
                for (name, cte) in node.cte_map.map.iter() {
                    self.add_query(name)?;
                    self.bindings.insert(key(name)?);
                    for alias in &cte.aliases {
                        self.add_query(alias)?;
                    }
                }
                Ok(())
            }
            Part::Table(table) => {
                self.add_query(&table.alias)?;
                let (own_name, aliases) = match &table.kind {
                    TableRefKind::BaseTable(base) => {
                        (Some(key(base.qualified_name.name())?), &*base.column_name_alias)
                    }
                    TableRefKind::TableFunction(function) => {
                        let ParsedExpressionKind::Function(call) = &function.function.kind else {
                            return unsupported("a table function that is not called");
                        };
                        let name = key(call.function_name())?;
                        if !table.alias.is_empty() && function.column_name_alias.is_empty() {
                            self.functions.push((key(&table.alias)?, name.clone()));
                        }
                        (Some(name), &*function.column_name_alias)
                    }
                    TableRefKind::ExpressionList(_) => (Some(VALUES_LIST.to_owned()), &[][..]),
                    TableRefKind::Subquery(subquery) => (None, &*subquery.column_name_alias),
                    _ => (None, &[][..]),
                };
                let binding = if table.alias.is_empty() {
                    own_name
                } else {
                    Some(key(&table.alias)?)
                };
                self.bindings.extend(binding);
                for alias in aliases {
                    self.add_query(alias)?;
                }
                Ok(())
            }
        }
    }
}
