//! Expression binders (DuckDB's `ExpressionBinder` and its specialisations).
//!
//! An expression binder turns a parsed expression into a bound [`Expression`] in the
//! context of one query level. The base behaviour lives in the default methods of the
//! [`ExpressionBinder`] trait; each clause of a query has its own binder overriding what
//! differs there (aggregates in `SELECT`, aliases in `WHERE`, groups in `HAVING`, ...).
//!
//! Binding works in place like DuckDB's: each successfully bound sub-tree of the parse
//! tree is replaced by a [`roastedduck_ast::BoundExpression`] node. When a sub-tree fails to
//! bind, the error is returned *softly* ([`BindResult::Unbound`]) so that the binders of
//! enclosing queries can retry it as a correlated reference, keeping what already bound.
//! Hard errors (DuckDB's thrown exceptions) are `Err`.

mod base;
mod base_select_binder;
mod column_alias_binder;
mod dml_binders;
mod group_binder;
mod lateral_binder;
mod lateral_scope;
mod order_binder;
mod qualify;
pub(crate) mod scope_resolution;
mod simple_binders;
mod window_arguments;

use roastedduck_ast::{
    BoundExpression, ExpressionClass, ExpressionType, FunctionExpression, OperatorExpression,
    ParsedExpression, ParsedExpressionKind,
};
use roastedduck_common::string_util::top_n_strings;
use roastedduck_common::{ByteString, Error, ErrorKind, Result, byte_format};
use roastedduck_types::{LogicalType, LogicalTypeId, Value};

use crate::binder::{Binder, Binding, Scope};
use crate::expression::Expression;
use crate::function_binder::add_cast_to_type;

pub use base::BinderBase;
pub use base_select_binder::{
    BoundGroupInformation, HavingBinder, QualifyBinder, SelectBindState, SelectBinder, SelectRole,
    export_bound_aggregate,
};
pub use column_alias_binder::ColumnAliasBinder;
pub use dml_binders::{
    AlterBinder, CheckBinder, CheckColumn, IndexBinder, ProjectionBinder, ReturningBinder, UpdateBinder,
};
pub use group_binder::GroupBinder;
pub use lateral_binder::{LateralBinder, reduce_expression_depth};
pub(crate) use lateral_scope::insert_lateral_scope;
pub use order_binder::OrderBinder;
pub use qualify::{
    ColumnQualifier, QualifyContext, bind_and_qualify_function, create_struct_extract, for_each_child,
    is_lambda_function, qualify_column_names,
};
pub use simple_binders::{
    AggregateBinder, BaseBinder, ConstantBinder, InsertBinder, PartitionPathBinder, RelationBinder,
    TableFunctionBinder, WhereBinder,
};

/// A column-not-found error, kept apart so that errors of several query levels can be
/// merged into one candidate list (DuckDB's `COLUMN_NOT_FOUND` error subtype).
#[derive(Clone, Debug)]
pub struct MissingColumn {
    pub name: ByteString,
    pub candidates: Vec<ByteString>,
}

/// A soft binding failure (DuckDB's `ErrorData` inside a `BindResult`).
#[derive(Clone, Debug)]
pub struct BindError {
    pub error: Error,
    pub missing_column: Option<MissingColumn>,
}

impl From<Error> for BindError {
    fn from(error: Error) -> Self {
        Self {
            error,
            missing_column: None,
        }
    }
}

impl BindError {
    /// A Binder Error.
    pub fn binder(message: impl Into<ByteString>) -> Self {
        Error::new_bytes(ErrorKind::Binder, message.into().into_bytes()).into()
    }

