//! DuckDB 2.0's PEG parser (`src/parser/peg/`), the default parser.
//!
//! - [`tokenizer`]: the PEG tokenizer (`tokenizer/base_tokenizer.cpp` and the parser and
//!   highlight behaviors); [`token_iterator`]: the cursor over its tokens.
//! - [`peg_parser`] reads the grammar text ([`parsed_grammar`], the built-in
//!   `grammar/inlined_grammar.gram`); [`keyword_helper`] and [`literal_table`] derive the
//!   keyword categories and literal ids from it.
//! - [`matcher`] holds the matchers and their factory, [`matcher_stack`] runs them on an
//!   explicit stack with the packrat cache, and [`compiled_grammar`] compiles the built-in
//!   grammar once.
//! - [`parse_result`] is the tree the matchers build and [`transformer`] turns it into
//!   roastedDuck's parse tree (`transformer/transform_*.cpp`).
//!
//! [`parse_query`] is the PEG part of DuckDB's `Parser::ParseQuery`: tokenize the whole
//! query, then match and transform one `TopLevelStatement` at a time.

mod arena;
pub mod compiled_grammar;
pub mod keyword_helper;
pub mod literal_table;
pub mod matcher;
pub mod matcher_stack;
mod packrat;
pub mod parse_result;
pub mod parsed_grammar;
pub mod peg_parser;
pub mod sql_formatter;
pub mod token_iterator;
pub mod tokenizer;
pub mod transformer;

use roastedduck_ast::{SqlStatement, SqlStatementKind};
use roastedduck_common::{Error, Result};

use crate::{ParserOptions, SYNTAX_ERROR};

use self::compiled_grammar::CompiledGrammar;
use self::matcher::MatcherResult;
use self::matcher_stack::{MatchContext, MatchMode};
use self::parse_result::{ParseResultArena, ParseResultKind};
use self::token_iterator::TokenIterator;
use self::tokenizer::{BehaviorKind, MatcherToken, TokenType, TokenizerBehavior, tokenize_input};

/// `ParserException::SyntaxError(query, message, location)`: a parser error tagged
/// `SYNTAX_ERROR`, with the offset (`position`) and the offset and length (`location`) of
/// what it refers to.
pub fn syntax_error(message: String, offset: usize, length: Option<usize>) -> Error {
    Error::parser(message)
        .with_subtype(SYNTAX_ERROR)
        .with_position(Some(offset as u64))
        .with_extra_info("location", format!("[{offset},{}]", length.unwrap_or(0)))
}

/// Tokenizes `query` for the parser (`ParserTokenizerBehavior`).
pub fn tokenize_for_parser(query: &str) -> Result<TokenIterator> {
    let grammar = CompiledGrammar::default_grammar()?;
    let mut behavior = TokenizerBehavior::new(query, BehaviorKind::Parser);
    tokenize_input(&grammar.keyword_helper, &mut behavior)?;
    Ok(TokenIterator::new(behavior.tokens, &grammar.keyword_helper))
}

/// The tokens `Parser::Tokenize` classifies (`HighlightTokenizerBehavior`), without the
/// end-of-input sentinel.
pub fn tokenize_for_highlight(query: &str) -> Result<Vec<MatcherToken>> {
    let grammar = CompiledGrammar::default_grammar()?;
    let mut behavior = TokenizerBehavior::new(query, BehaviorKind::Highlight);
    tokenize_input(&grammar.keyword_helper, &mut behavior)?;
    Ok(behavior
        .tokens
        .into_iter()
        .filter(|token| !matches!(token.ty, TokenType::EndOfInput | TokenType::EndOfInputAutocomplete))
        .collect())
}

/// What `GenerateAutoCompleteSuggestions` (`autocomplete_core.cpp`) finds before asking the
/// catalog: the suggestions of the grammar (or of the tokenizer, inside a string) at the
/// end of the text, the word being completed and where it starts.
#[derive(Debug, Default)]
pub struct AutoCompleteMatch {
    pub suggestions: Vec<matcher::MatcherSuggestion>,
    pub last_word: String,
    pub last_pos: usize,
}

