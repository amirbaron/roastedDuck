//! PostgreSQL's types and the DuckDB types they are read as (`postgres_utils.cpp`).
use roastedduck_common::{Error, Result};
use roastedduck_types::{LogicalType, LogicalTypeId as L};

/// How a value differs from the plain encoding of its DuckDB type
/// (`PostgresTypeAnnotation`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Annotation {
    #[default]
    Standard,
    /// The server converts the value, as its binary form is not known here.
    CastToVarchar,
    NumericAsDouble,
    /// A row's page and position, read as a row id.
    Ctid,
    Jsonb,
    /// Blank-padded: trailing spaces are not part of the value.
    FixedLengthChar,
    Point,
    Line,
    LineSegment,
    Box,
    Path,
    Polygon,
    Circle,
    /// Hexadecimal text without the `\x` prefix (Redshift's VARBYTE).
    HexBlob,
    /// A number of months (Redshift).
    IntervalYearToMonth,
    /// A number of microseconds (Redshift).
    IntervalDayToSecond,
    /// Without a binary format or a cast to VARCHAR (Redshift's HLLSKETCH).
    TextProtocolOnly,
}

/// What reading and writing a value needs to know beyond its DuckDB type.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PostgresType {
    pub oid: u32,
    pub annotation: Annotation,
    pub children: Vec<PostgresType>,
}

impl PostgresType {
    pub fn annotated(annotation: Annotation) -> Self {
        Self {
            annotation,
            ..Self::default()
        }
    }

    /// The type of a column created from a DuckDB type (`CreateEmptyPostgresType`).
    pub fn created(ty: &LogicalType) -> Self {
        let children = match ty.id() {
            L::Struct => ty
                .struct_children()
                .unwrap_or_default()
                .iter()
                .map(|(_, child)| Self::created(child))
                .collect(),
            L::List => ty
                .child_type()
                .map(|child| {
                    let mut created = Self::created(child);
                    if child.id() != L::List {
                        created.oid = scalar_oid(child).unwrap_or_default();
                    }
                    created
                })
                .into_iter()
                .collect(),
            _ => Vec::new(),
        };
        Self {
            children,
            ..Self::default()
        }
    }
}

/// The settings that change how types are read (`PostgresTypeConfig`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools, reason = "independent settings")]
pub struct TypeOptions {
    pub array_as_varchar: bool,
    pub numeric_as_varchar: bool,
    pub numeric_nan_as_null: bool,
}

impl Default for TypeOptions {
    fn default() -> Self {
        Self {
            array_as_varchar: false,
            numeric_as_varchar: false,
            numeric_nan_as_null: true,
        }
    }
}

/// A type as the server's catalog or a result describes it (`PostgresTypeData`).
#[derive(Clone, Debug, Default)]
pub struct TypeName {
    pub name: String,
    /// The schema in which a user-defined type is looked up; empty if it is not known.
    pub schema: String,
    pub modifier: i64,
    pub dimensions: usize,
    /// Some type names mean something else on a Redshift server.
    pub redshift: bool,
}

/// Finds a user-defined type by its schema and name.
pub type CustomTypes<'a> = dyn Fn(&str, &str) -> Result<Option<(LogicalType, PostgresType)>> + 'a;

