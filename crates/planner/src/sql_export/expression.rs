//! Bound expressions as parsed SQL expressions (DuckDB 2.0.1's
//! `src/planner/sql_export/bound_expression_sql_exporter.cpp`, `sql_export_constants.cpp`,
//! `sql_export_functions.cpp` and `sql_export_window.cpp`).
//!
//! Every function call is qualified as `"system".main.name(...)` so that it rebinds to the
//! built-in it was bound to; constants keep their type with a cast; column references
//! resolve through the binding context of the relation being exported.

use std::collections::HashMap;

use roastedduck_ast::{
    BetweenExpression, CaseCheck, CaseExpression, CollateExpression, ExpressionType, FunctionArgument,
    FunctionExpression, LambdaExpression, LambdaSyntaxType, OrderByNode, OrderModifier, ParsedExpression,
    ParsedExpressionKind, QualifiedName, TypeExpression, WindowExpression,
};
use roastedduck_common::ByteString;
use roastedduck_types::{LogicalType, LogicalTypeId, TypeInfo, Value};

use super::{ExportResult, unsupported_feature};
use crate::ColumnBinding;
use crate::expression::window_range::is_offset;
use crate::expression::{
    BoundAggregateExpression, BoundFunctionExpression, BoundOrderByNode, BoundWindowExpression, Expression,
    ExpressionKind,
};
use crate::logical_plan_verifier::{VerificationIssue, VerificationIssueCode};

/// What a column binding is called in the exported SQL (`ResolvedSQLColumnReference`).
#[derive(Clone, Debug)]
pub(crate) struct ResolvedColumn {
    pub names: Vec<ByteString>,
    pub ty: LogicalType,
    pub optimizer_type: Option<LogicalType>,
}

/// `BoundExpressionSQLExportContext`: how column bindings resolve, and whether
/// optimizer-only expressions (compressed materialization, table filter functions) are
/// replaced by their SQL meaning.
#[derive(Clone, Debug, Default)]
pub(crate) struct BindingContext {
    pub entries: HashMap<ColumnBinding, ResolvedColumn>,
    /// Expressions substituted when composing scopes or resolving a scalar LIMIT.
    pub substitutions: HashMap<ColumnBinding, ParsedExpression>,
    pub discard_optimizer_metadata: bool,
}

impl BindingContext {
    pub(crate) fn resolve(&self, binding: ColumnBinding) -> Option<&ResolvedColumn> {
        self.entries.get(&binding)
    }
}

/// The collation of a VARCHAR type, if any.
pub(crate) fn varchar_collation(ty: &LogicalType) -> Option<&ByteString> {
    if ty.id() != LogicalTypeId::Varchar {
        return None;
    }
    match ty.info() {
        Some(TypeInfo::String(info)) if !info.collation.is_empty() => Some(&info.collation),
        _ => None,
    }
}

/// `HasNestedCollation`: a collated VARCHAR inside a nested type.
fn has_nested_collation(ty: &LogicalType) -> bool {
    ty.id() != LogicalTypeId::Varchar && ty.contains_type(|child| varchar_collation(child).is_some())
}

/// A type without values to spell: an empty ENUM or TUPLE.
fn is_empty_enum_or_tuple(ty: &LogicalType) -> bool {
    (ty.id() == LogicalTypeId::Enum && ty.enum_values().is_none_or(<[ByteString]>::is_empty))
        || (ty.id() == LogicalTypeId::Tuple && ty.struct_children().is_none_or(<[_]>::is_empty))
}

/// `TypeExpression::CanRepresent` (`IsSQLRepresentableType`).
pub(crate) fn is_sql_representable(ty: &LogicalType) -> bool {
    TypeExpression::from_logical_type(ty).is_ok() && !ty.contains_type(is_empty_enum_or_tuple)
}

/// `IsSQLValueType`: a complete type every part of which has a SQL spelling.
pub(crate) fn is_sql_value_type(ty: &LogicalType) -> bool {
    ty.is_complete()
        && !ty.contains_type(|child| {
            matches!(
                child.id(),
                LogicalTypeId::Invalid
                    | LogicalTypeId::Unknown
                    | LogicalTypeId::Any
                    | LogicalTypeId::Lambda
                    | LogicalTypeId::Table
                    | LogicalTypeId::Pointer
                    | LogicalTypeId::Validity
                    | LogicalTypeId::Unbound
                    | LogicalTypeId::Template
                    | LogicalTypeId::StringLiteral
                    | LogicalTypeId::IntegerLiteral
            )
        })
}

/// `ConstantExpression::RequiresTypeWitness`.
fn requires_type_witness(ty: &LogicalType) -> bool {
    let outer_varchar = ty.id() == LogicalTypeId::Varchar;
    ty.contains_type(|child| {
        child.is_aggregate_state()
            || child.id() == LogicalTypeId::Type
            || matches!(child.info(), Some(TypeInfo::Geo(info)) if !info.crs.definition.is_empty())
            || (!outer_varchar && varchar_collation(child).is_some())
    })
}

/// `SQLCastType`: scalar collations are applied by COLLATE, outside the cast's type.
fn sql_cast_type(ty: &LogicalType) -> LogicalType {
    if ty.id() == LogicalTypeId::Varchar && ty.alias().is_none() {
        LogicalType::VARCHAR
    } else {
        ty.clone()
    }
}

