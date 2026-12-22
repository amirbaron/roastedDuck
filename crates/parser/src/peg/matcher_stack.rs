//! Running the matchers (DuckDB's `MatchStack`, `src/parser/peg/matcher_stack.cpp`, with
//! the packrat cache of `parser_packrat.cpp`): matching runs on an explicit stack of
//! frames, so deeply nested input does not grow the native stack.
//!
//! - A **list** matches its children in order on its own copy of the cursor; a
//!   *collapsible* list whose only child with a result has a rule hands out that child's
//!   result instead of a list.
//! - A **choice** tries its alternatives in order (or only the one a keyword choice
//!   selects by the current token's literal), skipping those whose FIRST set cannot match.
//! - An **optional** always succeeds; a **repeat** needs one match.
//! - Matchers of memoized rules store their outcome per position in the packrat cache.
//!
//! The furthest token any matcher consumed (`max_token_index`) positions syntax errors.
//! At an `END_OF_INPUT_AUTOCOMPLETE` token, lists and repeats collect what could follow
//! instead of matching.

use roastedduck_common::Result;

use super::compiled_grammar::CompiledGrammar;
use super::matcher::{
    AtomicInput, IdentifierCaseMode, Matcher, MatcherId, MatcherKind, MatcherResult, MatcherSuggestion,
    SuggestionType, match_atomic,
};
use super::packrat::{PackratCache, PackratEntry};
use super::parse_result::{ParseResult, ParseResultArena, ParseResultKind, ParseResultRef};
use super::tokenizer::{MatcherToken, TokenType};

/// Whether matching builds parse results (DuckDB's `MatchMode`).
#[derive(Clone, Copy, Debug)]
pub enum MatchMode<'t> {
    BuildParseResult(&'t ParseResultArena<'t>),
    RecognizeOnly,
}

/// The shared state of one match (DuckDB's `MatchContext`).
#[derive(Debug)]
pub struct MatchContext<'t> {
    pub tokens: &'t [MatcherToken],
    pub suggestions: Vec<MatcherSuggestion>,
    /// The furthest token index any matcher reached.
    pub max_token_index: usize,
    pub case_mode: IdentifierCaseMode,
    pub mode: MatchMode<'t>,
    /// The packrat cache, if enabled.
    packrat: Option<PackratCache<'t>>,
    /// The token types the identifiers matched assign (`SetPreviousTokenType`), if collected.
    pub token_types: Option<Vec<crate::peg::tokenizer::TokenType>>,
}

impl<'t> MatchContext<'t> {
    pub fn new(
        tokens: &'t [MatcherToken],
        mode: MatchMode<'t>,
        case_mode: IdentifierCaseMode,
        packrat: bool,
    ) -> Self {
        Self {
            tokens,
            suggestions: Vec::new(),
            max_token_index: 0,
            case_mode,
            mode,
            packrat: packrat.then(PackratCache::default),
            token_types: None,
        }
    }

    const fn arena(&self) -> Option<&'t ParseResultArena<'t>> {
        match self.mode {
            MatchMode::BuildParseResult(arena) => Some(arena),
            MatchMode::RecognizeOnly => None,
        }
    }

    fn at_autocomplete_cursor(&self, position: usize) -> bool {
        self.tokens
            .get(position)
            .is_some_and(|token| token.ty == TokenType::EndOfInputAutocomplete)
    }

    fn token(&self, position: usize) -> Option<&MatcherToken> {
        self.tokens.get(position)
    }
}

/// The matchers that added suggestions through a state (`MatchState::added_suggestions`).
type AddedSuggestions = Vec<MatcherId>;

/// `Matcher::AddSuggestion`: a matcher adds its suggestions once per state.
fn add_suggestion(
    grammar: &CompiledGrammar,
    id: MatcherId,
    ctx: &mut MatchContext<'_>,
    added: &mut AddedSuggestions,
) -> SuggestionType {
    if added.contains(&id) {
        return SuggestionType::Mandatory;
    }
    added.push(id);
    add_suggestion_internal(grammar, id, ctx, added)
}

