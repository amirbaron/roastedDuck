//! The two physical components of a `SHREDDED_VECTOR` use the same layout
//! in the storage reader, Parquet reader and expression verifier.

use std::sync::Arc;

use roastedduck_common::Result;
use roastedduck_types::variant::VariantPathComponent;
use roastedduck_types::variant_shredding::{typed_vector, unshred_vector};
use roastedduck_types::variant_vector::{self, VariantVectorView};
use roastedduck_types::{LogicalType, SelectionVector, ShreddedVariant, TypedVariants, Vector};

use super::{ShreddingAnalysis, shred_rows};

#[derive(Debug)]
struct Shredded {
    // One pool per row. The indices in the typed tree refer to this row only.
    pool: Vector,
    tree: Vector,
    values: Values,
}

/// The values of the two components.
#[derive(Debug)]
enum Values {
    /// All of them are typed.
    Typed(TypedVariants),
    // Generic vector access is infallible. Resolve and validate the pair
    // while errors can still be reported by the originating scan.
    Resolved(Vector),
}

/// Construct a vector from DuckDB's unshredded pool and typed tree.
pub fn from_shredded_columns(pool: Vector, tree: Vector, count: usize) -> Result<Vector> {
    let values = match typed_vector(&tree, count) {
        Some(typed) => Values::Typed(TypedVariants::new(typed, count)?),
        None => Values::Resolved(unshred_vector(&pool, &tree, count, &LogicalType::variant())?),
    };
    Ok(Vector::shredded(Arc::new(Shredded { pool, tree, values })))
}

/// `DebugShred` derives a schema from row zero and keeps overlay indices at
/// every level. An empty object gives no fields, leaving the full copy intact.
pub fn debug_shred(input: &mut Vector, count: usize) -> Result<()> {
    if count == 0 || input.shredded_data().is_some() || input.is_constant() {
        return Ok(());
    }
    input.flatten(count);
    let mut analysis = ShreddingAnalysis::new();
    if let Some(first) = VariantVectorView::new(input)?.row(0) {
        analysis.update(&first)?;
    }
    let Some(schema) = analysis.shredded_type_of(0, None, true)? else {
        return Ok(());
    };
    let (pool, tree) = shred_rows(input, count, &schema)?;
    *input = from_shredded_columns(pool, tree, count)?;
    Ok(())
}

impl ShreddedVariant for Shredded {
    fn resolved(&self) -> &Vector {
        match &self.values {
            Values::Typed(typed) => typed.resolved(),
            Values::Resolved(resolved) => resolved,
        }
    }

    fn retained_buffer_bytes(&self) -> usize {
        let values = match &self.values {
            Values::Typed(typed) => typed.retained_buffer_bytes(),
            Values::Resolved(resolved) => resolved.retained_buffer_bytes(),
        };
        self.pool.retained_buffer_bytes() + self.tree.retained_buffer_bytes() + values
    }

    fn slice(&self, sel: &SelectionVector) -> Vector {
        let gather = |v: &Vector| v.slice(sel).flattened(sel.len());
        Vector::shredded(Arc::new(Self {
            pool: if self.pool.is_constant() {
                self.pool.clone()
            } else {
                gather(&self.pool)
            },
            tree: gather(&self.tree),
            values: match &self.values {
                Values::Typed(typed) => Values::Typed(typed.select(sel)),
                Values::Resolved(resolved) => Values::Resolved(gather(resolved)),
            },
        }))
    }

    fn extract(&self, path: &[VariantPathComponent], count: usize) -> Result<Vector> {
        match &self.values {
            Values::Typed(typed) => typed.extract(path, count),
            Values::Resolved(resolved) => variant_vector::extract(resolved, path, count),
        }
    }

    fn components(&self) -> Option<(&Vector, &Vector)> {
        Some((&self.pool, &self.tree))
    }

    fn primitive(&self) -> Option<&Vector> {
        match &self.values {
            Values::Typed(typed) => typed.primitive(),
            Values::Resolved(_) => None,
        }
    }
}
