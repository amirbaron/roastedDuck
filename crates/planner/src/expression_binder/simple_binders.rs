//! Expression binders that only restrict the base behaviour (DuckDB's `WhereBinder`,
//! `ConstantBinder`, `AggregateBinder`, `InsertBinder` and `TableFunctionBinder`).

use roastedduck_ast::{ParsedExpression, ParsedExpressionKind};
use roastedduck_common::{Error, Result};
use roastedduck_types::{LogicalType, Value};

use super::base::{BinderBase, expression_binder_accessors, expression_binder_base};
use super::base_select_binder::SelectBindState;
use super::column_alias_binder::ColumnAliasBinder;
use super::{
    BindError, BindResult, ExpressionBinder, parameter_not_resolved, unsupported,
};
use crate::binder::expression::{bind_expression_base, bind_unsupported_expression};
use crate::binder::{Binder, DUMMY_NAME, Scope};
use crate::expression::Expression;

/// The base expression binder without specialisation (DuckDB's `ExpressionBinder` used
/// directly, as for LIMIT values).
#[derive(Debug)]
pub struct BaseBinder<'a> {
    base: BinderBase<'a>,
}

impl<'a> BaseBinder<'a> {
    pub fn new(binder: &'a mut Binder, outer: Option<&'a mut dyn Scope>) -> Self {
        Self {
            base: BinderBase::new(binder, outer),
        }
    }
}

expression_binder_base!(BaseBinder);

impl ExpressionBinder for BaseBinder<'_> {
    expression_binder_accessors!();
}

/// The WHERE clause (DuckDB's `WhereBinder`): select-list aliases may be referenced.
#[derive(Debug)]
pub struct WhereBinder<'a> {
    base: BinderBase<'a>,
    /// The select list whose aliases may be referenced, if any.
    bind_state: Option<&'a mut SelectBindState>,
    alias_binder: ColumnAliasBinder,
}

impl<'a> WhereBinder<'a> {
    pub fn new(
        binder: &'a mut Binder,
        outer: Option<&'a mut dyn Scope>,
        bind_state: Option<&'a mut SelectBindState>,
    ) -> Self {
        Self {
            base: BinderBase::new(binder, outer).with_target_type(LogicalType::BOOLEAN),
            bind_state,
            alias_binder: ColumnAliasBinder::default(),
        }
    }
}

expression_binder_base!(WhereBinder {
    fn does_column_alias_exist(&self, names: &[roastedduck_common::ByteString]) -> bool {
        self.bind_state
            .as_deref()
            .is_some_and(|state| ColumnAliasBinder::does_column_alias_exist(state, names))
    }
});

impl ExpressionBinder for WhereBinder<'_> {
    expression_binder_accessors!();

    fn bind_expression(
        &mut self,
        expr: &mut ParsedExpression,
        depth: u64,
        root_expression: bool,
    ) -> Result<BindResult> {
        match &expr.kind {
            ParsedExpressionKind::Default => {
                bind_unsupported_expression(self, expr, depth, "WHERE clause cannot contain DEFAULT clause")
            }
            ParsedExpressionKind::Window(_) => bind_unsupported_expression(
                self,
                expr,
                depth,
                "WHERE clause cannot contain window functions!",
            ),
            _ => bind_expression_base(self, expr, depth, root_expression),
        }
    }

    fn unsupported_aggregate_message(&self) -> roastedduck_common::ByteString {
        "WHERE clause cannot contain aggregates!".into()
    }

    fn try_resolve_alias_reference(
        &mut self,
        expr: &mut ParsedExpression,
        depth: u64,
        root_expression: bool,
    ) -> Result<Option<BindResult>> {
        let Some(bind_state) = self.bind_state.as_deref_mut() else {
            return Ok(None);
        };
        let Some(index) = self.alias_binder.begin(bind_state, expr)? else {
            return Ok(None);
        };
        let result = self.bind_expression(expr, depth, root_expression);
        self.alias_binder.end(index);
        result.map(Some)
    }
}

/// Expressions that must be constant, such as LIMIT values (DuckDB's `ConstantBinder`).
#[derive(Debug)]
pub struct ConstantBinder<'a> {
    base: BinderBase<'a>,
    clause: roastedduck_common::ByteString,
}

impl<'a> ConstantBinder<'a> {
    pub fn new(
        binder: &'a mut Binder,
        outer: Option<&'a mut dyn Scope>,
        clause: impl Into<roastedduck_common::ByteString>,
    ) -> Self {
        Self {
            base: BinderBase::new(binder, outer),
            clause: clause.into(),
        }
    }