/// `SQLCast`.
pub(crate) fn sql_cast(ty: &LogicalType, child: ParsedExpression, try_cast: bool) -> ParsedExpression {
    ParsedExpression::cast_to(child, ParsedExpression::type_of(&sql_cast_type(ty)), try_cast)
}

/// `SQLExportHelpers::SystemFunction`: `"system".main.name(arguments)`.
pub(crate) fn system_function(name: &str, children: Vec<ParsedExpression>) -> ParsedExpression {
    ParsedExpression::function_with_arguments(
        system_name(name.as_bytes()),
        children.into_iter().map(FunctionArgument::from_child).collect(),
    )
}

/// The rebindable name of a built-in function (`RebindableFunctionName`).
pub(crate) fn system_name(name: &[u8]) -> QualifiedName {
    QualifiedName::from_path(vec!["system".into(), "main".into(), ByteString::from(name)])
}

/// `OrderExpression`: VARCHAR keys order by binary collation, as the bound plan does.
pub(crate) fn order_expression(ty: &LogicalType, expression: ParsedExpression) -> ParsedExpression {
    if ty.id() == LogicalTypeId::Varchar {
        let expression = if ty.alias().is_some() {
            ParsedExpression::cast(expression, LogicalType::VARCHAR)
        } else {
            expression
        };
        return collate(expression, "C");
    }
    expression
}

pub(crate) fn collate(child: ParsedExpression, collation: impl Into<ByteString>) -> ParsedExpression {
    ParsedExpression::new(
        ExpressionType::Collate,
        ParsedExpressionKind::Collate(CollateExpression {
            child: Box::new(child),
            collation: collation.into(),
        }),
    )
}

/// `IsConstantOrderKey`: constant ORDER BY keys have no effect, and a literal key would
/// be bound as a position.
pub(crate) fn is_constant_order_key(bound: &Expression, exported: &ParsedExpression) -> bool {
    matches!(bound.kind, ExpressionKind::Constant(_)) || matches!(exported.kind, ParsedExpressionKind::Constant(_))
}

pub(crate) fn conjunction(expression_type: ExpressionType, children: Vec<ParsedExpression>) -> ParsedExpression {
    ParsedExpression::new(
        expression_type,
        ParsedExpressionKind::Conjunction(roastedduck_ast::ConjunctionExpression { children }),
    )
}

/// `SQLExportHelpers::Conjoin` of a list.
pub(crate) fn conjoin(mut predicates: Vec<ParsedExpression>) -> Option<ParsedExpression> {
    match predicates.len() {
        0 => None,
        1 => predicates.pop(),
        _ => Some(conjunction(ExpressionType::ConjunctionAnd, predicates)),
    }
}

/// `SQLExportHelpers::Conjoin` of two optional predicates.
pub(crate) fn conjoin2(left: Option<ParsedExpression>, right: Option<ParsedExpression>) -> Option<ParsedExpression> {
    match (left, right) {
        (None, right) => right,
        (left, None) => left,
        (Some(left), Some(right)) => Some(conjunction(ExpressionType::ConjunctionAnd, vec![left, right])),
    }
}

fn issue(code: VerificationIssueCode, message: impl Into<String>) -> Vec<VerificationIssue> {
    vec![VerificationIssue::new(code, message)]
}

fn unsupported_expression() -> Vec<VerificationIssue> {
    issue(
        VerificationIssueCode::UnsupportedExpression,
        "The bound expression class does not have a SQL AST representation in this exporter",
    )
}

fn unsupported_function(message: &str) -> Vec<VerificationIssue> {
    issue(VerificationIssueCode::UnsupportedFunction, message)
}

/// `BoundExpressionSQLExportState`.
pub(crate) struct ExpressionExporter<'a> {
    pub context: &'a BindingContext,
    /// The catalog of the plan's functions, for their declared signatures.
    client: Option<&'a crate::context::ClientContext>,
    /// The references of the lambda bodies being exported.
    lambda_scopes: Vec<Vec<ParsedExpression>>,
}

impl<'a> ExpressionExporter<'a> {
    pub(crate) fn new(context: &'a BindingContext) -> Self {
        Self {
            context,
            client: None,
            lambda_scopes: Vec::new(),
        }
    }

    #[must_use]
    pub(crate) fn with_client(mut self, client: &'a crate::context::ClientContext) -> Self {
        self.client = Some(client);
        self
    }

    /// Whether a bound call's type differs from what its catalog overload declares, so
    /// the export restores it with a cast (`has_specialized_result_type`: the definition's
    /// return type against the bound one). Without the overload, the cast is kept: it never
    /// changes the result.
    fn has_specialized_result_type(
        &self,
        name: &[u8],
        arguments: &[LogicalType],
        return_type: &LogicalType,
        aggregate: bool,
    ) -> bool {
        let Some(client) = self.client else {
            return true;
        };
        let catalog_type = if aggregate {
            roastedduck_catalog::CatalogType::AggregateFunction
        } else {
            roastedduck_catalog::CatalogType::ScalarFunction
        };
        let Ok(Some(entry)) = client.get_entry("system", &roastedduck_ast::SchemaKey::main(), catalog_type, name, true)
        else {
            return true;
        };
        let declared = match &entry.entry.kind {
            roastedduck_catalog::EntryKind::ScalarFunction(set) => set
                .functions
                .iter()
                .find(|function| function.arguments.as_slice() == arguments)
                .map(|function| function.return_type.clone()),
            roastedduck_catalog::EntryKind::AggregateFunction(set) => set
                .functions
                .iter()
                .find(|function| function.arguments.as_slice() == arguments)
                .map(|function| function.return_type.clone()),
            _ => None,
        };
        declared.is_none_or(|declared| &declared != return_type)
    }

