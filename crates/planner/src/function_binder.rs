//! Overload resolution and binding of function calls (DuckDB's `FunctionBinder`), and the
//! type rules shared by the expression binders: implicit casts
//! (`BoundCastExpression::AddCastToType`), comparison types
//! (`BoundComparisonExpression::TryBindComparison`) and type unification.

use std::sync::{Arc, PoisonError};

use roastedduck_ast::ExpressionType;
use roastedduck_common::{CaseInsensitiveMap, Error, Result};
use roastedduck_function::{
    AggregateFunction, AggregateFunctionSet, BindInput, FunctionData, NullHandling, ScalarFunction,
    ScalarFunctionSet, TableFunction, TableFunctionSet, named_parameters_in_map_order,
};
use roastedduck_types::{LogicalType, LogicalTypeId, TypeInfo, Value};

use crate::context::ClientContext;
use crate::expression::{
    AggregateType, BoundAggregateExpression, BoundCastExpression, BoundOrderModifier, Expression,
    ExpressionKind,
};
use crate::expression_binder::{BindError, collation, expression_return_type, parameter_not_resolved};

/// Whether a type is usable as a cast target (DuckDB's `LogicalType::IsValid`).
fn is_valid_target(ty: &LogicalType) -> bool {
    !matches!(ty.id(), LogicalTypeId::Invalid | LogicalTypeId::Unknown)
}

/// Adds a cast of `expression` to `target` unless it already has that type
/// (DuckDB's `BoundCastExpression::AddCastToType`).
pub fn add_cast_to_type(
    context: &ClientContext,
    mut expression: Expression,
    target: &LogicalType,
    try_cast: bool,
) -> Result<Expression> {
    if let ExpressionKind::Parameter(parameter) = &expression.kind {
        let mut data = parameter
            .parameter_data
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if !is_valid_target(target) {
            data.return_type = LogicalType::INVALID;
        } else if matches!(data.return_type.id(), LogicalTypeId::Invalid) {
            // the parameter's type is unknown
        } else if data.return_type.id() == LogicalTypeId::Unknown {
            data.return_type = target.clone();
        } else if &data.return_type != target {
            if expression.return_type == data.return_type {
                // The inner cast pinned this occurrence. Preserve its type and
                // apply the outer conversion as a separate expression.
                drop(data);
                return wrap_cast(context, expression, target, try_cast);
            }
            // A different occurrence requested a conflicting parameter type.
            data.return_type = LogicalType::INVALID;
        }
        drop(data);
        expression.return_type = target.clone();
        return Ok(expression);
    }
    if matches!(expression.kind, ExpressionKind::Default) {
        expression.return_type = target.clone();
    }
    if !is_valid_target(target) {
        return Ok(expression);
    }
    if &expression_return_type(&expression) == target {
        return Ok(expression);
    }
    if target.id() == LogicalTypeId::List
        && expression.return_type.id() == LogicalTypeId::List
        && let (Some(target_child), Some(child)) = (target.child_type(), expression.return_type.child_type())
        && (target_child.id() == LogicalTypeId::Any || target_child == child)
    {
        return Ok(expression);
    }
    wrap_cast(context, expression, target, try_cast)
}

fn wrap_cast(
    context: &ClientContext,
    expression: Expression,
    target: &LogicalType,
    try_cast: bool,
) -> Result<Expression> {
    let bound_cast = context.casts.get_cast_function(&expression.return_type, target)?;
    let location = expression.query_location;
    let length = expression.query_location_length;
    let mut cast = Expression::new(
        ExpressionType::OperatorCast,
        target.clone(),
        ExpressionKind::Cast(Box::new(BoundCastExpression {
            materialization: false,
            default_cast: false,
            child: expression,
            try_cast,
            bound_cast,
        })),
    );
    cast.query_location = location;
    cast.query_location_length = length;
    Ok(cast)
}

/// The concrete type of a literal type (DuckDB's `LogicalType::NormalizeType`).
pub fn normalize_type(ty: &LogicalType) -> Result<LogicalType> {
    match ty.id() {
        LogicalTypeId::StringLiteral => Ok(LogicalType::VARCHAR),
        LogicalTypeId::IntegerLiteral => {
            Ok(ty.integer_literal_type().cloned().unwrap_or(LogicalType::INTEGER))
        }
        LogicalTypeId::Unknown => Err(parameter_not_resolved()),
        _ => Ok(ty.clone()),
    }
}

/// A function's rewrite of its bound call into another expression (see
/// `ScalarFunction::rewrite_expression`, which holds it type-erased).
pub struct RewriteExpression(
    #[allow(clippy::type_complexity, reason = "a callback signature")]
    pub  Box<dyn Fn(&ClientContext, Expression) -> Result<Expression> + Send + Sync>,
);

impl std::fmt::Debug for RewriteExpression {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RewriteExpression")
    }
}

impl RewriteExpression {
    /// The callback as the function's `rewrite_expression`.
    pub fn erased(
        rewrite: impl Fn(&ClientContext, Expression) -> Result<Expression> + Send + Sync + 'static,
    ) -> Arc<dyn std::any::Any + Send + Sync> {
        Arc::new(Self(Box::new(rewrite)))
    }
}

/// The common type of two types, or a Not implemented error (DuckDB's `MaxLogicalType`).
pub fn max_logical_type(
    context: &ClientContext,
    left: &LogicalType,
    right: &LogicalType,
) -> Result<LogicalType> {
    context.try_max_logical_type(left, right).ok_or_else(|| {
        Error::not_implemented(format!(
            "Cannot combine types {left} and {right} - an explicit cast is required"
        ))
    })
}

fn decimal_properties(ty: &LogicalType) -> Option<(u8, u8)> {
    if ty.id() == LogicalTypeId::SqlNull {
        return Some((0, 0));
    }
    ty.numeric_decimal_properties()
}

/// Types compared as numbers rather than strings when compared with a VARCHAR
/// (DuckDB's `SwitchVarcharComparison`).
fn switch_varchar_comparison(ty: &LogicalType) -> bool {
    use LogicalTypeId as L;
    matches!(
        ty.id(),
        L::Boolean
            | L::TinyInt
            | L::SmallInt
            | L::Integer
            | L::BigInt
            | L::HugeInt
            | L::Float
            | L::Double
            | L::Decimal
            | L::UTinyInt
            | L::USmallInt
            | L::UInteger
            | L::UBigInt
            | L::UHugeInt
            | L::Date
            | L::Time
            | L::TimestampSec
            | L::TimestampMs
            | L::Timestamp
            | L::TimestampNs
            | L::Interval
            | L::TimestampTz
            | L::TimestampTzNs
            | L::TimeTz
            | L::IntegerLiteral
    )
}

/// The type two sides of a comparison are compared at; `None` if they cannot be compared
/// (DuckDB's `BoundComparisonExpression::TryBindComparison`).
pub fn try_bind_comparison(
    context: &ClientContext,
    left: &LogicalType,
    right: &LogicalType,
    comparison: ExpressionType,
) -> Result<Option<LogicalType>> {
    let is_equality = matches!(
        comparison,
        ExpressionType::CompareEqual
            | ExpressionType::CompareNotequal
            | ExpressionType::CompareIn
            | ExpressionType::CompareNotIn
            | ExpressionType::CompareDistinctFrom
            | ExpressionType::CompareNotDistinctFrom
    );
    let result = if is_equality {
        LogicalType::force_max_logical_type(left, right)
    } else {
        match context.try_max_logical_type(left, right) {
            Some(result) => result,
            None => return Ok(None),
        }
    };
    match result.id() {
        LogicalTypeId::Decimal => {
            let (Some((left_width, left_scale)), Some((right_width, right_scale))) =
                (decimal_properties(left), decimal_properties(right))
            else {
                return Ok(Some(result));
            };
            let max_scale = left_scale.max(right_scale);
            let max_width_over_scale = (left_width - left_scale).max(right_width - right_scale);
            let max_width = left_width
                .max(right_width)
                .max(max_scale + max_width_over_scale)
                .min(38);
            Ok(Some(LogicalType::decimal(max_width, max_scale)))
        }
        LogicalTypeId::Varchar => {
            if left.id() != LogicalTypeId::Varchar && switch_varchar_comparison(left) {
                return normalize_type(left).map(Some);
            }
            if right.id() != LogicalTypeId::Varchar && switch_varchar_comparison(right) {
                return normalize_type(right).map(Some);
            }
            if let (Some(l), Some(r)) = (collation(left), collation(right))
                && l != r
            {
                return Err(Error::binder("Cannot combine types with different collation!"));
            }
            Ok(Some(result))
        }
        _ => Ok(Some(result)),
    }
}

