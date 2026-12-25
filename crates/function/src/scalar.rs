use std::any::Any;
use std::fmt;
use std::sync::Arc;

use roastedduck_common::Result;
use roastedduck_serde::Serializer;
use roastedduck_types::{DataChunk, LogicalType, Value, Vector};

use crate::FunctionClient;
use crate::aggregate::AggregateFunction;

/// How a function treats NULL inputs (DuckDB's `FunctionNullHandling`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum NullHandling {
    /// Any NULL argument yields NULL; the kernel need not look at NULL rows.
    #[default]
    Default,
    /// The kernel handles NULLs itself (e.g. `coalesce`).
    Special,
}

/// What binding does with VARCHAR collations of the arguments (DuckDB's
/// `FunctionCollationHandling`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CollationHandling {
    /// Collations are ignored.
    IgnoreCollations,
    /// A VARCHAR result carries the collation of the arguments.
    #[default]
    PropagateCollations,
    /// The combinable collations are applied to the arguments (`like`, `contains`, ...).
    PushCombinableCollations,
}

/// Whether a function can raise an error at run time (DuckDB's `FunctionErrors`). The
/// optimizer keeps a fallible expression where it was written: it is not pushed into a
/// secure view, below a join, or ahead of other filters (`Expression::CanThrow`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FunctionErrors {
    #[default]
    CannotError,
    CanThrowRuntimeError,
}

/// Whether a function's result may change for the same input (DuckDB's `FunctionStability`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Stability {
    #[default]
    Consistent,
    Volatile,
    ConsistentWithinQuery,
}

/// What kind of result a statement returns (DuckDB's `StatementReturnType`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StatementReturnType {
    /// A query result with rows.
    #[default]
    QueryResult,
    /// The number of changed rows.
    ChangedRows,
    /// Nothing.
    Nothing,
}

/// Data computed when a function is bound, shared by every execution of that expression.
pub trait FunctionData: Any + Send + Sync + fmt::Debug {
    fn as_any(&self) -> &dyn Any;

    /// Whether `other` is the same bind data (DuckDB's `FunctionData::Equals`); by
    /// default only data that is shared is known to be equal.
    fn equals(&self, other: &dyn FunctionData) -> bool {
        let _ = other;
        false
    }

    /// The database a function call writes to, which its statement then modifies
    /// (DuckDB's `StatementProperties::RegisterDBModify` in a table function's bind or a
    /// scalar function's `get_modified_databases`).
    fn modified_database(&self) -> Option<roastedduck_common::ByteString> {
        None
    }

    /// Whether the call reads an entry of a database (`StatementProperties::RegisterDBRead`
    /// in a scalar function's bind).
    fn reads_database(&self) -> bool {
        false
    }

    /// What a statement that is only a call of a table function returns, if not the rows of
    /// the function (DuckDB's `TableFunction::call_return_type`, which a bind sets).
    fn call_return_type(&self) -> StatementReturnType {
        StatementReturnType::QueryResult
    }

    /// The error of preparing the call for execution (what DuckDB's `init_local_state`
    /// throws), which is raised even if no row is evaluated, unless the call is inside TRY.
    fn init_error(&self) -> Option<&roastedduck_common::Error> {
        None
    }

    /// Bounds that hold every string for which the call is true of its first argument, if
    /// known (`range_min` and `range_max` of DuckDB's `RegexpMatchesBindData`).
    fn match_range(&self) -> Option<(&[u8], &[u8])> {
        None
    }

    /// Whether a reader has replaced an input with an expression
    /// whose original SQL is no longer present in the logical plan.
    fn has_pushed_projection(&self) -> bool {
        false
    }

    /// The binding depends on catalog state even without a table scan.
    fn requires_rebind(&self) -> bool {
        false
    }

    /// Whether a prepared statement can keep a plan with this bind data
    /// (`SupportStatementCache`): not when binding read files, whose contents can change.
    fn supports_statement_cache(&self) -> bool {
        true
    }
}

/// The zero-based field selected at bind time by a struct extract.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StructExtractBindData(pub usize);

