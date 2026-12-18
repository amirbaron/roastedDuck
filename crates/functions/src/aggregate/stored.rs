//! Owned copies of input values kept in aggregate states, and their ordering (DuckDB's
//! `MinMaxFixedValue`, `MinMaxStringValue`, `MinMaxFallbackValue` and
//! `sort_key_helpers.hpp`).
//!
//! Fixed-width values are stored as themselves, strings as owned bytes, and every other
//! type (LIST, STRUCT, ARRAY, ...) as its normalized sort key, which orders like the value
//! and decodes back into it.

use std::cmp::Ordering;
use std::marker::PhantomData;

use roastedduck_common::Result;
use roastedduck_row::sort::{
    NullOrder, OrderModifiers, OrderType, SortKeyBuffer, create_sort_keys, decode_sort_key,
};
use roastedduck_types::compare::SqlOrd;
use roastedduck_types::{Interval, LogicalType, NativeType, StringT, Unified, Value, Vector};

/// The SQL order of a fixed-width type (DuckDB's `LessThan`/`GreaterThan` operators).
pub(crate) trait FixedOrd: NativeType {
    fn sql_cmp(self, other: Self) -> Ordering;

    #[inline]
    fn sql_less(self, other: Self) -> bool {
        self.sql_cmp(other) == Ordering::Less
    }

    /// The type's own `operator<` (what `std::lower_bound` and `std::sort` use): the SQL
    /// order, except for floats, where NaN is unordered and `-0.0 < 0.0` is false.
    #[inline]
    fn raw_less(self, other: Self) -> bool {
        self.sql_less(other)
    }

    /// The type's own `operator==`: for floats, NaN equals nothing.
    #[inline]
    fn raw_eq(self, other: Self) -> bool {
        self.sql_cmp(other) == Ordering::Equal
    }
}

macro_rules! fixed_ord_float {
    ($($ty:ty),*) => {$(
        impl FixedOrd for $ty {
            #[inline]
            fn sql_cmp(self, other: Self) -> Ordering {
                if self.sql_gt(other) {
                    Ordering::Greater
                } else if other.sql_gt(self) {
                    Ordering::Less
                } else {
                    Ordering::Equal
                }
            }

            #[inline]
            fn sql_less(self, other: Self) -> bool {
                other.sql_gt(self)
            }

            #[inline]
            fn raw_less(self, other: Self) -> bool {
                self < other
            }

            #[inline]
            #[allow(clippy::float_cmp, reason = "C++ operator== on the raw float")]
            fn raw_eq(self, other: Self) -> bool {
                self == other
            }
        }
    )*};
}
fixed_ord_float!(f32, f64);

/// TIME WITH TIME ZONE orders by its normalized time, not by its raw bits (DuckDB's
/// `dtime_tz_t` comparisons on `sort_key()`).
impl FixedOrd for roastedduck_types::TimeTz {
    #[inline]
    fn sql_cmp(self, other: Self) -> Ordering {
        self.sort_key().cmp(&other.sort_key())
    }
}

macro_rules! fixed_ord_sql {
    ($($ty:ty),*) => {$(
        impl FixedOrd for $ty {
            #[inline]
            fn sql_cmp(self, other: Self) -> Ordering {
                if self.sql_gt(other) {
                    Ordering::Greater
                } else if other.sql_gt(self) {
                    Ordering::Less
                } else {
                    Ordering::Equal
                }
            }

            #[inline]
            fn sql_less(self, other: Self) -> bool {
                other.sql_gt(self)
            }
        }
    )*};
}
fixed_ord_sql!(bool, i8, i16, i32, i64, i128, u8, u16, u32, u64, u128);

impl FixedOrd for Interval {
    /// Intervals compare after normalisation (DuckDB's `Interval::GreaterThan`).
    fn sql_cmp(self, other: Self) -> Ordering {
        self.normalized_parts().cmp(&other.normalized_parts())
    }
}

