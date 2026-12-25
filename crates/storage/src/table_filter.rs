//! Filters pushed down into table scans (DuckDB's `planner/table_filter.hpp` and
//! `planner/filter/*`).
//!
//! A scan checks each filter against segment and row-group statistics (zone maps) to skip
//! data, then applies it row by row to the scanned vectors before the other columns are
//! fetched. Filters on arbitrary expressions are evaluated through the
//! [`ExpressionFilter`] hook, which the execution layer implements.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex, PoisonError};

use roastedduck_common::{ByteString, Error, Result};
use roastedduck_serde::{SerializeObject, Serializer};
use roastedduck_types::compare::{CompareOp, SqlOrd};

use roastedduck_types::{LogicalType, LogicalTypeId, NativeType, PhysicalType, Sel, StringT, ValidityMask, Value, Vector};

use crate::TableFilterType;
use crate::generated::{nodes, table_filter as properties};
use crate::statistics::{BaseStatistics, FilterPropagateResult, NumericValue, StatsData};

/// A filter over arbitrary expressions, evaluated by the execution layer
/// (DuckDB's `ExpressionFilter`).
pub trait ExpressionFilter: Send + Sync + fmt::Debug {
    /// Keeps the rows of `sel` (positions into `vector`) for which the expression is true.
    fn select(&self, vector: &Vector, count: usize, sel: &mut Vec<u32>) -> Result<()>;

    /// What statistics say about the expression; by default nothing.
    fn check_statistics(&self, stats: &BaseStatistics) -> FilterPropagateResult {
        let _ = stats;
        FilterPropagateResult::NoPruningPossible
    }

    /// The bound predicate when available. Storage does not depend on the
    /// planner, so readers that understand its expression type downcast it.
    fn bound_predicate(&self) -> Option<&dyn std::any::Any> {
        None
    }

    /// A root comparison equivalent on the non-NULL keys indexed by an ART.
    /// A not-equal bound can narrow an IN list but cannot drive a scan alone.
    fn index_comparison(&self) -> Option<(CompareOp, Value)> {
        None
    }

    /// Whether this is a join's bloom filter (`TableFilterType::BLOOM_FILTER`), which an
    /// index scan ignores.
    fn is_bloom_filter(&self) -> bool {
        false
    }

    /// Whether evaluating the expression can raise an error (`Expression::CanThrow`): the
    /// scan then keeps the filter order the optimizer chose.
    fn can_throw(&self) -> bool {
        false
    }

    /// Whether the expression holds `__internal_barrier` (`ExpressionBarrier::Contains`):
    /// the scan evaluates it after every other filter.
    fn contains_barrier(&self) -> bool {
        false
    }

    /// Whether the expression tests the column for NULL (`IS [NOT] NULL`), see
    /// [`TableFilter::checks_null`].
    fn checks_null(&self) -> bool {
        false
    }

    /// A direct test of the scanned value's validity can use the
    /// separate validity segment instead of the payload segment.
    fn direct_null_check(&self) -> bool {
        false
    }

    /// The filter as SQL text over `column_name`.
    fn to_sql(&self, column_name: &[u8]) -> ByteString;

    /// Writes the filter's `TableFilter` properties, its type included, for a serialized
    /// plan (DuckDB's `ExpressionFilter::Serialize`). Filters the execution layer creates
    /// never reach a serialized plan.
    fn serialize(&self, serializer: &mut dyn Serializer) -> Result<()> {
        let _ = serializer;
        Err(Error::new_bytes(
            roastedduck_common::ErrorKind::Serialization,
            roastedduck_common::byte_format!("Cannot serialize the table filter {}", self.to_sql(b"column"))
                .into_bytes(),
        ))
    }

    /// The filter as `Any`, so that layers above storage can recognize their own
    /// filter types.
    fn as_any(&self) -> &dyn std::any::Any;
}

/// A comparison whose constant is set at run time, e.g. by a join (DuckDB's
/// `DynamicFilterData`). Until it is set the filter passes everything.
#[derive(Debug, Default)]
pub struct DynamicFilterData {
    filter: Mutex<Option<(CompareOp, Value)>>,
    /// The filter this one follows, on the column before an integer cast to that filter's
    /// type, with the column's type.
    source: Option<(Arc<DynamicFilterData>, LogicalType)>,
}

impl DynamicFilterData {
    /// Sets (or replaces) the comparison; a NULL constant leaves it as it is
    /// (`DynamicFilterData::SetValue`).
    pub fn set(&self, op: CompareOp, constant: Value) {
        if constant.is_null() {
            return;
        }
        *self.filter.lock().unwrap_or_else(PoisonError::into_inner) = Some((op, constant));
    }

    /// The filter `source` on `CAST(column AS <source's type>)` as one on the column itself,
    /// of type `ty`. Both are integers of at most 64 bits and the cast must keep every value.
    pub fn before_cast(source: Arc<Self>, ty: LogicalType) -> Self {
        Self {
            filter: Mutex::default(),
            source: Some((source, ty)),
        }
    }

