//! The compiled grammar (DuckDB's `CompiledGrammar`, `src/parser/peg/compiled_grammar.cpp`):
//! the matchers of the built-in grammar, its keyword helper and its rules, compiled once.

use std::collections::HashMap;
use std::num::NonZeroU32;
use std::sync::OnceLock;

use roastedduck_common::{Error, Result};

use super::keyword_helper::KeywordHelper;
use super::matcher::{Matcher, MatcherFactory, MatcherId, Matchers, compute_first_sets};
use super::parsed_grammar::{ExpressionDepthKind, ParsedGrammar};
use super::peg_parser::{PegExpression, PegExpressionType};

/// The id of a rule of the compiled grammar (DuckDB's `PEGRuleId`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct RuleId(NonZeroU32);

impl RuleId {
    fn new(index: usize) -> Self {
        let id = u32::try_from(index + 1).ok().and_then(NonZeroU32::new);
        Self(id.unwrap_or(NonZeroU32::MAX))
    }

    pub const fn index(self) -> usize {
        self.0.get() as usize - 1
    }
}

/// One rule of the compiled grammar (DuckDB's `CompiledGrammarRule`).
#[derive(Clone, Debug)]
pub struct CompiledGrammarRule {
    pub name: &'static str,
    pub collapsible: bool,
    pub suppress_suggestions: bool,
    pub expression_depth: ExpressionDepthKind,
}

/// The compiled grammar.
#[derive(Debug)]
pub struct CompiledGrammar {
    matchers: Matchers,
    pub keyword_helper: KeywordHelper,
    rules: Vec<CompiledGrammarRule>,
    rule_index: HashMap<String, (RuleId, &'static str)>,
    program: MatcherId,
    top_level_statement: MatcherId,
}

/// `CheckReference`: every referenced rule exists.
fn check_reference(grammar: &ParsedGrammar, rule_name: &str, parameters: &HashMap<String, usize>, expression: &PegExpression) -> Result<()> {
    if matches!(expression.ty, PegExpressionType::Reference | PegExpressionType::FunctionCall)
        && !(expression.ty == PegExpressionType::Reference && parameters.contains_key(&expression.text))
        && !expression.text.eq_ignore_ascii_case("EndOfInput")
        && grammar.rule(&expression.text).is_none()
    {
        return Err(Error::invalid_input(format!(
            "Grammar rule '{rule_name}' references missing rule '{}'",
            expression.text
        )));
    }
    for child in &expression.children {
        check_reference(grammar, rule_name, parameters, child)?;
    }
    Ok(())
}

impl CompiledGrammar {
    /// `CompiledGrammar::Create`.
    pub fn create(grammar: &ParsedGrammar) -> Result<Self> {
        for root in ["Program", "TopLevelStatement"] {
            if grammar.rule(root).is_none() {
                return Err(Error::invalid_input(format!(
                    "Grammar is missing required root rule '{root}'"
                )));
            }
        }
        for rule in grammar.rules() {
            check_reference(grammar, &rule.name, &rule.recipe.parameters, &rule.recipe.expression)?;
        }
        let keyword_helper = KeywordHelper::new(grammar)?;
        let mut rules = Vec::with_capacity(grammar.rules().len());
        let mut rule_index = HashMap::with_capacity(grammar.rules().len());
        for rule in grammar.rules() {
            // rule names live as long as the process, like the grammar DuckDB keeps
            let name: &'static str = Box::leak(rule.name.clone().into_boxed_str());
            let id = RuleId::new(rules.len());
            rule_index.insert(rule.name.to_ascii_lowercase(), (id, name));
            rules.push(CompiledGrammarRule {
                name,
                collapsible: rule.collapsible,
                suppress_suggestions: rule.suppress_suggestions,
                expression_depth: rule.expression_depth,
            });
        }
        let mut factory = MatcherFactory::new(grammar, &keyword_helper, &rule_index);
        let program = factory.create_root_matcher("Program")?;
        let top_level_statement = factory
            .matcher("TopLevelStatement")
            .ok_or_else(|| Error::internal("Matcher for rule 'TopLevelStatement' has not been built"))?;
        let mut matchers = std::mem::take(&mut factory.matchers);
        drop(factory);
        compute_first_sets(&mut matchers, program);
        Ok(Self {
            matchers,
            keyword_helper,
            rules,
            rule_index,
            program,
            top_level_statement,
        })
    }

    /// `CompiledGrammar::DefaultGrammar`: the built-in grammar, compiled on first use.
    pub fn default_grammar() -> Result<&'static Self> {
        static GRAMMAR: OnceLock<std::result::Result<CompiledGrammar, String>> = OnceLock::new();
        GRAMMAR
            .get_or_init(|| {
                ParsedGrammar::create_default()
                    .and_then(|grammar| Self::create(&grammar))
                    .map_err(|error| error.to_string())
            })
            .as_ref()
            .map_err(|error| Error::internal(error.clone()))
    }

    /// The shell grammar has its own matchers. The default grammar and the
    /// suggestions of other clients are never modified.
    pub(super) fn for_options(options: &crate::ParserOptions) -> Result<&'static Self> {
        if !options.shell_grammar {
            return Self::default_grammar();
        }
        static SHELL: OnceLock<std::result::Result<CompiledGrammar, String>> = OnceLock::new();
        SHELL
            .get_or_init(|| {
                ParsedGrammar::create_shell()
                    .and_then(|grammar| Self::create(&grammar))
                    .map_err(|error| error.to_string())
            })
            .as_ref()
            .map_err(|error| Error::internal(error.clone()))
    }

    pub fn matcher(&self, id: MatcherId) -> &Matcher {
        self.matchers.get(id)
    }

    pub const fn program_matcher(&self) -> MatcherId {
        self.program
    }

    pub const fn top_level_statement_matcher(&self) -> MatcherId {
        self.top_level_statement
    }

    /// `GetRule(rule_id)`.
    pub fn rule(&self, id: RuleId) -> &CompiledGrammarRule {
        &self.rules[id.index()]
    }

    /// `GetRule(rule_name)`.
    pub fn rule_id(&self, name: &str) -> Option<RuleId> {
        self.rule_index.get(&name.to_ascii_lowercase()).map(|(id, _)| *id)
    }
}
