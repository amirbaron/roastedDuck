//! Exact quantiles: `quantile_disc`/`quantile`, `quantile_cont`, `median` and `mad`
//! (DuckDB's `quantile.cpp`, `mad.cpp`, `quantile_helpers.hpp` and the interpolators of
//! `quantile_sort_tree.hpp`).
//!
//! States collect every non-NULL value; finalize selects the order statistics with
//! `select_nth_unstable` (DuckDB's `std::nth_element`) and interpolates between the floor
//! and ceiling ranks for continuous quantiles. Over the frames of a window, the order of the
//! values is kept from row to row instead ([`super::frame`]).

use std::any::Any;
use std::cmp::Ordering;
use std::marker::PhantomData;
use std::sync::{Arc, OnceLock};

use roastedduck_common::{Error, Result};
use roastedduck_function::aggregate::{
    Aggregate, AggregateInput, AggregateOps, StateExport, StateImport, StateLayout, StateTypeInput, States,
    Typed, WindowAggregate, WindowFrame, WindowFrames, WindowPartitionInput, WindowStates,
};
use roastedduck_function::cast::numeric::{i128_to_f64, interpolate_f64, interpolate_i128};
use roastedduck_function::{AggregateFunction, AggregateFunctionSet, BindInput, FunctionData};
use roastedduck_types::{
    Date, Interval, LogicalType, LogicalTypeId, NativeType, PhysicalType, Timestamp, Value, Vector,
};

use super::frame::{FrameOrder, FrameValues, RankTree, SortedFrame, is_new_frame, thread_state, width};
use crate::aggregate::nested::list::{append_list, list_parts};
use crate::aggregate::stored::{Bytes, Fixed, FixedOrd, SortKey, StoredKind};
use crate::signature::type_id;
use crate::values::as_double;

/// One requested quantile (DuckDB's `QuantileValue`): its absolute value as DOUBLE, and the
/// unscaled value and scale factor when it was given as a DECIMAL.
#[derive(Clone, Debug)]
pub(crate) struct QuantileValue {
    /// The quantile as given, made positive (DuckDB's `val`): a DECIMAL stays one.
    val: Value,
    pub(crate) dbl: f64,
    decimal: Option<(i128, i128)>,
}

impl PartialEq for QuantileValue {
    fn eq(&self, other: &Self) -> bool {
        // QuantileValue::operator== compares the original Values numerically,
        // including equivalent DECIMAL scales and DOUBLE probability literals.
        roastedduck_function::cast::values_equal(&self.val, &other.val).unwrap_or(false)
    }
}

impl QuantileValue {
    /// DuckDB's `QuantileAbs` followed by the `QuantileValue` constructor.
    fn from_value(value: &Value) -> Result<Self> {
        if let Some((width, scale)) = value.logical_type().decimal_properties() {
            let integral = value
                .as_i128()
                .ok_or_else(|| Error::internal("DECIMAL quantile without an integral value"))?
                .abs();
            let scaling = 10i128.pow(u32::from(scale));
            return Ok(Self {
                val: Value::decimal(integral, width, scale),
                dbl: i128_to_f64(integral) / i128_to_f64(scaling),
                decimal: Some((integral, scaling)),
            });
        }
        let dbl = as_double(value)?.abs();
        Ok(Self {
            val: Value::double(dbl),
            dbl,
            decimal: None,
        })
    }
}

/// The quantiles of a call (DuckDB's `QuantileBindData`): `order` lists the quantile
/// indexes by increasing quantile; `desc` is set for negative quantiles.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct QuantileBindData {
    pub(crate) quantiles: Vec<QuantileValue>,
    pub(crate) order: Vec<usize>,
    pub(crate) desc: bool,
}

impl FunctionData for QuantileBindData {
    fn equals(&self, other: &dyn FunctionData) -> bool {
        other
            .as_any()
            .downcast_ref::<Self>()
            .is_some_and(|other| self == other)
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

impl QuantileBindData {
    /// The bind data of `median`/`mad`: the DECIMAL quantile `0.5`.
    pub(crate) fn median() -> Self {
        Self {
            quantiles: vec![QuantileValue {
                val: Value::decimal(5, 2, 1),
                dbl: 0.5,
                decimal: Some((5, 10)),
            }],
            order: vec![0],
            desc: false,
        }
    }

    fn new(values: &[Value]) -> Result<Self> {
        let mut positive = 0;
        let mut negative = 0;
        let mut quantiles = Vec::with_capacity(values.len());
        for value in values {
            let raw = as_double(value)?;
            positive += usize::from(raw > 0.0);
            // `QuantileDescending`: the sign bit, so that -0.0 is descending (DuckDB 2.0.1).
            negative += usize::from(raw.is_sign_negative());
            quantiles.push(QuantileValue::from_value(value)?);
        }
        if positive > 0 && negative > 0 {
            return Err(Error::binder("QUANTILE parameters must have consistent signs"));
        }
        let mut order: Vec<usize> = (0..quantiles.len()).collect();
        order.sort_by(|&a, &b| quantiles[a].dbl.total_cmp(&quantiles[b].dbl));
        Ok(Self {
            quantiles,
            order,
            desc: negative > 0,
        })
    }
}

/// DuckDB's `CheckQuantile`.
fn check_quantile(value: &Value) -> Result<Value> {
    if value.is_null() {
        return Err(Error::binder("QUANTILE parameter cannot be NULL"));
    }
    let quantile = as_double(value)?;
    if !(-1.0..=1.0).contains(&quantile) && !quantile.is_nan() {
        return Err(Error::binder(
            "QUANTILE can only take parameters in the range [-1, 1]",
        ));
    }
    if quantile.is_nan() {
        return Err(Error::binder("QUANTILE parameter cannot be NaN"));
    }
    Ok(value.clone())
}

/// DuckDB's `BindQuantile`: evaluates the constant quantile argument(s) and removes it.
pub(crate) fn bind_quantile(
    function: &mut AggregateFunction,
    input: &BindInput<'_>,
) -> Result<Arc<dyn FunctionData>> {
    if input.argument_types.len() < 2 {
        return Err(Error::binder("QUANTILE requires a range argument between [0, 1]"));
    }
    // DuckDB 2.0.1: `input.GetNonNullConstant(1)`; the quantile stays an argument of the
    // call (the update only reads the leading input).
    let name = String::from_utf8_lossy(function.name.as_bytes()).into_owned();
    let value = &crate::constant_argument(input, 1, "quantile", &name, false)?;
    let values = match value.logical_type().id() {
        LogicalTypeId::List | LogicalTypeId::Array => value
            .children()
            .unwrap_or_default()
            .iter()
            .map(check_quantile)
            .collect::<Result<Vec<_>>>()?,
        _ => vec![check_quantile(value)?],
    };
    Ok(Arc::new(QuantileBindData::new(&values)?))
}

/// `QuantileBindData::Serialize`: the quantiles as given, made positive, their order and
/// whether they were negative.
fn serialize_quantile(
    serializer: &mut dyn roastedduck_serde::Serializer,
    bind_data: Option<&dyn FunctionData>,
    _: &AggregateFunction,
) -> Result<()> {
    let data = bind_data
        .and_then(|data| data.as_any().downcast_ref::<QuantileBindData>())
        .ok_or_else(|| Error::internal("quantile without its bind data"))?;
    let quantiles: Vec<&Value> = data.quantiles.iter().map(|quantile| &quantile.val).collect();
    let order: Vec<u64> = data.order.iter().map(|&index| index as u64).collect();
    serializer.write_property(100, "quantiles", &quantiles)?;
    serializer.write_property(101, "order", &order)?;
    serializer.write_property(102, "desc", &data.desc)
}

/// The floor/ceiling ranks of a quantile (DuckDB's `QuantileInterpolator`).
#[derive(Clone, Copy, Debug)]
struct Interpolator {
    rn: f64,
    frn: usize,
    crn: usize,
}

impl Interpolator {
    /// The continuous ranks for `n` values.
    fn continuous(q: &QuantileValue, n: usize) -> Self {
        let rn = (n - 1) as f64 * q.dbl;
        Self {
            rn,
            frn: rn.floor() as usize,
            crn: rn.ceil() as usize,
        }
    }

    /// The discrete rank for `n` values (DuckDB's `QuantileInterpolator<true>::Index`).
    fn discrete(q: &QuantileValue, n: usize) -> Result<Self> {
        let floored = if let Some((integral, scaling)) = q.decimal {
            let overflow = || Error::out_of_range("Overflow in multiplication of DECIMAL(38)");
            let scaled_q = (n as i128).checked_mul(integral).ok_or_else(overflow)?;
            let scaled_n = (n as i128).checked_mul(scaling).ok_or_else(overflow)?;
            ((scaled_n - scaled_q) / scaling) as usize
        } else {
            let scaled_q = n as f64 * q.dbl;
            (n as f64 - scaled_q).floor() as usize
        };
        let index = n.saturating_sub(floored).max(1) - 1;
        Ok(Self {
            rn: index as f64,
            frn: index,
            crn: index,
        })
    }
}

/// The values that a quantile is taken from.
trait OrderedValues<K: StoredKind> {
    /// The number of values, not 0.
    fn len(&self) -> usize;

    /// The value at `rank` of their order. Of a state, a quantile asks for its floor and then
    /// for its ceiling, and quantiles follow each other in ascending order.
    fn nth(&mut self, rank: usize) -> Result<K::Ref<'_>>;
}

/// The values of a state, which are partly put in order by looking for ranks
/// (`std::nth_element`).
struct StateValues<'a, K: StoredKind> {
    values: &'a mut [K::Owned],
    desc: bool,
    /// The values that are not greater than any other one, the last of which is in its place.
    /// A rank among them is that one or the one before, which is in its place as well.
    placed: usize,
}

impl<'a, K: StoredKind> StateValues<'a, K> {
    fn new(values: &'a mut [K::Owned], desc: bool) -> Self {
        Self {
            values,
            desc,
            placed: 0,
        }
    }
}

impl<K: StoredKind> OrderedValues<K> for StateValues<'_, K> {
    fn len(&self) -> usize {
        self.values.len()
    }