/// The grammar part of `GenerateAutoCompleteSuggestions`: tokenizes `sql` with the
/// autocomplete behavior and, unless the tokenizer already suggests file names, matches the
/// `Program` rule to collect what may follow.
pub fn autocomplete_matches(sql: &str) -> Result<AutoCompleteMatch> {
    let clean_sql = roastedduck_pg_parser::replace_unicode_spaces_keep_offsets(sql);
    let clean_sql = clean_sql.as_deref().unwrap_or(sql);
    let grammar = CompiledGrammar::default_grammar()?;
    let mut behavior = TokenizerBehavior::new(clean_sql, BehaviorKind::Autocomplete);
    if !tokenize_input(&grammar.keyword_helper, &mut behavior)? {
        return Ok(AutoCompleteMatch::default());
    }
    let mut suggestions = Vec::new();
    if behavior.suggest_file_name {
        suggestions.push(matcher::MatcherSuggestion::entries(matcher::SuggestionState::FileName));
    }
    if suggestions.is_empty() {
        let tokens = TokenIterator::new(std::mem::take(&mut behavior.tokens), &grammar.keyword_helper);
        let mut ctx = MatchContext::new(
            &tokens.tokens,
            MatchMode::RecognizeOnly,
            matcher::IdentifierCaseMode::PreserveCase,
            true,
        );
        matcher_stack::execute(grammar, grammar.program_matcher(), &mut ctx, 0)?;
        suggestions = std::mem::take(&mut ctx.suggestions);
    }
    Ok(AutoCompleteMatch {
        suggestions,
        last_word: behavior.last_word,
        last_pos: behavior.last_pos,
    })
}

/// `GenerateTokens` (the autocomplete extension's `sql_tokenize`): the tokens of `sql` as
/// the highlight tokenizer splits them, with the types the grammar gives identifiers
/// (column, table, function, ... names): `(offset, type name, text)`.
pub fn sql_tokenize(sql: &str, options: &ParserOptions) -> Result<Vec<(usize, &'static str, String)>> {
    let grammar = CompiledGrammar::for_options(options)?;
    let mut behavior = TokenizerBehavior::new(sql, BehaviorKind::Highlight);
    tokenize_input(&grammar.keyword_helper, &mut behavior)?;
    let tokens = TokenIterator::new(std::mem::take(&mut behavior.tokens), &grammar.keyword_helper);
    let mut ctx = MatchContext::new(
        &tokens.tokens,
        MatchMode::RecognizeOnly,
        options.identifier_case_mode(),
        false,
    );
    ctx.token_types = Some(tokens.tokens.iter().map(|token| token.ty).collect());
    // the match only annotates the tokens; a query that does not parse keeps the types of the
    // tokenizer from where the match failed
    let _ = matcher_stack::execute(grammar, grammar.program_matcher(), &mut ctx, 0);
    let types = ctx.token_types.take().unwrap_or_default();
    Ok(tokens
        .tokens
        .iter()
        .zip(types)
        .filter(|(_, ty)| !matches!(ty, TokenType::EndOfInput | TokenType::EndOfInputAutocomplete))
        .map(|(token, ty)| (token.offset, ty.name(), token.text.clone()))
        .collect())
}

