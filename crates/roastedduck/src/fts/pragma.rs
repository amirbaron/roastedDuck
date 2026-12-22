//! The extension's pragmas, which stand for the SQL that builds or drops an index (`fts_indexing.cpp`).

use roastedduck_ast::SchemaKey;
use roastedduck_catalog::{CatalogType, EntryKind, TableEntry};
use roastedduck_common::{ByteString, Error, Result, byte_format};
use roastedduck_function::{PragmaFunction, PragmaFunctionSet};
use roastedduck_planner::context::EntryLookup;
use roastedduck_planner::{BoundPragmaInfo, ClientContext};
use roastedduck_serde::StorageVersion;
use roastedduck_types::{LogicalType, Value};

use super::builder::{self, IndexConfig, Stopwords};
use super::names::{Analyzer, IndexNames};

const CREATE: &str = "create_fts_index";
const CREATE_BOOLEAN_MACROS: &str = "create_fts_boolean_query_macros";
const DROP: &str = "drop_fts_index";

const DEFAULT_IGNORE: &str = r#"[0-9!@#$%^&*()_+={}\[\]:;<>,.?~\\/\|''"`-]+"#;

pub(crate) fn is_pragma(name: &[u8]) -> bool {
    [CREATE, CREATE_BOOLEAN_MACROS, DROP]
        .iter()
        .any(|known| name.eq_ignore_ascii_case(known.as_bytes()))
}

pub(crate) fn pragma_functions() -> Vec<PragmaFunctionSet> {
    let mut create = PragmaFunction::call(CREATE, vec![LogicalType::VARCHAR; 2])
        .with_varargs("input_values", LogicalType::VARCHAR)
        .with_query();
    let named = |ty: LogicalType, names: &[&str]| -> Vec<(String, LogicalType)> {
        names.iter().map(|&name| (name.into(), ty.clone())).collect()
    };
    create.named_parameters = named(
        LogicalType::VARCHAR,
        &["stemmer", "tokenizer", "stopwords", "ignore"],
    );
    create.named_parameters.extend(named(
        LogicalType::BOOLEAN,
        &[
            "strip_accents",
            "lower",
            "overwrite",
            "incremental",
            "cluster_terms",
            "layered_search",
        ],
    ));
    let on_table =
        |name| PragmaFunctionSet::single(PragmaFunction::call(name, vec![LogicalType::VARCHAR]).with_query());
    vec![
        PragmaFunctionSet::single(create),
        on_table(CREATE_BOOLEAN_MACROS),
        on_table(DROP),
    ]
}

/// The SQL the pragma `name` stands for. The macros for JSON queries need the json extension.
pub(crate) fn pragma_query(
    context: &ClientContext,
    name: &[u8],
    bound: &BoundPragmaInfo,
    json_is_loaded: bool,
) -> Result<ByteString> {
    let table = QualifiedName::parse(context, &string_value(&bound.parameters[0])?)?;
    if name.eq_ignore_ascii_case(DROP.as_bytes()) {
        drop_index(context, &table)
    } else if name.eq_ignore_ascii_case(CREATE_BOOLEAN_MACROS.as_bytes()) {
        create_boolean_query_macros(context, &table, json_is_loaded)
    } else {
        create_index(context, &table, bound, json_is_loaded)
    }
}

struct QualifiedName {
    catalog: ByteString,
    schema: SchemaKey,
    name: ByteString,
}

impl QualifiedName {
    fn parse(context: &ClientContext, text: &ByteString) -> Result<Self> {
        let components =
            roastedduck_ast::QualifiedName::parse_components(text.as_bytes()).map_err(Error::parser)?;
        let (catalog, schema, name) = roastedduck_ast::QualifiedName::from_path(components).into_parts_or(
            ByteString::new(),
            SchemaKey::default(),
            ByteString::new(),
        );
        let schema = if !schema.is_empty() {
            schema
        } else if catalog.is_empty() {
            context.default_schema()
        } else {
            context.default_schema_for(&catalog)
        };
        Ok(Self {
            catalog,
            schema,
            name,
        })
    }

    fn index_names(&self) -> IndexNames {
        IndexNames::new(&self.catalog, &self.schema.leaf(), &self.name)
    }

    fn get_entry(
        &self,
        context: &ClientContext,
        schema: &SchemaKey,
        ty: CatalogType,
        name: impl AsRef<[u8]>,
        if_exists: bool,
    ) -> Result<Option<EntryLookup>> {
        if self.catalog.is_empty() {
            context.get_entry("", schema, ty, name, if_exists)
        } else {
            context.get_named_entry(&self.catalog, schema, ty, name, if_exists)
        }
    }