/// How an aggregate state stores input values of some physical representation.
pub(crate) trait StoredKind: Send + Sync + 'static {
    /// Whether values are fixed-size (DuckDB's templated states over `T`, as opposed to
    /// the string and sort-key states).
    const FIXED_SIZE: bool = false;

    /// The owned copy kept in a state.
    type Owned: Clone + Default + Send + 'static;
    /// A borrowed input value.
    type Ref<'a>: Copy;
    /// A chunk of input prepared for reading values.
    type Input<'a>;

    /// Prepares the first `count` rows of `vector`.
    fn prepare(vector: &Vector, count: usize) -> Result<Self::Input<'_>>;

    /// The value of row `row`, or `None` if it is NULL.
    fn get<'a>(input: &'a Self::Input<'_>, row: usize) -> Option<Self::Ref<'a>>;

    fn to_owned(value: Self::Ref<'_>) -> Self::Owned;

    /// Overwrites `target` with `value`, reusing its allocation where possible.
    fn assign(target: &mut Self::Owned, value: Self::Ref<'_>) {
        *target = Self::to_owned(value);
    }

    fn borrow(owned: &Self::Owned) -> Self::Ref<'_>;

    /// The order used by MIN/MAX-like aggregates.
    fn cmp(left: Self::Ref<'_>, right: Self::Ref<'_>) -> Ordering;

    /// The C++ type's `operator<`: [`Self::cmp`] except for floats ([`FixedOrd::raw_less`]).
    fn raw_less(left: Self::Ref<'_>, right: Self::Ref<'_>) -> bool {
        Self::cmp(left, right).is_lt()
    }

    /// The C++ type's `operator==`: [`Self::cmp`] except for floats ([`FixedOrd::raw_eq`]).
    fn raw_eq(left: Self::Ref<'_>, right: Self::Ref<'_>) -> bool {
        Self::cmp(left, right).is_eq()
    }

    /// Writes `value` into row `row` of a flat `result`.
    fn write(value: &Self::Owned, result: &mut Vector, row: usize) -> Result<()>;

    /// The stored value as a value of `ty`, the type of the values stored (DuckDB 2.0.1's
    /// state export of a `StateTypedValue`, `StateString` or `StateSortKey` field).
    fn export(value: &Self::Owned, ty: &LogicalType) -> Result<Value>;

    /// The stored form of a non-NULL value of `ty` (the import of such a field).
    fn import(value: &Value, ty: &LogicalType) -> Result<Self::Owned>;
}

/// A stored native value as a value of `ty` (a `StateTypedValue` field: the physical value
/// with the aggregate's logical type). Goes through a vector, so that the value has the
/// canonical payload of `ty` (TIMETZ, ENUM, UUID, ...).
#[allow(clippy::unnecessary_wraps, reason = "the signature of StoredKind::export")]
pub(crate) fn export_native<T: NativeType>(value: T, ty: &LogicalType) -> Result<Value> {
    let mut vector = Vector::flat(ty.clone(), 1);
    vector.values_mut::<T>()[0] = value;
    Ok(vector.get_value(0))
}

/// The native value of a non-NULL `value` whose physical type stores `T`.
pub(crate) fn import_native<T: NativeType>(value: &Value) -> Result<T> {
    Vector::constant(value)?
        .unified::<T>()
        .get(0)
        .ok_or_else(|| roastedduck_common::Error::internal("aggregate state field is NULL"))
}

/// Fixed-width values, stored by value.
pub(crate) struct Fixed<T>(PhantomData<fn() -> T>);

impl<T: FixedOrd> StoredKind for Fixed<T> {
    const FIXED_SIZE: bool = true;

    type Owned = T;
    type Ref<'a> = T;
    type Input<'a> = Unified<'a, T>;

    fn prepare(vector: &Vector, _: usize) -> Result<Unified<'_, T>> {
        Ok(vector.unified::<T>())
    }

    #[inline]
    fn get(input: &Unified<'_, T>, row: usize) -> Option<T> {
        input.get(row)
    }

    #[inline]
    fn to_owned(value: T) -> T {
        value
    }

    #[inline]
    fn borrow(owned: &T) -> T {
        *owned
    }

    #[inline]
    fn cmp(left: T, right: T) -> Ordering {
        left.sql_cmp(right)
    }

    #[inline]
    fn raw_less(left: T, right: T) -> bool {
        left.raw_less(right)
    }

    #[inline]
    fn raw_eq(left: T, right: T) -> bool {
        left.raw_eq(right)
    }

    fn write(value: &T, result: &mut Vector, row: usize) -> Result<()> {
        result.values_mut::<T>()[row] = *value;
        Ok(())
    }

    fn export(value: &T, ty: &LogicalType) -> Result<Value> {
        export_native(*value, ty)
    }

    fn import(value: &Value, _: &LogicalType) -> Result<T> {
        import_native(value)
    }
}

/// VARCHAR/BLOB/BIT values, stored as owned bytes and compared byte-wise.
pub(crate) struct Bytes;

/// A string column prepared for reading.
pub(crate) struct StringInput<'a> {
    vector: &'a Vector,
    values: Unified<'a, StringT>,
}

impl StoredKind for Bytes {
    type Owned = Vec<u8>;
    type Ref<'a> = &'a [u8];
    type Input<'a> = StringInput<'a>;

    fn prepare(vector: &Vector, _: usize) -> Result<StringInput<'_>> {
        Ok(StringInput {
            vector,
            values: vector.unified::<StringT>(),
        })
    }

    #[inline]
    fn get<'a>(input: &'a StringInput<'_>, row: usize) -> Option<&'a [u8]> {
        let slot = input.values.slot(row);
        input
            .values
            .validity
            .is_valid(slot)
            .then(|| input.vector.string_value(&input.values.values[slot]))
    }

    fn to_owned(value: &[u8]) -> Vec<u8> {
        value.to_vec()
    }

    fn assign(target: &mut Vec<u8>, value: &[u8]) {
        target.clear();
        target.extend_from_slice(value);
    }

    fn borrow(owned: &Vec<u8>) -> &[u8] {
        owned
    }

    #[inline]
    fn cmp(left: &[u8], right: &[u8]) -> Ordering {
        left.cmp(right)
    }

    fn write(value: &Vec<u8>, result: &mut Vector, row: usize) -> Result<()> {
        let string = result.add_string(value);
        result.values_mut::<StringT>()[row] = string;
        Ok(())
    }

    fn export(value: &Vec<u8>, ty: &LogicalType) -> Result<Value> {
        Ok(Value::bytes(ty.clone(), value))
    }

    fn import(value: &Value, _: &LogicalType) -> Result<Vec<u8>> {
        value
            .as_bytes()
            .map(<[u8]>::to_vec)
            .ok_or_else(|| roastedduck_common::Error::internal("aggregate state string field is not a string"))
    }
}

