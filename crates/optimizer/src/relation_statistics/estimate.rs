//! The formulas for groups, retained values and SEMI/ANTI joins (the estimates of DuckDB's
//! `RelationStatisticsHelper`).

use std::ops::Mul;

use roastedduck_ast::JoinType;
use roastedduck_planner::ColumnBinding;

use super::DEFAULT_SELECTIVITY;

/// Several keys are assumed to be this much less diverse than independent ones, per key.
const KEY_CORRELATION: f64 = 0.95;

/// Up to this many rows for each value of the largest key domain, a composite key is assumed
/// to identify the rows of the filtered side.
const MAX_ROWS_TO_DOMAIN_RATIO: f64 = 8.0;

/// The number of distinct values left when `output` of `input` rows are kept independently of
/// their values (DuckDB's `EstimateCurrentDomain`): each value occurs `input / domain` times
/// on average and stays if one of its rows does.
pub fn retained_domain(domain: u64, input: u64, output: u64) -> u64 {
    let count = domain.min(input);
    if count == 0 || output == 0 {
        return 0;
    }
    if output >= input {
        return count;
    }
    let survival = output as f64 / input as f64;
    let multiplicity = input as f64 / count as f64;
    // `ln_1p` and `exp_m1` keep the precision of small fractions.
    let retained = -(multiplicity * (-survival).ln_1p()).exp_m1();
    ((count as f64 * retained).round() as u64)
        .min(count)
        .min(output)
        .max(1)
}

/// The number of groups of keys with these distinct counts (DuckDB's
/// `EstimateDistinctCardinality`).
pub fn group_count(counts: &[u64], input: u64) -> u64 {
    match counts {
        [] => input / 2,
        [count] => (*count).min(input),
        _ if input == 0 => 0,
        _ => {
            let product = counts
                .iter()
                .fold(1.0, |product, &count| product * count.max(1) as f64)
                * KEY_CORRELATION.powf((counts.len() - 1) as f64);
            let fraction = 1.0 - (-(input as f64) / product).exp();
            let estimate = if fraction == 0.0 {
                input as f64
            } else {
                product * fraction
            };
            (estimate.min(input as f64) as u64).max(1)
        }
    }
}

/// The domains of one equality of a SEMI or ANTI join (DuckDB's `SemiAntiJoinDomain`).
#[derive(Clone, Copy, Debug)]
pub struct SemiAntiDomain {
    pub total: u64,
    /// The number of values the filtering side has.
    pub rhs_current: u64,
    pub preserved: ColumnBinding,
    pub rhs: ColumnBinding,
}

/// The rows a SEMI or ANTI join keeps (DuckDB's `SemiAntiJoinCardinalityEstimate`).
#[derive(Clone, Copy, Debug)]
pub struct SemiAntiEstimate {
    pub cardinality: f64,
    /// Whether the estimate follows from the domains of the keys, not from the fallback.
    pub used_domains: bool,
}

const fn is_anti(join_type: JoinType) -> bool {
    matches!(join_type, JoinType::Anti | JoinType::RightAnti)
}

/// The estimate without knowledge of the keys (DuckDB's
/// `EstimateSemiAntiJoinFallbackCardinality`), for row counts and for the scaled
/// cardinalities of the join order optimizer. Fractions are kept, as costs add them up.
pub fn semi_anti_join_fallback<T>(preserved: T, rhs_is_empty: bool, join_type: JoinType) -> T
where
    T: Copy + PartialOrd + Mul<Output = T> + From<f64>,
{
    if rhs_is_empty {
        return if is_anti(join_type) {
            preserved
        } else {
            T::from(0.0)
        };
    }
    let selected = preserved * T::from(DEFAULT_SELECTIVITY);
    let at_least_one = if T::from(1.0) > selected {
        T::from(1.0)
    } else {
        selected
    };
    if preserved < at_least_one {
        preserved
    } else {
        at_least_one
    }
}