/// Whether `ty` takes part in collation propagation: a VARCHAR without an alias
/// (`RequiresCollationPropagation`).
fn requires_collation_propagation(ty: &LogicalType) -> bool {
    ty.id() == LogicalTypeId::Varchar && ty.alias().is_none()
}

/// The collation of a VARCHAR type, empty without one (`StringType::GetCollation`).
fn collation_of(ty: &LogicalType) -> &[u8] {
    collation(ty).unwrap_or(b"")
}

/// A function signature for overload resolution (DuckDB's `SimpleFunction`).
pub trait FunctionSignature {
    fn name(&self) -> &[u8];
    fn arguments(&self) -> &[LogicalType];
    fn required_arguments(&self) -> usize {
        self.arguments().len()
    }
    fn varargs(&self) -> Option<&LogicalType>;
    /// How the overload prints in error messages (DuckDB's `ToString`).
    fn signature(&self) -> roastedduck_common::ByteString;
}

/// `name(A, B[, [C...]])` (DuckDB's `Function::CallToString`).
pub fn call_to_string(name: &str, arguments: &[LogicalType], varargs: Option<&LogicalType>) -> String {
    let mut parts: Vec<String> = arguments.iter().map(ToString::to_string).collect();
    if let Some(varargs) = varargs
        && varargs.id() != LogicalTypeId::Invalid
    {
        parts.push(format!("[{varargs}...]"));
    }
    format!("{name}({})", parts.join(", "))
}

/// Native byte-preserving call rendering for catalog names and diagnostics.
pub fn call_to_bytes(
    name: impl AsRef<[u8]>,
    arguments: &[LogicalType],
    varargs: Option<&LogicalType>,
) -> roastedduck_common::ByteString {
    let mut parts: Vec<_> = arguments.iter().map(LogicalType::to_bytes).collect();
    if let Some(varargs) = varargs.filter(|ty| ty.id() != LogicalTypeId::Invalid) {
        parts.push(roastedduck_common::byte_format!("[{}...]", varargs.to_bytes()));
    }
    roastedduck_common::byte_format!(
        "{}({})",
        name.as_ref(),
        roastedduck_common::ByteString::join(&parts, b", ")
    )
}

impl FunctionSignature for ScalarFunction {
    fn name(&self) -> &[u8] {
        self.name.as_bytes()
    }

    fn arguments(&self) -> &[LogicalType] {
        &self.arguments
    }

    fn varargs(&self) -> Option<&LogicalType> {
        self.varargs.as_ref()
    }

    fn signature(&self) -> roastedduck_common::ByteString {
        if self.named_varargs && let Some(ty) = &self.varargs {
            return roastedduck_common::byte_format!(
                "{}(**kwargs {}) -> {}", self.name.as_bytes(), ty, self.return_type
            );
        }
        roastedduck_common::byte_format!(
            "{} -> {}",
            call_to_bytes(self.name.as_bytes(), &self.arguments, self.varargs.as_ref()),
            self.return_type
        )
    }
}

impl FunctionSignature for AggregateFunction {
    fn name(&self) -> &[u8] {
        self.name.as_bytes()
    }

    fn arguments(&self) -> &[LogicalType] {
        &self.arguments
    }

    fn required_arguments(&self) -> usize {
        self.arguments.len().saturating_sub(self.trailing_defaults.len())
    }

    fn varargs(&self) -> Option<&LogicalType> {
        self.varargs.as_ref()
    }

    fn signature(&self) -> roastedduck_common::ByteString {
        roastedduck_common::byte_format!(
            "{} -> {}",
            call_to_bytes(self.name.as_bytes(), &self.arguments, self.varargs.as_ref()),
            self.return_type
        )
    }
}

impl FunctionSignature for TableFunction {
    fn name(&self) -> &[u8] {
        self.name.as_bytes()
    }

    fn arguments(&self) -> &[LogicalType] {
        &self.arguments
    }

    fn varargs(&self) -> Option<&LogicalType> {
        self.varargs.as_ref()
    }

    fn signature(&self) -> roastedduck_common::ByteString {
        use roastedduck_ast::keyword::write_optionally_quoted;
        let mut parts = Vec::new();
        for (i, ty) in self.arguments.iter().enumerate() {
            if let Some(name) = self.positional_only_names.get(i) {
                parts.push(format!("{} {ty}", write_optionally_quoted(name)));
                if i + 1 == self.positional_only_names.len() {
                    parts.push("/".to_owned());
                }
            } else {
                parts.push(ty.to_string());
            }
        }
        parts.extend(
            named_parameters_in_map_order(&self.named_parameters).map(|(name, ty)| format!("{name} : {ty}")),
        );
        let name = if self.positional_only_names.is_empty() {
            self.name.to_string()
        } else {
            write_optionally_quoted(&self.name)
        };
        format!("{name}({})", parts.join(", ")).into()
    }
}

impl FunctionSignature for roastedduck_function::PragmaFunction {
    fn name(&self) -> &[u8] {
        self.name.as_bytes()
    }

    fn arguments(&self) -> &[LogicalType] {
        &self.arguments
    }

    fn varargs(&self) -> Option<&LogicalType> {
        self.varargs.as_ref()
    }

    /// `PragmaFunction::ToString`.
    fn signature(&self) -> roastedduck_common::ByteString {
        match self.pragma_type {
            roastedduck_function::PragmaType::Statement => {
                roastedduck_common::byte_format!("PRAGMA {}", self.name.as_bytes())
            }
            roastedduck_function::PragmaType::Call => {
                let mut parts: Vec<String> = self.arguments.iter().map(ToString::to_string).collect();
                parts.extend(
                    named_parameters_in_map_order(&self.named_parameters)
                        .map(|(name, ty)| format!("{name} : {ty}")),
                );
                roastedduck_common::byte_format!("PRAGMA {}({})", self.name.as_bytes(), parts.join(", "))
            }
        }
    }
}

pub use roastedduck_function::client::bind_index_key;

/// Binds calls against function sets (DuckDB's `FunctionBinder`).
#[derive(Debug)]
pub struct FunctionBinder<'a> {
    context: &'a ClientContext,
    /// The lambda argument of the call being bound, for lambda functions.
    lambda: Option<roastedduck_function::LambdaInput>,
}

impl<'a> FunctionBinder<'a> {
    pub fn new(context: &'a ClientContext) -> Self {
        Self {
            context,
            lambda: None,
        }
    }

    /// A binder for a lambda function call whose lambda argument is `lambda`.
    #[must_use]
    pub fn with_lambda(mut self, lambda: roastedduck_function::LambdaInput) -> Self {
        self.lambda = Some(lambda);
        self
    }

    fn implicit_cast_cost(&self, from: &LogicalType, to: &LogicalType) -> i64 {
        let cost = self.context.casts.implicit_cast_cost(from, to);
        if cost < 0
            && self.context.config.old_implicit_casting
            && from.id() != LogicalTypeId::Blob
            && to.id() == LogicalTypeId::Varchar
        {
            // Costlier than any other candidate, including binding a template.
            return 10_000_000_000;
        }
        cost
    }

    /// The cost of calling a variadic overload (DuckDB's `BindVarArgsFunctionCost`).
    fn varargs_cost<F: FunctionSignature>(&self, function: &F, arguments: &[LogicalType]) -> Option<u64> {
        if arguments.len() < function.arguments().len() {
            return None;
        }
        let varargs = function.varargs()?;
        let mut cost = 0u64;
        for (i, argument) in arguments.iter().enumerate() {
            let target = function.arguments().get(i).unwrap_or(varargs);
            if argument == target {
                continue;
            }
            let cast_cost = self.implicit_cast_cost(argument, target);
            if cast_cost < 0 {
                return None;
            }
            cost += cast_cost as u64;
        }
        Some(cost)
    }

    /// The cost of calling an overload with `arguments`, or `None` if impossible
    /// (DuckDB's `BindFunctionCost`).
    pub fn function_cost<F: FunctionSignature>(
        &self,
        function: &F,
        arguments: &[LogicalType],
    ) -> Option<u64> {
        if function
            .varargs()
            .is_some_and(|varargs| varargs.id() != LogicalTypeId::Invalid)
        {
            return self.varargs_cost(function, arguments);
        }
        if !(function.required_arguments()..=function.arguments().len()).contains(&arguments.len()) {
            return None;
        }
        let mut cost = 0u64;
        let mut has_parameter = false;
        for (argument, target) in arguments.iter().zip(function.arguments()) {
            if argument.id() == LogicalTypeId::Unknown {
                has_parameter = true;
                continue;
            }
            let cast_cost = self.implicit_cast_cost(argument, target);
            if cast_cost < 0 {
                return None;
            }
            cost += cast_cost as u64;
        }
        Some(if has_parameter { 0 } else { cost })
    }

