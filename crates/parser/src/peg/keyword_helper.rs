//! Keyword categories (DuckDB's `PEGKeywordHelper`, `DefaultKeywordMaps` and
//! `ParsedGrammarKeywordHelper`, `src/parser/peg/keyword_helper/`): which words are
//! reserved, unreserved, column-name, type-name or type-function keywords, and which can be
//! a column alias without `AS`. The categories are read from the grammar's keyword rules
//! (`ReservedKeyword`, `UnreservedKeyword`, ...), which `inline_grammar.py` generates from
//! `grammar/keywords/*.list`.

use std::collections::BTreeSet;

use roastedduck_common::{Error, Result};

use super::literal_table::{KeywordCategories, LiteralInfo, LiteralTable};
use super::matcher::SuggestionState;
use super::parsed_grammar::ParsedGrammar;
use super::peg_parser::{PegExpression, PegExpressionType};

/// DuckDB's `KeywordCategory`, as `Parser::IsKeyword` reports it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum KeywordCategory {
    Reserved,
    Unreserved,
    TypeFunc,
    ColName,
    TypeName,
    None,
}

/// The keyword sets (DuckDB's `DefaultKeywordMaps`), lowercased.
#[derive(Debug, Default)]
pub struct KeywordMaps {
    pub reserved: BTreeSet<String>,
    pub unreserved: BTreeSet<String>,
    pub colname: BTreeSet<String>,
    pub typefunc: BTreeSet<String>,
    pub typename: BTreeSet<String>,
    pub bare_label: BTreeSet<String>,
}

impl KeywordMaps {
    /// `LookupKeyword`: the categories of `text`.
    pub fn categories(&self, text: &str) -> KeywordCategories {
        let text = text.to_ascii_lowercase();
        let mut flags = KeywordCategories::NONE;
        for (set, flag) in [
            (&self.unreserved, KeywordCategories::UNRESERVED),
            (&self.reserved, KeywordCategories::RESERVED),
            (&self.typefunc, KeywordCategories::TYPE_FUNC),
            (&self.colname, KeywordCategories::COL_NAME),
            (&self.typename, KeywordCategories::TYPE_NAME),
            (&self.bare_label, KeywordCategories::BARE_LABEL),
        ] {
            if set.contains(&text) {
                flags = flags.union(flag);
            }
        }
        flags
    }

    /// `ToLiteralMap`: every keyword of the five categories.
    fn keywords(&self) -> impl Iterator<Item = &String> {
        self.reserved
            .iter()
            .chain(&self.unreserved)
            .chain(&self.colname)
            .chain(&self.typefunc)
            .chain(&self.typename)
    }
}

/// `DefaultKeywordMaps::GetIdentifierMask`: the keyword categories an identifier of the
/// given kind may be spelled as.
pub const fn identifier_mask(ty: SuggestionState) -> KeywordCategories {
    match ty {
        SuggestionState::BareLabel => KeywordCategories::BARE_LABEL,
        SuggestionState::TypeName => KeywordCategories::UNRESERVED.union(KeywordCategories::TYPE_NAME),
        SuggestionState::ScalarFunctionName | SuggestionState::TableFunctionName => {
            KeywordCategories::UNRESERVED.union(KeywordCategories::TYPE_FUNC)
        }
        _ => KeywordCategories::UNRESERVED.union(KeywordCategories::COL_NAME),
    }
}

/// `DefaultKeywordMaps::GetKeywordCategories`: every category of a literal, in reserved,
/// unreserved, type-function, column-name, type-name order.
pub fn keyword_categories(info: LiteralInfo) -> Vec<KeywordCategory> {
    let mut result = Vec::new();
    for (flag, category) in [
        (KeywordCategories::RESERVED, KeywordCategory::Reserved),
        (KeywordCategories::UNRESERVED, KeywordCategory::Unreserved),
        (KeywordCategories::TYPE_FUNC, KeywordCategory::TypeFunc),
        (KeywordCategories::COL_NAME, KeywordCategory::ColName),
        (KeywordCategories::TYPE_NAME, KeywordCategory::TypeName),
    ] {
        if info.has_any_flags(flag) {
            result.push(category);
        }
    }
    result
}

/// The keyword helper of a grammar (DuckDB's `ParsedGrammarKeywordHelper`; the built-in
/// grammar's is also DuckDB's `DuckDBKeywordHelper`).
#[derive(Debug)]
pub struct KeywordHelper {
    pub maps: KeywordMaps,
    pub literal_table: LiteralTable,
}

impl KeywordHelper {
    /// `ParsedGrammarKeywordHelper(grammar)`.
    pub fn new(grammar: &ParsedGrammar) -> Result<Self> {
        let maps = build_keyword_maps(grammar)?;
        let mut literal_table = LiteralTable::default();
        // GrammarLiteralTable: the literals of every rule, then the keywords' categories
        for rule in grammar.rules() {
            register_literals(&mut literal_table, &rule.recipe.expression)?;
        }
        for keyword in maps.keywords() {
            literal_table.register(keyword, maps.categories(keyword))?;
        }
        Ok(Self { maps, literal_table })
    }

    /// `LookupKeyword`.
    pub fn lookup(&self, text: &str) -> LiteralInfo {
        self.literal_table.lookup(text)
    }

