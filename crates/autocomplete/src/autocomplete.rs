//! SQL completion (DuckDB's `GenerateSuggestions` and `ComputeSuggestions` in
//! `autocomplete_extension.cpp`): the tokens before the cursor run through the grammar,
//! the places where they run out name keywords and kinds of names, the names are read
//! from the catalog, the settings and the file system, and the candidates are ranked
//! against the word being typed.

use std::collections::HashMap;
use std::sync::Arc;

use roastedduck_ast::keyword::write_optionally_quoted_bytes;
use roastedduck_catalog::{Catalog, CatalogEntry, CatalogSet, EntryKind, SchemaEntry};
use roastedduck_common::string_util::{similarity_score, top_n_distances};
use roastedduck_common::{ByteString, Result};
use roastedduck_planner::ClientContext;

use crate::candidates::{AutoCompleteCandidate, CandidateType, SuggestionState};

/// `StringUtil::CharacterIsOperator`.
const fn is_string_util_operator(c: u8) -> bool {
    roastedduck_parser::peg::tokenizer::string_util_is_operator(c)
}

/// The options of a `sql_auto_complete` call (DuckDB's `AutoCompleteParameters`).
#[derive(Clone, Copy, Debug)]
pub struct AutoCompleteParameters {
    pub max_suggestion_count: usize,
    pub max_file_suggestion_count: usize,
    pub max_exact_suggestion_count: usize,
    /// Set once file names are among the candidates.
    pub suggestion_contains_files: bool,
}

impl Default for AutoCompleteParameters {
    fn default() -> Self {
        Self {
            max_suggestion_count: 20,
            max_file_suggestion_count: 1,
            max_exact_suggestion_count: 100,
            suggestion_contains_files: false,
        }
    }
}

/// One completion (DuckDB's `AutoCompleteSuggestion`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AutoCompleteSuggestion {
    pub text: ByteString,
    /// The byte offset in the query the suggestion replaces from.
    pub pos: usize,
    /// The kind of suggestion (`GetSuggestionType`), empty for variables.
    pub suggestion_type: &'static str,
    pub score: usize,
    pub extra_char: Option<char>,
}

/// Where completion candidates come from: the client's catalog and settings, and the
/// pragma functions (which DuckDB keeps in the catalog).
pub struct CompletionSources<'a> {
    pub context: &'a ClientContext,
    pub pragma_names: &'a dyn Fn() -> Vec<String>,
}

impl std::fmt::Debug for CompletionSources<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CompletionSources").finish_non_exhaustive()
    }
}

/// `GetSuggestionType`.
const fn suggestion_type_name(state: SuggestionState) -> &'static str {
    match state {
        SuggestionState::Keyword => "keyword",
        SuggestionState::CatalogName => "catalog",
        SuggestionState::SchemaName => "schema",
        SuggestionState::TableName => "table",
        SuggestionState::TypeName => "type",
        SuggestionState::ColumnName => "column",
        SuggestionState::FileName => "file_name",
        SuggestionState::Directory => "directory",
        SuggestionState::ScalarFunctionName => "scalar_function",
        SuggestionState::TableFunctionName => "table_function",
        SuggestionState::PragmaName => "pragma_function",
        SuggestionState::SettingName => "setting",
        SuggestionState::Variable => "",
    }
}

/// `PreferCaseMatching`: names whose case is meaningful rank lower when it differs.
const fn prefer_case_matching(state: SuggestionState) -> bool {
    matches!(
        state,
        SuggestionState::ScalarFunctionName
            | SuggestionState::TableFunctionName
            | SuggestionState::PragmaName
            | SuggestionState::SettingName
            | SuggestionState::FileName
    )
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    needle.is_empty() || haystack.windows(needle.len()).any(|part| part == needle)
}

