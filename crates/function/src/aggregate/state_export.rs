//! DuckDB 2.0.1's aggregate state export model (`aggregate_state_layout.hpp`,
//! `aggregate_state_serialization.cpp`): an exportable aggregate describes its state as a
//! logical type (`get_state_type`) and converts states to and from values of that type.
//!
//! In C++ the conversion walks byte offsets of the state structs (`AggregateStateField`).
//! The Rust states have their own layout, so each aggregate converts its state to the value
//! C++ exports field by field ([`ExportableState`]); the logical contract is the same:
//!
//! - an `OptionalStateType<T>` field is NULL while the state has not seen a value, and a
//!   NULL in the input leaves it unset;
//! - other fields that are NULL in the input are not written: the state keeps its
//!   initialised value (`DeserializeField` skips invalid rows);
//! - a NULL state row imports as the empty (initialised) state.

use std::collections::BTreeMap;

use roastedduck_common::{Error, Result};
use roastedduck_types::{LogicalType, Value};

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

/// A state that converts to and from the value DuckDB 2.0.1 exports for it.
pub trait ExportableState {
    /// The logical type of the exported state (`get_state_type`).
    fn state_type(input: &StateTypeInput<'_>) -> LogicalType;

    /// The state as a value of `ty` (`SerializeStates`); NULL for an unset optional state.
    fn export(&self, ty: &LogicalType) -> Result<Value>;

    /// Loads a non-NULL value of `ty` into an initialised state (`DeserializeStates`);
    /// NULL fields keep the state's initial values.
    fn import(&mut self, value: &Value, ty: &LogicalType) -> Result<()>;
}

/// A primitive value of a state field (DuckDB's `PrimitiveToLogicalType` types and the
/// `StateTypedValue` payloads): converts between the stored native value and a `Value`
/// of the field's logical type.
pub trait StateScalar: Copy {
    /// The logical type of a field holding `Self` (`PrimitiveToLogicalType<T>`).
    fn primitive_type() -> LogicalType;
    /// A value of type `ty` (whose physical type stores `Self`).
    fn to_value(self, ty: &LogicalType) -> Value;
    /// The stored value of a non-NULL `value`.
    fn from_value(value: &Value) -> Result<Self>;
}

macro_rules! state_scalar {
    ($($ty:ty => $make:ident, $get:ident, $logical:expr;)*) => {$(
        impl StateScalar for $ty {
            fn primitive_type() -> LogicalType {
                $logical
            }
            fn to_value(self, ty: &LogicalType) -> Value {
                Value::$make(self).reinterpret(ty.clone())
            }
            fn from_value(value: &Value) -> Result<Self> {
                value.$get().ok_or_else(|| {
                    Error::internal(format!(
                        "aggregate state field of type {} holds another type",
                        value.logical_type()
                    ))
                })
            }
        }
    )*};
}

state_scalar! {
    bool => boolean, as_bool, LogicalType::BOOLEAN;
    i8 => tinyint, as_i8, LogicalType::TINYINT;
    i16 => smallint, as_i16, LogicalType::SMALLINT;
    i32 => integer, as_i32, LogicalType::INTEGER;
    i64 => bigint, as_i64, LogicalType::BIGINT;
    i128 => hugeint, as_i128, LogicalType::HUGEINT;
    u8 => utinyint, as_u8, LogicalType::UTINYINT;
    u16 => usmallint, as_u16, LogicalType::USMALLINT;
    u32 => uinteger, as_u32, LogicalType::UINTEGER;
    u64 => ubigint, as_u64, LogicalType::UBIGINT;
    u128 => uhugeint, as_u128, LogicalType::UHUGEINT;
    f32 => float, as_f32, LogicalType::FLOAT;
    f64 => double, as_f64, LogicalType::DOUBLE;
    roastedduck_types::Interval => interval, as_interval, LogicalType::INTERVAL;
}

/// Helpers to read fields of an exported state.
pub mod fields {
    use roastedduck_common::{Error, Result};
    use roastedduck_types::{LogicalType, Value};

    /// The child values of a STRUCT state value.
    pub fn children(value: &Value) -> Result<&[Value]> {
        value
            .children()
            .ok_or_else(|| Error::internal("aggregate state value is not a STRUCT"))
    }

    /// The non-NULL field `index` of a STRUCT state value, cast to `ty` when its type
    /// differs.
    pub fn get(value: &Value, index: usize) -> Option<&Value> {
        value.children()?.get(index).filter(|field| !field.is_null())
    }

    /// The child types of a STRUCT state type.
    pub fn types(ty: &LogicalType) -> Vec<LogicalType> {
        ty.struct_children()
            .unwrap_or_default()
            .iter()
            .map(|(_, child)| child.clone())
            .collect()
    }

    /// A STRUCT value with the field names of `ty` and the given children.
    pub fn make(ty: &LogicalType, children: Vec<Value>) -> Value {
        Value::from_children(ty.clone(), children)
    }

    /// `value` as `u64` (UBIGINT fields).
    pub fn u64_of(value: &Value) -> Result<u64> {
        value
            .as_u64()
            .ok_or_else(|| Error::internal("aggregate state field is not a UBIGINT"))
    }

    /// `value` as `i64` (BIGINT fields).
    pub fn i64_of(value: &Value) -> Result<i64> {
        value
            .as_i64()
            .ok_or_else(|| Error::internal("aggregate state field is not a BIGINT"))
    }

    /// `value` as `f64` (DOUBLE fields).
    pub fn f64_of(value: &Value) -> Result<f64> {
        value
            .as_f64()
            .ok_or_else(|| Error::internal("aggregate state field is not a DOUBLE"))
    }

    /// `value` as `i128` (HUGEINT fields).
    pub fn i128_of(value: &Value) -> Result<i128> {
        value
            .as_i128()
            .ok_or_else(|| Error::internal("aggregate state field is not a HUGEINT"))
    }
}