/// `CheckPEGParserBind` (the autocomplete extension's `check_peg_parser`): an error unless
/// the grammar's `Program` matches every token of `sql`.
pub fn check_peg_parser(sql: &str, options: &ParserOptions) -> Result<()> {
    let clean_sql = roastedduck_pg_parser::replace_unicode_spaces_keep_offsets(sql);
    let clean_sql = clean_sql.as_deref().unwrap_or(sql);
    let tokens = tokenize_for_parser(clean_sql)?;
    if tokens.is_empty() {
        return Ok(());
    }
    let grammar = CompiledGrammar::for_options(options)?;
    let mut ctx = MatchContext::new(
        &tokens.tokens,
        MatchMode::RecognizeOnly,
        options.identifier_case_mode(),
        true,
    );
    let (result, position) = matcher_stack::execute(grammar, grammar.program_matcher(), &mut ctx, 0)?;
    // `+ 1` accounts for the end-of-input sentinel, which the match may not consume.
    if matches!(result, MatcherResult::Success(_)) && position + 1 >= tokens.len() {
        return Ok(());
    }
    let error_token = tokens
        .tokens
        .get(position)
        .filter(|token| !matches!(token.ty, TokenType::EndOfInput | TokenType::EndOfInputAutocomplete))
        .map_or("<eof>", |token| token.text.as_str());
    let token_list: Vec<String> = tokens
        .tokens
        .iter()
        .enumerate()
        .map(|(i, token)| {
            let pad = if i < 10 { " " } else { "" };
            format!("{pad}{i}:{}", token.text)
        })
        .collect();
    Err(Error::binder(format!(
        "Failed to parse query \"{sql}\" - did not consume all tokens (got to token {position} - \
         {error_token})\nTokens:\n{}",
        token_list.join("\n")
    )))
}

/// `PEGTransformerFactory::TransformTopLevelStatement`: matches one
/// `TopLevelStatement <- Statement? (';'+ / EndOfInput)` at the iterator's position and
/// transforms its statement; `None` for a separator-only match.
fn transform_top_level_statement(
    tokens: &mut TokenIterator,
    options: &ParserOptions,
    grammar: &'static CompiledGrammar,
    inline_levels: Option<usize>,
) -> Result<Matched> {
    let mut position = tokens.position();
    let matched = match_top_level_statement(tokens, &mut position, options, grammar, inline_levels);
    tokens.set_position(position)?;
    matched
}

/// Leaves `position` after the statement, unless it is not transformed yet.
fn match_top_level_statement(
    tokens: &TokenIterator,
    position: &mut usize,
    options: &ParserOptions,
    grammar: &'static CompiledGrammar,
    inline_levels: Option<usize>,
) -> Result<Matched> {
    if tokens.current().is_none() {
        return Ok(Matched::Statement(None));
    }
    let start = *position;
    let arena = ParseResultArena::default();
    let mut ctx = MatchContext::new(
        &tokens.tokens,
        MatchMode::BuildParseResult(&arena),
        options.identifier_case_mode(),
        true,
    );
    ctx.max_token_index = start;
    let (result, end) = matcher_stack::execute(grammar, grammar.top_level_statement_matcher(), &mut ctx, start)?;
    let MatcherResult::Success(Some(parse_result)) = result else {
        // a syntax error names the furthest token reached, not the end-of-input sentinel
        let mut error_index = ctx.max_token_index.min(tokens.len().saturating_sub(1));
        if error_index > 0
            && matches!(
                tokens.token(error_index)?.ty,
                TokenType::EndOfInput | TokenType::EndOfInputAutocomplete
            )
        {
            error_index -= 1;
        }
        let token = tokens.token(error_index)?;
        return Err(syntax_error(
            format!("syntax error at or near \"{}\"", token.text),
            token.offset,
            Some(token.length),
        ));
    };
    // The cache of a large statement is as big as its tree, and only the matcher needs it.
    drop(ctx);
    // The transformer recurses along the parse tree (up to `max_expression_depth`): a
    // statement whose tree is deeper than the caller's stack holds is transformed on a
    // stack that fits it.
    let parse_depth = parse_result::tree_depth(parse_result, usize::MAX);
    if inline_levels.is_some_and(|levels| parse_depth > levels) {
        return Ok(Matched::Deep(parse_depth));
    }
    *position = end;
    // child 0: Optional<Statement>; child 1: the bracket list around (';'+ / EndOfInput)
    let list = parse_result.list()?;
    let Some(statement) = list.optional(0)? else {
        return Ok(Matched::Statement(None));
    };
    let terminator = list.list(1)?.choice(0)?;
    let terminator_offset = match &terminator.kind {
        ParseResultKind::Repeat(children) => children.first().and_then(|child| child.offset()),
        _ => None,
    };
    let mut transformer = transformer::PegTransformer::new(*options);
    let mut statement = transformer.transform_top_level(statement)?;
    statement.depth = roastedduck_ast::StatementDepth {
        parse_tree: parse_depth,
        expressions: transformer.deepest_expression,
        set_operation_operands: transformer.widest_set_operation,
        join_tables: transformer.longest_join_chain,
    };
    // `PREPARE` keeps the statement it prepares, which `EXECUTE` binds again.
    if let SqlStatementKind::Prepare(prepare) = &mut statement.kind {
        prepare.statement.depth = statement.depth;
    }
    if let Some(start) = parse_result.offset().or(statement_offset(&list)) {
        let end = terminator_offset.unwrap_or_else(|| tokens.end_offset());
        statement.location = start as u64;
        statement.length = end.saturating_sub(start) as u64;
    }
    Ok(Matched::Statement(Some(Box::new(statement))))
}

