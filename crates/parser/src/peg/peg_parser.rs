//! The grammar reader (DuckDB's `PEGParser`, `src/parser/peg/peg_parser.cpp`): reads the
//! PEG grammar text into rules, each an expression tree ([`PegExpression`]) over literals,
//! rule references, function calls (`List(D)`, `Parens(D)`), sequences, ordered choices,
//! and the `?`, `+` and `*` postfixes.

use std::collections::HashMap;

use roastedduck_common::{Error, Result};

/// The kind of a grammar expression (DuckDB's `PEGExpression::Type`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PegExpressionType {
    /// A keyword or symbol literal (`'SELECT'`).
    Literal,
    /// A reference to a parameter or another rule.
    Reference,
    /// A function call (`List(...)`) wrapping its argument.
    FunctionCall,
    /// An ordered sequence.
    Sequence,
    /// An ordered choice (`/`).
    Choice,
    /// `child?`
    Optional,
    /// `child+`
    Repeat,
    /// `child*`
    OptionalRepeat,
    /// A regular expression (`[a-z]`, `<...>`), which the matcher does not support.
    Regex,
}

/// One node of a grammar rule (DuckDB's `PEGExpression`).
#[derive(Clone, Debug)]
pub struct PegExpression {
    pub ty: PegExpressionType,
    /// The literal text, the referenced rule or the called function.
    pub text: String,
    pub children: Vec<PegExpression>,
}

impl PegExpression {
    pub const fn new(ty: PegExpressionType) -> Self {
        Self {
            ty,
            text: String::new(),
            children: Vec::new(),
        }
    }

    pub fn with_text(ty: PegExpressionType, text: &str) -> Self {
        Self {
            ty,
            text: text.to_owned(),
            children: Vec::new(),
        }
    }
}

/// One rule (DuckDB's `PEGRule`): its parameters (by name, with their position) and its
/// expression.
#[derive(Clone, Debug)]
pub struct PegRule {
    pub parameters: HashMap<String, usize>,
    pub expression: PegExpression,
}

/// The kinds of grammar tokens (DuckDB's `PEGTokenType`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PegTokenType {
    Literal,
    Reference,
    Operator,
    FunctionCall,
    Regex,
}

#[derive(Clone, Copy, Debug)]
struct PegToken<'g> {
    ty: PegTokenType,
    text: &'g str,
}

/// `IsPEGOperator`.
const fn is_peg_operator(c: u8) -> bool {
    matches!(c, b'/' | b'?' | b'(' | b')' | b'*' | b'+' | b'!')
}

/// `PEGExpressionParser`: builds the expression of one rule from its tokens.
struct ExpressionParser<'a, 'g> {
    tokens: &'a [PegToken<'g>],
    pos: usize,
}

impl ExpressionParser<'_, '_> {
    fn parse(mut self) -> Result<PegExpression> {
        let root = self.parse_choice()?;
        if self.pos != self.tokens.len() {
            return Err(Error::internal("Unexpected trailing tokens in PEG rule"));
        }
        Ok(root)
    }

    fn is_op(&self, op: u8) -> bool {
        self.tokens
            .get(self.pos)
            .is_some_and(|token| token.ty == PegTokenType::Operator && token.text.as_bytes()[0] == op)
    }

    /// `choice := sequence ('/' sequence)*`
    fn parse_choice(&mut self) -> Result<PegExpression> {
        let first = self.parse_sequence()?;
        if !self.is_op(b'/') {
            return Ok(first);
        }
        let mut choice = PegExpression::new(PegExpressionType::Choice);
        choice.children.push(first);
        while self.is_op(b'/') {
            self.pos += 1;
            choice.children.push(self.parse_sequence()?);
        }
        Ok(choice)
    }

    /// `sequence := postfix*`; a sequence of one element is that element.
    fn parse_sequence(&mut self) -> Result<PegExpression> {
        let mut sequence = PegExpression::new(PegExpressionType::Sequence);
        while self.pos < self.tokens.len() && !self.is_op(b'/') && !self.is_op(b')') {
            sequence.children.push(self.parse_postfix()?);
        }
        if sequence.children.len() == 1 {
            return Ok(sequence.children.remove(0));
        }
        Ok(sequence)
    }

    /// `postfix := primary ('?' | '*' | '+')?`
    fn parse_postfix(&mut self) -> Result<PegExpression> {
        let node = self.parse_primary()?;
        let ty = if self.is_op(b'?') {
            PegExpressionType::Optional
        } else if self.is_op(b'*') {
            PegExpressionType::OptionalRepeat
        } else if self.is_op(b'+') {
            PegExpressionType::Repeat
        } else {
            return Ok(node);
        };
        self.pos += 1;
        let mut wrapper = PegExpression::new(ty);
        wrapper.children.push(node);
        Ok(wrapper)
    }