    fn nth(&mut self, rank: usize) -> Result<K::Ref<'_>> {
        if rank >= self.placed {
            self.values[self.placed..].select_nth_unstable_by(rank - self.placed, compare::<K>(self.desc));
            self.placed = rank + 1;
        }
        Ok(K::borrow(&self.values[rank]))
    }
}

/// The values of a window frame.
struct WindowValues<'a, 'p, K: StoredKind> {
    values: FrameOrder<'a, 'p, K>,
    desc: bool,
}

impl<K: StoredKind> OrderedValues<K> for WindowValues<'_, '_, K> {
    fn len(&self) -> usize {
        self.values.len()
    }

    fn nth(&mut self, rank: usize) -> Result<K::Ref<'_>> {
        let rank = if self.desc {
            self.values.len() - 1 - rank
        } else {
            rank
        };
        self.values.nth(rank)
    }
}

/// How a quantile aggregate turns the collected values into results.
trait QuantileKind: Send + Sync + 'static {
    /// The stored values.
    type Stored: StoredKind;

    /// Writes the quantile `q` of `values` into row `row` of `result`.
    fn write(
        values: &mut impl OrderedValues<Self::Stored>,
        q: &QuantileValue,
        result: &mut Vector,
        row: usize,
    ) -> Result<()>;
}

/// The comparator of a quantile selection (DuckDB's `QuantileCompare`).
fn compare<K: StoredKind>(desc: bool) -> impl Fn(&K::Owned, &K::Owned) -> Ordering {
    move |a, b| {
        let ordering = K::cmp(K::borrow(a), K::borrow(b));
        if desc { ordering.reverse() } else { ordering }
    }
}

/// `quantile_disc`: the value at the discrete rank.
struct Discrete<K>(PhantomData<fn() -> K>);

impl<K: StoredKind> QuantileKind for Discrete<K> {
    type Stored = K;

    fn write(
        values: &mut impl OrderedValues<K>,
        q: &QuantileValue,
        result: &mut Vector,
        row: usize,
    ) -> Result<()> {
        let interpolator = Interpolator::discrete(q, values.len())?;
        K::write_ref(values.nth(interpolator.frn)?, result, row)
    }
}

/// A value type of continuous quantiles: how inputs convert to the result type and how
/// two results are interpolated (DuckDB's `QuantileCast` and `InterpolateOperator`).
trait Continuous: Send + Sync + 'static {
    type Input: FixedOrd;
    type Output: NativeType;

    fn cast(input: Self::Input) -> Result<Self::Output>;

    fn interpolate(lo: Self::Output, d: f64, hi: Self::Output) -> Result<Self::Output>;
}

/// `quantile_cont`: interpolates between the floor and ceiling ranks.
struct ContinuousQuantile<C>(PhantomData<fn() -> C>);

impl<C: Continuous> QuantileKind for ContinuousQuantile<C> {
    type Stored = Fixed<C::Input>;

    fn write(
        values: &mut impl OrderedValues<Fixed<C::Input>>,
        q: &QuantileValue,
        result: &mut Vector,
        row: usize,
    ) -> Result<()> {
        let interpolator = Interpolator::continuous(q, values.len());
        let lo = C::cast(values.nth(interpolator.frn)?)?;
        let value = if interpolator.crn == interpolator.frn {
            lo
        } else {
            let hi = C::cast(values.nth(interpolator.crn)?)?;
            C::interpolate(lo, interpolator.rn - interpolator.frn as f64, hi)?
        };
        result.values_mut::<C::Output>()[row] = value;
        Ok(())
    }
}

/// DOUBLE interpolation `lo * (1 - d) + hi * d` (with the reference build's fused
/// multiply-add).
#[inline]
fn lerp(lo: f64, d: f64, hi: f64) -> f64 {
    lo.mul_add(1.0 - d, hi * d)
}

/// Integers interpolated as DOUBLE.
struct IntegerToDouble<I>(PhantomData<fn() -> I>);

macro_rules! integer_to_double {
    ($($ty:ty => $convert:expr),*) => {$(
        impl Continuous for IntegerToDouble<$ty> {
            type Input = $ty;
            type Output = f64;

            fn cast(input: $ty) -> Result<f64> {
                let convert: fn($ty) -> f64 = $convert;
                Ok(convert(input))
            }

            fn interpolate(lo: f64, d: f64, hi: f64) -> Result<f64> {
                Ok(lerp(lo, d, hi))
            }
        }
    )*};
}
integer_to_double!(i8 => f64::from, i16 => f64::from, i32 => f64::from, i64 => |v| v as f64, i128 => i128_to_f64, f64 => |v| v);

/// FLOAT quantiles stay FLOAT (DuckDB's generic `InterpolateOperator`).
struct FloatQuantile;

impl Continuous for FloatQuantile {
    type Input = f32;
    type Output = f32;

    fn cast(input: f32) -> Result<f32> {
        Ok(input)
    }

