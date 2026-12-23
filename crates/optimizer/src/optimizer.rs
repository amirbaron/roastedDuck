//! The optimizer driver (DuckDB's `optimizer.cpp`): runs the passes in DuckDB's order,
//! each unless disabled through `disabled_optimizers`.

use std::cell::Cell;
use std::collections::BTreeSet;
use std::sync::Arc;

use roastedduck_catalog::EntryKind;
use roastedduck_common::string_util::candidates_error_message;
use roastedduck_common::{Error, Result, profiling, stack};
use roastedduck_planner::function_binder::FunctionBinder;
use roastedduck_planner::{
    ClientContext, Expression, LogicalKind, LogicalOperator, LogicalOperatorType, PlanDepth,
};

use crate::aggregate_rewrite::{self, Phase};
use crate::build_probe_side::optimize_build_probe_side;
use crate::column_lifetime_analyzer::analyze_column_lifetime;
use crate::expression_rewriter::ExpressionRewriter;
use crate::extension::{OptimizerRuleRegistry, OptimizerRules};
use crate::filter_pullup::FilterPullup;
use crate::filter_pushdown::FilterPushdown;
use crate::join_order::{JoinOrderOptimizer, JoinOrderSettings};
use crate::remove_unused_columns::remove_unused_columns;
use crate::statistics_propagator::StatisticsPropagator;

macro_rules! optimizer_types {
    ($($variant:ident => $name:literal,)*) => {
        /// An optimizer pass (DuckDB's `OptimizerType`).
        #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub enum OptimizerType {
            $($variant,)*
        }

        impl OptimizerType {
            /// Every pass, in DuckDB's declaration order.
            pub const ALL: &'static [Self] = &[$(Self::$variant,)*];

            /// The pass's name in `disabled_optimizers` (DuckDB's `OptimizerTypeToString`).
            pub const fn name(self) -> &'static str {
                match self {
                    $(Self::$variant => $name,)*
                }
            }

            /// The metric of the time spent in the pass (`Optimizer::StartProfiler`).
            const fn metric(self) -> &'static str {
                // Named after the enum value rather than the `disabled_optimizers` name.
                if matches!(self, Self::RowNumberRewriter) {
                    return "optimizer.row_number_rewriter";
                }
                match self {
                    $(Self::$variant => concat!("optimizer.", $name),)*
                }
            }
        }
    };
}

optimizer_types! {
    ExpressionRewriter => "expression_rewriter",
    FilterPullup => "filter_pullup",
    FilterPushdown => "filter_pushdown",
    EmptyResultPullup => "empty_result_pullup",
    CteFilterPusher => "cte_filter_pusher",
    RegexRange => "regex_range",
    InClause => "in_clause",
    JoinOrder => "join_order",
    Deliminator => "deliminator",
    UnnestRewriter => "unnest_rewriter",
    UnusedColumns => "unused_columns",
    StatisticsPropagation => "statistics_propagation",
    CommonSubexpressions => "common_subexpressions",
    CommonAggregate => "common_aggregate",
    ColumnLifetime => "column_lifetime",
    LimitPushdown => "limit_pushdown",
    RowGroupPruner => "row_group_pruner",
    TopN => "top_n",
    TopNWindowElimination => "top_n_window_elimination",
    BuildSideProbeSide => "build_side_probe_side",
    CompressedMaterialization => "compressed_materialization",
    DuplicateGroups => "duplicate_groups",
    ReorderFilter => "reorder_filter",
    SamplingPushdown => "sampling_pushdown",
    JoinFilterPushdown => "join_filter_pushdown",
    Extension => "extension",
    MaterializedCte => "materialized_cte",
    AggregateFunctionRewriter => "aggregate_function_rewriter",
    LateMaterialization => "late_materialization",
    CteInlining => "cte_inlining",
    CommonSubplan => "common_subplan",
    JoinElimination => "join_elimination",
    WindowSelfJoin => "window_self_join",
    ProjectionPullup => "projection_pullup",
    OuterJoinSimplification => "outer_join_simplification",
    RowNumberRewriter => "window_rewriter",
    PartitionedExecution => "partitioned_execution",
    PartialAggregatePushdown => "partial_aggregate_pushdown",
    RemotePushdown => "remote_pushdown",
    GroupingSets => "grouping_sets",
    TypePushdown => "type_pushdown",
    ScalarFnPushdown => "scalar_fn_pushdown",
    DistinctAggregateRewrite => "distinct_aggregate_rewrite",
    AggregateReuse => "aggregate_reuse",
    ProjectionPlacement => "projection_placement",
    RedundantOrderKeys => "redundant_order_keys",
    SelfJoinAggregate => "self_join_aggregate",
}