    /// The current comparison, if any.
    pub fn get(&self) -> Option<(CompareOp, Value)> {
        if let Some((source, ty)) = &self.source {
            let (op, constant) = source.get()?;
            return comparison_before_cast(op, constant.as_i128()?, ty);
        }
        self.filter.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// Clears the comparison (DuckDB's `DynamicFilterData::Reset`).
    pub fn reset(&self) {
        *self.filter.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }
}

/// `x <op> constant` for the values `x` of the integer type `ty`; `None` if all of them pass
/// or `ty` is no integer of at most 64 bits.
fn comparison_before_cast(op: CompareOp, constant: i128, ty: &LogicalType) -> Option<(CompareOp, Value)> {
    let (min, max): (i128, i128) = match ty.id() {
        LogicalTypeId::TinyInt => (i8::MIN.into(), i8::MAX.into()),
        LogicalTypeId::SmallInt => (i16::MIN.into(), i16::MAX.into()),
        LogicalTypeId::Integer => (i32::MIN.into(), i32::MAX.into()),
        LogicalTypeId::BigInt => (i64::MIN.into(), i64::MAX.into()),
        LogicalTypeId::UTinyInt => (0, u8::MAX.into()),
        LogicalTypeId::USmallInt => (0, u16::MAX.into()),
        LogicalTypeId::UInteger => (0, u32::MAX.into()),
        LogicalTypeId::UBigInt => (0, u64::MAX.into()),
        _ => return None,
    };
    let (op, constant) = match op {
        CompareOp::LessThan | CompareOp::LessThanOrEqual if constant > max => return None,
        CompareOp::GreaterThan | CompareOp::GreaterThanOrEqual if constant < min => return None,
        // Nothing passes.
        CompareOp::LessThan | CompareOp::LessThanOrEqual if constant < min => (CompareOp::LessThan, min),
        CompareOp::GreaterThan | CompareOp::GreaterThanOrEqual if constant > max => (CompareOp::GreaterThan, max),
        CompareOp::Equal | CompareOp::NotEqual => return None,
        _ => (op, constant),
    };
    let value = if ty.id() == LogicalTypeId::UBigInt {
        Value::ubigint(u64::try_from(constant).ok()?)
    } else {
        Value::from_i64_as(ty, i64::try_from(constant).ok()?)
    };
    Some((op, value))
}

/// The selectivity a [`SelectivityOptionalFilter`] measured in one scan (DuckDB's
/// `SelectivityOptionalFilterState::SelectivityStats`). Each scan has its own: cloning
/// the filter for a scan starts fresh statistics.
#[derive(Debug, Default)]
pub struct SelectivityStats {
    tuples_accepted: AtomicU64,
    tuples_processed: AtomicU64,
    vectors_processed: AtomicU64,
    paused: AtomicBool,
    /// How many pause periods of `VECTOR_PAUSE` vectors the filter sits out
    /// (`pause_multiplier`).
    pause_multiplier: AtomicU64,
}

impl SelectivityStats {
    /// A paused filter is re-checked after this many vectors (`VECTOR_PAUSE`).
    const VECTOR_PAUSE: u64 = 10;

    /// DuckDB 2.0.1's `SelectivityStats::Update`: after `check_n` vectors a filter that
    /// keeps at least `threshold` of the rows pauses, for longer each time it pauses
    /// again; every `VECTOR_PAUSE` vectors (times the pause multiplier) the counts reset
    /// and the filter is active again. A paused filter counts its vectors with nothing
    /// accepted or processed.
    #[allow(clippy::cast_precision_loss, reason = "a selectivity ratio")]
    pub fn update(&self, accepted: u64, processed: u64, check_n: u64, threshold: f32) {
        let vectors = self.vectors_processed.fetch_add(1, AtomicOrdering::Relaxed) + 1;
        let accepted = self.tuples_accepted.fetch_add(accepted, AtomicOrdering::Relaxed) + accepted;
        let processed = self.tuples_processed.fetch_add(processed, AtomicOrdering::Relaxed) + processed;
        let multiplier = self.pause_multiplier.load(AtomicOrdering::Relaxed);
        if vectors == multiplier.max(1) * Self::VECTOR_PAUSE {
            self.vectors_processed.store(0, AtomicOrdering::Relaxed);
            self.tuples_accepted.store(0, AtomicOrdering::Relaxed);
            self.tuples_processed.store(0, AtomicOrdering::Relaxed);
            self.paused.store(false, AtomicOrdering::Relaxed);
        } else if !self.paused.load(AtomicOrdering::Relaxed) && vectors >= check_n {
            // `GetSelectivity` is 0 before any row was processed.
            let selectivity = if processed == 0 {
                0.0
            } else {
                accepted as f64 / processed as f64
            };
            if selectivity >= f64::from(threshold) {
                self.paused.store(true, AtomicOrdering::Relaxed);
                self.pause_multiplier.store(multiplier + 1, AtomicOrdering::Relaxed);
            } else {
                self.pause_multiplier.store(0, AtomicOrdering::Relaxed);
            }
        }
    }

    /// Whether the filter is evaluated (`IsActive`).
    pub fn is_active(&self) -> bool {
        !self.paused.load(AtomicOrdering::Relaxed)
    }
}

impl Clone for SelectivityStats {
    fn clone(&self) -> Self {
        Self::default()
    }
}

/// A filter evaluated on rows only while it removes enough of them (DuckDB's
/// `SelectivityOptionalFilter`): after `check_n` vectors with a selectivity of at least
/// `threshold` (the fraction of rows kept), the scan stops evaluating it.
#[derive(Clone, Debug)]
pub struct SelectivityOptionalFilter {
    pub child: TableFilter,
    pub threshold: f32,
    pub check_n: u64,
    stats: SelectivityStats,
}

impl SelectivityOptionalFilter {
    /// DuckDB 2.0.1's `MIN_MAX_THRESHOLD` and `MIN_MAX_CHECK_N` for join min/max filters
    /// (`GetThresholdAndVectorsToCheck`).
    pub const MIN_MAX_THRESHOLD: f32 = 0.9;
    pub const MIN_MAX_CHECK_N: u64 = 6;
    /// DuckDB 2.0.1's `BF_THRESHOLD` and `BF_CHECK_N` for join bloom filters.
    pub const BF_THRESHOLD: f32 = 0.5;
    pub const BF_CHECK_N: u64 = 6;
    /// DuckDB 2.0.1's `PRF_THRESHOLD` and `PRF_CHECK_N` for join prefix-range filters.
    pub const PRF_THRESHOLD: f32 = 0.5;
    pub const PRF_CHECK_N: u64 = 6;

    pub fn new(child: TableFilter, threshold: f32, check_n: u64) -> Self {
        Self {
            child,
            threshold,
            check_n,
            stats: SelectivityStats::default(),
        }
    }

