//! The two physical components of a `SHREDDED_VECTOR` use the same layout
//! in the storage reader, Parquet reader and expression verifier.

use std::sync::Arc;

use roastedduck_common::Result;
use roastedduck_types::variant::{VariantData, VariantPathComponent};
use roastedduck_types::{LogicalType, LogicalTypeId, SelectionVector, ShreddedVariant, Vector};

use super::{ShreddingAnalysis, primitive_to_variant, reads_as_variant, shred_rows, unshred_rows};

#[derive(Debug)]
struct Shredded {
    // One pool per row. The indices in the typed tree refer to this row only.
    pool: Vector,
    tree: Vector,
    // Generic vector access is infallible. Resolve and validate the pair
    // while errors can still be reported by the originating scan.
    resolved: Vector,
}

/// Construct a vector from DuckDB's unshredded pool and typed tree.
pub fn from_shredded_columns(pool: Vector, tree: Vector, count: usize) -> Result<Vector> {
    let ty = LogicalType::variant();
    let resolved = if reads_as_variant(tree.logical_type()) {
        primitive_to_variant(&tree, count, &ty)?
    } else {
        unshred_rows(&pool, &tree, count, &ty)?
    };
    Ok(Vector::shredded(Arc::new(Shredded { pool, tree, resolved })))
}

/// `DebugShred` derives a schema from row zero and keeps overlay indices at
/// every level. An empty object gives no fields, leaving the full copy intact.
pub fn debug_shred(input: &mut Vector, count: usize) -> Result<()> {
    if count == 0 || input.shredded_data().is_some() || input.is_constant() {
        return Ok(());
    }
    input.flatten(count);
    let mut analysis = ShreddingAnalysis::new();
    if let Some(first) = VariantData::from_vector(input, 0)? {
        analysis.update(&first)?;
    }
    let Some(schema) = analysis.shredded_type_of(0, None, true)? else {
        return Ok(());
    };
    let rows = (0..count)
        .map(|row| VariantData::from_vector(input, row))
        .collect::<Result<Vec<_>>>()?;
    let (pool, tree) = shred_rows(&rows, &schema)?;
    *input = from_shredded_columns(pool, tree, count)?;
    Ok(())
}

impl Shredded {
    /// `TryShreddedExtractRecursive` references only fully typed primitive
    /// fields reached by key. Lists and partially shredded objects use the
    /// resolved layout, where a key may live in either component.
    fn project(&self, path: &[VariantPathComponent]) -> Option<&Vector> {
        if !self.pool.is_constant() || !self.pool.is_null(0) {
            return None;
        }
        let mut node = &self.tree;
        for part in path {
            let VariantPathComponent::Key(key) = part else {
                return None;
            };
            let typed = node.struct_children()?.first()?;
            let field = typed
                .logical_type()
                .struct_children()?
                .iter()
                .position(|(name, _)| name == key)?;
            node = typed.struct_children()?.get(field)?;
        }
        (!node.logical_type().is_nested()).then_some(node)
    }
}

impl ShreddedVariant for Shredded {
    fn resolved(&self) -> &Vector {
        &self.resolved
    }

    fn retained_buffer_bytes(&self) -> usize {
        self.pool.retained_buffer_bytes()
            + self.tree.retained_buffer_bytes()
            + self.resolved.retained_buffer_bytes()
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
            resolved: gather(&self.resolved),
        }))
    }

    fn extract(&self, path: &[VariantPathComponent], count: usize) -> Result<Vector> {
        if let Some(tree) = self.project(path) {
            return from_shredded_columns(self.pool.clone(), tree.clone(), count);
        }
        roastedduck_types::variant_vector::extract(&self.resolved, path, count)
    }

    fn components(&self) -> Option<(&Vector, &Vector)> {
        Some((&self.pool, &self.tree))
    }

    fn primitive(&self) -> Option<&Vector> {
        if self.tree.logical_type().id() != LogicalTypeId::Struct {
            return Some(&self.tree);
        }
        let fields = self.tree.struct_children()?;
        let typed = fields.first()?;
        if typed.logical_type().is_nested() || fields.len() > 1 {
            return None;
        }
        Some(typed)
    }
}
