//! `approx_quantile(x, q)` (DuckDB's `approximate_quantile.cpp`): quantiles from a
//! t-digest with compression 100. Values are digested as DOUBLE (DECIMALs as their
//! unscaled integers, TIME WITH TIME ZONE as its sort key) and results are cast back,
//! clamping to the type's range.

use std::any::Any;
use std::sync::Arc;

use roastedduck_common::{Error, Result};
use roastedduck_function::aggregate::state_export::struct_fields_mut;
use roastedduck_function::aggregate::{
    Aggregate, AggregateInput, StateExport, StateImport, StateLayout, StateTypeInput, States, Typed,
};
use roastedduck_function::cast::ValueCast;
use roastedduck_function::cast::numeric::TryCastTo;
use roastedduck_function::{AggregateFunction, AggregateFunctionSet, BindInput, FunctionData};
use roastedduck_types::{LogicalType, LogicalTypeId, NativeType, PhysicalType, TimeTz, Value, Vector};

use super::tdigest::TDigest;
use crate::aggregate::nested::list::{append_list, list_parts};

/// The requested quantiles (DuckDB's `ApproximateQuantileBindData`; stored as FLOAT).
#[derive(Debug, PartialEq)]
struct Quantiles(Vec<f32>);

impl FunctionData for Quantiles {
    fn equals(&self, other: &dyn FunctionData) -> bool {
        other
            .as_any()
            .downcast_ref::<Self>()
            .is_some_and(|other| self == other)
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// A value digested as DOUBLE (DuckDB's `ApproxQuantileCoding`).
trait Coding: NativeType + Copy + Send + Sync {
    fn encode(self) -> f64;
    /// The value for a digest result, clamped to the type's range.
    fn decode(value: f64) -> Self;
    /// 2.0.1's type-specific clamping after `decode` (`ApproxQuantileCoding::Decode` with
    /// the result type): TIME within a day, TIMESTAMP within the infinities, DECIMAL within
    /// its width.
    fn adjust(self, _kind: DecodeKind) -> Self {
        self
    }
}

/// How a digest result is clamped to the result type (see [`Coding::adjust`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DecodeKind {
    Plain,
    Time,
    Timestamp,
    /// A DECIMAL of this width: the unscaled range is narrower than the physical one.
    Decimal(u8),
}

impl DecodeKind {
    fn of(ty: &LogicalType) -> Self {
        match ty.id() {
            LogicalTypeId::Time => Self::Time,
            LogicalTypeId::Timestamp | LogicalTypeId::TimestampTz => Self::Timestamp,
            LogicalTypeId::Decimal => Self::Decimal(ty.decimal_properties().map_or(18, |(width, _)| width)),
            _ => Self::Plain,
        }
    }

    /// The unscaled DECIMAL limit `10^width - 1`, if a DECIMAL.
    fn decimal_limit(self) -> Option<i128> {
        match self {
            Self::Decimal(width) => Some(10i128.pow(u32::from(width)) - 1),
            _ => None,
        }
    }
}

macro_rules! numeric_coding {
    ($($ty:ty),*) => {$(
        impl Coding for $ty {
            #[allow(clippy::cast_precision_loss, reason = "Cast::Operation<T, double>")]
            fn encode(self) -> f64 {
                self as f64
            }

            fn decode(value: f64) -> Self {
                match TryCastTo::<$ty>::try_cast_to(value) {
                    Some(result) => result,
                    None if value < 0.0 => <$ty>::MIN,
                    None => <$ty>::MAX,
                }
            }
        }
    )*};
}
numeric_coding!(f32, f64);

macro_rules! integer_coding {
    ($($ty:ty),*) => {$(
        impl Coding for $ty {
            #[allow(clippy::cast_precision_loss, reason = "Cast::Operation<T, double>")]
            fn encode(self) -> f64 {
                self as f64
            }

            fn decode(value: f64) -> Self {
                match TryCastTo::<$ty>::try_cast_to(value) {
                    Some(result) => result,
                    None if value < 0.0 => <$ty>::MIN,
                    None => <$ty>::MAX,
                }
            }

            #[allow(clippy::cast_possible_truncation, reason = "the limit fits the physical type")]
            fn adjust(self, kind: DecodeKind) -> Self {
                match kind.decimal_limit() {
                    Some(limit) => i128::from(self).clamp(-limit, limit) as $ty,
                    None => self,
                }
            }
        }
    )*};
}
integer_coding!(i8, i16, i32, i128);

impl Coding for i64 {
    #[allow(clippy::cast_precision_loss, reason = "Cast::Operation<int64_t, double>")]
    fn encode(self) -> f64 {
        self as f64
    }

