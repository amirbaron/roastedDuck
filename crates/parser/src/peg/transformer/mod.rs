//! The PEG transformer (DuckDB's `PEGTransformer` and `PEGTransformerFactory`,
//! `src/parser/peg/transformer/`): the parse tree the grammar matcher builds is turned into
//! DuckDB's parse tree. It is the default parser; the 1.5 Postgres-derived parser stays as the
//! `legacy_parser` extension.
//!
//! DuckDB registers one transform function per grammar rule, by rule name, and
//! `Transform<T>(parse_result)` runs the function of the rule the parse result was
//! matched by, expecting a result of type `T`. Here every transform function is a
//! method of [`PegTransformer`] named after DuckDB's (`TransformSelectStatement` is
//! `transform_select_statement`), in a module named after DuckDB's file
//! (`transform_select.cpp` is `select`), and [`rules`] lists, per result type, the rules
//! and their methods; [`PegTransformer::transform`] dispatches through it.

#![allow(
    clippy::unused_self,
    clippy::unnecessary_wraps,
    reason = "every transform function has the signature the rule dispatch calls, like DuckDB's"
)]

mod nodes;
mod prelude;
mod rules;

mod alter;
mod analyze;
mod attach;
mod call;
mod checkpoint;
mod comment;
mod common;
mod copy;
mod create_index;
mod create_macro;
mod create_schema;
mod create_secret;
mod create_sequence;
mod create_table;
mod create_type;
mod create_view;
mod deallocate;
mod delete;
mod describe;
mod detach;
mod drop;
mod execute;
mod explain;
mod export;
mod expression;
mod external_resource;
mod generic_copy_option;
mod import;
mod indirection;
mod insert;
mod names;
mod literal;
mod load;
mod merge_into;
mod operators;
mod passthrough;
mod pivot;
mod pragma;
mod prepare;
mod select;
mod set;
mod transaction;
mod unsupported;
mod update;
mod use_statement;
mod vacuum;

use roastedduck_ast::{CommonTableExpressionMap, ParsedExpression, SqlStatement, SqlStatementKind, TableRef};
use roastedduck_common::{CaseInsensitiveMap, Error, Result};
use crate::ParserOptions;


use self::nodes::{CreatePivotEntry, WindowExpr};
use super::parse_result::{List, ParseResult, ParseResultKind};

/// How a prepared-statement parameter was written (DuckDB's `PreparedParamType`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PreparedParamType {
    /// `?`
    AutoIncrement,
    /// `$1`
    Positional,
    /// `$name`
    Named,
    /// No parameter seen yet.
    Invalid,
}

/// The state of transforming one statement (DuckDB's `PEGTransformer`).
#[derive(Debug)]
pub(crate) struct PegTransformer {
    pub options: ParserOptions,
    /// Parameter names (and numbers) seen so far, with their indexes, in DuckDB's
    /// iteration order (`named_parameter_map`).
    pub named_parameter_map: crate::hash_order::CiHashMap<u64>,
    /// The highest parameter index used so far (`prepared_statement_parameter_index`).
    pub prepared_statement_parameter_index: u64,
    pub last_param_type: PreparedParamType,
    /// `WINDOW name AS (...)` definitions (`window_clauses`): one scope per SELECT being
    /// transformed, the innermost last.
    pub window_clauses: Vec<CaseInsensitiveMap<WindowExpr, roastedduck_common::ByteString>>,
    /// The enum types `PIVOT`s without `IN` lists need (`pivot_entries`).
    pub pivot_entries: Vec<CreatePivotEntry>,
    /// The CTEs of the enclosing `WITH` clauses, outermost first (`stored_cte_map`).
    pub stored_cte_map: Vec<CommonTableExpressionMap>,
    /// Whether a window definition is being transformed (`in_window_definition`).
    pub in_window_definition: bool,
    /// An upper bound of the depth of the expression trees being transformed
    /// (`expression_depth`): nested expressions and operator-chain links count.
    pub expression_depth: u64,
    /// The deepest `expression_depth` reached (the statement's `StatementDepth::expressions`).
    pub deepest_expression: u64,
    /// The most operands of one set operation (`StatementDepth::set_operation_operands`).
    pub widest_set_operation: usize,
    /// The most tables of one join chain (`StatementDepth::join_tables`).
    pub longest_join_chain: usize,
    /// The length of the source each expression location (by offset) was taken from:
    /// 2.0's `query_location_length`, which roastedDuck's 1.5-shaped expressions do not
    /// carry, for the `location` of positioned errors.
    pub location_lengths: std::collections::HashMap<u64, u64>,
}

