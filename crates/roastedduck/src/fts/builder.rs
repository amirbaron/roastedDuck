//! The SQL that builds an index and its search macros (`fts_index_builder.cpp`).

use roastedduck_common::{ByteString, Result, byte_format};

use super::maintenance;
use super::names::{
    Analyzer, IndexNames, TokenColumns, analyzed_tokens, field_lengths, field_list, zero_field_lengths,
};
use super::template::{boolean, identifier, render, string};

const FORMAT_VERSION: &str = "4";
const ANALYZER_VERSION: &str = "1";

pub(super) enum Stopwords {
    None,
    English,
    /// The words of a table, given as SQL.
    Table(ByteString),
}

#[allow(clippy::struct_excessive_bools)] // the options of the PRAGMA
pub(super) struct IndexConfig {
    pub names: IndexNames,
    /// The column that identifies a document.
    pub id: ByteString,
    /// The indexed columns.
    pub columns: Vec<ByteString>,
    pub analyzer: Analyzer,
    pub stopwords: Stopwords,
    pub tokenizer: ByteString,
    pub ignore: ByteString,
    pub strip_accents: bool,
    pub lower: bool,
    pub incremental: bool,
    pub cluster_terms: bool,
    pub layered_search: bool,
    /// Whether to add the macros that read JSON queries.
    pub structured_queries: bool,
}

impl IndexConfig {
    fn schema(&self) -> (&'static str, ByteString) {
        ("fts_schema", self.names.schema.clone())
    }
}

pub(super) fn create(config: &IndexConfig) -> Result<ByteString> {
    let mut parts = vec![
        render(include_str!("sql/index/schema_setup.sql"), &[config.schema()])?,
        stopwords(config)?,
        tokenize_macro(config)?,
        analyze_text_macro(config)?,
        index_tables(config)?,
        index_metadata(config)?,
        match_macro(config)?,
    ];
    if config.layered_search {
        parts.push(layered_sidecars(config)?);
        parts.push(layered_search_macros(config)?);
        if config.structured_queries {
            parts.push(structured_query_macros(&config.names)?);
        }
    }
    if config.incremental {
        parts.push(maintenance::create(config)?);
    }
    Ok(ByteString::join(&parts, b"\n"))
}

fn stopwords(config: &IndexConfig) -> Result<ByteString> {
    match &config.stopwords {
        Stopwords::None => Ok(ByteString::new()),
        // The default list comes from "The SMART system".
        Stopwords::English => render(
            include_str!("sql/index/english_stopwords.sql"),
            &[config.schema()],
        ),
        Stopwords::Table(table) => render(
            include_str!("sql/index/import_stopwords.sql"),
            &[config.schema(), ("stopwords_table", table.clone())],
        ),
    }
}

fn tokenize_macro(config: &IndexConfig) -> Result<ByteString> {
    let mut text = ByteString::from("s::VARCHAR");
    if config.strip_accents {
        text = byte_format!("strip_accents({text})");
    }
    if config.lower {
        text = byte_format!("lower({text})");
    }
    let tokens = if config.tokenizer.as_bytes() == b"opensearch_standard" {
        byte_format!("fts_tokenize_opensearch_standard({text})")
    } else {
        let delimiter = byte_format!("({})|\\s+", config.ignore);
        byte_format!("string_split_regex({text}, {})", string(&delimiter))
    };
    render(
        include_str!("sql/index/tokenize_macro.sql"),
        &[config.schema(), ("token_expression", tokens)],
    )
}

fn analyze_text_macro(config: &IndexConfig) -> Result<ByteString> {
    let tokens = analyzed_tokens(&config.names, &config.analyzer, TokenColumns::Position)?;
    render(
        include_str!("sql/index/analyze_text_macro.sql"),
        &[config.schema(), ("analyzed_tokens", tokens)],
    )
}