/// The DuckDB type of a PostgreSQL type (`TypeToLogicalType`).
pub fn logical_type(
    ty: &TypeName,
    options: TypeOptions,
    custom: &CustomTypes<'_>,
) -> Result<(LogicalType, PostgresType)> {
    if ty.redshift
        && let Some(found) = redshift_type(&ty.name)?
    {
        return Ok(found);
    }
    if let Some(element) = ty.name.strip_prefix('_') {
        return array_type(ty, element, options, custom);
    }
    let standard = |ty| Ok((ty, PostgresType::default()));
    let annotated = |ty, annotation| Ok((ty, PostgresType::annotated(annotation)));
    let coordinates = || LogicalType::list(LogicalType::DOUBLE);
    match ty.name.as_str() {
        "bool" => standard(LogicalType::BOOLEAN),
        "int2" => standard(LogicalType::SMALLINT),
        "int4" => standard(LogicalType::INTEGER),
        "int8" => standard(LogicalType::BIGINT),
        "oid" => standard(LogicalType::UINTEGER),
        "float4" => standard(LogicalType::FLOAT),
        "float8" => standard(LogicalType::DOUBLE),
        "numeric" => Ok(numeric_type(ty.modifier, options)),
        "char" | "bpchar" => annotated(LogicalType::VARCHAR, Annotation::FixedLengthChar),
        "varchar" | "text" | "json" => standard(LogicalType::VARCHAR),
        "jsonb" => annotated(LogicalType::VARCHAR, Annotation::Jsonb),
        "geometry" => standard(postgis_type(ty.modifier)?),
        "date" => standard(LogicalType::DATE),
        "bytea" => standard(LogicalType::BLOB),
        "time" => standard(LogicalType::TIME),
        "timetz" => standard(LogicalType::TIME_TZ),
        "timestamp" => standard(LogicalType::TIMESTAMP),
        "timestamptz" => standard(LogicalType::TIMESTAMP_TZ),
        "interval" => standard(LogicalType::INTERVAL),
        "uuid" => standard(LogicalType::UUID),
        "point" => annotated(
            LogicalType::struct_type(vec![
                ("x".into(), LogicalType::DOUBLE),
                ("y".into(), LogicalType::DOUBLE),
            ]),
            Annotation::Point,
        ),
        "line" => annotated(coordinates(), Annotation::Line),
        "lseg" => annotated(coordinates(), Annotation::LineSegment),
        "box" => annotated(coordinates(), Annotation::Box),
        "path" => annotated(coordinates(), Annotation::Path),
        "polygon" => annotated(coordinates(), Annotation::Polygon),
        "circle" => annotated(coordinates(), Annotation::Circle),
        name => {
            if !ty.schema.is_empty()
                && let Some(found) = custom(&ty.schema, name)?
            {
                return Ok(found);
            }
            annotated(LogicalType::VARCHAR, Annotation::CastToVarchar)
        }
    }
}

/// `logical_type` where user-defined types cannot be looked up: they are read as VARCHAR.
pub fn builtin_type(ty: &TypeName, options: TypeOptions) -> Result<(LogicalType, PostgresType)> {
    logical_type(ty, options, &|_, _| Ok(None))
}

fn array_type(
    ty: &TypeName,
    element: &str,
    options: TypeOptions,
    custom: &CustomTypes<'_>,
) -> Result<(LogicalType, PostgresType)> {
    if options.array_as_varchar {
        return Ok((
            LogicalType::VARCHAR,
            PostgresType::annotated(Annotation::CastToVarchar),
        ));
    }
    let element = TypeName {
        name: element.to_owned(),
        schema: ty.schema.clone(),
        modifier: ty.modifier,
        dimensions: 0,
        redshift: false,
    };
    let (mut child, mut child_type) = logical_type(&element, options, custom)?;
    if child_type.oid == 0 {
        child_type.oid = name_to_oid(&element.name);
    }
    for _ in 0..ty.dimensions.max(1) {
        child = LogicalType::list(child);
        child_type = PostgresType {
            children: vec![child_type],
            ..PostgresType::default()
        };
    }
    Ok((child, child_type))
}

/// NUMERIC has a DECIMAL type only if it is declared with a precision that DECIMAL has.
fn numeric_type(modifier: i64, options: TypeOptions) -> (LogicalType, PostgresType) {
    let width = ((modifier - 4) >> 16) & 0xffff;
    // The scale is an 11-bit signed number.
    let scale = (((modifier - 4) & 0x7ff) ^ 1024) - 1024;
    if modifier != -1 && (1..=38).contains(&width) && (0..=width).contains(&scale) {
        return (
            LogicalType::decimal(width as u8, scale as u8),
            PostgresType::default(),
        );
    }
    if options.numeric_as_varchar {
        (
            LogicalType::VARCHAR,
            PostgresType::annotated(Annotation::CastToVarchar),
        )
    } else {
        (
            LogicalType::DOUBLE,
            PostgresType::annotated(Annotation::NumericAsDouble),
        )
    }
}