    /// `Export`: the expression, with a collation it has restored.
    pub(crate) fn export(&mut self, expression: &Expression) -> ExportResult<ParsedExpression> {
        let result = self.export_internal(expression)?;
        let preserves_collation = matches!(expression.kind, ExpressionKind::Constant(_))
            || (matches!(expression.kind, ExpressionKind::Function(_))
                && expression.return_type.id() != LogicalTypeId::Varchar)
            || (matches!(expression.kind, ExpressionKind::Aggregate(_)) && expression.return_type.is_aggregate_state());
        if matches!(expression.kind, ExpressionKind::ColumnRef(_)) || preserves_collation {
            return Ok(result);
        }
        preserve_collation(&expression.return_type, result)
    }

    fn export_internal(&mut self, expression: &Expression) -> ExportResult<ParsedExpression> {
        match &expression.kind {
            ExpressionKind::Constant(constant) => export_constant(&expression.return_type, &constant.value),
            ExpressionKind::ColumnRef(column) => self.export_column_ref(expression, column.binding, column.depth),
            ExpressionKind::Reference(reference) => {
                let Some(scope) = self.lambda_scopes.last() else {
                    return Err(unsupported_expression());
                };
                let Some(found) = scope.get(reference.index as usize) else {
                    return Err(unsupported_expression());
                };
                Ok(found.clone())
            }
            ExpressionKind::Function(function) => self.export_scalar_function(expression, function),
            ExpressionKind::Cast(cast) if cast.materialization && self.context.discard_optimizer_metadata => self.export(&cast.child),
            ExpressionKind::Cast(cast) => self.export_cast(expression, &cast.child, cast.try_cast),
            ExpressionKind::Comparison(comparison) => {
                let left_type = &comparison.left.return_type;
                let right_type = &comparison.right.return_type;
                let varchar_blob = (left_type.id() == LogicalTypeId::Varchar
                    && right_type.id() == LogicalTypeId::Blob)
                    || (left_type.id() == LogicalTypeId::Blob && right_type.id() == LogicalTypeId::Varchar);
                let mut left = self.export(&comparison.left)?;
                let mut right = self.export(&comparison.right)?;
                if varchar_blob {
                    // encode reinterprets the VARCHAR bytes as a BLOB, so the bytes compare as before
                    if left_type.id() == LogicalTypeId::Varchar {
                        left = system_function("encode", vec![left]);
                    } else {
                        right = system_function("encode", vec![right]);
                    }
                }
                Ok(ParsedExpression::comparison(expression.expression_type, left, right))
            }
            ExpressionKind::Between(between) => {
                let input = self.export(&between.input)?;
                let lower = self.export(&between.lower)?;
                let upper = self.export(&between.upper)?;
                if between.lower_inclusive && between.upper_inclusive {
                    return Ok(ParsedExpression::new(
                        ExpressionType::CompareBetween,
                        ParsedExpressionKind::Between(BetweenExpression {
                            input: Box::new(input),
                            lower: Box::new(lower),
                            upper: Box::new(upper),
                        }),
                    ));
                }
                if between.input.is_volatile() {
                    return Err(unsupported_feature(
                        "An exclusive BETWEEN cannot duplicate a volatile input while preserving evaluation \
                         semantics",
                    ));
                }
                let lower = ParsedExpression::comparison(between.lower_comparison_type(), input.clone(), lower);
                let upper = ParsedExpression::comparison(between.upper_comparison_type(), input, upper);
                Ok(conjunction(ExpressionType::ConjunctionAnd, vec![lower, upper]))
            }
            ExpressionKind::Conjunction(conjunction_expression) => {
                let mut children = Vec::with_capacity(conjunction_expression.children.len());
                for child in &conjunction_expression.children {
                    children.push(self.export(child)?);
                }
                Ok(conjunction(expression.expression_type, children))
            }
            ExpressionKind::Case(case) => {
                let mut checks = Vec::with_capacity(case.case_checks.len());
                for check in &case.case_checks {
                    checks.push(CaseCheck {
                        when_expr: Box::new(self.export(&check.when_expr)?),
                        then_expr: Box::new(self.export(&check.then_expr)?),
                    });
                }
                let else_expr = self.export(&case.else_expr)?;
                Ok(ParsedExpression::new(
                    ExpressionType::CaseExpr,
                    ParsedExpressionKind::Case(CaseExpression {
                        case_checks: checks,
                        else_expr: Box::new(else_expr),
                    }),
                ))
            }
            ExpressionKind::Operator(operator) => {
                match expression.expression_type {
                    ExpressionType::OperatorNot
                    | ExpressionType::OperatorIsNull
                    | ExpressionType::OperatorIsNotNull
                    | ExpressionType::CompareIn
                    | ExpressionType::CompareNotIn
                    | ExpressionType::OperatorCoalesce => {}
                    ExpressionType::OperatorTry => {
                        if operator.children.first().is_some_and(Expression::is_volatile) {
                            return Err(unsupported_feature("TRY cannot be rebound around a volatile expression"));
                        }
                    }
                    _ => {
                        return Err(unsupported_feature("The bound operator has no admitted parsed SQL AST form"));
                    }
                }
                let mut children = Vec::with_capacity(operator.children.len());
                for child in &operator.children {
                    children.push(self.export(child)?);
                }
                Ok(ParsedExpression::operator(expression.expression_type, children))
            }
            ExpressionKind::Aggregate(aggregate) => self.export_aggregate(expression, aggregate),
            ExpressionKind::Window(window) => {
                let result = self.export_window(expression, window)?;
                Ok(result)
            }
            ExpressionKind::Unnest(unnest) => {
                let child = self.export(&unnest.child)?;
                Ok(ParsedExpression::function("unnest", vec![child]))
            }
            ExpressionKind::Default
            | ExpressionKind::Parameter(_)
            | ExpressionKind::Subquery(_)
            | ExpressionKind::Lambda(_)
            | ExpressionKind::LambdaRef(_)
            | ExpressionKind::Expanded(_) => Err(unsupported_expression()),
        }
    }