/// `ComputeSuggestions`: scores the candidates against `prefix` (the word being typed)
/// and returns the best ones, best first.
fn compute_suggestions(
    mut available: Vec<AutoCompleteCandidate>,
    prefix: &str,
    parameters: &AutoCompleteParameters,
) -> Vec<AutoCompleteSuggestion> {
    const BASE_SCORE: i32 = 10;
    const SUBSTRING_PENALTY: usize = 10;
    let mut scores: Vec<(ByteString, usize)> = Vec::with_capacity(available.len());
    // The first candidate of every (case-insensitive) text.
    let mut matches: HashMap<ByteString, usize> = HashMap::new();
    let lower_prefix = prefix.to_ascii_lowercase();
    let prefix_is_lower = prefix == lower_prefix;
    let prefix_is_upper = prefix == prefix.to_ascii_uppercase();
    for (index, suggestion) in available.iter_mut().enumerate() {
        let mut text = suggestion.candidate.clone();
        if let Some(extra_char) = suggestion.extra_char {
            text.push_bytes(extra_char.to_string());
        }
        let lower_text = text.to_ascii_lowercase();
        if matches.contains_key(&lower_text) {
            continue;
        }
        let mut score = usize::try_from(BASE_SCORE - suggestion.score_bonus).unwrap_or(0);
        let mut match_score = if prefix.is_empty() {
            0
        } else {
            let compared = &text.as_bytes()[..prefix.len().min(text.len())];
            similarity_score(compared, prefix.as_bytes())
        };
        let ty = suggestion.suggestion_type;
        if text.starts_with(b".") {
            if matches!(ty, SuggestionState::Directory | SuggestionState::FileName) {
                score += 1;
            }
        } else if ty == SuggestionState::Directory && score > 0 {
            score -= 1;
        }
        if !contains_bytes(&lower_text, lower_prefix.as_bytes()) {
            score += SUBSTRING_PENALTY;
        } else if prefer_case_matching(ty) && !contains_bytes(&text, prefix.as_bytes()) {
            // A small penalty for not matching the case.
            match_score += 1;
        }
        score += match_score;
        suggestion.score = Some(match_score);
        matches.insert(lower_text, index);
        scores.push((text, score));
    }
    let fuzzy_suggestion_count = if parameters.suggestion_contains_files {
        parameters.max_file_suggestion_count
    } else {
        parameters.max_suggestion_count
    };
    let suggestion_count = parameters.max_exact_suggestion_count.max(fuzzy_suggestion_count);
    let mut results = Vec::new();
    for mut result in top_n_distances(scores, suggestion_count, 999) {
        let lower_result = result.to_ascii_lowercase();
        // Beyond this number, only texts that start with the prefix are suggested.
        if results.len() > fuzzy_suggestion_count && !lower_result.starts_with(lower_prefix.as_bytes()) {
            break;
        }
        let Some(&index) = matches.get(&lower_result) else {
            continue;
        };
        let suggestion = &available[index];
        if suggestion.extra_char.is_some() {
            result = result[..result.len() - 1].into();
        }
        match suggestion.candidate_type {
            CandidateType::Keyword if prefix_is_lower => result = result.to_ascii_lowercase(),
            CandidateType::Keyword if prefix_is_upper => {
                result = result.as_bytes().to_ascii_uppercase().into();
            }
            CandidateType::Identifier => result = write_optionally_quoted_bytes(&result),
            CandidateType::Keyword | CandidateType::Literal => {}
        }
        if let Some(extra_char) = suggestion.extra_char {
            result.push_bytes(extra_char.to_string());
        }
        results.push(AutoCompleteSuggestion {
            text: result,
            pos: suggestion.suggestion_pos,
            suggestion_type: suggestion_type_name(suggestion.suggestion_type),
            score: suggestion.score.unwrap_or(0),
            extra_char: suggestion.extra_char,
        });
    }
    results
}

/// The catalogs `GetAllSchemas` reads: every attached database but the hidden ones.
fn visible_catalogs(context: &ClientContext) -> impl Iterator<Item = &Arc<Catalog>> {
    context
        .catalogs
        .iter()
        .filter(|catalog| !catalog.attach_info().is_some_and(|info| info.hidden))
}