/// The average (`avg`) or sum of each field's length over all documents.
fn field_length_statistics(config: &IndexConfig, average: bool) -> ByteString {
    field_list(config.columns.len(), |field| {
        let index = field + 1;
        if average {
            format!("avg(list_extract(docs.field_lens, {index}))::DOUBLE")
        } else {
            format!("coalesce(sum(list_extract(docs.field_lens, {index})), 0)::HUGEINT")
        }
    })
}

fn index_tables(config: &IndexConfig) -> Result<ByteString> {
    let names = &config.names;
    let layered = config.layered_search;
    let terms = names.build_table("terms");
    let dictionary = names.build_table("dict");
    let raw_dictionary = names.build_table("raw_dict");
    let mut field_values = Vec::new();
    let mut tokenized_fields = Vec::new();
    for (field, column) in config.columns.iter().enumerate() {
        field_values.push(byte_format!("({field}, {})", string(column)));
        let template = if layered {
            include_str!("sql/index/tokenize_positional_field.sql")
        } else {
            include_str!("sql/index/tokenize_field.sql")
        };
        tokenized_fields.push(render(
            template,
            &[
                config.schema(),
                ("input_value", identifier(column)),
                ("field_id", field.to_string().into()),
                ("input_table", names.table.clone()),
            ],
        )?);
    }
    let when_layered = |sql: &str| if layered { sql } else { "" }.into();
    let (build_raw_dictionary, raw_dictionary_table, raw_dictionary_join) = if layered {
        (
            render(
                include_str!("sql/index/build_raw_dict.sql"),
                &[
                    ("build_raw_dict_table", raw_dictionary.clone()),
                    ("build_terms_table", terms.clone()),
                    ("build_dict_table", dictionary.clone()),
                ],
            )?,
            render(
                include_str!("sql/index/raw_dict_table.sql"),
                &[config.schema(), ("build_raw_dict_table", raw_dictionary.clone())],
            )?,
            byte_format!(
                "JOIN temp.{raw_dictionary} AS build_raw_dict ON build_raw_dict.raw_term = \
                 build_terms.raw_term AND build_raw_dict.termid = build_dict.termid"
            ),
        )
    } else {
        Default::default()
    };
    let order = match (config.cluster_terms, layered) {
        (false, _) => "",
        (true, false) => "ORDER BY build_dict.termid, build_terms.fieldid, build_terms.docid",
        (true, true) => {
            "ORDER BY build_dict.termid, build_raw_dict.rawtermid, build_terms.fieldid, build_terms.docid"
        }
    };
    let columns = if layered {
        TokenColumns::DocumentAndPosition
    } else {
        TokenColumns::Document
    };
    render(
        include_str!("sql/index/index_tables.sql"),
        &[
            config.schema(),
            ("field_values", ByteString::join(&field_values, b", ")),
            ("build_terms_table", terms),
            ("build_dict_table", dictionary),
            ("build_raw_dict_table", raw_dictionary),
            (
                "union_fields_query",
                ByteString::join(&tokenized_fields, b" UNION ALL "),
            ),
            (
                "analyzed_tokens",
                analyzed_tokens(names, &config.analyzer, columns)?,
            ),
            ("raw_term_output", when_layered("stemmed_stopped.raw_term,")),
            (
                "build_position_output",
                when_layered(",\n       stemmed_stopped.position"),
            ),
            ("field_length_aggregates", field_lengths(config.columns.len())),
            ("input_id", identifier(&config.id)),
            ("zero_field_lengths", zero_field_lengths(config.columns.len())),
            ("input_table", names.table.clone()),
            ("build_raw_dict", build_raw_dictionary),
            ("rawtermid_select", when_layered("build_raw_dict.rawtermid,")),
            (
                "position_select",
                when_layered(",\n       build_terms.position::UINTEGER AS position"),
            ),
            ("raw_dict_join", raw_dictionary_join),
            ("terms_order_by", order.into()),
            ("raw_dict_table", raw_dictionary_table),
            ("average_field_lengths", field_length_statistics(config, true)),
            ("total_field_lengths", field_length_statistics(config, false)),
        ],
    )
}

