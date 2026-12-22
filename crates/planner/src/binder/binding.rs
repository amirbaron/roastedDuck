//! Tables in scope (DuckDB's `Binding`, `TableBinding`, `DummyBinding`, `EntryBinding`,
//! `CTEBinding` and `BindingAlias`).

use std::sync::{Arc, Mutex, PoisonError};

use roastedduck_ast::keyword::write_optionally_quoted_bytes;
use roastedduck_ast::{QueryNode, SchemaKey};
use roastedduck_catalog::CatalogEntry;
use roastedduck_common::{ByteString, CaseInsensitiveMap, Error, ErrorKind, Result, byte_format};
use roastedduck_types::LogicalType;

use super::BoundStatement;
use crate::ColumnBinding;
use crate::expression::Expression;
use crate::operator::{ColumnIndex, SharedColumnIds};

/// The name of the dummy binding holding macro parameters (DuckDB's `DummyBinding::DUMMY_NAME`).
pub const DUMMY_NAME: &str = "0_macro_parameters";

/// A possibly qualified table name `[catalog.][schema.]alias` (DuckDB's `BindingAlias`).
#[derive(Clone, Debug, Default)]
pub struct BindingAlias {
    pub catalog: ByteString,
    /// The key of the schema qualification (a nested schema's whole path).
    pub schema: SchemaKey,
    pub alias: ByteString,
}

impl BindingAlias {
    pub fn new(alias: impl AsRef<[u8]>) -> Self {
        Self {
            alias: alias.as_ref().into(),
            ..Self::default()
        }
    }

    pub fn qualified(catalog: impl AsRef<[u8]>, schema: SchemaKey, alias: impl AsRef<[u8]>) -> Self {
        Self {
            catalog: catalog.as_ref().into(),
            schema,
            alias: alias.as_ref().into(),
        }
    }

    pub fn is_set(&self) -> bool {
        !self.alias.is_empty()
    }

    /// Whether this alias is what `other` refers to (`BindingAlias::Matches`): `tbl` matches
    /// `catalog.schema.tbl`, and `schema2.tbl` matches `catalog.schema1.schema2.tbl`, but
    /// `schema1.tbl` does not (the reference's schema qualification must end this
    /// binding's schema path).
    pub fn matches(&self, other: &Self) -> bool {
        if !self.alias.eq_ignore_ascii_case(&other.alias) {
            return false;
        }
        if !other.catalog.is_empty() && !self.catalog.eq_ignore_ascii_case(&other.catalog) {
            return false;
        }
        let path = self.schema.path();
        let other_path = other.schema.path();
        other_path.len() <= path.len()
            && other_path
                .iter()
                .rev()
                .zip(path.iter().rev())
                .all(|(reference, schema)| reference.eq_ignore_ascii_case(schema))
    }

    /// The catalog, the schema path and the alias: the qualification a column reference
    /// to this binding carries (`BindContext::CreateColumnReference`).
    pub fn qualified_parts(&self) -> Vec<ByteString> {
        let mut parts = Vec::with_capacity(3);
        if !self.catalog.is_empty() {
            parts.push(self.catalog.clone());
        }
        parts.extend(self.schema.path());
        parts.push(self.alias.clone());
        parts
    }
}

impl PartialEq for BindingAlias {
    fn eq(&self, other: &Self) -> bool {
        self.catalog.eq_ignore_ascii_case(&other.catalog)
            && self.schema.eq_ignore_ascii_case(&other.schema)
            && self.alias.eq_ignore_ascii_case(&other.alias)
    }
}

impl BindingAlias {
    /// `BindingAlias::ToString`: the catalog, each schema of the path and the alias.
    pub fn to_bytes(&self) -> ByteString {
        let mut out = ByteString::new();
        for part in self.qualified_parts() {
            if !out.is_empty() {
                out.push(b'.');
            }
            out.push_bytes(write_optionally_quoted_bytes(&part));
        }
        out
    }
}

impl roastedduck_common::byte_format::NativeByteFormat for BindingAlias {
    fn append_native_bytes(&self, out: &mut ByteString) {
        out.push_bytes(self.to_bytes());
    }
}