    /// Casts the bound expression to `target` (DuckDB's `target_type`).
    #[must_use]
    pub fn with_target_type(mut self, target: LogicalType) -> Self {
        self.base = self.base.with_target_type(target);
        self
    }
}

expression_binder_base!(ConstantBinder);

impl ExpressionBinder for ConstantBinder<'_> {
    expression_binder_accessors!();

    fn bind_expression(
        &mut self,
        expr: &mut ParsedExpression,
        depth: u64,
        root_expression: bool,
    ) -> Result<BindResult> {
        match &expr.kind {
            ParsedExpressionKind::ColumnRef(column) => {
                if let [name] = column.column_names.as_slice()
                    && let Some(mut function) = self.sql_value_function(name)
                {
                    *expr = function.clone();
                    return self.bind_expression(&mut function, depth, root_expression);
                }
                Err(unsupported(
                    expr,
                    roastedduck_common::byte_format!("{} cannot contain column names", self.clause),
                )
                .error)
            }
            ParsedExpressionKind::Subquery(_) => Err(Error::binder(roastedduck_common::byte_format!(
                "{} cannot contain subqueries",
                self.clause
            ))),
            ParsedExpressionKind::Default => {
                let message =
                    roastedduck_common::byte_format!("{} cannot contain DEFAULT clause", self.clause);
                bind_unsupported_expression(self, expr, depth, &message)
            }
            ParsedExpressionKind::Window(_) => {
                let message =
                    roastedduck_common::byte_format!("{} cannot contain window functions!", self.clause);
                bind_unsupported_expression(self, expr, depth, &message)
            }
            _ => bind_expression_base(self, expr, depth, root_expression),
        }
    }

    fn unsupported_aggregate_message(&self) -> roastedduck_common::ByteString {
        roastedduck_common::byte_format!("{} cannot contain aggregates!", self.clause)
    }
}

/// Expressions over a relation's columns outside a query, such as the `ORDER_BY` of COPY
/// (DuckDB's `RelationBinder`): no aggregates, subqueries, window functions or DEFAULT.
#[derive(Debug)]
pub struct RelationBinder<'a> {
    base: BinderBase<'a>,
    op: roastedduck_common::ByteString,
}

impl<'a> RelationBinder<'a> {
    pub fn new(
        binder: &'a mut Binder,
        outer: Option<&'a mut dyn Scope>,
        op: impl Into<roastedduck_common::ByteString>,
    ) -> Self {
        Self {
            base: BinderBase::new(binder, outer),
            op: op.into(),
        }
    }
}

expression_binder_base!(RelationBinder);

impl ExpressionBinder for RelationBinder<'_> {
    expression_binder_accessors!();

    fn bind_expression(
        &mut self,
        expr: &mut ParsedExpression,
        depth: u64,
        root_expression: bool,
    ) -> Result<BindResult> {
        let message = match &expr.kind {
            ParsedExpressionKind::Default => {
                roastedduck_common::byte_format!("{} cannot contain DEFAULT clause", self.op)
            }
            ParsedExpressionKind::Subquery(_) => {
                roastedduck_common::byte_format!("subqueries are not allowed in {}", self.op)
            }
            ParsedExpressionKind::Window(_) => {
                roastedduck_common::byte_format!("window functions are not allowed in {}", self.op)
            }
            _ => return bind_expression_base(self, expr, depth, root_expression),
        };
        Ok(BindResult::Unbound(unsupported(expr, message)))
    }

    fn unsupported_aggregate_message(&self) -> roastedduck_common::ByteString {
        roastedduck_common::byte_format!("aggregate functions are not allowed in {}", self.op)
    }
}

/// The `PARTITION_PATH` of COPY (DuckDB's `PartitionPathBinder` in `bind_copy.cpp`): it may only
/// reference partition columns, partition column `i` (in `PARTITION_BY` order) bound as reference `i`.
#[derive(Debug)]
pub struct PartitionPathBinder<'a> {
    base: BinderBase<'a>,
    names: &'a [roastedduck_common::ByteString],
    types: &'a [LogicalType],
    partition_columns: &'a [usize],
}

impl<'a> PartitionPathBinder<'a> {
    pub fn new(
        binder: &'a mut Binder,
        outer: Option<&'a mut dyn Scope>,
        names: &'a [roastedduck_common::ByteString],
        types: &'a [LogicalType],
        partition_columns: &'a [usize],
    ) -> Self {
        Self {
            base: BinderBase::new(binder, outer).with_target_type(LogicalType::VARCHAR),
            names,
            types,
            partition_columns,
        }
    }
}