    /// DuckDB 2.0.1's `SelectivityOptionalFilterSelect` with `SelectivityStats::Update`.
    fn select(&self, vector: &Vector, count: usize, sel: &mut Vec<u32>) -> Result<()> {
        let stats = &self.stats;
        if !stats.is_active() {
            stats.update(0, 0, self.check_n, self.threshold);
            return Ok(());
        }
        let before = sel.len() as u64;
        self.child.select(vector, count, sel)?;
        stats.update(sel.len() as u64, before, self.check_n, self.threshold);
        Ok(())
    }
}

/// The filters operators set on a scan during execution, by operator (DuckDB's
/// `DynamicTableFilterSet`); keyed by position in the scanned columns.
#[derive(Debug, Default)]
pub struct DynamicTableFilterSet {
    filters: Mutex<Vec<(usize, TableFilterSet)>>,
    disjunctions: Mutex<Vec<FilterDisjunction>>,
}

/// One alternative per reference to the same materialized CTE. A filter
/// for only some readers would discard input required by another reader.
#[derive(Debug)]
struct FilterDisjunction {
    column: usize,
    alternatives: Vec<Arc<DynamicTableFilterSet>>,
}

impl DynamicTableFilterSet {
    /// Register the independent publishers of one shared scan column.
    pub fn add_disjunction(&self, column: usize, count: usize) -> Vec<Arc<Self>> {
        let alternatives: Vec<_> = (0..count).map(|_| Arc::new(Self::default())).collect();
        self.disjunctions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(FilterDisjunction {
                column,
                alternatives: alternatives.clone(),
            });
        alternatives
    }

    /// The filter targets that can publish alternatives for this scan.
    pub fn disjunction_filters(&self) -> Vec<Arc<Self>> {
        self.disjunctions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .flat_map(|group| group.alternatives.iter().cloned())
            .collect()
    }

    fn column_filter(&self, column: usize) -> Option<TableFilter> {
        let filters = self.filters.lock().unwrap_or_else(PoisonError::into_inner);
        let mut parts = filters
            .iter()
            .filter_map(|(_, set)| set.filters.get(&column).cloned());
        let first = parts.next()?;
        if let Some(second) = parts.next() {
            Some(TableFilter::And(
                [first, second].into_iter().chain(parts).collect(),
            ))
        } else {
            Some(first)
        }
    }

    /// Drops the filters operator `op` set (`ClearFilters`).
    pub fn clear_filters(&self, op: usize) {
        self.filters
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|(key, _)| *key != op);
    }

    /// Adds a filter of operator `op` on scan column `column` (`PushFilter`).
    pub fn push_filter(&self, op: usize, column: usize, filter: TableFilter) {
        let mut filters = self.filters.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((_, set)) = filters.iter_mut().find(|(key, _)| *key == op) {
            set.push_filter(column, filter);
            return;
        }
        let mut set = TableFilterSet::default();
        set.push_filter(column, filter);
        filters.push((op, set));
    }

    /// Whether any operator set a filter (`HasFilters`).
    pub fn has_filters(&self) -> bool {
        !self
            .filters
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_empty()
            || self
                .disjunctions
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .iter()
                .any(|group| {
                    group
                        .alternatives
                        .iter()
                        .all(|alternative| alternative.has_filters())
                })
    }

    /// `existing` with every operator's filters AND-ed in, or `None` without any filter
    /// (`GetFinalTableFilters`).
    pub fn final_table_filters(&self, existing: Option<&TableFilterSet>) -> Option<TableFilterSet> {
        let mut result = existing.cloned().unwrap_or_default();
        for (_, set) in self.filters.lock().unwrap_or_else(PoisonError::into_inner).iter() {
            for (&column, filter) in &set.filters {
                result.push_filter(column, filter.clone());
            }
        }
        for group in self
            .disjunctions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
        {
            // Never publish a partial OR, even when a build is empty or
            // finished too late to contribute its filter to this scan.
            let complete: Option<Vec<_>> = group
                .alternatives
                .iter()
                .map(|alternative| alternative.column_filter(group.column))
                .collect();
            if let Some(parts) = complete {
                result.push_filter(group.column, TableFilter::Or(parts));
            }
        }
        (!result.is_empty()).then_some(result)
    }
}

/// A filter on one column of a table scan (DuckDB's `TableFilter` hierarchy).
#[derive(Clone, Debug)]
pub enum TableFilter {
    /// `column <op> constant`; the constant is never NULL.
    ConstantComparison {
        op: CompareOp,
        constant: Value,
    },
    IsNull,
    IsNotNull,
    /// True if any child is true.
    Or(Vec<TableFilter>),
    /// True if every child is true.
    And(Vec<TableFilter>),
    /// A filter on field `child_index` of a STRUCT column.
    StructExtract {
        child_index: usize,
        child_name: ByteString,
        child_filter: Box<TableFilter>,
    },
    /// Only used to skip row groups and segments; rows are not filtered by it.
    Optional(Option<Box<TableFilter>>),
    /// An optional filter that also filters rows while it is selective (inside an AND;
    /// on its own, like any optional filter, it only prunes).
    SelectivityOptional(Box<SelectivityOptionalFilter>),
    /// `column IN (constants...)`.
    In(Vec<Value>),
    /// A comparison filled in during execution.
    Dynamic(Arc<DynamicFilterData>),
    /// An arbitrary boolean expression over the column.
    Expression(Arc<dyn ExpressionFilter>),
}

fn comparison_name(op: CompareOp) -> &'static str {
    match op {
        CompareOp::Equal => "=",
        CompareOp::NotEqual => "!=",
        CompareOp::LessThan => "<",
        CompareOp::LessThanOrEqual => "<=",
        CompareOp::GreaterThan => ">",
        CompareOp::GreaterThanOrEqual => ">=",
    }
}