    fn decode(value: f64) -> Self {
        match TryCastTo::<i64>::try_cast_to(value) {
            Some(result) => result,
            None if value < 0.0 => i64::MIN,
            None => i64::MAX,
        }
    }

    #[allow(clippy::cast_possible_truncation, reason = "the limit fits BIGINT")]
    fn adjust(self, kind: DecodeKind) -> Self {
        match kind {
            // `Decode<dtime_t>`: within a day.
            DecodeKind::Time => self.clamp(0, roastedduck_types::Interval::MICROS_PER_DAY),
            // `Decode<timestamp_t>`: nothing beyond the infinities.
            DecodeKind::Timestamp => self.max(-i64::MAX),
            DecodeKind::Decimal(_) => {
                let limit = kind.decimal_limit().unwrap_or(i128::MAX);
                i128::from(self).clamp(-limit, limit) as i64
            }
            DecodeKind::Plain => self,
        }
    }
}

impl Coding for TimeTz {
    #[allow(clippy::cast_precision_loss, reason = "Cast::Operation<uint64_t, double>")]
    fn encode(self) -> f64 {
        self.sort_key() as f64
    }

    // 2.0.1: the offset bits of an interpolated sort key are meaningless - the
    // normalized time at +00.
    fn decode(value: f64) -> Self {
        const OFFSET_BITS: u32 = 24;
        const MICROS_PER_DAY: i64 = roastedduck_types::Interval::MICROS_PER_DAY;
        match TryCastTo::<u64>::try_cast_to(value) {
            Some(sort_key) => {
                let mut micros = (sort_key >> OFFSET_BITS) as i64;
                micros -= i64::from(TimeTz::MAX_OFFSET) * 1_000_000;
                micros = (micros % MICROS_PER_DAY + MICROS_PER_DAY) % MICROS_PER_DAY;
                TimeTz::new(roastedduck_types::Time(micros), 0)
            }
            None if value < 0.0 => TimeTz::new(roastedduck_types::Time(0), TimeTz::MAX_OFFSET),
            None => TimeTz::new(roastedduck_types::Time(MICROS_PER_DAY), TimeTz::MIN_OFFSET),
        }
    }
}

/// The digest of one group (`ApproxQuantileState`).
#[derive(Debug, Default)]
struct State {
    digest: Option<Box<TDigest>>,
    count: u64,
}

impl State {
    /// Only charge the growth of retained buffers. Temporary merge scratch
    /// is released before the next group, while the digest survives.
    fn update_digest(&mut self, input: AggregateInput<'_>, update: impl FnOnce(&mut TDigest)) -> Result<()> {
        let previous = self.digest.as_deref().map_or(0, TDigest::allocated_bytes);
        let digest = self.digest.get_or_insert_with(|| Box::new(TDigest::new(100.0)));
        update(digest);
        let growth = digest.allocated_bytes().saturating_sub(previous);
        if growth != 0 {
            input.charge(growth)?;
        }
        Ok(())
    }
}

struct ApproxQuantile<T> {
    list: bool,
    kind: DecodeKind,
    _marker: std::marker::PhantomData<T>,
}

impl<T: Coding + 'static> Aggregate for ApproxQuantile<T> {
    type State = State;
    const CHARGES_HASH_TABLE_MEMORY: bool = true;

    fn initialize(&self) -> State {
        State::default()
    }

    fn update(
        &self,
        inputs: &[Vector],
        input: AggregateInput<'_>,
        states: &mut States<'_, State>,
        count: usize,
    ) -> Result<()> {
        let values = inputs[0].unified::<T>();
        for row in 0..count {
            let Some(value) = values.get(row) else {
                continue;
            };
            let encoded = value.encode();
            if !encoded.is_finite() {
                continue;
            }
            let state = states.get(row);
            state.update_digest(input, |digest| digest.add(encoded))?;
            state.count += 1;
        }
        Ok(())
    }

    fn combine(&self, source: &State, target: &mut State, input: AggregateInput<'_>) -> Result<()> {
        if source.count == 0 {
            return Ok(());
        }
        // 2.0.1 refuses counts that overflow.
        target.count = target
            .count
            .checked_add(source.count)
            .ok_or_else(|| Error::out_of_range("Overflow in aggregate state combine"))?;
        if let Some(digest) = &source.digest {
            target.update_digest(input, |target| target.merge(digest))?;
        }
        Ok(())
    }