    fn no_matching_function<F: FunctionSignature>(name: &[u8], functions: &[F], arguments: &[LogicalType]) -> Error {
        let call = call_to_bytes(name, arguments, None);
        let signatures: Vec<roastedduck_common::ByteString> =
            functions.iter().map(FunctionSignature::signature).collect();
        Self::no_matching_signature(name, call, &signatures)
    }

    pub(crate) fn no_matching_signature(
        name: &[u8],
        call: roastedduck_common::ByteString,
        signatures: &[roastedduck_common::ByteString],
    ) -> Error {
        let list =
            signatures
                .iter()
                .fold(roastedduck_common::ByteString::new(), |mut list, signature| {
                    list.push_bytes(roastedduck_common::byte_format!("\t{signature}\n"));
                    list
                });
        // `BinderException::NoMatchingFunction`, caught into the binder's `ErrorData`;
        // every function set lives in the system catalog's main schema.
        Error::binder(roastedduck_common::byte_format!(
            "No function matches the given name and argument types '{call}'. You might need to add \
             explicit type casts.\n\tCandidate functions:\n{list}"
        ))
        .with_subtype("NO_MATCHING_FUNCTION")
        .with_extra_info("name", name)
        .with_extra_info("catalog", "system")
        .with_extra_info("schema", "main")
        .with_extra_info("call", call)
        .with_extra_info(
            "candidates",
            roastedduck_common::ByteString::join(signatures, b","),
        )
        .with_extra_info_round_trip()
    }

    /// The best overload for `arguments` (DuckDB's `BindFunctionFromArguments`): `Ok(Err)`
    /// is a soft "no function matches"/"could not choose" error.
    pub fn bind_function<F: FunctionSignature>(
        &self,
        name: impl AsRef<[u8]>,
        functions: &[F],
        arguments: &[LogicalType],
    ) -> Result<std::result::Result<usize, Error>> {
        Self::select_overload(name.as_ref(), functions, arguments, |function| {
            self.function_cost(function, arguments)
        })
    }

    fn select_overload<F: FunctionSignature>(
        name: &[u8],
        functions: &[F],
        arguments: &[LogicalType],
        cost: impl Fn(&F) -> Option<u64>,
    ) -> Result<std::result::Result<usize, Error>> {
        let mut lowest_cost = u64::MAX;
        let mut candidates: Vec<usize> = Vec::new();
        let mut best = None;
        for (index, function) in functions.iter().enumerate() {
            let Some(cost) = cost(function) else {
                continue;
            };
            if cost == lowest_cost {
                candidates.push(index);
                continue;
            }
            if cost > lowest_cost {
                continue;
            }
            candidates.clear();
            lowest_cost = cost;
            best = Some(index);
        }
        let Some(best) = best else {
            return Ok(Err(Self::no_matching_function(name, functions, arguments)));
        };
        candidates.push(best);
        if candidates.len() > 1 {
            if arguments
                .iter()
                .any(|argument| argument.id() == LogicalTypeId::Unknown)
            {
                return Err(parameter_not_resolved());
            }
            let call = call_to_bytes(name, arguments, None);
            let list = candidates
                .iter()
                .fold(roastedduck_common::ByteString::new(), |mut list, &index| {
                    list.push_bytes(roastedduck_common::byte_format!(
                        "\t{}\n",
                        functions[index].signature()
                    ));
                    list
                });
            return Ok(Err(Error::binder(roastedduck_common::byte_format!(
                "Could not choose a best candidate function for the function call \"{call}\". In order to select \
                 one, please add explicit type casts.\n\tCandidate functions:\n{list}"
            ))));
        }
        Ok(Ok(best))
    }

    /// The binder's argument types of `children` (DuckDB's `GetLogicalTypesFromExpressions`).
    pub fn argument_types(children: &[Expression]) -> Vec<LogicalType> {
        children.iter().map(expression_return_type).collect()
    }

    /// The input of a bind callback.
    fn bind_input(
        &self,
        children: &[Expression],
        errors: &mut Vec<(usize, Error)>,
    ) -> (Vec<LogicalType>, Vec<Option<Value>>) {
        let types = children.iter().map(|child| child.return_type.clone()).collect();
        let constants = children
            .iter()
            .enumerate()
            .map(|(index, child)| {
                if !child.is_foldable() {
                    return None;
                }
                match self.context.evaluator.evaluate_scalar(child) {
                    Ok(value) => Some(value),
                    Err(error) => {
                        errors.push((index, error));
                        None
                    }
                }
            })
            .collect();
        (types, constants)
    }

    /// Casts `children` to the overload's argument types (DuckDB's `CastToFunctionArguments`).
    fn cast_to_arguments(
        &self,
        name: impl AsRef<[u8]>,
        arguments: &mut [LogicalType],
        varargs: &mut Option<LogicalType>,
        children: Vec<Expression>,
    ) -> Result<Vec<Expression>> {
        let name = name.as_ref();
        for argument in arguments.iter_mut().chain(varargs.iter_mut()) {
            prepare_type_for_cast(argument);
        }
        let mut result = Vec::with_capacity(children.len());
        for (i, child) in children.into_iter().enumerate() {
            let target = arguments.get(i).or(varargs.as_ref()).cloned().unwrap_or_default();
            if matches!(
                target.id(),
                LogicalTypeId::StringLiteral | LogicalTypeId::IntegerLiteral
            ) {
                return Err(Error::internal(roastedduck_common::byte_format!(
                    "Function {name} returned a STRING_LITERAL or INTEGER_LITERAL type - return an explicit type \
                     instead"
                )));
            }
            let target = if target.id() == LogicalTypeId::List && child.return_type.id() == LogicalTypeId::Array {
                resolve_parameter_type(&target, &child.return_type)
            } else {
                target
            };
            if child.return_type.id() == LogicalTypeId::Lambda
                || !requires_cast(&child.return_type, &target)
                || target.contains_type(|ty| ty.id() == LogicalTypeId::Any)
            {
                result.push(child);
            } else {
                result.push(add_cast_to_type(self.context, child, &target, false)?);
            }
        }
        Ok(result)
    }

    /// Binds a call to the scalar function set (DuckDB's `BindScalarFunction(entry, ...)`):
    /// `Ok(Err)` is a soft error when no overload matches.
    pub fn bind_scalar_function(
        &self,
        functions: &ScalarFunctionSet,
        children: Vec<Expression>,
        is_operator: bool,
    ) -> Result<std::result::Result<Expression, BindError>> {
        let types = Self::argument_types(&children);
        let index = match self.bind_function(&*functions.name, &functions.functions, &types)? {
            Ok(index) => index,
            Err(error) => return Ok(Err(error.into())),
        };
        if functions.functions[index].named_varargs && children.iter().any(|child| child.alias.is_empty()) {
            return Ok(Err(Self::no_matching_function(
                functions.name.as_bytes(), &functions.functions, &types,
            ).into()));
        }
        self.bind_scalar_candidate(functions.functions[index].clone(), children, is_operator)
    }

    /// Resolve keyword positions before calculating overload costs. Names
    /// belong to the parsed arguments, not aliases assigned during binding.
    pub(crate) fn bind_named_scalar(
        &self,
        functions: &ScalarFunctionSet,
        arguments: &[roastedduck_ast::FunctionArgument],
        children: Vec<Expression>,
        is_operator: bool,
    ) -> Result<std::result::Result<Expression, BindError>> {
        let types = Self::argument_types(&children);
        let layout = |function: &ScalarFunction| -> Option<Vec<usize>> {
            if function.parameter_names.len() != arguments.len() {
                return None;
            }
            let mut order = vec![usize::MAX; arguments.len()];
            let mut named = false;
            for (i, arg) in arguments.iter().enumerate() {
                let slot = if arg.name.is_empty() {
                    if named {
                        return None;
                    }
                    i
                } else {
                    named = true;
                    function
                        .parameter_names
                        .iter()
                        .position(|name| name.as_bytes().eq_ignore_ascii_case(arg.name.as_bytes()))?
                };
                if order[slot] != usize::MAX {
                    return None;
                }
                order[slot] = i;
            }
            Some(order)
        };
        let choice = Self::select_overload(
            functions.name.as_bytes(),
            &functions.functions,
            &types,
            |candidate| {
                let ordered: Vec<_> = layout(candidate)?.into_iter().map(|i| types[i].clone()).collect();
                self.function_cost(candidate, &ordered)
            },
        )?;
        let index = match choice {
            Ok(index) => index,
            Err(error) => return Ok(Err(error.into())),
        };
        let function = functions.functions[index].clone();
        let order = layout(&function).ok_or_else(|| Error::internal("Missing keyword layout"))?;
        let mut children: Vec<_> = children.into_iter().map(Some).collect();
        let ordered = order.into_iter().map(|i| children[i].take().ok_or_else(|| Error::internal("Duplicate scalar argument"))).collect::<Result<_>>()?;
        self.bind_scalar_candidate(function, ordered, is_operator)
    }