/// Any other type, stored as its normalized sort key (`DESC` keys order descending).
pub(crate) struct SortKey<const DESC: bool>;

impl<const DESC: bool> SortKey<DESC> {
    pub(crate) const MODIFIERS: OrderModifiers = OrderModifiers::new(
        if DESC {
            OrderType::Descending
        } else {
            OrderType::Ascending
        },
        NullOrder::NullsLast,
    );
}

/// Sort keys of a chunk plus the validity of its rows.
pub(crate) struct KeyInput<'a> {
    vector: &'a Vector,
    keys: SortKeyBuffer,
}

impl<const DESC: bool> StoredKind for SortKey<DESC> {
    type Owned = Vec<u8>;
    type Ref<'a> = &'a [u8];
    type Input<'a> = KeyInput<'a>;

    fn prepare(vector: &Vector, count: usize) -> Result<KeyInput<'_>> {
        let keys = create_sort_keys(&[vector], &[Self::MODIFIERS], count)?;
        Ok(KeyInput { vector, keys })
    }

    #[inline]
    fn get<'a>(input: &'a KeyInput<'_>, row: usize) -> Option<&'a [u8]> {
        (!input.vector.is_null(row)).then(|| input.keys.key(row))
    }

    fn to_owned(value: &[u8]) -> Vec<u8> {
        value.to_vec()
    }

    fn assign(target: &mut Vec<u8>, value: &[u8]) {
        target.clear();
        target.extend_from_slice(value);
    }

    fn borrow(owned: &Vec<u8>) -> &[u8] {
        owned
    }

    #[inline]
    fn cmp(left: &[u8], right: &[u8]) -> Ordering {
        left.cmp(right)
    }

    fn write(value: &Vec<u8>, result: &mut Vector, row: usize) -> Result<()> {
        decode_sort_key(value, std::slice::from_mut(result), row, &[Self::MODIFIERS]).map(|_| ())
    }

    // `StateSortKey`: exported decoded (`CreateSortKeyHelpers::DecodeSortKey`), imported
    // encoded again (`CreateSortKey`).
    fn export(value: &Vec<u8>, ty: &LogicalType) -> Result<Value> {
        let mut vector = Vector::flat(ty.clone(), 1);
        Self::write(value, &mut vector, 0)?;
        Ok(vector.get_value(0))
    }

    fn import(value: &Value, _: &LogicalType) -> Result<Vec<u8>> {
        let vector = Vector::constant(value)?;
        let keys = create_sort_keys(&[&vector], &[Self::MODIFIERS], 1)?;
        Ok(keys.key(0).to_vec())
    }
}

/// Dispatches `$body` with `$K` bound to the [`StoredKind`] for values of `$ty`; `$desc`
/// selects descending sort keys for types stored as keys.
macro_rules! with_stored_kind {
    ($ty:expr, $desc:literal, $K:ident => $body:expr) => {{
        use crate::aggregate::stored::{Bytes, Fixed, SortKey};
        use roastedduck_types::PhysicalType as P;
        match $ty.physical_type() {
            P::Varchar => {
                type $K = Bytes;
                $body
            }
            P::Interval => {
                type $K = Fixed<roastedduck_types::Interval>;
                $body
            }
            P::List | P::Struct | P::Array | P::Invalid | P::Unknown | P::Bit => {
                type $K = SortKey<$desc>;
                $body
            }
            physical => crate::dispatch::with_numeric_type!(physical, T => {
                type $K = Fixed<T>;
                $body
            }, _ => {
                type $K = SortKey<$desc>;
                $body
            }),
        }
    }};
}

pub(crate) use with_stored_kind;

/// A stored value ordered by its kind's SQL order, usable as a map key (DuckDB keys
/// `std::map`s with the type's `operator<`).
pub(crate) struct OrdKey<K: StoredKind>(pub(crate) K::Owned);

impl<K: StoredKind> Clone for OrdKey<K> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<K: StoredKind> PartialEq for OrdKey<K> {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl<K: StoredKind> Eq for OrdKey<K> {}

impl<K: StoredKind> PartialOrd for OrdKey<K> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl<K: StoredKind> Ord for OrdKey<K> {
    fn cmp(&self, other: &Self) -> Ordering {
        K::cmp(K::borrow(&self.0), K::borrow(&other.0))
    }
}