    fn interpolate(lo: f32, d: f64, hi: f32) -> Result<f32> {
        Ok(interpolate_f64(f64::from(lo), d, f64::from(hi)) as f32)
    }
}

/// DECIMAL quantiles interpolate the unscaled integers, truncating.
struct DecimalQuantile<I>(PhantomData<fn() -> I>);

macro_rules! decimal_quantile {
    ($($ty:ty),*) => {$(
        impl Continuous for DecimalQuantile<$ty> {
            type Input = $ty;
            type Output = $ty;

            fn cast(input: $ty) -> Result<$ty> {
                Ok(input)
            }

            fn interpolate(lo: $ty, d: f64, hi: $ty) -> Result<$ty> {
                Ok(interpolate_f64(lo as f64, d, hi as f64) as $ty)
            }
        }
    )*};
}
decimal_quantile!(i16, i32, i64);

impl Continuous for DecimalQuantile<i128> {
    type Input = i128;
    type Output = i128;

    fn cast(input: i128) -> Result<i128> {
        Ok(input)
    }

    fn interpolate(lo: i128, d: f64, hi: i128) -> Result<i128> {
        interpolate_i128(lo, d, hi)
    }
}

/// `InterpolateInt64`: round the displacement, preserving the exact base
/// even when both timestamps are outside the exact integer range of DOUBLE.
#[inline]
fn lerp_i64(lo: i64, d: f64, hi: i64) -> i64 {
    if let Some(delta) = hi.checked_sub(lo) {
        lo.saturating_add((delta as f64 * d).round() as i64)
    } else {
        lerp(lo as f64, d, hi as f64).round() as i64
    }
}

/// TIMESTAMP (any precision), TIME and TIME WITH TIME ZONE quantiles: the raw 64-bit
/// values interpolated and rounded.
struct Temporal64;

impl Continuous for Temporal64 {
    type Input = i64;
    type Output = i64;

    fn cast(input: i64) -> Result<i64> {
        Ok(input)
    }

    fn interpolate(lo: i64, d: f64, hi: i64) -> Result<i64> {
        Ok(lerp_i64(lo, d, hi))
    }
}

/// TIME WITH TIME ZONE quantiles (DuckDB 2.0.1): ordered by the normalized time and
/// interpolated on it (`InterpolateOperator<dtime_tz_t>`), with a `+00` result.
struct TimeTzQuantile;

impl Continuous for TimeTzQuantile {
    type Input = roastedduck_types::TimeTz;
    type Output = roastedduck_types::TimeTz;

    fn cast(input: roastedduck_types::TimeTz) -> Result<roastedduck_types::TimeTz> {
        Ok(input)
    }

    fn interpolate(
        lo: roastedduck_types::TimeTz,
        d: f64,
        hi: roastedduck_types::TimeTz,
    ) -> Result<roastedduck_types::TimeTz> {
        use roastedduck_types::TimeTz;
        if lo.sort_key() == hi.sort_key() {
            return Ok(lo);
        }
        // The sort key holds the normalized time (biased by the maximum offset) in its
        // upper bits.
        #[allow(clippy::cast_precision_loss, reason = "static_cast<double>")]
        let decode = |key: u64| (key >> TimeTz::OFFSET_BITS) as i64 as f64;
        #[allow(clippy::cast_possible_truncation, reason = "std::llround")]
        let mut micros = (decode(lo.sort_key()) * (1.0 - d) + decode(hi.sort_key()) * d).round() as i64;
        micros -= i64::from(TimeTz::MAX_OFFSET) * 1_000_000;
        micros %= roastedduck_types::Interval::MICROS_PER_DAY;
        if micros < 0 {
            micros += roastedduck_types::Interval::MICROS_PER_DAY;
        }
        Ok(TimeTz::new(roastedduck_types::Time(micros), 0))
    }
}

/// INTERVAL quantiles (DuckDB 2.0.1): interpolated on their length in microseconds
/// (`InterpolateOperator<interval_t>`: `lo + FromMicro(llround(GetMicro(hi - lo) * d))`).
struct IntervalQuantile;

impl Continuous for IntervalQuantile {
    type Input = roastedduck_types::Interval;
    type Output = roastedduck_types::Interval;

    fn cast(input: roastedduck_types::Interval) -> Result<roastedduck_types::Interval> {
        Ok(input)
    }

    fn interpolate(
        lo: roastedduck_types::Interval,
        d: f64,
        hi: roastedduck_types::Interval,
    ) -> Result<roastedduck_types::Interval> {
        use roastedduck_types::Interval;
        let lo_micros = lo.total_micros().unwrap_or_default();
        let delta = hi.total_micros().unwrap_or_default().wrapping_sub(lo_micros);
        #[allow(
            clippy::cast_precision_loss,
            clippy::cast_possible_truncation,
            reason = "std::llround"
        )]
        let scaled = (delta as f64 * d).round() as i64;
        Ok(Interval::from_micros(lo_micros.wrapping_add(scaled)))
    }
}

/// DATE quantiles are computed as TIMESTAMP.
struct DateQuantile;

/// DuckDB's `Cast::Operation<date_t, timestamp_t>`.
pub(crate) fn date_to_timestamp(days: i32) -> Result<i64> {
    let date = Date(days);
    if date == Date::INFINITY {
        return Ok(Timestamp::INFINITY.0);
    }
    if date == Date::NEG_INFINITY {
        return Ok(Timestamp::NEG_INFINITY.0);
    }
    Timestamp::from_date(date).map(|ts| ts.0).ok_or_else(|| {
        Error::conversion(format!(
            "Date out of range in timestamp conversion: {}",
            value_text(date)
        ))
    })
}

fn value_text(date: Date) -> String {
    Value::date(date).to_varchar().unwrap_or_default()
}

impl Continuous for DateQuantile {
    type Input = i32;
    type Output = i64;

    fn cast(input: i32) -> Result<i64> {
        date_to_timestamp(input)
    }

    fn interpolate(lo: i64, d: f64, hi: i64) -> Result<i64> {
        Ok(lerp_i64(lo, d, hi))
    }
}

/// Pushes `value`; returns the bytes the buffer allocated (for the state memory: 2.0.1's
/// `QuantileState` is a `ListAggState` in the owner's arena).
#[inline]
fn push_charged<T>(buffer: &mut Vec<T>, value: T) -> usize {
    let before = buffer.capacity();
    buffer.push(value);
    (buffer.capacity() - before) * size_of::<T>()
}

/// Appends `values`; returns the bytes the buffer allocated.
fn extend_charged<T: Clone>(buffer: &mut Vec<T>, values: &[T]) -> usize {
    let before = buffer.capacity();
    buffer.extend_from_slice(values);
    (buffer.capacity() - before) * size_of::<T>()
}

/// The collected values of a quantile aggregate (DuckDB's `QuantileState::v`).
struct Quantile<Q, const LIST: bool>(PhantomData<fn() -> Q>);

impl<Q: QuantileKind, const LIST: bool> Quantile<Q, LIST> {
    /// Writes the quantiles of `values`, of which there is at least one.
    fn write(
        values: &mut impl OrderedValues<Q::Stored>,
        bind: &QuantileBindData,
        result: &mut Vector,
        row: usize,
    ) -> Result<()> {
        if !LIST {
            return Q::write(values, &bind.quantiles[0], result, row);
        }
        append_list(
            result,
            row,
            |child, offset| {
                for &q in &bind.order {
                    Q::write(values, &bind.quantiles[q], child, offset + q)?;
                }
                Ok(())
            },
            bind.quantiles.len(),
        )
    }
}