impl TableFilter {
    /// What the statistics of a set of values say about this filter
    /// (`TableFilter::CheckStatistics`).
    pub fn check_statistics(&self, stats: &BaseStatistics) -> FilterPropagateResult {
        use FilterPropagateResult::{
            FilterAlwaysFalse, FilterAlwaysTrue, FilterFalseOrNull, FilterTrueOrNull, NoPruningPossible,
        };
        match self {
            Self::ConstantComparison { op, constant } => {
                if !stats.can_have_no_null() {
                    return FilterAlwaysFalse;
                }
                let result = check_constants(stats, *op, std::slice::from_ref(constant));
                if result == FilterAlwaysTrue && stats.can_have_null() {
                    FilterTrueOrNull
                } else {
                    result
                }
            }
            Self::In(values) => {
                if !stats.can_have_no_null() {
                    return FilterAlwaysFalse;
                }
                let mut result = check_constants(stats, CompareOp::Equal, values);
                if result == NoPruningPossible && covers_range(stats, values) {
                    result = FilterAlwaysTrue;
                }
                if result == FilterAlwaysTrue && stats.can_have_null() {
                    FilterTrueOrNull
                } else {
                    result
                }
            }
            Self::IsNull => {
                if !stats.can_have_null() {
                    FilterAlwaysFalse
                } else if !stats.can_have_no_null() {
                    FilterAlwaysTrue
                } else {
                    NoPruningPossible
                }
            }
            Self::IsNotNull => {
                if !stats.can_have_no_null() {
                    FilterAlwaysFalse
                } else if !stats.can_have_null() {
                    FilterAlwaysTrue
                } else {
                    NoPruningPossible
                }
            }
            Self::Or(children) => {
                let mut result = FilterAlwaysFalse;
                for child in children {
                    match child.check_statistics(stats) {
                        NoPruningPossible => return NoPruningPossible,
                        FilterAlwaysTrue => return FilterAlwaysTrue,
                        FilterTrueOrNull => result = FilterTrueOrNull,
                        FilterFalseOrNull if result == FilterAlwaysFalse => result = FilterFalseOrNull,
                        FilterFalseOrNull | FilterAlwaysFalse => {}
                    }
                }
                result
            }
            Self::And(children) => {
                let mut result = FilterAlwaysTrue;
                for child in children {
                    let child_result = child.check_statistics(stats);
                    if child_result.matches_nothing() {
                        return child_result;
                    }
                    if child_result != result {
                        result = NoPruningPossible;
                    }
                }
                result
            }
            Self::StructExtract {
                child_index,
                child_filter,
                ..
            } => match stats
                .struct_children()
                .and_then(|children| children.get(*child_index))
            {
                Some(child) => child_filter.check_statistics(child),
                None => NoPruningPossible,
            },
            Self::Optional(child) => child
                .as_ref()
                .map_or(NoPruningPossible, |child| child.check_statistics(stats)),
            Self::SelectivityOptional(filter) => filter.child.check_statistics(stats),
            Self::Dynamic(data) => match data.get() {
                Some((op, constant)) => Self::ConstantComparison { op, constant }.check_statistics(stats),
                None => NoPruningPossible,
            },
            Self::Expression(expression) => expression.check_statistics(stats),
        }
    }

    /// A dynamic boundary can tighten after a row group has been scheduled.
    /// Keep its enclosing predicate intact, including NULLS FIRST alternatives.
    pub fn has_dynamic_filter(&self) -> bool {
        match self {
            Self::Dynamic(_) => true,
            Self::Or(children) | Self::And(children) => children.iter().any(Self::has_dynamic_filter),
            Self::StructExtract { child_filter, .. } => child_filter.has_dynamic_filter(),
            Self::Optional(child) => child.as_deref().is_some_and(Self::has_dynamic_filter),
            Self::SelectivityOptional(filter) => filter.child.has_dynamic_filter(),
            _ => false,
        }
    }

    /// Whether this filter is only used for pruning (`OPTIONAL_FILTER`).
    pub fn is_optional(&self) -> bool {
        matches!(self, Self::Optional(_) | Self::SelectivityOptional(_))
    }

    /// Whether evaluating the filter can raise an error: an expression filter that can.
    pub fn can_throw(&self) -> bool {
        self.any_expression(&|filter| filter.can_throw())
    }

    /// Whether the filter holds an expression with `__internal_barrier`.
    pub fn contains_barrier(&self) -> bool {
        self.any_expression(&|filter| filter.contains_barrier())
    }

    pub(crate) fn direct_null_check(&self) -> bool {
        match self {
            Self::IsNull | Self::IsNotNull => true,
            Self::Expression(filter) => filter.direct_null_check(),
            _ => false,
        }
    }

    /// Whether the filter tests the column for NULL anywhere. The statistics of a data
    /// segment do not record its NULLs (its validity child's segments do), so such a filter
    /// is not checked against them: DuckDB 2.0.1 judges a direct null check on the validity
    /// child's segment instead (`ColumnData::IsDirectNullCheckFilter`).
    pub fn checks_null(&self) -> bool {
        match self {
            Self::IsNull | Self::IsNotNull => true,
            Self::Expression(filter) => filter.checks_null(),
            Self::Or(children) | Self::And(children) => children.iter().any(Self::checks_null),
            Self::StructExtract { child_filter, .. } => child_filter.checks_null(),
            Self::Optional(child) => child.as_ref().is_some_and(|child| child.checks_null()),
            Self::SelectivityOptional(filter) => filter.child.checks_null(),
            Self::ConstantComparison { .. } | Self::In(_) | Self::Dynamic(_) => false,
        }
    }

    /// Whether `predicate` holds for an expression filter in this filter.
    fn any_expression(&self, predicate: &dyn Fn(&dyn ExpressionFilter) -> bool) -> bool {
        match self {
            Self::Expression(filter) => predicate(filter.as_ref()),
            Self::Or(children) | Self::And(children) => children.iter().any(|child| child.any_expression(predicate)),
            Self::StructExtract { child_filter, .. } => child_filter.any_expression(predicate),
            Self::Optional(child) => child.as_ref().is_some_and(|child| child.any_expression(predicate)),
            Self::SelectivityOptional(filter) => filter.child.any_expression(predicate),
            Self::ConstantComparison { .. } | Self::IsNull | Self::IsNotNull | Self::In(_) | Self::Dynamic(_) => false,
        }
    }

    /// Whether the filter is a fixed function of the value that never passes NULLs, so a
    /// codec may evaluate it on stored values alone (comparisons, IN lists and their ANDs).
    pub fn is_static_value_filter(&self) -> bool {
        match self {
            Self::ConstantComparison { .. } | Self::In(_) => true,
            Self::And(children) => !children.is_empty() && children.iter().all(Self::is_static_value_filter),
            _ => false,
        }
    }