impl FunctionData for StructExtractBindData {
    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// The bind data of DECIMAL `+`, `-`, `*` and `%` (DuckDB's `DecimalArithmeticBindData`):
/// whether the kernel checks for overflow. Statistics propagation clears it when the
/// operands' ranges rule an overflow out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DecimalArithmeticBindData {
    pub check_overflow: bool,
}

impl FunctionData for DecimalArithmeticBindData {
    fn as_any(&self) -> &dyn Any {
        self
    }

    fn equals(&self, other: &dyn FunctionData) -> bool {
        other.as_any().downcast_ref::<Self>() == Some(self)
    }
}

/// The explicit inputs of an `invoke` lambda. Serialization needs the
/// parameter names as well as the arity. The expression owns the body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvokeBindData {
    pub parameter_count: usize,
    pub parameter_names: Vec<roastedduck_common::ByteString>,
}

impl FunctionData for InvokeBindData {
    fn as_any(&self) -> &dyn Any {
        self
    }

    fn equals(&self, other: &dyn FunctionData) -> bool {
        other.as_any().downcast_ref::<Self>() == Some(self)
    }
}

/// The bind data of `list_transform`, `list_filter` and `list_reduce` (DuckDB's
/// `ListLambdaBindData`). The lambda body stays on the bound function expression (its
/// `lambda`), which writes it with this data in serialized plans.
#[derive(Debug, Clone)]
pub struct ListLambdaBindData {
    pub return_type: LogicalType,
    /// Whether the call keeps its lambda (DuckDB's `lambda_expr`, null for a NULL list).
    pub has_lambda: bool,
    /// Whether the last lambda parameter is the element's index.
    pub has_index: bool,
    /// Whether `list_reduce` has an initial value.
    pub has_initial: bool,
    /// The connection whose interruption stops the evaluation (DuckDB's
    /// `ExpressionState::GetContext`), if the call was bound for one.
    pub client: Option<Arc<FunctionClient>>,
}

impl ListLambdaBindData {
    /// Fails once the query was interrupted or ran past its deadline.
    pub fn interrupt_check(&self) -> Result<()> {
        self.client
            .as_ref()
            .map_or(Ok(()), |client| client.interrupt_check())
    }
}