/// `AddSuggestionInternal` of every matcher.
fn add_suggestion_internal(
    grammar: &CompiledGrammar,
    id: MatcherId,
    ctx: &mut MatchContext<'_>,
    added: &mut AddedSuggestions,
) -> SuggestionType {
    let matcher = grammar.matcher(id);
    match &matcher.kind {
        MatcherKind::Keyword { keyword, info, .. } => {
            let mut candidate = super::matcher::AutoCompleteCandidate::new(
                keyword.clone(),
                super::matcher::SuggestionState::Keyword,
                info.score_bonus,
                super::matcher::CandidateType::Keyword,
            );
            candidate.extra_char = info.extra_char;
            ctx.suggestions.push(MatcherSuggestion::keyword(candidate));
            SuggestionType::Mandatory
        }
        MatcherKind::List {
            matchers,
            suppress_suggestions,
        } => {
            if *suppress_suggestions {
                return SuggestionType::Optional;
            }
            for child in matchers.clone() {
                if add_suggestion(grammar, child, ctx, added) == SuggestionType::Mandatory {
                    return SuggestionType::Mandatory;
                }
            }
            SuggestionType::Optional
        }
        MatcherKind::Choice { matchers, .. } => {
            for child in matchers.clone() {
                add_suggestion(grammar, child, ctx, added);
            }
            SuggestionType::Mandatory
        }
        MatcherKind::Optional(child) => {
            add_suggestion(grammar, *child, ctx, added);
            SuggestionType::Optional
        }
        MatcherKind::Repeat(child) => {
            add_suggestion(grammar, *child, ctx, added);
            SuggestionType::Mandatory
        }
        MatcherKind::Identifier { suggestion_type, .. } => {
            ctx.suggestions.push(MatcherSuggestion::entries(*suggestion_type));
            SuggestionType::Mandatory
        }
        _ => SuggestionType::Mandatory,
    }
}

/// The packrat state of a frame (`PackratMatchState`): set when the cache missed.
#[derive(Clone, Copy, Debug, Default)]
struct PackratState {
    token_index_before: Option<usize>,
    max_token_index_before: usize,
}

impl PackratState {
    /// `TryLoadCachedResult`: the cached outcome and end position, if any.
    fn load<'t>(
        matcher: &Matcher,
        ctx: &mut MatchContext<'t>,
        position: usize,
    ) -> (Self, Option<(MatcherResult<'t>, usize)>) {
        let Some(cache) = &ctx.packrat else {
            return (Self::default(), None);
        };
        if !matcher.packrat_memoized {
            return (Self::default(), None);
        }
        if let Some(entry) = cache.get(packrat_key(matcher), position) {
            ctx.max_token_index = ctx.max_token_index.max(entry.max_token_index_seen);
            let result = if entry.success {
                MatcherResult::Success(entry.result)
            } else {
                MatcherResult::Failure
            };
            return (Self::default(), Some((result, entry.token_index_after)));
        }
        (
            Self {
                token_index_before: Some(position),
                max_token_index_before: ctx.max_token_index,
            },
            None,
        )
    }

    /// `StoreResult`.
    fn store<'t>(self, matcher: &Matcher, ctx: &mut MatchContext<'t>, result: MatcherResult<'t>, end: usize) {
        let Some(before) = self.token_index_before else {
            return;
        };
        let max_token_index_seen = self.max_token_index_before.max(ctx.max_token_index);
        if let Some(cache) = &mut ctx.packrat {
            let entry = PackratEntry {
                success: result.is_success(),
                token_index_after: end,
                max_token_index_seen,
                result: match result {
                    MatcherResult::Success(result) => result,
                    MatcherResult::Failure => None,
                },
            };
            cache.insert(packrat_key(matcher), before, entry);
        }
    }
}

