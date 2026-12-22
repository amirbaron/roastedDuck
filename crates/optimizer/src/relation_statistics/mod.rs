//! Estimates of the rows and of the distinct column values an operator outputs (DuckDB
//! 2.0.1's `optimizer/relation_statistics`). The join order optimizer derives them bottom
//! up while it optimizes a plan; other passes ask a [`RelationStatsExtractor`].

mod aggregate;
mod estimate;
mod extractor;
mod filter_domain;
mod operator;
mod scan;
mod unary;

use std::cell::OnceCell;
use std::collections::HashMap;

use roastedduck_planner::{ColumnBinding, LogicalOperator};

pub use aggregate::extract_aggregation_stats;
pub use estimate::{SemiAntiDomain, estimate_semi_anti_join, semi_anti_join_fallback};
pub use extractor::RelationStatsExtractor;
pub use operator::{estimate_semi_anti_join_operator, extract_operator_stats};
pub use scan::{table_column_statistics, try_table_function_statistics};

/// The selectivity assumed for a filter without statistics (DuckDB's
/// `RelationStatisticsHelper::DEFAULT_SELECTIVITY`).
pub const DEFAULT_SELECTIVITY: f64 = 0.2;

/// Where a distinct count comes from (DuckDB's `DistinctCountSource`). Observed values
/// (a sketch or exact knowledge) take precedence over the span between minimum and maximum,
/// and a span over the fallback to the number of rows.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum DomainSource {
    Cardinality,
    MinMax,
    Observed,
}

/// A number of distinct values (DuckDB's `DistinctCount`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DistinctCount {
    pub count: u64,
    pub source: DomainSource,
}

impl DistinctCount {
    pub const fn fallback(count: u64) -> Self {
        Self {
            count,
            source: DomainSource::Cardinality,
        }
    }

    pub const fn observed(count: u64) -> Self {
        Self {
            count,
            source: DomainSource::Observed,
        }
    }

    /// The better of two estimates of one value domain (DuckDB's `SelectTotalDomain`): the
    /// more precise source, then the larger domain, or the smaller of two row counts.
    #[must_use]
    pub fn combine(self, other: Self) -> Self {
        if self.source != other.source {
            return if self.source > other.source { self } else { other };
        }
        let count = if self.source == DomainSource::Cardinality {
            self.count.min(other.count)
        } else {
            self.count.max(other.count)
        };
        Self {
            count,
            source: self.source,
        }
    }
}

/// What permits using a column's current domain to estimate a SEMI or ANTI join on it
/// (DuckDB's `SemiAntiJoinDomainEvidence`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DomainEvidence {
    /// The column holds every value once.
    pub unique: bool,
    /// The number of values a filter on the column lets through.
    pub filter_bound: Option<u64>,
}

impl DomainEvidence {
    fn tighten(&mut self, bound: u64) {
        self.filter_bound = Some(self.filter_bound.map_or(bound, |old| old.min(bound)));
    }

    /// The number of values a SEMI join may count on (DuckDB's `GetSupportedDomainSize`).
    fn supported_domain(self, current: u64) -> Option<u64> {
        match (self.unique, self.filter_bound) {
            (true, bound) => Some(bound.map_or(current, |bound| bound.min(current))),
            (false, bound) => bound,
        }
    }
}

/// The value domain of one output column (DuckDB's `RelationColumnStats`).
#[derive(Clone, Copy, Debug)]
pub struct ColumnStats {
    pub binding: ColumnBinding,
    /// The size of the complete value domain, the denominator of equality joins.
    pub total: DistinctCount,
    /// How many of these values are present.
    pub current: u64,
    pub evidence: DomainEvidence,
}

impl ColumnStats {
    pub fn new(binding: ColumnBinding, domain: DistinctCount) -> Self {
        Self {
            binding,
            total: domain,
            current: domain.count,
            evidence: DomainEvidence::default(),
        }
    }

    /// DuckDB's `GetSupportedSemiAntiDomainSize`.
    pub fn supported_domain(&self) -> Option<u64> {
        self.evidence.supported_domain(self.current)
    }

    /// The same domain at another binding, without the evidence, which does not hold for
    /// rows a join or a set operation combines.
    fn without_evidence(self, binding: ColumnBinding) -> Self {
        Self {
            binding,
            evidence: DomainEvidence::default(),
            ..self
        }
    }

    /// A filter leaves at most `bound` values of the column.
    fn tighten(&mut self, bound: u64) {
        let bound = bound.min(self.total.count);
        self.current = self.current.min(bound);
        self.evidence.tighten(bound);
    }
}

/// The estimates of one operator's output (DuckDB's `RelationStats`), a column for each of
/// its bindings. Operators without an estimate have none.
#[derive(Clone, Debug)]
pub struct RelationStats {
    pub columns: Vec<ColumnStats>,
    pub cardinality: u64,
    /// The fraction of rows kept since the scan, aggregation or DISTINCT they come from.
    pub row_retention: f64,
}

impl Default for RelationStats {
    /// What DuckDB assumes of an input without statistics.
    fn default() -> Self {
        Self::new(1)
    }
}

impl RelationStats {
    pub const fn new(cardinality: u64) -> Self {
        Self {
            columns: Vec::new(),
            cardinality,
            row_retention: 1.0,
        }
    }

    /// Every column as distinct as `distinct`, an estimate from the number of rows.
    pub fn uniform(bindings: Vec<ColumnBinding>, cardinality: u64, distinct: u64) -> Self {
        Self {
            columns: bindings
                .into_iter()
                .map(|binding| ColumnStats::new(binding, DistinctCount::fallback(distinct)))
                .collect(),
            ..Self::new(cardinality)
        }
    }