    /// `ExportColumnRef`.
    fn export_column_ref(
        &mut self,
        expression: &Expression,
        binding: ColumnBinding,
        depth: u64,
    ) -> ExportResult<ParsedExpression> {
        if !is_sql_value_type(&expression.return_type) {
            return Err(issue(
                VerificationIssueCode::InternalInvariant,
                "Bound column reference has an incomplete type",
            ));
        }
        if depth != 0 {
            return Err(unsupported_feature(
                "Correlated column references require an owning query export context",
            ));
        }
        if let Some(scalar) = self.context.substitutions.get(&binding) {
            return Ok(scalar.clone());
        }
        let Some(resolved) = self.context.resolve(binding) else {
            return Err(issue(
                VerificationIssueCode::InvalidBinding,
                "The SQL column binding resolver has no matching entry",
            ));
        };
        let optimizer_type_match = resolved
            .optimizer_type
            .as_ref()
            .is_some_and(|ty| ty == &expression.return_type);
        if resolved.ty != expression.return_type && !optimizer_type_match {
            return Err(issue(
                VerificationIssueCode::TypeMismatch,
                "The resolved SQL column type differs from the bound expression type",
            ));
        }
        let result = ParsedExpression::column_ref(resolved.names.iter().cloned());
        if optimizer_type_match {
            return Ok(result);
        }
        let expected = varchar_collation(&expression.return_type);
        let actual = varchar_collation(&resolved.ty);
        if expected != actual || has_nested_collation(&expression.return_type) != has_nested_collation(&resolved.ty) {
            if expression.return_type.id() != LogicalTypeId::Varchar {
                return Err(unsupported_feature(
                    "Changing nested input collations requires a typed SQL representation",
                ));
            }
            if expected.is_none() {
                return Err(unsupported_feature(
                    "Clearing an input collation requires a SQL representation",
                ));
            }
            return preserve_collation(&expression.return_type, result);
        }
        Ok(result)
    }

    /// `ExportCast`.
    fn export_cast(
        &mut self,
        expression: &Expression,
        child: &Expression,
        try_cast: bool,
    ) -> ExportResult<ParsedExpression> {
        if !is_sql_representable(&expression.return_type) || !is_sql_representable(&child.return_type) {
            return Err(unsupported_feature("The cast type has no SQL type representation"));
        }
        let exported = self.export(child)?;
        if expression.return_type.is_aggregate_state() {
            let target = &expression.return_type;
            let storage_type = target.without_alias();
            if try_cast
                || self.client.is_none_or(|client| {
                    client.casts.can_override_default_cast(&child.return_type, target)
                        || client
                            .casts
                            .can_override_default_cast(&child.return_type, &storage_type)
                })
            {
                return Err(unsupported_feature(
                    "Aggregate state TRY_CAST or custom casts require a SQL representation",
                ));
            }
            let storage = restore_result_type(&storage_type, exported)?;
            return ParsedExpression::aggregate_state_sql(target, storage)
                .map_err(|error| unsupported_feature_message(error.raw_message().to_string()));
        }
        if has_nested_collation(&expression.return_type) {
            if try_cast || expression.return_type == child.return_type {
                return Err(unsupported_feature(
                    "This cast cannot preserve nested collations through SQL",
                ));
            }
            return cast_to_constructed_type(&expression.return_type, exported);
        }
        if requires_type_witness(&expression.return_type) && !try_cast {
            return cast_to_constructed_type(&expression.return_type, exported);
        }
        Ok(sql_cast(&expression.return_type, exported, try_cast))
    }

