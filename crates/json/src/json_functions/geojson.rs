//! `GeoJSON` geometry fragments and DuckDB's normalized little-endian WKB.
//! `GeoJSON` has no M ordinate. All parts of an input geometry share one Z flag.

use roastedduck_common::{Error, Result};
use roastedduck_function::{FunctionState, ScalarFunction, ScalarFunctionSet};
use roastedduck_types::geometry::{self, GeometryType as Kind, MAX_RECURSION_DEPTH, VertexType};
use roastedduck_types::{DataChunk, LogicalType, Vector};

use crate::json_executors::{ColumnBuilder, StrBuilder, StrInput, unary_execute};
use crate::json_type;
use crate::yyjson::{Doc, ValId, ValType, tag, write_f64, write_string};

const NAMES: [&str; 8] = [
    "",
    "Point",
    "LineString",
    "Polygon",
    "MultiPoint",
    "MultiLineString",
    "MultiPolygon",
    "GeometryCollection",
];

fn name(kind: Kind) -> &'static str {
    NAMES[kind as usize]
}

fn kind_of(text: &[u8]) -> Option<Kind> {
    (1..=7)
        .filter_map(Kind::from_id)
        .find(|&k| name(k).as_bytes() == text)
}

/// Geometry recognition during inference is structural. A malformed
/// position is diagnosed when the requested column is converted.
pub(crate) fn is_geometry(doc: &Doc<'_>, v: ValId) -> bool {
    let Some(kind) = doc
        .obj_getn(v, b"type")
        .filter(|&t| doc.is_str(t))
        .and_then(|t| kind_of(doc.str(t)))
    else {
        return false;
    };
    let key: &[u8] = if kind == Kind::GeometryCollection {
        b"geometries"
    } else {
        b"coordinates"
    };
    doc.obj_getn(v, key).is_some_and(|value| doc.is_arr(value))
}

fn invalid(reason: impl std::fmt::Display) -> Error {
    Error::invalid_input(format!("Invalid GeoJSON: {reason}"))
}

fn comma(out: &mut Vec<u8>, first: &mut bool) {
    if !*first {
        out.push(b',');
    }
    *first = false;
}

/// The count and coordinate readers are bounded by the actual input. Never
/// allocate based on a WKB count before consuming its contents.
struct Reader<'a>(&'a [u8]);