    pub fn position(&self, binding: ColumnBinding) -> Option<usize> {
        self.columns.iter().position(|column| column.binding == binding)
    }

    /// DuckDB's `GetColumnStats`.
    pub fn column(&self, binding: ColumnBinding) -> Option<&ColumnStats> {
        self.columns.iter().find(|column| column.binding == binding)
    }

    fn matches_bindings(&self, bindings: &[ColumnBinding]) -> bool {
        self.columns
            .iter()
            .map(|column| &column.binding)
            .eq(bindings.iter())
    }

    /// No column has more values than there are rows (`CapCurrentDomainsToCardinality`).
    pub fn cap_current_domains(&mut self) {
        for column in &mut self.columns {
            column.current = column.current.min(self.cardinality);
        }
    }

    /// Keeps `rows` of the rows, chosen independently of their values (DuckDB's
    /// `ApplyCardinality`).
    pub fn apply_cardinality(&mut self, rows: u64) {
        let input = self.cardinality;
        for column in &mut self.columns {
            column.current = estimate::retained_domain(column.current, input, rows).min(column.total.count);
        }
        if rows < input {
            self.row_retention *= rows as f64 / input as f64;
        }
        self.cardinality = rows;
    }

    /// The statistics of an operator that outputs some of these columns (DuckDB's
    /// `ProjectOutputStats`).
    pub fn project(&self, bindings: &[ColumnBinding]) -> Option<Self> {
        if self.matches_bindings(bindings) {
            return Some(self.clone());
        }
        let relations = [self];
        let lookup = ColumnLookup::new(&relations);
        Some(Self {
            columns: bindings
                .iter()
                .map(|&binding| lookup.find(binding).copied())
                .collect::<Option<_>>()?,
            ..*self
        })
    }

    /// The statistics under the bindings of an operator that outputs the same columns in the
    /// same order (DuckDB's `RebindOutputStats`).
    pub fn rebind(&self, bindings: &[ColumnBinding]) -> Option<Self> {
        if self.columns.len() != bindings.len() {
            return None;
        }
        let mut result = self.clone();
        for (column, &binding) in result.columns.iter_mut().zip(bindings) {
            column.binding = binding;
        }
        Some(result)
    }
}

/// Finds columns by binding (DuckDB's `RelationColumnStatsLookup`); the first column with a
/// binding wins.
pub struct ColumnLookup<'a, 'b> {
    relations: &'b [&'a RelationStats],
    index: OnceCell<HashMap<ColumnBinding, &'a ColumnStats>>,
}

impl<'a, 'b> ColumnLookup<'a, 'b> {
    /// Up to this many columns are searched faster than hashed.
    const MAX_SCANNED_COLUMNS: usize = 16;

    pub fn new(relations: &'b [&'a RelationStats]) -> Self {
        Self {
            relations,
            index: OnceCell::new(),
        }
    }

    fn columns(&self) -> impl Iterator<Item = &'a ColumnStats> + '_ {
        self.relations.iter().flat_map(|stats| &stats.columns)
    }

    pub fn find(&self, binding: ColumnBinding) -> Option<&'a ColumnStats> {
        let count: usize = self.relations.iter().map(|stats| stats.columns.len()).sum();
        if count <= Self::MAX_SCANNED_COLUMNS {
            return self.columns().find(|column| column.binding == binding);
        }
        let index = self.index.get_or_init(|| {
            let mut index = HashMap::with_capacity(count);
            for column in self.columns() {
                index.entry(column.binding).or_insert(column);
            }
            index
        });
        index.get(&binding).copied()
    }
}

/// The statistics of `op` from those of an operator below it that outputs the same columns.
fn project_child(child: &RelationStats, op: &LogicalOperator) -> Option<RelationStats> {
    child.project(&op.column_bindings())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn domain_selection_respects_precision_and_caps_fallbacks() {
        let span = DistinctCount {
            count: 25,
            source: DomainSource::MinMax,
        };
        let observed = DistinctCount::observed(14);
        let large = DistinctCount::fallback(1100);
        let small = DistinctCount::fallback(500);
        for (a, b, expected) in [
            (large, small, small),
            (large, span, span),
            (span, observed, observed),
            (observed, DistinctCount::observed(2), observed),
        ] {
            assert_eq!(a.combine(b), expected);
            assert_eq!(b.combine(a), expected);
        }
    }

    #[test]
    fn evidence_combines_uniqueness_with_the_tightest_filter() {
        let mut evidence = DomainEvidence::default();
        assert_eq!(evidence.supported_domain(100), None);
        evidence.tighten(30);
        evidence.tighten(40);
        assert_eq!(evidence.supported_domain(100), Some(30));
        evidence.unique = true;
        assert_eq!(evidence.supported_domain(20), Some(20));
        assert_eq!(evidence.supported_domain(100), Some(30));
    }

    #[test]
    fn wide_relations_find_the_first_column_of_a_binding() {
        let mut stats = RelationStats::new(10);
        for column in 0..40 {
            stats.columns.push(ColumnStats::new(
                ColumnBinding::new(1, column % 20),
                DistinctCount::observed(column),
            ));
        }
        let relations = [&stats];
        let lookup = ColumnLookup::new(&relations);
        assert_eq!(
            lookup.find(ColumnBinding::new(1, 19)).map(|c| c.total.count),
            Some(19)
        );
        assert!(lookup.find(ColumnBinding::new(2, 0)).is_none());
    }
}
