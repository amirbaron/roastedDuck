//! The columns a schema is read as (`avro_type.cpp`).

use roastedduck_common::{ByteString, Error, ErrorKind, Result, stack};
use roastedduck_csv::multi_file::column_mapper::FileColumn;
use roastedduck_types::{LogicalType, LogicalTypeId, Value};

use super::decode::{Column, DecimalBytes, Decoded, Input, Plan};
use super::schema::{Annotations, Document, NamedType, Schema};

/// A type and how it is read.
struct Typed {
    plan: Plan,
    ty: LogicalType,
    /// The nested fields: those of a STRUCT or UNION, `list` or `key` and `value`.
    children: Vec<FileColumn>,
}

impl Typed {
    fn leaf(plan: Plan, ty: LogicalType) -> Self {
        Self {
            plan,
            ty,
            children: Vec::new(),
        }
    }

    fn null() -> Self {
        Self::leaf(Plan::Null, LogicalType::SQLNULL)
    }

    /// The nested field `name` of this type.
    fn column(self, name: impl Into<ByteString>, id: Option<i32>) -> (Plan, FileColumn) {
        let column = FileColumn {
            name: name.into(),
            logical_type: self.ty,
            identifier: id.map(Value::integer),
            children: self.children,
        };
        (self.plan, column)
    }
}

/// The columns of a file. The fields of a record at the root are the columns, also those of
/// one in a union with null.
#[derive(Debug)]
pub(super) struct Layout {
    pub columns: Vec<FileColumn>,
    plan: Plan,
    flat: bool,
}

impl Layout {
    pub(super) fn new(document: &Document) -> Result<Self> {
        let name = match &document.root {
            Schema::Named(index) => document.named[*index].name.as_str(),
            _ => "avro_schema",
        };
        let root = Types {
            document,
            parents: Vec::new(),
        }
        .resolve(&document.root)?;
        // An empty record is NULL, and has no fields to be the columns.
        let flat = root.ty.id() == LogicalTypeId::Struct;
        let (plan, column) = root.column(name, None);
        Ok(Self {
            columns: if flat { column.children } else { vec![column] },
            plan,
            flat,
        })
    }

    /// The decoder of the columns `ids` of this file.
    pub(super) fn rows(&self, ids: &[usize]) -> Rows {
        let fields = if self.flat {
            record(&self.plan)
        } else {
            std::slice::from_ref(&self.plan)
        };
        let mut positions = vec![None; fields.len()];
        let mut columns = Vec::with_capacity(ids.len());
        for &id in ids {
            positions[id] = Some(columns.len());
            columns.push((Column::new(&fields[id]), self.columns[id].logical_type.clone()));
        }
        Rows { columns, positions }
    }
}

/// The fields of the record in a plan that is flattened.
fn record(plan: &Plan) -> &[Plan] {
    match plan {
        Plan::Record(fields) => fields,
        Plan::Union(branches) => branches
            .iter()
            .find(|(_, member)| member.is_some())
            .map_or(&[], |(branch, _)| record(branch)),
        _ => &[],
    }
}

/// The values read of the columns of a file.
#[derive(Debug)]
pub(super) struct Rows {
    columns: Vec<(Column, LogicalType)>,
    /// The position in `columns` of each column of the file that is read.
    positions: Vec<Option<usize>>,
}

impl Rows {
    pub(super) fn read(&mut self, layout: &Layout, input: &mut Input<'_>) -> Decoded<()> {
        if layout.flat {
            self.read_record(&layout.plan, input)
        } else {
            self.read_field(0, &layout.plan, input)
        }
    }

    fn read_field(&mut self, index: usize, plan: &Plan, input: &mut Input<'_>) -> Decoded<()> {
        match self.positions[index] {
            Some(position) => self.columns[position].0.read(plan, input),
            None => plan.skip(input),
        }
    }

    fn read_record(&mut self, plan: &Plan, input: &mut Input<'_>) -> Decoded<()> {
        match plan {
            Plan::Record(fields) => fields
                .iter()
                .enumerate()
                .try_for_each(|(index, field)| self.read_field(index, field, input)),
            Plan::Union(branches) => {
                let (branch, member) = Plan::branch(branches, input)?;
                if member.is_some() {
                    return self.read_record(branch, input);
                }
                for (column, _) in &mut self.columns {
                    column.push_null();
                }
                branch.skip(input)
            }
            _ => plan.skip(input),
        }
    }