expression_binder_base!(PartitionPathBinder);

impl ExpressionBinder for PartitionPathBinder<'_> {
    expression_binder_accessors!();

    fn bind_expression(
        &mut self,
        expr: &mut ParsedExpression,
        depth: u64,
        root_expression: bool,
    ) -> Result<BindResult> {
        match &expr.kind {
            ParsedExpressionKind::Window(_) => Ok(BindResult::Unbound(unsupported(
                expr,
                "window functions are not allowed in PARTITION_PATH",
            ))),
            ParsedExpressionKind::Subquery(_) => Ok(BindResult::Unbound(unsupported(
                expr,
                "cannot use subquery in PARTITION_PATH",
            ))),
            ParsedExpressionKind::ColumnRef(column) => {
                if let [name] = column.column_names.as_slice() {
                    for (index, &column_index) in self.partition_columns.iter().enumerate() {
                        if self.names[column_index].eq_ignore_ascii_case(name) {
                            return Ok(Expression::reference(
                                name.clone(),
                                self.types[column_index].clone(),
                                index as u64,
                            )
                            .into());
                        }
                    }
                }
                Err(Error::binder(roastedduck_common::byte_format!(
                    "Column \"{}\" referenced in PARTITION_PATH is not a PARTITION_BY column",
                    roastedduck_common::ByteString::join(&column.column_names, ".")
                ))
                .with_location(expr.location()))
            }
            _ => bind_expression_base(self, expr, depth, root_expression),
        }
    }

    fn unsupported_aggregate_message(&self) -> roastedduck_common::ByteString {
        "aggregate functions are not allowed in PARTITION_PATH".into()
    }

    fn lambda_function_error(&self) -> Option<roastedduck_common::ByteString> {
        Some("lambda functions are not allowed in PARTITION_PATH".into())
    }
}

/// The arguments of an aggregate (DuckDB's `AggregateBinder`): no nested aggregates or
/// window functions. It replaces the select binder of its level while active.
#[derive(Debug)]
pub struct AggregateBinder<'a> {
    base: BinderBase<'a>,
    inaccessible_lambdas: usize,
    /// Whether the aggregate's `FILTER` is being bound (`inside_aggregate_filter`).
    in_filter: bool,
    aliases: Option<(&'a mut SelectBindState, usize)>,
}

impl<'a> AggregateBinder<'a> {
    pub fn new(binder: &'a mut Binder, outer: Option<&'a mut dyn Scope>) -> Self {
        Self {
            base: BinderBase::new(binder, outer),
            inaccessible_lambdas: 0,
            in_filter: false,
            aliases: None,
        }
    }

    pub(super) fn with_aliases(mut self, state: &'a mut SelectBindState, bound_count: usize) -> Self {
        self.aliases = Some((state, bound_count));
        self
    }

    /// Binds the `FILTER` of the aggregate.
    pub(super) fn bind_filter(
        &mut self,
        filter: &mut ParsedExpression,
        error: &mut Option<BindError>,
    ) -> Result<()> {
        self.in_filter = true;
        let result = self.bind_child(filter, 0, error);
        self.in_filter = false;
        result
    }

    /// Aggregates are evaluated before the enclosing lambda. Keep its
    /// parameters visible for diagnostics but disallow references to them.
    pub(super) fn with_outer_lambdas(mut self, bindings: Vec<crate::binder::Binding>) -> Self {
        self.inaccessible_lambdas = bindings.len();
        self.base.state.lambda_bindings = bindings;
        self
    }
}

expression_binder_base!(AggregateBinder);