impl<Q: QuantileKind, const LIST: bool> Aggregate for Quantile<Q, LIST> {
    type State = Vec<<Q::Stored as StoredKind>::Owned>;

    fn initialize(&self) -> Self::State {
        Vec::new()
    }

    fn update(
        &self,
        inputs: &[Vector],
        input: AggregateInput<'_>,
        states: &mut States<'_, Self::State>,
        count: usize,
    ) -> Result<()> {
        let values = Q::Stored::prepare(&inputs[0], count)?;
        let mut grown = 0;
        for row in 0..count {
            if let Some(value) = Q::Stored::get(&values, row) {
                grown += push_charged(states.get(row), Q::Stored::to_owned(value));
            }
        }
        input.charge(grown)
    }

    fn combine(
        &self,
        source: &Self::State,
        target: &mut Self::State,
        input: AggregateInput<'_>,
    ) -> Result<()> {
        input.charge(extend_charged(target, source))
    }

    fn finalize(
        &self,
        state: &mut Self::State,
        input: AggregateInput<'_>,
        result: &mut Vector,
        row: usize,
    ) -> Result<()> {
        if state.is_empty() {
            result.set_null(row);
            return Ok(());
        }
        let bind = input.bind_data::<QuantileBindData>()?;
        Self::write(&mut StateValues::new(state, bind.desc), bind, result, row)
    }

    fn window(&self) -> Option<&dyn WindowAggregate> {
        Q::Stored::READS_IN_PLACE.then_some(self)
    }

    // 2.0.1 `QuantileStateLayout`: the buffered values as `LIST(argument 0)`, with the
    // quantile parameter as a constant parameter.
    fn state_type(&self, input: &StateTypeInput<'_>) -> Option<StateLayout> {
        quantile_state_layout(input)
    }

    fn export_states(
        &self,
        states: &StateExport<'_, Self::State>,
        _: AggregateInput<'_>,
        result: &mut Vector,
    ) -> Result<()> {
        export_buffered::<Q::Stored>(states, result)
    }

    fn import_states(
        &self,
        states: &mut StateImport<'_, Self::State>,
        _: AggregateInput<'_>,
        values: &Vector,
    ) -> Result<()> {
        import_buffered::<Q::Stored>(states, values)
    }
}

/// `QuantileStateLayout`: `LIST(argument 0)`; a call with a quantile argument records it
/// as constant parameter 1 (`QuantileParameterValue`).
fn quantile_state_layout(input: &StateTypeInput<'_>) -> Option<StateLayout> {
    let mut layout = StateLayout::new(LogicalType::list(input.arguments.first()?.clone()));
    if let Some(parameter_type) = input.arguments.get(1)
        && let Some(bind) = input
            .bind_data
            .and_then(|data| data.as_any().downcast_ref::<QuantileBindData>())
    {
        layout
            .constant_parameters
            .insert(1, quantile_parameter_value(bind, parameter_type));
    }
    Some(layout)
}

/// `QuantileParameterValue`: the quantile parameter reconstructed from the bind data (the
/// sign of descending quantiles restored), a list when the parameter was one.
fn quantile_parameter_value(bind: &QuantileBindData, parameter_type: &LogicalType) -> Value {
    let quantiles: Vec<Value> = bind
        .quantiles
        .iter()
        .map(|q| {
            if bind.desc {
                quantile_neg(&q.val)
            } else {
                q.val.clone()
            }
        })
        .collect();
    if !matches!(parameter_type.id(), LogicalTypeId::List | LogicalTypeId::Array) {
        return quantiles.into_iter().next().unwrap_or_default();
    }
    let child = quantiles
        .first()
        .map_or(LogicalType::DOUBLE, |q| q.logical_type().clone());
    Value::list(child, quantiles)
}

/// `QuantileNeg` of a Value: a DECIMAL stays a DECIMAL.
fn quantile_neg(value: &Value) -> Value {
    if let Some((width, scale)) = value.logical_type().decimal_properties() {
        return Value::decimal(-value.as_i128().unwrap_or_default(), width, scale);
    }
    Value::double(-as_double(value).unwrap_or_default())
}

/// The export of buffers of values (`StateListType`): the list of the values, NULL when
/// empty.
fn export_buffered<K: StoredKind>(
    states: &StateExport<'_, Vec<K::Owned>>,
    result: &mut Vector,
) -> Result<()> {
    for (row, state) in states.iter() {
        if state.is_empty() {
            result.set_null(row);
        } else {
            append_list(
                result,
                row,
                |child, offset| K::write_slice(state, child, offset),
                state.len(),
            )?;
        }
    }
    Ok(())
}

/// The import of buffers of values; NULL elements are refused (`reject_null_elements`).
fn import_buffered<K: StoredKind>(
    states: &mut StateImport<'_, Vec<K::Owned>>,
    values: &Vector,
) -> Result<()> {
    let (entries, elements, size) = list_parts(values)?;
    let elements = K::prepare(elements, size)?;
    for (row, state) in states.iter_mut() {
        let range = entries.values[entries.slot(row)].range();
        state.reserve(range.len());
        for element in range {
            let Some(value) = K::get(&elements, element) else {
                return Err(Error::invalid_input(
                    "Invalid aggregate state - the list cannot contain NULL values",
                ));
            };
            state.push(K::to_owned(value));
        }
    }
    Ok(())
}

/// The tree that the threads share.
fn shared_tree(partition: &dyn Any) -> Result<&OnceLock<RankTree>> {
    partition
        .downcast_ref()
        .ok_or_else(|| Error::internal("windowed quantile with the state of another aggregate"))
}

/// Calls `write` with the values of the frame of each row and its result. A frame without
/// values has the result NULL.
fn evaluate_frames<K: StoredKind>(
    partition: &WindowPartitionInput<'_>,
    states: WindowStates<'_>,
    frames: &WindowFrames,
    desc: bool,
    result: &mut Vector,
    mut write: impl FnMut(&mut WindowValues<'_, '_, K>, &mut Vector, usize) -> Result<()>,
) -> Result<()> {
    let sorted = thread_state::<SortedFrame>(states.thread)?;
    let tree = shared_tree(states.partition)?;
    let partition = FrameValues::<K>::new(partition)?;
    for (row, frames) in frames.rows().enumerate() {
        let values = FrameOrder::new(&partition, frames, tree, sorted);
        if values.len() == 0 {
            result.set_null(row);
        } else {
            write(&mut WindowValues { values, desc }, result, row)?;
        }
    }
    Ok(())
}

impl<Q: QuantileKind, const LIST: bool> WindowAggregate for Quantile<Q, LIST> {
    fn partition_state(&self) -> Box<dyn Any + Send + Sync> {
        Box::new(OnceLock::<RankTree>::new())
    }

    fn thread_state(&self) -> Box<dyn Any + Send> {
        Box::new(SortedFrame::default())
    }

    fn evaluate(
        &self,
        input: AggregateInput<'_>,
        partition: &WindowPartitionInput<'_>,
        states: WindowStates<'_>,
        frames: &WindowFrames,
        result: &mut Vector,
    ) -> Result<()> {
        let bind = input.bind_data::<QuantileBindData>()?;
        evaluate_frames::<Q::Stored>(
            partition,
            states,
            frames,
            bind.desc,
            result,
            |values, result, row| Self::write(values, bind, result, row),
        )
    }
}

fn quantile_ops<Q: QuantileKind>(list: bool) -> Arc<dyn AggregateOps> {
    if list {
        Arc::new(Typed(Quantile::<Q, true>(PhantomData)))
    } else {
        Arc::new(Typed(Quantile::<Q, false>(PhantomData)))
    }
}