impl OptimizerType {
    /// The pass called `name` (DuckDB's `OptimizerTypeFromString`).
    pub fn from_name(name: &str) -> Result<Self> {
        if let Some(found) = Self::ALL.iter().find(|ty| ty.name() == name) {
            return Ok(*found);
        }
        let names: Vec<String> = Self::ALL.iter().map(|ty| ty.name().to_owned()).collect();
        Err(Error::parser(format!(
            "Optimizer type \"{name}\" not recognized\n{}",
            candidates_error_message(&names, name, "Candidate optimizers")
        )))
    }

    /// Parses the value of the `disabled_optimizers` setting: a comma-separated list
    /// (DuckDB's `DisabledOptimizersSetting::SetGlobal`).
    pub fn parse_list(list: &str) -> Result<BTreeSet<Self>> {
        let mut result = BTreeSet::new();
        for entry in list.split(',') {
            let name = entry.trim().to_lowercase();
            if name.is_empty() {
                continue;
            }
            result.insert(Self::from_name(&name)?);
        }
        Ok(result)
    }
}

/// The settings that steer the optimizer (one field per DuckDB setting).
#[derive(Clone, Debug)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "mirrors independent boolean settings"
)]
pub struct OptimizerConfig {
    /// `enable_optimizer` (`PRAGMA enable_optimizer` / `disable_optimizer`).
    pub enabled: bool,
    /// `disabled_optimizers`.
    pub disabled: BTreeSet<OptimizerType>,
    /// `debug_force_no_cross_product`.
    pub force_no_cross_product: bool,
    /// `prefer_range_joins`: no projection maps on joins that may become range joins.
    pub prefer_range_joins: bool,
    /// `preserve_insertion_order`.
    pub preserve_insertion_order: bool,
    /// `approximate_join_order_threshold`: from this many relations on, the join order is
    /// searched greedily.
    pub approximate_join_order_threshold: u64,
    /// `late_materialization_max_rows`: the largest LIMIT/SAMPLE late materialization
    /// rewrites.
    pub late_materialization_max_rows: u64,
    /// `debug_verify_column_bindings`: the plan's column bindings are verified after every
    /// pass (`Optimizer::Verify`) and at the end (`Planner::VerifyPlan`).
    pub verify_column_bindings: bool,
    /// `debug_verification_projection`: the column lifetime analysis reads the inputs of
    /// joins, filters and ORDER BYs through shuffling projections.
    pub verification_projection: bool,
    /// `debug_verify_stats`: expressions carry the statistics propagation derived for them,
    /// which the executor checks every result against.
    pub verify_stats: bool,
}

impl Default for OptimizerConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            disabled: BTreeSet::new(),
            force_no_cross_product: false,
            prefer_range_joins: false,
            preserve_insertion_order: true,
            approximate_join_order_threshold: 12,
            late_materialization_max_rows: 50,
            verify_column_bindings: false,
            verification_projection: false,
            verify_stats: false,
        }
    }
}

impl OptimizerConfig {
    /// The configuration in a connection's settings, for optimizing outside the
    /// connection's own query processing (`json_serialize_plan`).
    pub fn from_settings(settings: &dyn roastedduck_function::SettingsSource) -> Self {
        use roastedduck_function::cast::ValueCast as _;
        let defaults = Self::default();
        let setting = |name: &str, ty: &roastedduck_types::LogicalType| {
            settings
                .current_setting(name)
                .ok()
                .filter(|value| !value.is_null())
                .and_then(|value| value.default_cast_as(ty).ok())
        };
        let boolean = |name: &str, default: bool| {
            setting(name, &roastedduck_types::LogicalType::BOOLEAN)
                .and_then(|value| value.as_bool())
                .unwrap_or(default)
        };
        let count = |name: &str, default: u64| {
            setting(name, &roastedduck_types::LogicalType::UBIGINT)
                .and_then(|value| value.as_i128())
                .and_then(|value| u64::try_from(value).ok())
                .unwrap_or(default)
        };
        Self {
            enabled: boolean("enable_optimizer", defaults.enabled),
            disabled: setting("disabled_optimizers", &roastedduck_types::LogicalType::VARCHAR)
                .and_then(|value| value.to_varchar().ok())
                .and_then(|list: String| OptimizerType::parse_list(&list).ok())
                .unwrap_or_default(),
            force_no_cross_product: boolean("debug_force_no_cross_product", defaults.force_no_cross_product),
            prefer_range_joins: boolean("prefer_range_joins", defaults.prefer_range_joins),
            preserve_insertion_order: boolean("preserve_insertion_order", defaults.preserve_insertion_order),
            approximate_join_order_threshold: count(
                "approximate_join_order_threshold",
                defaults.approximate_join_order_threshold,
            ),
            late_materialization_max_rows: count(
                "late_materialization_max_rows",
                defaults.late_materialization_max_rows,
            ),
            verify_column_bindings: boolean("debug_verify_column_bindings", defaults.verify_column_bindings),
            verification_projection: boolean("debug_verification_projection", defaults.verification_projection),
            verify_stats: boolean("debug_verify_stats", defaults.verify_stats),
        }
    }
}