impl FunctionData for ListLambdaBindData {
    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// The bind data of `stats(x)` (DuckDB 2.0.1's `StatsBindData`, `stats.cpp`): the
/// statistics of `x` as a VARIANT value (`BaseStatistics::ToStruct` cast to VARIANT),
/// filled in by the optimizer's statistics propagation; `None` (a NULL VARIANT) when the
/// optimizer did not run.
#[derive(Debug, Default)]
pub struct StatsBindData {
    pub stats: std::sync::Mutex<Option<roastedduck_types::Value>>,
}

impl FunctionData for StatsBindData {
    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Evaluates the bound lambda of a lambda function call (DuckDB's `ExpressionExecutor` over
/// the lambda expression of `ListLambdaBindData`), supplied by the executor.
pub trait LambdaExecutor: Send + fmt::Debug {
    /// Evaluates the lambda body for every row of `input`, whose columns are the lambda
    /// parameters (in DuckDB's order: index first, then the element(s)) followed by the
    /// captured columns.
    fn execute(&mut self, input: &DataChunk) -> Result<Vector>;

    /// Whether the lambda body is volatile (then a constant input does not give a
    /// constant result).
    fn is_volatile(&self) -> bool;
}

/// Per-call state handed to a kernel.
#[derive(Debug, Default)]
pub struct FunctionState {
    pub bind_data: Option<Arc<dyn FunctionData>>,
    /// The alias of the call (DuckDB's `state.expr.GetAlias()`), empty if none.
    pub alias: roastedduck_common::ByteString,
    /// Thread-local state created on first use by the kernel.
    pub local: Option<Box<dyn Any + Send>>,
    /// The lambda of a lambda function call (`list_transform(l, x -> ...)`).
    pub lambda: Option<Box<dyn LambdaExecutor>>,
}

/// A vectorised scalar kernel: computes `result` from the argument columns of `args`.
pub type ScalarKernel = Arc<dyn Fn(&DataChunk, &mut FunctionState, &mut Vector) -> Result<()> + Send + Sync>;

/// A builtin aggregate resolved and bound for a scalar function that runs it internally
/// (such as `list_aggregate`).
#[derive(Clone)]
pub struct BoundAggregateFunction {
    /// The chosen overload after its bind callback.
    pub function: AggregateFunction,
    pub bind_data: Option<Arc<dyn FunctionData>>,
    /// The number of arguments left after the bind (it may consume constant ones).
    pub argument_count: usize,
    /// The non-constant argument the bind added after the given ones, by position, with
    /// the planner expression computing it from the aggregated input (column 0), e.g. the
    /// collation `BindMinMax` pushes.
    pub derived_argument: Option<(usize, Arc<dyn Any + Send + Sync>)>,
    /// The bound call as SQL text, e.g. `arg_max(NULL, 1)`.
    pub display: String,
    /// Writes the bound call as the binder's aggregate expression (a nullable value), for
    /// the bind data of a serialized plan.
    pub serialize: ExpressionWriter,
}

/// Writes an expression the binder made (see [`BoundAggregateFunction::serialize`]).
pub type ExpressionWriter = Arc<dyn Fn(&mut dyn Serializer) -> Result<()> + Send + Sync>;

impl fmt::Debug for BoundAggregateFunction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BoundAggregateFunction")
            .field("function", &self.function)
            .field("argument_count", &self.argument_count)
            .field("display", &self.display)
            .finish_non_exhaustive()
    }
}

/// Resolves a builtin aggregate by name and binds it (DuckDB's lookup in the system
/// catalog, `FunctionBinder::BindFunction` and `FunctionBinder::BindAggregateFunction`).
pub trait AggregateResolver {
    /// The comparison key of a list element, as an expression over input
    /// slot zero. Kernels keep their own payload and sort by this key.
    fn comparison_key(&self, _ty: &LogicalType) -> Result<Option<Arc<dyn Any + Send + Sync>>> {
        Ok(None)
    }

    /// Binds aggregate `name` for arguments of the given types; constant arguments carry
    /// their value, the others are bound as NULL constants of their type.
    fn bind_aggregate(
        &self,
        name: &str,
        arguments: &[(LogicalType, Option<Value>)],
    ) -> Result<BoundAggregateFunction>;

    /// DuckDB 2.0.1's `BindExportedAggregate` (`aggregate_export.cpp`): binds the system
    /// aggregate `name` for an exported state's signature, with NULL constants of the
    /// argument types except for the `constant_parameters`, and checks that the bound
    /// signature, result type and state type match.
    fn bind_exported_aggregate(
        &self,
        name: &str,
        arguments: &[LogicalType],
        constant_parameters: &std::collections::BTreeMap<usize, Value>,
    ) -> Result<BoundAggregateFunction>;

    /// A type named as in SQL text (`TransformStringToLogicalType`).
    fn parse_type(&self, text: &str) -> Result<LogicalType>;
}

impl fmt::Debug for dyn AggregateResolver + '_ {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("AggregateResolver")
    }
}

/// The lambda argument of a lambda function call, as its bind callback sees it.
#[derive(Clone, Debug)]
pub struct LambdaInput {
    /// The number of lambda parameters (`x -> ...` has 1, `(x, i) -> ...` has 2).
    pub parameter_count: usize,
    /// Original identifiers used when serializing the bound lambda.
    pub parameter_names: Vec<roastedduck_common::ByteString>,
    /// The type of the lambda body.
    pub return_type: LogicalType,
}

/// The type of lambda parameter `parameter` given the call's argument types (DuckDB's
/// `bind_lambda_function_t`; the lambda argument has type `LAMBDA`).
pub type BindLambda = fn(&[LogicalType], usize) -> Result<LogicalType>;

