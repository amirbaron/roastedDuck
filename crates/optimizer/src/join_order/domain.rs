//! The value domains that predicates compare (DuckDB's `RelationsSetToStats`).

use super::join_model::JoinModel;
use super::predicate::RelationColumn;
use crate::relation_statistics::{DistinctCount, DomainSource, RelationStats};

/// Columns with a common domain and the predicates on it.
#[derive(Debug)]
pub struct Domain {
    columns: Vec<RelationColumn>,
    estimate: DistinctCount,
    pub predicates: Vec<usize>,
}

impl Domain {
    fn new(
        columns: Vec<RelationColumn>,
        predicates: Vec<usize>,
        relations: &[&RelationStats],
    ) -> Option<Self> {
        let estimate = columns
            .iter()
            .map(|column| relations[column.relation].columns[column.column].total)
            .reduce(DistinctCount::combine)?;
        Some(Self {
            columns,
            estimate,
            predicates,
        })
    }

    /// The number of values as a divisor.
    pub fn distinct_count(&self) -> f64 {
        self.estimate.count.max(1) as f64
    }

    pub const fn is_observed(&self) -> bool {
        matches!(self.estimate.source, DomainSource::Observed)
    }

    /// If filters bound the values of every column of a class of equal ones, only as many
    /// can meet (`RestrictFilterDomains`). Without a known domain, the rows the filters keep
    /// are only guessed, and the bound would not match them.
    fn restrict_to_filters(&mut self, relations: &[&RelationStats]) {
        let bound = self
            .columns
            .iter()
            .map(|column| {
                let column = &relations[column.relation].columns[column.column];
                column
                    .evidence
                    .filter_bound
                    .filter(|_| column.total.source != DomainSource::Cardinality)
            })
            .try_fold(0, |bound: u64, column| Some(bound.max(column?)));
        if let Some(bound) = bound {
            self.estimate.count = self.estimate.count.min(bound);
        }
    }
}

/// The domains of a join tree, the larger ones first, and those that are only compared by
/// other comparisons than equality last, so that they do not take the place of an equality.
pub fn build_domains(model: &JoinModel, relations: &[&RelationStats]) -> Vec<Domain> {
    let mut domains: Vec<(bool, Domain)> = Vec::new();
    for class in &model.equality_classes {
        if let Some(mut domain) = Domain::new(class.columns.clone(), class.predicates.clone(), relations) {
            domain.restrict_to_filters(relations);
            domains.push((false, domain));
        }
    }
    for (index, predicate) in model.predicates.iter().enumerate() {
        if !predicate.has_own_domain() {
            continue;
        }
        let mut columns: Vec<_> = predicate.columns.into_iter().flatten().collect();
        columns.dedup();
        let is_unselective = predicate.is_unselective();
        if let Some(domain) = Domain::new(columns, vec![index], relations) {
            domains.push((is_unselective, domain));
        }
    }
    domains
        .sort_by_key(|(is_unselective, domain)| (*is_unselective, std::cmp::Reverse(domain.estimate.count)));
    domains.into_iter().map(|(_, domain)| domain).collect()
}
