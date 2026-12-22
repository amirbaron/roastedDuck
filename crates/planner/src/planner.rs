//! The entry point from statements to logical plans (DuckDB's `Planner`).

use std::collections::BTreeSet;
use std::sync::Arc;

use roastedduck_ast::SqlStatement;
use roastedduck_common::{CaseInsensitiveMap, Error, ErrorKind, Result};
use roastedduck_types::LogicalType;

use crate::binder::statement::{BoundPragmaInfo, bind_statement};
use crate::binder::{BindScope, Binder, BindingMode};
use crate::context::ClientContext;
use crate::expression::BoundParameterData;
use crate::kept_binds::{KeptBind, KeptBinds};
use crate::operator::LogicalOperator;
use crate::prepared::{BoundParameterMap, PreparedStatementData, StatementProperties};

/// A planned statement (the members DuckDB's `Planner` fills in).
#[derive(Debug)]
pub struct PlannedStatement {
    /// `None` when parameter types could not be resolved (the statement can only be
    /// prepared, not run).
    pub plan: Option<LogicalOperator>,
    pub names: Vec<roastedduck_common::ByteString>,
    pub types: Vec<LogicalType>,
    pub properties: StatementProperties,
    /// The statement's parameters and their resolved types.
    pub parameters:
        CaseInsensitiveMap<crate::expression::SharedParameterData, roastedduck_common::ByteString>,
    /// The number of table indexes the binder generated; DuckDB's optimizer generates
    /// further ones with the same binder (`Optimizer(*planner.binder, context)`).
    pub table_index_count: u64,
    /// For a statement being prepared: what binding it already ran.
    pub kept_binds: Vec<KeptBind>,
}

/// Binds statements into logical plans.
#[derive(Debug)]
pub struct Planner {
    context: Arc<ClientContext>,
}

/// Replaces each row trigger by a dependent join of its rows and its body, so that the
/// decorrelation of dependent joins flattens the body (DuckDB 2.0.1's
/// `RewriteTriggersToDependent`). A body has side effects and fires once per row: it is
/// deduplicated on a `row_number()` key, not on the `NEW` columns, under which rows with
/// equal values would fire once (`PerformDuplicateElimination`'s `perform_delim = false`).
fn rewrite_triggers_to_dependent(binder: &Binder, op: &mut LogicalOperator) {
    use crate::operator::{LogicalDependentJoin, LogicalKind};
    roastedduck_common::stack::grow(|| {
        for child in &mut op.children {
            rewrite_triggers_to_dependent(binder, child);
        }
    });
    for child in &mut op.children {
        let LogicalKind::Trigger(trigger) = &mut child.kind else {
            continue;
        };
        let mut join = LogicalDependentJoin::new(roastedduck_ast::JoinType::Inner);
        join.correlated_columns = std::mem::take(&mut trigger.correlated_columns);
        join.correlated_columns.add_column(crate::binder::CorrelatedColumnInfo {
            binding: crate::ColumnBinding::new(binder.generate_table_index(), 0),
            logical_type: LogicalType::BIGINT,
            name: "delim_index".into(),
            depth: 0,
        });
        join.correlated_columns.set_delim_index_to_zero();
        join.perform_delim = false;
        let children = std::mem::take(&mut child.children);
        *child = LogicalOperator::new(LogicalKind::DependentJoin(Box::new(join))).with_children(children);
    }
}

/// DuckDB's `CheckTreeDepth`, walking the plan without recursion.
fn check_tree_depth(op: &LogicalOperator, max_depth: u64) -> Result<()> {
    let mut pending = vec![(op, 0)];
    while let Some((op, depth)) = pending.pop() {
        if depth >= max_depth {
            return Err(Error::parser(format!(
                "Maximum tree depth of {max_depth} exceeded in logical planner"
            )));
        }
        pending.extend(op.children.iter().map(|child| (child, depth + 1)));
    }
    Ok(())
}

/// How deeply a bound plan nests: its operator tree, its deepest expression and its most
/// nested type. Optimizing, planning physically, executing and dropping a plan recurse along
/// all three, so binding, which expands views, macros, CTEs and subqueries the parser could not
/// measure, is followed by this measure of what it produced ([`PlanDepth::stack_size`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PlanDepth {
    /// Operators on the longest path from the root to a leaf.
    pub operators: usize,
    /// Levels of the deepest expression of any operator.
    pub expressions: usize,
    /// Levels of the most nested type of an expression or an operator's output.
    pub types: usize,
}