    /// "Referenced column ... not found" as binding a column reference reports it: DuckDB's
    /// `BinderException::ColumnNotFound` without a position, caught into an `ErrorData`
    /// that then gets the reference's position (`AddQueryLocation`).
    pub fn column_not_found(
        name: impl AsRef<[u8]>,
        candidates: Vec<ByteString>,
        location: Option<u64>,
    ) -> Self {
        let name = name.as_ref();
        let error = column_not_found_error(name, &candidates, None, 0).with_position(location);
        Self {
            error,
            missing_column: Some(MissingColumn {
                name: name.into(),
                candidates,
            }),
        }
    }

    /// Attaches a query location unless one is set (DuckDB's `AddQueryLocation`).
    #[must_use]
    pub fn with_position(mut self, location: Option<u64>) -> Self {
        self.error = self.error.with_position(location);
        self
    }

    /// Merges two "column not found" errors about the same column into one with the best
    /// candidates of both (DuckDB's `CombineMissingColumns`); otherwise the new error wins
    /// (DuckDB's `CombineErrors`).
    #[must_use]
    pub fn combine(self, new: Self) -> Self {
        let (Some(current), Some(other)) = (&self.missing_column, &new.missing_column) else {
            return new;
        };
        if current.name != other.name {
            return new;
        }
        if current.candidates.is_empty() {
            return new;
        }
        if other.candidates.is_empty() {
            return self;
        }
        let name = current.name.clone();
        let mut seen: Vec<ByteString> = Vec::new();
        let mut scores = Vec::new();
        for candidate in current.candidates.iter().chain(&other.candidates) {
            let Some(column) = candidate.split(|byte| *byte == b'.').next_back() else {
                continue;
            };
            if seen.contains(candidate) {
                continue;
            }
            let score = roastedduck_common::string_util::similarity_rating(column, &name);
            seen.push(candidate.clone());
            scores.push((candidate.clone(), score));
        }
        let source = if self.error.position().is_some() { &self.error } else { &new.error };
        let location = source.position();
        let length = source.source_length().unwrap_or(0);
        let candidates = top_n_strings(scores, 5, 0.5);
        Self {
            error: column_not_found_error(&name, &candidates, location, length),
            missing_column: Some(MissingColumn { name, candidates }),
        }
    }
}

/// DuckDB's `BinderException::ColumnNotFound`, caught into an `ErrorData`.
fn column_not_found_error(
    name: impl AsRef<[u8]>,
    candidates: &[ByteString],
    location: Option<u64>,
    length: u32,
) -> Error {
    let name = name.as_ref();
    let message = if candidates.is_empty() {
        byte_format!("Referenced column \"{name}\" was not found because the FROM clause is missing")
    } else {
        let quoted: Vec<ByteString> = candidates.iter().map(|c| byte_format!("\"{c}\"")).collect();
        byte_format!(
            "Referenced column \"{name}\" not found in FROM clause!\nCandidate bindings: {}",
            ByteString::join(&quoted, ", ")
        )
    };
    let error = Error::new_bytes(ErrorKind::Binder, message.into_bytes())
        .with_subtype("COLUMN_NOT_FOUND")
        .with_source_range(location, length)
        .with_extra_info("name", name);
    let error = if candidates.is_empty() {
        error
    } else {
        error.with_extra_info("candidates", ByteString::join(candidates, ","))
    };
    error.with_extra_info_round_trip()
}

/// The outcome of binding an expression at one query level (DuckDB's `BindResult`).
#[derive(Debug)]
pub enum BindResult {
    Bound(Expression),
    Unbound(BindError),
}

impl From<Expression> for BindResult {
    fn from(expression: Expression) -> Self {
        Self::Bound(expression)
    }
}

impl BindResult {
    /// A soft Binder Error.
    pub fn error(message: impl Into<ByteString>) -> Self {
        Self::Unbound(BindError::binder(message))
    }
}

/// A column reference that bound successfully (DuckDB's `BoundColumnReferenceInfo`).
#[derive(Clone, Debug)]
pub struct BoundColumnReferenceInfo {
    pub name: ByteString,
    pub query_location: Option<u64>,
}