/// `geometry(TYPE, SRID)` keeps the SRID in bits 8 to 27 of its modifier.
fn postgis_type(modifier: i64) -> Result<LogicalType> {
    let srid = (modifier & 0x0FFF_FF00) >> 8;
    if modifier > 0 && srid > 0 {
        LogicalType::geometry_with_crs(format!("EPSG:{srid}"))
    } else {
        Ok(LogicalType::GEOMETRY)
    }
}

/// The types that only Redshift has, or that it has under a name with another meaning.
fn redshift_type(name: &str) -> Result<Option<(LogicalType, PostgresType)>> {
    let json = || LogicalType::VARCHAR.with_alias("JSON");
    let (ty, annotation) = match name {
        // The modifier has another layout than PostGIS's, without the SRID.
        "geometry" => (LogicalType::GEOMETRY, Annotation::Standard),
        "geography" => (LogicalType::geometry_with_crs("EPSG:4326")?, Annotation::Standard),
        "intervaly2m" => (LogicalType::INTERVAL, Annotation::IntervalYearToMonth),
        "intervald2s" => (LogicalType::INTERVAL, Annotation::IntervalDayToSecond),
        "varbyte" => (LogicalType::BLOB, Annotation::HexBlob),
        // `SUPER::VARCHAR` is NULL unless the value is a string, but its output is JSON.
        "super" => (json(), Annotation::Standard),
        "hllsketch" => (json(), Annotation::TextProtocolOnly),
        _ => return Ok(None),
    };
    Ok(Some((ty, PostgresType::annotated(annotation))))
}

/// The name in `pg_type` of a type as `information_schema` spells it (`DataTypeToTypeName`).
pub fn catalog_name(data_type: &str) -> &str {
    const NAMES: &[(&str, &str)] = &[
        ("boolean", "bool"),
        ("smallint", "int2"),
        ("integer", "int4"),
        ("bigint", "int8"),
        ("real", "float4"),
        ("double precision", "float8"),
        ("character varying", "varchar"),
        ("character", "bpchar"),
        ("\"char\"", "char"),
        ("time without time zone", "time"),
        ("time with time zone", "timetz"),
        ("timestamp without time zone", "timestamp"),
        ("timestamp with time zone", "timestamptz"),
        ("bit varying", "varbit"),
        // As Redshift's pg_get_late_binding_view_cols() spells them.
        ("binary varying", "varbyte"),
        ("interval year to month", "intervaly2m"),
        ("interval day to second", "intervald2s"),
    ];
    NAMES
        .iter()
        .find(|(name, _)| data_type.eq_ignore_ascii_case(name))
        .map_or(data_type, |(_, name)| name)
}

/// Types with a fixed OID, by the name under which an array's element is looked up.
const OIDS: &[(&str, u32)] = &[
    ("bool", 16),
    ("int2", 21),
    ("int4", 23),
    ("int8", 20),
    ("float4", 700),
    ("float8", 701),
    ("varchar", 1043),
    ("text", 25),
    ("bytea", 17),
    ("date", 1082),
    ("time", 1083),
    ("timestamp", 1114),
    ("timestamptz", 1184),
    ("interval", 1186),
    ("timetz", 1266),
    ("bit", 1560),
    ("uuid", 2950),
];

fn name_to_oid(name: &str) -> u32 {
    OIDS.iter()
        .find(|(known, _)| *known == name)
        .map_or(0, |(_, oid)| *oid)
}