/// `Catalog::GetAllSchemas`: the schemas of every visible catalog, ordered by catalog
/// and schema name, without those of a database another connection replaced.
fn all_schemas(context: &ClientContext) -> Vec<(ByteString, Arc<CatalogEntry>)> {
    let mut schemas: Vec<(ByteString, Arc<CatalogEntry>)> = visible_catalogs(context)
        .filter(|catalog| context.start_transaction(catalog).unwrap_or(false))
        .flat_map(|catalog| {
            catalog
                .schemas()
                .scan(&context.transaction)
                .into_iter()
                .map(|schema| (ByteString::from(&*catalog.name()), schema))
        })
        .collect();
    schemas.sort_by(|(left_catalog, left), (right_catalog, right)| {
        left_catalog
            .cmp(right_catalog)
            .then_with(|| left.name().cmp(right.name()))
    });
    schemas
}

/// The contents of a schema entry.
fn schema_contents(schema: &CatalogEntry) -> Option<&SchemaEntry> {
    match &schema.kind {
        EntryKind::Schema(contents) => Some(contents),
        _ => None,
    }
}

/// The entries of one kind of every schema (`Catalog::GetAllEntries`), `set` picking
/// the schema's catalog set of the kind (`DuckSchemaEntry::GetCatalogSet`).
fn all_entries(context: &ClientContext, set: fn(&SchemaEntry) -> &Arc<CatalogSet>) -> Vec<Arc<CatalogEntry>> {
    all_schemas(context)
        .iter()
        .filter_map(|(_, schema)| schema_contents(schema))
        .flat_map(|contents| set(contents).scan(&context.transaction))
        .collect()
}

/// `GetAllTables`: tables and views (internal ones only for table names), then table
/// functions for table names or scalar functions for column names.
fn all_tables(context: &ClientContext, for_table_names: bool) -> Vec<Arc<CatalogEntry>> {
    let mut result: Vec<Arc<CatalogEntry>> = all_entries(context, |schema| &schema.tables)
        .into_iter()
        .filter(|entry| !entry.internal || for_table_names)
        .collect();
    if for_table_names {
        result.extend(all_entries(context, |schema| &schema.table_functions));
    } else {
        result.extend(all_entries(context, |schema| &schema.functions));
    }
    result
}

/// A candidate that is followed by `extra_char`.
fn with_extra_char(mut candidate: AutoCompleteCandidate, extra_char: char) -> AutoCompleteCandidate {
    candidate.extra_char = Some(extra_char);
    candidate
}

/// `SuggestCatalogName`: every attached database but the hidden ones (`GetAllCatalogs`).
fn suggest_catalog_name(context: &ClientContext) -> Vec<AutoCompleteCandidate> {
    visible_catalogs(context)
        .map(|catalog| {
            with_extra_char(
                AutoCompleteCandidate::identifier(&*catalog.name(), SuggestionState::CatalogName, 0),
                '.',
            )
        })
        .collect()
}

/// `SuggestSchemaName`.
fn suggest_schema_name(context: &ClientContext) -> Vec<AutoCompleteCandidate> {
    all_schemas(context)
        .iter()
        .map(|(_, schema)| {
            with_extra_char(
                AutoCompleteCandidate::identifier(schema.name(), SuggestionState::SchemaName, 0),
                '.',
            )
        })
        .collect()
}

/// `SuggestTableName`: user-defined entries rank first, except table functions (table
/// macros are entries of their own type in DuckDB, so user-defined ones do rank first).
fn suggest_table_name(context: &ClientContext) -> Vec<AutoCompleteCandidate> {
    all_tables(context, true)
        .iter()
        .map(|entry| {
            let is_table_function = matches!(entry.kind, EntryKind::TableFunction(_));
            let bonus = i32::from(!entry.internal && !is_table_function);
            AutoCompleteCandidate::identifier(entry.name(), SuggestionState::TableName, bonus)
        })
        .collect()
}