/// The members every expression binder has (DuckDB's `ExpressionBinder` fields).
#[derive(Clone, Debug, Default)]
pub struct ExpressionBinderState {
    /// The type results are cast to, if any.
    pub target_type: Option<LogicalType>,
    /// Columns this binder bound (used to detect non-aggregated columns).
    pub bound_columns: Vec<BoundColumnReferenceInfo>,
    /// Parameters of the lambdas being bound, innermost last.
    pub lambda_bindings: Vec<Binding>,
    /// The nesting depth checked against `max_expression_depth` (DuckDB's
    /// `stack_depth`).
    pub stack_depth: u64,
    /// The depth the binder started at (`InitializeStackCheck`), where a binder created
    /// beside it, such as the one binding a cast's type, starts too.
    pub initial_stack_depth: u64,
    /// Binding the child of `TRY(...)`, where aggregates are not allowed (DuckDB's
    /// `TryOperatorBinder`).
    pub inside_try: bool,
}

/// "The parsed expression was not bound" (an internal invariant violation).
fn not_bound() -> Error {
    Error::internal("expected a bound expression")
}

/// Replaces a parsed node by its bound form (DuckDB's `make_uniq<BoundExpression>`).
pub fn set_bound(expr: &mut ParsedExpression, bound: Expression) {
    let text = bound.to_bytes();
    let alias = std::mem::take(&mut expr.alias);
    *expr = ParsedExpression {
        expression_type: ExpressionType::Invalid,
        alias,
        query_location: expr.query_location,
        kind: ParsedExpressionKind::Bound(BoundExpression::new(bound, text)),
        query_location_length: 0,
    };
}

/// The bound expression of a node replaced by [`set_bound`]
/// (DuckDB's `BoundExpression::GetExpression`).
pub fn take_bound(expr: &mut ParsedExpression) -> Result<Expression> {
    let placeholder = ParsedExpression::new(ExpressionType::Invalid, ParsedExpressionKind::Default);
    let ParsedExpressionKind::Bound(bound) = std::mem::replace(expr, placeholder).kind else {
        return Err(not_bound());
    };
    let expression = bound.payload.downcast::<Expression>().map_err(|_| not_bound())?;
    Ok(std::sync::Arc::try_unwrap(expression).unwrap_or_else(|shared| (*shared).clone()))
}

/// The bound expression of a node replaced by [`set_bound`], without taking it.
pub fn peek_bound(expr: &ParsedExpression) -> Option<&Expression> {
    match &expr.kind {
        ParsedExpressionKind::Bound(bound) => bound.payload.downcast_ref::<Expression>(),
        _ => None,
    }
}

/// Whether a parsed node has been replaced by its bound form.
pub fn is_bound(expr: &ParsedExpression) -> bool {
    matches!(&expr.kind, ParsedExpressionKind::Bound(bound) if bound.payload.is::<Expression>())
}

/// The type the binder reasons with for `expression`: constants keep their literal-ness
/// so that `1 + x` can bind to `x`'s type (DuckDB's `GetExpressionReturnType`).
pub fn expression_return_type(expression: &Expression) -> LogicalType {
    if let Some(value) = expression.as_constant() {
        let ty = &expression.return_type;
        if ty.id() == LogicalTypeId::Varchar && ty.alias().is_none() && collation(ty).is_none() {
            return LogicalType::STRING_LITERAL;
        }
        if ty.is_integral() && !value.is_null() {
            return LogicalType::integer_literal(value.clone());
        }
    }
    expression.return_type.clone()
}

/// The collation of a VARCHAR type, if any.
pub fn collation(ty: &LogicalType) -> Option<&[u8]> {
    match ty.info() {
        Some(roastedduck_types::TypeInfo::String(info)) if !info.collation.is_empty() => {
            Some(&info.collation)
        }
        _ => None,
    }
}

