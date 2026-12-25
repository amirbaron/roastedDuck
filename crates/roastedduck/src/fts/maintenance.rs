//! The triggers that keep an incremental index up to date (`fts_index_maintenance.cpp`).

use roastedduck_common::{ByteString, Result, byte_format};

use super::builder::IndexConfig;
use super::names::{TokenColumns, analyzed_tokens, field_lengths, field_list, zero_field_lengths};
use super::template::{identifier, render, string};

/// Values for a template that creates triggers: each `{{trigger_<suffix>}}` with its name.
type Values = Vec<(&'static str, ByteString)>;

pub(super) fn create(config: &IndexConfig) -> Result<ByteString> {
    let names = &config.names;
    let mut parts = vec![render(
        include_str!("sql/maintenance/incremental_index_setup.sql"),
        &[
            ("index_name", names.table_index("docs_name_idx")),
            ("fts_schema", names.schema.clone()),
        ],
    )?];
    if config.cluster_terms && !config.layered_search {
        parts.push(render(
            include_str!("sql/maintenance/clustered_incremental_index_setup.sql"),
            &[
                ("fts_schema", names.schema.clone()),
                ("terms_storage_table", TERMS_STORAGE_TABLE.into()),
            ],
        )?);
        parts.push(clustered_insert_triggers(config)?);
        parts.push(clustered_delete_triggers(config)?);
    } else {
        parts.push(insert_triggers(config)?);
        parts.push(delete_triggers(config)?);
    }
    Ok(ByteString::join(&parts, b"\n"))
}

/// The rows of a clustered index's terms, which `terms` is a view of.
const TERMS_STORAGE_TABLE: &str = "__terms_storage";

/// The values that all templates with triggers take.
fn common_values(config: &IndexConfig) -> Values {
    vec![
        ("input_table", config.names.table.clone()),
        ("fts_schema", config.names.schema.clone()),
        ("input_id", identifier(&config.id)),
        ("terms_storage_table", TERMS_STORAGE_TABLE.into()),
    ]
}

/// `placeholders` with the names of their triggers; `event` is `ai` for inserts and `ad` for deletes.
fn trigger_values(
    config: &IndexConfig,
    event: &str,
    placeholders: &[&'static str],
) -> impl Iterator<Item = (&'static str, ByteString)> {
    placeholders.iter().map(move |&placeholder| {
        let suffix = placeholder.trim_start_matches("trigger_");
        (placeholder, config.names.trigger(&format!("{event}_{suffix}")))
    })
}

/// Adds or subtracts the lengths of the changed documents.
fn statistics_update(config: &IndexConfig, insert: bool) -> Result<ByteString> {
    let fields = config.columns.len();
    let (operation, changed_rows) = if insert {
        ("+", "fts_new_rows")
    } else {
        ("-", "fts_old_rows")
    };
    let total = |field: usize| {
        format!(
            "list_extract(fts_stats.total_field_lens, {}) {operation} delta.field_len_{field}",
            field + 1
        )
    };
    let average = |field| {
        format!(
            "({})::DOUBLE / (fts_stats.num_docs {operation} delta.num_docs)",
            total(field)
        )
    };
    let deltas: Vec<_> = (0..fields)
        .map(|field| {
            format!(
                "coalesce(sum(list_extract(docs.field_lens, {})), 0)::HUGEINT AS field_len_{field}",
                field + 1
            )
        })
        .collect();
    render(
        include_str!("sql/maintenance/stats_delta_update.sql"),
        &[
            ("fts_schema", config.names.schema.clone()),
            ("operation", operation.into()),
            ("average_field_lengths", field_list(fields, average)),
            (
                "total_field_lengths",
                field_list(fields, |field| format!("({})::HUGEINT", total(field))),
            ),
            (
                "delta_field_lengths",
                deltas.join(",\n                       ").into(),
            ),
            ("transition_table", changed_rows.into()),
            ("input_id", identifier(&config.id)),
        ],
    )
}

/// The queries over inserted rows that several triggers start with.
struct InsertedTokens {
    /// The tokens of the new documents, which are in `fts_new_docs`.
    union_fields: ByteString,
    /// `fts_new_docs` before the rows are in `docs`.
    new_documents: ByteString,
    /// The common table expressions up to the terms, once the rows are in `docs`.
    token_ctes: ByteString,
}

fn inserted_tokens(config: &IndexConfig) -> Result<InsertedTokens> {
    let layered = config.layered_search;
    let mut selected_columns = Vec::new();
    let mut fields = Vec::new();
    for column in &config.columns {
        let name = identifier(column);
        selected_columns.push(byte_format!("fts_new_rows.{name} AS {name}"));
        let template = if layered {
            include_str!("sql/maintenance/tokenize_inserted_positional_field.sql")
        } else {
            include_str!("sql/maintenance/tokenize_inserted_field.sql")
        };
        fields.push(render(
            template,
            &[
                ("fts_schema", config.names.schema.clone()),
                ("input_value", name),
                ("input_value_string", string(column)),
            ],
        )?);
    }
    let union_fields = ByteString::join(&fields, b" UNION ALL ");
    let new_documents = |template| {
        render(
            template,
            &[
                ("fts_schema", config.names.schema.clone()),
                ("input_id", identifier(&config.id)),
                (
                    "input_value_select_list",
                    ByteString::join(&selected_columns, b",\n                   "),
                ),
            ],
        )
    };
    let columns = if layered {
        TokenColumns::DocumentAndPosition
    } else {
        TokenColumns::Document
    };
    let token_ctes = render(
        include_str!("sql/maintenance/layered_insert_token_ctes.sql"),
        &[
            (
                "new_docs_cte",
                new_documents(include_str!("sql/maintenance/insert_token_docs_cte.sql"))?,
            ),
            ("union_fields_query", union_fields.clone()),
            (
                "analyzed_tokens",
                analyzed_tokens(&config.names, &config.analyzer, columns)?,
            ),
        ],
    )?;
    Ok(InsertedTokens {
        new_documents: new_documents(include_str!("sql/maintenance/insert_docs_cte.sql"))?,
        union_fields,
        token_ctes,
    })
}

/// The values of the insert triggers that do not depend on how the terms are stored.
fn insert_values(config: &IndexConfig, tokens: &InsertedTokens) -> Result<Values> {
    let fields = config.columns.len();
    let mut values = common_values(config);
    values.extend([
        ("docs_new_docs_cte", tokens.new_documents.clone()),
        ("union_fields_query", tokens.union_fields.clone()),
        (
            "analyzed_tokens",
            analyzed_tokens(&config.names, &config.analyzer, TokenColumns::Document)?,
        ),
        ("field_length_aggregates", field_lengths(fields)),
        ("zero_field_lengths", zero_field_lengths(fields)),
        ("token_ctes", tokens.token_ctes.clone()),
        ("stats_delta_update", statistics_update(config, true)?),
    ]);
    Ok(values)
}

fn affected_term_ids(config: &IndexConfig, token_ctes: &ByteString) -> Result<ByteString> {
    let terms = render(
        include_str!("sql/maintenance/layered_affected_term_ids.sql"),
        &[("fts_schema", config.names.schema.clone())],
    )?;
    Ok(byte_format!("{token_ctes}{terms}"))
}

fn insert_triggers(config: &IndexConfig) -> Result<ByteString> {
    let tokens = inserted_tokens(config)?;
    let mut values = insert_values(config, &tokens)?;
    values.extend(trigger_values(
        config,
        "ai",
        &[
            "trigger_00_docs",
            "trigger_10_dict_insert",
            "trigger_20_terms",
            "trigger_30_dict_df",
            "trigger_40_stats",
        ],
    ));
    if config.layered_search {
        values.extend([
            (
                "layered_insert_new_terms_triggers",
                layered_new_term_triggers(config, &tokens.token_ctes)?,
            ),
            (
                "layered_insert_df_triggers",
                layered_insert_frequency_triggers(config, &tokens.token_ctes)?,
            ),
            (
                "terms_insert_columns",
                "docid, fieldid, termid, rawtermid, position".into(),
            ),
            (
                "layered_term_select",
                ", rd.rawtermid,\n           ss.position".into(),
            ),
            (
                "raw_dict_join",
                byte_format!(
                    "JOIN {}.raw_dict AS rd ON rd.raw_term = ss.raw_term AND rd.termid = d.termid",
                    config.names.schema
                ),
            ),
            (
                "insert_terms_order_by",
                "ORDER BY d.termid, rd.rawtermid, ss.fieldid, ss.docid".into(),
            ),
        ]);
    } else {
        values.push(("terms_insert_columns", "docid, fieldid, termid".into()));
        values.extend(
            [
                "layered_insert_new_terms_triggers",
                "layered_insert_df_triggers",
                "layered_term_select",
                "raw_dict_join",
                "insert_terms_order_by",
            ]
            .map(|name| (name, ByteString::new())),
        );
    }
    render(include_str!("sql/maintenance/insert_triggers.sql"), &values)
}

fn layered_new_term_triggers(config: &IndexConfig, token_ctes: &ByteString) -> Result<ByteString> {
    let mut values = common_values(config);
    values.push(("token_ctes", token_ctes.clone()));
    values.extend(trigger_values(
        config,
        "ai",
        &[
            "trigger_15_term_stats",
            "trigger_16_term_stats_by_len",
            "trigger_17_term_grams",
            "trigger_18_raw_dict",
            "trigger_19_term_prefixes",
            "trigger_19_raw_term_grams",
        ],
    ));
    render(
        include_str!("sql/maintenance/layered_insert_new_terms.sql"),
        &values,
    )
}

fn layered_insert_frequency_triggers(config: &IndexConfig, token_ctes: &ByteString) -> Result<ByteString> {
    let mut values = common_values(config);
    values.push(("affected_termids", affected_term_ids(config, token_ctes)?));
    values.extend(trigger_values(
        config,
        "ai",
        &[
            "trigger_35_term_stats_df",
            "trigger_36_term_stats_by_len_df",
            "trigger_37_raw_dict_df",
        ],
    ));
    render(include_str!("sql/maintenance/layered_insert_df.sql"), &values)
}

fn clustered_insert_triggers(config: &IndexConfig) -> Result<ByteString> {
    let mut values = insert_values(config, &inserted_tokens(config)?)?;
    values.extend(trigger_values(
        config,
        "ai",
        &[
            "trigger_00_docs",
            "trigger_10_dict_insert",
            "trigger_20_terms_store",
            "trigger_30_dict_df",
            "trigger_40_stats",
        ],
    ));
    render(
        include_str!("sql/maintenance/clustered_insert_triggers.sql"),
        &values,
    )
}

fn delete_triggers(config: &IndexConfig) -> Result<ByteString> {
    let mut values = common_values(config);
    values.push(("stats_delta_update", statistics_update(config, false)?));
    values.extend(trigger_values(
        config,
        "ad",
        &[
            "trigger_00_dict_df",
            "trigger_10_terms",
            "trigger_15_stats",
            "trigger_20_docs",
            "trigger_30_dict_prune",
        ],
    ));
    let (before_terms, after_frequencies) = if config.layered_search {
        let mut before = common_values(config);
        before.extend(trigger_values(config, "ad", &["trigger_05_raw_dict_df"]));
        (
            render(
                include_str!("sql/maintenance/layered_delete_before_terms.sql"),
                &before,
            )?,
            layered_prune_triggers(config)?,
        )
    } else {
        Default::default()
    };
    values.extend([
        ("layered_delete_before_terms_triggers", before_terms),
        ("layered_delete_after_df_triggers", after_frequencies),
    ]);
    render(include_str!("sql/maintenance/delete_triggers.sql"), &values)
}

/// The triggers that update the sidecar tables once the document frequencies are lower.
fn layered_prune_triggers(config: &IndexConfig) -> Result<ByteString> {
    let mut fields = Vec::new();
    for column in &config.columns {
        fields.push(render(
            include_str!("sql/maintenance/tokenize_deleted_field.sql"),
            &[
                ("fts_schema", config.names.schema.clone()),
                ("input_value", identifier(column)),
            ],
        )?);
    }
    let token_ctes = render(
        include_str!("sql/maintenance/delete_token_ctes.sql"),
        &[
            ("union_fields_query", ByteString::join(&fields, b" UNION ALL ")),
            (
                "analyzed_tokens",
                analyzed_tokens(&config.names, &config.analyzer, TokenColumns::None)?,
            ),
        ],
    )?;
    let mut values = common_values(config);
    values.push(("affected_termids", affected_term_ids(config, &token_ctes)?));
    values.extend(trigger_values(
        config,
        "ad",
        &[
            "trigger_21_term_prefixes_prune",
            "trigger_21_raw_term_grams_prune",
            "trigger_22_raw_dict_prune",
            "trigger_23_term_stats_df",
            "trigger_24_term_stats_by_len_df",
            "trigger_25_term_grams_prune",
            "trigger_26_term_stats_by_len_prune",
            "trigger_27_term_stats_prune",
        ],
    ));
    render(
        include_str!("sql/maintenance/layered_delete_after_df.sql"),
        &values,
    )
}

fn clustered_delete_triggers(config: &IndexConfig) -> Result<ByteString> {
    let mut values = common_values(config);
    values.push(("stats_delta_update", statistics_update(config, false)?));
    values.extend(trigger_values(
        config,
        "ad",
        &[
            "trigger_00_dict_df",
            "trigger_10_terms_store",
            "trigger_15_stats",
            "trigger_20_docs",
            "trigger_30_dict_prune",
        ],
    ));
    render(
        include_str!("sql/maintenance/clustered_delete_triggers.sql"),
        &values,
    )
}