    // 2.0.1 `ApproxQuantileGetStateType`: `STRUCT(count UBIGINT, min DOUBLE, max DOUBLE,
    // centroids STRUCT(mean DOUBLE, weight DOUBLE)[])`, with the quantile parameter as a
    // constant parameter.
    fn state_type(&self, input: &StateTypeInput<'_>) -> Option<StateLayout> {
        let centroid = LogicalType::struct_type(vec![
            ("mean".into(), LogicalType::DOUBLE),
            ("weight".into(), LogicalType::DOUBLE),
        ]);
        let mut layout = StateLayout::new(LogicalType::struct_type(vec![
            ("count".into(), LogicalType::UBIGINT),
            ("min".into(), LogicalType::DOUBLE),
            ("max".into(), LogicalType::DOUBLE),
            ("centroids".into(), LogicalType::list(centroid)),
        ]));
        if let (Some(parameter_type), Some(Quantiles(quantiles))) = (
            input.arguments.get(1),
            input
                .bind_data
                .and_then(|data| data.as_any().downcast_ref::<Quantiles>()),
        ) {
            // `ApproxQuantileParameterValue`.
            let values: Vec<Value> = quantiles.iter().map(|&q| Value::float(q)).collect();
            let value = if matches!(parameter_type.id(), LogicalTypeId::List | LogicalTypeId::Array) {
                Value::list(LogicalType::FLOAT, values)
            } else {
                values.into_iter().next().unwrap_or_default()
            };
            layout.constant_parameters.insert(1, value);
        }
        Some(layout)
    }

    // `ApproxQuantileExportState`: NULL without values; otherwise the count, the tracked
    // min/max and the processed centroids.
    fn export_states(
        &self,
        states: &StateExport<'_, Self::State>,
        _: AggregateInput<'_>,
        result: &mut Vector,
    ) -> Result<()> {
        for (row, state) in states.iter() {
            let (Some(digest), true) = (&state.digest, state.count > 0) else {
                result.set_null(row);
                continue;
            };
            let mut digest = digest.as_ref().clone();
            digest.process();
            let fields = struct_fields_mut(result)?;
            fields[0].values_mut::<u64>()[row] = state.count;
            fields[1].values_mut::<f64>()[row] = digest.min();
            fields[2].values_mut::<f64>()[row] = digest.max();
            append_list(
                &mut fields[3],
                row,
                |child, offset| {
                    let parts = struct_fields_mut(child)?;
                    let means = &mut parts[0].values_mut::<f64>()[offset..];
                    for (slot, (mean, _)) in means.iter_mut().zip(digest.processed_centroids()) {
                        *slot = mean;
                    }
                    let weights = &mut parts[1].values_mut::<f64>()[offset..];
                    for (slot, (_, weight)) in weights.iter_mut().zip(digest.processed_centroids()) {
                        *slot = weight;
                    }
                    Ok(())
                },
                digest.processed_centroids().count(),
            )?;
        }
        Ok(())
    }

    // `ApproxQuantileImportState`.
    fn import_states(
        &self,
        states: &mut StateImport<'_, Self::State>,
        input: AggregateInput<'_>,
        values: &Vector,
    ) -> Result<()> {
        let invalid = |message: &str| Error::invalid_input(format!("Invalid approx_quantile state - {message}"));
        let fields = states.fields(values)?;
        let counts = fields[0].unified::<u64>();
        let (mins, maxs) = (fields[1].unified::<f64>(), fields[2].unified::<f64>());
        let (entries, elements, size) = list_parts(&fields[3])?;
        let elements = elements.flattened(size);
        let parts = elements
            .struct_children()
            .ok_or_else(|| Error::internal("approx_quantile centroids are not STRUCTs"))?;
        let (means, weights) = (parts[0].unified::<f64>(), parts[1].unified::<f64>());
        for (row, state) in states.iter_mut() {
            let (Some(count), Some(min), Some(max), Some(entry)) =
                (counts.get(row), mins.get(row), maxs.get(row), entries.get(row))
            else {
                return Err(invalid("the state fields cannot be NULL"));
            };
            let range = entry.range();
            if count != 0 && range.is_empty() {
                return Err(invalid("non-zero count requires at least one centroid"));
            }
            let mut centroids: Vec<(f64, f64)> = Vec::with_capacity(range.len());
            let mut total_weight = 0.0;
            for element in range {
                let (Some(mean), Some(weight), false) = (
                    means.get(element),
                    weights.get(element),
                    elements.is_null(element),
                ) else {
                    return Err(invalid("the centroids cannot be NULL"));
                };
                if mean.is_nan() || !weight.is_finite() || weight <= 0.0 {
                    return Err(invalid("centroids must have a mean and a positive finite weight"));
                }
                if centroids.last().is_some_and(|&(last, _)| mean < last) {
                    return Err(invalid("centroids must be sorted by their mean"));
                }
                total_weight += weight;
                centroids.push((mean, weight));
            }
            if !f64::is_finite(total_weight) {
                return Err(invalid("the total centroid weight must be finite"));
            }
            if min.is_nan() || max.is_nan() {
                return Err(invalid("min and max cannot be NaN"));
            }
            let mut digest = TDigest::from_centroids(centroids, 100.0);
            digest.set_min_max(min, max);
            state.count = count;
            input.charge(digest.allocated_bytes())?;
            state.digest = Some(Box::new(digest));
        }
        Ok(())
    }