    /// Rebuild the parameter and capture slots used by the lambda executor.
    /// Distinct names per nesting level keep a captured outer parameter
    /// separate from any parameter of the inner call.
    fn export_lambda_call(
        &mut self,
        function: &BoundFunctionExpression,
        body: &Expression,
    ) -> ExportResult<ParsedExpression> {
        let unsupported =
            || unsupported_feature("The bound lambda does not retain its SQL parameter binding");
        let data = function.bind_info.as_ref().ok_or_else(unsupported)?.as_any();
        let name = function.function.name.as_bytes();
        let (parameter_count, argument_count, position) =
            if let Some(invoke) = data.downcast_ref::<roastedduck_function::InvokeBindData>() {
                (invoke.parameter_count, invoke.parameter_count, 0)
            } else if let Some(list) = data.downcast_ref::<roastedduck_function::ListLambdaBindData>() {
                let reduce = matches!(name, b"list_reduce" | b"array_reduce" | b"reduce");
                (
                    1 + usize::from(reduce) + usize::from(list.has_index),
                    1 + usize::from(list.has_initial),
                    1,
                )
            } else {
                return Err(unsupported());
            };
        if parameter_count == 0
            || !function.dropped_arguments.is_empty()
            || !function.named_arguments.is_empty()
        {
            return Err(unsupported());
        }
        let (inputs, captures) = function
            .children
            .split_at_checked(argument_count)
            .ok_or_else(unsupported)?;
        let depth = self.lambda_scopes.len();
        let mut parameters: Vec<_> = (0..parameter_count)
            .map(|index| ParsedExpression::column_ref([format!("__lambda_{depth}_{index}")]))
            .collect();
        let mut references: Vec<_> = parameters.iter().rev().cloned().collect();
        // Captures are evaluated in the surrounding scope.
        for capture in captures {
            references.push(self.export(capture)?);
        }
        self.lambda_scopes.push(references);
        let exported = self.export(body);
        self.lambda_scopes.pop();
        let lhs = if parameters.len() == 1 {
            parameters.remove(0)
        } else {
            ParsedExpression::function("row", parameters)
        };
        let lambda = ParsedExpression::new(
            ExpressionType::Lambda,
            ParsedExpressionKind::Lambda(LambdaExpression {
                lhs: Box::new(lhs),
                expr: Box::new(exported?),
                syntax_type: LambdaSyntaxType::LambdaKeyword,
            }),
        );
        let mut arguments: Vec<_> = inputs
            .iter()
            .map(|input| self.export(input).map(FunctionArgument::from_child))
            .collect::<ExportResult<_>>()?;
        arguments.insert(position, FunctionArgument::from_child(lambda));
        Ok(ParsedExpression::function_with_arguments(
            system_name(name),
            arguments,
        ))
    }