/// What decides which terms a text has, except for the stopwords, in the form the index's fingerprint is
/// made of.
fn analyzer_config(config: &IndexConfig) -> ByteString {
    let mut result = ByteString::new();
    for (name, value) in [
        ("version", ANALYZER_VERSION.into()),
        ("stemmer", config.analyzer.stemmer.clone()),
        ("tokenizer", config.tokenizer.clone()),
        ("ignore", config.ignore.clone()),
        ("strip_accents", boolean(config.strip_accents)),
        ("lower", boolean(config.lower)),
    ] {
        result.push_bytes(byte_format!("{name}:{}:{value};", value.len()));
    }
    result
}

fn index_metadata(config: &IndexConfig) -> Result<ByteString> {
    let stopwords = match &config.stopwords {
        Stopwords::None => "none".into(),
        Stopwords::English => "english".into(),
        Stopwords::Table(table) => byte_format!("table:{table}"),
    };
    render(
        include_str!("sql/index/index_metadata.sql"),
        &[
            config.schema(),
            ("format_version", FORMAT_VERSION.into()),
            ("analyzer_version", ANALYZER_VERSION.into()),
            ("incremental", boolean(config.incremental)),
            ("cluster_terms", boolean(config.cluster_terms)),
            ("layered_search", boolean(config.layered_search)),
            ("positions", boolean(config.layered_search)),
            ("stemmer", string(&config.analyzer.stemmer)),
            ("stopwords", string(&stopwords)),
            ("tokenizer", string(&config.tokenizer)),
            ("ignore", string(&config.ignore)),
            ("strip_accents", boolean(config.strip_accents)),
            ("lower", boolean(config.lower)),
            ("analyzer_config", string(&analyzer_config(config))),
        ],
    )
}

fn layered_sidecars(config: &IndexConfig) -> Result<ByteString> {
    let index = |suffix| config.names.table_index(suffix);
    render(
        include_str!("sql/index/layered_sidecars.sql"),
        &[
            config.schema(),
            ("term_stats_term_index", index("term_stats_term_idx")),
            ("term_grams_gram_index", index("term_grams_gram_idx")),
            ("term_prefixes_prefix_index", index("term_prefixes_prefix_idx")),
            ("raw_term_grams_gram_index", index("raw_term_grams_gram_idx")),
        ],
    )
}

/// The names of the scoring parameters in the query that `field_scoring_validation` becomes part of.
struct ScoringParameters {
    table: &'static str,
    field_weights: &'static str,
    field_b: &'static str,
    scoring_model: &'static str,
    tie_breaker: &'static str,
    default_b: &'static str,
}

fn field_scoring_validation(
    names: &IndexNames,
    parameters: &ScoringParameters,
    validate_requested_fields: bool,
) -> Result<ByteString> {
    // Checked before the weights because `fields` selects what is searched at all.
    let requested_fields = if validate_requested_fields {
        byte_format!(
            "\n    UNION ALL\n    SELECT 15 AS priority,\n           'fields contains unknown field: ' || field AS message\n    \
             FROM requested_fields\n    WHERE field NOT IN (SELECT field FROM {}.fields)",
            names.schema
        )
    } else {
        ByteString::new()
    };
    render(
        include_str!("sql/query/field_scoring_validation_ctes.sql"),
        &[
            ("fts_schema", names.schema.clone()),
            ("params", parameters.table.into()),
            ("field_weights", parameters.field_weights.into()),
            ("field_b", parameters.field_b.into()),
            ("scoring_model", parameters.scoring_model.into()),
            ("tie_breaker", parameters.tie_breaker.into()),
            ("default_b", parameters.default_b.into()),
            ("requested_fields_validation", requested_fields),
        ],
    )
}

