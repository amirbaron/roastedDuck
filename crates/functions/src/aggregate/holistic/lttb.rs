//! `lttb` (DuckDB 2.0.1's `extension/core_functions/aggregate/holistic/lttb.cpp`): Largest
//! Triangle Three Buckets downsampling. Buffers every `(x, y)` point in insertion order
//! (callers order them by x, `lttb(x, y, n ORDER BY x)`) and selects at most `n`
//! representative points at finalize time, returned as a `LIST(STRUCT(x, y))`.

use std::any::Any;
use std::marker::PhantomData;
use std::sync::Arc;

use roastedduck_common::{Error, Result};
use roastedduck_function::aggregate::state_export::struct_fields_mut;
use roastedduck_function::aggregate::{
    Aggregate, AggregateInput, StateExport, StateImport, StateLayout, StateTypeInput, States, Typed,
};
use roastedduck_function::cast::ValueCast;
use roastedduck_function::{AggregateFunction, AggregateFunctionSet, BindInput, FunctionData};
use roastedduck_types::{LogicalType, NativeType, Value, Vector};

use crate::aggregate::nested::list::{append_list, list_parts};

/// `LTTBBindData`: the constant target point count.
#[derive(Debug, PartialEq, Eq)]
struct LttbBindData {
    n: u64,
}

impl FunctionData for LttbBindData {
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

/// An axis value converted to DOUBLE (`LTTBAxis`). Timestamp axes (`i64`) are taken
/// relative to the first point: absolute epoch values do not fit the 53-bit mantissa, and a
/// translation does not change any triangle area.
trait Axis: NativeType + Copy + Send + Sync {
    fn to_double(self, origin: Self) -> f64;
}

impl Axis for f32 {
    fn to_double(self, _: Self) -> f64 {
        f64::from(self)
    }
}

impl Axis for f64 {
    fn to_double(self, _: Self) -> f64 {
        self
    }
}

impl Axis for i64 {
    #[allow(clippy::cast_precision_loss, reason = "Hugeint::Cast<double>")]
    fn to_double(self, origin: Self) -> f64 {
        // Infinity timestamps are INT64_MIN/MAX, so the difference is taken as a HUGEINT.
        (i128::from(self) - i128::from(origin)) as f64
    }
}

/// One buffered point. Updates only buffer complete points; imported states may hold NULL
/// points or NULL coordinates, which are kept (and exported) but never read.
#[derive(Clone, Copy)]
struct Point<X, Y> {
    x: X,
    y: Y,
    /// Bit 0: the point is NULL; bit 1: x is NULL; bit 2: y is NULL.
    nulls: u8,
}

impl<X, Y> Point<X, Y> {
    fn is_complete(&self) -> bool {
        self.nulls == 0
    }
}

struct Lttb<X, Y>(PhantomData<fn() -> (X, Y)>);

impl<X: Axis, Y: Axis> Lttb<X, Y> {
    /// Writes the points into the STRUCT(x, y) vector `target` from row `offset`.
    fn write_points(points: &[Point<X, Y>], target: &mut Vector, offset: usize) -> Result<()> {
        let fields = struct_fields_mut(target)?;
        let rows = || (offset..).zip(points);
        let xs = fields[0].values_mut::<X>();
        for (row, point) in rows() {
            xs[row] = point.x;
        }
        let ys = fields[1].values_mut::<Y>();
        for (row, point) in rows() {
            ys[row] = point.y;
        }
        for (row, point) in rows() {
            if point.nulls & 2 != 0 {
                fields[0].set_null(row);
            }
            if point.nulls & 4 != 0 {
                fields[1].set_null(row);
            }
        }
        for (row, point) in rows() {
            if point.nulls & 1 != 0 {
                target.set_null(row);
            }
        }
        Ok(())
    }