/// What matching one top-level statement gave.
enum Matched {
    /// The statement (`None` for a separator only).
    Statement(Option<Box<SqlStatement>>),
    /// The parse tree of the statement is this deep: it is transformed on its own stack.
    Deep(usize),
}

fn statement_offset(list: &parse_result::List<'_>) -> Option<usize> {
    list.optional(0).ok().flatten().and_then(|statement| statement.offset())
}

/// Tokenizes normalized SQL once. The grammar and transformer see the current parser
/// options on each call, including changes made by an earlier SET in this same input.
#[derive(Debug)]
pub struct StatementCursor<'a> {
    query: std::borrow::Cow<'a, str>,
    tokens: TokenIterator,
    offset: usize,
    exhausted: bool,
}

impl<'a> StatementCursor<'a> {
    pub fn new(query: std::borrow::Cow<'a, str>) -> Result<Self> {
        let tokens = tokenize_for_parser(&query)?;
        Ok(Self {
            query,
            tokens,
            offset: 0,
            exhausted: false,
        })
    }

    /// Errors exhaust the cursor. Retrying a parse error must not invalidate a
    /// transaction that the caller started after handling that error.
    pub fn next_statement(&mut self, options: &ParserOptions) -> Result<Option<SqlStatement>> {
        if self.exhausted {
            return Ok(None);
        }
        self.exhausted = true;
        let grammar = CompiledGrammar::for_options(options)?;
        while !self.tokens.at_end() {
            // Matching uses an explicit stack. Only the recursive transformer needs
            // extra space, so retry just this statement when its tree is too deep.
            let levels = roastedduck_common::stack::remaining()
                .unwrap_or(0)
                .saturating_sub(PARSE_STACK_BASE)
                / STACK_PER_PARSE_LEVEL;
            let matched = transform_top_level_statement(&mut self.tokens, options, grammar, Some(levels))?;
            let matched = if let Matched::Deep(depth) = matched {
                let needed = depth
                    .saturating_mul(STACK_PER_PARSE_LEVEL)
                    .saturating_add(PARSE_STACK_BASE);
                roastedduck_common::stack::with_stack(needed, "roastedduck-parse", || {
                    transform_top_level_statement(&mut self.tokens, options, grammar, None)
                })?
            } else {
                matched
            };
            let end = if self.tokens.at_end() {
                self.query.len()
            } else {
                self.tokens.consumed_end_offset()
            };
            let start = std::mem::replace(&mut self.offset, end);
            match matched {
                Matched::Statement(None) => continue,
                Matched::Deep(_) => return Err(Error::internal("a deep statement was not transformed")),
                Matched::Statement(Some(mut statement)) => {
                    self.set_text(&mut statement, start..end);
                    if let SqlStatementKind::Create(info) = &mut statement.kind {
                        statement.query.clone_into(&mut info.sql);
                    }
                    self.exhausted = false;
                    return Ok(Some(*statement));
                }
            }
        }
        Ok(None)
    }

    /// Whether another statement follows, without parsing it (`TokenIterator::HasMoreStatements`).
    pub fn has_more_statements(&self) -> bool {
        !self.exhausted
            && self
                .tokens
                .remaining()
                .iter()
                .take_while(|token| token.ty != TokenType::EndOfInput)
                .any(|token| token.ty != TokenType::Terminator)
    }