    /// `primary := '(' choice ')' | literal | reference | function_call`; a parenthesized
    /// group that is not a sequence becomes a sequence of one element.
    fn parse_primary(&mut self) -> Result<PegExpression> {
        if self.is_op(b'(') {
            self.pos += 1;
            let inner = self.parse_choice()?;
            if !self.is_op(b')') {
                return Err(Error::internal("Expected closing ')' in PEG rule"));
            }
            self.pos += 1;
            if inner.ty == PegExpressionType::Sequence {
                return Ok(inner);
            }
            let mut group = PegExpression::new(PegExpressionType::Sequence);
            group.children.push(inner);
            return Ok(group);
        }
        if self.is_op(b'!') {
            // negative lookahead is ignored, as in DuckDB
            self.pos += 1;
            return self.parse_primary();
        }
        let Some(token) = self.tokens.get(self.pos).copied() else {
            return Err(Error::internal("Unexpected end of PEG rule tokens"));
        };
        self.pos += 1;
        match token.ty {
            PegTokenType::Literal => Ok(PegExpression::with_text(PegExpressionType::Literal, token.text)),
            PegTokenType::Reference => Ok(PegExpression::with_text(PegExpressionType::Reference, token.text)),
            PegTokenType::FunctionCall => {
                let mut function = PegExpression::with_text(PegExpressionType::FunctionCall, token.text);
                let body = self.parse_choice()?;
                if !self.is_op(b')') {
                    return Err(Error::internal(format!(
                        "Expected closing ')' after function call '{}'",
                        token.text
                    )));
                }
                self.pos += 1;
                function.children.push(body);
                Ok(function)
            }
            PegTokenType::Regex => Ok(PegExpression::with_text(PegExpressionType::Regex, token.text)),
            PegTokenType::Operator => Err(Error::internal("unrecognized peg token type")),
        }
    }
}

/// The parse state of the grammar reader (DuckDB's `PEGParseState`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(clippy::enum_variant_names, reason = "DuckDB's RULE_NAME, RULE_SEPARATOR, RULE_DEFINITION")]
enum ParseState {
    RuleName,
    RuleSeparator,
    RuleDefinition,
}