    fn bind_scalar_candidate(
        &self,
        function: ScalarFunction,
        children: Vec<Expression>,
        is_operator: bool,
    ) -> Result<std::result::Result<Expression, BindError>> {
        if function.null_handling == NullHandling::Default {
            // DuckDB's `NullReturnType`: the return type if it is complete (`IsComplete`: a
            // DECIMAL without width and scale, a template or ANY is not), else SQLNULL.
            let complete = function.return_type.is_complete() && !is_templated(&function.return_type);
            let null_type = if complete {
                function.return_type.clone()
            } else {
                LogicalType::SQLNULL
            };
            if children
                .iter()
                .any(|child| child.return_type.id() == LogicalTypeId::SqlNull)
            {
                return Ok(Ok(Expression::constant(Value::null(null_type))));
            }
            let has_null_constant = children.iter().any(|child| {
                child.is_foldable()
                    && self
                        .context
                        .evaluator
                        .evaluate_scalar(child)
                        .is_ok_and(|value| value.is_null())
            });
            if has_null_constant {
                if complete {
                    // A typed NULL retains the result collation. Skip argument
                    // casts and catalog-dependent bind callbacks on this path.
                    let mut function = function;
                    if requires_collation_propagation(&function.return_type)
                        && function.collation_handling == roastedduck_function::CollationHandling::PropagateCollations
                    {
                        self.handle_collations(&mut function, children)?;
                    }
                    return Ok(Ok(Expression::constant(Value::null(function.return_type))));
                }
                // DuckDB 2.0.1: a typed NULL argument keeps the return type the function
                // resolves to (`ResolveScalarFunctionTypes`), e.g. `NULL::VARCHAR || 'z'`
                // is a VARCHAR NULL and `NULL::DECIMAL(18,3) + 1.5` a DECIMAL(19,3) NULL. The
                // errors of a `resolve_types` callback are raised (`round(x, NULL::INTEGER)`:
                // the precision must not be NULL); DuckDB does not run other binds here, so
                // their errors are not.
                // An unconstrained ANY result supplied only by a bind callback
                // (e.g. union_extract) has no resolved type at NULL folding time.
                if function.return_type.id() == LogicalTypeId::Any && !function.resolves_types {
                    return Ok(Ok(Expression::constant(Value::null(LogicalType::SQLNULL))));
                }
                let resolves_types = function.resolves_types;
                let bound = self.bind_scalar_overload(function, children, is_operator);
                let resolved = if resolves_types {
                    bound?.return_type
                } else {
                    bound.map_or(LogicalType::SQLNULL, |bound| bound.return_type)
                };
                let resolved = if resolved.is_complete() && !is_templated(&resolved) {
                    resolved
                } else {
                    LogicalType::SQLNULL
                };
                return Ok(Ok(Expression::constant(Value::null(resolved))));
            }
        }
        self.bind_scalar_overload(function, children, is_operator).map(Ok)
    }

    /// DuckDB's `HandleCollations`: a VARCHAR result inherits the arguments' collation,
    /// and functions such as `like` apply the combinable collations to their arguments.
    fn handle_collations(
        &self,
        function: &mut ScalarFunction,
        children: Vec<Expression>,
    ) -> Result<Vec<Expression>> {
        use roastedduck_function::CollationHandling;
        if function.collation_handling == CollationHandling::IgnoreCollations {
            return Ok(children);
        }
        let mut collations = crate::collation_binding::FunctionCollations::default();
        if function.collation_handling == CollationHandling::PropagateCollations {
            if requires_collation_propagation(&function.return_type) {
                for child in &children {
                    if requires_collation_propagation(&child.return_type) {
                        collations.extract(&child.return_type, &child.return_type)?;
                    }
                }
                function.return_type = collations.apply(&function.return_type);
            }
            return Ok(children);
        }
        let targets = children
            .iter()
            .enumerate()
            .map(|(index, child)| {
                function
                    .arguments
                    .get(index)
                    .or(function.varargs.as_ref())
                    .filter(|ty| ty.is_complete())
                    .unwrap_or(&child.return_type)
                    .clone()
            })
            .collect::<Vec<_>>();
        for (child, target) in children.iter().zip(&targets) {
            collations.extract(&child.return_type, target)?;
        }
        if collations.is_empty() && roastedduck_function::client::binding_index_key() {
            return Ok(children);
        }
        if requires_collation_propagation(&function.return_type) {
            function.return_type = collations.apply(&function.return_type);
        }
        children
            .into_iter()
            .zip(targets)
            .enumerate()
            .map(|(index, (child, target))| {
                let ty = collations.apply(&target);
                let mut child = add_cast_to_type(self.context, child, &ty, false)?;
                if requires_collation_propagation(&child.return_type) {
                    child.set_return_type(ty.clone());
                }
                let (child, pushed) = crate::collation_binding::push_collation_with(
                    self.context,
                    child,
                    &ty,
                    crate::collation_binding::CollationType::CombinableCollations,
                )?;
                // A comparison key can change the physical representation
                // (for example VARIANT becomes BLOB). Do not cast it back.
                if pushed && let Some(argument) = function.arguments.get_mut(index) {
                    *argument = child.return_type.clone();
                }
                Ok(child)
            })
            .collect()
    }

    /// Binds a call to one chosen overload (DuckDB's `BindScalarFunction(ScalarFunction, ...)`).
    pub fn bind_scalar_overload(
        &self,
        mut function: ScalarFunction,
        mut children: Vec<Expression>,
        is_operator: bool,
    ) -> Result<Expression> {
        resolve_template_types(
            function.name.as_bytes(),
            &mut function.arguments,
            &mut function.varargs,
            &mut function.return_type,
            &children,
            self.context.config.old_implicit_casting,
        )?;
        let mut bind_info: Option<Arc<dyn FunctionData>> = None;
        let mut dropped_arguments: Vec<(usize, Expression)> = Vec::new();
        let original_name = function.name.clone();
        if let Some(bind) = function.bind.clone() {
            let mut constant_errors = Vec::new();
            let (argument_types, constants) = self.bind_input(&children, &mut constant_errors);
            let aliases: Vec<roastedduck_common::ByteString> =
                children.iter().map(|child| child.alias.clone()).collect();
            let names: Vec<roastedduck_common::ByteString> = children.iter().map(expression_name).collect();
            bind_info = bind(
                &mut function,
                &BindInput {
                    argument_types: &argument_types,
                    constants: &constants,
                    constant_errors: &constant_errors,
                    aliases: &aliases,
                    names: &names,
                    client: &self.context.function_client,
                    binder: Some(self.context as &dyn std::any::Any),
                    arguments: Some(&children as &dyn std::any::Any),
                    aggregates: Some(self.context as &dyn roastedduck_function::AggregateResolver),
                    lambda: self.lambda.as_ref(),
                },
            )?;
            if let Some(unary) = function
                .rewrite_expression
                .as_deref()
                .and_then(|rewrite| rewrite.downcast_ref::<roastedduck_function::UnarySpecialization>())
            {
                if unary.argument >= children.len() || children.len() < 2 {
                    return Err(Error::internal("Invalid unary specialization"));
                }
                let lookup = self
                    .context
                    .get_entry(
                        "system",
                        &roastedduck_ast::SchemaKey::main(),
                        roastedduck_catalog::CatalogType::ScalarFunction,
                        unary.name,
                        false,
                    )?
                    .ok_or_else(|| Error::internal("Missing unary specialization"))?;
                let roastedduck_catalog::EntryKind::ScalarFunction(set) = &lookup.entry.kind else {
                    return Err(Error::binder(format!("{} is not a scalar function", unary.name)));
                };
                return self
                    .bind_scalar_function(set, vec![children.remove(unary.argument)], false)?
                    .map_err(|error| error.error);
            }
            for (index, target) in std::mem::take(&mut function.argument_casts) {
                let child = children.remove(index);
                children.insert(index, add_cast_to_type(self.context, child, &target, false)?);
            }
            // The bind may have dropped arguments (DuckDB's `EraseArgument`).
            let mut positions: Vec<usize> = (0..children.len()).collect();
            for index in std::mem::take(&mut function.erased_arguments) {
                dropped_arguments.push((positions.remove(index), children.remove(index)));
            }
            if function.varargs.is_none() && children.len() > function.arguments.len() {
                for (position, child) in positions
                    .split_off(function.arguments.len())
                    .into_iter()
                    .zip(children.split_off(function.arguments.len()))
                {
                    dropped_arguments.push((position, child));
                }
            }
        }
        check_template_types_resolved(
            function.name.as_bytes(),
            &function.arguments,
            function.varargs.as_ref(),
            &function.return_type,
        )?;
        let argument_types: Vec<LogicalType> =
            children.iter().map(|child| child.return_type.clone()).collect();
        // Check before bind_expression can replace the function (for
        // instance getvariable) with a session-specific constant.
        if function.stability == roastedduck_function::Stability::ConsistentWithinQuery
            || bind_info.as_deref().is_some_and(FunctionData::requires_rebind)
        {
            roastedduck_function::client::note_session_dependency();
        }
        if let Some(bind_expression) = &function.bind_expression
            && let Some(value) = bind_expression(bind_info.as_deref(), &argument_types)?
        {
            return Ok(Expression::constant(value));
        }
        let children = self.handle_collations(&mut function, children)?;
        let mut arguments = std::mem::take(&mut function.arguments);
        let mut varargs = function.varargs.take();
        let children =
            self.cast_to_arguments(function.name.as_bytes(), &mut arguments, &mut varargs, children)?;
        function.arguments = arguments;
        function.varargs = varargs;
        let rewrite = function.rewrite_expression.clone();
        let derived_lambda = function.derived_lambda.take();
        // A bind that swapped in an unnamed implementation keeps the call's name (2.0.1 keeps
        // the definition apart from the implementation).
        if function.name.is_empty() {
            function.name = original_name.clone();
        }
        let mut bound = Expression::function(function, children, bind_info, is_operator);
        if let ExpressionKind::Function(function) = &mut bound.kind {
            function.dropped_arguments = dropped_arguments;
        }
        if let Some(derived) = derived_lambda
            && let Some(body) = derived.downcast_ref::<Expression>()
            && let ExpressionKind::Function(function) = &mut bound.kind
        {
            function.lambda = Some(Box::new(body.clone()));
        }
        match rewrite
            .as_deref()
            .and_then(|rewrite| rewrite.downcast_ref::<RewriteExpression>())
        {
            Some(rewrite) => (rewrite.0)(self.context, bound),
            None => Ok(bound),
        }
    }