/// The stack the work after binding takes for each level of the operator tree, of an
/// expression and of a type, at most, and for the rest of it. Measured on release builds
/// over the re-review's nesting forms and more (peak stack of that work on a fresh segment):
/// at most 15.1 KiB per operator level (INTERSECT and CTE chains), 3.4 KiB per expression
/// level and 0.6 KiB per type level; the budgets keep a margin of three or more. Debug builds
/// take about four times as much.
const STACK_PER_OPERATOR: usize = 48 * 1024;
const STACK_PER_EXPRESSION: usize = 16 * 1024;
const STACK_PER_TYPE_LEVEL: usize = 2 * 1024;
const PLAN_STACK_BASE: usize = 256 * 1024;
const DEBUG_STACK_FACTOR: usize = if cfg!(debug_assertions) { 4 } else { 1 };

impl PlanDepth {
    /// Measures `plan`, walking it without recursion.
    pub fn of(plan: &mut LogicalOperator) -> Self {
        let mut depth = Self::default();
        let mut pending = vec![(plan, 1)];
        while let Some((op, level)) = pending.pop() {
            depth.operators = depth.operators.max(level);
            for ty in &op.types {
                depth.types = depth.types.max(type_depth(ty));
            }
            op.for_each_expression_mut(|expression| {
                let (levels, types) = expression_depth(expression);
                depth.expressions = depth.expressions.max(levels);
                depth.types = depth.types.max(types);
            });
            for expression in side_expressions(op) {
                let (levels, types) = expression_depth(expression);
                depth.expressions = depth.expressions.max(levels);
                depth.types = depth.types.max(types);
            }
            pending.extend(op.children.iter_mut().map(|child| (child, level + 1)));
        }
        depth
    }

    /// Measures `expressions` evaluated outside a plan (an index's keys), as a plan of one
    /// operator.
    pub fn of_expressions(expressions: &[crate::expression::Expression]) -> Self {
        let mut depth = Self {
            operators: 1,
            ..Self::default()
        };
        for expression in expressions {
            let (levels, types) = expression_depth(expression);
            depth.expressions = depth.expressions.max(levels);
            depth.types = depth.types.max(types);
        }
        depth
    }

    /// The stack that working on values of `types` outside a plan (casting a result for a
    /// client, copying it, dropping it) takes beyond flat values: a level of the most nested
    /// type each, as in a plan.
    pub fn nested_types_stack<'a>(types: impl IntoIterator<Item = &'a LogicalType>) -> usize {
        types
            .into_iter()
            .map(type_depth)
            .max()
            .unwrap_or(0)
            .saturating_mul(STACK_PER_TYPE_LEVEL)
            .saturating_mul(DEBUG_STACK_FACTOR)
    }

    /// The stack that optimizing, planning physically, executing and dropping the plan take
    /// at most: a frame chain along the operator tree, with the deepest expression and the
    /// most nested type on top.
    pub fn stack_size(&self) -> usize {
        let operators = self.operators.saturating_mul(STACK_PER_OPERATOR);
        let expressions = self.expressions.saturating_mul(STACK_PER_EXPRESSION);
        let types = self.types.saturating_mul(STACK_PER_TYPE_LEVEL);
        PLAN_STACK_BASE
            .saturating_add(operators)
            .saturating_add(expressions)
            .saturating_add(types)
            .saturating_mul(DEBUG_STACK_FACTOR)
    }
}

/// The levels of `expression` and of the most nested type among its nodes, walked without
/// recursion. Every statement is measured, so leaves and flat types take no allocation.
/// The body of a lambda function (`list_transform(l, x -> ...)`) counts as a level below
/// its call: it is not a child, but it is copied, executed and dropped with the call.
fn expression_depth(expression: &crate::expression::Expression) -> (usize, usize) {
    let children = nested(expression);
    let (mut deepest, mut types) = (1, type_depth(&expression.return_type));
    let mut pending: Vec<_> = children.into_iter().map(|child| (child, 2)).collect();
    while let Some((expression, level)) = pending.pop() {
        deepest = deepest.max(level);
        types = types.max(type_depth(&expression.return_type));
        pending.extend(nested(expression).into_iter().map(|child| (child, level + 1)));
    }
    (deepest, types)
}