    /// The vectors of the columns, which then are empty.
    pub(super) fn finish(&mut self) -> Result<Vec<roastedduck_types::Vector>> {
        self.columns
            .iter_mut()
            .map(|(column, ty)| column.finish(ty))
            .collect()
    }
}

struct Types<'a> {
    document: &'a Document,
    /// The records around the type.
    parents: Vec<usize>,
}

impl Types<'_> {
    /// `TransformSchema` and `TransformAvroType`.
    fn resolve(&mut self, schema: &Schema) -> Result<Typed> {
        stack::grow(|| self.resolve_level(schema))
    }

    fn resolve_level(&mut self, schema: &Schema) -> Result<Typed> {
        Ok(match schema {
            Schema::Null => Typed::null(),
            Schema::Boolean => Typed::leaf(Plan::Boolean, LogicalType::BOOLEAN),
            Schema::Int(annotations) => int(annotations)?,
            Schema::Long(annotations) => long(annotations)?,
            Schema::Float => Typed::leaf(Plan::Float, LogicalType::FLOAT),
            Schema::Double => Typed::leaf(Plan::Double, LogicalType::DOUBLE),
            Schema::String => Typed::leaf(Plan::String, LogicalType::VARCHAR),
            Schema::Bytes(annotations) => match annotations.logical_type.as_deref() {
                None => Typed::leaf(Plan::Bytes, LogicalType::BLOB),
                Some("decimal") => decimal(annotations, DecimalBytes::Variable)?,
                Some(name) => return Err(unknown(name)),
            },
            Schema::Array {
                items,
                element_id,
                logical_type,
            } => {
                let item = self.resolve(items)?;
                if logical_type.as_deref() == Some("map") {
                    map_of_entries(item)?
                } else {
                    let (plan, column) = item.column("list", *element_id);
                    Typed {
                        plan: Plan::Array(Box::new(plan)),
                        ty: LogicalType::list(column.logical_type.clone()),
                        children: vec![column],
                    }
                }
            }
            Schema::Map {
                values,
                key_id,
                value_id,
            } => {
                let (plan, value) = self.resolve(values)?.column("value", *value_id);
                let (_, key) = Typed::leaf(Plan::String, LogicalType::VARCHAR).column("key", *key_id);
                Typed {
                    plan: Plan::Map(Box::new(plan)),
                    ty: LogicalType::map(key.logical_type.clone(), value.logical_type.clone()),
                    children: vec![key, value],
                }
            }
            Schema::Union(branches) => self.union(branches)?,
            Schema::Named(index) => self.named(*index)?,
        })
    }

    fn union(&mut self, schemas: &[Schema]) -> Result<Typed> {
        let mut members = Vec::new();
        let mut branches = Vec::with_capacity(schemas.len());
        for (index, schema) in schemas.iter().enumerate() {
            let (plan, member) = self.resolve(schema)?.column(format!("u{index}"), None);
            if member.logical_type.id() == LogicalTypeId::SqlNull {
                branches.push((plan, None));
            } else {
                let position = u8::try_from(members.len())
                    .ok()
                    .filter(|position| *position < u8::MAX)
                    .ok_or_else(|| Error::invalid_input("Avro union exceeds 255 non-null branches"))?;
                branches.push((plan, Some(position)));
                members.push(member);
            }
        }
        let plan = Plan::Union(branches);
        if members.is_empty() {
            return Ok(Typed::leaf(plan, LogicalType::SQLNULL));
        }
        if members.len() == 1 {
            let member = members.swap_remove(0);
            return Ok(Typed {
                plan,
                ty: member.logical_type,
                children: member.children,
            });
        }
        Ok(Typed {
            plan,
            ty: LogicalType::union_type(fields(&members)),
            children: members,
        })
    }

    fn named(&mut self, index: usize) -> Result<Typed> {
        let named = &self.document.named[index];
        match &named.ty {
            NamedType::Record(record) => {
                if self.parents.contains(&index) {
                    return Err(Error::invalid_input(format!(
                        "Recursive Avro types not supported: {}",
                        named.name
                    )));
                }
                self.parents.push(index);
                let mut plans = Vec::with_capacity(record.len());
                let mut children = Vec::with_capacity(record.len());
                for field in record {
                    let (plan, column) = self.resolve(&field.schema)?.column(field.name.as_str(), field.id);
                    plans.push(plan);
                    children.push(column);
                }
                self.parents.pop();
                if children.is_empty() {
                    return Ok(Typed::null());
                }
                Ok(Typed {
                    plan: Plan::Record(plans),
                    ty: LogicalType::struct_type(fields(&children)),
                    children,
                })
            }
            NamedType::Enum(symbols) => Ok(Typed::leaf(
                Plan::Enum(symbols.len()),
                LogicalType::enum_type(symbols.clone()),
            )),
            NamedType::Fixed { size, annotations } => match annotations.logical_type.as_deref() {
                None => Ok(Typed::leaf(Plan::Fixed(*size), LogicalType::BLOB)),
                Some("decimal") => decimal(annotations, DecimalBytes::Fixed(*size)),
                Some("uuid") if *size == 16 => Ok(Typed::leaf(Plan::Uuid, LogicalType::UUID)),
                Some("uuid") => Err(Error::new(
                    ErrorKind::InvalidConfiguration,
                    "logical type is uuid, but size != 16",
                )),
                Some(name) => Err(unknown(name)),
            },
        }
    }
}