    /// Binds an aggregate call to a chosen overload (DuckDB's `BindAggregateFunction`).
    pub fn bind_aggregate_function(
        &self,
        mut function: AggregateFunction,
        mut children: Vec<Expression>,
        filter: Option<Expression>,
        aggr_type: AggregateType,
        order_bys: Option<BoundOrderModifier>,
    ) -> Result<Expression> {
        // Defaults stay in the expression tree and participate in binding and serialization.
        for index in children.len()..function.arguments.len() {
            let Some(value) = function.argument_default(index) else {
                break;
            };
            children.push(Expression::constant(value.clone()));
        }
        resolve_template_types(
            function.name.as_bytes(),
            &mut function.arguments,
            &mut function.varargs,
            &mut function.return_type,
            &children,
            self.context.config.old_implicit_casting,
        )?;
        let mut bind_info = None;
        let mut dropped_arguments: Vec<(usize, Expression)> = Vec::new();
        let original_name = function.name.clone();
        self.push_aggregate_collations(&mut function, &mut children, aggr_type)?;
        if let Some(bind) = function.bind.clone() {
            let mut constant_errors = Vec::new();
            let (argument_types, constants) = self.bind_input(&children, &mut constant_errors);
            let aliases: Vec<roastedduck_common::ByteString> =
                children.iter().map(|child| child.alias.clone()).collect();
            let names: Vec<roastedduck_common::ByteString> = children.iter().map(expression_name).collect();
            bind_info = bind(
                &mut function,
                &BindInput {
                    argument_types: &argument_types,
                    constants: &constants,
                    constant_errors: &constant_errors,
                    aliases: &aliases,
                    names: &names,
                    client: &self.context.function_client,
                    binder: Some(self.context as &dyn std::any::Any),
                    arguments: Some(&children as &dyn std::any::Any),
                    aggregates: Some(self.context as &dyn roastedduck_function::AggregateResolver),
                    lambda: self.lambda.as_ref(),
                },
            )?;
            // The bind may have dropped arguments.
            if children.len() > function.arguments.len() {
                let start = function.arguments.len();
                dropped_arguments = children
                    .split_off(start)
                    .into_iter()
                    .enumerate()
                    .map(|(index, child)| (start + index, child))
                    .collect();
            }
        }
        check_template_types_resolved(
            function.name.as_bytes(),
            &function.arguments,
            function.varargs.as_ref(),
            &function.return_type,
        )?;
        let mut arguments = std::mem::take(&mut function.arguments);
        let mut varargs = function.varargs.take();
        let children =
            self.cast_to_arguments(function.name.as_bytes(), &mut arguments, &mut varargs, children)?;
        function.arguments = arguments;
        function.varargs = varargs;
        if function.name.is_empty() {
            function.name = original_name;
        }
        let return_type = function.return_type.clone();
        Ok(Expression::new(
            ExpressionType::BoundAggregate,
            return_type,
            ExpressionKind::Aggregate(Box::new(BoundAggregateExpression {
                function,
                children,
                bind_info,
                aggr_type,
                filter,
                order_bys,
                dropped_arguments,
            })),
        ))
    }

    /// The collation handling of DuckDB's aggregate binds (`BindMinMax`,
    /// `ArgMinMaxBase::Bind`, and `BindAggregateFunction`'s `PUSH_DISTINCT_COLLATIONS`): see
    /// [`roastedduck_function::AggregateCollation`].
    fn push_aggregate_collations(
        &self,
        function: &mut AggregateFunction,
        children: &mut Vec<Expression>,
        aggr_type: AggregateType,
    ) -> Result<()> {
        use crate::collation_binding::{CollationType, push_collation_with};
        match function.collation {
            roastedduck_function::AggregateCollation::None => {}
            roastedduck_function::AggregateCollation::PushDistinct => {
                // A DISTINCT call takes the arguments' comparison keys.
                if aggr_type == AggregateType::Distinct {
                    for child in children.iter_mut() {
                        let ty = child.return_type.clone();
                        let original =
                            std::mem::replace(child, Expression::constant(Value::null(LogicalType::SQLNULL)));
                        *child =
                            push_collation_with(self.context, original, &ty, CollationType::AllCollations)?.0;
                    }
                }
            }
            roastedduck_function::AggregateCollation::Argument(index) => {
                // 2.0.1 `ArgMinMaxBase::Bind` / `ArgMinMaxNBind` push the ordering argument's
                // collation whatever its type (TIMETZ, BIT and VARIANT order by their keys).
                if let Some(child) = children.get_mut(index) {
                    let ty = child.return_type.clone();
                    let original =
                        std::mem::replace(child, Expression::constant(Value::null(LogicalType::SQLNULL)));
                    *child =
                        push_collation_with(self.context, original, &ty, CollationType::AllCollations)?.0;
                }
            }
            roastedduck_function::AggregateCollation::MinMax => {
                let Some(first) = children.first() else {
                    return Ok(());
                };
                // 2.0.1 `MinMaxUsesCollation`: BIT, TIMETZ and VARIANT use their byte-comparable keys,
                // so min/max follows the order of comparisons and ORDER BY; VARCHAR when collated
                // (the generic non-VARCHAR path is DuckDB's internal #8704). Nested keys
                // depend on the comparisons required by their individual fields.
                let id = first.return_type.id();
                let varchar_collation = id == LogicalTypeId::Varchar
                    && (!collation_of(&first.return_type).is_empty()
                        || !self.context.config.default_collation.is_empty());
                let nested = matches!(
                    id,
                    LogicalTypeId::Struct | LogicalTypeId::Tuple | LogicalTypeId::List | LogicalTypeId::Array
                );
                if !(matches!(id, LogicalTypeId::Bit | LogicalTypeId::TimeTz | LogicalTypeId::Variant)
                    || varchar_collation
                    || nested)
                {
                    return Ok(());
                }
                let ty = first.return_type.clone();
                let (collated, pushed) =
                    push_collation_with(self.context, first.clone(), &ty, CollationType::AllCollations)?;
                if !pushed {
                    return Ok(());
                }
                let name = if &*function.name == "min" {
                    "arg_min"
                } else {
                    "arg_max"
                };
                let lookup = self.context.get_entry(
                    "system",
                    &roastedduck_ast::SchemaKey::main(),
                    roastedduck_catalog::CatalogType::AggregateFunction,
                    name,
                    true,
                )?;
                let Some(roastedduck_catalog::EntryKind::AggregateFunction(functions)) =
                    lookup.as_ref().map(|lookup| &lookup.entry.kind)
                else {
                    return Err(Error::not_implemented(format!(
                        "Failure while binding function \"{}\" using collations - arg_min/arg_max do not exist in \
                         the catalog - load the core_functions module to fix this issue",
                        function.name
                    )));
                };
                // `min(x, n)` binds the top-N `arg_min(x, collated, n)` (`MinMaxNBind`).
                let mut types = vec![ty.clone(), collated.return_type.clone()];
                types.extend(children.get(1).map(|n| n.return_type.clone()));
                let mut replacement = self
                    .bind_aggregate_overload(functions, &types)?
                    .map_err(|error| {
                        Error::binder(format!(
                            "Fail to find corresponding function for collation min/max: {}",
                            error.raw_message()
                        ))
                    })?;
                children.insert(1, collated);
                if children.len() == 2 {
                    replacement.arguments[0] = ty.clone();
                    replacement.return_type = ty;
                }
                *function = replacement;
            }
        }
        Ok(())
    }