/// The expressions one level below `expression`: its children and a lambda's body.
fn nested(expression: &crate::expression::Expression) -> Vec<&crate::expression::Expression> {
    let mut children = expression.children();
    match &expression.kind {
        crate::expression::ExpressionKind::Function(function) => {
            children.extend(function.lambda.as_deref());
        }
        crate::expression::ExpressionKind::Lambda(lambda) => {
            children.push(&lambda.lambda_expr);
            children.extend(&lambda.captures);
        }
        _ => {}
    }
    children
}

/// The expressions an operator evaluates besides its own (`expressions`): the defaults,
/// CHECKs and generated columns of the table an INSERT, UPDATE, DELETE or MERGE writes,
/// which the table stores at any depth, and the conditions and values of MERGE actions.
fn side_expressions(op: &LogicalOperator) -> Vec<&crate::expression::Expression> {
    use crate::operator::{BoundConstraint, LogicalKind};
    fn constraints(constraints: &[BoundConstraint]) -> Vec<&crate::expression::Expression> {
        constraints
            .iter()
            .filter_map(|constraint| match constraint {
                BoundConstraint::Check { expression, .. } | BoundConstraint::Generated { expression, .. } => {
                    Some(expression)
                }
                _ => None,
            })
            .collect()
    }
    match &op.kind {
        LogicalKind::Insert(insert) => {
            let mut expressions: Vec<_> = insert.bound_defaults.iter().collect();
            expressions.extend(constraints(&insert.bound_constraints));
            expressions
        }
        LogicalKind::Update(update) => {
            let mut expressions: Vec<_> = update.bound_defaults.iter().collect();
            expressions.extend(constraints(&update.bound_constraints));
            expressions
        }
        LogicalKind::Delete(delete) => constraints(&delete.bound_constraints),
        LogicalKind::MergeInto(merge) => {
            let mut expressions: Vec<_> = merge.bound_defaults.iter().collect();
            expressions.extend(constraints(&merge.bound_constraints));
            for action in merge.actions.values().flatten() {
                expressions.extend(action.condition.iter());
                expressions.extend(action.expressions.iter());
            }
            expressions
        }
        LogicalKind::CreateIndex(index) => index
            .expressions
            .iter()
            .chain(&index.unbound_expressions)
            .collect(),
        _ => Vec::new(),
    }
}

/// The levels of `ty` (a LIST of INTEGER has two), walked without recursion.
fn type_depth(ty: &LogicalType) -> usize {
    if ty.child_type().is_none() && ty.struct_children().is_none() {
        return 1;
    }
    let mut deepest = 0;
    let mut pending = vec![(ty, 1)];
    while let Some((ty, level)) = pending.pop() {
        deepest = deepest.max(level);
        if let Some(child) = ty.child_type() {
            pending.push((child, level + 1));
        }
        if let Some(children) = ty.struct_children() {
            pending.extend(children.iter().map(|(_, child)| (child, level + 1)));
        }
    }
    deepest
}

impl Planner {
    pub fn new(context: Arc<ClientContext>) -> Self {
        Self { context }
    }

    /// Binds and plans `statement` (DuckDB's `Planner::CreatePlan`), with values for
    /// parameters that are already known.
    pub fn create_plan_with_values(
        &self,
        mut statement: SqlStatement,
        values: CaseInsensitiveMap<BoundParameterData, roastedduck_common::ByteString>,
    ) -> Result<PlannedStatement> {
        self.create_plan_with_values_mut(&mut statement, BoundParameterMap::new(values), None)
    }

    /// Bind a relation while retaining injected external scan references in its tree.
    pub fn create_relation_plan(&self, statement: &mut SqlStatement) -> Result<PlannedStatement> {
        let mut bound = statement.clone();
        let mut replacements = Vec::new();
        let plan = self.create_plan_with_values_mut(
            &mut bound,
            BoundParameterMap::default(),
            Some(&mut replacements),
        )?;
        if let roastedduck_ast::SqlStatementKind::Select(original) = &mut statement.kind {
            roastedduck_ast::retain_external_replacement_list(original, replacements);
        }
        Ok(plan)
    }