/// What a bind callback learns about a call (DuckDB's `ScalarFunctionBindInput` plus the
/// bound argument expressions, reduced to what functions actually inspect).
#[derive(Clone, Copy, Debug)]
pub struct BindInput<'a> {
    /// Types of the bound argument expressions, before casting to the overload.
    pub argument_types: &'a [LogicalType],
    /// The same types, but a constant is an untyped literal, as `1 + x` sees it (DuckDB's
    /// `ExpressionBinder::GetExpressionReturnType`). Read with [`BindInput::expression_type`].
    pub expression_types: &'a [LogicalType],
    /// The value of each argument that is a foldable constant, `None` otherwise.
    pub constants: &'a [Option<Value>],
    /// Errors evaluating foldable arguments. A bind callback that requires a
    /// value can propagate its error without evaluating other arguments twice.
    pub constant_errors: &'a [(usize, roastedduck_common::Error)],
    /// Where each argument expression starts in the query, and its length.
    pub locations: &'a [(Option<u64>, u32)],
    /// The alias of each argument expression (`a := x` names, or the column name of a
    /// column reference).
    pub aliases: &'a [roastedduck_common::ByteString],
    /// The name of each argument expression (DuckDB's `Expression::GetName`): its alias, or
    /// its SQL text when it has none.
    pub names: &'a [roastedduck_common::ByteString],
    /// The calling connection's state (DuckDB's `ClientContext`).
    pub client: &'a Arc<FunctionClient>,
    /// The binder's client context (`ScalarFunctionBindInput::binder`), for functions
    /// that look up catalog entries; the database crate downcasts it.
    pub binder: Option<&'a dyn Any>,
    /// The bound argument expressions (the planner's `Vec<Expression>`, the `arguments`
    /// of DuckDB's `bind_scalar_function_t`), for functions that inspect them; the C API
    /// downcasts them.
    pub arguments: Option<&'a dyn Any>,
    /// Aggregate resolution for functions that run an aggregate (`None` outside a binder).
    pub aggregates: Option<&'a dyn AggregateResolver>,
    /// The lambda argument, for lambda functions.
    pub lambda: Option<&'a LambdaInput>,
}

impl BindInput<'_> {
    /// Read a required constant. A non-foldable expression has no value,
    /// whereas a failed attempt to fold one preserves its original error.
    pub fn constant_argument(&self, index: usize) -> Result<Option<&Value>> {
        if let Some((_, error)) = self.constant_errors.iter().find(|(arg, _)| *arg == index) {
            return Err(error.clone());
        }
        Ok(self.constants.get(index).and_then(Option::as_ref))
    }

    /// The type of argument `index` for finding a common type: a constant is a literal, which
    /// takes the type of what it is combined with (`GetExpressionReturnType`).
    pub fn expression_type(&self, index: usize) -> &LogicalType {
        self.expression_types
            .get(index)
            .unwrap_or(&self.argument_types[index])
    }

    /// The value of argument `index`, called `parameter`, of `function`, which must be
    /// constant (DuckDB's `BindFunctionInput::GetConstant`): an argument whose type is not
    /// known yet defers the bind, and the errors point at the argument.
    pub fn required_constant(
        &self,
        function: impl AsRef<[u8]>,
        index: usize,
        parameter: &str,
    ) -> Result<&Value> {
        self.required_constant_named(function, index, &format!("The \"{parameter}\" argument"))
    }

    /// [`Self::required_constant`] for an argument without a declared name.
    pub fn required_constant_at(&self, function: impl AsRef<[u8]>, index: usize) -> Result<&Value> {
        self.required_constant_named(function, index, &format!("Argument #{}", index + 1))
    }

    fn required_constant_named(
        &self,
        function: impl AsRef<[u8]>,
        index: usize,
        argument: &str,
    ) -> Result<&Value> {
        if self
            .argument_types
            .get(index)
            .is_some_and(|ty| ty.id() == roastedduck_types::LogicalTypeId::Unknown)
        {
            return Err(roastedduck_common::Error::new(
                roastedduck_common::ErrorKind::ParameterNotResolved,
                "Parameter types could not be resolved",
            ));
        }
        let function = function.as_ref();
        self.constant_argument(index)?.ok_or_else(|| {
            self.argument_error(
                index,
                roastedduck_common::byte_format!(
                    "{argument} in function \"{function}\" must be a constant expression"
                ),
            )
        })
    }

    /// A binder error that points at argument `index`.
    pub fn argument_error(
        &self,
        index: usize,
        message: impl Into<roastedduck_common::ByteString>,
    ) -> roastedduck_common::Error {
        let (location, length) = self.locations.get(index).copied().unwrap_or_default();
        roastedduck_common::Error::binder(message.into()).with_source_range(location, length)
    }
}