/// Whether `ty` contains `target` anywhere (DuckDB's `ExpressionBinder::ContainsType`).
pub fn contains_type(ty: &LogicalType, target: LogicalTypeId) -> bool {
    if ty.id() == target {
        return true;
    }
    match ty.id() {
        LogicalTypeId::Struct | LogicalTypeId::Tuple | LogicalTypeId::Union => ty
            .struct_children()
            .unwrap_or_default()
            .iter()
            .skip(usize::from(ty.id() == LogicalTypeId::Union))
            .any(|(_, child)| contains_type(child, target)),
        LogicalTypeId::List | LogicalTypeId::Map | LogicalTypeId::Array => {
            ty.child_type().is_some_and(|child| contains_type(child, target))
        }
        _ => false,
    }
}

/// `ty` with every `target` replaced by `new_type` (DuckDB's `ExchangeType`).
pub fn exchange_type(ty: &LogicalType, target: LogicalTypeId, new_type: &LogicalType) -> LogicalType {
    if ty.id() == target {
        return new_type.clone();
    }
    match ty.id() {
        LogicalTypeId::Struct => LogicalType::struct_type(
            ty.struct_children()
                .unwrap_or_default()
                .iter()
                .map(|(name, child)| (name.clone(), exchange_type(child, target, new_type)))
                .collect(),
        ),
        LogicalTypeId::Tuple => LogicalType::tuple(
            ty.struct_children()
                .unwrap_or_default()
                .iter()
                .map(|(_, child)| exchange_type(child, target, new_type))
                .collect(),
        ),
        LogicalTypeId::Union => LogicalType::union_type(
            ty.struct_children()
                .unwrap_or_default()
                .iter()
                .skip(1)
                .map(|(name, child)| (name.clone(), exchange_type(child, target, new_type)))
                .collect(),
        ),
        LogicalTypeId::List => ty.child_type().map_or_else(
            || ty.clone(),
            |child| LogicalType::list(exchange_type(child, target, new_type)),
        ),
        LogicalTypeId::Map => match ty.map_key_value() {
            Some((key, value)) => LogicalType::map(
                exchange_type(key, target, new_type),
                exchange_type(value, target, new_type),
            ),
            None => ty.clone(),
        },
        LogicalTypeId::Array => match ty.array_child() {
            Some((child, size)) => LogicalType::array(exchange_type(child, target, new_type), size),
            None => ty.clone(),
        },
        _ => ty.clone(),
    }
}

/// "Parameter types could not be resolved" (DuckDB's `ParameterNotResolvedException`).
pub fn parameter_not_resolved() -> Error {
    Error::new(
        ErrorKind::ParameterNotResolved,
        "Parameter types could not be resolved",
    )
}

/// The unsupported-construct error at an expression's location (DuckDB's
/// `BinderException::Unsupported`).
pub fn unsupported(expr: &ParsedExpression, message: impl Into<ByteString>) -> BindError {
    Error::new_bytes(ErrorKind::Binder, message.into().into_bytes())
        .with_position(expr.query_location)
        .into()
}

/// Whether a function name is UNNEST (DuckDB's `IsUnnestFunction`).
pub fn is_unnest_function(name: impl AsRef<[u8]>) -> bool {
    matches!(name.as_ref(), b"unnest" | b"unlist")
}

/// The function a SQL value keyword stands for (`current_date` → `current_date()`)
/// (DuckDB's `GetSQLValueFunctionName`).
pub fn sql_value_function_name(column_name: impl AsRef<[u8]>) -> Option<&'static str> {
    Some(match column_name.as_ref().to_ascii_lowercase().as_slice() {
        b"current_catalog" => "current_catalog",
        b"current_date" => "current_date",
        b"current_schema" => "current_schema",
        b"current_role" => "current_role",
        b"current_time" => "get_current_time",
        b"current_timestamp" => "get_current_timestamp",
        b"current_user" => "current_user",
        b"localtime" => "current_localtime",
        b"localtimestamp" => "current_localtimestamp",
        b"session_user" => "session_user",
        b"user" => "user",
        _ => return None,
    })
}