    /// The indexes of the points `LTTBFinalize` keeps out of the complete `points`.
    fn select(points: &[Point<X, Y>], n: u64) -> Result<Vec<usize>> {
        let v = points.len();
        if v as u64 <= n {
            return Ok((0..v).collect());
        }
        // The selected point indices must fit in the selection vector entries.
        if v as u64 > u64::from(u32::MAX) {
            return Err(Error::out_of_range(format!(
                "lttb: cannot downsample a group of more than {} points",
                u32::MAX
            )));
        }
        #[allow(clippy::cast_possible_truncation, reason = "n < v, a usize")]
        let n = n as usize;
        if n < 3 {
            return Ok(vec![0, v - 1]);
        }
        let x_origin = points[0].x;
        let y_origin = points[0].y;
        let to_x = |index: usize| points[index].x.to_double(x_origin);
        let to_y = |index: usize| points[index].y.to_double(y_origin);

        // The first point, one per middle bucket, then the last point.
        let mut sel = Vec::with_capacity(n);
        sel.push(0);
        #[allow(clippy::cast_precision_loss, reason = "LTTBFinalize computes in double")]
        let width = (v - 2) as f64 / (n - 2) as f64;
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            clippy::cast_precision_loss,
            reason = "static_cast<idx_t>(std::floor(multiplier * width)) + 1"
        )]
        let bucket_index = |multiplier: usize| (multiplier as f64 * width).floor() as usize + 1;
        let mut prev_idx = 0;
        for i in 1..n - 1 {
            let next_beg = bucket_index(i);
            let next_end = bucket_index(i + 1).min(v);
            let curr_beg = bucket_index(i - 1);
            let curr_end = bucket_index(i).min(v);

            let next_len = next_end - next_beg;
            let mut avg_x = 0.0;
            let mut avg_y = 0.0;
            for j in next_beg..next_end {
                avg_x += to_x(j);
                avg_y += to_y(j);
            }
            #[allow(clippy::cast_precision_loss, reason = "LTTBFinalize")]
            {
                avg_x /= next_len as f64;
                avg_y /= next_len as f64;
            }

            let mut max_area = -1.0;
            let mut best_idx = curr_beg;
            let (ax, ay) = (to_x(prev_idx), to_y(prev_idx));
            let (bx, by) = (avg_x, avg_y);
            for curr_idx in curr_beg..curr_end {
                let (cx, cy) = (to_x(curr_idx), to_y(curr_idx));
                let area = ((ax - bx) * (cy - ay) - (ax - cx) * (by - ay)).abs() * 0.5;
                if area > max_area {
                    max_area = area;
                    best_idx = curr_idx;
                }
            }
            sel.push(best_idx);
            prev_idx = best_idx;
        }
        sel.push(v - 1);
        Ok(sel)
    }
}

impl<X: Axis, Y: Axis> Aggregate for Lttb<X, Y> {
    type State = Vec<Point<X, Y>>;

    fn initialize(&self) -> Self::State {
        Vec::new()
    }

    // `LTTBUpdate`: packs (x, y) into points; points with a NULL coordinate are skipped.
    // The number of points (the third argument) is only read at bind time.
    fn update(
        &self,
        inputs: &[Vector],
        _: AggregateInput<'_>,
        states: &mut States<'_, Self::State>,
        count: usize,
    ) -> Result<()> {
        let xs = inputs[0].unified::<X>();
        let ys = inputs[1].unified::<Y>();
        for row in 0..count {
            if let (Some(x), Some(y)) = (xs.get(row), ys.get(row)) {
                states.get(row).push(Point { x, y, nulls: 0 });
            }
        }
        Ok(())
    }

    // `ListCombineFunction`: the source points are appended to the target's.
    fn combine(&self, source: &Self::State, target: &mut Self::State, _: AggregateInput<'_>) -> Result<()> {
        target.extend_from_slice(source);
        Ok(())
    }

    // `LTTBFinalize`: NULL without (complete) points; all of them up to `n`; otherwise the
    // first point, the largest triangle of each of the `n - 2` middle buckets and the last.
    fn finalize(
        &self,
        state: &mut Self::State,
        input: AggregateInput<'_>,
        result: &mut Vector,
        row: usize,
    ) -> Result<()> {
        let n = input.bind_data::<LttbBindData>()?.n;
        // `LTTBDropNullPoints`: imported states may contain NULL points.
        let complete: Vec<Point<X, Y>>;
        let points: &[Point<X, Y>] = if state.iter().all(Point::is_complete) {
            state
        } else {
            complete = state.iter().copied().filter(Point::is_complete).collect();
            &complete
        };
        if points.is_empty() {
            result.set_null(row);
            return Ok(());
        }
        let sel = Self::select(points, n)?;
        append_list(
            result,
            row,
            |child, offset| {
                let children = child
                    .struct_children_mut()
                    .ok_or_else(|| Error::internal("lttb result is not a STRUCT list"))?;
                let (xs, ys) = children.split_at_mut(1);
                let xs = xs[0].values_mut::<X>();
                for (i, &index) in sel.iter().enumerate() {
                    xs[offset + i] = points[index].x;
                }
                let ys = ys[0].values_mut::<Y>();
                for (i, &index) in sel.iter().enumerate() {
                    ys[offset + i] = points[index].y;
                }
                Ok(())
            },
            sel.len(),
        )
    }

    // 2.0.1 `LTTBStateLayout`: the buffered points as the return type `LIST(STRUCT(x, y))`
    // (`StateListType`, NULL when empty), with the folded `n` as constant parameter 2.
    fn state_type(&self, input: &StateTypeInput<'_>) -> Option<StateLayout> {
        let mut layout = StateLayout::new(input.return_type.clone());
        if input.arguments.len() == 3
            && let Some(bind) = input
                .bind_data
                .and_then(|data| data.as_any().downcast_ref::<LttbBindData>())
        {
            #[allow(clippy::cast_possible_wrap, reason = "NumericCast<int64_t>(n), n is a BIGINT")]
            layout.constant_parameters.insert(2, Value::bigint(bind.n as i64));
        }
        Some(layout)
    }