/// Specialises a chosen overload for a call (DuckDB's `bind_scalar_function_t`).
///
/// The callback may rewrite the function's `arguments` (the binder then casts the call's
/// arguments to them) and `return_type`, and may return data shared by every execution.
pub type ScalarBind =
    Arc<dyn Fn(&mut ScalarFunction, &BindInput<'_>) -> Result<Option<Arc<dyn FunctionData>>> + Send + Sync>;

/// Ordering over a unary overload's finite input domain. The optimizer may
/// only invert a predicate when the overload explicitly supplies this property.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Monotonicity {
    NonDecreasing,
    NonIncreasing,
}

/// How a variadic overload receives its additional arguments.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Variadic {
    /// By position (`*args`).
    Positional,
    /// By name (`**kwargs`).
    Named,
    /// By position, then by name.
    Both,
}

impl Variadic {
    pub fn accepts_positional(self) -> bool {
        self != Self::Named
    }

    pub fn accepts_named(self) -> bool {
        self != Self::Positional
    }
}

/// One overload of a scalar function.
#[derive(Clone)]
pub struct ScalarFunction {
    pub name: roastedduck_common::ByteString,
    pub arguments: Vec<LogicalType>,
    /// The values of the last parameters, for a call that leaves them out.
    pub trailing_defaults: Vec<Value>,
    /// Type of any additional trailing arguments, for variadic functions.
    pub varargs: Option<LogicalType>,
    /// How a call passes the additional arguments.
    pub variadic: Variadic,
    /// Whether arguments passed by position are named after their expressions if no overload
    /// matches otherwise (DuckDB's `SetCaptureArgumentAliases`, for `struct_pack(a, b)`).
    pub capture_argument_aliases: bool,
    /// The signature exposes no parameter names to the caller (C API v1).
    pub positional_only: bool,
    pub return_type: LogicalType,
    pub kernel: ScalarKernel,
    pub null_handling: NullHandling,
    pub stability: Stability,
    pub unary_monotonicity: Option<Monotonicity>,
    /// Argument directions for range propagation on a bound function.
    /// An argument without a direction must be constant.
    pub argument_monotonicity: &'static [Option<Monotonicity>],
    /// Whether the overload can raise a runtime error (DuckDB's `errors`, set by
    /// `SetFallible`); a bind may change it for the call it binds.
    pub errors: FunctionErrors,
    /// Called once per call site after overload resolution.
    pub bind: Option<ScalarBind>,
    /// The lambda parameter types, for functions taking a lambda (DuckDB's
    /// `bind_lambda_function`).
    pub bind_lambda: Option<BindLambda>,
    /// Set by the bind of a lambda function: the type the lambda body is cast to (DuckDB
    /// wraps the lambda expression in a cast, e.g. to BOOLEAN for `list_filter`).
    pub lambda_cast: Option<LogicalType>,
    /// How argument collations are handled.
    pub collation_handling: CollationHandling,
    /// Replaces the bound call by a constant computed from its bind data and argument
    /// types (DuckDB's `bind_expression` callback, for functions such as `getvariable` or
    /// `typeof` that resolve completely while binding).
    pub bind_expression: Option<BindExpression>,
    /// Replaces the bound call by another expression (DuckDB's `bind_expression` callback
    /// returning an expression, e.g. `switch` becoming a CASE). Planner expressions are not
    /// known here: the planner downcasts this to its `RewriteExpression`.
    pub rewrite_expression: Option<Arc<dyn Any + Send + Sync>>,
    /// The kernel statistics propagation switches to when the first argument cannot
    /// contain unicode (the `SetFunctionCallback` of DuckDB's `ILikePropagateStats`).
    pub ascii_kernel: Option<ScalarKernel>,
    /// The arguments before the bind removed some (DuckDB's `original_arguments`, set by
    /// `Function::EraseArgument`); empty when it removed none.
    pub original_arguments: Vec<LogicalType>,
    /// The positions `erase_argument` removed while binding, in order: the binder drops
    /// the call's arguments there too.
    pub erased_arguments: Vec<usize>,
    /// Casts the bind adds to the call's arguments, by position and in order, keeping
    /// the declared argument types (DuckDB's binds wrap `arguments[i]` in a cast, e.g.
    /// `AddArrayCastToList`).
    pub argument_casts: Vec<(usize, LogicalType)>,
    /// The catalog and schema of the function's catalog entry (DuckDB's `catalog_name`
    /// and `schema_name`, set by the function catalog entries); empty for a function not
    /// taken from a catalog.
    pub catalog_name: Arc<[u8]>,
    pub schema_name: Arc<[u8]>,
    /// Writes the bind data, so that a serialized plan can bind the function again
    /// (DuckDB's `serialize` callback).
    pub serialize: Option<ScalarSerialize>,
    /// Restores a bound implementation when binding consumed type metadata.
    pub deserialize: Option<ScalarDeserialize>,
    /// Whether the bind resolves the call's types the way DuckDB 2.0.1's `resolve_types`
    /// callback does (e.g. the width of a DECIMAL result). That callback also runs when a
    /// typed NULL argument folds the call to a NULL, to type it, and its errors are raised;
    /// other binds (DuckDB's `bind`) do not run then.
    pub resolves_types: bool,
    /// Set by a bind: an expression over the first column of a chunk the kernel evaluates
    /// through [`FunctionState::lambda`] (2.0.1 `list_aggregate` evaluates the aggregate
    /// arguments its bind derived, such as a collation, over the list elements). The planner
    /// downcasts this to its expression type.
    pub derived_lambda: Option<Arc<dyn Any + Send + Sync>>,
}