/// DuckDB's `GetDiscreteQuantileTemplated` type dispatch.
fn discrete_ops(ty: &LogicalType, list: bool) -> Arc<dyn AggregateOps> {
    use PhysicalType as P;
    if ty.id() == LogicalTypeId::TimeTz {
        // TIMETZ is ordered by its normalized time, not by its raw bits (DuckDB 2.0.1).
        return quantile_ops::<Discrete<Fixed<roastedduck_types::TimeTz>>>(list);
    }
    match ty.physical_type() {
        P::Int8 => quantile_ops::<Discrete<Fixed<i8>>>(list),
        P::Int16 => quantile_ops::<Discrete<Fixed<i16>>>(list),
        P::Int32 => quantile_ops::<Discrete<Fixed<i32>>>(list),
        P::Int64 => quantile_ops::<Discrete<Fixed<i64>>>(list),
        P::Int128 => quantile_ops::<Discrete<Fixed<i128>>>(list),
        P::Float => quantile_ops::<Discrete<Fixed<f32>>>(list),
        P::Double => quantile_ops::<Discrete<Fixed<f64>>>(list),
        P::Interval => quantile_ops::<Discrete<Fixed<Interval>>>(list),
        P::Varchar => quantile_ops::<Discrete<Bytes>>(list),
        _ => quantile_ops::<Discrete<SortKey<false>>>(list),
    }
}

/// A discrete quantile over `ty`: `(input type, result type)` plus operations.
fn discrete_function(ty: &LogicalType, list: bool) -> AggregateFunction {
    let result = if list {
        LogicalType::list(ty.clone())
    } else {
        ty.clone()
    };
    let mut function = AggregateFunction::new(
        "",
        vec![ty.clone()],
        result,
        roastedduck_function::aggregate::Unbound,
    )
    .order_independent();
    function.ops = discrete_ops(ty, list);
    function
}

/// DuckDB's `GetContinuousQuantileTemplated`: the input and result types and operations.
fn continuous_function(ty: &LogicalType, list: bool) -> Result<AggregateFunction> {
    use LogicalTypeId as L;
    let (input, output, ops) = match ty.id() {
        L::TinyInt => (
            ty.clone(),
            LogicalType::DOUBLE,
            quantile_ops::<ContinuousQuantile<IntegerToDouble<i8>>>(list),
        ),
        L::SmallInt => (
            ty.clone(),
            LogicalType::DOUBLE,
            quantile_ops::<ContinuousQuantile<IntegerToDouble<i16>>>(list),
        ),
        L::SqlNull | L::Integer => (
            ty.clone(),
            LogicalType::DOUBLE,
            quantile_ops::<ContinuousQuantile<IntegerToDouble<i32>>>(list),
        ),
        L::BigInt => (
            ty.clone(),
            LogicalType::DOUBLE,
            quantile_ops::<ContinuousQuantile<IntegerToDouble<i64>>>(list),
        ),
        L::HugeInt => (
            ty.clone(),
            LogicalType::DOUBLE,
            quantile_ops::<ContinuousQuantile<IntegerToDouble<i128>>>(list),
        ),
        L::Float => (
            ty.clone(),
            ty.clone(),
            quantile_ops::<ContinuousQuantile<FloatQuantile>>(list),
        ),
        L::UTinyInt | L::USmallInt | L::UInteger | L::UBigInt | L::UHugeInt | L::Double => (
            LogicalType::DOUBLE,
            LogicalType::DOUBLE,
            quantile_ops::<ContinuousQuantile<IntegerToDouble<f64>>>(list),
        ),
        L::Decimal => {
            let ops = match ty.physical_type() {
                PhysicalType::Int16 => quantile_ops::<ContinuousQuantile<DecimalQuantile<i16>>>(list),
                PhysicalType::Int32 => quantile_ops::<ContinuousQuantile<DecimalQuantile<i32>>>(list),
                PhysicalType::Int64 => quantile_ops::<ContinuousQuantile<DecimalQuantile<i64>>>(list),
                PhysicalType::Int128 => quantile_ops::<ContinuousQuantile<DecimalQuantile<i128>>>(list),
                _ => {
                    return Err(Error::not_implemented(
                        "Unimplemented continuous quantile DECIMAL aggregate",
                    ));
                }
            };
            (ty.clone(), ty.clone(), ops)
        }
        L::Date => (
            ty.clone(),
            LogicalType::TIMESTAMP,
            quantile_ops::<ContinuousQuantile<DateQuantile>>(list),
        ),
        L::Timestamp
        | L::TimestampTz
        | L::TimestampTzNs
        | L::TimestampSec
        | L::TimestampMs
        | L::TimestampNs
        | L::Time => (
            ty.clone(),
            ty.clone(),
            quantile_ops::<ContinuousQuantile<Temporal64>>(list),
        ),
        // INTERVALs interpolate (DuckDB 2.0.1).
        L::Interval => (
            ty.clone(),
            ty.clone(),
            quantile_ops::<ContinuousQuantile<IntervalQuantile>>(list),
        ),
        // TIMETZ is ordered and interpolated by its normalized time (DuckDB 2.0.1).
        L::TimeTz => (
            ty.clone(),
            ty.clone(),
            quantile_ops::<ContinuousQuantile<TimeTzQuantile>>(list),
        ),
        _ => {
            return Err(Error::not_implemented(
                "Unimplemented continuous quantile aggregate",
            ));
        }
    };
    let result = if list { LogicalType::list(output) } else { output };
    let mut function =
        AggregateFunction::new("", vec![input], result, roastedduck_function::aggregate::Unbound)
            .order_independent();
    function.ops = ops;
    Ok(function)
}

/// Replaces `function` by `bound`, appending the quantile argument type.
fn install(
    function: &mut AggregateFunction,
    name: &str,
    mut bound: AggregateFunction,
    quantile_type: Option<LogicalType>,
) {
    bound.arguments.extend(quantile_type);
    bound.bind.clone_from(&function.bind);
    bound.serialize = Some(Arc::new(serialize_quantile));
    function.replace_with(bound);
    // The bound function is named after its implementation, also when called through
    // an alias (`fun.name = "quantile_disc"`).
    function.name = name.into();
}

fn quantile_argument(list: bool) -> LogicalType {
    if list {
        LogicalType::list(LogicalType::DOUBLE)
    } else {
        LogicalType::DOUBLE
    }
}

