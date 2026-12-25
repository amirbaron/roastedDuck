//! Evaluate a join filter in the key's type. A failing CAST must survive
//! the scan so the original query still raises the conversion error. A
//! `TRY_CAST` can turn a non-NULL stored value into a matching NULL.

use roastedduck_common::{ByteString, Result, byte_format};
use roastedduck_function::cast::CastParameters;
use roastedduck_planner::operator::{JoinFilterTarget, RuntimeFilterCast};
use roastedduck_storage::TableFilter;
use roastedduck_storage::table_filter::ExpressionFilter;
use roastedduck_types::compare::CompareOp;
use roastedduck_types::{LogicalType, Vector};
use std::sync::Arc;

#[derive(Debug)]
struct KeyFilter {
    casts: Vec<RuntimeFilterCast>,
    predicate: TableFilter,
    lookup: bool,
    /// Successful round trips through integral casts preserve the value.
    /// Still check the cast for failures before dropping an input row.
    stored_key: bool,
    retain_nulls: bool,
    null_safe: bool,
}

impl ExpressionFilter for KeyFilter {
    fn select(&self, vector: &Vector, count: usize, sel: &mut Vec<u32>) -> Result<()> {
        if sel.is_empty() {
            return Ok(());
        }
        let mut input = vector.clone();
        for step in &self.casts {
            let mut output = Vector::flat(step.target.clone(), count);
            step.function
                .execute(&input, &mut output, count, &mut CastParameters::try_cast())?;
            input = output;
        }
        if !self.retain_nulls {
            return self.predicate.select(&input, count, sel);
        }
        let key = if self.stored_key { vector } else { &input };
        if input.validity().is_all_valid() {
            return self.predicate.select(key, count, sel);
        }
        // Preserve the incoming selection, including its order. Nulls are
        // tested after all casts, in the same coordinate space as the key.
        let mut matched = sel.clone();
        self.predicate.select(key, count, &mut matched)?;
        let mut passed = matched.into_iter().peekable();
        sel.retain(|row| {
            if passed.peek() == Some(row) {
                passed.next();
                true
            } else {
                input.is_null(*row as usize)
            }
        });
        Ok(())
    }

    fn checks_null(&self) -> bool {
        self.retain_nulls
    }

    fn is_bloom_filter(&self) -> bool {
        matches!(&self.predicate, TableFilter::Expression(filter) if filter.is_bloom_filter())
    }

    fn to_sql(&self, column_name: &[u8]) -> ByteString {
        // DuckDB's ExpressionFilter::InternalFunctionToString describes a
        // prefix-range or Bloom lookup by the scanned column. Casts and
        // error preservation belong to the evaluator, not the lookup name.
        if self.lookup {
            return self.predicate.to_explain_string(column_name);
        }
        let mut input = ByteString::from(column_name);
        for step in &self.casts {
            let function = if step.try_cast || step.can_fail {
                "TRY_CAST"
            } else {
                "CAST"
            };
            input = byte_format!("{function}({input} AS {})", step.target);
        }
        let test = match &self.predicate {
            TableFilter::ConstantComparison {
                op: CompareOp::Equal,
                constant,
            } if self.null_safe => {
                byte_format!("({input} IS NOT DISTINCT FROM {})", constant.to_sql_string())
            }
            _ if self.stored_key => self.predicate.to_explain_string(column_name),
            _ => self.predicate.to_explain_string(&input),
        };
        if self.retain_nulls {
            byte_format!("(({input} IS NULL) OR {test})")
        } else {
            test
        }
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

pub(super) fn key_type(target: &JoinFilterTarget) -> &LogicalType {
    target
        .casts
        .as_ref()
        .and_then(|steps| steps.last())
        .map_or(&target.storage_type, |last| &last.target)
}

/// For an infallible conversion, ordinary comparison constants can be cast
/// back to storage values. Bloom and prefix-range lookups always have to
/// use the build-side hash or bit representation.
pub(super) fn comparison_type(target: &JoinFilterTarget) -> &LogicalType {
    if target.null_safe
        || target
            .casts
            .as_ref()
            .is_some_and(|steps| steps.iter().any(|s| s.can_fail))
    {
        key_type(target)
    } else {
        &target.storage_type
    }
}

pub(super) fn wrap(target: &JoinFilterTarget, filter: TableFilter, lookup: bool) -> TableFilter {
    let Some(steps) = &target.casts else { return filter };
    if !target.null_safe && (steps.is_empty() || (!lookup && !steps.iter().any(|s| s.can_fail))) {
        return filter;
    }
    let retain_nulls = target.null_safe || steps.iter().any(|step| step.can_fail && !step.try_cast);
    TableFilter::Expression(Arc::new(KeyFilter {
        casts: steps.clone(),
        stored_key: retain_nulls && !target.null_safe && target.storage_type.is_integral()
            && key_type(target) == &target.storage_type && steps.iter().all(|s|s.target.is_integral()),
        predicate: filter,
        lookup,
        retain_nulls,
        null_safe: target.null_safe,
    }))
}