/// A value transform rules produce (the `T` of DuckDB's `PEGTransformer::Transform<T>`).
/// A transform function (DuckDB's `PEGTransformerFactory::Transform*` functions).
pub(crate) type TransformFunction<T> = fn(&mut PegTransformer, &ParseResult) -> Result<T>;

pub(crate) trait TransformResult: Sized {
    /// The transform function of `rule`, if that rule produces `Self`. A function
    /// pointer rather than a call: the transform functions recurse through
    /// [`PegTransformer::transform`], and inlining them all into one dispatching frame
    /// would make every level of a deeply nested query that large.
    fn transform_function(rule: &str) -> Option<TransformFunction<Self>>;

    /// `SetResultLocation`: expressions and table refs without a location get the
    /// position of the parse result; true when an expression got it now.
    fn set_location(&mut self, _offset: Option<usize>, _length: Option<usize>) -> bool {
        false
    }
}

/// A value enum rules stand for (the `T` of DuckDB's `PEGTransformer::TransformEnum<T>`).
pub(crate) trait TransformEnum: Sized {
    /// The value of the enum rule `rule` (`RegisterEnum`), if it stands for a `Self`.
    fn from_rule(rule: &str) -> Option<Self>;
}

/// `SetResultLocation` of expressions; true when the expression got its location now.
fn set_expression_location(
    expression: &mut ParsedExpression,
    offset: Option<usize>,
    length: Option<usize>,
) -> bool {
    if let Some(offset) = offset
        && expression.query_location.is_none()
    {
        expression.query_location = Some(offset as u64);
        expression.query_location_length = length.map_or(0, |length| length as u32);
        return true;
    }
    false
}

/// `SetResultLocation` of table refs.
fn set_table_ref_location(table_ref: &mut TableRef, offset: Option<usize>, length: Option<usize>) -> bool {
    if let Some(offset) = offset
        && table_ref.query_location.is_none()
    {
        table_ref.query_location = Some(offset as u64);
        table_ref.query_location_length = length.map_or(0, |length| length as u32);
    }
    false
}

/// The child a pass-through rule returns: the alternative a choice matched, or the one
/// child of a sequence that has a rule.
fn passthrough_child<'a>(parse_result: &'a ParseResult<'a>) -> Result<&'a ParseResult<'a>> {
    let list = parse_result.list()?;
    let first = list.child(0)?;
    if let ParseResultKind::Choice { result, .. } = &first.kind {
        return Ok(result);
    }
    let mut ruled = list.children.iter().filter(|child| child.rule.is_some());
    match (ruled.next(), ruled.next()) {
        (Some(child), None) => Ok(child),
        _ => Err(Error::internal(format!(
            "Pass-through rule '{}' does not have a single child",
            parse_result.name
        ))),
    }
}

/// `CountChainLinks`: the repeated elements directly in a rule's match.
fn count_chain_links(parse_result: &ParseResult) -> u64 {
    match &parse_result.kind {
        ParseResultKind::Repeat(children) => children.len() as u64,
        ParseResultKind::Optional(Some(child)) => count_chain_links(child),
        ParseResultKind::List(children) => children
            .iter()
            .filter(|child| matches!(child.kind, ParseResultKind::Repeat(_) | ParseResultKind::Optional(_)))
            .map(|child| count_chain_links(child))
            .sum(),
        _ => 0,
    }
}