/// The cache key of a memoized matcher: its rule.
fn packrat_key(matcher: &Matcher) -> u32 {
    matcher.rule.map_or(u32::MAX, |rule| rule.0)
}

/// The kind-specific state of a frame.
#[derive(Debug)]
enum FrameState {
    List {
        /// The list's cursor (`list_state`).
        position: usize,
        child_index: usize,
        saved_suggestion_size: usize,
        start_offset: Option<usize>,
        added: AddedSuggestions,
    },
    Choice {
        child_index: usize,
        single_child: bool,
        start_offset: Option<usize>,
    },
    Optional {
        start_offset: Option<usize>,
    },
    Repeat {
        /// The repetitions' cursor (`repeat_state`).
        position: usize,
        matched_once: bool,
        start_offset: Option<usize>,
    },
}

/// One frame of the stack (DuckDB's `MatchStackFrame`).
#[derive(Debug)]
struct Frame {
    matcher: MatcherId,
    /// The position of the input state (`state`): where the frame started, moved to the
    /// end of the match on success.
    position: usize,
    packrat: PackratState,
    /// Where the results of its children start on the stack of results.
    first_result: usize,
    state: FrameState,
}

/// What a frame wants next.
enum Step<'t> {
    /// Match `matcher` at `position`.
    Child(MatcherId, usize),
    /// The frame is done: its result and its input state's position.
    Complete(MatcherResult<'t>, usize),
}

/// `MatchStack::Execute`: matches `root` at `position`; returns the result and the
/// position after it (the start position on failure).
pub fn execute<'t>(
    grammar: &CompiledGrammar,
    root: MatcherId,
    ctx: &mut MatchContext<'t>,
    position: usize,
) -> Result<(MatcherResult<'t>, usize)> {
    if let Some(cache) = &mut ctx.packrat {
        cache.start_at(position);
    }
    let matcher = grammar.matcher(root);
    if matcher.is_atomic() {
        return execute_atomic(grammar, root, ctx, position);
    }
    let mut frames: Vec<Frame> = Vec::with_capacity(64);
    // the children that the frames have matched so far
    let mut results: Vec<ParseResultRef<'t>> = Vec::with_capacity(64);
    if let Some(immediate) = push_frame(grammar, root, ctx, position, &mut frames, 0) {
        return Ok(immediate);
    }
    let mut child_result: Option<(MatcherResult<'t>, usize)> = None;
    loop {
        let Some(frame) = frames.last_mut() else {
            return Err(roastedduck_common::Error::internal("match stack completed without a result"));
        };
        let step = resume(grammar, frame, ctx, &mut results, child_result.take())?;
        match step {
            Step::Child(child, child_position) => {
                child_result = invoke_child(grammar, child, ctx, child_position, &mut frames, results.len())?;
            }
            Step::Complete(result, end) => {
                let Some(frame) = frames.pop() else {
                    unreachable!("a frame was just resumed");
                };
                let matcher = grammar.matcher(frame.matcher);
                frame.packrat.store(matcher, ctx, result, end);
                results.truncate(frame.first_result);
                if frames.is_empty() {
                    return Ok((result, end));
                }
                child_result = Some((result, end));
            }
        }
    }
}

/// `ExecuteAtomicMatcher`.
fn execute_atomic<'t>(
    grammar: &CompiledGrammar,
    id: MatcherId,
    ctx: &mut MatchContext<'t>,
    position: usize,
) -> Result<(MatcherResult<'t>, usize)> {
    let matcher = grammar.matcher(id);
    let (packrat, cached) = PackratState::load(matcher, ctx, position);
    if let Some(cached) = cached {
        return Ok(cached);
    }
    let arena = ctx.arena();
    let mut input = AtomicInput {
        tokens: ctx.tokens,
        position,
        max_token_index: &mut ctx.max_token_index,
        arena,
        case_mode: ctx.case_mode,
        token_types: ctx.token_types.as_deref_mut(),
    };
    let result = match_atomic(matcher, &mut input)?;
    let end = if result.is_success() { input.position } else { position };
    packrat.store(matcher, ctx, result, end);
    Ok((result, end))
}