/// The type name of a result column (`PostgresOidToName` and `RedshiftOidToName`). Results
/// name their types by OID; those not listed are read as VARCHAR.
pub fn oid_to_name(oid: u32, redshift: bool) -> &'static str {
    if redshift {
        let name = match oid {
            1188 => "intervaly2m",
            1190 => "intervald2s",
            2935 => "hllsketch",
            3000 | 3999 => "geometry",
            3001 => "geography",
            4000 => "super",
            6551 => "varbyte",
            _ => "",
        };
        if !name.is_empty() {
            return name;
        }
    }
    match oid {
        16 => "bool",
        21 => "int2",
        23 => "int4",
        20 => "int8",
        700 => "float4",
        701 => "float8",
        18 | 1042 => "char",
        25 | 1043 => "varchar",
        114 => "json",
        17 => "bytea",
        1082 => "date",
        1083 => "time",
        1114 => "timestamp",
        1186 => "interval",
        1266 => "timetz",
        1184 => "timestamptz",
        1560 => "bit",
        2950 => "uuid",
        1700 => "numeric",
        3802 => "jsonb",
        1000 => "_bool",
        1002 | 1014 => "_char",
        1016 => "_int8",
        1005 => "_int2",
        1007 => "_int4",
        1021 => "_float4",
        1022 => "_float8",
        1009 | 1015 => "_varchar",
        199 => "_json",
        3807 => "_jsonb",
        1231 => "_numeric",
        2951 => "_uuid",
        1182 => "_date",
        1183 => "_time",
        1115 => "_timestamp",
        1185 => "_timestamptz",
        1187 => "_interval",
        1270 => "_timetz",
        1561 => "_bit",
        _ => "unsupported_type",
    }
}

/// The OID that a value of a scalar type is written with (`SupportedPostgresOid` and
/// `ToPostgresOid`).
pub fn scalar_oid(ty: &LogicalType) -> Option<u32> {
    Some(match ty.id() {
        L::Boolean => 16,
        L::SmallInt => 21,
        L::Integer => 23,
        L::BigInt => 20,
        L::Float => 700,
        L::Double => 701,
        L::Varchar => 1043,
        L::Blob => 17,
        L::Date => 1082,
        L::Time => 1083,
        L::Timestamp => 1114,
        L::Interval => 1186,
        L::TimeTz => 1266,
        L::TimestampTz => 1184,
        L::Bit => 1560,
        L::Uuid => 2950,
        _ => return None,
    })
}

/// The OID of an array's innermost element (`ToPostgresOid`).
pub fn element_oid(ty: &LogicalType) -> Result<u32> {
    if ty.id() == L::List
        && let Some(child) = ty.child_type()
    {
        return element_oid(child);
    }
    scalar_oid(ty)
        .ok_or_else(|| Error::not_implemented(format!("Unsupported type for Postgres array copy: {ty}")))
}

/// The type in which a column is stored on the server (`ToPostgresType`).
pub fn stored_type(ty: &LogicalType) -> LogicalType {
    match ty.id() {
        L::Boolean
        | L::SmallInt
        | L::Integer
        | L::BigInt
        | L::Float
        | L::Double
        | L::Enum
        | L::Blob
        | L::Date
        | L::Decimal
        | L::Interval
        | L::Time
        | L::TimeTz
        | L::Timestamp
        | L::TimestampTz
        | L::Uuid
        | L::Varchar
        | L::Geometry => ty.clone(),
        L::List => ty.child_type().map_or(LogicalType::VARCHAR, |child| {
            LogicalType::list(stored_type(child))
        }),
        L::Struct => {
            let fields = ty.struct_children().unwrap_or_default();
            let stored = LogicalType::struct_type(
                fields
                    .iter()
                    .map(|(name, field)| (name.clone(), stored_type(field)))
                    .collect(),
            );
            match ty.alias() {
                Some(alias) => stored.with_alias(alias.clone()),
                None => stored,
            }
        }
        L::TimestampSec | L::TimestampMs | L::TimestampNs => LogicalType::TIMESTAMP,
        L::TinyInt => LogicalType::SMALLINT,
        L::UTinyInt | L::USmallInt | L::UInteger => LogicalType::BIGINT,
        L::UBigInt => LogicalType::decimal(20, 0),
        L::HugeInt => LogicalType::DOUBLE,
        _ => LogicalType::VARCHAR,
    }
}