impl PegTransformer {
    /// `ExpressionDepthWeight`: the depth a rule adds while it is transformed.
    fn expression_depth_weight(&self, parse_result: &ParseResult) -> u64 {
        let Some(rule) = parse_result.rule else {
            return 0;
        };
        let Ok(grammar) = crate::peg::compiled_grammar::CompiledGrammar::for_options(&self.options) else {
            return 0;
        };
        match grammar.rule(rule).expression_depth {
            crate::peg::parsed_grammar::ExpressionDepthKind::Nesting => 1,
            crate::peg::parsed_grammar::ExpressionDepthKind::Chain => count_chain_links(parse_result),
            crate::peg::parsed_grammar::ExpressionDepthKind::None => 0,
        }
    }

    /// `EnterExpression`: binding recurses over the expressions, so deep ones are rejected
    /// here already.
    fn enter_expression(&mut self, weight: u64) -> Result<()> {
        self.expression_depth += weight;
        self.deepest_expression = self.deepest_expression.max(self.expression_depth);
        if self.expression_depth > self.options.max_expression_depth {
            self.expression_depth -= weight;
            return Err(Error::parser(format!(
                "Max expression depth limit of {} exceeded. Use \"SET max_expression_depth TO x\" to increase the \
                 maximum expression depth.",
                self.options.max_expression_depth
            )));
        }
        Ok(())
    }
}

impl PegTransformer {
    pub fn new(options: ParserOptions) -> Self {
        Self {
            options,
            named_parameter_map: crate::hash_order::CiHashMap::new(),
            prepared_statement_parameter_index: 0,
            last_param_type: PreparedParamType::Invalid,
            window_clauses: Vec::new(),
            pivot_entries: Vec::new(),
            stored_cte_map: Vec::new(),
            in_window_definition: false,
            expression_depth: 0,
            deepest_expression: 0,
            widest_set_operation: 0,
            longest_join_chain: 0,
            location_lengths: std::collections::HashMap::new(),
        }
    }

    /// `PEGTransformer::Transform<T>`: runs the transform function of the rule
    /// `parse_result` was matched by.
    pub fn transform<T: TransformResult>(&mut self, parse_result: &ParseResult) -> Result<T> {
        if parse_result.rule.is_none() {
            return Err(Error::internal(format!(
                "No registered data exists for rule '{}'",
                parse_result.name
            )));
        }
        let weight = self.expression_depth_weight(parse_result);
        if weight > 0 {
            self.enter_expression(weight)?;
        }
        let result = self.transform_rule(parse_result);
        if weight > 0 {
            self.expression_depth -= weight;
        }
        result
    }

    /// Remembers the length of the parse result an expression took its location from.
    fn record_location_length(&mut self, parse_result: &ParseResult) {
        if let (Some(offset), Some(length)) = (parse_result.offset(), parse_result.length()) {
            self.location_lengths.entry(offset as u64).or_insert(length as u64);
        }
    }

    /// A parser error at the location of `expression` (`ParserException(location, ...)`):
    /// `position` and, when the length is known, `location`.
    pub(crate) fn located_error(&self, error: Error, expression: &ParsedExpression) -> Error {
        let Some(offset) = expression.query_location else {
            return error;
        };
        let error = error.with_position(Some(offset));
        match self.location_lengths.get(&offset) {
            Some(length) => error.with_extra_info("location", format!("[{offset},{length}]")),
            None => error,
        }
    }

    /// The transform of the rule `parse_result` was matched by, with the result located at
    /// the parse result (`SetResultLocation`).
    fn transform_rule<T: TransformResult>(&mut self, parse_result: &ParseResult) -> Result<T> {
        match T::transform_function(parse_result.name) {
            Some(function) => {
                let mut result = function(self, parse_result)?;
                if result.set_location(parse_result.offset(), parse_result.length()) {
                    self.record_location_length(parse_result);
                }
                Ok(result)
            }
            None if passthrough::is_passthrough_rule(parse_result.name) => {
                let child = passthrough_child(parse_result)?;
                let mut result: T = self.transform(child)?;
                if result.set_location(parse_result.offset(), parse_result.length()) {
                    self.record_location_length(parse_result);
                }
                Ok(result)
            }
            None if rules::is_transform_rule(parse_result.name) => Err(Error::internal(format!(
                "Transformer for rule '{}' returned an unexpected type.",
                parse_result.name
            ))),
            None => Err(Error::not_implemented(format!(
                "No transformer function found for rule '{}'",
                parse_result.name
            ))),
        }
    }