impl Reader<'_> {
    fn read<const N: usize>(&mut self) -> Result<[u8; N]> {
        let Some((part, rest)) = self.0.split_first_chunk::<N>() else {
            return Err(Error::invalid_input("Unexpected end of WKB"));
        };
        self.0 = rest;
        Ok(*part)
    }

    fn header(&mut self) -> Result<(Kind, VertexType)> {
        let header = geometry::get_type(self.0)?;
        self.read::<5>()?;
        Ok(header)
    }

    fn count(&mut self) -> Result<u32> {
        self.read().map(u32::from_le_bytes)
    }

    fn position(&mut self, vertex: VertexType, skip_empty: bool, out: &mut Vec<u8>) -> Result<bool> {
        let x = f64::from_le_bytes(self.read()?);
        let y = f64::from_le_bytes(self.read()?);
        let z = if vertex.has_z() {
            Some(f64::from_le_bytes(self.read()?))
        } else {
            None
        };
        if vertex.has_m() {
            self.read::<8>()?;
        }
        if skip_empty && x.is_nan() && y.is_nan() {
            return Ok(false);
        }
        out.push(b'[');
        write_f64(out, x);
        out.push(b',');
        write_f64(out, y);
        if let Some(z) = z {
            out.push(b',');
            write_f64(out, z);
        }
        out.push(b']');
        Ok(true)
    }

    fn coordinates(&mut self, kind: Kind, vertex: VertexType, out: &mut Vec<u8>) -> Result<()> {
        if kind == Kind::Point {
            if !self.position(vertex, true, out)? {
                out.extend_from_slice(b"[]");
            }
            return Ok(());
        }
        out.push(b'[');
        let mut first = true;
        for _ in 0..self.count()? {
            let start = out.len();
            let was_first = first;
            comma(out, &mut first);
            match kind {
                Kind::LineString => {
                    self.position(vertex, false, out)?;
                }
                Kind::Polygon => self.coordinates(Kind::LineString, vertex, out)?,
                Kind::MultiPoint | Kind::MultiLineString | Kind::MultiPolygon => {
                    let (child, v) = self.header()?;
                    if child != part_type(kind) {
                        return Err(Error::invalid_input("Unexpected geometry type in WKB collection"));
                    }
                    if child == Kind::Point {
                        if !self.position(v, true, out)? {
                            out.truncate(start);
                            first = was_first;
                        }
                    } else {
                        self.coordinates(child, v, out)?;
                    }
                }
                _ => return Err(Error::invalid_input("Unsupported geometry type in WKB")),
            }
        }
        out.push(b']');
        Ok(())
    }

    fn geometry(&mut self, out: &mut Vec<u8>, depth: u32) -> Result<()> {
        if depth >= MAX_RECURSION_DEPTH {
            return Err(Error::invalid_input(format!(
                "Geometry exceeds maximum recursion depth of {MAX_RECURSION_DEPTH}"
            )));
        }
        let (kind, vertex) = self.header()?;
        out.extend_from_slice(br#"{"type":"#);
        write_string(out, name(kind).as_bytes());
        if kind == Kind::GeometryCollection {
            out.extend_from_slice(br#","geometries":["#);
            let mut first = true;
            for _ in 0..self.count()? {
                comma(out, &mut first);
                self.geometry(out, depth + 1)?;
            }
            out.push(b']');
        } else {
            out.extend_from_slice(br#","coordinates":"#);
            self.coordinates(kind, vertex, out)?;
        }
        out.push(b'}');
        Ok(())
    }
}

pub(crate) fn write_geometry(wkb: &[u8], out: &mut Vec<u8>) -> Result<()> {
    Reader(wkb).geometry(out, 0)
}

fn part_type(kind: Kind) -> Kind {
    match kind {
        Kind::MultiPoint => Kind::Point,
        Kind::MultiLineString => Kind::LineString,
        Kind::MultiPolygon => Kind::Polygon,
        _ => Kind::Invalid,
    }
}

fn has_z(doc: &Doc<'_>, value: ValId, depth: u32) -> bool {
    if depth >= MAX_RECURSION_DEPTH {
        return false;
    }
    if doc.is_obj(value) {
        if let Some(parts) = doc.obj_getn(value, b"geometries").filter(|&v| doc.is_arr(v)) {
            return doc.arr_iter(parts).any(|v| has_z(doc, v, depth + 1));
        }
        return doc
            .obj_getn(value, b"coordinates")
            .is_some_and(|v| doc.is_arr(v) && has_z(doc, v, depth));
    }
    if doc.is_arr(value) {
        for child in doc.arr_iter(value) {
            if matches!(doc.get_type(child), ValType::Num | ValType::Raw) {
                return doc.len(value) >= 3;
            }
            if doc.is_arr(child) && has_z(doc, child, depth + 1) {
                return true;
            }
        }
    }
    false
}

fn ordinate(doc: &Doc<'_>, v: ValId) -> Option<f64> {
    match doc.tag(v) {
        tag::UINT => Some(doc.get_uint(v) as f64),
        tag::SINT => Some(doc.get_sint(v) as f64),
        tag::REAL => Some(doc.get_real(v)),
        tag::RAW => std::str::from_utf8(doc.str(v)).ok()?.parse().ok(),
        _ => None,
    }
}

struct Writer {
    bytes: Vec<u8>,
    z: bool,
}

impl Writer {
    fn header(&mut self, kind: Kind) {
        self.bytes.push(1);
        self.bytes
            .extend_from_slice(&(kind as u32 + if self.z { 1000 } else { 0 }).to_le_bytes());
    }

    fn count(&mut self, len: usize) -> Result<()> {
        let n = u32::try_from(len).map_err(|_| invalid("too many coordinates"))?;
        self.bytes.extend_from_slice(&n.to_le_bytes());
        Ok(())
    }

    fn position(&mut self, doc: &Doc<'_>, pos: ValId, context: &str, allow_empty: bool) -> Result<()> {
        let dims = if self.z { 3 } else { 2 };
        let mut xyz = [0.0_f64; 3];
        if allow_empty && doc.is_arr(pos) && doc.len(pos) == 0 {
            xyz.fill(f64::NAN);
        } else {
            if !doc.is_arr(pos) || doc.len(pos) < 2 {
                return Err(invalid(format!(
                    "{context} position must be an array of at least 2 numbers"
                )));
            }
            for (slot, v) in xyz[..dims].iter_mut().zip(doc.arr_iter(pos)) {
                *slot = ordinate(doc, v)
                    .ok_or_else(|| invalid(format!("{context} position must contain only numbers")))?;
            }
        }
        for number in &xyz[..dims] {
            self.bytes.extend_from_slice(&number.to_le_bytes());
        }
        Ok(())
    }

    fn coordinates(&mut self, doc: &Doc<'_>, value: ValId, kind: Kind, context: &str) -> Result<()> {
        if kind == Kind::Point {
            return self.position(doc, value, context, context == "Point");
        }
        if !doc.is_arr(value) {
            return Err(invalid(format!("{context} coordinates are nested too shallowly")));
        }
        self.count(doc.len(value))?;
        for child in doc.arr_iter(value) {
            match kind {
                Kind::LineString => self.position(doc, child, context, false)?,
                Kind::Polygon => self.coordinates(doc, child, Kind::LineString, context)?,
                Kind::MultiPoint | Kind::MultiLineString | Kind::MultiPolygon => {
                    let part = part_type(kind);
                    self.header(part);
                    self.coordinates(doc, child, part, context)?;
                }
                _ => return Err(invalid("unsupported geometry type")),
            }
        }
        Ok(())
    }

    fn geometry(&mut self, doc: &Doc<'_>, v: ValId, depth: u32) -> Result<()> {
        if depth >= MAX_RECURSION_DEPTH {
            return Err(Error::invalid_input(format!(
                "GeoJSON geometry exceeds maximum recursion depth of {MAX_RECURSION_DEPTH}"
            )));
        }
        if !doc.is_obj(v) {
            return Err(invalid("geometry must be an object"));
        }
        let ty = doc
            .obj_getn(v, b"type")
            .filter(|&t| doc.is_str(t))
            .ok_or_else(|| invalid("geometry is missing a \"type\" string"))?;
        let kind = kind_of(doc.str(ty)).ok_or_else(|| {
            invalid(format!(
                "unknown geometry type \"{}\"",
                String::from_utf8_lossy(doc.str(ty))
            ))
        })?;
        self.header(kind);
        if kind == Kind::GeometryCollection {
            let parts = doc
                .obj_getn(v, b"geometries")
                .filter(|&t| doc.is_arr(t))
                .ok_or_else(|| invalid("GeometryCollection requires a \"geometries\" array"))?;
            self.count(doc.len(parts))?;
            for child in doc.arr_iter(parts) {
                self.geometry(doc, child, depth + 1)?;
            }
        } else {
            let coords = doc
                .obj_getn(v, b"coordinates")
                .filter(|&t| doc.is_arr(t))
                .ok_or_else(|| invalid(format!("{} requires a \"coordinates\" array", name(kind))))?;
            self.coordinates(doc, coords, kind, name(kind))?;
        }
        Ok(())
    }
}

pub(crate) fn from_geojson(doc: &Doc<'_>, v: ValId) -> Result<Vec<u8>> {
    let mut w = Writer {
        bytes: Vec::new(),
        z: has_z(doc, v, 0),
    };
    w.geometry(doc, v, 0)?;
    geometry::from_binary(&w.bytes, true)?.ok_or_else(|| invalid("invalid geometry"))
}

pub(crate) fn as_geojson(input: &Vector, count: usize) -> Result<Vector> {
    let source = StrInput::new(input);
    let mut builder = StrBuilder::default();
    let mut buf = Vec::new();
    for i in 0..if input.is_constant() { 1 } else { count } {
        if let Some(wkb) = source.get(i) {
            buf.clear();
            write_geometry(wkb, &mut buf)?;
            builder.push(&buf);
        } else {
            builder.push_null();
        }
    }
    let mut output = builder.finish(&json_type())?;
    if input.is_constant() || count == 1 {
        output.make_constant();
    }
    Ok(output)
}

fn as_geojson_rows(args: &DataChunk, _: &mut FunctionState, result: &mut Vector) -> Result<()> {
    *result = as_geojson(args.column(0), args.len())?;
    Ok(())
}

fn from_geojson_rows(args: &DataChunk, state: &mut FunctionState, result: &mut Vector) -> Result<()> {
    unary_execute(args, state, result, &mut |doc, val, out: &mut StrBuilder| {
        out.push(&from_geojson(doc, val)?);
        Ok(())
    })
}

pub(crate) fn functions() -> [ScalarFunctionSet; 2] {
    let mut write = ScalarFunctionSet::new("st_asgeojson");
    write.add(
        ScalarFunction::new(
            "st_asgeojson",
            vec![LogicalType::GEOMETRY],
            json_type(),
            as_geojson_rows,
        )
        .fallible(),
    );
    let mut read = ScalarFunctionSet::new("st_geomfromgeojson");
    for input in [LogicalType::VARCHAR, json_type()] {
        read.add(
            ScalarFunction::new(
                "st_geomfromgeojson",
                vec![input],
                LogicalType::GEOMETRY,
                from_geojson_rows,
            )
            .fallible(),
        );
    }
    [write, read]
}

/// Validation is done on SET so a failed update cannot change later writes.
pub fn geometry_format_option() -> roastedduck_function::ExtensionOption {
    roastedduck_function::ExtensionOption {
        name: "json_geometry_format".to_owned(),
        description: "How GEOMETRY values are written to JSON: 'wkt' for Well-Known Text, or 'geojson' for GeoJSON geometry objects. COPY ... TO ... (FORMAT GEOJSON) always writes GeoJSON regardless of this setting.".to_owned(),
        input_type: LogicalType::VARCHAR,
        default_value: roastedduck_types::Value::varchar("wkt"),
        set_function: Some(std::sync::Arc::new(|value| {
            if let Some(text) = value.as_bytes()
                && !text.eq_ignore_ascii_case(b"wkt") && !text.eq_ignore_ascii_case(b"geojson") {
                return Err(Error::invalid_input(roastedduck_common::byte_format!(
                    "Invalid value \"{text}\" for json_geometry_format, expected 'wkt' or 'geojson'"
                )));
            }
            Ok(())
        })),
        global_by_default: false,
    }
}

pub(crate) fn write_geojson() -> bool {
    roastedduck_function::file_system::opener()
        .and_then(|client| client.settings())
        .and_then(|settings| settings.current_setting("json_geometry_format").ok())
        .is_some_and(|v| {
            v.as_bytes()
                .is_some_and(|text| text.eq_ignore_ascii_case(b"geojson"))
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::yyjson::JsonArena;

    fn parse(bytes: &[u8]) -> Result<Vec<u8>> {
        let mut arena = JsonArena::default();
        let root = crate::json_common::read_document(&mut arena, bytes)?.root;
        from_geojson(&arena.doc(), root)
    }

    #[test]
    fn mixed_dimensions_promote_entire_collection() -> Result<()> {
        let wkb = parse(br#"{"type":"GeometryCollection","geometries":[{"type":"Point","coordinates":[1,2]},{"type":"LineString","coordinates":[[3,4],[5,6,7,8]]}]}"#)?;
        let mut out = Vec::new();
        write_geometry(&wkb, &mut out)?;
        assert_eq!(out,br#"{"type":"GeometryCollection","geometries":[{"type":"Point","coordinates":[1.0,2.0,0.0]},{"type":"LineString","coordinates":[[3.0,4.0,0.0],[5.0,6.0,7.0]]}]}"#);
        assert_eq!(parse(&out)?, wkb);
        Ok(())
    }

    #[test]
    fn truncated_input_and_untrusted_counts() -> Result<()> {
        let wkb = geometry::from_text(b"MULTIPOLYGON (((0 0,1 0,1 1,0 0)))")?;
        for end in 0..wkb.len() {
            assert!(write_geometry(&wkb[..end], &mut Vec::new()).is_err());
        }
        assert!(write_geometry(&[1, 2, 0, 0, 0, 255, 255, 255, 255], &mut Vec::new()).is_err());
        Ok(())
    }

    #[test]
    fn skip_empty_points_and_measures() -> Result<()> {
        let wkb = geometry::from_text(b"MULTIPOINT M (EMPTY, (1 2 9), EMPTY, (3 4 8), EMPTY)")?;
        let mut out = Vec::new();
        write_geometry(&wkb, &mut out)?;
        assert_eq!(
            out,
            br#"{"type":"MultiPoint","coordinates":[[1.0,2.0],[3.0,4.0]]}"#
        );
        Ok(())
    }
}