    /// `ExportScalarFunction`.
    fn export_scalar_function(
        &mut self,
        expression: &Expression,
        function: &BoundFunctionExpression,
    ) -> ExportResult<ParsedExpression> {
        let name = function.function.name.as_bytes();
        // Compressed materialization: the optimizer's narrowing casts are not part of the
        // query (`TryExportCompressedMaterialization`).
        if name.starts_with(b"__internal_compress_") || name.starts_with(b"__internal_decompress_") {
            if !self.context.discard_optimizer_metadata || function.children.is_empty() {
                return Err(unsupported_function(
                    "Compressed materialization requires its complete logical plan",
                ));
            }
            return self.export(&function.children[0]);
        }
        if name.starts_with(b"__") && name != b"__internal_barrier" {
            return Err(unsupported_function(
                "The retained scalar function definition is not representable as SQL",
            ));
        }
        if !is_sql_value_type(&expression.return_type) {
            return Err(unsupported_function(
                "The retained scalar function definition is not representable as SQL",
            ));
        }
        // Comparison-key lambdas are derived by the binder (for example
        // list_sort under NOCASE). Only user lambdas are SQL arguments.
        if let Some(body) = function.lambda.as_deref()
            && function.function.bind_lambda.is_some()
        {
            return self.export_lambda_call(function, body);
        }
        if function.children.iter().any(|child| matches!(child.kind, ExpressionKind::Lambda(_))) {
            return Err(unsupported_feature("The bound lambda does not retain its SQL parameter binding"));
        }
        // Only the empty-list sentinel represents an omitted slice bound.
        // Rebuild the brackets so that an explicit bound is evaluated once.
        if matches!(name, b"array_slice" | b"list_slice")
            && matches!(function.children.len(), 3 | 4)
            && function.bind_info.is_some()
        {
            let mut children = Vec::with_capacity(function.children.len());
            for (i, child) in function.children.iter().enumerate() {
                if matches!(i, 1 | 2) && child.return_type.id() == LogicalTypeId::List {
                    let empty = child.as_constant().is_some_and(|value| {
                        !value.is_null() && value.children().is_some_and(<[_]>::is_empty)
                    }) || matches!(&child.kind, ExpressionKind::Function(f)
                        if f.function.name == "list_value" && f.function.catalog_name.as_ref() == b"system"
                            && f.function.schema_name.as_ref() == b"main" && f.children.is_empty());
                    if !empty {
                        return Err(unsupported_function("The slice bound is not an empty list"));
                    }
                    children.push(ParsedExpression::empty_slice_bound());
                } else {
                    children.push(self.export(child)?);
                }
            }
            return Ok(ParsedExpression::operator(ExpressionType::ArraySlice, children));
        }
        // `AliasUnbind`: the name `alias(x)` returns does not survive a rebinding (the
        // argument's name changes), so it becomes a constant, with `x` still evaluated.
        if name == b"alias" {
            let value = if expression.alias.is_empty() {
                function
                    .bind_info
                    .as_ref()
                    .and_then(|data| data.as_any().downcast_ref::<roastedduck_function::AliasName>())
                    .map(|data| data.0.clone())
            } else {
                Some(expression.alias.clone())
            };
            let (Some(value), [argument]) = (value, function.children.as_slice()) else {
                return Err(unsupported_function("The function cannot reconstruct its bound invocation"));
            };
            let call = ParsedExpression::function_with_arguments(
                system_name(name),
                vec![FunctionArgument::from_child(self.export(argument)?)],
            );
            let value = ParsedExpression::constant(Value::try_varchar(value.as_bytes()).map_err(|error| {
                unsupported_feature_message(error.raw_message().to_string())
            })?);
            return Ok(ParsedExpression::new(
                ExpressionType::CaseExpr,
                ParsedExpressionKind::Case(CaseExpression {
                    case_checks: vec![CaseCheck {
                        when_expr: Box::new(ParsedExpression::operator(ExpressionType::OperatorIsNull, vec![call])),
                        then_expr: Box::new(value.clone()),
                    }],
                    else_expr: Box::new(value),
                }),
            ));
        }
        // `struct_pack` names its fields by its arguments (its unbind callback in 2.0.1).
        let field_names = (name == b"struct_pack")
            .then(|| expression.return_type.struct_children())
            .flatten()
            .filter(|fields| fields.len() == function.children.len() && fields.iter().all(|(name, _)| !name.is_empty()));
        let Some(sql_arguments) = sql_arguments(&function.children, &function.dropped_arguments) else {
            return Err(unsupported_function(
                "The scalar function does not retain every SQL argument",
            ));
        };
        let field_names = field_names.filter(|fields| fields.len() == sql_arguments.len());
        let named_start = sql_arguments
            .len()
            .checked_sub(function.named_arguments.len())
            .ok_or_else(|| unsupported_function("Invalid number of named scalar arguments"))?;
        let mut arguments = Vec::with_capacity(sql_arguments.len());
        for (index, child) in sql_arguments.into_iter().enumerate() {
            let exported = self.export(child)?;
            let name = index
                .checked_sub(named_start)
                .and_then(|i| function.named_arguments.get(i))
                .or_else(|| field_names.map(|fields| &fields[index].0));
            arguments.push(match name {
                Some(name) => FunctionArgument {
                    name: name.clone(),
                    expression: Box::new(exported),
                },
                None => FunctionArgument::from_child(exported),
            });
        }
        if name == b"struct_pack" && field_names.is_none() {
            return Err(unsupported_function(
                "The bound scalar function does not expose its SQL argument names",
            ));
        }
        let result = ParsedExpression::function_with_arguments(system_name(name), arguments);
        // Restore result types when binding or optimization changed argument types.
        if function.function.bind.is_some()
            && self.has_specialized_result_type(name, &function.function.arguments, &expression.return_type, false)
            && is_sql_representable(&expression.return_type)
            && !expression.return_type.is_aggregate_state()
        {
            return restore_result_type(&expression.return_type, result);
        }
        Ok(result)
    }

    /// `BuildAggregateCall`: the call with its DISTINCT, FILTER and ORDER BY.
    pub(crate) fn export_aggregate_call(
        &mut self,
        expression: &Expression,
        aggregate: &BoundAggregateExpression,
    ) -> ExportResult<FunctionExpression> {
        if !is_sql_value_type(&expression.return_type) {
            return Err(unsupported_function(
                "The retained aggregate function definition is not representable as SQL",
            ));
        }
        // `sum_no_overflow` is an implementation of `sum` that statistics propagation
        // swapped in (2.0.1 keeps `sum` as the function's definition).
        let name = match aggregate.function.name.as_bytes() {
            b"sum_no_overflow" => b"sum".as_slice(),
            name => name,
        };
        if name.starts_with(b"__") {
            return Err(unsupported_function(
                "The retained aggregate function definition is not representable as SQL",
            ));
        }
        let Some(sql_arguments) = sql_arguments(&aggregate.children, &aggregate.dropped_arguments) else {
            return Err(unsupported_function("The aggregate does not retain every SQL argument"));
        };
        let mut arguments = Vec::with_capacity(sql_arguments.len());
        for child in sql_arguments {
            arguments.push(FunctionArgument::from_child(self.export(child)?));
        }
        let filter = match &aggregate.filter {
            Some(filter) => Some(Box::new(self.export(filter)?)),
            None => None,
        };
        let order_bys = match &aggregate.order_bys {
            Some(modifier) => self.export_orders(&modifier.orders)?,
            None => Vec::new(),
        };
        let mut call = FunctionExpression::new(system_name(name), arguments);
        call.filter = filter;
        call.order_bys = OrderModifier { orders: order_bys };
        call.distinct = aggregate.is_distinct();
        call.export_state = aggregate.function.ops.is_state_export();
        Ok(call)
    }