impl ExpressionBinder for AggregateBinder<'_> {
    expression_binder_accessors!();

    fn bind_expression(
        &mut self,
        expr: &mut ParsedExpression,
        depth: u64,
        root_expression: bool,
    ) -> Result<BindResult> {
        if let ParsedExpressionKind::LambdaRef(parameter) = &expr.kind
            && parameter.lambda_idx < self.inaccessible_lambdas as u64
        {
            return Err(
                Error::binder("aggregate functions cannot reference lambda parameters")
                    .with_location(expr.location()),
            );
        }
        if let ParsedExpressionKind::Window(_) = expr.kind {
            return Err(unsupported(
                expr,
                "aggregate function calls cannot contain window function calls",
            )
            .error);
        }
        bind_expression_base(self, expr, depth, root_expression)
    }

    fn try_resolve_alias_reference(
        &mut self,
        expr: &mut ParsedExpression,
        depth: u64,
        _root_expression: bool,
    ) -> Result<Option<BindResult>> {
        let Some((state, bound_count)) = &mut self.aliases else {
            return Ok(None);
        };
        let Some(mut copy) = state.select_alias(expr, *bound_count)? else {
            return Ok(None);
        };
        self.bind_expression(&mut copy, depth, false).map(Some)
    }

    fn unsupported_aggregate_message(&self) -> roastedduck_common::ByteString {
        if self.in_filter {
            "aggregate functions are not allowed in FILTER".into()
        } else {
            "aggregate function calls cannot be nested".into()
        }
    }
}

/// The rows of a VALUES list (DuckDB's `InsertBinder`).
#[derive(Debug)]
pub struct InsertBinder<'a> {
    base: BinderBase<'a>,
}

impl<'a> InsertBinder<'a> {
    pub fn new(binder: &'a mut Binder, outer: Option<&'a mut dyn Scope>) -> Self {
        Self {
            base: BinderBase::new(binder, outer),
        }
    }

    /// Sets the type the next expression is cast to.
    pub fn set_target_type(&mut self, target: Option<LogicalType>) {
        self.base.state.target_type = target;
    }
}

expression_binder_base!(InsertBinder);

impl ExpressionBinder for InsertBinder<'_> {
    expression_binder_accessors!();

    fn bind_expression(
        &mut self,
        expr: &mut ParsedExpression,
        depth: u64,
        root_expression: bool,
    ) -> Result<BindResult> {
        match &expr.kind {
            ParsedExpressionKind::Default => Ok(BindResult::Unbound(unsupported(
                expr,
                "DEFAULT is not allowed here!",
            ))),
            ParsedExpressionKind::Window(_) => Ok(BindResult::Unbound(unsupported(
                expr,
                "INSERT statement cannot contain window functions!",
            ))),
            _ => bind_expression_base(self, expr, depth, root_expression),
        }
    }

    fn unsupported_aggregate_message(&self) -> roastedduck_common::ByteString {
        "INSERT statement cannot contain aggregates!".into()
    }
}

/// Table function arguments and COLUMNS expressions (DuckDB's `TableFunctionBinder`):
/// unknown names become strings, lateral columns are rejected.
#[derive(Debug)]
pub struct TableFunctionBinder<'a> {
    base: BinderBase<'a>,
    table_function_name: String,
    clause: roastedduck_common::ByteString,
    /// Whether `current_date` and similar names are evaluated.
    pub accept_sql_value_functions: bool,
}

impl<'a> TableFunctionBinder<'a> {
    pub fn new(
        binder: &'a mut Binder,
        outer: Option<&'a mut dyn Scope>,
        table_function_name: impl Into<String>,
        clause: impl Into<roastedduck_common::ByteString>,
    ) -> Self {
        Self {
            base: BinderBase::new(binder, outer),
            table_function_name: table_function_name.into(),
            clause: clause.into(),
            accept_sql_value_functions: true,
        }
    }