/// The final argument is the active planner client context, passed as in
/// `BindInput::binder` for types that need connection-specific functions.
pub type ScalarDeserialize = fn(
    &mut dyn roastedduck_serde::Deserializer,
    &mut ScalarFunction,
    &dyn Any,
) -> Result<Option<Arc<dyn FunctionData>>>;

/// See [`ScalarFunction::serialize`] (DuckDB's `scalar_serialize_t`).
pub type ScalarSerialize =
    Arc<dyn Fn(&mut dyn Serializer, Option<&dyn FunctionData>, &ScalarFunction) -> Result<()> + Send + Sync>;

/// See [`ScalarFunction::bind_expression`].
pub type BindExpression =
    Arc<dyn Fn(Option<&dyn FunctionData>, &[LogicalType]) -> Result<Option<Value>> + Send + Sync>;

impl ScalarFunction {
    pub fn new(
        name: impl Into<roastedduck_common::ByteString>,
        arguments: Vec<LogicalType>,
        return_type: LogicalType,
        kernel: impl Fn(&DataChunk, &mut FunctionState, &mut Vector) -> Result<()> + Send + Sync + 'static,
    ) -> Self {
        Self {
            name: name.into(),
            arguments,
            trailing_defaults: Vec::new(),
            varargs: None,
            variadic: Variadic::Positional,
            capture_argument_aliases: false,
            positional_only: false,
            return_type,
            kernel: Arc::new(kernel),
            null_handling: NullHandling::Default,
            stability: Stability::Consistent,
            unary_monotonicity: None,
            argument_monotonicity: &[],
            errors: FunctionErrors::CannotError,
            bind: None,
            bind_lambda: None,
            lambda_cast: None,
            collation_handling: CollationHandling::PropagateCollations,
            bind_expression: None,
            rewrite_expression: None,
            ascii_kernel: None,
            original_arguments: Vec::new(),
            erased_arguments: Vec::new(),
            argument_casts: Vec::new(),
            catalog_name: Arc::from(b"".as_slice()),
            schema_name: Arc::from(b"".as_slice()),
            serialize: None,
            deserialize: None,
            resolves_types: false,
            derived_lambda: None,
        }
    }