impl std::fmt::Display for BindingAlias {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let bytes = self.to_bytes();
        f.write_str(bytes.to_str().map_err(|_| std::fmt::Error)?)
    }
}

/// The lazily bound query of a CTE (DuckDB's `CTEBindState`).
#[derive(Debug)]
pub struct CteBindState {
    /// The CTE's definition.
    pub definition: QueryNode,
    /// Column names given as `cte(a, b)`.
    pub aliases: Vec<ByteString>,
    /// The bound query, once the CTE has been referenced.
    pub bound: Option<BoundStatement>,
    /// The binder that bound the query (its correlated columns are needed later).
    pub query_binder: Option<super::Binder>,
}

/// The kind-specific part of a [`Binding`].
#[derive(Clone, Debug)]
pub enum BindingKind {
    /// A subquery, VALUES list or other generic relation.
    Base,
    /// A base table or table function: tracks which of its columns are used.
    Table {
        bound_column_ids: SharedColumnIds,
        entry: Option<Arc<CatalogEntry>>,
        /// `rowid` and similar columns: `(column id, name, type)`.
        virtual_columns: Vec<(u64, roastedduck_common::ByteString, LogicalType)>,
    },
    /// Macro parameters or lambda parameters.
    Dummy {
        /// The macro's argument expressions, by parameter.
        arguments: Vec<roastedduck_ast::ParsedExpression>,
    },
    /// A view or other catalog entry.
    Entry { entry: Arc<CatalogEntry> },
    /// A common table expression; `bind_state` is set until the CTE is first referenced.
    Cte {
        can_be_referenced: bool,
        reference_count: u64,
        bind_state: Option<Arc<Mutex<CteBindState>>>,
    },
}

/// A relation in scope and its columns (DuckDB's `Binding`).
#[derive(Clone, Debug)]
pub struct Binding {
    /// Rows from this binding may be absent on one side of an outer or positional join.
    pub null_extended: bool,
    pub kind: BindingKind,
    pub alias: BindingAlias,
    /// The table index of the relation's columns.
    pub index: u64,
    pub types: Vec<LogicalType>,
    pub names: Vec<roastedduck_common::ByteString>,
    name_map: CaseInsensitiveMap<u64, roastedduck_common::ByteString>,
    /// The names added by [`Binding::add_column_alias`].
    column_aliases: Vec<(ByteString, u64)>,
}

impl Binding {
    /// A binding; fails on duplicate column names (DuckDB's `Binding::Initialize`).
    pub fn new(
        kind: BindingKind,
        alias: BindingAlias,
        types: Vec<LogicalType>,
        names: Vec<roastedduck_common::ByteString>,
        index: u64,
    ) -> Result<Self> {
        let mut binding = Self {
            null_extended: false,
            kind,
            alias,
            index,
            types,
            names,
            name_map: CaseInsensitiveMap::default(),
            column_aliases: Vec::new(),
        };
        binding.initialize()?;
        if let BindingKind::Table { virtual_columns, .. } = &binding.kind {
            for (id, name, _) in virtual_columns {
                if !binding.name_map.contains_key(name) {
                    binding.name_map.insert(name.clone(), *id);
                }
            }
        }
        Ok(binding)
    }

    fn initialize(&mut self) -> Result<()> {
        for (i, name) in self.names.iter().enumerate() {
            if self.name_map.contains_key(name) {
                return Err(Error::new_bytes(
                    roastedduck_common::ErrorKind::Binder,
                    [
                        b"table \"".as_slice(),
                        self.alias.alias.as_bytes(),
                        b"\" has duplicate column name \"",
                        name.as_bytes(),
                        b"\"",
                    ]
                    .concat(),
                ));
            }
            self.name_map.insert(name.clone(), i as u64);
        }
        Ok(())
    }

    /// Macro parameter bindings (DuckDB's `DummyBinding`).
    pub fn dummy(
        types: Vec<LogicalType>,
        names: Vec<ByteString>,
        dummy_name: impl AsRef<[u8]>,
    ) -> Result<Self> {
        Self::new(
            BindingKind::Dummy {
                arguments: Vec::new(),
            },
            BindingAlias::new(byte_format!("{DUMMY_NAME}{}", dummy_name.as_ref())),
            types,
            names,
            u64::MAX,
        )
    }