    fn finalize(
        &self,
        state: &mut State,
        input: AggregateInput<'_>,
        result: &mut Vector,
        row: usize,
    ) -> Result<()> {
        let (Some(digest), true) = (state.digest.as_mut(), state.count > 0) else {
            result.set_null(row);
            return Ok(());
        };
        let quantiles = &input.bind_data::<Quantiles>()?.0;
        digest.process();
        if !self.list {
            let value = digest.quantile(f64::from(quantiles[0]));
            result.values_mut::<T>()[row] = T::decode(value).adjust(self.kind);
            return Ok(());
        }
        let values: Vec<T> = quantiles
            .iter()
            .map(|&quantile| T::decode(digest.quantile(f64::from(quantile))).adjust(self.kind))
            .collect();
        append_list(
            result,
            row,
            |child, offset| {
                child.values_mut::<T>()[offset..offset + values.len()].copy_from_slice(&values);
                Ok(())
            },
            values.len(),
        )
    }
}

/// DuckDB's `CheckApproxQuantile`.
fn check_quantile(value: &Value) -> Result<f32> {
    if value.is_null() {
        return Err(Error::binder("APPROXIMATE QUANTILE parameter cannot be NULL"));
    }
    #[allow(clippy::cast_possible_truncation, reason = "Value::GetValue<float>")]
    let quantile = value
        .default_cast_as(&LogicalType::DOUBLE)
        .ok()
        .and_then(|value| value.as_f64())
        .ok_or_else(|| Error::binder("APPROXIMATE QUANTILE can only take parameters in range [0, 1]"))?
        as f32;
    if quantile.is_nan() {
        return Err(Error::binder("APPROXIMATE QUANTILE parameter cannot be NaN"));
    }
    if !(0.0..=1.0).contains(&quantile) {
        return Err(Error::binder(
            "APPROXIMATE QUANTILE can only take parameters in range [0, 1]",
        ));
    }
    Ok(quantile)
}

/// The ops of the scalar (`list == false`) or list form for a value type.
fn typed_ops(
    physical: PhysicalType,
    ty: &LogicalType,
    list: bool,
) -> Result<Arc<dyn roastedduck_function::AggregateOps>> {
    macro_rules! ops {
        ($t:ty) => {
            Arc::new(Typed(ApproxQuantile::<$t> {
                list,
                kind: DecodeKind::of(ty),
                _marker: std::marker::PhantomData,
            })) as Arc<dyn roastedduck_function::AggregateOps>
        };
    }
    if ty.id() == LogicalTypeId::TimeTz {
        return Ok(ops!(TimeTz));
    }
    Ok(match physical {
        PhysicalType::Int8 => ops!(i8),
        PhysicalType::Int16 => ops!(i16),
        PhysicalType::Int32 => ops!(i32),
        PhysicalType::Int64 => ops!(i64),
        PhysicalType::Int128 => ops!(i128),
        PhysicalType::Float => ops!(f32),
        PhysicalType::Double => ops!(f64),
        _ => return Err(Error::internal("Unimplemented quantile aggregate")),
    })
}

/// DuckDB 2.0.1's `BindApproxQuantile`: the quantile parameter is folded into the bind data
/// and stays an argument of the call (the update only reads the leading input). The DECIMAL
/// stubs (`BindApproxQuantileDecimal`/`BindApproxQuantileDecimalList`) then switch to the
/// implementation over the DECIMAL's physical type, which keeps the DECIMAL type as input
/// and result (`GetApproximateQuantileDecimalAggregateFunction`).
fn bind(function: &mut AggregateFunction, input: &BindInput<'_>) -> Result<Option<Arc<dyn FunctionData>>> {
    // `input.GetNonNullConstant(1)`.
    let quantile = crate::constant_argument(input, 1, "pos", "approx_quantile", false)?;
    let quantiles = match quantile.logical_type().id() {
        LogicalTypeId::List | LogicalTypeId::Array => quantile
            .children()
            .unwrap_or_default()
            .iter()
            .map(check_quantile)
            .collect::<Result<Vec<_>>>()?,
        _ => vec![check_quantile(&quantile)?],
    };
    let ty = input.argument_types[0].clone();
    if ty.id() == LogicalTypeId::Decimal {
        // `ReplaceApproxQuantileDecimal` (`ReplaceImplementation` keeps the catalog entry), which keeps
        // the declared quantile argument.
        let list = function.return_type.id() == LogicalTypeId::List;
        function.ops = typed_ops(ty.physical_type(), &ty, list)?;
        function.return_type = if list {
            LogicalType::list(ty.clone())
        } else {
            ty.clone()
        };
        function.arguments[0] = ty;
    }
    Ok(Some(Arc::new(Quantiles(quantiles))))
}