    /// `ExportAggregate`.
    fn export_aggregate(
        &mut self,
        expression: &Expression,
        aggregate: &BoundAggregateExpression,
    ) -> ExportResult<ParsedExpression> {
        let call = self.export_aggregate_call(expression, aggregate)?;
        let result = ParsedExpression::new(ExpressionType::Function, ParsedExpressionKind::Function(Box::new(call)));
        // Binding can replace an aggregate with a specialized kernel that
        // no longer has the catalog definition's bind callback (e.g. DECIMAL sum).
        let declaration = self.client.and_then(|client| {
            let lookup = client.get_entry(
                "system", &roastedduck_ast::SchemaKey::main(),
                roastedduck_catalog::CatalogType::AggregateFunction, aggregate.function.name.as_bytes(), true,
            ).ok()??;
            let roastedduck_catalog::EntryKind::AggregateFunction(set) = &lookup.entry.kind else { return None };
            let args = aggregate.function.signature_arguments();
            let index = crate::function_binder::FunctionBinder::new(client)
                .bind_function(set.name.as_bytes(), &set.functions, &args)
                .ok()?
                .ok()?;
            let definition = &set.functions[index];
            Some(definition.bind.is_some() && definition.return_type != expression.return_type)
        });
        if declaration.unwrap_or_else(|| aggregate.function.bind.is_some())
            && is_sql_representable(&expression.return_type)
            && !expression.return_type.is_aggregate_state()
        {
            return restore_result_type(&expression.return_type, result);
        }
        Ok(result)
    }

    /// ORDER BY terms, constant keys dropped (`IsConstantOrderKey`).
    pub(crate) fn export_orders(&mut self, orders: &[BoundOrderByNode]) -> ExportResult<Vec<OrderByNode>> {
        let mut result = Vec::with_capacity(orders.len());
        for order in orders {
            let exported = self.export(&order.expression)?;
            if is_constant_order_key(&order.expression, &exported) {
                continue;
            }
            result.push(OrderByNode {
                order_type: order.order_type,
                null_order: order.null_order,
                expression: Box::new(order_expression(&order.expression.return_type, exported)),
            });
        }
        Ok(result)
    }

    /// `ExportWindow` / `ExportWindowFunction`.
    pub(crate) fn export_window(
        &mut self,
        expression: &Expression,
        window: &BoundWindowExpression,
    ) -> ExportResult<ParsedExpression> {
        use roastedduck_ast::WindowBoundary;
        let name: &str = match expression.expression_type {
            ExpressionType::WindowAggregate => match &window.aggregate {
                Some(aggregate) => &aggregate.name,
                None => return Err(unsupported_expression()),
            },
            ExpressionType::WindowRowNumber => "row_number",
            ExpressionType::WindowRank => "rank",
            ExpressionType::WindowRankDense => "dense_rank",
            ExpressionType::WindowPercentRank => "percent_rank",
            ExpressionType::WindowCumeDist => "cume_dist",
            ExpressionType::WindowNtile => "ntile",
            ExpressionType::WindowLead => "lead",
            ExpressionType::WindowLag => "lag",
            ExpressionType::WindowFirstValue => "first_value",
            ExpressionType::WindowLastValue => "last_value",
            ExpressionType::WindowNthValue => "nth_value",
            ExpressionType::WindowFill => "fill",
            _ => return Err(unsupported_expression()),
        };
        if name.starts_with("__") || !is_sql_value_type(&expression.return_type) {
            return Err(unsupported_function(
                "The window function no longer represents its logical SQL signature",
            ));
        }
        let invalid_range =
            || unsupported_feature("The RANGE endpoint does not retain its SQL offset and ordering operand");
        let range_order = if is_offset(window.start) || is_offset(window.end) {
            Some(
                window
                    .sql_range
                    .as_ref()
                    .and_then(|info| info.order(window))
                    .ok_or_else(invalid_range)?,
            )
        } else {
            None
        };
        let mut partitions = Vec::with_capacity(window.partitions.len());
        for partition in &window.partitions {
            partitions.push(self.export(partition)?);
        }
        let frame_needs_order = |boundary: WindowBoundary| {
            matches!(
                boundary,
                WindowBoundary::CurrentRowGroups
                    | WindowBoundary::ExprPrecedingGroups
                    | WindowBoundary::ExprFollowingGroups
            )
        };
        let needs_order =
            range_order.is_some() || frame_needs_order(window.start) || frame_needs_order(window.end);
        let mut orders = Vec::with_capacity(window.orders.len());
        for order in &window.orders {
            let key = range_order.unwrap_or(&order.expression);
            let exported = self.export(key)?;
            if !needs_order && is_constant_order_key(&order.expression, &exported) {
                continue;
            }
            orders.push(OrderByNode {
                order_type: order.order_type,
                null_order: order.null_order,
                expression: Box::new(order_expression(&key.return_type, exported)),
            });
        }
        let Some(sql_arguments) = sql_arguments(&window.children, &window.dropped_arguments) else {
            return Err(unsupported_function(
                "The window function does not retain every SQL argument",
            ));
        };
        let mut arguments = Vec::new();
        for child in sql_arguments {
            arguments.push(FunctionArgument::from_child(self.export(child)?));
        }
        // lead/lag keep their offset and default as arguments in SQL.
        if let Some(offset) = &window.offset_expr {
            arguments.push(FunctionArgument::from_child(self.export(offset)?));
            if let Some(default) = &window.default_expr {
                arguments.push(FunctionArgument::from_child(self.export(default)?));
            }
        } else if window.default_expr.is_some() {
            return Err(unsupported_function(
                "The window function does not retain every SQL argument",
            ));
        }
        let filter_expr = match &window.filter_expr {
            Some(filter) => Some(Box::new(self.export(filter)?)),
            None => None,
        };
        let mut export_boundary = |index, kind, expr: Option<&Expression>| {
            expr.map(|endpoint| {
                let value = if is_offset(kind) {
                    window
                        .sql_range
                        .as_ref()
                        .and_then(|info| info.offset(window, index, endpoint))
                        .ok_or_else(invalid_range)?
                } else {
                    std::borrow::Cow::Borrowed(endpoint)
                };
                self.export(&value).map(Box::new)
            })
            .transpose()
        };
        let start_expr = export_boundary(0, window.start, window.start_expr.as_ref())?;
        let end_expr = export_boundary(1, window.end, window.end_expr.as_ref())?;
        let arg_orders = self.export_orders(&window.arg_orders)?;
        let result = WindowExpression {
            qualified_name: system_name(name.as_bytes()),
            arguments,
            partitions,
            orders,
            filter_expr,
            has_ignore_nulls: window.ignore_nulls,
            ignore_nulls: window.ignore_nulls,
            distinct: window.distinct,
            start: window.start,
            end: window.end,
            exclude_clause: window.exclude_clause,
            start_expr,
            end_expr,
            arg_orders,
            is_legacy_function_call: false,
        };
        let result = ParsedExpression::new(expression.expression_type, ParsedExpressionKind::Window(Box::new(result)));
        let has_bind = window
            .aggregate
            .as_ref()
            .is_some_and(|aggregate| aggregate.bind.is_some());
        if has_bind && is_sql_representable(&expression.return_type) && !expression.return_type.is_aggregate_state() {
            return restore_result_type(&expression.return_type, result);
        }
        preserve_collation(&expression.return_type, result)
    }
}