/// A call with no arguments.
pub fn function_call(name: &str, children: Vec<ParsedExpression>) -> ParsedExpression {
    ParsedExpression::new(
        ExpressionType::Function,
        ParsedExpressionKind::Function(Box::new(FunctionExpression::new(
            roastedduck_ast::QualifiedName::new(name),
            children
                .into_iter()
                .map(roastedduck_ast::FunctionArgument::from_child)
                .collect(),
        ))),
    )
}

/// An operator expression with the given children.
pub fn operator_expression(
    expression_type: ExpressionType,
    children: Vec<ParsedExpression>,
) -> ParsedExpression {
    ParsedExpression::new(
        expression_type,
        ParsedExpressionKind::Operator(OperatorExpression { children }),
    )
}

/// The behaviour of an expression binder. Default methods are DuckDB's base
/// `ExpressionBinder`; specialised binders override the virtual parts.
pub trait ExpressionBinder: ColumnQualifier {
    /// The binder of the query level this expression binder works in.
    fn binder(&mut self) -> &mut Binder;
    /// The query levels enclosing this one.
    fn outer(&mut self) -> Option<&mut dyn Scope>;
    /// This binder as an enclosing level of subqueries bound inside it.
    fn as_scope(&mut self) -> &mut dyn Scope;
    fn state(&mut self) -> &mut ExpressionBinderState;
    fn state_ref(&self) -> &ExpressionBinderState;

    /// Binds one parsed node (DuckDB's virtual `BindExpression`).
    fn bind_expression(
        &mut self,
        expr: &mut ParsedExpression,
        depth: u64,
        root_expression: bool,
    ) -> Result<BindResult> {
        crate::binder::expression::bind_expression_base(self, expr, depth, root_expression)
    }

    /// Only query levels with GROUP BY expressions can own an outer group.
    fn has_compound_groups(&self) -> bool {
        false
    }

    fn is_group_alias(&self, _names: &[ByteString]) -> bool {
        false
    }

    fn bind_group_reference(&self, _expr: &ParsedExpression, _depth: u64) -> Result<Option<BindResult>> {
        Ok(None)
    }

    /// Resolves a column reference that names a select-list alias (DuckDB's
    /// `TryResolveAliasReference`); `None` if it is not one.
    fn try_resolve_alias_reference(
        &mut self,
        _expr: &mut ParsedExpression,
        _depth: u64,
        _root_expression: bool,
    ) -> Result<Option<BindResult>> {
        Ok(None)
    }

    /// `GROUPING(...)` (DuckDB's `BindGroupingFunction`).
    /// The error of a lambda function where the binder does not allow one (an override of
    /// DuckDB's `BindLambdaFunction`), or `None`.
    fn lambda_function_error(&self) -> Option<ByteString> {
        None
    }

    fn bind_grouping_function(&mut self, _expr: &mut ParsedExpression, _depth: u64) -> Result<BindResult> {
        Ok(BindResult::error("GROUPING function is not supported here"))
    }

    /// An aggregate call (DuckDB's `BindAggregate`); unsupported by default.
    fn bind_aggregate(
        &mut self,
        expr: &mut ParsedExpression,
        _functions: &roastedduck_function::AggregateFunctionSet,
        depth: u64,
    ) -> Result<BindResult> {
        let message = self.unsupported_aggregate_message();
        crate::binder::expression::bind_unsupported_expression(self, expr, depth, &message)
    }

    /// `UNNEST(...)` (DuckDB's `BindUnnest`); unsupported by default.
    fn bind_unnest(
        &mut self,
        expr: &mut ParsedExpression,
        depth: u64,
        _root_expression: bool,
    ) -> Result<BindResult> {
        let message = self.unsupported_unnest_message();
        crate::binder::expression::bind_unsupported_expression(self, expr, depth, &message)
    }

