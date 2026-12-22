//! The names of an index's schema, tables and triggers, and SQL that several templates share
//! (`fts_index_common.cpp`).

use roastedduck_common::{ByteString, Result, byte_format};

use super::template::{identifier, render, string};

/// An indexed table and the schema of its index, as names and as SQL.
pub(super) struct IndexNames {
    /// The schema's own name.
    pub schema_name: ByteString,
    /// The schema, qualified by the catalog if one was given.
    pub schema: ByteString,
    /// The indexed table.
    pub table: ByteString,
}

impl IndexNames {
    pub fn new(catalog: &[u8], schema: &[u8], table: &[u8]) -> Self {
        let schema_name = byte_format!("fts_{schema}_{table}");
        let qualified = |names: &[&[u8]]| {
            let parts: Vec<_> = Some(catalog)
                .filter(|catalog| !catalog.is_empty())
                .into_iter()
                .chain(names.iter().copied())
                .map(identifier)
                .collect();
            ByteString::join(&parts, b".")
        };
        Self {
            schema: qualified(&[&schema_name]),
            table: qualified(&[schema, table]),
            schema_name,
        }
    }

    /// A temporary table used while the index is built.
    pub fn build_table(&self, contents: &str) -> ByteString {
        identifier(&byte_format!("__fts_build_{contents}_{}", self.schema_name))
    }

    /// An ordinary index on one of the index's tables.
    pub fn table_index(&self, suffix: &str) -> ByteString {
        identifier(&byte_format!("__fts_{}_{suffix}", self.schema_name))
    }

    /// The trigger `suffix` of the indexed table. Triggers of a table run in the order of their names.
    pub fn trigger(&self, suffix: &str) -> ByteString {
        identifier(&byte_format!("__fts_{}_{suffix}", self.schema_name))
    }

    /// The statements that drop every trigger any version of an index may have made.
    pub fn drop_triggers(&self) -> ByteString {
        let statements: Vec<_> = TRIGGERS
            .iter()
            .map(|suffix| {
                byte_format!(
                    "DROP TRIGGER IF EXISTS {} ON {};",
                    self.trigger(suffix),
                    self.table
                )
            })
            .collect();
        ByteString::join(&statements, b"\n")
    }
}

const TRIGGERS: [&str; 31] = [
    "ai_00_docs",
    "ai_10_dict_insert",
    "ai_20_terms",
    "ai_30_dict_df",
    "ai_40_stats",
    "ai_15_term_stats",
    "ai_16_term_stats_by_len",
    "ai_17_term_grams",
    "ai_18_raw_dict",
    "ai_19_term_prefixes",
    "ai_19_raw_term_grams",
    "ai_35_term_stats_df",
    "ai_36_term_stats_by_len_df",
    "ai_37_raw_dict_df",
    "ad_00_dict_df",
    "ad_10_terms",
    "ad_15_stats",
    "ad_20_docs",
    "ad_30_dict_prune",
    "ai_20_terms_store",
    "ad_10_terms_store",
    "ad_05_raw_dict_df",
    "ad_21_term_prefixes_prune",
    "ad_21_raw_term_grams_prune",
    "ad_22_raw_dict_prune",
    "ad_23_term_stats_df",
    "ad_24_term_stats_by_len_df",
    "ad_25_term_grams_prune",
    "ad_26_term_stats_by_len_prune",
    "ad_27_term_stats_prune",
    // Of indexes from before the statistics were updated by their differences.
    "ad_40_stats",
];

/// What turns the tokens of a text into terms.
pub(super) struct Analyzer {
    pub stemmer: ByteString,
    pub filter_stopwords: bool,
}

/// The columns of a token stream besides `raw_term` and `term`.
#[derive(Clone, Copy)]
pub(super) enum TokenColumns {
    None,
    Position,
    Document,
    DocumentAndPosition,
    TokenPosition,
}

impl TokenColumns {
    const fn sql(self) -> &'static str {
        match self {
            Self::None => "",
            Self::Position => ",\n       tokenized.position",
            Self::Document => ",\n       tokenized.docid,\n       tokenized.fieldid",
            Self::DocumentAndPosition => {
                ",\n       tokenized.docid,\n       tokenized.fieldid,\n       tokenized.position"
            }
            Self::TokenPosition => ",\n       tokenized.token_position",
        }
    }
}

/// The query that stems the rows of `tokenized` and drops the stopwords.
pub(super) fn analyzed_tokens(
    names: &IndexNames,
    analyzer: &Analyzer,
    columns: TokenColumns,
) -> Result<ByteString> {
    let term = if analyzer.stemmer.as_bytes() == b"none" {
        "tokenized.raw_term".into()
    } else {
        byte_format!("stem(tokenized.raw_term, {})", string(&analyzer.stemmer))
    };
    let stopwords = if analyzer.filter_stopwords {
        byte_format!(
            "  AND tokenized.raw_term NOT IN (\n      SELECT sw\n      FROM {}.stopwords\n  )",
            names.schema
        )
    } else {
        ByteString::new()
    };
    render(
        include_str!("sql/index/analyze_token_stream.sql"),
        &[
            ("term_expression", term),
            ("projected_columns", columns.sql().into()),
            ("stopwords_filter", stopwords),
        ],
    )
}

/// A `list_value` with one item per indexed field.
pub(super) fn field_list(fields: usize, item: impl Fn(usize) -> String) -> ByteString {
    let items: Vec<_> = (0..fields).map(item).collect();
    format!("list_value({})", items.join(", ")).into()
}

pub(super) fn field_lengths(fields: usize) -> ByteString {
    field_list(fields, |field| {
        format!("count(*) FILTER (WHERE fieldid = {field})::BIGINT")
    })
}

pub(super) fn zero_field_lengths(fields: usize) -> ByteString {
    field_list(fields, |_| "0::BIGINT".to_owned())
}
