//! DuckDB 2.0.1's aggregate state export model (`aggregate_state_layout.hpp`,
//! `aggregate_state_serialization.cpp`): an exportable aggregate describes its state as a
//! logical type (`get_state_type`) and converts states to and from values of that type.
//!
//! In C++ the conversion walks byte offsets of the state structs (`AggregateStateField`),
//! one field of all states at a time. The Rust states have their own layout, so each
//! aggregate names its fields with accessors ([`StateExport::write`], [`StateImport::read`]),
//! which copy one field of all states to or from its vector; the logical contract is the
//! same:
//!
//! - an `OptionalStateType<T>` field is NULL while the state has not seen a value, and a
//!   NULL in the input leaves it unset;
//! - other fields that are NULL in the input are not written: the state keeps its
//!   initialised value (`DeserializeField` skips invalid rows);
//! - a NULL state row imports as the empty (initialised) state.

use std::borrow::Cow;
use std::collections::BTreeMap;

use roastedduck_common::{Error, Result};
use roastedduck_types::{LogicalType, NativeType, Value, Vector, VectorKind};

use super::{StatePtr, state_mut};
use crate::FunctionData;

/// The runtime types of a bound aggregate (DuckDB's `StateLayoutTypeInfo` and
/// `AggregateLayoutInput`), from which a state's logical type is resolved.
#[derive(Clone, Copy, Debug)]
pub struct StateTypeInput<'a> {
    /// The bound function's return type (`StateReturnType`).
    pub return_type: &'a LogicalType,
    /// The bound function's argument types (`StateInputType<INDEX>`).
    pub arguments: &'a [LogicalType],
    /// The bound function's bind data.
    pub bind_data: Option<&'a dyn FunctionData>,
}

/// DuckDB's `AggregateStateLayout`, without the byte offsets: the logical type of an
/// exported state and the constant parameters its function must be re-bound with.
#[derive(Clone, Debug, PartialEq)]
pub struct StateLayout {
    /// The type of an exported state (a STRUCT, a primitive or a LIST).
    pub ty: LogicalType,
    /// Constant values for arguments that must be re-bound with a specific constant
    /// rather than only their type (e.g. `string_agg`'s separator), by argument index.
    pub constant_parameters: BTreeMap<usize, Value>,
}

impl StateLayout {
    /// A layout without constant parameters.
    pub fn new(ty: LogicalType) -> Self {
        Self {
            ty,
            constant_parameters: BTreeMap::new(),
        }
    }
}

/// The error of an aggregate whose state was asked for an export it does not support.
pub(crate) fn no_state_export() -> Error {
    Error::internal("aggregate state export called on an aggregate without a state type")
}