/// `PEGParser::ParseRules`: the rules of `grammar`, in the order they are defined.
pub fn parse_rules(grammar: &str) -> Result<Vec<(String, PegRule)>> {
    let g = grammar.as_bytes();
    let at = |c: usize| g.get(c).copied().unwrap_or(0);
    let mut rules: Vec<(String, PegRule)> = Vec::new();
    let mut rule_name: &str = "";
    let mut state = ParseState::RuleName;
    let mut bracket_count = 0usize;
    let mut tokens: Vec<PegToken<'_>> = Vec::new();
    let mut parameters: HashMap<String, usize> = HashMap::new();
    let mut in_or_clause = false;
    let add_rule = |rules: &mut Vec<(String, PegRule)>,
                    name: &str,
                    parameters: HashMap<String, usize>,
                    tokens: &[PegToken<'_>]|
     -> Result<()> {
        if rules.iter().any(|(existing, _)| existing.eq_ignore_ascii_case(name)) {
            return Err(Error::internal(format!(
                "Failed to parse grammar - duplicate rule name {name}"
            )));
        }
        let expression = ExpressionParser { tokens, pos: 0 }.parse()?;
        rules.push((name.to_owned(), PegRule { parameters, expression }));
        Ok(())
    };
    let mut c = 0usize;
    while at(c) != 0 {
        if at(c) == b'#' {
            // a comment runs to the end of the line
            while at(c) != 0 && !matches!(at(c), b'\n' | b'\r') {
                c += 1;
            }
            continue;
        }
        if state == ParseState::RuleDefinition
            && matches!(at(c), b'\n' | b'\r')
            && bracket_count == 0
            && !in_or_clause
            && !tokens.is_empty()
        {
            // a newline completes the rule
            add_rule(&mut rules, rule_name, std::mem::take(&mut parameters), &tokens)?;
            tokens.clear();
            rule_name = "";
            state = ParseState::RuleName;
            c += 1;
            continue;
        }
        if super::tokenizer::character_is_space(at(c)) {
            c += 1;
            continue;
        }
        match state {
            ParseState::RuleName => {
                let start = c;
                if at(c) == b'%' {
                    // rules can start with % (%whitespace)
                    c += 1;
                }
                while at(c).is_ascii_alphanumeric() {
                    c += 1;
                }
                if c == start {
                    return Err(Error::internal(format!(
                        "Failed to parse grammar - expected an alpha-numeric rule name (pos {c})"
                    )));
                }
                rule_name = &grammar[start..c];
                tokens.clear();
                parameters.clear();
                state = ParseState::RuleSeparator;
            }
            ParseState::RuleSeparator => {
                if at(c) == b'(' {
                    if !parameters.is_empty() {
                        return Err(Error::internal(format!(
                            "Failed to parse grammar - multiple parameters at position {c}"
                        )));
                    }
                    c += 1;
                    let start = c;
                    while at(c).is_ascii_alphanumeric() {
                        c += 1;
                    }
                    if start == c {
                        return Err(Error::internal(format!(
                            "Failed to parse grammar - expected a parameter at position {c}"
                        )));
                    }
                    let index = parameters.len();
                    parameters.insert(grammar[start..c].to_owned(), index);
                    if at(c) != b')' {
                        return Err(Error::internal(format!(
                            "Failed to parse grammar - expected closing bracket at position {c}"
                        )));
                    }
                    c += 1;
                } else {
                    if at(c) != b'<' || at(c + 1) != b'-' {
                        return Err(Error::internal(format!(
                            "Failed to parse grammar - expected a rule definition (<-) (pos {c})"
                        )));
                    }
                    c += 2;
                    state = ParseState::RuleDefinition;
                }
            }
            ParseState::RuleDefinition => {
                in_or_clause = false;
                if at(c) == b'\'' {
                    c += 1;
                    let start = c;
                    while at(c) != 0 && at(c) != b'\'' {
                        if at(c) == b'\\' {
                            c += 1;
                        }
                        c += 1;
                    }
                    if at(c) == 0 {
                        return Err(Error::internal(format!(
                            "Failed to parse grammar - did not find closing ' (pos {c})"
                        )));
                    }
                    tokens.push(PegToken {
                        ty: PegTokenType::Literal,
                        text: &grammar[start..c],
                    });
                    c += 1;
                    if at(c) == b'i' {
                        return Err(Error::internal(format!(
                            "Failed to parse grammar - unexpected \"i\" found in grammar near rule {rule_name}"
                        )));
                    }
                } else if at(c).is_ascii_alphanumeric() {
                    let start = c;
                    while at(c).is_ascii_alphanumeric() {
                        c += 1;
                    }
                    let text = &grammar[start..c];
                    let ty = if at(c) == b'(' {
                        c += 1;
                        bracket_count += 1;
                        PegTokenType::FunctionCall
                    } else {
                        PegTokenType::Reference
                    };
                    tokens.push(PegToken { ty, text });
                } else if at(c) == b'[' || at(c) == b'<' {
                    let start = c;
                    let final_char = if at(c) == b'[' { b']' } else { b'>' };
                    while at(c) != 0 && at(c) != final_char {
                        if at(c) == b'\\' {
                            c += 1;
                        }
                        if at(c) != 0 {
                            c += 1;
                        }
                    }
                    c += 1;
                    tokens.push(PegToken {
                        ty: PegTokenType::Regex,
                        text: &grammar[start..c.min(grammar.len())],
                    });
                } else if is_peg_operator(at(c)) {
                    match at(c) {
                        b'(' => bracket_count += 1,
                        b')' => {
                            if bracket_count == 0 {
                                return Err(Error::internal(format!(
                                    "Failed to parse grammar - unclosed bracket at position {c} in rule {rule_name}"
                                )));
                            }
                            bracket_count -= 1;
                        }
                        b'/' => in_or_clause = true,
                        _ => {}
                    }
                    tokens.push(PegToken {
                        ty: PegTokenType::Operator,
                        text: &grammar[c..=c],
                    });
                    c += 1;
                } else {
                    return Err(Error::internal(format!(
                        "Unrecognized rule contents in rule {rule_name} (character {})",
                        at(c) as char
                    )));
                }
            }
        }
        if at(c) == 0 {
            break;
        }
    }
    match state {
        ParseState::RuleSeparator => Err(Error::internal(format!(
            "Failed to parse grammar - rule {rule_name} does not have a definition"
        ))),
        ParseState::RuleDefinition => {
            if tokens.is_empty() {
                return Err(Error::internal(format!(
                    "Failed to parse grammar - rule {rule_name} is empty"
                )));
            }
            add_rule(&mut rules, rule_name, parameters, &tokens)?;
            Ok(rules)
        }
        ParseState::RuleName => Ok(rules),
    }
}
