//! The PEG transformer (DuckDB's `PEGTransformer` and `PEGTransformerFactory`,
//! `extension/autocomplete/transformer/`): the parse tree the grammar matcher builds is
//! turned into the same parse tree DuckDB's Postgres transformer produces. With
//! `allow_parser_override_extension` set, it replaces the Postgres parser.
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
mod import;
mod insert;
mod literal;
mod load;
mod merge_into;
mod pivot;
mod pragma;
mod prepare;
mod select;
mod set;
mod transaction;
mod update;
mod use_statement;
mod vacuum;

use roastedduck_ast::{CommonTableExpressionMap, ParsedExpression, SqlStatement, SqlStatementKind, TableRef};
use roastedduck_common::{CaseInsensitiveMap, Error, Result};
use crate::{ParserOptions, SYNTAX_ERROR};


use self::nodes::{CreatePivotEntry, WindowExpr};
use super::parse_result::{List, ParseResult};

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
    /// `WINDOW name AS (...)` definitions (`window_clauses`).
    pub window_clauses: CaseInsensitiveMap<WindowExpr, roastedduck_common::ByteString>,
    /// The enum types `PIVOT`s without `IN` lists need (`pivot_entries`).
    pub pivot_entries: Vec<CreatePivotEntry>,
    /// The CTEs of the enclosing `WITH` clauses, outermost first (`stored_cte_map`).
    pub stored_cte_map: Vec<CommonTableExpressionMap>,
    /// Whether a window definition is being transformed (`in_window_definition`).
    pub in_window_definition: bool,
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
    /// position of the parse result.
    fn set_location(&mut self, _offset: Option<usize>) {}
}

/// A value enum rules stand for (the `T` of DuckDB's `PEGTransformer::TransformEnum<T>`).
pub(crate) trait TransformEnum: Sized {
    /// The value of the enum rule `rule` (`RegisterEnum`), if it stands for a `Self`.
    fn from_rule(rule: &str) -> Option<Self>;
}

/// `SetResultLocation` of expressions.
fn set_expression_location(expression: &mut ParsedExpression, offset: Option<usize>) {
    if let Some(offset) = offset
        && expression.query_location.is_none()
    {
        expression.query_location = Some(offset as u64);
    }
}

/// `SetResultLocation` of table refs.
fn set_table_ref_location(table_ref: &mut TableRef, offset: Option<usize>) {
    if let Some(offset) = offset
        && table_ref.query_location.is_none()
    {
        table_ref.query_location = Some(offset as u64);
    }
}

impl PegTransformer {
    pub fn new(options: ParserOptions) -> Self {
        Self {
            options,
            named_parameter_map: crate::hash_order::CiHashMap::new(),
            prepared_statement_parameter_index: 0,
            last_param_type: PreparedParamType::Invalid,
            window_clauses: CaseInsensitiveMap::default(),
            pivot_entries: Vec::new(),
            stored_cte_map: Vec::new(),
            in_window_definition: false,
        }
    }

    /// `PEGTransformer::Transform<T>`: runs the transform function of the rule
    /// `parse_result` was matched by.
    pub fn transform<T: TransformResult>(&mut self, parse_result: &ParseResult) -> Result<T> {
        match T::transform_function(parse_result.name) {
            Some(function) => {
                let mut result = function(self, parse_result)?;
                result.set_location(parse_result.offset);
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
            .get(name)
            .cloned()
            .ok_or_else(|| Error::parser(format!("window \"{name}\" does not exist")))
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