/// `SuggestType`: the types of every schema (with the builtin types of every `main`
/// schema, DuckDB's `DefaultTypeGenerator`); user-defined types rank first.
fn suggest_type(context: &ClientContext) -> Vec<AutoCompleteCandidate> {
    let mut suggestions = Vec::new();
    for (_, schema) in all_schemas(context) {
        let Some(contents) = schema_contents(&schema) else {
            continue;
        };
        let mut types: Vec<(ByteString, bool)> = contents
            .types
            .scan(&context.transaction)
            .iter()
            .map(|entry| (entry.name().to_owned(), entry.internal))
            .collect();
        if schema.name() == roastedduck_catalog::DEFAULT_SCHEMA {
            types.extend(
                roastedduck_types::builtin_type_names()
                    .filter(|name| roastedduck_types::builtin_type_id(name).is_some())
                    .map(|name| (ByteString::from(name.to_ascii_lowercase()), true)),
            );
        }
        suggestions.extend(types.into_iter().map(|(name, internal)| {
            AutoCompleteCandidate::new(
                name,
                SuggestionState::TypeName,
                i32::from(!internal),
                CandidateType::Keyword,
            )
        }));
    }
    suggestions
}

/// `SuggestColumnName`: the columns of user tables and views, then function names.
fn suggest_column_name(context: &ClientContext) -> Vec<AutoCompleteCandidate> {
    let mut suggestions = Vec::new();
    let column =
        |name: &[u8], bonus: i32| AutoCompleteCandidate::identifier(name, SuggestionState::ColumnName, bonus);
    for entry in all_tables(context, false) {
        match &entry.kind {
            EntryKind::Table(table) => {
                let bonus = if entry.internal { 0 } else { 3 };
                suggestions.extend(table.columns.iter().map(|col| column(&col.name, bonus)));
            }
            EntryKind::View(view) => {
                let bonus = if entry.internal { 0 } else { 3 };
                if let Some(columns) = view.columns.get() {
                    suggestions.extend(
                        columns
                            .names
                            .iter()
                            .enumerate()
                            .map(|(n, name)| column(view.aliases.get(n).unwrap_or(name), bonus)),
                    );
                } else {
                    // Only the aliases.
                    suggestions.extend(view.aliases.iter().map(|alias| column(alias, bonus)));
                }
            }
            _ => {
                if entry.name().first().copied().is_some_and(is_string_util_operator) {
                    continue;
                }
                let bonus = if entry.internal { 0 } else { 2 };
                suggestions.push(column(entry.name(), bonus));
            }
        }
    }
    suggestions
}

/// Candidates of `state` named by `names`.
fn named_candidates(
    names: impl IntoIterator<Item = impl Into<ByteString>>,
    state: SuggestionState,
) -> Vec<AutoCompleteCandidate> {
    names
        .into_iter()
        .map(|name| AutoCompleteCandidate::identifier(name, state, 0))
        .collect()
}

/// `SuggestSettingName`: the options and their aliases.
fn suggest_setting_name(context: &ClientContext) -> Vec<AutoCompleteCandidate> {
    let settings = context
        .function_client
        .settings()
        .map(|settings| settings.settings())
        .unwrap_or_default();
    // `duckdb_settings()` lists every alias as a row of its own.
    let aliases: Vec<String> = settings
        .iter()
        .flat_map(|setting| setting.aliases.iter().cloned())
        .collect();
    let names: Vec<String> = settings
        .into_iter()
        .map(|setting| setting.name)
        .filter(|name| !aliases.contains(name))
        .collect();
    named_candidates(names.into_iter().chain(aliases), SuggestionState::SettingName)
}

/// `KnownExtension`: files of the formats DuckDB reads rank higher.
fn known_extension(file_name: &str) -> bool {
    [".parquet", ".csv", ".tsv", ".csv.gz", ".tsv.gz", ".tbl"]
        .iter()
        .any(|extension| file_name.ends_with(extension))
}

/// Whether `enable_external_access` is on (it is unless the client says otherwise).
fn external_access_enabled(context: &ClientContext) -> bool {
    context
        .function_client
        .settings()
        .and_then(|settings| settings.current_setting("enable_external_access").ok())
        .and_then(|value| value.as_bool())
        .unwrap_or(true)
}