    fn export_states(
        &self,
        states: &StateExport<'_, Self::State>,
        _: AggregateInput<'_>,
        result: &mut Vector,
    ) -> Result<()> {
        for (row, state) in states.iter() {
            if state.is_empty() {
                result.set_null(row);
            } else {
                append_list(
                    result,
                    row,
                    |child, offset| Self::write_points(state, child, offset),
                    state.len(),
                )?;
            }
        }
        Ok(())
    }

    // The import keeps NULL points and coordinates (no element filtering).
    fn import_states(
        &self,
        states: &mut StateImport<'_, Self::State>,
        _: AggregateInput<'_>,
        values: &Vector,
    ) -> Result<()> {
        let (entries, elements, size) = list_parts(values)?;
        let points = elements.flattened(size);
        let fields = points
            .struct_children()
            .ok_or_else(|| Error::internal("lttb state is not a STRUCT list"))?;
        let (xs, ys) = (fields[0].unified::<X>(), fields[1].unified::<Y>());
        for (row, state) in states.iter_mut() {
            let range = entries.values[entries.slot(row)].range();
            state.reserve(range.len());
            for element in range {
                let nulls = u8::from(points.is_null(element))
                    | (u8::from(!xs.is_valid(element)) << 1)
                    | (u8::from(!ys.is_valid(element)) << 2);
                state.push(Point {
                    x: xs.values[xs.slot(element)],
                    y: ys.values[ys.slot(element)],
                    nulls,
                });
            }
        }
        Ok(())
    }
}

/// `LTTBBind`: the number of points must be a constant of at least 2.
fn bind(_: &mut AggregateFunction, input: &BindInput<'_>) -> Result<Option<Arc<dyn FunctionData>>> {
    if input
        .argument_types
        .get(2)
        .is_some_and(|ty| ty.id() == roastedduck_types::LogicalTypeId::Unknown)
    {
        return Err(crate::parameter_not_resolved());
    }
    let Some(Some(value)) = input.constants.get(2) else {
        return Err(Error::binder(
            "lttb: the number of points (third argument) must be a constant",
        ));
    };
    if value.is_null() {
        return Err(Error::binder("lttb: the number of points must not be NULL"));
    }
    // `GetValue<int64_t>`.
    let n = value
        .default_cast_as(&LogicalType::BIGINT)?
        .as_i64()
        .ok_or_else(|| Error::internal("lttb: BIGINT cast without a value"))?;
    if n < 2 {
        return Err(Error::binder("lttb: the number of points must be at least 2"));
    }
    Ok(Some(Arc::new(LttbBindData { n: n.unsigned_abs() })))
}

/// `LTTBSerialize`.
fn serialize(
    serializer: &mut dyn roastedduck_serde::Serializer,
    bind_data: Option<&dyn FunctionData>,
    _: &AggregateFunction,
) -> Result<()> {
    let n = bind_data
        .and_then(|data| data.as_any().downcast_ref::<LttbBindData>())
        .ok_or_else(|| Error::internal("lttb without its bind data"))?
        .n;
    serializer.write_property(100, "n", &n)
}

/// `GetLTTBFunction`: `lttb(x, y, n BIGINT) -> STRUCT(x, y)[]`.
fn overload<X: Axis, Y: Axis>(x_type: &LogicalType, y_type: &LogicalType) -> AggregateFunction {
    let point = LogicalType::struct_type(vec![
        ("x".into(), x_type.clone()),
        ("y".into(), y_type.clone()),
    ]);
    let mut function = AggregateFunction::new(
        "lttb",
        vec![x_type.clone(), y_type.clone(), LogicalType::BIGINT],
        LogicalType::list(point),
        Typed(Lttb::<X, Y>(PhantomData)),
    )
    .with_named_parameters(&["x", "y", "n"])
    .with_bind(bind);
    function.serialize = Some(Arc::new(serialize));
    function.deserialize = Some(|d, _, _| {
        let n = d.read_property::<u64>(100, "n")?;
        if n < 2 {
            return Err(Error::serialization("LTTB requires at least two points"));
        }
        Ok(Some(Arc::new(LttbBindData { n })))
    });
    function
}

/// `LttbFun::GetFunctions`: x of FLOAT, DOUBLE or a TIMESTAMP type; y of FLOAT or DOUBLE.
pub fn lttb_functions() -> AggregateFunctionSet {
    let mut set = AggregateFunctionSet::new("lttb");
    let float = LogicalType::FLOAT;
    let double = LogicalType::DOUBLE;
    set.add(overload::<f32, f32>(&float, &float));
    set.add(overload::<f32, f64>(&float, &double));
    set.add(overload::<f64, f32>(&double, &float));
    set.add(overload::<f64, f64>(&double, &double));
    for x_type in [
        LogicalType::TIMESTAMP,
        LogicalType::TIMESTAMP_S,
        LogicalType::TIMESTAMP_MS,
        LogicalType::TIMESTAMP_NS,
        LogicalType::TIMESTAMP_TZ,
        LogicalType::TIMESTAMP_TZ_NS,
    ] {
        set.add(overload::<i64, f32>(&x_type, &float));
        set.add(overload::<i64, f64>(&x_type, &double));
    }
    set
}