/// Rewrites logical plans into cheaper equivalent ones (DuckDB's `Optimizer`).
#[derive(Debug)]
pub struct Optimizer {
    pub(crate) context: Arc<ClientContext>,
    pub(crate) config: OptimizerConfig,
    /// The next unused table index (DuckDB's `Binder::GenerateTableIndex`).
    next_table_index: Cell<u64>,
    /// The stack the plan's operators need. The caller measured the bound plan; a pass can
    /// make it much deeper (grouping sets become a chain of CTEs).
    stack: usize,
    /// Compiled-in callbacks captured for this optimizer, in registration order.
    rules: OptimizerRules,
}

/// Fixes the columns of every scan: the binder shares them with its table bindings
/// while binding; from here on the optimizer owns them.
/// Whether `op` has an `INSERT`, `UPDATE`, `DELETE` or `MERGE INTO` (DuckDB's `ContainsDML`).
fn contains_dml(op: &LogicalOperator) -> bool {
    matches!(
        op.operator_type(),
        LogicalOperatorType::LogicalInsert
            | LogicalOperatorType::LogicalUpdate
            | LogicalOperatorType::LogicalDelete
            | LogicalOperatorType::LogicalMergeInto
    ) || op.children.iter().any(contains_dml)
}

/// Whether a CTE definition in `op` modifies data (DuckDB's `CTEContainsDML`). A top-level
/// DML statement is not flagged; `COPY ... TO` does not change table statistics.
fn cte_contains_dml(op: &LogicalOperator) -> bool {
    if matches!(
        op.operator_type(),
        LogicalOperatorType::LogicalMaterializedCte | LogicalOperatorType::LogicalRecursiveCte
    ) && op.children.first().is_some_and(contains_dml)
    {
        return true;
    }
    op.children.iter().any(cte_contains_dml)
}

fn finalize_column_ids(op: &mut LogicalOperator) {
    if let LogicalKind::Get(get) = &mut op.kind {
        get.sync_column_ids();
        get.shared_column_ids = None;
    }
    for child in &mut op.children {
        finalize_column_ids(child);
    }
}

/// The largest table index a plan uses.
fn max_table_index(op: &LogicalOperator) -> u64 {
    let own = op
        .column_bindings()
        .iter()
        .map(|binding| binding.table_index)
        .filter(|&index| index != u64::MAX)
        .max()
        .unwrap_or(0);
    let kind_index = match &op.kind {
        LogicalKind::Aggregate(aggregate) => aggregate.group_index.max(aggregate.aggregate_index).max(
            if aggregate.groupings_index == u64::MAX {
                0
            } else {
                aggregate.groupings_index
            },
        ),
        LogicalKind::ComparisonJoin(join) => join.mark_index,
        _ => 0,
    };
    op.children
        .iter()
        .map(max_table_index)
        .fold(own.max(kind_index), u64::max)
}

/// Pruning renumbers column bindings. A stale positional map can refer
/// to a different column under its new number. Column lifetime analysis
/// builds fresh maps after this pass.
fn clear_projection_maps(op: &mut LogicalOperator) {
    for i in 0..op.children.len() {
        if let Some(map) = roastedduck_planner::binding_rewrite::projection_map_mut(op, i) {
            map.clear();
        }
        roastedduck_common::stack::grow(|| clear_projection_maps(&mut op.children[i]));
    }
}

impl Optimizer {
    /// An optimizer for plans bound in `context`.
    pub fn new(context: Arc<ClientContext>, config: OptimizerConfig) -> Self {
        let rules = OptimizerRuleRegistry::for_context(&context);
        Self {
            context,
            config,
            next_table_index: Cell::new(0),
            stack: 0,
            rules,
        }
    }