    /// A window function call; only some binders allow them. A binder that does not handle
    /// them reports them unsupported (2.0.1's `ExpressionBinder::BindExpression` WINDOW case;
    /// 1.5.6 had no case and raised `Not implemented`).
    fn bind_window(&mut self, expr: &mut ParsedExpression, depth: u64) -> Result<BindResult> {
        let message = self.unsupported_window_message();
        crate::binder::expression::bind_unsupported_expression(self, expr, depth, &message)
    }

    fn unsupported_aggregate_message(&self) -> roastedduck_common::ByteString {
        "Aggregate functions are not supported here".into()
    }

    fn unsupported_unnest_message(&self) -> String {
        "UNNEST not supported here".to_owned()
    }

    fn unsupported_window_message(&self) -> String {
        "Window functions are not supported here".to_owned()
    }

    /// The `(table index, column count)` of the UNNEST nodes bound so far, which lambda
    /// bodies may not reference (DuckDB's `SelectBinder::ThrowIfUnnestInLambda`).
    fn unnest_bindings(&self) -> Vec<(u64, u64)> {
        Vec::new()
    }

    /// The SQL value function a bare name stands for (DuckDB's `GetSQLValueFunction`).
    fn sql_value_function(&self, column_name: &[u8]) -> Option<ParsedExpression> {
        sql_value_function_name(column_name).map(|name| function_call(name, Vec::new()))
    }

    /// Binds `expr` in place at `depth`; returns the soft error if it fails
    /// (DuckDB's `ExpressionBinder::Bind(expr, depth, root)`).
    fn bind_in_place(
        &mut self,
        expr: &mut ParsedExpression,
        depth: u64,
        root_expression: bool,
    ) -> Result<Option<BindError>> {
        if is_bound(expr) {
            return Ok(None);
        }
        // A window function partly bound in an inner query cannot be retried here
        // (DuckDB's `WindowExpression::HasBoundedParts` check).
        if let ParsedExpressionKind::Window(window) = &expr.kind
            && (window.children().any(is_bound)
                || window.partitions.iter().any(is_bound)
                || window.orders.iter().any(|order| is_bound(&order.expression))
                || window.arg_orders.iter().any(|order| is_bound(&order.expression)))
        {
            return Ok(Some(unsupported(expr, "window expression is not supported here")));
        }
        let query_location = expr.query_location;
        let query_location_length = expr.query_location_length;
        let alias = expr.alias.clone();
        match self.bind_expression(expr, depth, root_expression)? {
            BindResult::Bound(mut bound) => {
                bound.query_location = query_location;
                bound.query_location_length = query_location_length;
                if !alias.is_empty() {
                    bound.alias.clone_from(&alias);
                }
                expr.alias = alias;
                set_bound(expr, bound);
                Ok(None)
            }
            BindResult::Unbound(error) => Ok(Some(error)),
        }
    }

    /// Binds a child, keeping the first error in `error` (DuckDB's `BindChild`).
    fn bind_child(
        &mut self,
        expr: &mut ParsedExpression,
        depth: u64,
        error: &mut Option<BindError>,
    ) -> Result<()> {
        let child_error = self.bind_in_place(expr, depth, false)?;
        if error.is_none() {
            *error = child_error;
        }
        Ok(())
    }

    /// Retries binding `expr` in the expression binders of enclosing queries, one level
    /// further out each time (DuckDB's `BindCorrelatedColumns`).
    fn bind_correlated_columns(
        &mut self,
        expr: &mut ParsedExpression,
        error: BindError,
    ) -> Result<Option<BindError>> {
        let mut bind_error = error;
        let mut depth = 1;
        let mut current = self.outer();
        while let Some(scope) = current {
            if scope.expression_binder().is_none() {
                current = scope.parts().1;
                continue;
            }
            let Some(outer_binder) = scope.expression_binder() else {
                return Err(Error::internal("expression binder disappeared"));
            };
            qualify_column_names(outer_binder.binder_ref(), expr)?;
            match outer_binder.bind_in_place(expr, depth, false)? {
                None => return Ok(None),
                Some(next_error) => bind_error = bind_error.combine(next_error),
            }
            depth += 1;
            current = outer_binder.outer();
        }
        Ok(Some(bind_error))
    }

