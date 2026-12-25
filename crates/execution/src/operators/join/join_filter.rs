//! The run-time filters a hash join sets on its probe-side scans (DuckDB's
//! `JoinFilterPushdownInfo`): the build keys' minimum and maximum, collected while
//! building, bound the probe keys that can match.

mod input;

use std::cmp::Ordering;
use std::collections::HashSet;
use std::sync::Arc;

use roastedduck_ast::ExpressionType;
use roastedduck_common::Result;
use roastedduck_function::cast::ValueCast;
use roastedduck_planner::operator::{JoinFilter, JoinFilterTarget};

use super::bloom_filter::{BloomFilter, BloomTableFilter};
use super::perfect_hash_join::KeySlots;
use super::prefix_range_filter::{PrefixBounds, PrefixRangeFilter, PrefixRangeTableFilter};
use roastedduck_storage::TableFilter;
use roastedduck_storage::statistics::{NumericStats, NumericValue};
use roastedduck_storage::table_filter::SelectivityOptionalFilter;

use crate::join_hashtable::JoinHashTable;
use roastedduck_types::compare::CompareOp;
use roastedduck_types::{LogicalType, LogicalTypeId, PhysicalType, StringT, Value, Vector};

/// The smallest and largest non-NULL key seen (DuckDB's `min`/`max` aggregates of
/// `JoinFilterPushdownInfo::min_max_aggregates`).
#[derive(Clone, Debug, Default)]
pub(super) enum KeyMinMax {
    /// No non-NULL key yet.
    #[default]
    Empty,
    Numeric(NumericValue, NumericValue),
    Bytes(Vec<u8>, Vec<u8>),
    /// A key type without a usable order.
    Unsupported,
}

impl KeyMinMax {
    /// Extends the range by the first `count` rows of `keys`.
    pub(super) fn update(&mut self, keys: &Vector, count: usize) {
        if matches!(self, Self::Unsupported) {
            return;
        }
        let ty = keys.logical_type();
        macro_rules! numeric {
            ($native:ty) => {{
                let values = keys.unified::<$native>();
                let mut stats = NumericStats::empty(ty);
                stats.update((0..count).filter_map(|row| values.get(row)));
                if let (Some(min), Some(max)) = (stats.min, stats.max)
                    && stats.has_min_max()
                {
                    self.merge(Self::Numeric(min, max));
                }
            }};
        }
        match ty.physical_type() {
            PhysicalType::Int8 => numeric!(i8),
            PhysicalType::Int16 => numeric!(i16),
            PhysicalType::Int32 => numeric!(i32),
            PhysicalType::Int64 => numeric!(i64),
            PhysicalType::Int128 => numeric!(i128),
            PhysicalType::UInt8 => numeric!(u8),
            PhysicalType::UInt16 => numeric!(u16),
            PhysicalType::UInt32 => numeric!(u32),
            PhysicalType::UInt64 => numeric!(u64),
            PhysicalType::UInt128 => numeric!(u128),
            PhysicalType::Float => numeric!(f32),
            PhysicalType::Double => numeric!(f64),
            PhysicalType::Varchar if ty.id() == LogicalTypeId::Varchar => {
                let values = keys.unified::<StringT>();
                let mut bounds: Option<(Vec<u8>, Vec<u8>)> = None;
                for row in 0..count {
                    let Some(value) = values.get(row) else {
                        continue;
                    };
                    let bytes = keys.string_value(&value);
                    match &mut bounds {
                        None => bounds = Some((bytes.to_vec(), bytes.to_vec())),
                        Some((min, max)) => {
                            if bytes < min.as_slice() {
                                *min = bytes.to_vec();
                            }
                            if bytes > max.as_slice() {
                                *max = bytes.to_vec();
                            }
                        }
                    }
                }
                if let Some((min, max)) = bounds {
                    self.merge(Self::Bytes(min, max));
                }
            }
            _ => *self = Self::Unsupported,
        }
    }

    /// Merges the range of another thread.
    pub(super) fn merge(&mut self, other: Self) {
        *self = match (std::mem::take(self), other) {
            (Self::Unsupported, _) | (_, Self::Unsupported) => Self::Unsupported,
            (Self::Empty, other) | (other, Self::Empty) => other,
            (Self::Numeric(min, max), Self::Numeric(other_min, other_max)) => {
                let min = if other_min.compare(min) == Some(Ordering::Less) {
                    other_min
                } else {
                    min
                };
                let max = if other_max.compare(max) == Some(Ordering::Greater) {
                    other_max
                } else {
                    max
                };
                Self::Numeric(min, max)
            }
            (Self::Bytes(min, max), Self::Bytes(other_min, other_max)) => {
                Self::Bytes(min.min(other_min), max.max(other_max))
            }
            _ => Self::Unsupported,
        };
    }