    /// DuckDB's `TableFunctionBinder::BindColumnReference`.
    fn bind_column_reference(
        &mut self,
        expr: &mut ParsedExpression,
        depth: u64,
        root_expression: bool,
    ) -> Result<BindResult> {
        let ParsedExpressionKind::ColumnRef(column) = &expr.kind else {
            return Err(Error::internal("expected a column reference"));
        };
        let names = column.column_names.clone();
        let macro_parameter = self
            .base
            .binder
            .macro_binding
            .as_ref()
            .zip(names.last())
            .is_some_and(|(binding, name)| binding.has_matching_binding(name));
        if names.len() == 1 {
            if let Some(index) = self
                .base
                .state
                .lambda_bindings
                .iter()
                .rposition(|binding| binding.has_matching_binding(&names[0]))
            {
                return Ok(crate::binder::expression::bind_lambda_parameter(
                    &mut self.base.state.lambda_bindings,
                    index as u64,
                    &names[0],
                    depth,
                )?
                .into());
            }
            if macro_parameter {
                return Err(parameter_not_resolved());
            }
        } else if names[0]
            .windows(DUMMY_NAME.len())
            .any(|part| part == DUMMY_NAME.as_bytes())
            && macro_parameter
        {
            return Err(parameter_not_resolved());
        }
        let location = expr.location();
        let result_name = roastedduck_common::ByteString::join(&names, ".");
        // The name is never a column of this level, only of an enclosing one: a lateral parameter.
        // A level can have the name and still fail to bind it, which leaves it a string.
        let not_a_parameter = || {
            BindError::binder(roastedduck_common::byte_format!(
                "Referenced column \"{result_name}\" not found in FROM clause!"
            ))
        };
        if !self.table_function_name.is_empty()
            && let BindResult::Bound(_) =
                super::scope_resolution::bind_in_enclosing_scope(self, expr, depth, not_a_parameter())?
        {
            return Err(Error::binder(roastedduck_common::byte_format!(
                "Table function \"{}\" does not support lateral join column parameters - cannot use column \"{}\" \
                 in this context.\nThe function only supports literals as parameters.",
                self.table_function_name, result_name
            ))
            .with_location(location));
        }
        if self.accept_sql_value_functions
            && let Some(mut function) = names.last().and_then(|name| self.sql_value_function(name))
        {
            return self.bind_expression(&mut function, depth, root_expression);
        }
        if self.table_function_name.is_empty() {
            // a COLUMNS expression: an enclosing level may still own the name
            let result =
                super::scope_resolution::bind_in_enclosing_scope(self, expr, depth, not_a_parameter())?;
            if let BindResult::Bound(_) = &result {
                return Ok(result);
            }
            return Err(Error::binder(roastedduck_common::byte_format!(
                "Failed to bind \"{result_name}\" - COLUMNS expression can only contain lambda parameters"
            ))
            .with_location(location));
        }
        // `IdentifierConversionPolicy`: column lists (`accept_sql_value_functions` off) always
        // read names as strings; other arguments follow `table_function_identifier_conversion`.
        if self.accept_sql_value_functions {
            let context = std::sync::Arc::clone(&self.base.binder.context);
            let setting = context
                .function_client
                .settings()
                .and_then(|settings| settings.current_setting("table_function_identifier_conversion").ok())
                .and_then(|value| value.to_varchar().ok())
                .unwrap_or_default()
                .to_ascii_uppercase();
            let message = roastedduck_common::byte_format!(
                "Deprecated implicit conversion of unbound identifiers to strings in table function arguments \
                 detected. Please use a string literal instead, e.g. {}.\nUse SET \
                 table_function_identifier_conversion='ENABLE_IMPLICIT_STRING' to revert to the deprecated \
                 behavior.",
                roastedduck_types::identifier::write_quoted_bytes(result_name.as_bytes(), b'\'')
            );
            if setting == "DISABLE_IMPLICIT_STRING" {
                return Err(Error::binder(message).with_location(location));
            }
            if (setting.is_empty() || setting == "DEFAULT")
                && let Some(logger) = context.function_client.logger()
                && logger.should_log(
                    roastedduck_function::logging::LogScope::Connection,
                    "",
                    roastedduck_function::logging::LogLevel::Warning,
                )
            {
                logger.write_log_bytes(
                    roastedduck_function::logging::LogScope::Connection,
                    "",
                    roastedduck_function::logging::LogLevel::Warning,
                    &message,
                )?;
            }
        }
        Ok(Expression::constant(Value::try_varchar(result_name.as_bytes())?).into())
    }
}

expression_binder_base!(TableFunctionBinder);

impl ExpressionBinder for TableFunctionBinder<'_> {
    expression_binder_accessors!();

    fn bind_expression(
        &mut self,
        expr: &mut ParsedExpression,
        depth: u64,
        root_expression: bool,
    ) -> Result<BindResult> {
        match &expr.kind {
            ParsedExpressionKind::ColumnRef(_) => self.bind_column_reference(expr, depth, root_expression),
            ParsedExpressionKind::Subquery(_) => Err(Error::binder(roastedduck_common::byte_format!(
                "{} cannot contain subqueries",
                self.clause
            ))),
            ParsedExpressionKind::Default => Ok(BindResult::error(roastedduck_common::byte_format!(
                "{} cannot contain DEFAULT clause",
                self.clause
            ))),
            ParsedExpressionKind::Window(_) => Ok(BindResult::error(roastedduck_common::byte_format!(
                "{} cannot contain window functions!",
                self.clause
            ))),
            _ => bind_expression_base(self, expr, depth, root_expression),
        }
    }

    fn unsupported_aggregate_message(&self) -> roastedduck_common::ByteString {
        roastedduck_common::byte_format!("{} cannot contain aggregates!", self.clause)
    }
}