    fn lookup(&self, context: &ClientContext, if_exists: bool) -> Result<Option<EntryLookup>> {
        let found = self.get_entry(context, &self.schema, CatalogType::Table, &self.name, if_exists)?;
        if let Some(found) = &found {
            self.expect_table(found)?;
        }
        Ok(found)
    }

    fn expect_table<'a>(&self, found: &'a EntryLookup) -> Result<&'a TableEntry> {
        match &found.entry.kind {
            EntryKind::Table(table) => Ok(table),
            _ => Err(Error::catalog(byte_format!("{} is not an table", self.name))),
        }
    }

    /// The entry `name` of the index's schema.
    fn index_entry(
        &self,
        context: &ClientContext,
        ty: CatalogType,
        name: &str,
    ) -> Result<Option<EntryLookup>> {
        let schema = SchemaKey::new(self.index_names().schema_name);
        self.get_entry(context, &schema, ty, name, true)
    }

    fn has_index(&self, context: &ClientContext) -> Result<bool> {
        let schema = self.index_names().schema_name;
        let found = self.get_entry(context, &SchemaKey::default(), CatalogType::Schema, &schema, true)?;
        Ok(found.is_some())
    }

    /// Whether the table's catalog can store triggers. Files older than version 2.0.0 cannot.
    fn supports_triggers(&self, context: &ClientContext) -> bool {
        let catalog = if self.catalog.is_empty() {
            context.default_catalog()
        } else {
            self.catalog.clone()
        };
        context
            .catalog(&catalog)
            .and_then(|catalog| catalog.storage_version())
            .is_none_or(|version| version >= StorageVersion::V2_0_0)
    }

    fn missing_index(&self) -> Error {
        Error::catalog(byte_format!(
            "a FTS index does not exist on table '{}.{}'. Create one with 'PRAGMA create_fts_index()'.",
            self.schema.leaf(),
            self.name
        ))
    }

    fn missing_column(&self, column: &ByteString) -> Error {
        Error::catalog(byte_format!(
            "Table '{}.{}' does not have a column named '{column}'!",
            self.schema.leaf(),
            self.name
        ))
    }
}

fn string_value(value: &Value) -> Result<ByteString> {
    if value.is_null() {
        return Err(Error::internal("Calling StringValue::Get on a NULL value"));
    }
    value.to_varchar_bytes()
}

/// The statements that drop the table's index triggers, if it can have any.
fn drop_triggers(context: &ClientContext, table: &QualifiedName) -> Result<Option<ByteString>> {
    let exists = table.lookup(context, true)?.is_some();
    Ok((exists && table.supports_triggers(context)).then(|| table.index_names().drop_triggers()))
}

fn drop_index(context: &ClientContext, table: &QualifiedName) -> Result<ByteString> {
    if !table.has_index(context)? {
        return Err(table.missing_index());
    }
    let mut sql = drop_triggers(context, table)?.unwrap_or_default();
    sql.push_bytes(byte_format!(
        "\nDROP SCHEMA {} CASCADE;",
        table.index_names().schema
    ));
    Ok(sql)
}

/// The named parameters of a call.
struct Options<'a>(&'a BoundPragmaInfo);

impl Options<'_> {
    fn get(&self, name: &str) -> Option<&Value> {
        self.0
            .named_parameters
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value)
    }

    fn string(&self, name: &str, default: &str) -> Result<ByteString> {
        self.get(name).map_or_else(|| Ok(default.into()), string_value)
    }

    fn boolean(&self, name: &str, default: bool) -> Result<bool> {
        self.get(name).map_or(Ok(default), |value| {
            value
                .as_bool()
                .ok_or_else(|| Error::internal("Calling BooleanValue::Get on a NULL value"))
        })
    }
}