    /// The range as values of the key type.
    fn bounds(&self, ty: &LogicalType) -> Option<(Value, Value)> {
        match self {
            Self::Numeric(min, max) => Some((min.to_value(ty), max.to_value(ty))),
            Self::Bytes(min, max) => Some((
                Value::varchar(&*String::from_utf8_lossy(min)),
                Value::varchar(&*String::from_utf8_lossy(max)),
            )),
            Self::Empty | Self::Unsupported => None,
        }
    }
}

/// The comparison of a condition as a filter operator.
const fn compare_op(comparison: ExpressionType) -> Option<CompareOp> {
    Some(match comparison {
        ExpressionType::CompareEqual | ExpressionType::CompareNotDistinctFrom => CompareOp::Equal,
        ExpressionType::CompareLessthan => CompareOp::LessThan,
        ExpressionType::CompareLessthanorequalto => CompareOp::LessThanOrEqual,
        ExpressionType::CompareGreaterthan => CompareOp::GreaterThan,
        ExpressionType::CompareGreaterthanorequalto => CompareOp::GreaterThanOrEqual,
        _ => return None,
    })
}

/// Drops the filters `key` set on the probe scans (DuckDB's `GetGlobalState` clears them:
/// a join can run again, e.g. in a recursive CTE).
pub(super) fn clear_join_filters(filters: &[JoinFilter], key: usize) {
    for target in filters.iter().flat_map(|filter| &filter.targets) {
        target.dynamic_filters.clear_filters(key);
    }
}

pub(super) fn log_publication(
    logger: Option<&roastedduck_function::logging::OperatorLogger>,
    target: &JoinFilterTarget,
    kind: &str,
) -> Result<()> {
    if let Some(logger) = logger {
        let uses_try_cast = target
            .casts
            .as_ref()
            .is_some_and(|steps| steps.iter().any(|s| s.try_cast || s.can_fail));
        logger.log(
            "PhysicalHashJoin",
            "PublishRuntimeFilter",
            &[
                ("kind", kind.to_owned()),
                ("storage_type", target.storage_type.to_string()),
                ("reconstruction_mode", "RECONSTRUCT_EXPRESSION".to_owned()),
                ("uses_try_cast", u8::from(uses_try_cast).to_string()),
            ],
        )?;
    }
    Ok(())
}

/// What [`set_join_filters`] derives the filters from.
pub(super) struct JoinFilterInput<'a> {
    pub logger: Option<&'a roastedduck_function::logging::OperatorLogger>,
    /// The join, identifying its filters in the scans' filter sets.
    pub key: usize,
    pub filters: &'a [JoinFilter],
    /// The build key range of each filter.
    pub ranges: &'a [KeyMinMax],
    /// The comparison, build key type and probe key type of each condition.
    pub comparisons: &'a [ExpressionType],
    pub key_types: &'a [LogicalType],
    pub probe_types: &'a [LogicalType],
    /// The finished hash table, whose keys form IN filters.
    pub table: Option<&'a JoinHashTable>,
    /// Before an external join starts round one, only the sink collection
    /// covers all build keys. Never construct a PRF from a partial round.
    pub external: bool,
    /// `dynamic_or_filter_threshold`.
    pub in_filter_threshold: u64,
    /// The probe side's estimated cardinality.
    pub probe_cardinality: u64,
    /// The key slots of the join's perfect hash table, if it has one; such a join
    /// publishes no bloom filter.
    pub perfect_key_slots: Option<KeySlots<'a>>,
    /// The first condition's build key, as `EXPLAIN` shows it.
    pub key_column_name: &'a [u8],
}