    /// Resolve named arguments against each candidate's declared parameters. An
    /// ordered-set aggregate can have a leading ORDER BY child without a parsed argument.
    pub(crate) fn bind_aggregate_call(
        &self,
        functions: &AggregateFunctionSet,
        types: &[LogicalType],
        arguments: &[roastedduck_ast::FunctionArgument],
        legacy: bool,
        children: &mut Vec<Expression>,
    ) -> Result<std::result::Result<AggregateFunction, Error>> {
        let Some(first) = arguments.iter().position(|arg| !arg.name.is_empty()) else {
            return self.bind_aggregate_overload(functions, types);
        };
        let named = &arguments[first..];
        // v1 stored expression aliases on positional children. Retain
        // those labels for alias-capturing binds and old-format round trips,
        // but only 2.0 calls can select parameters by name. Match from
        // the end because WITHIN GROUP can prepend an ordering expression.
        for (child, argument) in children.iter_mut().rev().zip(named.iter().rev()) {
            if !argument.name.is_empty() {
                child.alias.clone_from(&argument.name);
            }
        }
        if legacy {
            return self.bind_aggregate_overload(functions, types);
        }
        if named.iter().any(|arg| arg.name.is_empty()) {
            return Ok(Err(Error::binder(
                "Positional arguments cannot follow named arguments in a function call.",
            )));
        }
        let positional = types
            .len()
            .checked_sub(named.len())
            .ok_or_else(|| Error::internal("Missing named argument"))?;
        let layout = |function: &AggregateFunction| -> Option<Vec<Option<usize>>> {
            let names = function.named_parameters;
            let count = function.arguments.len();
            let prefix = count.checked_sub(names.len())?;
            if types.len() > count || positional < prefix {
                return None;
            }
            let mut slots: Vec<_> = (0..count).map(|i| (i < positional).then_some(i)).collect();
            for (index, arg) in named.iter().enumerate() {
                let slot = names
                    .iter()
                    .position(|name| name.as_bytes().eq_ignore_ascii_case(arg.name.as_bytes()))?;
                if slots[prefix + slot].replace(positional + index).is_some() {
                    return None;
                }
            }
            Some(slots)
        };
        let index = Self::select_overload(functions.name.as_bytes(), &functions.functions, types, |function| {
            let mut cost = 0;
            let mut unknown = false;
            for (index, slot) in layout(function)?.into_iter().enumerate() {
                let Some(source) = slot else {
                    function.argument_default(index)?;
                    continue;
                };
                if source < positional && types[source].id() == LogicalTypeId::Unknown {
                    unknown = true;
                    continue;
                }
                cost += u64::try_from(self.implicit_cast_cost(&types[source], &function.arguments[index])).ok()?;
            }
            Some(if unknown { 0 } else { cost })
        })?;
        let index = match index {
            Ok(index) => index,
            Err(error) => return Ok(Err(error)),
        };
        let function = &functions.functions[index];
        let slots = layout(function).ok_or_else(|| Error::internal("Missing aggregate argument layout"))?;
        let mut original: Vec<_> = children.drain(..).map(Some).collect();
        for (index, slot) in slots.into_iter().enumerate() {
            let expression = match slot {
                Some(source) => original[source].take(),
                None => function
                    .argument_default(index)
                    .cloned()
                    .map(Expression::constant),
            };
            children.push(expression.ok_or_else(|| Error::internal("Missing aggregate argument"))?);
        }
        Ok(Ok(function.clone()))
    }

    /// Resolves an aggregate overload (DuckDB's `BindFunction(AggregateFunctionSet)`).
    pub fn bind_aggregate_overload(
        &self,
        functions: &AggregateFunctionSet,
        arguments: &[LogicalType],
    ) -> Result<std::result::Result<AggregateFunction, Error>> {
        Ok(self
            .bind_function(&*functions.name, &functions.functions, arguments)?
            .map(|index| functions.functions[index].clone()))
    }

    /// Resolves a table function overload (DuckDB's `BindFunction(TableFunctionSet)`).
    pub fn bind_table_function_overload(
        &self,
        functions: &TableFunctionSet,
        arguments: &[LogicalType],
    ) -> Result<std::result::Result<TableFunction, Error>> {
        Ok(self
            .bind_function(&*functions.name, &functions.functions, arguments)?
            .map(|index| functions.functions[index].clone()))
    }
}

/// `ANY` arguments with a target type become that type (DuckDB's `PrepareTypeForCast`).
fn prepare_type_for_cast(ty: &mut LogicalType) {
    match ty.id() {
        LogicalTypeId::Any => {
            if let Some(TypeInfo::Any(info)) = ty.info()
                && info.target_type.id() != LogicalTypeId::Invalid
            {
                *ty = info.target_type.clone();
            }
        }
        LogicalTypeId::List => {
            if let Some(child) = ty.child_type() {
                let mut child = child.clone();
                let before = child.clone();
                prepare_type_for_cast(&mut child);
                if child != before {
                    *ty = LogicalType::list(child);
                }
            }
        }
        _ => {}
    }
}

/// Whether a child of type `source` needs a cast to `target` (DuckDB's `RequiresCast`).
pub(crate) fn requires_cast(source: &LogicalType, target: &LogicalType) -> bool {
    if target.id() == LogicalTypeId::Any || source == target {
        return false;
    }
    match (source.id(), target.id()) {
        (LogicalTypeId::Array, LogicalTypeId::Array) => match (source.array_child(), target.array_child()) {
            (Some((src, n)), Some((dst, m))) => (m != 0 && n != m) || requires_cast(src, dst),
            _ => true,
        },
        (LogicalTypeId::List, LogicalTypeId::List) => {
            match (source.child_type(), target.child_type()) {
                (Some(s), Some(t)) => requires_cast(s, t),
                _ => true,
            }
        }
        _ => true,
    }
}

/// A parameter declared LIST(ANY) may accept an ARRAY or nested list.
/// Substitute the supplied element type before constructing a cast target.
pub(crate) fn resolve_parameter_type(target: &LogicalType, source: &LogicalType) -> LogicalType {
    if target.id() == LogicalTypeId::Any {
        return source.clone();
    }
    if target.id() == LogicalTypeId::List
        && matches!(source.id(), LogicalTypeId::Array | LogicalTypeId::List)
        && let (Some(dst), Some(src)) = (target.child_type(), source.child_type())
    {
        return LogicalType::list(resolve_parameter_type(dst, src));
    }
    target.clone()
}

fn template_name(ty: &LogicalType) -> Option<&str> {
    match ty.info() {
        Some(TypeInfo::Template(info)) if ty.id() == LogicalTypeId::Template => Some(&info.name),
        _ => None,
    }
}

fn is_templated(ty: &LogicalType) -> bool {
    ty.id() == LogicalTypeId::Template
        || ty.child_type().is_some_and(is_templated)
        || ty.array_child().is_some_and(|(child, _)| is_templated(child))
        || ty
            .struct_children()
            .is_some_and(|children| children.iter().any(|(_, child)| is_templated(child)))
}

/// The inference steps of each template (DuckDB's `bindings`): the first type, then
/// pairs of (argument type, promoted type).
type TemplateBindings = CaseInsensitiveMap<Vec<LogicalType>>;

/// What a failed inference reports: the function and the argument being inferred.
struct TemplateContext<'a> {
    signature: &'a roastedduck_common::ByteString,
    location: Option<u64>,
    /// `old_implicit_casting`: bindings of any two types combine.
    old_implicit_casting: bool,
}

/// Binds every unbound template inside `source` to `actual` (DuckDB's handling of
/// UNKNOWN/SQLNULL arguments in `InferTemplateType`).
fn bind_remaining_templates(source: &LogicalType, actual: &LogicalType, bindings: &mut TemplateBindings) {
    if let Some(name) = template_name(source) {
        if bindings.get(name).is_none() {
            bindings.insert(name.to_owned(), vec![LogicalType::simple(actual.id())]);
        }
        return;
    }
    if let Some(child) = source.child_type() {
        bind_remaining_templates(child, actual, bindings);
    }
    if let Some((child, _)) = source.array_child() {
        bind_remaining_templates(child, actual, bindings);
    }
    if let Some(children) = source.struct_children() {
        for (_, child) in children {
            bind_remaining_templates(child, actual, bindings);
        }
    }
}