    /// The alias (DuckDB's `GetAlias`).
    pub fn alias_name(&self) -> &ByteString {
        &self.alias.alias
    }

    /// Makes column `column_index` also reachable as `column_alias`, unless a column has
    /// that name already (DuckDB's `AddColumnAlias`); `*` still only expands `names`.
    pub fn add_column_alias(&mut self, column_alias: ByteString, column_index: u64) {
        if !self.name_map.contains_key(&column_alias) {
            self.name_map.insert(column_alias.clone(), column_index);
            self.column_aliases.push((column_alias, column_index));
        }
    }

    /// The spelling under which `column_name` names column `column_index` (DuckDB's
    /// `GetRegisteredColumnName`): the column's own name, or its alias.
    pub fn registered_column_name(&self, column_name: &[u8], column_index: u64) -> Option<&ByteString> {
        self.column_aliases
            .iter()
            .find(|(alias, index)| *index == column_index && alias.eq_ignore_ascii_case(column_name))
            .map(|(alias, _)| alias)
            .or_else(|| self.names.get(column_index as usize))
    }

    /// The index of `column_name` (case-insensitive).
    pub fn binding_index(&self, column_name: impl AsRef<[u8]>) -> Option<u64> {
        self.name_map.get(column_name).copied()
    }

    pub fn has_matching_binding(&self, column_name: impl AsRef<[u8]>) -> bool {
        self.binding_index(column_name).is_some()
    }

    /// The error for a column this binding lacks (DuckDB's `ColumnNotFoundError`).
    pub fn column_not_found_error(&self, column_name: impl AsRef<[u8]>) -> Error {
        let column_name = column_name.as_ref();
        match &self.kind {
            BindingKind::Table { .. } => {
                let candidates = roastedduck_common::string_util::candidates_error_message_bytes(
                    &self.names,
                    column_name,
                    b"Candidate bindings: ",
                );
                Error::new_bytes(
                    roastedduck_common::ErrorKind::Binder,
                    [
                        b"Table \"".as_slice(),
                        self.alias.alias.as_bytes(),
                        b"\" does not have a column named \"",
                        column_name,
                        b"\"\n",
                        candidates.as_bytes(),
                    ]
                    .concat(),
                )
            }
            _ => Error::new_bytes(
                ErrorKind::Binder,
                byte_format!(
                    "Values list \"{}\" does not have a column named \"{column_name}\"",
                    self.alias.alias
                )
                .into_bytes(),
            ),
        }
    }

    /// Binds `column_name` (the last part of `names`) to a column reference
    /// (DuckDB's `Binding::Bind`); `alias` is the reference's alias, if any.
    pub fn bind(
        &mut self,
        column_name: impl AsRef<[u8]>,
        alias: impl AsRef<[u8]>,
        depth: u64,
    ) -> Result<Expression, Error> {
        let column_name = column_name.as_ref();
        let alias = alias.as_ref();
        let Some(column_index) = self.binding_index(column_name) else {
            return Err(self.column_not_found_error(column_name));
        };
        let virtual_type = match &self.kind {
            BindingKind::Table { virtual_columns, .. } => virtual_columns
                .iter()
                .find(|(id, _, _)| *id == column_index)
                .map(|(_, _, ty)| ty.clone()),
            _ => None,
        };
        let (logical_type, name) = if let Some(ty) = virtual_type {
            (
                ty,
                if alias.is_empty() {
                    roastedduck_common::ByteString::from(column_name)
                } else {
                    roastedduck_common::ByteString::from(alias)
                },
            )
        } else {
            let index = column_index as usize;
            let ty = self.types.get(index).cloned().unwrap_or_default();
            let name = if alias.is_empty() {
                self.registered_column_name(column_name, column_index)
                    .cloned()
                    .unwrap_or_default()
            } else {
                roastedduck_common::ByteString::from(alias)
            };
            (ty, name)
        };
        let binding = match &mut self.kind {
            BindingKind::Table { bound_column_ids, .. } => {
                // The column's position among the columns the scan produces.
                let mut bound_column_ids = bound_column_ids.lock().unwrap_or_else(PoisonError::into_inner);
                let position = bound_column_ids
                    .iter()
                    .position(|id| id.index == column_index)
                    .unwrap_or_else(|| {
                        bound_column_ids.push(ColumnIndex::new(column_index));
                        bound_column_ids.len() - 1
                    });
                ColumnBinding::new(self.index, position as u64)
            }
            _ => ColumnBinding::new(self.index, column_index),
        };
        Ok(Expression::column_ref(name, logical_type, binding, depth))
    }

