//! Turn a struct vector into one `GeoJSON` Feature per row. The COPY
//! rewrite keeps partition keys outside the struct for the file writer.

use std::any::Any;
use std::sync::Arc;

use super::{Prepared, context_casts, convert, flat_parent, get_json_type};
use crate::json_executors::{ColumnBuilder, StrBuilder, StrInput, local_arena};
use crate::json_type;
use crate::yyjson::write_f64;
use roastedduck_common::{ByteString, Error, Result};
use roastedduck_function::cast::{CastFunctionSet, ValueCast};
use roastedduck_function::{
    BindInput, FunctionData, FunctionState, NullHandling, ScalarFunction, ScalarFunctionSet,
};
use roastedduck_types::geometry::{self, GeometryExtent};
use roastedduck_types::{DataChunk, LogicalType, LogicalTypeId, Vector};

pub(crate) const NAME: &str = "__internal_json_copy_to_geojson";

#[derive(Debug)]
struct FeatureData {
    casts: Arc<CastFunctionSet>,
    formats: super::formats::Formats,
    geometry: Option<usize>,
    id: Option<usize>,
    bbox: bool,
}

impl FunctionData for FeatureData {
    fn as_any(&self) -> &dyn Any {
        self
    }
    fn equals(&self, other: &dyn FunctionData) -> bool {
        other.as_any().downcast_ref::<Self>().is_some_and(|data| {
            self.geometry == data.geometry && self.id == data.id && self.bbox == data.bbox
        })
    }
}

fn column(
    input: &BindInput<'_>,
    fields: &[(ByteString, LogicalType)],
    index: usize,
    option: &str,
    default: impl FnOnce() -> Result<Option<usize>>,
) -> Result<Option<usize>> {
    let value = input
        .constant_argument(index)?
        .ok_or_else(|| Error::binder(format!("{NAME} column options must be constants")))?;
    if value.is_null() {
        return default();
    }
    let name = value
        .as_bytes()
        .filter(|_| value.logical_type().id() == LogicalTypeId::Varchar)
        .ok_or_else(|| Error::binder(format!("{NAME} column options must be VARCHAR or NULL")))?;
    if name.is_empty() {
        return Ok(None);
    }
    let found = fields.iter().position(|(key, _)| key.eq_ignore_ascii_case(name));
    if found.is_none() {
        let names: Vec<_> = fields.iter().map(|(key, _)| key.clone()).collect();
        return Err(Error::binder(roastedduck_common::byte_format!(
            "COPY ... TO ... (FORMAT GEOJSON) option {option} refers to column \"{name}\", which is not being written. Available columns: {}",
            ByteString::join(&names, ", ")
        )));
    }
    Ok(found)
}

fn bind(function: &mut ScalarFunction, input: &BindInput<'_>) -> Result<Option<Arc<dyn FunctionData>>> {
    let ty = &input.argument_types[0];
    if ty.id() == LogicalTypeId::Unknown {
        return Err(roastedduck_planner::expression_binder::parameter_not_resolved());
    }
    let Some(fields) = ty.struct_children().filter(|_| ty.id() == LogicalTypeId::Struct) else {
        return Err(Error::binder(format!("{NAME} is for internal use only")));
    };
    let geometry = column(input, fields, 3, "GEOMETRY_COLUMN", || {
        fields.iter().position(|(_,ty)|ty.id()==LogicalTypeId::Geometry).map(Some)
            .ok_or_else(|| Error::binder("COPY ... TO ... (FORMAT GEOJSON) requires a GEOMETRY column, but none of the columns being written has type GEOMETRY.\n Use GEOMETRY_COLUMN NULL to write features without a geometry instead."))
    })?;
    if let Some(i) = geometry {
        let (name, ty) = &fields[i];
        if ty.id() != LogicalTypeId::Geometry {
            return Err(Error::binder(roastedduck_common::byte_format!(
                "COPY ... TO ... (FORMAT GEOJSON) option GEOMETRY_COLUMN refers to column \"{name}\", which has type {ty} instead of GEOMETRY"
            )));
        }
    }
    let id = column(input, fields, 4, "ID_COLUMN", || {
        Ok(fields.iter().position(|(key, _)| key.eq_ignore_ascii_case(b"id")))
    })?;
    if geometry.is_some() && geometry == id {
        return Err(Error::binder(
            "COPY ... TO ... (FORMAT GEOJSON) cannot write the same column as both the geometry and the Feature id",
        ));
    }
    let Some(value) = input.constant_argument(5)? else {
        if input.argument_types[5].id() == LogicalTypeId::Unknown
            || input
                .arguments
                .and_then(|args| args.downcast_ref::<Vec<roastedduck_planner::Expression>>())
                .and_then(|args| args.get(5))
                .is_some_and(roastedduck_planner::Expression::has_parameter)
        {
            return Err(roastedduck_planner::expression_binder::parameter_not_resolved());
        }
        return Err(Error::binder("write_bbox must be a constant expression"));
    };
    let bbox = !value.is_null() && value.default_cast_as(&LogicalType::BOOLEAN)?.as_bool() == Some(true);
    function.arguments[0] = get_json_type(ty)?;
    Ok(Some(Arc::new(FeatureData {
        casts: context_casts(input),
        formats: super::formats::Formats::bind(input)?,
        geometry,
        id,
        bbox,
    })))
}