    fn create_plan_with_values_mut(
        &self,
        statement: &mut SqlStatement,
        parameters: BoundParameterMap,
        retain_external: Option<&mut Vec<roastedduck_ast::TableRef>>,
    ) -> Result<PlannedStatement> {
        self.create_plan_in_mode(statement, parameters, retain_external, BindingMode::Standard)
    }

    fn create_plan_in_mode(
        &self,
        statement: &mut SqlStatement,
        parameters: BoundParameterMap,
        retain_external: Option<&mut Vec<roastedduck_ast::TableRef>>,
        mode: BindingMode,
    ) -> Result<PlannedStatement> {
        // The statements DuckDB's `Planner::CreatePlan` plans: all but the expanded ones
        // (`StatementTypeToString(MULTI_STATEMENT)` is `MULTI`).
        if let roastedduck_ast::SqlStatementKind::Multi(_) = statement.kind {
            return Err(Error::not_implemented("Cannot plan statement of type MULTI!"));
        }
        // DuckDB counts the parameters the parser found, bound or not.
        let parameter_count = statement.named_param_map.len();
        let mut binder = Binder::new(Arc::clone(&self.context))?;
        binder.set_binding_mode(mode);
        binder.set_statement_parameters(
            statement
                .named_param_map
                .iter()
                .map(|(name, _)| name.to_owned())
                .collect(),
        );
        if retain_external.is_some() {
            binder.capture_external_replacements();
        }
        binder.set_parameters(parameters);
        crate::remote_pushdown::rewrite(&binder, statement)?;
        let bound = {
            let mut scope = BindScope::root(&mut binder);
            bind_statement(&mut scope, statement)
        };
        if let Some(replacements) = retain_external {
            replacements.extend(binder.take_external_replacements());
        }
        let (mut plan, names, types, resolved) = match bound {
            Ok(bound) => (Some(bound.plan), bound.names, bound.types, true),
            Err(error) if error.kind() == ErrorKind::ParameterNotResolved => {
                (None, vec!["unknown".into()], vec![LogicalType::UNKNOWN], false)
            }
            Err(error) => return Err(error),
        };
        if let Some(mut bound_plan) = plan.take() {
            check_tree_depth(&bound_plan, self.context.config.max_expression_depth)?;
            // planner.cpp: row triggers become dependent joins, what binding left of the
            // subqueries is planned, then everything is flattened.
            rewrite_triggers_to_dependent(&binder, &mut bound_plan);
            crate::binder::query_node::RecursiveDependentJoinPlanner::plan(&mut binder, &mut bound_plan)?;
            let mut decorrelated = crate::subquery::decorrelate_independent(&binder, bound_plan)?;
            // `Planner::VerifyPlan`: the column bindings of the bound plan.
            crate::logical_plan_verifier::verify(&mut decorrelated, self.context.config.verify_column_bindings)?;
            if crate::operator::debug_plan_enabled() {
                eprintln!("{}", crate::operator::debug_plan(&decorrelated));
            }
            plan = Some(decorrelated);
        }
        let table_index_count = binder.table_index_count();
        let mut parameter_map = binder.take_parameters().unwrap_or_default();
        if let Some(plan) = &mut plan {
            crate::plan_serialization::verify_serialization(
                &self.context,
                plan,
                Some(&mut parameter_map.parameters),
            )?;
        }
        let kept_binds = parameter_map.kept_binds.into_kept();
        let mut properties = binder.properties();
        properties.parameter_count = parameter_count;
        properties.bound_all_parameters = !parameter_map.rebind && resolved;
        let mut parameters = CaseInsensitiveMap::default();
        for (identifier, data) in parameter_map.parameters {
            let mut locked = data.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if !locked.return_type.is_valid()
                || locked.return_type.id() == roastedduck_types::LogicalTypeId::Unknown
            {
                properties.bound_all_parameters = false;
                drop(locked);
                continue;
            }
            locked.value = roastedduck_types::Value::null(locked.return_type.clone());
            drop(locked);
            parameters.insert(identifier, data);
        }
        Ok(PlannedStatement {
            plan,
            names,
            types,
            properties,
            parameters,
            table_index_count,
            kept_binds,
        })
    }