impl JoinFilterInput<'_> {
    /// DuckDB 2.0.1's `CanUseBloomFilter`: an equality condition, the only equality of
    /// the join, and a build side no larger than the probe side (judged against the
    /// target scan's estimate too when the build side filters); a build side that does
    /// not filter must also be small or much smaller than the probe side.
    #[allow(clippy::cast_precision_loss, reason = "a cardinality ratio")]
    fn can_use_bloom_filter(&self, filter: &JoinFilter, target: &JoinFilterTarget, op: CompareOp) -> bool {
        const BUILD_TO_PROBE_RATIO_THRESHOLD: f64 = 1.0;
        const NON_FILTERING_RATIO_THRESHOLD: f64 = 0.1;
        const NON_FILTERING_BUILD_SIDE_THRESHOLD: u64 = 4_194_304;
        if op != CompareOp::Equal {
            return false;
        }
        let equalities = self
            .comparisons
            .iter()
            .filter(|comparison| {
                matches!(
                    comparison,
                    ExpressionType::CompareEqual | ExpressionType::CompareNotDistinctFrom
                )
            })
            .count();
        if equalities != 1 {
            return false;
        }
        let Some(table) = self.table else {
            return false;
        };
        let build_count = if self.external {
            table.sink_collection().count()
        } else {
            table.count()
        } as u64;
        let mut probe_cardinality = self.probe_cardinality;
        if filter.build_side_has_filter {
            probe_cardinality = probe_cardinality.max(target.estimated_scan_cardinality);
        }
        let build_to_probe_ratio = build_count as f64 / probe_cardinality as f64;
        if build_to_probe_ratio > BUILD_TO_PROBE_RATIO_THRESHOLD {
            return false;
        }
        !(!filter.build_side_has_filter
            && build_to_probe_ratio > NON_FILTERING_RATIO_THRESHOLD
            && build_count > NON_FILTERING_BUILD_SIDE_THRESHOLD)
    }

    /// DuckDB 2.0.1's `CanUsePrefixRangeFilter`: where a bloom filter could be used, for a
    /// key type the prefix-range filter supports.
    fn can_use_prefix_range_filter(
        &self,
        filter: &JoinFilter,
        target: &JoinFilterTarget,
        op: CompareOp,
        key_type: &LogicalType,
    ) -> bool {
        self.can_use_bloom_filter(filter, target, op) && PrefixRangeFilter::supported_type(key_type)
    }
}

/// The bounds of a build key range for a prefix-range filter.
fn prefix_bounds(range: &KeyMinMax) -> Option<PrefixBounds> {
    match range {
        KeyMinMax::Numeric(min, max) => {
            let integer = |value: &NumericValue| match *value {
                NumericValue::I8(v) => Some(i128::from(v)),
                NumericValue::I16(v) => Some(i128::from(v)),
                NumericValue::I32(v) => Some(i128::from(v)),
                NumericValue::I64(v) => Some(i128::from(v)),
                NumericValue::U8(v) => Some(i128::from(v)),
                NumericValue::U16(v) => Some(i128::from(v)),
                NumericValue::U32(v) => Some(i128::from(v)),
                NumericValue::U64(v) => Some(i128::from(v)),
                _ => None,
            };
            Some(PrefixBounds::Integer(integer(min)?, integer(max)?))
        }
        KeyMinMax::Bytes(min, max) => Some(PrefixBounds::Bytes(min.clone(), max.clone())),
        KeyMinMax::Empty | KeyMinMax::Unsupported => None,
    }
}

/// A prefix-range filter whose buckets the hash table's insert tasks set, with the
/// targets it goes to once they finished (DuckDB's deferred `PREFIX_RANGE` runtime
/// filters).
#[derive(Debug)]
pub(super) struct PrefixRangeBuild {
    pub filter: Arc<PrefixRangeFilter>,
    pub condition: usize,
    pub key_type: LogicalType,
    pub targets: Vec<(usize, usize)>,
}

/// What [`set_join_filters`] leaves for after the hash table is built.
#[derive(Debug, Default)]
pub(super) struct DeferredJoinFilters {
    /// The targets of the bloom filter.
    pub bloom_targets: Vec<(usize, usize)>,
    /// The prefix-range filter to fill and push.
    pub prefix_range: Option<PrefixRangeBuild>,
}

/// Pushes `column IN PRF(key)` into a target scan as a selectivity-optional filter.
pub(super) fn push_prefix_range_filter(
    target: &JoinFilterTarget,
    key: usize,
    filter: &Arc<PrefixRangeFilter>,
    key_column_name: &[u8],
) {
    target.dynamic_filters.push_filter(
        key,
        target.column_index,
        TableFilter::SelectivityOptional(Box::new(SelectivityOptionalFilter::new(
            input::wrap(
                target,
                TableFilter::Expression(Arc::new(PrefixRangeTableFilter::new(
                    Arc::clone(filter),
                    key_column_name.into(),
                ))),
                true,
            ),
            SelectivityOptionalFilter::PRF_THRESHOLD,
            SelectivityOptionalFilter::PRF_CHECK_N,
        ))),
    );
}