fn write_bbox(wkb: &[u8], buf: &mut Vec<u8>) -> Result<()> {
    let mut extent = GeometryExtent::empty();
    geometry::extent(wkb, &mut extent)?;
    if !extent.has_xy() {
        return Ok(());
    }
    buf.extend_from_slice(br#","bbox":["#);
    for (index, (x, y, z)) in [
        (extent.x_min, extent.y_min, extent.z_min),
        (extent.x_max, extent.y_max, extent.z_max),
    ]
    .into_iter()
    .enumerate()
    {
        if index != 0 {
            buf.push(b',');
        }
        write_f64(buf, x);
        buf.push(b',');
        write_f64(buf, y);
        if extent.has_z() {
            buf.push(b',');
            write_f64(buf, z);
        }
    }
    buf.push(b']');
    Ok(())
}

fn write_features(args: &DataChunk, state: &mut FunctionState, result: &mut Vector) -> Result<()> {
    let bind = state.bind_data.clone();
    let data = bind
        .as_deref()
        .and_then(|b| b.as_any().downcast_ref::<FeatureData>())
        .ok_or_else(|| Error::internal("Missing GeoJSON feature bind data"))?;
    let input = args.column(0);
    let constant = input.is_constant() || args.len() == 1;
    let count = if constant { 1 } else { args.len() };
    let payload = flat_parent(input.clone(), count);
    let bounds = data
        .geometry
        .filter(|_| data.bbox)
        .and_then(|i| payload.struct_children()?.get(i))
        .map(StrInput::new);
    let node = convert(&data.casts, &payload, count, true, Some(&data.formats))?;
    let Prepared::Struct(_, _, fields) = Prepared::new(&node) else {
        return Err(Error::internal("Expected a GeoJSON payload struct"));
    };
    let arena = local_arena(state);
    let mut builder = StrBuilder::default();
    let mut buf = Vec::new();
    for row in 0..count {
        if payload.is_null(row) {
            builder.push_null();
            continue;
        }
        buf.clear();
        buf.extend_from_slice(br#"{"type":"Feature""#);
        if let Some(i) = data.id {
            buf.extend_from_slice(br#","id":"#);
            fields[i].1.write(row, &mut buf, arena)?;
        }
        buf.extend_from_slice(br#","geometry":"#);
        if let Some(i) = data.geometry {
            fields[i].1.write(row, &mut buf, arena)?;
            if let Some(wkb) = bounds.as_ref().and_then(|b| b.get(row)) {
                write_bbox(wkb, &mut buf)?;
            }
        } else {
            buf.extend_from_slice(b"null");
        }
        buf.extend_from_slice(br#","properties":{"#);
        let mut first = true;
        for (index, (key, child)) in fields.iter().enumerate() {
            if Some(index) == data.id || Some(index) == data.geometry {
                continue;
            }
            if !first {
                buf.push(b',');
            }
            first = false;
            buf.extend_from_slice(key);
            child.write(row, &mut buf, arena)?;
        }
        buf.extend_from_slice(b"}}");
        builder.push(&buf);
    }
    *result = builder.finish(&json_type())?;
    if constant {
        result.make_constant();
    }
    Ok(())
}

pub(crate) fn function() -> ScalarFunctionSet {
    let mut function = ScalarFunction::new(
        NAME,
        vec![
            LogicalType::ANY,
            LogicalType::VARCHAR,
            LogicalType::VARCHAR,
            LogicalType::VARCHAR,
            LogicalType::VARCHAR,
            LogicalType::BOOLEAN,
        ],
        json_type(),
        write_features,
    )
    .with_bind(bind)
    .fallible();
    function.null_handling = NullHandling::Special;
    let mut set = ScalarFunctionSet::new(NAME);
    set.add(function);
    set
}