/// `ApproximateQuantileBindData::Serialize`.
fn serialize_quantiles(
    serializer: &mut dyn roastedduck_serde::Serializer,
    bind_data: Option<&dyn FunctionData>,
    _: &AggregateFunction,
) -> Result<()> {
    let quantiles = bind_data
        .and_then(|data| data.as_any().downcast_ref::<Quantiles>())
        .ok_or_else(|| Error::internal("approx_quantile without its bind data"))?;
    serializer.write_property(100, "quantiles", &quantiles.0)
}

fn overload(ty: &LogicalType, list: bool) -> Result<AggregateFunction> {
    let (quantile_type, return_type) = if list {
        (
            LogicalType::list(LogicalType::FLOAT),
            LogicalType::list(ty.clone()),
        )
    } else {
        (LogicalType::FLOAT, ty.clone())
    };
    // DECIMAL overloads get the ops of their physical type at bind time.
    let ops = if ty.id() == LogicalTypeId::Decimal {
        typed_ops(PhysicalType::Int64, &LogicalType::BIGINT, list)?
    } else {
        typed_ops(ty.physical_type(), ty, list)?
    };
    let mut function = AggregateFunction::new(
        "approx_quantile",
        vec![ty.clone(), quantile_type],
        return_type,
        Typed(ApproxQuantile::<f64> {
            list,
            kind: DecodeKind::Plain,
            _marker: std::marker::PhantomData,
        }),
    )
    .with_bind(bind);
    function.named_parameters = if ty.id() == LogicalTypeId::Decimal {
        &["x", "pos"]
    } else {
        &["pos"]
    };
    function.ops = ops;
    function.serialize = Some(Arc::new(serialize_quantiles));
    function.deserialize = Some(|d, function, target| {
        let quantiles: Vec<f32> = d.read_property(100, "quantiles")?;
        let list = target.id() == LogicalTypeId::List;
        if (!list && quantiles.len() != 1) || quantiles.iter().any(|q| !(0.0..=1.0).contains(q)) {
            return Err(Error::serialization("Invalid approximate quantile parameters"));
        }
        let ty = function
            .arguments
            .first()
            .ok_or_else(|| Error::serialization("Missing approximate quantile argument"))?;
        function.ops = typed_ops(ty.physical_type(), ty, list)?;
        Ok(Some(Arc::new(Quantiles(quantiles))))
    });
    Ok(function)
}

/// `approx_quantile` over every supported type, in DuckDB's order.
pub fn approx_quantile_functions() -> Result<AggregateFunctionSet> {
    let mut set = AggregateFunctionSet::new("approx_quantile");
    let decimal = LogicalType::simple(LogicalTypeId::Decimal);
    set.add(overload(&decimal, false)?);
    for ty in [
        LogicalType::SMALLINT,
        LogicalType::INTEGER,
        LogicalType::BIGINT,
        LogicalType::HUGEINT,
        LogicalType::DOUBLE,
        LogicalType::DATE,
        LogicalType::TIME,
        LogicalType::TIME_NS,
        LogicalType::TIME_TZ,
        LogicalType::TIMESTAMP,
        LogicalType::TIMESTAMP_NS,
        LogicalType::TIMESTAMP_TZ,
        LogicalType::TIMESTAMP_TZ_NS,
    ] {
        set.add(overload(&ty, false)?);
    }
    set.add(overload(&decimal, true)?);
    for ty in [
        LogicalType::TINYINT,
        LogicalType::SMALLINT,
        LogicalType::INTEGER,
        LogicalType::BIGINT,
        LogicalType::HUGEINT,
        LogicalType::FLOAT,
        LogicalType::DOUBLE,
        LogicalType::DATE,
        LogicalType::TIME,
        LogicalType::TIME_TZ,
        LogicalType::TIMESTAMP,
        LogicalType::TIMESTAMP_TZ,
    ] {
        set.add(overload(&ty, true)?);
    }
    Ok(set)
}