    /// `Transform<T>(list, index)`: transforms the child `index` of `list`.
    pub fn transform_child<T: TransformResult>(&mut self, list: List<'_>, index: usize) -> Result<T> {
        let child = list.child(index)?;
        self.transform(child)
    }

    /// `TransformOptional<T>(list, index, target)`: transforms the optional child
    /// `index` of `list`, if it matched.
    pub fn transform_optional<T: TransformResult>(
        &mut self,
        list: List<'_>,
        index: usize,
    ) -> Result<Option<T>> {
        list.optional(index)?
            .map(|child| self.transform(child))
            .transpose()
    }

    /// `PEGTransformer::TransformEnum<T>`: the value the enum rule `parse_result` was
    /// matched by stands for.
    pub fn transform_enum<T: TransformEnum>(parse_result: &ParseResult) -> Result<T> {
        if let Some(value) = T::from_rule(parse_result.name) {
            return Ok(value);
        }
        if rules::is_enum_rule(parse_result.name) {
            return Err(Error::internal(format!(
                "Enum mapping for rule '{}' has an unexpected type.",
                parse_result.name
            )));
        }
        Err(Error::parser(format!(
            "Enum transform failed: could not find mapping for '{}'",
            parse_result.name
        )))
    }

    /// `Transform<T>` of a rule that may be an enum rule: DuckDB 2.0.1 registers the enum
    /// rules (`ShowRule <- 'SHOW'`) as transform functions, so a pass-through rule can lead
    /// to one.
    pub fn transform_enum_value<T: TransformResult + TransformEnum>(
        &mut self,
        parse_result: &ParseResult,
    ) -> Result<T> {
        if let Some(value) = T::from_rule(parse_result.name) {
            return Ok(value);
        }
        if T::transform_function(parse_result.name).is_none()
            && passthrough::is_passthrough_rule(parse_result.name)
        {
            return self.transform_enum_value(passthrough_child(parse_result)?);
        }
        self.transform(parse_result)
    }

    /// `PEGTransformer::Clear`.
    fn clear(&mut self) {
        self.clear_parameters();
        self.pivot_entries.clear();
        self.stored_cte_map.clear();
    }

    /// `PEGTransformer::ClearParameters`.
    pub fn clear_parameters(&mut self) {
        self.prepared_statement_parameter_index = 0;
        self.named_parameter_map.clear();
    }

    /// `PEGTransformer::ParamTypeCheck`: named and positional parameters cannot be
    /// mixed.
    fn param_type_check(last_type: PreparedParamType, new_type: PreparedParamType) -> Result<()> {
        if last_type == PreparedParamType::Invalid {
            return Ok(());
        }
        if (last_type == PreparedParamType::Named) != (new_type == PreparedParamType::Named) {
            return Err(Error::not_implemented(
                "Mixing named and positional parameters is not supported yet",
            ));
        }
        Ok(())
    }

    /// `PEGTransformer::SetParam`.
    pub fn set_param(&mut self, name: &str, index: u64, param_type: PreparedParamType) -> Result<()> {
        Self::param_type_check(self.last_param_type, param_type)?;
        self.last_param_type = param_type;
        self.named_parameter_map.set(name.to_owned(), index);
        Ok(())
    }

    /// `PEGTransformer::GetParam`: the index of the parameter called `name`, if known.
    pub fn get_param(&self, name: &str, param_type: PreparedParamType) -> Result<Option<u64>> {
        Self::param_type_check(self.last_param_type, param_type)?;
        Ok(self.named_parameter_map.get(name).copied())
    }

    /// `PEGTransformer::ExtractCTEsRecursive`: copies of the CTEs of the enclosing `WITH`
    /// clauses, innermost first; a name defined twice keeps its innermost definition.
    pub fn extract_ctes_recursive(&self, cte_map: &mut CommonTableExpressionMap) {
        for scope in self.stored_cte_map.iter().rev() {
            for (name, info) in scope.map.iter() {
                if !cte_map.map.contains_key(name) {
                    cte_map.map.insert(name, info.clone());
                }
            }
        }
    }