    /// `IsKeyword`.
    pub fn is_keyword(&self, text: &str) -> bool {
        self.lookup(text).is_keyword()
    }

    /// `IsGrammarWord`: whether the grammar matches the word literally, keyword or not
    /// (highlighting shows those as keywords). Only words count.
    pub fn is_grammar_word(&self, text: &str) -> bool {
        let Some(first) = text.bytes().next() else {
            return false;
        };
        if !(first.is_ascii_alphabetic() || first == b'_') {
            return false;
        }
        self.lookup(text).literal_id != 0
    }

    /// `GetKeywordCategory`: the first category of `text`.
    pub fn keyword_category(&self, text: &str) -> KeywordCategory {
        keyword_categories(self.lookup(text))
            .first()
            .copied()
            .unwrap_or(KeywordCategory::None)
    }

    /// `KeywordList`: every keyword with its category name (`type_name` keywords are not
    /// listed, as in DuckDB).
    pub fn keyword_list(&self) -> Vec<(String, &'static str)> {
        let mut result = Vec::new();
        for (set, category) in [
            (&self.maps.reserved, "reserved"),
            (&self.maps.unreserved, "unreserved"),
            (&self.maps.typefunc, "type_function"),
            (&self.maps.colname, "column_name"),
        ] {
            result.extend(set.iter().map(|keyword| (keyword.clone(), category)));
        }
        result
    }
}

fn register_literals(table: &mut LiteralTable, expression: &PegExpression) -> Result<()> {
    if expression.ty == PegExpressionType::Literal {
        table.register(&expression.text, KeywordCategories::NONE)?;
    }
    for child in &expression.children {
        register_literals(table, child)?;
    }
    Ok(())
}

/// `ExpressionToKeyword`: the literals of a keyword rule (a choice of literals and
/// references to other keyword rules).
fn expression_to_keyword(
    grammar: &ParsedGrammar,
    root_rule: &str,
    rule_name: &str,
    expression: &PegExpression,
    keywords: &mut BTreeSet<String>,
    active: &mut Vec<String>,
) -> Result<()> {
    match expression.ty {
        PegExpressionType::Literal => {
            keywords.insert(expression.text.to_ascii_lowercase());
        }
        PegExpressionType::Reference => {
            populate_keyword_map(grammar, root_rule, &expression.text, keywords, active)?;
        }
        PegExpressionType::Choice => {
            for child in &expression.children {
                expression_to_keyword(grammar, root_rule, rule_name, child, keywords, active)?;
            }
        }
        _ => {
            return Err(Error::invalid_input(format!(
                "Keyword grammar rule '{root_rule}' contains unsupported token '{}' in rule '{rule_name}'",
                expression.text
            )));
        }
    }
    Ok(())
}

/// `PopulateKeywordMap`.
fn populate_keyword_map(
    grammar: &ParsedGrammar,
    root_rule: &str,
    rule_name: &str,
    keywords: &mut BTreeSet<String>,
    active: &mut Vec<String>,
) -> Result<()> {
    if active.iter().any(|name| name.eq_ignore_ascii_case(rule_name)) {
        return Err(Error::invalid_input(format!(
            "Keyword grammar rule '{root_rule}' contains a recursive reference to rule '{rule_name}'"
        )));
    }
    let Some(rule) = grammar.rule(rule_name) else {
        return Err(Error::invalid_input(format!(
            "No registered data exists for keyword rule '{rule_name}'"
        )));
    };
    if !rule.recipe.parameters.is_empty() {
        return Err(Error::invalid_input(format!(
            "Keyword grammar rule '{root_rule}' references parameterized rule '{rule_name}'"
        )));
    }
    active.push(rule_name.to_owned());
    expression_to_keyword(grammar, root_rule, rule_name, &rule.recipe.expression, keywords, active)?;
    active.pop();
    Ok(())
}

/// `BuildKeywordMaps`.
fn build_keyword_maps(grammar: &ParsedGrammar) -> Result<KeywordMaps> {
    let mut maps = KeywordMaps::default();
    let mapping: [(&str, &mut BTreeSet<String>, bool); 6] = [
        ("ReservedKeyword", &mut maps.reserved, false),
        ("UnreservedKeyword", &mut maps.unreserved, false),
        ("ColumnNameKeyword", &mut maps.colname, false),
        ("TypeFuncKeyword", &mut maps.typefunc, false),
        ("TypeNameKeyword", &mut maps.typename, false),
        // grammars without a bare-label rule only accept non-keywords as bare labels
        ("BareLabelKeyword", &mut maps.bare_label, true),
    ];
    for (rule_name, keywords, optional) in mapping {
        if optional && grammar.rule(rule_name).is_none() {
            continue;
        }
        let mut active = Vec::new();
        populate_keyword_map(grammar, rule_name, rule_name, keywords, &mut active)?;
    }
    for keyword in &maps.bare_label {
        if !maps.unreserved.contains(keyword) && !maps.colname.contains(keyword) {
            return Err(Error::invalid_input(format!(
                "Bare label keyword '{keyword}' is not an unreserved or column-name keyword"
            )));
        }
    }
    Ok(maps)
}