/// Starts matching `child` at `position` for the frame on top: atomic matchers run at
/// once, structural ones that certainly cannot match fail (or, for optionals, match
/// nothing) without a frame, others get a frame unless the packrat cache knows the result.
fn invoke_child<'t>(
    grammar: &CompiledGrammar,
    child: MatcherId,
    ctx: &mut MatchContext<'t>,
    position: usize,
    frames: &mut Vec<Frame>,
    first_result: usize,
) -> Result<Option<(MatcherResult<'t>, usize)>> {
    let matcher = grammar.matcher(child);
    if !matcher.structural && matcher.is_atomic() {
        return execute_atomic(grammar, child, ctx, position).map(Some);
    }
    if let Some(arena) = ctx.arena() {
        let token = ctx.token(position);
        if let MatcherKind::Optional(inner) = matcher.kind
            && matcher.structural
            && !grammar.matcher(inner).first_set.might_match(token)
        {
            let mut result = ParseResult::new(ParseResultKind::Optional(None), None, None);
            result.rule = matcher.rule;
            result.name = matcher.name;
            return Ok(Some((
                MatcherResult::Success(Some(arena.alloc(result))),
                position,
            )));
        }
        if !matcher.first_set.might_match(token) {
            return Ok(Some((MatcherResult::Failure, position)));
        }
    }
    Ok(push_frame(grammar, child, ctx, position, frames, first_result))
}

/// `PushFrame`: a new frame for `id`, or the cached result.
fn push_frame<'t>(
    grammar: &CompiledGrammar,
    id: MatcherId,
    ctx: &mut MatchContext<'t>,
    position: usize,
    frames: &mut Vec<Frame>,
    first_result: usize,
) -> Option<(MatcherResult<'t>, usize)> {
    let matcher = grammar.matcher(id);
    let (packrat, cached) = PackratState::load(matcher, ctx, position);
    if cached.is_some() {
        return cached;
    }
    let start_offset = ctx.token(position).map(|token| token.offset);
    let state = match &matcher.kind {
        MatcherKind::List {
            suppress_suggestions, ..
        } => FrameState::List {
            position,
            child_index: 0,
            saved_suggestion_size: if *suppress_suggestions { ctx.suggestions.len() } else { 0 },
            start_offset,
            added: AddedSuggestions::new(),
        },
        MatcherKind::Choice {
            matchers,
            literal_children,
        } => {
            // a keyword choice only tries the alternative the current token spells
            let selected = literal_children.as_ref().map(|children| {
                let literal_id = ctx.token(position).map_or(0, |token| token.literal.literal_id);
                children
                    .binary_search_by_key(&literal_id, |(literal, _)| *literal)
                    .map_or(matchers.len(), |found| children[found].1)
            });
            FrameState::Choice {
                child_index: selected.unwrap_or(0),
                single_child: selected.is_some(),
                start_offset,
            }
        }
        MatcherKind::Optional(_) => FrameState::Optional { start_offset },
        MatcherKind::Repeat(_) => FrameState::Repeat {
            position,
            matched_once: false,
            start_offset,
        },
        _ => {
            // atomic matchers never get a frame
            return None;
        }
    };
    frames.push(Frame {
        matcher: id,
        position,
        packrat,
        first_result,
        state,
    });
    None
}