    /// Uses the embedding database's snapshot of compiled-in optimizer rules.
    /// This is an internal integration hook, not a public plugin interface.
    #[doc(hidden)]
    #[must_use]
    pub fn with_rules(mut self, rules: OptimizerRules) -> Self {
        self.rules = rules;
        self
    }

    /// Continues the table indexes after the `count` the binder generated (DuckDB's
    /// optimizer generates them with the plan's binder); by default they follow the
    /// largest one the plan uses.
    pub fn reserve_table_indexes(&self, count: u64) {
        self.next_table_index.set(self.next_table_index.get().max(count));
    }

    /// Analyze a temporary plan with its own allocation of table indexes.
    pub(crate) fn for_column_analysis(&self) -> Self {
        let scratch = Self::new(Arc::clone(&self.context), self.config.clone());
        scratch.reserve_table_indexes(self.next_table_index.get());
        scratch
    }

    /// A fresh table index (DuckDB's `Binder::GenerateTableIndex`).
    pub fn generate_table_index(&self) -> u64 {
        let index = self.next_table_index.get();
        self.next_table_index.set(index + 1);
        index
    }

    /// The client context the plan was bound in.
    pub fn context(&self) -> &Arc<ClientContext> {
        &self.context
    }

    /// Whether a pass is disabled (DuckDB's `Optimizer::OptimizerDisabled`).
    pub fn optimizer_disabled(&self, ty: OptimizerType) -> bool {
        self.config.disabled.contains(&ty)
    }

    /// Optimizes `plan` (DuckDB's `ClientContext` check of `enable_optimizer` and
    /// `RequireOptimizer`, then `Optimizer::Optimize`).
    pub fn optimize(&mut self, plan: LogicalOperator) -> Result<LogicalOperator> {
        if matches!(plan.kind, LogicalKind::Prepare { .. }) {
            let mut plan = plan;
            crate::cte_filter_pusher::clear_dependencies(&mut plan);
            return Ok(plan);
        }
        let next = self.next_table_index.get().max(max_table_index(&plan) + 1);
        self.next_table_index.set(next);
        let mut plan = plan;
        finalize_column_ids(&mut plan);
        if !self.config.enabled {
            crate::cte_filter_pusher::clear_dependencies(&mut plan);
            aggregate_rewrite::rewrite(self, &mut plan, Phase::FrequencyGroups)?;
            aggregate_rewrite::rewrite(self, &mut plan, Phase::Frequency)?;
            return Ok(plan);
        }
        // Before anything is pushed into a secure view (2.0.1's optimizer runs this first).
        roastedduck_planner::operator::LogicalSecureView::analyze_statistics(&mut plan);
        let plan = self.run_extension_rules(plan, true)?;
        let plan = self.run_built_in_optimizers(plan)?;
        let mut plan = self.run_extension_rules(plan, false)?;
        // `Planner::VerifyPlan` of the optimized plan.
        stack::grow_to(self.stack, || {
            roastedduck_planner::logical_plan_verifier::verify(&mut plan, self.config.verify_column_bindings)?;
            roastedduck_planner::plan_serialization::verify_serialization(self.context(), &mut plan, None)?;
            Ok(plan)
        })
    }

    /// DuckDB runs all pre callbacks, all built-ins, then all post callbacks.
    fn run_extension_rules(&mut self, mut plan: LogicalOperator, before: bool) -> Result<LogicalOperator> {
        // Clone only the snapshot handle. No registry lock is held while a rule
        // runs, including a rule that causes another extension to be loaded.
        let rules = Arc::clone(&self.rules);
        for rule in rules.iter() {
            plan = self.run(OptimizerType::Extension, plan, |optimizer, plan| {
                if before {
                    rule.pre_optimize(optimizer, plan)
                } else {
                    rule.post_optimize(optimizer, plan)
                }
            })?;
        }
        Ok(plan)
    }