/// The prefix-range filter of a condition's build keys: filled from the perfect hash
/// table's slots when it has one bucket per key (`ready`), else empty for the insert
/// tasks to fill (DuckDB fills it while finalizing the hash table,
/// `SetBuildPrefixRangeFilter`).
fn create_prefix_range_filter(
    key_type: &LogicalType,
    bounds: &PrefixBounds,
    max_bits: u64,
    perfect_key_slots: Option<KeySlots<'_>>,
) -> Option<(Arc<PrefixRangeFilter>, bool)> {
    let filter = PrefixRangeFilter::new(key_type, bounds, max_bits)?;
    // A perfect hash table already holds the bitmap of the keys, one slot per key: when
    // the filter has a bucket per key over the same range, it takes the slots instead of
    // scanning the keys again.
    let from_slots = perfect_key_slots.is_some_and(|(min, range, words)| {
        matches!(bounds, PrefixBounds::Integer(bound_min, bound_max)
            if *bound_min == min && bound_max - bound_min == range as i128)
            && filter.set_buckets_from_slots(words)
    });
    if from_slots {
        filter.seal();
    }
    Some((Arc::new(filter), from_slots))
}

/// Fills a prefix-range filter from the keys of a complete hash table, when no insert
/// tasks run (`BuildPrefixRangeFilter`).
pub(super) fn fill_prefix_range_filter(table: &JoinHashTable, build: &PrefixRangeBuild) -> Result<()> {
    table.scan_key_column_at(build.condition, &build.key_type, |rows, keys| {
        build.filter.insert_keys(keys, rows.len());
        Ok(true)
    })?;
    build.filter.seal();
    Ok(())
}