    /// The tables `statement` uses, by name or by qualified name (the binding in DuckDB's
    /// `ClientContext::GetTableNames`).
    pub fn table_names(
        &self,
        mut statement: SqlStatement,
        qualified: bool,
    ) -> Result<BTreeSet<roastedduck_common::ByteString>> {
        let mut binder = Binder::new(Arc::clone(&self.context))?;
        binder.set_binding_mode(if qualified {
            BindingMode::ExtractQualifiedNames
        } else {
            BindingMode::ExtractNames
        });
        bind_statement(&mut BindScope::root(&mut binder), &mut statement)?;
        Ok(binder.take_table_names())
    }

    /// Binds and plans `statement` (DuckDB's `Planner::CreatePlan`).
    /// Binds a pragma's overload and arguments (DuckDB's `Binder::BindPragma`, which the
    /// `PragmaHandler` calls before replacing a pragma by its query).
    pub fn bind_pragma(&self, pragma: &mut roastedduck_ast::PragmaInfo) -> Result<BoundPragmaInfo> {
        let mut binder = Binder::new(Arc::clone(&self.context))?;
        let mut scope = BindScope::root(&mut binder);
        crate::binder::statement::bind_pragma_info(&mut scope, pragma)
    }

    pub fn create_plan(&self, statement: SqlStatement) -> Result<PlannedStatement> {
        self.create_plan_with_values(statement, CaseInsensitiveMap::default())
    }

    /// Prepares `statement` (DuckDB's `Planner::PrepareSQLStatement`).
    pub fn prepare(&self, statement: SqlStatement) -> Result<PreparedStatementData> {
        self.prepare_with_binds(statement, KeptBinds::default().preparing())
    }

    /// [`Planner::prepare`] for a statement that is part of another.
    pub(crate) fn prepare_with_binds(
        &self,
        statement: SqlStatement,
        kept_binds: KeptBinds,
    ) -> Result<PreparedStatementData> {
        let parameters = BoundParameterMap {
            kept_binds,
            ..BoundParameterMap::default()
        };
        let mut planned =
            self.create_plan_in_mode(&mut statement.clone(), parameters, None, BindingMode::Prepare)?;
        let mut prepared = self.prepared_data(statement, &planned);
        prepared.preparation_plan = planned.plan.take();
        Ok(prepared)
    }

    /// Plans a prepared statement again with parameter values, as `EXECUTE` does.
    pub fn prepare_with_values(
        &self,
        prepared: &PreparedStatementData,
        values: CaseInsensitiveMap<BoundParameterData, roastedduck_common::ByteString>,
    ) -> Result<(PreparedStatementData, LogicalOperator)> {
        self.prepare_with_values_and_binds(prepared, values, KeptBinds::default())
    }

    /// [`Planner::prepare_with_values`] for an `EXECUTE` statement.
    pub(crate) fn prepare_with_values_and_binds(
        &self,
        prepared: &PreparedStatementData,
        values: CaseInsensitiveMap<BoundParameterData, roastedduck_common::ByteString>,
        kept_binds: KeptBinds,
    ) -> Result<(PreparedStatementData, LogicalOperator)> {
        let statement = prepared.unbound_statement.clone();
        let mut parameters = BoundParameterMap::new(values);
        parameters.reuses_plan = !prepared.requires_rebind(&parameters.parameter_data);
        parameters.kept_binds = kept_binds;
        if parameters.reuses_plan {
            parameters.kept_binds.offer(&prepared.kept_binds);
        }
        let planned = self.create_plan_with_values_mut(&mut statement.clone(), parameters, None)?;
        let prepared = self.prepared_data(statement, &planned);
        let plan = planned
            .plan
            .ok_or_else(|| Error::internal("prepared statement without a plan"))?;
        Ok((prepared, plan))
    }

    fn prepared_data(&self, statement: SqlStatement, planned: &PlannedStatement) -> PreparedStatementData {
        PreparedStatementData {
            default_collation: (planned.plan.is_some() && !planned.properties.always_require_rebind)
                .then(|| self.context.config.default_collation.clone()),
            statement_type: statement.statement_type(),
            unbound_statement: statement,
            names: planned.names.clone(),
            types: planned.types.clone(),
            properties: planned.properties.clone(),
            value_map: planned.parameters.clone(),
            preparation_plan: None,
            kept_binds: planned.kept_binds.clone(),
        }
    }
}