/// A result for `matcher` (`AllocateParseResult`): named after its rule, or after `name`
/// when it has none.
fn allocate<'t>(
    arena: Option<&'t ParseResultArena<'t>>,
    matcher: &Matcher,
    kind: impl FnOnce(&'t ParseResultArena<'t>) -> ParseResultKind<'t>,
    offset: Option<usize>,
    name: &'static str,
) -> MatcherResult<'t> {
    let Some(arena) = arena else {
        return MatcherResult::Success(None);
    };
    let mut result = ParseResult::composite(kind(arena), offset);
    result.name = name;
    if let Some(rule) = matcher.rule {
        result.rule = Some(rule);
        result.name = matcher.name;
    }
    MatcherResult::Success(Some(arena.alloc(result)))
}

/// `FindCollapsibleResult`: the only child with a result, if it has a rule of its own.
fn find_collapsible_result<'t>(results: &[ParseResultRef<'t>]) -> Option<ParseResultRef<'t>> {
    let mut collapsible: Option<ParseResultRef<'t>> = None;
    for &child in results {
        // an optional that matched nothing carries no value
        if matches!(child.kind, ParseResultKind::Optional(None)) {
            continue;
        }
        if collapsible.is_some() {
            return None;
        }
        collapsible = Some(child);
    }
    collapsible.filter(|child| child.rule.is_some())
}