    /// Runs `pass` on the plan unless it is disabled (DuckDB's `RunOptimizer`).
    fn run(
        &mut self,
        ty: OptimizerType,
        plan: LogicalOperator,
        pass: impl FnOnce(&mut Self, LogicalOperator) -> Result<LogicalOperator>,
    ) -> Result<LogicalOperator> {
        if self.optimizer_disabled(ty) {
            return Ok(plan);
        }
        let mut timer = profiling::start_timer(ty.metric());
        let mut result = stack::grow_to(self.stack, || pass(self, plan));
        timer.end();
        if let Ok(plan) = &result {
            self.stack = self.stack.max(PlanDepth::of_operators(plan).stack_size());
        }
        // `Optimizer::Verify` after every pass.
        if self.config.verify_column_bindings
            && let Ok(plan) = &mut result
        {
            stack::grow_to(self.stack, || {
                roastedduck_planner::logical_plan_verifier::verify(plan, true)
            })?;
        }
        if roastedduck_planner::operator::debug_plan_enabled()
            && let Ok(plan) = &result
        {
            eprintln!("--- after {ty:?}\n{}", roastedduck_planner::operator::debug_plan(plan));
        }
        result
    }

    /// DuckDB's `Optimizer::RunBuiltInOptimizers`.
    fn run_built_in_optimizers(&mut self, plan: LogicalOperator) -> Result<LogicalOperator> {
        if plan.children.is_empty()
            && matches!(
                plan.operator_type(),
                LogicalOperatorType::LogicalTransaction
                    | LogicalOperatorType::LogicalPragma
                    | LogicalOperatorType::LogicalSet
                    | LogicalOperatorType::LogicalAttach
                    | LogicalOperatorType::LogicalUpdateExtensions
                    | LogicalOperatorType::LogicalCreateSecret
                    | LogicalOperatorType::LogicalExtensionOperator
            )
        {
            return Ok(plan);
        }
        // Simplify expressions, then discharge proven non-null checks before CTE inlining.
        let plan = self.run(OptimizerType::ExpressionRewriter, plan, |optimizer, mut plan| {
            ExpressionRewriter::new(optimizer).visit_operator(&mut plan)?;
            crate::constant_or_null_simplification::optimize(optimizer.context(), plan)
        })?;
        // Try to inline CTEs instead of materializing them.
        let plan = self.run(OptimizerType::CteInlining, plan, |optimizer, plan| {
            Ok(crate::cte_inlining::inline_ctes(optimizer, plan))
        })?;
        // Check self-join predicates before filter pushdown moves them into scans.
        let plan = self.run(OptimizerType::SelfJoinAggregate, plan, |optimizer, mut plan| {
            aggregate_rewrite::self_join::optimize(optimizer, &mut plan)?;
            Ok(plan)
        })?;
        // Rewrite AVG, shifted SUM and ordered LIST in independent passes.
        let plan = self.run(OptimizerType::AggregateFunctionRewriter, plan, |optimizer, mut plan| {
            crate::sum_rewriter::rewrite_functions(optimizer, &mut plan)?;
            Ok(plan)
        })?;
        let plan = self.run(OptimizerType::FilterPullup, plan, |_, plan| {
            FilterPullup::default().rewrite(plan)
        })?;
        let push_filters = |optimizer: &mut Self, mut plan: LogicalOperator| {
            FilterPushdown::check_mark_to_semi(&mut plan, &BTreeSet::new());
            FilterPushdown::new(optimizer, true).rewrite(plan)
        };
        let mut plan = self.run(OptimizerType::FilterPushdown, plan, push_filters)?;
        if crate::statistics_propagator::needs_filter_statistics(&plan) && !cte_contains_dml(&plan) {
            let mut changed = false;
            plan = self.run(
                OptimizerType::StatisticsPropagation,
                plan,
                |optimizer, mut plan| {
                    changed = StatisticsPropagator::new(optimizer, &mut plan)?.simplify_filters(&mut plan)?;
                    Ok(plan)
                },
            )?;
            if changed {
                plan = self.run(OptimizerType::FilterPushdown, plan, push_filters)?;
            }
        }
        // Filters on every reference of a materialized CTE also filter its definition.
        let mut plan = self.run(OptimizerType::CteFilterPusher, plan, |optimizer, plan| {
            crate::cte_filter_pusher::push_cte_filters(optimizer, plan)
        })?;
        crate::cte_filter_pusher::clear_dependencies(&mut plan);
        let plan = self.run(OptimizerType::RegexRange, plan, |_, mut plan| {
            crate::regex_range_filter::add_range_filters(&mut plan);
            Ok(plan)
        })?;
        // IN lists as comparisons or MARK joins.
        let plan = self.run(OptimizerType::InClause, plan, |optimizer, mut plan| {
            crate::in_clause_rewriter::rewrite_in_clauses(optimizer, &mut plan)?;
            Ok(plan)
        })?;
        // Redundant joins with duplicate-eliminated scans.
        let plan = self.run(OptimizerType::Deliminator, plan, |optimizer, mut plan| {
            crate::deliminator::deliminate_with_context(&mut plan, Some(optimizer.context()));
            Ok(plan)
        })?;
        let plan = self.run(OptimizerType::GroupingSets, plan, |optimizer, mut plan| {
            aggregate_rewrite::rewrite(optimizer, &mut plan, Phase::GroupingSets)?;
            Ok(plan)
        })?;
        // Frequency aggregates require their own execution stages even
        // when the optional DISTINCT or grouping-set strategies are disabled.
        let mut plan = plan;
        if self.optimizer_disabled(OptimizerType::GroupingSets) {
            aggregate_rewrite::rewrite(self, &mut plan, Phase::FrequencyGroups)?;
        }
        aggregate_rewrite::rewrite(self, &mut plan, Phase::Frequency)?;
        if !self.optimizer_disabled(OptimizerType::DistinctAggregateRewrite) {
            aggregate_rewrite::rewrite(self, &mut plan, Phase::Distinct)?;
        }
        let plan = self.run(OptimizerType::CteInlining, plan, |optimizer, plan| {
            Ok(crate::cte_inlining::inline_ctes(optimizer, plan))
        })?;
        let plan = self.run(OptimizerType::EmptyResultPullup, plan, |_, plan| {
            crate::empty_result_pullup::pull_up_empty_results(plan)
        })?;
        // Whole-partition window aggregates become a join with a grouped aggregate.
        let plan = self.run(OptimizerType::WindowSelfJoin, plan, |optimizer, mut plan| {
            crate::window_self_join::optimize_window_self_joins(optimizer, &mut plan)?;
            Ok(plan)
        })?;
        // Remove redundant projection boundaries before enumerating joins.
        let plan = self.run(OptimizerType::ProjectionPullup, plan, |optimizer, mut plan| {
            crate::projection_pullup::optimize(optimizer, &mut plan)?;
            Ok(plan)
        })?;
        let plan = self.run(OptimizerType::OuterJoinSimplification, plan, |_, mut plan| {
            crate::outer_join_simplification::simplify(&mut plan);
            Ok(plan)
        })?;
        // Join ordering also turns cross products with filters into joins and sets the
        // estimated cardinalities.
        let plan = self.run(OptimizerType::JoinOrder, plan, |optimizer, plan| {
            let settings = JoinOrderSettings {
                approximate_threshold: optimizer.config.approximate_join_order_threshold,
                force_no_cross_product: optimizer.config.force_no_cross_product,
            };
            JoinOrderOptimizer::new(optimizer.context(), settings).optimize(plan)
        })?;
        let plan = self.run(OptimizerType::AggregateReuse, plan, |optimizer, mut plan| {
            aggregate_rewrite::reuse::optimize(optimizer, &mut plan)?;
            Ok(plan)
        })?;
        let plan = self.run(
            OptimizerType::PartialAggregatePushdown,
            plan,
            |optimizer, mut plan| {
                aggregate_rewrite::partial::optimize(optimizer, &mut plan)?;
                Ok(plan)
            },
        )?;
        let plan = self.run(OptimizerType::JoinElimination, plan, |_, mut plan| {
            crate::join_elimination::eliminate_joins(&mut plan);
            Ok(plan)
        })?;
        let plan = self.run(OptimizerType::RedundantOrderKeys, plan, |_, mut plan| {
            crate::redundant_order_keys::remove_redundant_keys(&mut plan);
            Ok(plan)
        })?;
        // A lateral UNNEST runs on the outer rows instead of through a delim join.
        let plan = self.run(OptimizerType::UnnestRewriter, plan, |optimizer, mut plan| {
            crate::unnest_rewriter::rewrite_unnests(&optimizer.context, &mut plan)?;
            Ok(plan)
        })?;
        let plan = self.run(OptimizerType::UnusedColumns, plan, |optimizer, mut plan| {
            remove_unused_columns(optimizer, &mut plan)?;
            Ok(plan)
        })?;
        let plan = self.run(OptimizerType::DuplicateGroups, plan, |optimizer, mut plan| {
            crate::remove_duplicate_groups::remove_duplicate_groups(optimizer, &mut plan);
            Ok(plan)
        })?;
        // Repeated subexpressions are computed once.
        let plan = self.run(
            OptimizerType::CommonSubexpressions,
            plan,
            |optimizer, mut plan| {
                crate::cse_optimizer::extract_common_subexpressions(optimizer, &mut plan);
                Ok(plan)
            },
        )?;
        // Projection maps drop columns as soon as they are no longer needed.
        let plan = self.run(OptimizerType::ColumnLifetime, plan, |optimizer, mut plan| {
            analyze_column_lifetime(&mut plan, optimizer)?;
            Ok(plan)
        })?;
        // With the column lifetimes known, the cheaper side of each join is built.
        let plan = self.run(OptimizerType::BuildSideProbeSide, plan, |optimizer, mut plan| {
            optimize_build_probe_side(&mut plan, optimizer.config.prefer_range_joins)?;
            Ok(plan)
        })?;
        // Identical subplans are computed once, as a CTE; not with a data-modifying CTE,
        // whose writes the rest of the statement sees.
        let plan = if cte_contains_dml(&plan) {
            plan
        } else {
            self.run(OptimizerType::CommonSubplan, plan, |optimizer, mut plan| {
                crate::common_subplan::optimize_common_subplans(optimizer, &mut plan)?;
                Ok(plan)
            })?
        };
        // LIMIT below projections.
        let plan = self.run(OptimizerType::LimitPushdown, plan, |_, plan| {
            Ok(crate::limit_pushdown::optimize(plan))
        })?;
        // ORDER BY ... LIMIT over a table scan reads the row groups in the order's
        // direction, leaving out those that cannot reach the result.
        let plan = self.run(OptimizerType::RowGroupPruner, plan, |optimizer, plan| {
            crate::row_group_pruner::optimize(optimizer, plan)
        })?;
        // Unfiltered table scans implement SYSTEM sampling directly.
        let plan = self.run(OptimizerType::SamplingPushdown, plan, |optimizer, mut plan| {
            crate::sampling_pushdown::push_down_sampling(optimizer, &mut plan)?;
            Ok(plan)
        })?;
        // ORDER BY + LIMIT becomes a Top-N.
        let plan = self.run(OptimizerType::TopN, plan, |optimizer, plan| {
            Ok(crate::topn::optimize(plan, &optimizer.context().casts))
        })?;
        // Top-N / LIMIT / SAMPLE pick their rows on few columns, then fetch the rest by
        // row id.
        let plan = self.run(OptimizerType::LateMaterialization, plan, |optimizer, mut plan| {
            crate::late_materialization::late_materialize(optimizer, &mut plan)?;
            Ok(plan)
        })?;
        // The tables' statistics do not describe what a data-modifying CTE leaves for the
        // rest of the statement to read.
        let mut prune_again = false;
        let mut statistics = None;
        let plan = if cte_contains_dml(&plan) {
            plan
        } else {
            self.run(
                OptimizerType::StatisticsPropagation,
                plan,
                |optimizer, mut plan| {
                    let mut propagator = StatisticsPropagator::new(optimizer, &mut plan)?;
                    propagator.propagate_statistics(&mut plan)?;
                    prune_again = propagator.removed_expressions;
                    statistics = Some(propagator.into_statistics_map());
                    Ok(plan)
                },
            )?
        };
        // Expressions move above joins that remove rows, or below joins that add some.
        let plan = if let Some(mut statistics) = statistics {
            self.run(OptimizerType::ProjectionPlacement, plan, |optimizer, mut plan| {
                crate::projection_placement::place_projections(optimizer, &mut statistics, &mut plan)?;
                Ok(plan)
            })?
        } else {
            plan
        };
        // `row_number()` windows filtered to the first rows become grouped aggregates.
        let plan = self.run(
            OptimizerType::TopNWindowElimination,
            plan,
            |optimizer, mut plan| {
                prune_again |= crate::topn_window_elimination::eliminate_topn_windows(optimizer, &mut plan)?;
                Ok(plan)
            },
        )?;
        let plan = self.run(OptimizerType::CommonAggregate, plan, |_, mut plan| {
            crate::common_aggregate::extract_common_aggregates(&mut plan);
            Ok(plan)
        })?;
        // Count normalization and redundant predicates can leave unused
        // scan columns. Late Top-N may also move payload to a second scan.
        let plan = if prune_again {
            self.run(OptimizerType::UnusedColumns, plan, |optimizer, mut plan| {
                clear_projection_maps(&mut plan);
                remove_unused_columns(optimizer, &mut plan)?;
                Ok(plan)
            })?
        } else {
            plan
        };
        let plan = self.run(OptimizerType::ColumnLifetime, plan, |optimizer, mut plan| {
            analyze_column_lifetime(&mut plan, optimizer)?;
            Ok(plan)
        })?;
        // Cheap predicates first.
        let plan = self.run(OptimizerType::ReorderFilter, plan, |_, mut plan| {
            crate::expression_heuristics::reorder_filters(&mut plan);
            Ok(plan)
        })?;
        // Large aggregates, sorts and windows work through ranges of a column in turn.
        let plan = self.run(OptimizerType::PartitionedExecution, plan, |optimizer, mut plan| {
            crate::partitioned_execution::optimize(optimizer, &mut plan)?;
            Ok(plan)
        })?;
        // Hash joins filter their probe side scans by the range of their build keys.
        let plan = self.run(OptimizerType::JoinFilterPushdown, plan, |optimizer, mut plan| {
            crate::join_filter_pushdown::push_join_filters(&mut plan, optimizer.context())?;
            Ok(plan)
        })?;
        let plan = self.run(OptimizerType::RowNumberRewriter, plan, |_, mut plan| {
            crate::row_number_rewriter::rewrite(&mut plan);
            Ok(plan)
        })?;
        let plan = self.run(OptimizerType::TypePushdown, plan, |_, mut plan| {
            crate::scalar_fn_pushdown::optimize(&mut plan, crate::scalar_fn_pushdown::Mode::Cast)?;
            Ok(plan)
        })?;
        self.run(OptimizerType::ScalarFnPushdown, plan, |_, mut plan| {
            crate::scalar_fn_pushdown::optimize(&mut plan, crate::scalar_fn_pushdown::Mode::Scalar)?;
            Ok(plan)
        })
    }

