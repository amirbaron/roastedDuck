//! Collect cast steps as the target finder walks toward a scan. A cast
//! in a lower projection runs before a cast already seen above it.

use roastedduck_ast::ExpressionType;
use roastedduck_function::cast::CastFunctionSet;
use roastedduck_planner::operator::RuntimeFilterCast;
use roastedduck_planner::{Expression, ExpressionKind};
use roastedduck_types::{LogicalType, LogicalTypeId};

use super::{FilterColumn, Search};

#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub(super) enum CastPath {
    #[default]
    Identity,
    Steps(Vec<(LogicalType, bool)>),
    StorageOnly,
}

fn small_integer(ty: &LogicalType) -> bool {
    ty.is_integral() && ty.physical_type().size() <= 8
}

impl FilterColumn {
    pub(super) fn descend(&mut self, mut expression: &Expression, search: Search) -> bool {
        let allow_casts = matches!(search, Search::Scan | Search::Estimate)
            || matches!(search, Search::Order(options) if options.allow_casts);
        loop {
            let ty = &expression.return_type;
            if ty.id() == LogicalTypeId::Interval || (ty.is_nested() && ty.id() != LogicalTypeId::Variant) {
                return false;
            }
            match &expression.kind {
                ExpressionKind::ColumnRef(reference) if reference.depth == 0 => {
                    self.binding = reference.binding;
                    return true;
                }
                ExpressionKind::Function(f)
                    if allow_casts
                        && f.function.name.as_bytes() == b"variant_normalize"
                        && f.children.len() == 1 =>
                {
                    expression = &f.children[0];
                }
                ExpressionKind::Cast(cast) if allow_casts => {
                    let source = &cast.child.return_type;
                    if ty.id() == LogicalTypeId::Variant && small_integer(source) {
                        self.path = CastPath::StorageOnly;
                    } else if small_integer(ty)
                        && (small_integer(source) || source.id() == LogicalTypeId::Variant)
                    {
                        // Walk in reverse evaluation order, reversing just once at the scan.
                        match &mut self.path {
                            CastPath::Identity => {
                                self.path = CastPath::Steps(vec![(ty.clone(), cast.try_cast)]);
                            }
                            CastPath::Steps(steps) => steps.push((ty.clone(), cast.try_cast)),
                            CastPath::StorageOnly => {}
                        }
                    } else {
                        return false;
                    }
                    expression = &cast.child;
                }
                _ => return false,
            }
        }
    }
}

fn signed(ty: &LogicalType) -> bool {
    matches!(
        ty.id(),
        LogicalTypeId::TinyInt
            | LogicalTypeId::SmallInt
            | LogicalTypeId::Integer
            | LogicalTypeId::BigInt
            | LogicalTypeId::HugeInt
    )
}

/// A signed-to-unsigned conversion can fail even when the target is wider.
fn can_fail(source: &LogicalType, target: &LogicalType) -> bool {
    if source == target {
        return false;
    }
    if !source.is_integral() || !target.is_integral() {
        return true;
    }
    let from = source.physical_type().size();
    let to = target.physical_type().size();
    from > to || (signed(source) != signed(target) && (signed(source) || from >= to))
}

/// The smallest and the largest value a scanned column can have.
pub(super) type ValueRange = (i128, i128);

/// Whether every value of `range` has a representation in the integer type `ty`.
fn holds(ty: &LogicalType, (low, high): ValueRange) -> bool {
    if !small_integer(ty) {
        return false;
    }
    let bits = 8 * ty.physical_type().size();
    let (min, max) = if signed(ty) {
        (-(1i128 << (bits - 1)), (1i128 << (bits - 1)) - 1)
    } else {
        (0, (1i128 << bits) - 1)
    };
    min <= low && high <= max
}

impl CastPath {
    /// The casts from the scan's type `storage` to the type of the join key. `range` holds the
    /// values of the column, so that a cast which narrows them safely counts as one that cannot
    /// fail: the filter then compares the stored values without casting them.
    pub(super) fn bind(
        self,
        casts: &CastFunctionSet,
        storage: &LogicalType,
        range: Option<ValueRange>,
        comparison: ExpressionType,
    ) -> Option<Vec<RuntimeFilterCast>> {
        let can_fail = |source: &LogicalType, target: &LogicalType| {
            can_fail(source, target) && !range.is_some_and(|range| holds(target, range))
        };
        let mut steps = match self {
            Self::Identity => return Some(Vec::new()),
            Self::StorageOnly => return None,
            Self::Steps(steps) => steps,
        };
        steps.reverse();
        // Equality can tolerate false positives from a shortened chain.
        // NULL-safe equality needs the NULLs created by every TRY_CAST.
        let mut previous = storage;
        let simplify = comparison == ExpressionType::CompareEqual
            && small_integer(storage)
            && steps.len() > 1
            && steps.iter().all(|(ty, try_cast)| {
                let safe = small_integer(ty)
                    && !casts.has_registered_cast(previous, ty)
                    && (*try_cast || !can_fail(previous, ty));
                previous = ty;
                safe
            });
        if simplify && !casts.has_registered_cast(storage, previous) {
            let target = previous.clone();
            steps.clear();
            if &target != storage {
                steps.push((target, true));
            }
        }
        let mut source = storage.clone();
        let mut result = Vec::new();
        for (target, try_cast) in steps {
            if target == source {
                continue;
            }
            if casts.has_registered_cast(&source, &target) {
                return None;
            }
            let function = casts.get_cast_function(&source, &target).ok()?;
            if function.is_null_cast() {
                return None;
            }
            let can_fail = can_fail(&source, &target);
            source = target.clone();
            result.push(RuntimeFilterCast {
                target,
                function,
                try_cast,
                can_fail,
            });
        }
        Some(result)
    }
}