/// The rows a SEMI or ANTI join keeps when the domains of its keys are known (DuckDB's
/// `EstimateSemiAntiJoinCardinality`).
pub fn estimate_semi_anti_join(
    preserved_rows: f64,
    rhs_rows: u64,
    rhs_row_retention: f64,
    join_type: JoinType,
    domains: &[SemiAntiDomain],
) -> SemiAntiEstimate {
    if preserved_rows <= 0.0
        || rhs_rows == 0
        || domains.is_empty()
        || domains.iter().any(|domain| domain.total == 0)
    {
        return SemiAntiEstimate {
            cardinality: semi_anti_join_fallback(preserved_rows, rhs_rows == 0, join_type),
            used_domains: false,
        };
    }
    let mut matched = 1.0_f64;
    let mut strongest = 1.0_f64;
    let mut strongest_total = 0;
    let mut maximum_total = 0;
    for domain in domains {
        let fraction = (domain.rhs_current as f64 / domain.total as f64).min(1.0);
        matched *= fraction;
        if fraction < strongest {
            strongest = fraction;
            strongest_total = domain.total;
        }
        maximum_total = maximum_total.max(domain.total);
    }
    let several = |key: fn(&SemiAntiDomain) -> ColumnBinding| {
        domains.iter().any(|domain| key(domain) != key(&domains[0]))
    };
    if several(|domain| domain.preserved) && several(|domain| domain.rhs) {
        // The keys together may identify the rows of the filtering side: then the fraction
        // of its rows that is left bounds the matches, not the product of the fractions.
        let retention = rhs_row_retention.clamp(0.0, 1.0);
        let base_rows = if retention > 0.0 {
            rhs_rows as f64 / retention
        } else {
            rhs_rows as f64
        };
        if base_rows <= maximum_total as f64 * MAX_ROWS_TO_DOMAIN_RATIO && strongest_total as f64 <= base_rows
        {
            matched = matched.max(strongest.min(retention));
        }
    }
    let matched = matched.clamp(0.0, 1.0);
    let selectivity = if is_anti(join_type) {
        1.0 - matched
    } else {
        matched
    };
    SemiAntiEstimate {
        cardinality: (preserved_rows * selectivity)
            .round()
            .max(1.0)
            .min(preserved_rows),
        used_domains: true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeated_keys_survive_a_limit_more_often_than_unique_keys() {
        assert_eq!(retained_domain(100, 1000, 100), 65);
        assert_eq!(retained_domain(1000, 1000, 100), 100);
        assert_eq!(retained_domain(u64::MAX, u64::MAX, 1), 1);
        assert_eq!(retained_domain(500, 1000, 0), 0);
        assert_eq!(retained_domain(0, 0, 100), 0);
        assert_eq!(group_count(&[0], 0), 0);
        assert_eq!(group_count(&[25], 25), 25);
    }

    fn domain(column: u64, total: u64, rhs_current: u64) -> SemiAntiDomain {
        SemiAntiDomain {
            total,
            rhs_current,
            preserved: ColumnBinding::new(1, column),
            rhs: ColumnBinding::new(2, column),
        }
    }

    #[test]
    fn semi_and_anti_joins_share_the_rows() {
        let domains = [domain(0, 100, 25)];
        let semi = estimate_semi_anti_join(1000.0, 25, 0.25, JoinType::Semi, &domains);
        let anti = estimate_semi_anti_join(1000.0, 25, 0.25, JoinType::Anti, &domains);
        assert!(semi.used_domains && anti.used_domains);
        assert_eq!((semi.cardinality, anti.cardinality), (250.0, 750.0));
        let all = [domain(0, 100, 100)];
        let none_left = estimate_semi_anti_join(1000.0, 100, 1.0, JoinType::Anti, &all);
        assert_eq!(none_left.cardinality, 1.0);
        assert_eq!(semi_anti_join_fallback(1000.0, true, JoinType::Anti), 1000.0);
        assert_eq!(semi_anti_join_fallback(1000.0, true, JoinType::Semi), 0.0);
        assert_eq!(semi_anti_join_fallback(3.0, false, JoinType::Semi), 1.0);
        assert_eq!(semi_anti_join_fallback(0.5, false, JoinType::Semi), 0.5);
    }

    #[test]
    fn composite_keys_are_bounded_by_the_rows_left() {
        let domains = [domain(0, 1000, 100), domain(1, 500, 100)];
        let estimate = estimate_semi_anti_join(10_000.0, 100, 0.1, JoinType::Semi, &domains);
        assert_eq!(estimate.cardinality, 1000.0);
    }
}