/// Sets the probe-side filters from the build keys (DuckDB 2.0.1's
/// `JoinFilterPushdownInfo::FinalizeFilters`): a single comparison when every key is the
/// same; half-open selectivity-optional range filters for an inequality; for an equality
/// an optional IN filter of the keys of a small hash table, then a prefix-range filter
/// (`IN PRF`) where its bitmap is small, else optional `>= min` and `<= max` filters
/// (unless the IN filter was pushed) and, without a perfect hash table, a bloom filter.
/// Returns the targets that get the bloom filter once the hash table is built (DuckDB's
/// deferred runtime filters).
pub(super) fn set_join_filters(input: &JoinFilterInput<'_>) -> Result<DeferredJoinFilters> {
    /// A prefix-range filter of at most this many bits is built regardless of the build
    /// side's size (`SMALL_EXACT_PRF_BITS`).
    const SMALL_EXACT_PRF_BITS: u64 = 1 << 26;
    let mut bloom_targets = Vec::new();
    // One prefix-range filter per join (`ht.GetPrefixRangeFilter`), over its first
    // condition's keys.
    let mut prefix_range_filter: Option<(Arc<PrefixRangeFilter>, bool)> = None;
    let mut prefix_range_targets = Vec::new();
    for (filter_index, (filter, range)) in input.filters.iter().zip(input.ranges).enumerate() {
        let (Some(&comparison), Some(key_type)) = (
            input.comparisons.get(filter.condition),
            input.key_types.get(filter.condition),
        ) else {
            continue;
        };
        let Some(op) = compare_op(comparison) else {
            continue;
        };
        for (target_index, target) in filter.targets.iter().enumerate() {
            let comparison_type = input::comparison_type(target);
            let cast = |value: &Value| {
                if value.logical_type() == comparison_type {
                    Some(value.clone())
                } else {
                    value.try_cast(comparison_type).ok()
                }
            };
            let Some((min, max)) = range.bounds(key_type) else {
                continue;
            };
            let (Some(min), Some(max)) = (cast(&min), cast(&max)) else {
                continue;
            };
            if min.is_null() || max.is_null() {
                continue;
            }
            let push = |filter: TableFilter| {
                target
                    .dynamic_filters
                    .push_filter(input.key, target.column_index, filter);
            };
            let can_emit_runtime_filters = target.casts.is_some()
                && input.probe_types.get(filter.condition) == Some(input::key_type(target))
                && input.probe_types.get(filter.condition) == Some(key_type);
            let comparison =
                |op, constant| input::wrap(target, TableFilter::ConstantComparison { op, constant }, false);
            if min == max {
                // A single key: one comparison (it also covers equality).
                push(comparison(op, min));
                continue;
            }
            let selectivity_optional = |op: CompareOp, constant: Value| {
                TableFilter::SelectivityOptional(Box::new(SelectivityOptionalFilter::new(
                    comparison(op, constant),
                    SelectivityOptionalFilter::MIN_MAX_THRESHOLD,
                    SelectivityOptionalFilter::MIN_MAX_CHECK_N,
                )))
            };
            if op != CompareOp::Equal {
                // An inequality: the range is half-open.
                if matches!(op, CompareOp::GreaterThan | CompareOp::GreaterThanOrEqual) {
                    push(selectivity_optional(CompareOp::GreaterThanOrEqual, min));
                }
                if matches!(op, CompareOp::LessThan | CompareOp::LessThanOrEqual) {
                    push(selectivity_optional(CompareOp::LessThanOrEqual, max));
                }
                continue;
            }
            let bounds = prefix_bounds(range);
            let span = bounds
                .as_ref()
                .and_then(|bounds| PrefixRangeFilter::try_compute_span(key_type, bounds));
            let can_emit_prefix_range = !input.external
                && can_emit_runtime_filters
                && filter.condition == 0
                && input.can_use_prefix_range_filter(filter, target, op, key_type)
                && span.is_some();
            let count = input.table.map_or(0, JoinHashTable::count) as u64;
            let mut pushed_in_filter = false;
            if let Some(table) = input.table
                && !input.external
                && count > 1
                && count <= input.in_filter_threshold
                && let Some(values) = in_filter_values(
                    table,
                    filter.condition,
                    key_type,
                    comparison_type,
                    target.null_safe,
                )?
            {
                push(TableFilter::Optional(Some(Box::new(input::wrap(
                    target,
                    TableFilter::In(values),
                    false,
                )))));
                pushed_in_filter = true;
            }
            if let (true, Some(span), Some(bounds)) = (can_emit_prefix_range, span, &bounds) {
                let max_bits = if span < SMALL_EXACT_PRF_BITS {
                    Some(SMALL_EXACT_PRF_BITS)
                } else {
                    let budget = BloomFilter::bit_budget(count);
                    (span <= budget).then_some(budget)
                };
                if let Some(max_bits) = max_bits {
                    if prefix_range_filter.is_none() {
                        prefix_range_filter =
                            create_prefix_range_filter(key_type, bounds, max_bits, input.perfect_key_slots);
                    }
                    if let Some((prefix_range_filter, ready)) = &prefix_range_filter {
                        if *ready {
                            push_prefix_range_filter(
                                target,
                                input.key,
                                prefix_range_filter,
                                input.key_column_name,
                            );
                            log_publication(input.logger, target, "PREFIX_RANGE")?;
                        } else {
                            prefix_range_targets.push((filter_index, target_index));
                        }
                        continue;
                    }
                }
            }
            if !pushed_in_filter {
                // Optional filters: they prune by statistics only.
                let optional = |op: CompareOp, constant: Value| {
                    TableFilter::Optional(Some(Box::new(comparison(op, constant))))
                };
                push(optional(CompareOp::GreaterThanOrEqual, min));
                push(optional(CompareOp::LessThanOrEqual, max));
            }
            if input.perfect_key_slots.is_none()
                && can_emit_runtime_filters
                && input.can_use_bloom_filter(filter, target, op)
            {
                bloom_targets.push((filter_index, target_index));
            }
        }
    }
    let prefix_range = match prefix_range_filter {
        Some((filter, false)) if !prefix_range_targets.is_empty() => {
            // Only the first condition gets one (`ht.conditions[0]`).
            let condition = 0;
            Some(PrefixRangeBuild {
                filter,
                condition,
                key_type: input.key_types.get(condition).cloned().unwrap_or(LogicalType::SQLNULL),
                targets: prefix_range_targets,
            })
        }
        _ => None,
    };
    Ok(DeferredJoinFilters {
        bloom_targets,
        prefix_range,
    })
}