    /// Whether rows whose column is `value` can pass (DuckDB's
    /// `EvaluateTableFilterAgainstConstant`), so that a file whose value cannot is skipped:
    /// the filters that only prune count as well.
    pub fn passes_constant(&self, value: &Value) -> Result<bool> {
        match self {
            Self::Optional(None) => Ok(true),
            Self::Optional(Some(child)) => child.passes_constant(value),
            Self::SelectivityOptional(optional) => optional.child.passes_constant(value),
            Self::And(children) => {
                for child in children {
                    if !child.passes_constant(value)? {
                        return Ok(false);
                    }
                }
                Ok(true)
            }
            _ => {
                let mut sel = vec![0];
                self.select(&Vector::constant(value)?, 1, &mut sel)?;
                Ok(!sel.is_empty())
            }
        }
    }

    /// Keeps the rows of `sel` (positions into the first `count` rows of `vector`) that
    /// pass the filter (`ColumnSegment::FilterSelection`).
    pub fn select(&self, vector: &Vector, count: usize, sel: &mut Vec<u32>) -> Result<()> {
        match self {
            Self::ConstantComparison { op, constant } => select_constant(vector, *op, constant, sel),
            Self::IsNull | Self::IsNotNull => {
                let want_null = matches!(self, Self::IsNull);
                let vector_sel = vector.sel();
                let validity = vector.validity();
                if validity.is_all_valid() {
                    if want_null {
                        sel.clear();
                    }
                    return Ok(());
                }
                sel.retain(|&row| validity.is_valid(vector_sel.slot(row as usize)) != want_null);
                Ok(())
            }
            Self::And(children) => {
                for child in children {
                    child.select(vector, count, sel)?;
                }
                Ok(())
            }
            Self::Or(children) => {
                let mut passed = vec![false; count];
                for child in children {
                    let mut child_sel = sel.clone();
                    child.select(vector, count, &mut child_sel)?;
                    for row in child_sel {
                        passed[row as usize] = true;
                    }
                }
                sel.retain(|&row| passed[row as usize]);
                Ok(())
            }
            Self::StructExtract {
                child_index,
                child_filter,
                ..
            } => {
                let parent = vector.flattened(count);
                let mut child = parent
                    .struct_children()
                    .and_then(|children| children.get(*child_index).cloned())
                    .ok_or_else(|| Error::internal("struct filter on a non-struct vector"))?;
                // A child can be a non-NULL constant default even when
                // some parent structs are NULL. Propagate that validity
                // before applying the predicate, including IS NULL.
                if !parent.validity().is_all_valid() {
                    child.flatten(count);
                    let validity = child.validity_mut();
                    for row in 0..count {
                        if !parent.validity().is_valid(row) {
                            validity.set_invalid(row, count);
                        }
                    }
                }
                child_filter.select(&child, count, sel)
            }
            Self::Optional(_) => Ok(()),
            Self::SelectivityOptional(filter) => filter.select(vector, count, sel),
            Self::In(values) => {
                let mut passed = vec![false; count];
                for value in values {
                    let mut value_sel = sel.clone();
                    select_constant(vector, CompareOp::Equal, value, &mut value_sel)?;
                    for row in value_sel {
                        passed[row as usize] = true;
                    }
                }
                sel.retain(|&row| passed[row as usize]);
                Ok(())
            }
            Self::Dynamic(data) => match data.get() {
                Some((op, constant)) => select_constant(vector, op, &constant, sel),
                None => Ok(()),
            },
            Self::Expression(expression) => expression.select(vector, count, sel),
        }
    }

    /// The filter as DuckDB 2.0.1 explains it over `column_name`
    /// (`ExpressionFilter::ExpressionToFriendlyString`): 2.0.1 keeps every table filter as
    /// an expression, rendered as the expression's text (`(i > 5)`, `((i > 5) AND (i <
    /// 10))`), with its internal functions named (`optional: ...`, `Dynamic Filter (i)`).
    pub fn to_explain_string(&self, column_name: impl AsRef<[u8]>) -> ByteString {
        use roastedduck_common::byte_format as format;
        let column_name = column_name.as_ref();
        let join = |children: &[Self], separator: &str| {
            let parts: Vec<ByteString> = children
                .iter()
                .map(|child| child.to_explain_string(column_name))
                .collect();
            format!("({})", ByteString::join(&parts, separator))
        };
        match self {
            Self::ConstantComparison { op, constant } => format!(
                "({column_name} {} {})",
                comparison_name(*op),
                constant.to_sql_string()
            ),
            Self::IsNull => format!("({column_name} IS NULL)"),
            Self::IsNotNull => format!("({column_name} IS NOT NULL)"),
            Self::Or(children) => join(children, " OR "),
            Self::And(children) => join(children, " AND "),
            Self::StructExtract {
                child_index,
                child_name,
                child_filter,
            } => {
                if child_name.is_empty() {
                    child_filter.to_explain_string(format!("struct_extract_at({column_name}, {})", child_index + 1))
                } else {
                    let key = Value::bytes(LogicalType::VARCHAR, child_name.as_bytes()).to_sql_string();
                    child_filter.to_explain_string(format!("struct_extract({column_name}, {key})"))
                }
            }
            // `FormatOptionalFilterString`.
            Self::Optional(child) => child.as_ref().map_or_else(
                || "optional".into(),
                |child| format!("optional: {}", child.to_explain_string(column_name)),
            ),
            Self::SelectivityOptional(filter) => {
                format!("optional: {}", filter.child.to_explain_string(column_name))
            }
            Self::In(values) => {
                let list = ByteString::join(
                    &values
                        .iter()
                        .map(roastedduck_types::Value::to_sql_string)
                        .collect::<Vec<_>>(),
                    ", ",
                );
                format!("({column_name} IN ({list}))")
            }
            // `DynamicFilterScalarFun::ToString`.
            Self::Dynamic(_) => format!("Dynamic Filter ({column_name})"),
            Self::Expression(expression) => expression.to_sql(column_name),
        }
    }