fn field_scoring_config(names: &IndexNames) -> Result<ByteString> {
    let validation = field_scoring_validation(
        names,
        &ScoringParameters {
            table: "params",
            field_weights: "field_weights",
            field_b: "field_b",
            scoring_model: "scoring_model",
            tie_breaker: "tie_breaker",
            default_b: "default_b",
        },
        true,
    )?;
    render(
        include_str!("sql/query/field_scoring_config_ctes.sql"),
        &[
            ("fts_schema", names.schema.clone()),
            ("field_scoring_validation_ctes", validation),
        ],
    )
}

fn field_scoring_scores(names: &IndexNames) -> Result<ByteString> {
    render(
        include_str!("sql/query/field_scoring_score_ctes.sql"),
        &[("fts_schema", names.schema.clone())],
    )
}

fn match_macro(config: &IndexConfig) -> Result<ByteString> {
    let names = &config.names;
    render(
        include_str!("sql/query/match_bm25.sql"),
        &[
            config.schema(),
            (
                "analyzed_tokens",
                analyzed_tokens(names, &config.analyzer, TokenColumns::None)?,
            ),
            ("field_scoring_config_ctes", field_scoring_config(names)?),
            ("field_scoring_score_ctes", field_scoring_scores(names)?),
        ],
    )
}

fn layered_search_macros(config: &IndexConfig) -> Result<ByteString> {
    let names = &config.names;
    // A stopword at the end of a phrase may be the start of a longer word.
    let (is_final_token, final_stopword) = if config.analyzer.filter_stopwords {
        (
            ",\n           generate_subscripts(tokens, 1) = len(tokens) AS is_final_token".into(),
            byte_format!(
                "UNION ALL\n    SELECT tokenized.raw_term AS raw_token,\n           NULL::VARCHAR AS term,\n           \
                 tokenized.token_position\n    FROM tokenized\n    CROSS JOIN params\n    \
                 WHERE params.query_mode = 'phrase_prefix'\n      AND tokenized.is_final_token\n      \
                 AND tokenized.raw_term IN (\n          SELECT sw\n          FROM {}.stopwords\n      )",
                names.schema
            ),
        )
    } else {
        Default::default()
    };
    let search = render(
        include_str!("sql/query/search_layered_bm25.sql"),
        &[
            config.schema(),
            ("is_final_token", is_final_token),
            (
                "analyzed_tokens",
                analyzed_tokens(names, &config.analyzer, TokenColumns::TokenPosition)?,
            ),
            ("phrase_prefix_stopword_token", final_stopword),
            ("field_scoring_config_ctes", field_scoring_config(names)?),
            ("field_scoring_score_ctes", field_scoring_scores(names)?),
        ],
    )?;
    let pattern_search = render(
        include_str!("sql/query/search_layered_pattern.sql"),
        &[
            config.schema(),
            ("field_scoring_config_ctes", field_scoring_config(names)?),
        ],
    )?;
    let dispatch = render(
        include_str!("sql/query/search_layered_bm25_dispatch.sql"),
        &[config.schema()],
    )?;
    let match_macro = render(
        include_str!("sql/query/match_layered_bm25.sql"),
        &[config.schema()],
    )?;
    Ok(ByteString::join(
        &[search, pattern_search, dispatch, match_macro],
        b"\n",
    ))
}

/// The macros that search a layered index with a JSON query.
pub(super) fn structured_query_macros(names: &IndexNames) -> Result<ByteString> {
    let validation = field_scoring_validation(
        names,
        &ScoringParameters {
            table: "query_params",
            field_weights: "scoring_weights",
            field_b: "scoring_field_b",
            scoring_model: "scoring_model",
            tie_breaker: "scoring_tie_breaker",
            default_b: "bm25_b",
        },
        false,
    )?;
    let schema = ("fts_schema", names.schema.clone());
    let search = render(
        include_str!("sql/query/search_layered_bm25_query.sql"),
        &[schema.clone(), ("field_scoring_validation_ctes", validation)],
    )?;
    let match_macro = render(include_str!("sql/query/match_layered_bm25_query.sql"), &[schema])?;
    Ok(ByteString::join(&[search, match_macro], b"\n"))
}