/// DuckDB's `DiscreteQuantileFunction::Bind` and `DiscreteQuantileListFunction::Bind`.
fn bind_discrete(
    list: bool,
) -> impl Fn(&mut AggregateFunction, &BindInput<'_>) -> Result<Option<Arc<dyn FunctionData>>> + Send + Sync + 'static
{
    move |function, input| {
        let bound = discrete_function(&input.argument_types[0], list);
        install(function, "quantile_disc", bound, Some(quantile_argument(list)));
        bind_quantile(function, input).map(Some)
    }
}

/// DuckDB's `ContinuousQuantileFunction::Bind` and `ContinuousQuantileListFunction::Bind`:
/// the overload's declared input type decides the implementation (the actual type for
/// DECIMAL).
fn bind_continuous(
    list: bool,
) -> impl Fn(&mut AggregateFunction, &BindInput<'_>) -> Result<Option<Arc<dyn FunctionData>>> + Send + Sync + 'static
{
    move |function, input| {
        let ty = if function.arguments[0].id() == LogicalTypeId::Decimal {
            input.argument_types[0].clone()
        } else {
            function.arguments[0].clone()
        };
        let bound = continuous_function(&ty, list)?;
        install(function, "quantile_cont", bound, Some(quantile_argument(list)));
        bind_quantile(function, input).map(Some)
    }
}

/// Types `median` interpolates (DuckDB's `CanInterpolate`).
fn can_interpolate(ty: &LogicalType) -> bool {
    use LogicalTypeId as L;
    ty.alias().is_none()
        && matches!(
            ty.id(),
            L::Decimal
                | L::SqlNull
                | L::TinyInt
                | L::SmallInt
                | L::Integer
                | L::UTinyInt
                | L::USmallInt
                | L::UInteger
                | L::UBigInt
                | L::BigInt
                | L::UHugeInt
                | L::HugeInt
                | L::Float
                | L::Double
                | L::Date
                | L::Timestamp
                | L::TimestampTz
                | L::TimestampTzNs
                | L::TimestampSec
                | L::TimestampMs
                | L::TimestampNs
                | L::Time
                | L::TimeTz
                | L::Interval
        )
}

/// DuckDB's `MedianFunction::Bind`.
fn bind_median(
    function: &mut AggregateFunction,
    input: &BindInput<'_>,
) -> Result<Option<Arc<dyn FunctionData>>> {
    let ty = &input.argument_types[0];
    let bound = if can_interpolate(ty) {
        continuous_function(ty, false)?
    } else {
        discrete_function(ty, false)
    };
    install(function, "median", bound, None);
    Ok(Some(Arc::new(QuantileBindData::median())))
}

/// `median(ANY) -> ANY`.
pub fn median_functions() -> AggregateFunctionSet {
    let mut function =
        AggregateFunction::unbound(vec![LogicalType::ANY], LogicalType::ANY, bind_median).order_independent();
    function.deserialize = Some(deserialize_quantile);
    AggregateFunctionSet::single("median", function).renamed("median")
}

/// Restore the original DECIMAL probabilities, including their exact
/// numerators, and the permutation of a list of quantiles.
fn deserialize_quantile(
    d: &mut dyn roastedduck_serde::Deserializer,
    function: &mut AggregateFunction,
    _: &LogicalType,
) -> Result<Option<Arc<dyn FunctionData>>> {
    let values: Vec<Value> = d.read_property(100, "quantiles")?;
    let order: Vec<u64> = d.read_property(101, "order")?;
    let desc = d.read_property(102, "desc")?;
    let mut unique = vec![false; values.len()];
    if order.len() != values.len()
        || order
            .iter()
            .any(|&i| i >= values.len() as u64 || std::mem::replace(&mut unique[i as usize], true))
    {
        return Err(Error::serialization("Invalid quantile order"));
    }
    let (ty, list, median) = match function.arguments.as_slice() {
        [ty] if function.name.as_bytes() == b"median" => (ty, false, true),
        [ty, probability] => (ty, probability.id() == LogicalTypeId::List, false),
        _ => return Err(Error::serialization("Missing quantile argument")),
    };
    if !list && values.len() != 1 {
        return Err(Error::serialization("Expected one scalar quantile"));
    }
    let quantiles = values
        .iter()
        .map(|value| QuantileValue::from_value(&check_quantile(value)?))
        .collect::<Result<_>>()?;
    let (name, bound) = if median {
        let bound = if can_interpolate(ty) {
            continuous_function(ty, false)?
        } else {
            discrete_function(ty, false)
        };
        ("median", bound)
    } else if function.name.as_bytes() == b"quantile_cont" {
        ("quantile_cont", continuous_function(ty, list)?)
    } else {
        ("quantile_disc", discrete_function(ty, list))
    };
    install(function, name, bound, (!median).then(|| quantile_argument(list)));
    let order = order.into_iter().map(|index| index as usize).collect();
    Ok(Some(Arc::new(QuantileBindData {
        quantiles,
        order,
        desc,
    })))
}

/// The `quantile_disc` set (alias `quantile`).
pub fn quantile_disc_functions() -> AggregateFunctionSet {
    let mut set = AggregateFunctionSet::new("quantile_disc");
    set.add(
        AggregateFunction::unbound(
            vec![LogicalType::ANY, LogicalType::DOUBLE],
            LogicalType::ANY,
            bind_discrete(false),
        )
        .order_independent(),
    );
    set.add(
        AggregateFunction::unbound(
            vec![LogicalType::ANY, LogicalType::list(LogicalType::DOUBLE)],
            LogicalType::ANY,
            bind_discrete(true),
        )
        .order_independent(),
    );
    set.add(
        AggregateFunction::unbound(vec![LogicalType::ANY], LogicalType::ANY, bind_discrete(false))
            .order_independent(),
    );
    for function in &mut set.functions {
        function.deserialize = Some(deserialize_quantile);
    }
    set.renamed("quantile_disc")
}

/// The `quantile_cont` set: DECIMAL and every interpolatable type, scalar and list.
pub fn quantile_cont_functions() -> AggregateFunctionSet {
    let mut set = AggregateFunctionSet::new("quantile_cont");
    let decimal = type_id(LogicalTypeId::Decimal);
    for list in [false, true] {
        set.add(
            AggregateFunction::unbound(
                vec![decimal.clone(), quantile_argument(list)],
                decimal.clone(),
                bind_continuous(list),
            )
            .order_independent(),
        );
    }
    for ty in [
        LogicalType::TINYINT,
        LogicalType::SMALLINT,
        LogicalType::INTEGER,
        LogicalType::BIGINT,
        LogicalType::HUGEINT,
        LogicalType::FLOAT,
        LogicalType::DOUBLE,
        LogicalType::DATE,
        LogicalType::TIMESTAMP,
        LogicalType::TIME,
        LogicalType::TIMESTAMP_TZ,
        LogicalType::TIMESTAMP_TZ_NS,
        LogicalType::TIME_TZ,
    ] {
        for list in [false, true] {
            set.add(
                AggregateFunction::unbound(
                    vec![ty.clone(), quantile_argument(list)],
                    ty.clone(),
                    bind_continuous(list),
                )
                .order_independent(),
            );
        }
    }
    for function in &mut set.functions {
        function.deserialize = Some(deserialize_quantile);
    }
    set.renamed("quantile_cont")
}

/// A type usable by `mad`: the input, the median type and the absolute deviation (DuckDB's
/// `MadAccessor` specialisations).
trait MadKind: Send + Sync + 'static {
    type Input: FixedOrd;
    /// The median, computed like a continuous quantile.
    type Median: NativeType;
    type Output: FixedOrd;

    fn median(lo: Self::Input, d: f64, hi: Self::Input, exact: bool) -> Result<Self::Median>;

    fn deviation(input: Self::Input, median: Self::Median) -> Result<Self::Output>;

    fn interpolate(lo: Self::Output, d: f64, hi: Self::Output) -> Result<Self::Output>;
}

/// `|x - median|` of FLOAT/DOUBLE.
struct FloatMad<F>(PhantomData<fn() -> F>);

impl MadKind for FloatMad<f64> {
    type Input = f64;
    type Median = f64;
    type Output = f64;

    fn median(lo: f64, d: f64, hi: f64, exact: bool) -> Result<f64> {
        Ok(if exact { lo } else { lerp(lo, d, hi) })
    }

    fn deviation(input: f64, median: f64) -> Result<f64> {
        Ok((input - median).abs())
    }

    fn interpolate(lo: f64, d: f64, hi: f64) -> Result<f64> {
        Ok(lerp(lo, d, hi))
    }
}

impl MadKind for FloatMad<f32> {
    type Input = f32;
    type Median = f32;
    type Output = f32;

    fn median(lo: f32, d: f64, hi: f32, exact: bool) -> Result<f32> {
        if exact {
            Ok(lo)
        } else {
            FloatQuantile::interpolate(lo, d, hi)
        }
    }

    fn deviation(input: f32, median: f32) -> Result<f32> {
        Ok((input - median).abs())
    }

    fn interpolate(lo: f32, d: f64, hi: f32) -> Result<f32> {
        FloatQuantile::interpolate(lo, d, hi)
    }
}

/// `|x - median|` of DECIMAL unscaled values (checked `abs`).
struct DecimalMad<I>(PhantomData<fn() -> I>);

macro_rules! decimal_mad {
    ($($ty:ty),*) => {$(
        impl MadKind for DecimalMad<$ty> {
            type Input = $ty;
            type Median = $ty;
            type Output = $ty;

            fn median(lo: $ty, d: f64, hi: $ty, exact: bool) -> Result<$ty> {
                if exact { Ok(lo) } else { DecimalQuantile::<$ty>::interpolate(lo, d, hi) }
            }

            fn deviation(input: $ty, median: $ty) -> Result<$ty> {
                let delta = input.wrapping_sub(median);
                delta
                    .checked_abs()
                    .ok_or_else(|| Error::out_of_range(format!("Overflow on abs({delta})")))
            }

            fn interpolate(lo: $ty, d: f64, hi: $ty) -> Result<$ty> {
                DecimalQuantile::<$ty>::interpolate(lo, d, hi)
            }
        }
    )*};
}
decimal_mad!(i16, i32, i64, i128);

/// `|x - median|` of temporal values as an INTERVAL of microseconds; `DATE` inputs are
/// converted to TIMESTAMP first.
struct TemporalMad<const DATE: bool>;

/// DuckDB's `Interval::FromMicro`.
fn interval_from_micros(micros: i64) -> Interval {
    Interval {
        months: 0,
        days: (micros / Interval::MICROS_PER_DAY) as i32,
        micros: micros % Interval::MICROS_PER_DAY,
    }
}

/// DuckDB's `Interval::GetMicro` (without its overflow checks, which cannot trigger for the
/// intervals built here).
fn interval_micros(interval: Interval) -> i64 {
    i64::from(interval.months) * 30 * Interval::MICROS_PER_DAY
        + i64::from(interval.days) * Interval::MICROS_PER_DAY
        + interval.micros
}

impl<const DATE: bool> MadKind for TemporalMad<DATE> {
    type Input = i64;
    type Median = i64;
    type Output = Interval;

    fn median(lo: i64, d: f64, hi: i64, exact: bool) -> Result<i64> {
        let (lo, hi) = if DATE {
            (date_to_timestamp(lo as i32)?, date_to_timestamp(hi as i32)?)
        } else {
            (lo, hi)
        };
        Ok(if exact { lo } else { lerp_i64(lo, d, hi) })
    }

    fn deviation(input: i64, median: i64) -> Result<Interval> {
        let input = if DATE {
            date_to_timestamp(input as i32)?
        } else {
            input
        };
        // `timestamp_t::operator-` checks for overflow (times cannot overflow).
        let delta = input
            .checked_sub(median)
            .ok_or_else(|| Error::out_of_range("Overflow in timestamp subtraction"))?;
        let magnitude = delta
            .checked_abs()
            .ok_or_else(|| Error::out_of_range(format!("Overflow on abs({delta})")))?;
        Ok(interval_from_micros(magnitude))
    }

    /// `lo + (hi - lo) * d` on the intervals' microsecond totals.
    fn interpolate(lo: Interval, d: f64, hi: Interval) -> Result<Interval> {
        let lo = interval_micros(lo);
        let delta = interval_micros(hi) - lo;
        Ok(interval_from_micros(lo + (delta as f64 * d).round() as i64))
    }
}

/// `mad(x)` (DuckDB's `MedianAbsoluteDeviationOperation`).
struct Mad<M>(PhantomData<fn() -> M>);

/// The frames of at most this many rows whose deviations are computed, if they have little in
/// common with the one before.
const MAX_SELECTED_ROWS: usize = 1024;

impl<M: MadKind> Mad<M> {
    fn median(values: &mut impl OrderedValues<Fixed<M::Input>>, ranks: Interpolator) -> Result<M::Median> {
        let lo = values.nth(ranks.frn)?;
        let hi = values.nth(ranks.crn)?;
        M::median(lo, ranks.rn - ranks.frn as f64, hi, ranks.frn == ranks.crn)
    }

    /// The median of the deviations, of which `nth` returns the one at a rank.
    fn interpolate(
        ranks: Interpolator,
        mut nth: impl FnMut(usize) -> Result<M::Output>,
    ) -> Result<M::Output> {
        let lo = nth(ranks.frn)?;
        if ranks.frn == ranks.crn {
            return Ok(lo);
        }
        M::interpolate(lo, ranks.rn - ranks.frn as f64, nth(ranks.crn)?)
    }

    /// The result for `values`, which are partly put in order. `deviations` is overwritten.
    fn select(
        values: &mut [M::Input],
        q: &QuantileValue,
        deviations: &mut Vec<M::Output>,
    ) -> Result<M::Output> {
        let ranks = Interpolator::continuous(q, values.len());
        let median = Self::median(&mut StateValues::<Fixed<M::Input>>::new(values, false), ranks)?;
        deviations.clear();
        for &value in &*values {
            deviations.push(M::deviation(value, median)?);
        }
        let mut deviations = StateValues::<Fixed<M::Output>>::new(deviations, false);
        Self::interpolate(ranks, |rank| deviations.nth(rank))
    }

    /// The `rank`-th smallest deviation of the ordered `values` from `median`
    /// (`SelectUnionNth`). Those of the values up to the median grow away from it, as do those
    /// of the values above: this looks for how many of the former are among the smallest.
    fn nth_deviation(
        values: &mut impl OrderedValues<Fixed<M::Input>>,
        median: M::Median,
        rank: usize,
    ) -> Result<M::Output> {
        let lower = values.len().div_ceil(2);
        let upper = values.len() - lower;
        let mut deviation = |place: usize| M::deviation(values.nth(place)?, median);
        let (mut least, mut most) = ((rank + 1).saturating_sub(upper), (rank + 1).min(lower));
        while least < most {
            let from_lower = least.midpoint(most);
            let from_upper = rank + 1 - from_lower;
            let next = deviation(lower - 1 - from_lower)?;
            if next.sql_less(deviation(lower + from_upper - 1)?) {
                least = from_lower + 1;
            } else {
                most = from_lower;
            }
        }
        let from_upper = rank + 1 - least;
        if least == 0 {
            return deviation(lower + from_upper - 1);
        }
        let last = deviation(lower - least)?;
        if from_upper == 0 {
            return Ok(last);
        }
        let last_upper = deviation(lower + from_upper - 1)?;
        Ok(if last_upper.sql_less(last) {
            last
        } else {
            last_upper
        })
    }
}

impl<M: MadKind> Aggregate for Mad<M> {
    type State = Vec<M::Input>;

    fn initialize(&self) -> Self::State {
        Vec::new()
    }

    fn update(
        &self,
        inputs: &[Vector],
        input: AggregateInput<'_>,
        states: &mut States<'_, Self::State>,
        count: usize,
    ) -> Result<()> {
        let values = inputs[0].unified::<M::Input>();
        let mut grown = 0;
        for row in 0..count {
            if let Some(value) = values.get(row) {
                grown += push_charged(states.get(row), value);
            }
        }
        input.charge(grown)
    }

    fn combine(
        &self,
        source: &Self::State,
        target: &mut Self::State,
        input: AggregateInput<'_>,
    ) -> Result<()> {
        input.charge(extend_charged(target, source))
    }

    fn finalize(
        &self,
        state: &mut Self::State,
        input: AggregateInput<'_>,
        result: &mut Vector,
        row: usize,
    ) -> Result<()> {
        if state.is_empty() {
            result.set_null(row);
            return Ok(());
        }
        let bind = input.bind_data::<QuantileBindData>()?;
        result.values_mut::<M::Output>()[row] = Self::select(state, &bind.quantiles[0], &mut Vec::new())?;
        Ok(())
    }

    fn window(&self) -> Option<&dyn WindowAggregate> {
        Some(self)
    }

    // 2.0.1 `QuantileStateLayout` (mad has no quantile argument).
    fn state_type(&self, input: &StateTypeInput<'_>) -> Option<StateLayout> {
        quantile_state_layout(input)
    }

    fn export_states(
        &self,
        states: &StateExport<'_, Self::State>,
        _: AggregateInput<'_>,
        result: &mut Vector,
    ) -> Result<()> {
        export_buffered::<Fixed<M::Input>>(states, result)
    }

    fn import_states(
        &self,
        states: &mut StateImport<'_, Self::State>,
        _: AggregateInput<'_>,
        values: &Vector,
    ) -> Result<()> {
        import_buffered::<Fixed<M::Input>>(states, values)
    }
}

impl<M: MadKind> WindowAggregate for Mad<M> {
    fn partition_state(&self) -> Box<dyn Any + Send + Sync> {
        Box::new(OnceLock::<RankTree>::new())
    }

    fn thread_state(&self) -> Box<dyn Any + Send> {
        Box::new(SortedFrame::default())
    }

    fn evaluate(
        &self,
        input: AggregateInput<'_>,
        partition: &WindowPartitionInput<'_>,
        states: WindowStates<'_>,
        frames: &WindowFrames,
        result: &mut Vector,
    ) -> Result<()> {
        let bind = input.bind_data::<QuantileBindData>()?;
        let sorted = thread_state::<SortedFrame>(states.thread)?;
        let tree = shared_tree(states.partition)?;
        let partition = FrameValues::<Fixed<M::Input>>::new(partition)?;
        let (mut selected, mut deviations) = (Vec::new(), Vec::new());
        let mut last: &[WindowFrame] = &[];
        for (row, frames) in frames.rows().enumerate() {
            // Looking for a deviation takes many values of the order.
            let is_selected = width(frames) <= MAX_SELECTED_ROWS && is_new_frame(last, frames);
            last = frames;
            let deviation = if is_selected {
                selected.clear();
                selected.extend(
                    frames
                        .iter()
                        .flat_map(|frame| frame.rows())
                        .filter_map(|row| partition.get(row)),
                );
                if selected.is_empty() {
                    None
                } else {
                    Some(Self::select(&mut selected, &bind.quantiles[0], &mut deviations)?)
                }
            } else {
                let values = FrameOrder::new(&partition, frames, tree, sorted);
                if values.len() == 0 {
                    None
                } else {
                    let values = &mut WindowValues { values, desc: false };
                    let ranks = Interpolator::continuous(&bind.quantiles[0], values.len());
                    let median = Self::median(values, ranks)?;
                    Some(Self::interpolate(ranks, |rank| {
                        Self::nth_deviation(values, median, rank)
                    })?)
                }
            };
            match deviation {
                Some(deviation) => result.values_mut::<M::Output>()[row] = deviation,
                None => result.set_null(row),
            }
        }
        Ok(())
    }
}

/// DuckDB's `GetMedianAbsoluteDeviationAggregateFunctionInternal`.
fn mad_function(ty: &LogicalType) -> Result<AggregateFunction> {
    use LogicalTypeId as L;
    let (output, ops): (LogicalType, Arc<dyn AggregateOps>) = match ty.id() {
        L::Float => (ty.clone(), Arc::new(Typed(Mad::<FloatMad<f32>>(PhantomData)))),
        L::Double => (ty.clone(), Arc::new(Typed(Mad::<FloatMad<f64>>(PhantomData)))),
        L::Decimal => {
            let ops: Arc<dyn AggregateOps> = match ty.physical_type() {
                PhysicalType::Int16 => Arc::new(Typed(Mad::<DecimalMad<i16>>(PhantomData))),
                PhysicalType::Int32 => Arc::new(Typed(Mad::<DecimalMad<i32>>(PhantomData))),
                PhysicalType::Int64 => Arc::new(Typed(Mad::<DecimalMad<i64>>(PhantomData))),
                PhysicalType::Int128 => Arc::new(Typed(Mad::<DecimalMad<i128>>(PhantomData))),
                _ => {
                    return Err(Error::not_implemented(
                        "Unimplemented Median Absolute Deviation DECIMAL aggregate",
                    ));
                }
            };
            (ty.clone(), ops)
        }
        L::Date => (
            LogicalType::INTERVAL,
            Arc::new(Typed(Mad::<DateMad>(PhantomData))),
        ),
        L::Timestamp | L::TimestampTz | L::Time | L::TimeTz => (
            LogicalType::INTERVAL,
            Arc::new(Typed(Mad::<TemporalMad<false>>(PhantomData))),
        ),
        _ => {
            return Err(Error::not_implemented(
                "Unimplemented Median Absolute Deviation aggregate",
            ));
        }
    };
    let mut function = AggregateFunction::new(
        "mad",
        vec![ty.clone()],
        output,
        roastedduck_function::aggregate::Unbound,
    )
    .order_independent()
    // `GetMedianAbsoluteDeviationAggregateFunction` marks it fallible.
    .fallible();
    function.ops = ops;
    Ok(function.with_bind(|_, _| Ok(Some(Arc::new(QuantileBindData::median())))))
}

/// DATE inputs of `mad`, read as 32-bit days.
struct DateMad;

impl MadKind for DateMad {
    type Input = i32;
    type Median = i64;
    type Output = Interval;

    fn median(lo: i32, d: f64, hi: i32, exact: bool) -> Result<i64> {
        TemporalMad::<true>::median(i64::from(lo), d, i64::from(hi), exact)
    }

    fn deviation(input: i32, median: i64) -> Result<Interval> {
        TemporalMad::<true>::deviation(i64::from(input), median)
    }

    fn interpolate(lo: Interval, d: f64, hi: Interval) -> Result<Interval> {
        TemporalMad::<true>::interpolate(lo, d, hi)
    }
}

/// The `mad` set: DECIMAL plus FLOAT, DOUBLE and the temporal types.
pub fn mad_functions() -> Result<AggregateFunctionSet> {
    let mut set = AggregateFunctionSet::new("mad");
    set.add(AggregateFunction::unbound(
        vec![type_id(LogicalTypeId::Decimal)],
        type_id(LogicalTypeId::Decimal),
        |function, input| {
            let bound = mad_function(&input.argument_types[0])?;
            function.replace_with(bound);
            Ok(Some(Arc::new(QuantileBindData::median())))
        },
    ));
    for ty in [
        LogicalType::FLOAT,
        LogicalType::DOUBLE,
        LogicalType::DATE,
        LogicalType::TIMESTAMP,
        LogicalType::TIME,
        LogicalType::TIMESTAMP_TZ,
        LogicalType::TIME_TZ,
    ] {
        set.add(mad_function(&ty)?);
    }
    Ok(set.renamed("mad"))
}