/// Infers template bindings from an argument (DuckDB's `InferTemplateType`): a template
/// takes the argument's type, promoted with earlier bindings; incompatible types fail.
fn infer_template(
    source: &LogicalType,
    actual: &LogicalType,
    bindings: &mut TemplateBindings,
    context: &TemplateContext<'_>,
) -> Result<()> {
    if matches!(actual.id(), LogicalTypeId::Unknown | LogicalTypeId::SqlNull) {
        bind_remaining_templates(source, actual, bindings);
        return Ok(());
    }
    if let Some(name) = template_name(source) {
        let Some(steps) = bindings.get_mut(name) else {
            bindings.insert(name.to_owned(), vec![actual.clone()]);
            return Ok(());
        };
        let Some(last) = steps.last().cloned() else {
            return Ok(());
        };
        if &last == actual {
            return Ok(());
        }
        let promoted = if context.old_implicit_casting {
            Some(LogicalType::force_max_logical_type(&last, actual))
        } else {
            LogicalType::try_max_logical_type(&last, actual)
        };
        if let Some(promoted) = promoted {
            if promoted != last {
                steps.push(actual.clone());
                steps.push(promoted);
            }
            return Ok(());
        }
        let mut message = roastedduck_common::byte_format!(
            "Cannot deduce template type '{name}' in function: '{}'\nType '{name}' was inferred to be:\n",
            context.signature
        );
        for index in (0..steps.len()).step_by(2) {
            if index == 0 {
                message.push_bytes(roastedduck_common::byte_format!(
                    " - '{}', from first occurrence\n",
                    steps[index]
                ));
            } else {
                message.push_bytes(roastedduck_common::byte_format!(
                    " - '{}', by promoting '{}' + '{}'\n",
                    steps[index],
                    steps[index - 2],
                    steps[index - 1]
                ));
            }
        }
        message.push_bytes(roastedduck_common::byte_format!(
            " - '{actual}', which is incompatible with previously inferred type!"
        ));
        return Err(Error::binder(message).with_position(context.location));
    }
    if matches!(source.id(), LogicalTypeId::List | LogicalTypeId::Array)
        && matches!(actual.id(), LogicalTypeId::List | LogicalTypeId::Array)
        && let (Some(source_child), Some(actual_child)) = (source.child_type(), actual.child_type())
    {
        return infer_template(source_child, actual_child, bindings, context);
    }
    if source.id() == LogicalTypeId::Map && actual.id() == LogicalTypeId::Map {
        if let (Some((source_key, source_value)), Some((actual_key, actual_value))) =
            (source.map_key_value(), actual.map_key_value())
        {
            infer_template(source_key, actual_key, bindings, context)?;
            infer_template(source_value, actual_value, bindings, context)?;
        }
        return Ok(());
    }
    // Structs only implicitly cast to structs: an unnamed source infers positionally.
    if source.is_unnamed_struct()
        && actual.is_struct()
        && let (Some(source_children), Some(actual_children)) =
            (source.struct_children(), actual.struct_children())
    {
        for ((_, source_child), (_, actual_child)) in source_children.iter().zip(actual_children) {
            infer_template(source_child, actual_child, bindings, context)?;
        }
    }
    Ok(())
}

fn substitute_template(ty: &LogicalType, bindings: &TemplateBindings) -> Result<LogicalType> {
    if let Some(name) = template_name(ty) {
        return bindings
            .get(name)
            .and_then(|steps| steps.last())
            .map_or_else(|| Ok(ty.clone()), normalize_type);
    }
    Ok(match ty.id() {
        LogicalTypeId::List => match ty.child_type() {
            Some(child) => LogicalType::list(substitute_template(child, bindings)?),
            None => ty.clone(),
        },
        LogicalTypeId::Array => match ty.array_child() {
            Some((child, size)) => LogicalType::array(substitute_template(child, bindings)?, size),
            None => ty.clone(),
        },
        LogicalTypeId::Map => match ty.map_key_value() {
            Some((key, value)) => LogicalType::map(
                substitute_template(key, bindings)?,
                substitute_template(value, bindings)?,
            ),
            None => ty.clone(),
        },
        LogicalTypeId::Struct | LogicalTypeId::Tuple => match ty.struct_children() {
            Some(children) => LogicalType::struct_type(
                children
                    .iter()
                    .map(|(name, child)| Ok((name.clone(), substitute_template(child, bindings)?)))
                    .collect::<Result<_>>()?,
            ),
            None => ty.clone(),
        },
        _ => ty.clone(),
    })
}

/// DuckDB's `FunctionBinder::ResolveTemplateTypes`.
fn resolve_template_types(
    name: impl AsRef<[u8]>,
    arguments: &mut [LogicalType],
    varargs: &mut Option<LogicalType>,
    return_type: &mut LogicalType,
    children: &[Expression],
    old_implicit_casting: bool,
) -> Result<()> {
    let name = name.as_ref();
    let templated = arguments.iter().any(is_templated)
        || varargs.as_ref().is_some_and(is_templated)
        || is_templated(return_type);
    if !templated {
        return Ok(());
    }
    let signature = roastedduck_common::byte_format!(
        "{} -> {return_type}",
        call_to_bytes(name, arguments, varargs.as_ref())
    );
    let mut bindings = TemplateBindings::default();
    for (argument, child) in arguments.iter().zip(children) {
        if is_templated(argument) {
            let context = TemplateContext {
                signature: &signature,
                location: child.query_location,
                old_implicit_casting,
            };
            infer_template(argument, &expression_return_type(child), &mut bindings, &context)?;
        }
    }
    if let Some(varargs) = varargs.as_ref().filter(|varargs| is_templated(varargs)) {
        for child in children.iter().skip(arguments.len()) {
            let context = TemplateContext {
                signature: &signature,
                location: child.query_location,
                old_implicit_casting,
            };
            infer_template(varargs, &expression_return_type(child), &mut bindings, &context)?;
        }
    }
    for argument in arguments.iter_mut() {
        *argument = substitute_template(argument, &bindings)?;
    }
    if let Some(varargs) = varargs.as_mut() {
        *varargs = substitute_template(varargs, &bindings)?;
    }
    *return_type = substitute_template(return_type, &bindings)?;
    Ok(())
}

/// DuckDB's `FunctionBinder::CheckTemplateTypesResolved`.
fn check_template_types_resolved(
    name: impl AsRef<[u8]>,
    arguments: &[LogicalType],
    varargs: Option<&LogicalType>,
    return_type: &LogicalType,
) -> Result<()> {
    let name = name.as_ref();
    for ty in arguments
        .iter()
        .chain(varargs)
        .chain(std::iter::once(return_type))
    {
        if let Some(template) = unresolved_template(ty) {
            return Err(Error::binder(roastedduck_common::byte_format!(
                "Function '{name}' has a template parameter type '{template}' that could not be resolved to a \
                 concrete type"
            )));
        }
    }
    Ok(())
}

fn unresolved_template(ty: &LogicalType) -> Option<String> {
    template_name(ty)
        .map(ToOwned::to_owned)
        .or_else(|| ty.child_type().and_then(unresolved_template))
        .or_else(|| ty.array_child().and_then(|(child, _)| unresolved_template(child)))
        .or_else(|| {
            ty.struct_children()
                .and_then(|children| children.iter().find_map(|(_, child)| unresolved_template(child)))
        })
}

/// DuckDB's `Expression::GetName`: the alias, or the expression's SQL text.
fn expression_name(expression: &Expression) -> roastedduck_common::ByteString {
    if expression.alias.is_empty() {
        expression.to_bytes()
    } else {
        expression.alias.clone()
    }
}

/// Aggregate resolution for scalar functions that run an aggregate (`list_aggregate`):
/// DuckDB's `Catalog::GetSystemCatalog(context).GetEntry<AggregateFunctionCatalogEntry>`,
/// `FunctionBinder::BindFunction` and `FunctionBinder::BindAggregateFunction`.
impl roastedduck_function::AggregateResolver for ClientContext {
    fn comparison_key(&self, ty: &LogicalType) -> Result<Option<Arc<dyn std::any::Any + Send + Sync>>> {
        use crate::collation_binding::{CollationType, push_collation_with};
        let source = Expression::reference("", ty.clone(), 0);
        let (key, pushed) = push_collation_with(self, source, ty, CollationType::AllCollations)?;
        Ok(pushed.then(|| Arc::new(key) as Arc<dyn std::any::Any + Send + Sync>))
    }