/// `SuggestFileName`: the files and directories next to the typed path. `prefix`
/// becomes the part after the last separator and `last_pos` where that part starts.
fn suggest_file_name(
    context: &ClientContext,
    prefix: &mut String,
    last_pos: &mut usize,
) -> Result<Vec<AutoCompleteCandidate>> {
    if !external_access_enabled(context) {
        // With external access disabled the file system is not searched.
        return Ok(Vec::new());
    }
    let is_path_absolute = prefix.starts_with('/') || prefix.starts_with("file:/");
    let mut search_dir = String::new();
    if let Some(separator) = prefix.rfind(['/', '\\']) {
        prefix[..separator].clone_into(&mut search_dir);
        *prefix = prefix[separator + 1..].to_owned();
        *last_pos += separator + 1;
    }
    let search_dir = if search_dir.is_empty() {
        if is_path_absolute { "/" } else { "." }.to_owned()
    } else {
        roastedduck_function::file_system::expand_path(&search_dir)
    };
    roastedduck_function::file_system::verify_can_access_directory(&search_dir)?;
    let mut result = Vec::new();
    // `LocalFileSystem::ListFiles`: regular files and directories (following links).
    let Ok(entries) = std::fs::read_dir(roastedduck_function::file_system::expand_path(&search_dir)) else {
        return Ok(result);
    };
    for entry in entries.flatten() {
        let file_name = entry.file_name().to_string_lossy().into_owned();
        let Ok(metadata) = std::fs::metadata(entry.path()) else {
            continue;
        };
        let is_dir = metadata.is_dir();
        if !is_dir && !metadata.is_file() {
            continue;
        }
        let mut score = if is_dir && !file_name.starts_with('.') {
            2
        } else {
            0
        };
        if known_extension(&file_name) {
            score = 1;
        }
        let (state, extra_char) = if is_dir {
            (SuggestionState::Directory, '/')
        } else {
            (SuggestionState::FileName, '\'')
        };
        result.push(with_extra_char(
            AutoCompleteCandidate::new(file_name, state, score, CandidateType::Literal),
            extra_char,
        ));
    }
    Ok(result)
}

/// The suggestion state of the parser's PEG matcher as this crate's.
fn suggestion_state(state: roastedduck_parser::peg::matcher::SuggestionState) -> Option<SuggestionState> {
    use roastedduck_parser::peg::matcher::SuggestionState as Peg;
    Some(match state {
        Peg::Keyword => SuggestionState::Keyword,
        Peg::CatalogName => SuggestionState::CatalogName,
        Peg::SchemaName => SuggestionState::SchemaName,
        Peg::TableName => SuggestionState::TableName,
        Peg::TypeName => SuggestionState::TypeName,
        Peg::ColumnName => SuggestionState::ColumnName,
        Peg::FileName => SuggestionState::FileName,
        Peg::Directory => SuggestionState::Directory,
        Peg::ScalarFunctionName => SuggestionState::ScalarFunctionName,
        Peg::TableFunctionName => SuggestionState::TableFunctionName,
        Peg::PragmaName => SuggestionState::PragmaName,
        Peg::SettingName => SuggestionState::SettingName,
        // variables and bare labels have no suggestions
        Peg::Variable | Peg::ReservedVariable => SuggestionState::Variable,
        Peg::BareLabel => return None,
    })
}

/// A keyword candidate of the parser's PEG matcher as this crate's.
fn keyword_candidate(candidate: roastedduck_parser::peg::matcher::AutoCompleteCandidate) -> AutoCompleteCandidate {
    use roastedduck_parser::peg::matcher::CandidateType as Peg;
    AutoCompleteCandidate {
        candidate: candidate.candidate.into(),
        suggestion_type: suggestion_state(candidate.suggestion_type).unwrap_or(SuggestionState::Keyword),
        score_bonus: candidate.score_bonus,
        candidate_type: match candidate.candidate_type {
            Peg::Keyword => CandidateType::Keyword,
            Peg::Identifier => CandidateType::Identifier,
            Peg::Literal => CandidateType::Literal,
        },
        extra_char: candidate.extra_char,
        suggestion_pos: candidate.suggestion_pos,
        score: candidate.score,
    }
}