    /// Binds a whole expression (DuckDB's `ExpressionBinder::Bind(expr, result_type, root)`):
    /// retries failures as correlated references, adds the cast to the target type, and
    /// replaces the `NULL` type by INTEGER outside of contexts that keep it.
    fn bind(&mut self, expr: &mut ParsedExpression, root_expression: bool) -> Result<Expression> {
        if let Some(error) = self.bind_in_place(expr, 0, root_expression)? {
            if let Some(correlated_error) = self.bind_correlated_columns(expr, error.clone())? {
                return Err(error.combine(correlated_error).error);
            }
            let bound = peek_bound(expr).ok_or_else(not_bound)?.clone();
            self.binder().extract_correlated_expressions(&bound);
        }
        let mut result = take_bound(expr)?;
        let target_type = self.state_ref().target_type.clone();
        if let Some(target) = target_type {
            let context = self.binder_ref().context.clone();
            result = add_cast_to_type(&context, result, &target, false)?;
        } else {
            if !self.binder_ref().can_contain_nulls()
                && contains_type(&result.return_type, LogicalTypeId::SqlNull)
            {
                let exchanged =
                    exchange_type(&result.return_type, LogicalTypeId::SqlNull, &LogicalType::INTEGER);
                let context = self.binder_ref().context.clone();
                result = add_cast_to_type(&context, result, &exchanged, false)?;
            }
            if result.return_type.id() == LogicalTypeId::Unknown {
                return Err(parameter_not_resolved());
            }
        }
        Ok(result)
    }

    /// Whether any column was bound (DuckDB's `HasBoundColumns`).
    fn has_bound_columns(&self) -> bool {
        !self.state_ref().bound_columns.is_empty()
    }
}

/// DuckDB's `ParsedExpression::IsScalar`: no column references, subqueries, DEFAULT or
/// positional references.
pub fn parsed_is_scalar(expr: &mut ParsedExpression) -> bool {
    match &expr.kind {
        ParsedExpressionKind::ColumnRef(_)
        | ParsedExpressionKind::Subquery(_)
        | ParsedExpressionKind::Default
        | ParsedExpressionKind::PositionalReference(_) => false,
        ParsedExpressionKind::Parameter(_) => true,
        _ => {
            let mut scalar = true;
            let _ = for_each_child(expr, &mut |child| {
                scalar &= parsed_is_scalar(child);
                Ok(())
            });
            scalar
        }
    }
}

/// DuckDB's `ParsedExpression::HasParameter`.
pub fn parsed_has_parameter(expr: &mut ParsedExpression) -> bool {
    if matches!(expr.kind, ParsedExpressionKind::Parameter(_)) {
        return true;
    }
    let mut found = false;
    let _ = for_each_child(expr, &mut |child| {
        found |= parsed_has_parameter(child);
        Ok(())
    });
    found
}

/// A constant of type `NULL`.
pub fn null_constant() -> Expression {
    Expression::constant(Value::null(LogicalType::SQLNULL))
}

/// Whether a parsed expression is a column reference that could be a select-list alias:
/// unqualified, or qualified with the table name `alias` (DuckDB's `IsPotentialAlias`).
pub fn is_potential_alias(names: &[ByteString]) -> bool {
    match names {
        [_] => true,
        [table, _] => table.eq_ignore_ascii_case("alias"),
        _ => false,
    }
}

/// Whether the expression class is a column reference.
pub const fn is_column_ref(expr: &ParsedExpression) -> bool {
    matches!(expr.kind.expression_class(), ExpressionClass::ColumnRef)
}