    /// Binds a call to a built-in scalar function; failures are internal errors (DuckDB's
    /// `Optimizer::BindScalarFunction`).
    pub fn bind_scalar_function(&self, name: &str, children: Vec<Expression>) -> Result<Expression> {
        bind_scalar_function(&self.context, name, children, false).map_err(|error| {
            Error::internal(format!(
                "Optimizer exception - failed to bind function {name}: {}",
                error.raw_message()
            ))
        })
    }

    /// Binds a call to a built-in aggregate function, without DISTINCT, filter or ordering.
    pub fn bind_aggregate_function(&self, name: &str, children: Vec<Expression>) -> Result<Expression> {
        bind_aggregate_function(&self.context, name, children)
    }
}

/// Binds a call to a built-in scalar function by name, raising the binder's error if no
/// overload fits (DuckDB's `FunctionBinder::BindScalarFunction` followed by
/// `error.Throw()`).
pub(crate) fn bind_scalar_function(
    context: &ClientContext,
    name: &str,
    children: Vec<Expression>,
    is_operator: bool,
) -> Result<Expression> {
    let entry = context
        .get_entry(
            "system",
            &roastedduck_ast::SchemaKey::main(),
            roastedduck_catalog::CatalogType::ScalarFunction,
            name,
            true,
        )?
        .ok_or_else(|| Error::internal(format!("scalar function {name} not found")))?;
    let EntryKind::ScalarFunction(functions) = &entry.entry.kind else {
        return Err(Error::internal(format!("{name} is not a scalar function")));
    };
    FunctionBinder::new(context)
        .bind_scalar_function(functions, children, is_operator)?
        .map_err(|error| error.error)
}

/// Binds a call to a built-in aggregate function by name, without DISTINCT, filter or
/// ordering (DuckDB's `FunctionBinder::BindAggregateFunction` on e.g. `CountStarFun`).
pub(crate) fn bind_aggregate_function(
    context: &ClientContext,
    name: &str,
    children: Vec<Expression>,
) -> Result<Expression> {
    let entry = context
        .get_entry(
            "system",
            &roastedduck_ast::SchemaKey::main(),
            roastedduck_catalog::CatalogType::AggregateFunction,
            name,
            true,
        )?
        .ok_or_else(|| Error::internal(format!("aggregate function {name} not found")))?;
    let EntryKind::AggregateFunction(functions) = &entry.entry.kind else {
        return Err(Error::internal(format!("{name} is not an aggregate function")));
    };
    let binder = FunctionBinder::new(context);
    let types = FunctionBinder::argument_types(&children);
    let function = binder.bind_aggregate_overload(functions, &types)??;
    binder.bind_aggregate_function(
        function,
        children,
        None,
        roastedduck_planner::expression::AggregateType::NonDistinct,
        None,
    )
}