    /// The filter as SQL text over `column_name` (`TableFilter::ToString`).
    pub fn to_sql(&self, column_name: impl AsRef<[u8]>) -> ByteString {
        use roastedduck_common::byte_format as format;
        let column_name = column_name.as_ref();
        match self {
            Self::ConstantComparison { op, constant } => {
                format!(
                    "{column_name}{}{}",
                    comparison_name(*op),
                    constant.to_sql_string()
                )
            }
            Self::IsNull => format!("{column_name} IS NULL"),
            Self::IsNotNull => format!("{column_name} IS NOT NULL"),
            Self::Or(children) => ByteString::join(
                &children
                    .iter()
                    .map(|child| child.to_sql(column_name))
                    .collect::<Vec<_>>(),
                " OR ",
            ),
            Self::And(children) => ByteString::join(
                &children
                    .iter()
                    .map(|child| child.to_sql(column_name))
                    .collect::<Vec<_>>(),
                " AND ",
            ),
            Self::StructExtract {
                child_index,
                child_name,
                child_filter,
            } => {
                if child_name.is_empty() {
                    child_filter.to_sql(&format!("struct_extract_at({column_name},{})", child_index + 1))
                } else {
                    child_filter.to_sql(&format!("{column_name}.{child_name}"))
                }
            }
            Self::Optional(child) => child.as_ref().map_or_else(ByteString::new, |child| {
                format!("optional: {}", child.to_sql(column_name))
            }),
            Self::SelectivityOptional(filter) => format!("optional: {}", filter.child.to_sql(column_name)),
            Self::In(values) => {
                let list = ByteString::join(
                    &values
                        .iter()
                        .map(roastedduck_types::Value::to_sql_string)
                        .collect::<Vec<_>>(),
                    ", ",
                );
                format!("{column_name} IN ({list})")
            }
            // DuckDB's `DynamicFilter::ToString`.
            Self::Dynamic(_) => format!("Dynamic Filter ({column_name})"),
            Self::Expression(expression) => expression.to_sql(column_name),
        }
    }
}

/// Whether the constants of an `IN` list contain every integer between the column's bounds
/// (DuckDB's `NumericStats::ConstantsCoverRange`).
fn covers_range(stats: &BaseStatistics, constants: &[Value]) -> bool {
    let ty = stats.logical_type();
    // `i128` cannot hold every UHUGEINT.
    if !ty.is_integral() || ty.physical_type() == PhysicalType::UInt128 {
        return false;
    }
    let bounds = (stats.numeric_min(), stats.numeric_max());
    let (Some(min), Some(max)) = (
        bounds.0.as_ref().and_then(Value::as_i128),
        bounds.1.as_ref().and_then(Value::as_i128),
    ) else {
        return false;
    };
    let Some(span) = max.checked_sub(min).and_then(|span| usize::try_from(span).ok()) else {
        return false;
    };
    if span >= constants.len() || constants.iter().any(|constant| constant.logical_type() != ty) {
        return false;
    }
    let covered: std::collections::BTreeSet<i128> = constants
        .iter()
        .filter_map(Value::as_i128)
        .filter(|value| (min..=max).contains(value))
        .collect();
    covered.len() == span + 1
}

fn check_constants(stats: &BaseStatistics, op: CompareOp, constants: &[Value]) -> FilterPropagateResult {
    match stats.data() {
        StatsData::Numeric(numeric) => {
            let values: Vec<NumericValue> = constants.iter().filter_map(NumericValue::from_value).collect();
            if values.len() != constants.len() {
                return FilterPropagateResult::NoPruningPossible;
            }
            numeric.check_zonemap(op, &values)
        }
        StatsData::String(string) if stats.logical_type().physical_type() == PhysicalType::Varchar => {
            let bytes: Vec<&[u8]> = constants.iter().filter_map(Value::as_bytes).collect();
            if bytes.len() != constants.len() {
                return FilterPropagateResult::NoPruningPossible;
            }
            string.check_zonemap(op, &bytes)
        }
        _ => FilterPropagateResult::NoPruningPossible,
    }
}

/// Keeps the rows of `sel` for which `keep(row)` holds, without branching on the
/// outcome (DuckDB's `SelectFlatLoop` writes true matches the same way).
#[inline]
fn retain_rows(sel: &mut Vec<u32>, keep: impl Fn(usize) -> bool) {
    let mut kept = 0;
    for index in 0..sel.len() {
        let row = sel[index];
        sel[kept] = row;
        kept += usize::from(keep(row as usize));
    }
    sel.truncate(kept);
}

/// Keeps the rows whose value satisfies `matches`, monomorphised per comparison.
#[inline]
fn select_values<T>(
    values: &[T],
    data_sel: Sel<'_>,
    validity: &ValidityMask,
    sel: &mut Vec<u32>,
    matches: impl Fn(&T) -> bool,
) {
    let all_valid = validity.is_all_valid();
    match (data_sel, all_valid) {
        (Sel::Identity, true) => retain_rows(sel, |row| matches(&values[row])),
        (_, true) => retain_rows(sel, |row| matches(&values[data_sel.slot(row)])),
        (_, false) => retain_rows(sel, |row| {
            let slot = data_sel.slot(row);
            validity.is_valid(slot) && matches(&values[slot])
        }),
    }
}

fn select_native<T: SqlOrd + NativeType>(vector: &Vector, op: CompareOp, constant: T, sel: &mut Vec<u32>) {
    let data = vector.unified::<T>();
    let (values, data_sel, validity) = (data.values, data.sel, data.validity);
    match op {
        CompareOp::Equal => select_values(values, data_sel, validity, sel, |&v| v.sql_eq(constant)),
        CompareOp::NotEqual => select_values(values, data_sel, validity, sel, |&v| !v.sql_eq(constant)),
        CompareOp::GreaterThan => select_values(values, data_sel, validity, sel, |&v| v.sql_gt(constant)),
        CompareOp::LessThan => select_values(values, data_sel, validity, sel, |&v| constant.sql_gt(v)),
        CompareOp::GreaterThanOrEqual => {
            select_values(values, data_sel, validity, sel, |&v| !constant.sql_gt(v));
        }
        CompareOp::LessThanOrEqual => {
            select_values(values, data_sel, validity, sel, |&v| !v.sql_gt(constant));
        }
    }
}