    /// `PEGTransformer::GetWindowClause`: a copy of the named window `name`.
    pub fn get_window_clause(&self, name: &str) -> Result<WindowExpr> {
        self.window_clauses
            .last()
            .and_then(|windows| windows.get(name))
            .cloned()
            .ok_or_else(|| {
                Error::parser(roastedduck_common::byte_format!(
                    "window {} does not exist",
                    roastedduck_types::identifier::write_quoted_bytes(name.as_bytes(), b'"')
                ))
            })
    }

    /// `PEGTransformer::PivotEntryCheck`: CREATE VIEW / MACRO cannot use a PIVOT that
    /// reads its values from the data.
    pub fn pivot_entry_check(&self, kind: &str) -> Result<()> {
        if let Some(entry) = self.pivot_entries.first() {
            return Err(Error::parser(format!(
                "PIVOT statements with pivot elements extracted from the data cannot be used in {kind}s.\nIn order \
                 to use PIVOT in a {kind} the PIVOT values must be manually specified, e.g.:\nPIVOT ... ON {} IN \
                 (val1, val2, ...)",
                entry.column
            )));
        }
        Ok(())
    }

    /// `TransformStatement`: the statement, with the prepared-statement parameters.
    fn transform_statement(&mut self, parse_result: &ParseResult) -> Result<SqlStatement> {
        let list = parse_result.list()?;
        let mut statement: SqlStatement = self.transform(list.choice(0)?)?;
        if !self.named_parameter_map.is_empty() {
            let map: CaseInsensitiveMap<u64, roastedduck_common::ByteString> = self
                .named_parameter_map
                .iter()
                .map(|(name, index)| (roastedduck_common::ByteString::from(name.as_bytes()), *index))
                .collect();
            if let SqlStatementKind::Select(select) = &mut statement.kind {
                select.named_param_map = map.clone();
            }
            statement.named_param_map = map;
        }
        Ok(statement)
    }
}

impl PegTransformer {
    /// `ExtractAndTransformStatement`: the statement of a `TopLevelStatement`, with the
    /// prepared-statement parameters and the `PIVOT` enums it needs.
    pub fn transform_top_level(&mut self, parse_result: &ParseResult) -> Result<SqlStatement> {
        let mut statement: SqlStatement = self.transform(parse_result)?;
        if !self.named_parameter_map.is_empty() {
            let map: CaseInsensitiveMap<u64, roastedduck_common::ByteString> = self
                .named_parameter_map
                .iter()
                .map(|(name, index)| (roastedduck_common::ByteString::from(name.as_bytes()), *index))
                .collect();
            if let SqlStatementKind::Select(select) = &mut statement.kind {
                select.named_param_map = map.clone();
            }
            statement.named_param_map = map;
        }
        if !self.pivot_entries.is_empty() {
            statement = self.create_pivot_statement(statement)?;
        }
        self.clear();
        Ok(statement)
    }
}

// PEG token strings are Unicode text today. Encode them when a rule feeds a native
// AST name field; catalog names must never pass through this text-only transformer.
impl TransformResult for roastedduck_common::ByteString {
    fn transform_function(rule: &str) -> Option<TransformFunction<Self>> {
        if rule == "VersionNumber" {
            Some(PegTransformer::transform_version_number)
        } else {
            String::transform_function(rule).map(|_| encode_token_name as TransformFunction<Self>)
        }
    }
}
fn encode_token_name(
    transformer: &mut PegTransformer,
    result: &ParseResult,
) -> Result<roastedduck_common::ByteString> {
    transformer.transform::<String>(result).map(Into::into)
}
impl TransformResult for Vec<roastedduck_common::ByteString> {
    fn transform_function(rule: &str) -> Option<TransformFunction<Self>> {
        Vec::<String>::transform_function(rule).map(|_| encode_token_names as TransformFunction<Self>)
    }
}
fn encode_token_names(
    transformer: &mut PegTransformer,
    result: &ParseResult,
) -> Result<Vec<roastedduck_common::ByteString>> {
    transformer
        .transform::<Vec<String>>(result)
        .map(|names| names.into_iter().map(Into::into).collect())
}