    /// The value of parameter `index` for a call that leaves it out.
    pub fn argument_default(&self, index: usize) -> Option<&Value> {
        let required = self.arguments.len().checked_sub(self.trailing_defaults.len())?;
        self.trailing_defaults.get(index.checked_sub(required)?)
    }

    /// Request the corresponding unary catalog function after resolving
    /// the selector. A fresh bind keeps its signature and serialization.
    pub fn specialize_unary(&mut self, name: &'static str, argument: usize) {
        self.rewrite_expression = Some(Arc::new(UnarySpecialization { name, argument }));
    }

    /// Marks the overload as able to raise a runtime error (DuckDB's `SetFallible`).
    pub fn set_fallible(&mut self) {
        self.errors = FunctionErrors::CanThrowRuntimeError;
    }

    /// [`ScalarFunction::set_fallible`] as a builder.
    #[must_use]
    pub fn fallible(mut self) -> Self {
        self.set_fallible();
        self
    }

    /// Whether the overload can raise a runtime error (DuckDB's `GetErrorMode() ==
    /// CAN_THROW_RUNTIME_ERROR`).
    pub fn can_throw(&self) -> bool {
        self.errors == FunctionErrors::CanThrowRuntimeError
    }

    /// Sets the catalog and schema of the function's catalog entry (see
    /// [`ScalarFunction::catalog_name`]); empty ones for a function the engine uses
    /// directly rather than through the catalog (DuckDB's `XFun::GetFunction()`).
    pub fn set_catalog_entry(&mut self, catalog: &Arc<[u8]>, schema: &Arc<[u8]>) {
        self.catalog_name = Arc::clone(catalog);
        self.schema_name = Arc::clone(schema);
    }

    /// Forgets the catalog entry: the bind made a new function object (DuckDB's
    /// `function = GetX(...)` binds and `XFun::GetFunction()` callers).
    pub fn clear_catalog_entry(&mut self) {
        let empty: Arc<[u8]> = Arc::from(b"".as_slice());
        self.set_catalog_entry(&empty, &empty);
    }

    /// Casts argument `index` of the call to `target` (see
    /// [`ScalarFunction::argument_casts`]).
    pub fn cast_argument(&mut self, index: usize, target: LogicalType) {
        self.argument_casts.push((index, target));
    }

    /// Removes argument `index`, which the bind consumed, keeping the arguments as they
    /// were before the first removal (DuckDB's `Function::EraseArgument`).
    pub fn erase_argument(&mut self, index: usize) {
        if self.original_arguments.is_empty() {
            self.original_arguments.clone_from(&self.arguments);
        }
        self.arguments.remove(index);
        self.erased_arguments.push(index);
    }

    /// Sets the kernel for arguments without unicode (see [`ScalarFunction::ascii_kernel`]).
    #[must_use]
    pub fn with_ascii_kernel(
        mut self,
        kernel: impl Fn(&DataChunk, &mut FunctionState, &mut Vector) -> Result<()> + Send + Sync + 'static,
    ) -> Self {
        self.ascii_kernel = Some(Arc::new(kernel));
        self
    }

    /// Sets the bind-expression callback (see [`ScalarFunction::bind_expression`]).
    #[must_use]
    pub fn with_bind_expression(
        mut self,
        bind_expression: impl Fn(Option<&dyn FunctionData>, &[LogicalType]) -> Option<Value>
        + Send
        + Sync
        + 'static,
    ) -> Self {
        self.bind_expression = Some(Arc::new(move |data, types| Ok(bind_expression(data, types))));
        self
    }

    /// Sets a bind-time expression callback that can raise a native binding error.
    #[must_use]
    pub fn with_fallible_bind_expression(
        mut self,
        bind_expression: impl Fn(Option<&dyn FunctionData>, &[LogicalType]) -> Result<Option<Value>>
        + Send
        + Sync
        + 'static,
    ) -> Self {
        self.bind_expression = Some(Arc::new(bind_expression));
        self
    }