fn select_strings(vector: &Vector, op: CompareOp, constant: &[u8], sel: &mut Vec<u32>) {
    let data = vector.unified::<StringT>();
    let (values, data_sel, validity) = (data.values, data.sel, data.validity);
    // SAFETY: `constant` outlives `target`, which is only compared within this call.
    let target = unsafe { StringT::from_raw(constant) };
    let equal = |v: &StringT| {
        v.quick_eq(&target)
            .unwrap_or_else(|| vector.string_value(v) == constant)
    };
    match op {
        CompareOp::Equal => select_values(values, data_sel, validity, sel, equal),
        CompareOp::NotEqual => select_values(values, data_sel, validity, sel, |v| !equal(v)),
        CompareOp::LessThan => select_values(values, data_sel, validity, sel, |v| {
            vector.string_value(v) < constant
        }),
        CompareOp::LessThanOrEqual => select_values(values, data_sel, validity, sel, |v| {
            vector.string_value(v) <= constant
        }),
        CompareOp::GreaterThan => select_values(values, data_sel, validity, sel, |v| {
            vector.string_value(v) > constant
        }),
        CompareOp::GreaterThanOrEqual => {
            select_values(values, data_sel, validity, sel, |v| {
                vector.string_value(v) >= constant
            });
        }
    }
}

fn select_constant(vector: &Vector, op: CompareOp, constant: &Value, sel: &mut Vec<u32>) -> Result<()> {
    let physical = vector.logical_type().physical_type();
    if physical == PhysicalType::Varchar {
        let bytes = constant
            .as_bytes()
            .ok_or_else(|| Error::internal("string table filter with a non-string constant"))?;
        select_strings(vector, op, bytes, sel);
        return Ok(());
    }
    let numeric = NumericValue::from_value(constant).ok_or_else(|| {
        Error::invalid_input(format!(
            "Invalid type for filter pushed down to table comparison: {}",
            vector.logical_type()
        ))
    })?;
    match numeric {
        NumericValue::Bool(c) => select_native(vector, op, c, sel),
        NumericValue::I8(c) => select_native(vector, op, c, sel),
        NumericValue::I16(c) => select_native(vector, op, c, sel),
        NumericValue::I32(c) => select_native(vector, op, c, sel),
        NumericValue::I64(c) => select_native(vector, op, c, sel),
        NumericValue::I128(c) => select_native(vector, op, c, sel),
        NumericValue::U8(c) => select_native(vector, op, c, sel),
        NumericValue::U16(c) => select_native(vector, op, c, sel),
        NumericValue::U32(c) => select_native(vector, op, c, sel),
        NumericValue::U64(c) => select_native(vector, op, c, sel),
        NumericValue::U128(c) => select_native(vector, op, c, sel),
        NumericValue::F32(c) => select_native(vector, op, c, sel),
        NumericValue::F64(c) => select_native(vector, op, c, sel),
        NumericValue::Interval(c) => select_native(vector, op, c, sel),
    }
    Ok(())
}

/// A physical hint on several scan columns. The regular predicate above
/// the scan still evaluates every row of a group that might match.
pub trait RowGroupFilter: Send + Sync + fmt::Debug {
    /// Positions in the scan's column list, in expression input order.
    fn columns(&self) -> &[usize];
    fn can_skip(&self, stats: &[BaseStatistics]) -> bool;
}

/// The filters of one scan, keyed by the filtered column's position in the scan's column
/// list (DuckDB's `TableFilterSet`).
#[derive(Clone, Debug, Default)]
pub struct TableFilterSet {
    pub filters: BTreeMap<usize, TableFilter>,
    /// Derived from resolved expressions at physical planning time. The
    /// expression in the serialized logical filter is the source of truth.
    pub row_group_filters: Vec<Arc<dyn RowGroupFilter>>,
}

impl TableFilterSet {
    /// Adds a filter on scan column `column`, AND-ing it with an existing one
    /// (`TableFilterSet::PushFilter`).
    pub fn push_filter(&mut self, column: usize, filter: TableFilter) {
        match self.filters.remove(&column) {
            None => {
                self.filters.insert(column, filter);
            }
            Some(TableFilter::And(mut children)) => {
                children.push(filter);
                self.filters.insert(column, TableFilter::And(children));
            }
            Some(existing) => {
                self.filters
                    .insert(column, TableFilter::And(vec![existing, filter]));
            }
        }
    }

    pub fn is_empty(&self) -> bool {
        self.filters.is_empty() && self.row_group_filters.is_empty()
    }
}

impl roastedduck_serde::Serialize for TableFilterSet {
    fn serialize(&self, serializer: &mut dyn Serializer) -> Result<()> {
        serializer.write_object(&nodes::TableFilterSet {
            filters: &self.filters,
        })
    }
}