/// A state that converts to and from the values DuckDB 2.0.1 exports for it.
pub trait ExportableState: Sized {
    /// The logical type of the exported state (`get_state_type`).
    fn state_type(input: &StateTypeInput<'_>) -> LogicalType;

    /// Writes the states as values of the state type into `result` (`SerializeField`); an
    /// unset optional state is NULL.
    fn export(states: &StateExport<'_, Self>, result: &mut Vector) -> Result<()>;

    /// Loads values of the state type into initialised states (`DeserializeField`); NULL
    /// fields keep the state's initial values.
    fn import(states: &mut StateImport<'_, Self>, values: &Vector) -> Result<()>;
}

/// A primitive field of a state.
pub trait StateScalar: NativeType {
    /// The logical type of a field holding `Self` (`PrimitiveToLogicalType<T>`).
    const LOGICAL_TYPE: LogicalType;
}

macro_rules! state_scalar {
    ($($ty:ty => $logical:expr;)*) => {$(
        impl StateScalar for $ty {
            const LOGICAL_TYPE: LogicalType = $logical;
        }
    )*};
}

state_scalar! {
    bool => LogicalType::BOOLEAN;
    i8 => LogicalType::TINYINT;
    i16 => LogicalType::SMALLINT;
    i32 => LogicalType::INTEGER;
    i64 => LogicalType::BIGINT;
    i128 => LogicalType::HUGEINT;
    u8 => LogicalType::UTINYINT;
    u16 => LogicalType::USMALLINT;
    u32 => LogicalType::UINTEGER;
    u64 => LogicalType::UBIGINT;
    u128 => LogicalType::UHUGEINT;
    f32 => LogicalType::FLOAT;
    f64 => LogicalType::DOUBLE;
    roastedduck_types::Interval => LogicalType::INTERVAL;
}

/// States to export: `states[i]` goes to row `offset + i` of the result, a flat vector whose
/// rows are valid.
#[derive(Debug)]
pub struct StateExport<'a, S> {
    states: Vec<&'a S>,
    offset: usize,
}

impl<'a, S> StateExport<'a, S> {
    /// # Safety
    /// Every pointer must reference an initialised `S` that nothing writes to while the
    /// returned value is alive.
    pub(crate) unsafe fn new(states: &'a [StatePtr], offset: usize) -> Self {
        Self {
            states: states
                .iter()
                // SAFETY: guaranteed by the caller.
                .map(|state| unsafe { &*state.as_ptr().cast::<S>() })
                .collect(),
            offset,
        }
    }

    /// The states with their result rows.
    pub fn iter(&self) -> impl Iterator<Item = (usize, &'a S)> + '_ {
        (self.offset..).zip(self.states.iter().copied())
    }

    /// A field that is itself a state (a nested STRUCT field).
    pub fn field<F>(&self, field: impl Fn(&'a S) -> &'a F) -> StateExport<'a, F> {
        StateExport {
            states: self.states.iter().map(|&state| field(state)).collect(),
            offset: self.offset,
        }
    }

    /// Writes a primitive field into `result` (`StoreOp`).
    pub fn write<T: NativeType>(&self, result: &mut Vector, value: impl Fn(&S) -> T) {
        let slots = &mut result.values_mut::<T>()[self.offset..];
        for (slot, state) in slots.iter_mut().zip(&self.states) {
            *slot = value(state);
        }
    }

    /// Writes an optional primitive field into `result`: NULL where it is `None`.
    pub fn write_optional<T: NativeType>(&self, result: &mut Vector, value: impl Fn(&S) -> Option<T>) {
        let mut nulls = Vec::new();
        let slots = &mut result.values_mut::<T>()[self.offset..];
        for (row, (slot, state)) in slots.iter_mut().zip(&self.states).enumerate() {
            match value(state) {
                Some(value) => *slot = value,
                None => nulls.push(self.offset + row),
            }
        }
        super::set_nulls(result, &nulls);
    }

    /// Makes the rows of the states that are not set NULL (`OPTIONAL_VALUE` of a STRUCT).
    pub fn null_unless(&self, result: &mut Vector, is_set: impl Fn(&S) -> bool) {
        for (row, state) in self.iter() {
            if !is_set(state) {
                result.set_null(row);
            }
        }
    }

    /// Writes one `Value` per state, for states without a vectorized export.
    pub fn write_values(&self, result: &mut Vector, value: impl Fn(&S) -> Result<Value>) -> Result<()> {
        for (row, state) in self.iter() {
            result.set_value(row, &value(state)?)?;
        }
        Ok(())
    }
}

/// States to import, each with the row its value is in; the states of NULL rows are left out
/// and stay empty.
#[derive(Debug)]
pub struct StateImport<'a, S> {
    states: Vec<(usize, &'a mut S)>,
    /// The number of rows of the imported vectors.
    count: usize,
}

impl<'a, S> StateImport<'a, S> {
    /// The states of the non-NULL rows of `values`, whose row `i` belongs to `states[i]`.
    ///
    /// # Safety
    /// Every pointer must reference a distinct initialised `S` that nothing else accesses
    /// while the returned value is alive.
    pub(crate) unsafe fn new(states: &'a [StatePtr], values: &Vector) -> Self {
        let rows = states
            .iter()
            .enumerate()
            // SAFETY: guaranteed by the caller.
            .map(|(row, &state)| (row, unsafe { state_mut(state) }));
        Self {
            states: non_null_rows(rows, values),
            count: states.len(),
        }
    }

    /// The states with their rows.
    pub fn iter_mut(&mut self) -> impl Iterator<Item = (usize, &mut S)> {
        self.states.iter_mut().map(|(row, state)| (*row, &mut **state))
    }

    /// The number of rows of the imported vectors.
    pub fn count(&self) -> usize {
        self.count
    }

    /// The field vectors of a STRUCT vector, by row.
    pub fn fields<'v>(&self, values: &'v Vector) -> Result<Cow<'v, [Vector]>> {
        let missing = || Error::internal("aggregate state is not a STRUCT");
        if values.kind() == VectorKind::Flat {
            return values.struct_children().map(Cow::Borrowed).ok_or_else(missing);
        }
        let flat = values.flattened(self.count);
        flat.struct_children()
            .map(|fields| Cow::Owned(fields.to_vec()))
            .ok_or_else(missing)
    }

    /// A field that is itself a state, imported from the non-NULL rows of `values`.
    pub fn field<F>(&mut self, values: &Vector, field: impl Fn(&mut S) -> &mut F) -> StateImport<'_, F> {
        let count = self.count;
        StateImport {
            states: non_null_rows(self.iter_mut().map(|(row, state)| (row, field(state))), values),
            count,
        }
    }

    /// Reads a primitive field from the non-NULL rows of `values` (`LoadOp`).
    pub fn read<T: NativeType>(&mut self, values: &Vector, set: impl Fn(&mut S, T)) {
        let values = values.unified::<T>();
        for (row, state) in &mut self.states {
            if let Some(value) = values.get(*row) {
                set(state, value);
            }
        }
    }

    /// Reads one `Value` per state, for states without a vectorized import.
    pub fn read_values(
        &mut self,
        values: &Vector,
        load: impl Fn(&mut S, &Value) -> Result<()>,
    ) -> Result<()> {
        for (row, state) in self.iter_mut() {
            load(state, &values.get_value(row))?;
        }
        Ok(())
    }
}

/// The states whose row of `values` is not NULL.
fn non_null_rows<S>(states: impl Iterator<Item = (usize, S)>, values: &Vector) -> Vec<(usize, S)> {
    let (validity, sel) = (values.validity(), values.sel());
    if validity.is_all_valid() {
        return states.collect();
    }
    states
        .filter(|(row, _)| validity.is_valid(sel.slot(*row)))
        .collect()
}

/// The field vectors of a STRUCT result.
pub fn struct_fields_mut(result: &mut Vector) -> Result<&mut [Vector]> {
    result
        .struct_children_mut()
        .ok_or_else(|| Error::internal("aggregate state result is not a STRUCT"))
}

/// The child types of a STRUCT state type.
pub fn field_types(ty: &LogicalType) -> Vec<LogicalType> {
    ty.struct_children()
        .unwrap_or_default()
        .iter()
        .map(|(_, child)| child.clone())
        .collect()
}