fn create_index(
    context: &ClientContext,
    table: &QualifiedName,
    bound: &BoundPragmaInfo,
    structured_queries: bool,
) -> Result<ByteString> {
    let found = table
        .lookup(context, false)?
        .ok_or_else(|| Error::internal("FTS table lookup returned no entry"))?;
    let entry = table.expect_table(&found)?;

    let options = Options(bound);
    let stemmer = options.string("stemmer", "porter")?;
    let tokenizer = options.string("tokenizer", "regex")?;
    let stopwords = options.string("stopwords", "english")?;
    let ignore = options.string("ignore", DEFAULT_IGNORE)?;
    let standard_tokenizer = match tokenizer.as_bytes() {
        b"regex" => false,
        b"opensearch_standard" => true,
        _ => {
            return Err(Error::invalid_input(byte_format!(
                "Unrecognized tokenizer '{tokenizer}'. Supported tokenizers are: ['regex', 'opensearch_standard']"
            )));
        }
    };
    let strip_accents = options.boolean("strip_accents", !standard_tokenizer)?;
    let lower = options.boolean("lower", true)?;
    let overwrite = options.boolean("overwrite", false)?;
    let incremental = options.boolean("incremental", false)?;
    let layered_search = options.boolean("layered_search", false)?;
    let cluster_terms = options.boolean("cluster_terms", false)? || layered_search;
    if standard_tokenizer && strip_accents {
        return Err(Error::invalid_input(
            "strip_accents=true is not supported with tokenizer 'opensearch_standard'. OpenSearch's standard \
             analyzer lowercases tokens but does not strip accents; use strip_accents=false.",
        ));
    }
    let stopwords = match stopwords.as_bytes() {
        b"english" => Stopwords::English,
        b"none" => Stopwords::None,
        _ => {
            let table = QualifiedName::parse(context, &stopwords)?;
            table.lookup(context, false)?;
            Stopwords::Table(table.index_names().table)
        }
    };
    if !overwrite && table.has_index(context)? {
        return Err(Error::catalog(byte_format!(
            "a FTS index already exists on table '{}.{}'. Supply 'overwrite=1' to overwrite, or drop the existing \
             index with 'PRAGMA drop_fts_index()' before creating a new one.",
            table.schema.leaf(),
            table.name
        )));
    }

    let id = string_value(&bound.parameters[1])?;
    let id_index = entry
        .columns
        .iter()
        .position(|column| column.name.eq_ignore_ascii_case(&id))
        .ok_or_else(|| table.missing_column(&id))?;
    let columns = indexed_columns(table, entry, &bound.parameters[2..])?;
    if incremental && !table.supports_triggers(context) {
        return Err(Error::invalid_input(
            "incremental FTS indexes require trigger support. Persistent DuckDB databases must use storage \
             version v2.0.0 or higher; reattach/create the database with STORAGE_VERSION 'v2.0.0', or omit \
             incremental=true to create a rebuild-only FTS index.",
        ));
    }
    if incremental && !entry.not_null_columns.contains(&id_index) {
        return Err(Error::invalid_input(
            "incremental FTS indexes require the document id column to be NOT NULL",
        ));
    }
    let config = IndexConfig {
        names: table.index_names(),
        id,
        columns,
        analyzer: Analyzer {
            stemmer,
            filter_stopwords: !matches!(stopwords, Stopwords::None),
        },
        stopwords,
        tokenizer,
        ignore,
        strip_accents,
        lower,
        incremental,
        cluster_terms,
        layered_search,
        structured_queries,
    };
    let mut sql = drop_triggers(context, table)?.unwrap_or_default();
    sql.push_bytes(builder::create(&config)?);
    Ok(sql)
}

/// The columns to index: those named, or every VARCHAR column for `*`.
fn indexed_columns(table: &QualifiedName, entry: &TableEntry, names: &[Value]) -> Result<Vec<ByteString>> {
    let mut columns = Vec::new();
    for name in names {
        let name = string_value(name)?;
        if name.as_bytes() == b"*" {
            columns = entry
                .columns
                .iter()
                .filter(|column| column.logical_type == LogicalType::VARCHAR)
                .map(|column| column.name.clone())
                .collect();
            break;
        }
        if entry.column(&name).is_none() {
            return Err(table.missing_column(&name));
        }
        columns.push(name);
    }
    if columns.is_empty() {
        return Err(Error::invalid_input(
            "at least one column must be supplied for indexing!",
        ));
    }
    Ok(columns)
}

fn create_boolean_query_macros(
    context: &ClientContext,
    table: &QualifiedName,
    json_is_loaded: bool,
) -> Result<ByteString> {
    if !json_is_loaded {
        return Err(Error::invalid_input(
            "create_fts_boolean_query_macros requires the json extension to be loaded first",
        ));
    }
    if !table.has_index(context)? {
        return Err(table.missing_index());
    }
    if table
        .index_entry(context, CatalogType::Table, "term_stats")?
        .is_none()
    {
        return Err(Error::invalid_input(
            "create_fts_boolean_query_macros requires an FTS index created with layered_search=true",
        ));
    }
    let current_format = table
        .index_entry(context, CatalogType::Table, "raw_term_grams")?
        .is_some()
        && table
            .index_entry(
                context,
                CatalogType::TableMacro,
                "__search_layered_bm25_non_pattern",
            )?
            .is_some();
    if !current_format {
        return Err(Error::invalid_input(
            "create_fts_boolean_query_macros requires an FTS index using the current layered index format; drop \
             and recreate the index with layered_search=true",
        ));
    }
    builder::structured_query_macros(&table.index_names())
}