impl SerializeObject for TableFilter {
    /// `TableFilter::Serialize` of each filter class.
    fn serialize_fields(&self, serializer: &mut dyn Serializer) -> Result<()> {
        let filter_type = match self {
            Self::ConstantComparison { .. } => TableFilterType::ConstantComparison,
            Self::IsNull => TableFilterType::IsNull,
            Self::IsNotNull => TableFilterType::IsNotNull,
            Self::Or(_) => TableFilterType::ConjunctionOr,
            Self::And(_) => TableFilterType::ConjunctionAnd,
            Self::StructExtract { .. } => TableFilterType::StructExtract,
            Self::Optional(_) | Self::SelectivityOptional(_) => TableFilterType::OptionalFilter,
            Self::In(_) => TableFilterType::InFilter,
            Self::Dynamic(_) => TableFilterType::DynamicFilter,
            Self::Expression(filter) => return filter.serialize(serializer),
        };
        properties::TableFilter { filter_type }.serialize_fields(serializer)?;
        match self {
            Self::ConstantComparison { op, constant } => properties::ConstantFilter {
                comparison_type: *op,
                constant,
            }
            .serialize_fields(serializer),
            Self::Or(children) => properties::ConjunctionOrFilter {
                child_filters: children,
            }
            .serialize_fields(serializer),
            Self::And(children) => properties::ConjunctionAndFilter {
                child_filters: children,
            }
            .serialize_fields(serializer),
            Self::StructExtract {
                child_index,
                child_name,
                child_filter,
            } => properties::StructFilter {
                child_idx: *child_index as u64,
                child_name,
                child_filter: Some(child_filter),
            }
            .serialize_fields(serializer),
            Self::Optional(child) => properties::OptionalFilter {
                child_filter: child.as_deref(),
            }
            .serialize_fields(serializer),
            Self::SelectivityOptional(filter) => {
                // `SelectivityOptionalFilter::Serialize`.
                properties::OptionalFilter {
                    child_filter: Some(&filter.child),
                }
                .serialize_fields(serializer)?;
                serializer.write_property_with_default(201, "selectivity_threshold", &filter.threshold)?;
                serializer.write_property_with_default(202, "n_vectors_to_check", &filter.check_n)
            }
            Self::In(values) => properties::InFilter { values }.serialize_fields(serializer),
            Self::IsNull | Self::IsNotNull | Self::Dynamic(_) | Self::Expression(_) => Ok(()),
        }
    }
}

roastedduck_serde::impl_pointee_serialize!(TableFilter);

#[cfg(test)]
mod tests {
    use super::*;
    use roastedduck_types::LogicalType;

    #[test]
    fn struct_filters_mask_constant_children_with_parent_validity() {
        let ty = LogicalType::struct_type(vec![("v".into(), LogicalType::INTEGER)]);
        let mut parent = Vector::flat(ty, 4);
        parent.struct_children_mut().unwrap()[0] = Vector::constant(&Value::integer(5)).unwrap();
        parent.validity_mut().set_invalid(1, 4);
        let filter = |child| TableFilter::StructExtract {
            child_index: 0,
            child_name: "v".into(),
            child_filter: Box::new(child),
        };
        let mut rows = vec![0, 1, 3];
        filter(TableFilter::IsNull).select(&parent, 4, &mut rows).unwrap();
        assert_eq!(rows, [1]);
        let mut rows = vec![0, 1, 3];
        filter(TableFilter::ConstantComparison {
            op: CompareOp::Equal,
            constant: Value::integer(5),
        })
        .select(&parent, 4, &mut rows)
        .unwrap();
        assert_eq!(rows, [0, 3]);
        assert!(parent.struct_children().unwrap()[0].is_constant());
    }

    #[test]
    fn constant_filters_select_rows() {
        let mut vector = Vector::flat(LogicalType::INTEGER, 5);
        vector.values_mut::<i32>().copy_from_slice(&[1, 5, 3, 9, 5]);
        vector.set_value(2, &Value::null(LogicalType::INTEGER)).unwrap();
        let filter = TableFilter::ConstantComparison {
            op: CompareOp::GreaterThanOrEqual,
            constant: Value::integer(5),
        };
        let mut sel: Vec<u32> = (0..5).collect();
        filter.select(&vector, 5, &mut sel).unwrap();
        assert_eq!(sel, [1, 3, 4]);
        let mut sel: Vec<u32> = (0..5).collect();
        TableFilter::IsNull.select(&vector, 5, &mut sel).unwrap();
        assert_eq!(sel, [2]);
        let mut sel: Vec<u32> = (0..5).collect();
        TableFilter::In(vec![Value::integer(1), Value::integer(9)])
            .select(&vector, 5, &mut sel)
            .unwrap();
        assert_eq!(sel, [0, 3]);
        assert_eq!(filter.to_sql("x"), "x>=5");
    }

    #[test]
    fn shared_scan_needs_a_complete_disjunction_on_the_same_column() {
        let scan = DynamicTableFilterSet::default();
        let readers = scan.add_disjunction(1, 2);
        let equal = |key| TableFilter::ConstantComparison {
            op: CompareOp::Equal,
            constant: Value::integer(key),
        };
        readers[0].push_filter(10, 1, equal(7));
        assert!(!scan.has_filters());
        readers[1].push_filter(20, 0, equal(9));
        assert!(scan.final_table_filters(None).is_none());
        readers[1].push_filter(20, 1, equal(9));
        let mut vector = Vector::flat(LogicalType::INTEGER, 4);
        vector.values_mut::<i32>().copy_from_slice(&[7, 8, 9, 7]);
        let filter = scan.final_table_filters(None).unwrap();
        let mut selected = vec![0, 1, 2, 3];
        filter.filters[&1].select(&vector, 4, &mut selected).unwrap();
        assert_eq!(selected, [0, 2, 3]);
        // One build reran without a filter. The previous scan's snapshot
        // remains valid but the next one may no longer drop any rows.
        readers[1].clear_filters(20);
        assert!(scan.final_table_filters(None).is_none());
        selected = vec![0, 1, 2, 3];
        filter.filters[&1].select(&vector, 4, &mut selected).unwrap();
        assert_eq!(selected, [0, 2, 3]);
    }

    #[test]
    fn statistics_prune_filters() {
        let mut stats = BaseStatistics::create_empty(LogicalType::INTEGER);
        stats.set_has_no_null_fast();
        stats.numeric_mut().unwrap().update([10i32, 20]);
        let equal = |c| TableFilter::ConstantComparison {
            op: CompareOp::Equal,
            constant: Value::integer(c),
        };
        assert_eq!(
            equal(30).check_statistics(&stats),
            FilterPropagateResult::FilterAlwaysFalse
        );
        assert_eq!(
            TableFilter::And(vec![equal(15), TableFilter::IsNotNull]).check_statistics(&stats),
            FilterPropagateResult::NoPruningPossible
        );
        assert_eq!(
            TableFilter::IsNull.check_statistics(&stats),
            FilterPropagateResult::FilterAlwaysFalse
        );
    }
}