/// Pushes `column IN BF(key)` into a target scan (DuckDB's `PushBloomFilter`), as a
/// selectivity-optional filter.
pub(super) fn push_bloom_filter(
    target: &JoinFilterTarget,
    key: usize,
    bloom_filter: &Arc<BloomFilter>,
    key_column_name: &[u8],
) {
    let filter = TableFilter::Expression(Arc::new(BloomTableFilter::new(
        Arc::clone(bloom_filter),
        key_column_name.into(),
    )));
    target.dynamic_filters.push_filter(
        key,
        target.column_index,
        TableFilter::SelectivityOptional(Box::new(SelectivityOptionalFilter::new(
            input::wrap(target, filter, true),
            SelectivityOptionalFilter::BF_THRESHOLD,
            SelectivityOptionalFilter::BF_CHECK_N,
        ))),
    );
}

/// The distinct build keys of condition `condition` cast to `storage_type`, for an IN
/// filter (DuckDB's `PushInFilter`); `None` if a key does not cast, a key is NULL, or
/// the integer keys form a dense range (which the min/max filters cover).
fn in_filter_values(
    table: &JoinHashTable,
    condition: usize,
    key_type: &LogicalType,
    storage_type: &LogicalType,
    retain_nulls: bool,
) -> Result<Option<Vec<Value>>> {
    let mut values: Vec<Value> = Vec::new();
    let mut seen: HashSet<Value> = HashSet::new();
    let mut castable = true;
    table.scan_key_column_at(condition, key_type, |rows, keys| {
        for row in 0..rows.len() {
            let mut value = keys.get_value(row);
            if retain_nulls && value.is_null() {
                continue;
            }
            if value.logical_type() != storage_type {
                let Ok(cast) = value.try_cast(storage_type) else {
                    castable = false;
                    return Ok(false);
                };
                value = cast;
            }
            if seen.insert(value.clone()) {
                values.push(value);
            }
        }
        Ok(true)
    })?;
    if !castable || values.is_empty() || values.iter().any(Value::is_null) {
        return Ok(None);
    }
    // `FilterCombiner::IsDenseRange` sorts integer lists.
    let integral = storage_type.is_integral() && storage_type.id() != LogicalTypeId::UHugeInt;
    if integral {
        values.sort_by_key(|value| value.as_i128().unwrap_or_default());
        let dense = values.windows(2).all(|pair| {
            pair[1]
                .as_i128()
                .zip(pair[0].as_i128())
                .and_then(|(b, a)| b.checked_sub(a))
                == Some(1)
        });
        if dense {
            return Ok(None);
        }
    }
    Ok(Some(values))
}

/// Per-worker min/max accumulators for nested-loop and piecewise merge
/// joins. Reuse the join's evaluated keys so a volatile build expression
/// is evaluated exactly once. These joins have no hash table for IN, Bloom
/// or prefix-range probes.
#[derive(Debug)]
pub struct RangeFilters(Vec<KeyMinMax>);

impl RangeFilters {
    pub(super) fn new(filters: &[JoinFilter]) -> Self {
        Self(vec![KeyMinMax::default(); filters.len()])
    }

    pub(super) fn update(&mut self, filters: &[JoinFilter], keys: &roastedduck_types::DataChunk) {
        for (range, filter) in self.0.iter_mut().zip(filters) {
            range.update(keys.column(filter.condition), keys.len());
        }
    }

    pub(super) fn combine(self, global: &std::sync::Mutex<Self>) {
        if self.0.is_empty() {
            return;
        }
        let mut state = global.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        for (target, local) in state.0.iter_mut().zip(self.0) {
            target.merge(local);
        }
    }

    pub(super) fn publish(
        &self,
        filters: &[JoinFilter],
        conditions: &[roastedduck_planner::operator::JoinCondition],
        key: usize,
    ) -> Result<()> {
        if filters.is_empty() {
            return Ok(());
        }
        let comparisons: Vec<_> = conditions.iter().map(|c| c.comparison).collect();
        let key_types: Vec<_> = conditions.iter().map(|c| c.right.return_type.clone()).collect();
        let probe_types: Vec<_> = conditions.iter().map(|c| c.left.return_type.clone()).collect();
        set_join_filters(&JoinFilterInput {
            key,
            logger: None,
            filters,
            ranges: &self.0,
            comparisons: &comparisons,
            key_types: &key_types,
            probe_types: &probe_types,
            table: None,
            external: false,
            in_filter_threshold: 0,
            probe_cardinality: 0,
            perfect_key_slots: None,
            key_column_name: b"",
        })?;
        Ok(())
    }
}
