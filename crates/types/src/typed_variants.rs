//! The shredded VARIANT vectors that casts and scans make: those that refer to a vector of typed
//! values (DuckDB's shredded vectors without leftovers, which `CastToVARIANT` makes of the types
//! it supports), and those with leftovers.

use std::sync::{Arc, OnceLock};

use roastedduck_common::{Error, Result};

use crate::variant::{VariantPathComponent, encode_vector, supports_typed_value};
use crate::{
    LogicalType, LogicalTypeId, PhysicalType, SelectionVector, ShreddedVariant, StringT, Vector, VectorKind,
};

/// The VARIANTs of typed values: scalars, or STRUCTs of them and of such STRUCTs.
///
/// Consumers that know the typed values use them; the VARIANT layout is only made for those that
/// do not.
#[derive(Debug)]
pub struct TypedVariants {
    values: Vector,
    count: usize,
    resolved: OnceLock<Vector>,
}

impl TypedVariants {
    /// Whether values of type `ty` can stand for their VARIANTs (`SupportsShreddedCast`).
    pub fn supports(ty: &LogicalType) -> bool {
        if ty.id() == LogicalTypeId::Struct {
            let fields = ty.struct_children().unwrap_or_default();
            return !fields.is_empty() && fields.iter().all(|(_, field)| Self::supports(field));
        }
        supports_typed_value(ty)
    }

    /// The VARIANTs of the first `count` rows of `values`, whose type is supported.
    pub fn new(values: Vector, count: usize) -> Result<Self> {
        let resolved = OnceLock::new();
        // Making the layout fails for a row of 4 GiB, which must be reported here.
        let rows: Vec<u32> = (0..count as u32).collect();
        if longest_strings(&values, &rows) > u64::from(u32::MAX / 2) {
            resolved
                .set(encode_vector(&values, count)?)
                .map_err(|_| Error::internal("VARIANTs resolved twice"))?;
        }
        Ok(Self {
            values,
            count,
            resolved,
        })
    }

    /// The VARIANTs of the rows `sel`.
    #[must_use]
    pub fn select(&self, sel: &SelectionVector) -> Self {
        Self {
            values: self.values.slice(sel),
            count: sel.len(),
            resolved: self
                .resolved
                .get()
                .map(|vector| vector.slice(sel).flattened(sel.len()).into())
                .unwrap_or_default(),
        }
    }

    /// The vector of the values that the key path `path` leads to, with a NULL for the rows
    /// without one; `None` if they are not scalars or `path` has an index or an unknown key
    /// (`TryShreddedExtractRecursive`).
    fn field(&self, path: &[VariantPathComponent], count: usize) -> Option<Vector> {
        let mut value = &self.values;
        // The slots of the rows in `value`, once they are not the rows themselves.
        let mut slots: Option<Vec<Option<u32>>> = None;
        for part in path {
            let VariantPathComponent::Key(key) = part else {
                return None;
            };
            let fields = value.logical_type().struct_children()?;
            let field = fields.iter().position(|(name, _)| name == key)?;
            if value.kind() != VectorKind::Flat || !value.validity().is_all_valid() || slots.is_some() {
                let rows = slots.unwrap_or_else(|| (0..count as u32).map(Some).collect());
                let slot =
                    |row: u32| (!value.is_null(row as usize)).then(|| value.sel().slot(row as usize) as u32);
                slots = Some(rows.into_iter().map(|row| row.and_then(slot)).collect());
            }
            value = value.struct_children()?.get(field)?;
        }
        if value.logical_type().is_nested() {
            return None;
        }
        Some(match slots {
            Some(slots) => value.select_rows(&slots),
            None => value.clone(),
        })
    }
}

/// The length of the longest string among the rows `rows` of scalars, or the sum of those of the
/// fields of STRUCTs: no row has more string bytes.
fn longest_strings(values: &Vector, rows: &[u32]) -> u64 {
    let sel = values.sel();
    let slots = rows.iter().map(|&row| sel.slot(row as usize));
    match values.logical_type().physical_type() {
        PhysicalType::Varchar => {
            let strings = values.values::<StringT>();
            slots.map(|slot| strings[slot].len() as u64).max().unwrap_or(0)
        }
        PhysicalType::Struct => {
            let slots: Vec<u32> = slots.map(|slot| slot as u32).collect();
            let fields = values.struct_children().unwrap_or_default();
            fields.iter().map(|field| longest_strings(field, &slots)).sum()
        }
        _ => 0,
    }
}

impl ShreddedVariant for TypedVariants {
    fn resolved(&self) -> &Vector {
        self.resolved.get_or_init(|| {
            encode_vector(&self.values, self.count)
                .unwrap_or_else(|error| unreachable!("rows with short strings have VARIANTs: {error}"))
        })
    }

    fn retained_buffer_bytes(&self) -> usize {
        self.values.retained_buffer_bytes() + self.resolved.get().map_or(0, Vector::retained_buffer_bytes)
    }

    fn slice(&self, sel: &SelectionVector) -> Vector {
        Vector::shredded(Arc::new(self.select(sel)))
    }

    fn extract(&self, path: &[VariantPathComponent], count: usize) -> Result<Vector> {
        match self.field(path, count) {
            Some(values) => Ok(Vector::shredded(Arc::new(Self::new(values, count)?))),
            None => crate::variant_vector::extract(self.resolved(), path, count),
        }
    }

    fn primitive(&self) -> Option<&Vector> {
        (!self.values.logical_type().is_nested()).then_some(&self.values)
    }
}

/// VARIANTs that a scan read from typed values and leftovers, merged into the VARIANT layout.
#[derive(Debug)]
pub struct MergedVariants(Vector);

impl MergedVariants {
    /// The VARIANTs of the flat vector `merged`.
    pub fn new(merged: Vector) -> Self {
        Self(merged)
    }
}

impl ShreddedVariant for MergedVariants {
    fn resolved(&self) -> &Vector {
        &self.0
    }

    fn retained_buffer_bytes(&self) -> usize {
        self.0.retained_buffer_bytes()
    }

    fn slice(&self, sel: &SelectionVector) -> Vector {
        Vector::shredded(Arc::new(Self(self.0.slice(sel).flattened(sel.len()))))
    }

    fn extract(&self, path: &[VariantPathComponent], count: usize) -> Result<Vector> {
        crate::variant_vector::extract(&self.0, path, count)
    }

    fn primitive(&self) -> Option<&Vector> {
        None
    }
}