    /// Sets the bind data writer (see [`ScalarFunction::serialize`]).
    #[must_use]
    pub fn with_serialize(
        mut self,
        serialize: impl Fn(&mut dyn Serializer, Option<&dyn FunctionData>, &Self) -> Result<()>
        + Send
        + Sync
        + 'static,
    ) -> Self {
        self.serialize = Some(Arc::new(serialize));
        self
    }

    /// Marks the bind as DuckDB's `resolve_types` (see [`ScalarFunction::resolves_types`]).
    #[must_use]
    pub fn resolving_types(mut self) -> Self {
        self.resolves_types = true;
        self
    }

    /// Sets the bind callback.
    #[must_use]
    pub fn with_bind(
        mut self,
        bind: impl Fn(&mut ScalarFunction, &BindInput<'_>) -> Result<Option<Arc<dyn FunctionData>>>
        + Send
        + Sync
        + 'static,
    ) -> Self {
        self.bind = Some(Arc::new(bind));
        self
    }
}

impl fmt::Debug for ScalarFunction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ScalarFunction")
            .field("name", &self.name)
            .field("arguments", &self.arguments)
            .field("varargs", &self.varargs)
            .field("return_type", &self.return_type)
            .field("null_handling", &self.null_handling)
            .field("stability", &self.stability)
            .field("errors", &self.errors)
            .field("has_bind", &self.bind.is_some())
            .finish_non_exhaustive()
    }
}

/// All overloads registered under one name.
#[derive(Clone, Debug)]
pub struct ScalarFunctionSet {
    pub name: roastedduck_common::ByteString,
    pub functions: Vec<ScalarFunction>,
}

impl ScalarFunctionSet {
    pub fn new(name: impl Into<roastedduck_common::ByteString>) -> Self {
        Self {
            name: name.into(),
            functions: Vec::new(),
        }
    }

    pub fn add(&mut self, function: ScalarFunction) {
        self.functions.push(function);
    }

    /// Marks every overload as able to raise a runtime error (DuckDB's
    /// `ScalarFunctionSet::SetFallible`).
    pub fn set_fallible(&mut self) {
        for function in &mut self.functions {
            function.set_fallible();
        }
    }

    /// [`ScalarFunctionSet::set_fallible`] as a builder.
    #[must_use]
    pub fn fallible(mut self) -> Self {
        self.set_fallible();
        self
    }

    /// Sets the stability of every overload (DuckDB's `ScalarFunctionSet::SetStability`),
    /// as a builder.
    #[must_use]
    pub fn with_stability(mut self, stability: Stability) -> Self {
        for function in &mut self.functions {
            function.stability = stability;
        }
        self
    }

    /// Adds the overloads of `new_functions` (DuckDB's `FunctionSet::MergeFunctionSet`): an
    /// overload with the same arguments, return type and varargs (`ScalarFunction::Equal`)
    /// replaces the existing one in place if `override_existing`, otherwise the merge fails,
    /// leaving the set unchanged, and `false` is returned; the others are appended.
    pub fn merge_function_set(&mut self, new_functions: Self, override_existing: bool) -> bool {
        let same = |existing: &ScalarFunction, function: &ScalarFunction| {
            existing.arguments == function.arguments
                && existing.return_type == function.return_type
                && existing.varargs == function.varargs
        };
        if !override_existing
            && new_functions
                .functions
                .iter()
                .any(|function| self.functions.iter().any(|existing| same(existing, function)))
        {
            return false;
        }
        for function in new_functions.functions {
            match self
                .functions
                .iter_mut()
                .find(|existing| same(existing, &function))
            {
                Some(existing) => *existing = function,
                None => self.functions.push(function),
            }
        }
        true
    }
}

/// The bind data of `alias(x)`: the name of its argument expression, retained at bind
/// time (DuckDB's `AliasBindData`); SQL export reads it back (`AliasUnbind`).
#[derive(Debug, Clone, PartialEq)]
pub struct AliasName(pub roastedduck_common::ByteString);

impl FunctionData for AliasName {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// A scalar bind that replaces the call with a concrete unary overload.
#[derive(Debug)]
pub struct UnarySpecialization {
    pub name: &'static str,
    pub argument: usize,
}