fn fields(columns: &[FileColumn]) -> Vec<(ByteString, LogicalType)> {
    columns
        .iter()
        .map(|column| (column.name.clone(), column.logical_type.clone()))
        .collect()
}

/// A MAP stored as an array of records of a key and a value.
fn map_of_entries(entry: Typed) -> Result<Typed> {
    let Ok([mut key, mut value]) = <[FileColumn; 2]>::try_from(entry.children) else {
        return Err(not_a_map());
    };
    if entry.ty.id() != LogicalTypeId::Struct {
        return Err(not_a_map());
    }
    key.name = "key".into();
    value.name = "value".into();
    Ok(Typed {
        plan: Plan::Array(Box::new(entry.plan)),
        ty: LogicalType::map(key.logical_type.clone(), value.logical_type.clone()),
        children: vec![key, value],
    })
}

fn not_a_map() -> Error {
    Error::invalid_input("Avro array with logical type 'map' must contain key/value records")
}

fn unknown(name: &str) -> Error {
    Error::not_implemented(format!("Unknown Avro logical type {name}"))
}

fn int(annotations: &Annotations) -> Result<Typed> {
    Ok(match annotations.logical_type.as_deref() {
        None => Typed::leaf(Plan::Int, LogicalType::INTEGER),
        Some("date") => Typed::leaf(Plan::Int, LogicalType::DATE),
        Some("time-millis") => Typed::leaf(Plan::IntMillis, LogicalType::TIME),
        Some(name) => {
            let mut typed = long(annotations)?;
            typed.plan = if name.ends_with("-millis") {
                Plan::IntMillis
            } else {
                Plan::IntAsLong
            };
            typed
        }
    })
}

/// The types of 64-bit numbers. DuckDB does not read `local-timestamp-micros` and
/// `local-timestamp-nanos`.
fn long(annotations: &Annotations) -> Result<Typed> {
    let Some(name) = annotations.logical_type.as_deref() else {
        return Ok(Typed::leaf(Plan::Long, LogicalType::BIGINT));
    };
    let utc = annotations.adjust_to_utc == Some(true);
    let ty = match name {
        "date" => return Ok(Typed::leaf(Plan::LongAsInt, LogicalType::DATE)),
        "time-micros" | "time-millis" => LogicalType::TIME,
        "timestamp-micros" | "timestamp-millis" if utc => LogicalType::TIMESTAMP_TZ,
        "timestamp-micros" | "timestamp-millis" | "local-timestamp-micros" | "local-timestamp-millis" => {
            LogicalType::TIMESTAMP
        }
        "timestamp-nanos" if utc => LogicalType::TIMESTAMP_TZ_NS,
        "timestamp-nanos" | "local-timestamp-nanos" => LogicalType::TIMESTAMP_NS,
        name => return Err(unknown(name)),
    };
    let plan = if name.ends_with("-millis") {
        Plan::LongMillis
    } else {
        Plan::Long
    };
    Ok(Typed::leaf(plan, ty))
}

fn decimal(annotations: &Annotations, bytes: DecimalBytes) -> Result<Typed> {
    let precision = annotations.precision.unwrap_or(0);
    let scale = annotations.scale.unwrap_or(0);
    match (u8::try_from(precision), u8::try_from(scale)) {
        (Ok(width @ 1..=38), Ok(scale)) if scale <= width => Ok(Typed::leaf(
            Plan::Decimal { width, bytes },
            LogicalType::decimal(width, scale),
        )),
        _ => Err(Error::invalid_input(format!(
            "Unsupported Avro decimal with precision {precision} and scale {scale}"
        ))),
    }
}