    /// The cursor with its own copy of the text.
    pub fn into_owned(self) -> StatementCursor<'static> {
        StatementCursor {
            query: std::borrow::Cow::Owned(self.query.into_owned()),
            tokens: self.tokens,
            offset: self.offset,
            exhausted: self.exhausted,
        }
    }

    /// Skips tokens; returns whether there were any.
    fn skip_while(&mut self, skips: impl Fn(&MatcherToken) -> bool) -> Result<bool> {
        let start = self.tokens.position();
        while self.tokens.current().is_some_and(&skips) {
            self.tokens.set_position(self.tokens.position() + 1)?;
        }
        Ok(self.tokens.position() > start)
    }

    /// Comments before a statement and its terminators belong to it.
    fn set_text(&self, statement: &mut SqlStatement, extent: std::ops::Range<usize>) {
        statement.query = self.query.as_bytes()[extent].into();
        statement.location = 0;
        statement.length = statement.query.len() as u64;
    }

    /// The next statement for a connected database (DuckDB's `PassthroughDialect`): the text
    /// up to the next semicolon, whatever it says. Only `DISCONNECT` is understood here, so
    /// that the client can always get back.
    pub fn next_passthrough_statement(&mut self, options: &ParserOptions) -> Result<Option<SqlStatement>> {
        if self.exhausted {
            return Ok(None);
        }
        if self.skip_while(|token| token.ty == TokenType::Terminator)? {
            self.offset = self.tokens.consumed_end_offset();
        }
        let Some(first) = self.tokens.current().filter(|_| !self.tokens.at_end()) else {
            self.exhausted = true;
            return Ok(None);
        };
        if first.ty == TokenType::Keyword && first.text.eq_ignore_ascii_case("disconnect") {
            return self.next_statement(options);
        }
        self.skip_while(|token| !matches!(token.ty, TokenType::Terminator | TokenType::EndOfInput))?;
        self.skip_while(|token| token.ty == TokenType::Terminator)?;
        let end = if self.tokens.at_end() {
            self.query.len()
        } else {
            self.tokens.consumed_end_offset()
        };
        let start = std::mem::replace(&mut self.offset, end);
        let mut statement = SqlStatement::new(SqlStatementKind::Passthrough);
        self.set_text(&mut statement, start..end);
        Ok(Some(statement))
    }
}

/// The eager PEG API drains the same cursor with fixed options.
pub fn parse_query(query: &str, options: &ParserOptions) -> Result<Vec<SqlStatement>> {
    let mut cursor = StatementCursor::new(query.into())?;
    let mut statements = Vec::new();
    while let Some(statement) = cursor.next_statement(options)? {
        statements.push(statement);
    }
    Ok(statements)
}

/// The parse-tree depth of each statement of `query` (diagnostics and tests: a statement
/// deeper than the caller's stack holds is transformed on a stack of its own).
pub fn statement_tree_depths(query: &str, options: &ParserOptions) -> Result<Vec<usize>> {
    let grammar = CompiledGrammar::for_options(options)?;
    let mut tokens = tokenize_for_parser(query)?;
    let mut depths = Vec::new();
    while tokens.current().is_some() {
        let start = tokens.position();
        let arena = ParseResultArena::default();
        let mut ctx = MatchContext::new(
            &tokens.tokens,
            MatchMode::BuildParseResult(&arena),
            options.identifier_case_mode(),
            true,
        );
        ctx.max_token_index = start;
        let (result, end) =
            matcher_stack::execute(grammar, grammar.top_level_statement_matcher(), &mut ctx, start)?;
        let MatcherResult::Success(Some(parse_result)) = result else {
            return Err(Error::parser("syntax error"));
        };
        depths.push(parse_result::tree_depth(parse_result, usize::MAX));
        tokens.set_position(end)?;
    }
    Ok(depths)
}

/// The stack transforming a statement takes per parse-tree level, at most, and besides.
pub const STACK_PER_PARSE_LEVEL: usize = 4 * 1024;
const PARSE_STACK_BASE: usize = 128 * 1024;