    fn bind_aggregate(
        &self,
        name: &str,
        arguments: &[(LogicalType, Option<Value>)],
    ) -> Result<roastedduck_function::BoundAggregateFunction> {
        let lookup = self
            .get_entry(
                "system",
                &roastedduck_ast::SchemaKey::main(),
                roastedduck_catalog::CatalogType::AggregateFunction,
                name,
                false,
            )?
            .ok_or_else(|| Error::internal("aggregate lookup returned nothing"))?;
        let roastedduck_catalog::EntryKind::AggregateFunction(functions) = &lookup.entry.kind else {
            return Err(Error::catalog(format!("{name} is not an aggregate function")));
        };
        let binder = FunctionBinder::new(self);
        let types: Vec<LogicalType> = arguments.iter().map(|(ty, _)| ty.clone()).collect();
        let function = binder
            .bind_aggregate_overload(functions, &types)?
            .map_err(|error| Error::binder(format!("No matching aggregate function\n{error}")))?;
        // Constants stay constants; other arguments are references, which binds see as
        // non-constant (`ListAggregatesBind` passes the original expressions).
        let children = arguments
            .iter()
            .enumerate()
            .map(|(index, (ty, value))| match value {
                Some(value) => Expression::constant(value.clone()),
                None => Expression::reference("", ty.clone(), index as u64),
            })
            .collect();
        let bound =
            binder.bind_aggregate_function(function, children, None, AggregateType::NonDistinct, None)?;
        let display = bound.to_string();
        let ExpressionKind::Aggregate(aggregate) = &bound.kind else {
            return Err(Error::internal("aggregate binding did not produce an aggregate"));
        };
        let aggregate = (**aggregate).clone();
        // Arguments the bind added after the given ones are derived from the aggregated input
        // (2.0.1 `ListAggregatesLocalState::derived_executor`).
        let mut derived = aggregate
            .children
            .iter()
            .enumerate()
            .skip(arguments.len())
            .filter(|(_, child)| child.as_constant().is_none());
        let derived_argument = match (derived.next(), derived.next()) {
            (None, _) => None,
            (Some((index, child)), None) => {
                Some((index, Arc::new(child.clone()) as Arc<dyn std::any::Any + Send + Sync>))
            }
            (Some(_), Some(_)) => {
                return Err(Error::not_implemented(format!(
                    "Aggregate function {display} derives more than one argument"
                )));
            }
        };
        drop(derived);
        Ok(roastedduck_function::BoundAggregateFunction {
            argument_count: aggregate.children.len(),
            derived_argument,
            display,
            function: aggregate.function,
            bind_data: aggregate.bind_info,
            serialize: Arc::new(move |serializer| {
                roastedduck_serde::Serialize::serialize(&bound, serializer)
            }),
        })
    }

    fn bind_exported_aggregate(
        &self,
        name: &str,
        argument_types: &[LogicalType],
        constant_parameters: &std::collections::BTreeMap<usize, Value>,
    ) -> Result<roastedduck_function::BoundAggregateFunction> {
        // DuckDB 2.0.1's `BindExportedAggregate` (`aggregate_export.cpp`).
        let lookup = self
            .get_entry(
                "system",
                &roastedduck_ast::SchemaKey::main(),
                roastedduck_catalog::CatalogType::AggregateFunction,
                name,
                false,
            )?
            .ok_or_else(|| Error::internal("aggregate lookup returned nothing"))?;
        let roastedduck_catalog::EntryKind::AggregateFunction(functions) = &lookup.entry.kind else {
            return Err(Error::binder(format!("Could not find aggregate {name}")));
        };
        let binder = FunctionBinder::new(self);
        let index = match binder.bind_function(&*functions.name, &functions.functions, argument_types)? {
            Ok(index) => index,
            Err(error) => {
                return Err(Error::binder(format!(
                    "Could not re-bind exported aggregate {name}: {}",
                    error.raw_message()
                )));
            }
        };
        let function = functions.functions[index].clone();
        for (index, ty) in argument_types.iter().enumerate() {
            if ty.id() != LogicalTypeId::Any {
                continue;
            }
            let parameter = function.arguments.get(index).or(function.varargs.as_ref());
            // ANY must describe a state-capable implementation, not a placeholder for type
            // specialization.
            let canonical_any = parameter.is_some_and(|parameter| {
                parameter.id() == LogicalTypeId::Any
                    && !matches!(parameter.info(), Some(TypeInfo::Any(info))
                        if info.target_type.id() != LogicalTypeId::Invalid
                            && info.target_type.id() != LogicalTypeId::Any)
            });
            let state_capable = function
                .ops
                .state_type(&roastedduck_function::aggregate::StateTypeInput {
                    return_type: &function.return_type,
                    arguments: &function.arguments,
                    bind_data: None,
                })
                .is_some();
            if !canonical_any || !state_capable {
                return Err(Error::binder(format!(
                    "Aggregate {name} requires a concrete type for signature argument {}",
                    index + 1
                )));
            }
        }
        // Bind callbacks see NULL placeholders for parameters carried by the state, and
        // the recorded constants for the parameters the binding itself needs.
        let children = argument_types
            .iter()
            .enumerate()
            .map(|(index, ty)| match constant_parameters.get(&index) {
                Some(value) => Expression::constant(value.clone()),
                None => Expression::constant(Value::null(ty.clone())),
            })
            .collect();
        let bound = binder.bind_aggregate_function(function, children, None, AggregateType::NonDistinct, None)?;
        let display = bound.to_string();
        let ExpressionKind::Aggregate(aggregate) = &bound.kind else {
            return Err(Error::internal("aggregate binding did not produce an aggregate"));
        };
        let aggregate = (**aggregate).clone();
        let bound_arguments = &aggregate.function.signature_arguments();
        let signature_matches = bound_arguments.len() == argument_types.len()
            && bound_arguments.iter().zip(argument_types).all(|(bound, requested)| {
                // An ANY argument of the signature matches any requested type.
                bound.id() == LogicalTypeId::Any || bound.equals_including_collation(requested)
            });
        if !signature_matches {
            let render = |types: &[LogicalType]| {
                types
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            return Err(Error::binder(format!(
                "Type mismatch for exported aggregate {name}: bound=[{}] requested=[{}]",
                render(bound_arguments),
                render(argument_types)
            )));
        }
        // The signature can retain ANY, but result and state values need complete types.
        if !aggregate.function.return_type.is_complete() {
            return Err(Error::binder(format!(
                "Aggregate {name} signature does not resolve a complete result type"
            )));
        }
        let layout = aggregate
            .function
            .ops
            .state_type(&roastedduck_function::aggregate::StateTypeInput {
                return_type: &aggregate.function.return_type,
                arguments: &aggregate.function.signature_arguments(),
                bind_data: aggregate.bind_info.as_deref(),
            });
        if let Some(layout) = &layout
            && !layout.ty.is_complete()
        {
            return Err(Error::binder(format!(
                "Aggregate {name} signature does not resolve a complete state type"
            )));
        }
        Ok(roastedduck_function::BoundAggregateFunction {
            argument_count: aggregate.children.len(),
            derived_argument: None,
            display,
            function: aggregate.function,
            bind_data: aggregate.bind_info,
            serialize: Arc::new(move |serializer| {
                roastedduck_serde::Serialize::serialize(&bound, serializer)
            }),
        })
    }

    fn parse_type(&self, text: &str) -> Result<LogicalType> {
        // `TransformStringToLogicalType`: the text as the type of a column definition.
        if text.eq_ignore_ascii_case("null") {
            return Ok(LogicalType::SQLNULL);
        }
        let definition = roastedduck_common::byte_format!("dummy {text}");
        let column = roastedduck_parser::parse_column_definition_bytes(
            &definition,
            &roastedduck_parser::ParserOptions::default(),
        )
        .map_err(|_| {
            Error::invalid_input(roastedduck_common::byte_format!(
                "Value \"{text}\" can not be converted to a DuckDB Type."
            ))
        })?;
        crate::bind_logical_type(self, &column.logical_type)
    }
}

#[cfg(test)]
mod parameter_tests {
    use super::*;

    #[test]
    fn fixed_array_lengths_participate_in_nested_casts() {
        let one = LogicalType::array(LogicalType::INTEGER, 1);
        let three = LogicalType::array(LogicalType::INTEGER, 3);
        assert!(requires_cast(&one, &three));
        assert!(!requires_cast(&three, &LogicalType::array(LogicalType::INTEGER, 0)));
        assert!(!requires_cast(&three, &three));
        assert!(requires_cast(&LogicalType::list(one), &LogicalType::list(three)));
    }

    #[test]
    fn resolves_any_for_nested_file_parameters() {
        let source = LogicalType::array(LogicalType::array(LogicalType::VARCHAR, 3), 2);
        let target = LogicalType::list(LogicalType::list(LogicalType::ANY));
        assert_eq!(resolve_parameter_type(&target, &source), LogicalType::list(LogicalType::list(LogicalType::VARCHAR)));
    }
}