/// Resumes the frame on top of the stack with the result of the child it asked for.
#[allow(clippy::too_many_lines, reason = "one state machine per frame kind, like DuckDB's")]
#[allow(clippy::unnecessary_wraps, reason = "the frame kinds share the signature of the fallible steps")]
fn resume<'t>(
    grammar: &CompiledGrammar,
    frame: &mut Frame,
    ctx: &mut MatchContext<'t>,
    results: &mut Vec<ParseResultRef<'t>>,
    child_result: Option<(MatcherResult<'t>, usize)>,
) -> Result<Step<'t>> {
    let matcher = grammar.matcher(frame.matcher);
    let arena = ctx.arena();
    match &mut frame.state {
        FrameState::List {
            position,
            child_index,
            saved_suggestion_size,
            start_offset,
            added,
        } => {
            let MatcherKind::List {
                matchers,
                suppress_suggestions,
            } = &matcher.kind
            else {
                unreachable!("a list frame belongs to a list matcher");
            };
            if let Some((result, end)) = child_result {
                match result {
                    MatcherResult::Failure => {
                        if *suppress_suggestions {
                            ctx.suggestions.truncate(*saved_suggestion_size);
                        }
                        return Ok(Step::Complete(MatcherResult::Failure, frame.position));
                    }
                    MatcherResult::Success(result) => {
                        if let Some(result) = result {
                            results.push(result);
                        }
                        *position = end;
                        *child_index += 1;
                    }
                }
            }
            while *child_index < matchers.len() {
                let child = matchers[*child_index];
                if !ctx.at_autocomplete_cursor(*position) {
                    return Ok(Step::Child(child, *position));
                }
                if *suppress_suggestions {
                    ctx.suggestions.truncate(*saved_suggestion_size);
                    return Ok(Step::Complete(MatcherResult::Failure, frame.position));
                }
                if add_suggestion(grammar, child, ctx, added) == SuggestionType::Optional {
                    *child_index += 1;
                    continue;
                }
                frame.position = *position;
                return Ok(Step::Complete(MatcherResult::Failure, frame.position));
            }
            frame.position = *position;
            // CompleteList
            if *suppress_suggestions {
                ctx.suggestions.truncate(*saved_suggestion_size);
            }
            if matcher.collapsible
                && arena.is_some()
                && let Some(collapsible) = find_collapsible_result(&results[frame.first_result..])
            {
                collapsible.collapsed.set(true);
                return Ok(Step::Complete(MatcherResult::Success(Some(collapsible)), frame.position));
            }
            let children = &results[frame.first_result..];
            let kind =
                |arena: &'t ParseResultArena<'t>| ParseResultKind::List(arena.alloc_children(children));
            Ok(Step::Complete(
                allocate(arena, matcher, kind, *start_offset, matcher.name),
                frame.position,
            ))
        }
        FrameState::Choice {
            child_index,
            single_child,
            start_offset,
        } => {
            let MatcherKind::Choice { matchers, .. } = &matcher.kind else {
                unreachable!("a choice frame belongs to a choice matcher");
            };
            if let Some((result, end)) = child_result {
                match result {
                    MatcherResult::Success(result) => {
                        frame.position = end;
                        return Ok(Step::Complete(
                            match result {
                                Some(result) => {
                                    let name = result.name;
                                    let selected = *child_index;
                                    let kind = |_: &_| ParseResultKind::Choice { result, selected };
                                    allocate(arena, matcher, kind, *start_offset, name)
                                }
                                None => MatcherResult::Success(None),
                            },
                            end,
                        ));
                    }
                    MatcherResult::Failure => {
                        if *single_child {
                            return Ok(Step::Complete(MatcherResult::Failure, frame.position));
                        }
                        *child_index += 1;
                    }
                }
            }
            if !*single_child && arena.is_some() {
                let token = ctx.token(frame.position);
                while *child_index < matchers.len() {
                    let child = grammar.matcher(matchers[*child_index]);
                    if !child.structural || child.first_set.might_match(token) {
                        break;
                    }
                    *child_index += 1;
                }
            }
            if *child_index >= matchers.len() {
                return Ok(Step::Complete(MatcherResult::Failure, frame.position));
            }
            Ok(Step::Child(matchers[*child_index], frame.position))
        }
        FrameState::Optional { start_offset } => {
            let MatcherKind::Optional(child) = matcher.kind else {
                unreachable!("an optional frame belongs to an optional matcher");
            };
            let Some((result, end)) = child_result else {
                return Ok(Step::Child(child, frame.position));
            };
            match result {
                MatcherResult::Failure => Ok(Step::Complete(
                    allocate(arena, matcher, |_| ParseResultKind::Optional(None), None, ""),
                    frame.position,
                )),
                MatcherResult::Success(result) => {
                    frame.position = end;
                    Ok(Step::Complete(
                        match result {
                            Some(result) => {
                                let name = result.name;
                                let kind = |_: &_| ParseResultKind::Optional(Some(result));
                                allocate(arena, matcher, kind, *start_offset, name)
                            }
                            None => MatcherResult::Success(None),
                        },
                        end,
                    ))
                }
            }
        }
        FrameState::Repeat {
            position,
            matched_once,
            start_offset,
        } => {
            let MatcherKind::Repeat(child) = matcher.kind else {
                unreachable!("a repeat frame belongs to a repeat matcher");
            };
            if let Some((result, end)) = child_result {
                match result {
                    MatcherResult::Failure => {
                        if *matched_once {
                            let children = &results[frame.first_result..];
                            let kind = |arena: &'t ParseResultArena<'t>| {
                                ParseResultKind::Repeat(arena.alloc_children(children))
                            };
                            return Ok(Step::Complete(
                                allocate(arena, matcher, kind, *start_offset, ""),
                                frame.position,
                            ));
                        }
                        return Ok(Step::Complete(MatcherResult::Failure, frame.position));
                    }
                    MatcherResult::Success(result) => {
                        *matched_once = true;
                        if let Some(result) = result {
                            results.push(result);
                        }
                        *position = end;
                        frame.position = end;
                        if ctx.at_autocomplete_cursor(*position) {
                            let mut added = AddedSuggestions::new();
                            add_suggestion(grammar, child, ctx, &mut added);
                            let children = &results[frame.first_result..];
                            let kind = |arena: &'t ParseResultArena<'t>| {
                                ParseResultKind::Repeat(arena.alloc_children(children))
                            };
                            return Ok(Step::Complete(
                                allocate(arena, matcher, kind, *start_offset, ""),
                                frame.position,
                            ));
                        }
                    }
                }
            }
            Ok(Step::Child(child, *position))
        }
    }
}