    /// The macro argument for a parameter reference (DuckDB's `DummyBinding::ParamToArg`).
    pub fn param_to_arg(
        &self,
        column_name: impl AsRef<[u8]>,
        alias: impl AsRef<[u8]>,
    ) -> Result<roastedduck_ast::ParsedExpression> {
        let column_name = column_name.as_ref();
        let alias = alias.as_ref();
        let index = self.binding_index(column_name).ok_or_else(|| {
            Error::new_bytes(
                ErrorKind::Internal,
                byte_format!("Column {column_name} not found in macro").into_bytes(),
            )
        })?;
        let BindingKind::Dummy { arguments } = &self.kind else {
            return Err(Error::internal(
                "parameter of a binding that is not a macro binding",
            ));
        };
        let mut argument = arguments.get(index as usize).cloned().ok_or_else(|| {
            Error::new_bytes(
                ErrorKind::Internal,
                byte_format!("Column {column_name} not found in macro").into_bytes(),
            )
        })?;
        argument.alias = alias.into();
        Ok(argument)
    }

    /// The catalog entry behind a table or view binding.
    pub fn standard_entry(&self) -> Option<&Arc<CatalogEntry>> {
        match &self.kind {
            BindingKind::Table { entry, .. } => entry.as_ref(),
            BindingKind::Entry { entry } => Some(entry),
            _ => None,
        }
    }

    /// Whether this CTE binding may be referenced (not a self-reference while binding).
    pub fn can_be_referenced(&self) -> bool {
        matches!(
            &self.kind,
            BindingKind::Cte {
                can_be_referenced: true,
                ..
            }
        )
    }

    /// Whether this CTE has been referenced.
    pub fn is_referenced(&self) -> bool {
        matches!(&self.kind, BindingKind::Cte { reference_count, .. } if *reference_count > 0)
    }

    /// Sets names and types once a lazily bound CTE is known.
    pub fn set_columns(
        &mut self,
        names: Vec<roastedduck_common::ByteString>,
        types: Vec<LogicalType>,
    ) -> Result<()> {
        self.names = names;
        self.types = types;
        self.name_map = CaseInsensitiveMap::default();
        self.initialize()
    }

    /// The lazily bound CTE state, if still pending.
    pub fn cte_bind_state(&self) -> Option<Arc<Mutex<CteBindState>>> {
        match &self.kind {
            BindingKind::Cte { bind_state, .. } => bind_state.clone(),
            _ => None,
        }
    }

    /// Records a reference to a CTE (DuckDB's `CTEBinding::Reference`, after binding).
    pub fn reference(&mut self) -> Result<()> {
        let pending = self.cte_bind_state();
        if let Some(state) = pending {
            let (names, types) = {
                let state = state.lock().unwrap_or_else(PoisonError::into_inner);
                let bound = state
                    .bound
                    .as_ref()
                    .ok_or_else(|| Error::internal("CTE referenced before it was bound"))?;
                (bound.names.clone(), bound.types.clone())
            };
            self.set_columns(names, types)?;
        }
        match &mut self.kind {
            BindingKind::Cte {
                can_be_referenced: true,
                reference_count,
                bind_state,
            } => {
                *bind_state = None;
                *reference_count += 1;
                Ok(())
            }
            _ => Err(Error::internal("CTE cannot be referenced!")),
        }
    }
}