/// `GenerateAutoCompleteSuggestions` (`autocomplete_core.cpp`): the completions of the end
/// of `sql`, from the suggestions of the 2.0 grammar (`roastedduck_parser::peg`).
pub fn generate_suggestions(
    sources: &CompletionSources<'_>,
    sql: &str,
    parameters: &mut AutoCompleteParameters,
) -> Result<Vec<AutoCompleteSuggestion>> {
    let context = sources.context;
    let matched = roastedduck_parser::peg::autocomplete_matches(sql)?;
    let mut last_word = matched.last_word;
    let mut available = Vec::new();
    for suggestion in matched.suggestions {
        let mut suggestion_pos = matched.last_pos;
        let new_suggestions = if suggestion.ty == roastedduck_parser::peg::matcher::SuggestionState::Keyword {
            vec![keyword_candidate(suggestion.keyword)]
        } else {
            match suggestion_state(suggestion.ty) {
                None | Some(SuggestionState::Keyword | SuggestionState::Variable) => Vec::new(),
                Some(SuggestionState::CatalogName) => suggest_catalog_name(context),
                Some(SuggestionState::SchemaName) => suggest_schema_name(context),
                Some(SuggestionState::TableName) => suggest_table_name(context),
                Some(SuggestionState::ColumnName) => suggest_column_name(context),
                Some(SuggestionState::TypeName) => suggest_type(context),
                Some(SuggestionState::FileName | SuggestionState::Directory) => {
                    if parameters.max_file_suggestion_count > 0 {
                        parameters.suggestion_contains_files = true;
                        suggest_file_name(context, &mut last_word, &mut suggestion_pos)?
                    } else {
                        Vec::new()
                    }
                }
                Some(SuggestionState::ScalarFunctionName) => named_candidates(
                    all_entries(context, |schema| &schema.functions)
                        .iter()
                        .map(|entry| entry.name().to_owned()),
                    SuggestionState::ScalarFunctionName,
                ),
                Some(SuggestionState::TableFunctionName) => named_candidates(
                    all_entries(context, |schema| &schema.table_functions)
                        .iter()
                        .map(|entry| entry.name().to_owned()),
                    SuggestionState::TableFunctionName,
                ),
                Some(SuggestionState::PragmaName) => {
                    named_candidates((sources.pragma_names)(), SuggestionState::PragmaName)
                }
                Some(SuggestionState::SettingName) => suggest_setting_name(context),
            }
        };
        available.extend(new_suggestions.into_iter().map(|mut candidate| {
            if candidate.extra_char.is_none() {
                candidate.extra_char = suggestion.extra_char;
            }
            candidate.suggestion_pos = suggestion_pos;
            candidate
        }));
    }
    Ok(compute_suggestions(available, &last_word, parameters))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keyword(text: &str) -> AutoCompleteCandidate {
        let mut candidate =
            AutoCompleteCandidate::new(text, SuggestionState::Keyword, 0, CandidateType::Keyword);
        candidate.extra_char = Some(' ');
        candidate
    }

    #[test]
    fn keywords_follow_the_prefix_case() {
        let parameters = AutoCompleteParameters::default();
        let results = compute_suggestions(vec![keyword("SELECT"), keyword("SET")], "sel", &parameters);
        assert_eq!(results[0].text, "select ");
        assert_eq!(results[0].score, 0);
        let results = compute_suggestions(vec![keyword("SELECT")], "Sel", &parameters);
        assert_eq!(results[0].text, "SELECT ");
    }

    #[test]
    fn identifiers_are_quoted_and_deduplicated() {
        let parameters = AutoCompleteParameters::default();
        let candidates = vec![
            AutoCompleteCandidate::identifier("My Table", SuggestionState::TableName, 1),
            AutoCompleteCandidate::identifier("my table", SuggestionState::TableName, 0),
        ];
        let results = compute_suggestions(candidates, "my", &parameters);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].text, "\"My Table\"");
        assert_eq!(results[0].suggestion_type, "table");
    }
}