/// The SQL name of a stored type (`TypeToString`).
pub fn type_sql(ty: &LogicalType) -> Result<String> {
    if ty.id() == L::Geometry
        && let Some(srid) = geometry_srid(ty)
    {
        return Ok(format!("geometry(Geometry, {srid})"));
    }
    if let Some(alias) = ty.alias() {
        return Ok(String::from_utf8_lossy(alias.as_bytes()).into_owned());
    }
    Ok(match ty.id() {
        L::Geometry => "GEOMETRY".into(),
        L::Float => "REAL".into(),
        L::Double => "FLOAT".into(),
        L::Blob => "BYTEA".into(),
        L::List => {
            let child = ty
                .child_type()
                .ok_or_else(|| Error::internal("Postgres list without child type"))?;
            format!("{}[]", type_sql(child)?)
        }
        L::Enum => {
            return Err(Error::not_implemented(
                "Enums in Postgres must be named - unnamed enums are not supported. Use CREATE TYPE to create a named enum.",
            ));
        }
        L::Struct => {
            return Err(Error::not_implemented(
                "Composite types in Postgres must be named - unnamed composite types are not supported. Use CREATE TYPE to create a named composite type.",
            ));
        }
        L::Map => return Err(Error::not_implemented("MAP type not supported in Postgres")),
        L::Union => return Err(Error::not_implemented("UNION type not supported in Postgres")),
        _ => ty.to_string(),
    })
}

/// The SRID of a geometry type whose coordinate system is named `authority:number`.
pub fn geometry_srid(ty: &LogicalType) -> Option<i32> {
    let Some(roastedduck_types::TypeInfo::Geo(info)) = ty.info() else {
        return None;
    };
    let crs = roastedduck_types::geometry::Crs::parse(&info.crs.definition).ok()?;
    let (_, number) = crs.identifier().split_once(':')?;
    let digits = number.len() - number.trim_start_matches(|c: char| c.is_ascii_digit()).len();
    number[..digits].parse().ok().filter(|srid| *srid > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read_as(name: &str, modifier: i64, dimensions: usize) -> (String, PostgresType) {
        let ty = TypeName {
            name: name.into(),
            modifier,
            dimensions,
            ..TypeName::default()
        };
        let (logical, postgres) = builtin_type(&ty, TypeOptions::default()).unwrap();
        (logical.to_string(), postgres)
    }

    #[test]
    fn numeric_needs_a_precision_that_decimal_has() {
        let modifier = |width: i64, scale: i64| (width << 16 | (scale & 0x7ff)) + 4;
        assert_eq!(read_as("numeric", modifier(10, 2), 0).0, "DECIMAL(10,2)");
        assert_eq!(read_as("numeric", modifier(38, 38), 0).0, "DECIMAL(38,38)");
        for unsupported in [-1, modifier(39, 0), modifier(5, -2), modifier(2, 4)] {
            let (ty, postgres) = read_as("numeric", unsupported, 0);
            assert_eq!(ty, "DOUBLE");
            assert_eq!(postgres.annotation, Annotation::NumericAsDouble);
        }
    }

    #[test]
    fn arrays_keep_the_oid_of_their_element() {
        let (ty, postgres) = read_as("_int4", -1, 2);
        assert_eq!(ty, "INTEGER[][]");
        assert_eq!(postgres.children[0].children[0].oid, 23);
        let (ty, postgres) = read_as("_inet", -1, 0);
        assert_eq!(ty, "VARCHAR[]");
        assert_eq!(postgres.children[0].annotation, Annotation::CastToVarchar);
    }

    #[test]
    fn a_geometry_modifier_holds_its_srid() {
        assert_eq!(
            read_as("geometry", (4326 << 8) | 4, 0).0,
            LogicalType::geometry_with_crs("EPSG:4326").unwrap().to_string()
        );
        assert_eq!(read_as("geometry", -1, 0).0, "GEOMETRY");
        let ty = LogicalType::geometry_with_crs("EPSG:4326").unwrap();
        assert_eq!(type_sql(&ty).unwrap(), "geometry(Geometry, 4326)");
    }
}