/// The arguments of a call as written: the bound children with the arguments the bind
/// consumed put back at their positions (2.0.1's unbind callbacks give them back from the
/// bind data). `None` when a consumed argument reads columns, which the plan no longer
/// tracks.
fn sql_arguments<'e>(children: &'e [Expression], dropped: &'e [(usize, Expression)]) -> Option<Vec<&'e Expression>> {
    if dropped.is_empty() {
        return Some(children.iter().collect());
    }
    if dropped
        .iter()
        .any(|(_, argument)| argument.any(&|expression| matches!(expression.kind, ExpressionKind::ColumnRef(_))))
    {
        return None;
    }
    let total = children.len() + dropped.len();
    let mut kept = children.iter();
    let mut result = Vec::with_capacity(total);
    for position in 0..total {
        match dropped.iter().find(|(index, _)| *index == position) {
            Some((_, argument)) => result.push(argument),
            None => result.push(kept.next()?),
        }
    }
    Some(result)
}

/// `PreserveCollation`: a collated VARCHAR keeps its collation with COLLATE.
fn preserve_collation(ty: &LogicalType, result: ParsedExpression) -> ExportResult<ParsedExpression> {
    if let Some(collation) = varchar_collation(ty) {
        return Ok(collate(result, collation.clone()));
    }
    if has_nested_collation(ty) {
        return cast_to_constructed_type(ty, result);
    }
    Ok(result)
}

/// `CastToConstructedType`: `cast_to_type(child, <typed NULL>)`.
fn cast_to_constructed_type(ty: &LogicalType, child: ParsedExpression) -> ExportResult<ParsedExpression> {
    let witness = ParsedExpression::from_value(&Value::null(ty.clone()))
        .map_err(|error| unsupported_feature_message(error.raw_message().to_string()))?;
    Ok(system_function("cast_to_type", vec![child, witness]))
}

fn unsupported_feature_message(message: String) -> Vec<VerificationIssue> {
    vec![VerificationIssue::new(VerificationIssueCode::UnsupportedExportFeature, message)]
}

/// `RestoreResultType`.
fn restore_result_type(ty: &LogicalType, result: ParsedExpression) -> ExportResult<ParsedExpression> {
    if requires_type_witness(ty) {
        return cast_to_constructed_type(ty, result);
    }
    Ok(sql_cast(ty, result, false))
}

/// `ExportConstant`: the literal of the value, cast to its type unless the literal
/// already is that cast.
pub(crate) fn export_constant(return_type: &LogicalType, value: &Value) -> ExportResult<ParsedExpression> {
    if !is_sql_value_type(return_type) {
        return Err(issue(
            VerificationIssueCode::InternalInvariant,
            "Bound constant has an unexportable type",
        ));
    }
    let result = ParsedExpression::from_value(value)
        .map_err(|error| unsupported_feature_message(error.raw_message().to_string()))?;
    if requires_type_witness(return_type) || !is_sql_representable(return_type) {
        return Ok(result);
    }
    if return_type.id() == LogicalTypeId::SqlNull {
        return Ok(result);
    }
    let target = sql_cast_type(return_type);
    let has_result_cast = match &result.kind {
        ParsedExpressionKind::Cast(cast) => cast
            .cast_type
            .as_type_expression()
            .zip(TypeExpression::from_logical_type(&target).ok())
            .is_some_and(|(left, right)| *left == right),
        _ => false,
    };
    if has_result_cast {
        return Ok(result);
    }
    Ok(sql_cast(return_type, result, false))
}
