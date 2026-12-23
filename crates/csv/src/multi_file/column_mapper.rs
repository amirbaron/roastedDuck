//! How a file's columns become the columns of a multi-file scan (DuckDB's
//! `MultiFileColumnMapper`): matching by name or field id, defaults for columns the file
//! lacks, casts to the scan's types and the reordering of nested fields.

use std::sync::Arc;

use roastedduck_common::{ByteString, Error, Result};
use roastedduck_function::cast::{CastFunctionSet, CastParameters};
use roastedduck_function::{BindInput, FunctionClient, FunctionData, FunctionState, ScalarFunction};
use roastedduck_types::{DataChunk, LogicalType, LogicalTypeId, Value, Vector};

use super::schema::{SchemaColumn, mapping_fields, remappable};

/// A column of a file as the multi-file reader sees it (`MultiFileColumnDefinition`).
#[derive(Clone, Debug)]
pub struct FileColumn {
    pub name: ByteString,
    pub logical_type: LogicalType,
    /// The field id, if the file has one for the column.
    pub identifier: Option<Value>,
    pub children: Vec<FileColumn>,
}

/// The nested fields to read below a column (DuckDB's nested `ColumnIndex`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChildProjection {
    pub index: usize,
    pub children: Vec<ChildProjection>,
}

/// What the messages about a failed cast say of the reader.
#[derive(Clone, Copy, Debug)]
pub struct ReaderKind<'a> {
    /// `BaseFileReader::GetReaderType`, such as `Parquet`.
    pub name: &'a str,
    /// The columns of the table a `COPY ... FROM` loads.
    pub table_columns: &'a [ByteString],
}

/// What maps the columns of every file of a scan.
#[derive(Clone, Copy, Debug)]
pub struct ColumnMapper<'a> {
    pub casts: &'a CastFunctionSet,
    pub client: &'a Arc<FunctionClient>,
    pub union_by_name: bool,
}

/// Where a column of the scan comes from in one file.
#[derive(Debug)]
pub enum MappedColumn {
    /// The file's column `index`, cast to the scan's type if needed.
    Column {
        index: usize,
        cast: Option<Box<ColumnCast>>,
    },
    /// The same value for every row.
    Constant(Value),
}

impl ColumnMapper<'_> {
    /// Maps the scan's column `name` of type `target` (described by `definition` with the
    /// `schema` parameter) onto a file's columns; `requested` has the nested fields to read,
    /// none for all of them. `None` if the file should have the column and does not.
    pub fn map(
        &self,
        columns: &[FileColumn],
        name: &[u8],
        target: &LogicalType,
        definition: Option<&SchemaColumn>,
        requested: &[ChildProjection],
    ) -> Result<Option<MappedColumn>> {
        let index = match definition {
            Some(definition) => column_index(columns, &definition.identifier),
            None => columns
                .iter()
                .position(|column| column.name.eq_ignore_ascii_case(name)),
        };
        let Some(index) = index else {
            return Ok(match definition {
                Some(definition) => Some(MappedColumn::Constant(definition.default_value.clone())),
                None if self.union_by_name => Some(MappedColumn::Constant(Value::null(target.clone()))),
                None => None,
            });
        };
        let column = &columns[index];
        let local_type = &column.logical_type;
        if local_type.id() == LogicalTypeId::SqlNull {
            return Ok(Some(MappedColumn::Constant(Value::null(target.clone()))));
        }
        let children = definition.map_or(&[][..], |definition| &definition.children);
        // Without child definitions an explicit schema uses one whole-column cast.
        let remaps = remappable(local_type)
            && if definition.is_some() {
                !children.is_empty()
            } else {
                local_type != target && remappable(target)
            };
        let remap = remaps
            .then(|| ColumnRemap::bind(self.client, column, target, children, requested))
            .transpose()?;
        let cast = (remap.is_some() || local_type != target).then(|| {
            let cast_target = remap
                .as_ref()
                .map_or(target, |remap| &remap.function.arguments[0]);
            Box::new(ColumnCast {
                cast: self.casts.get_cast_function(local_type, cast_target),
                remap,
                local_name: column.name.clone(),
                local_type: local_type.clone(),
            })
        });
        Ok(Some(MappedColumn::Column { index, cast }))
    }
}

/// `MultiFileColumnMapper::ThrowColumnNotFoundError`: `file` has no column `name`, which the
/// scan's first file has.
pub fn column_not_found(columns: &[FileColumn], name: &[u8], file: &[u8], first_file: &[u8]) -> Error {
    let candidates: Vec<&ByteString> = columns.iter().map(|column| &column.name).collect();
    Error::invalid_input(roastedduck_common::byte_format!(
        "Failed to read file \"{file}\": schema mismatch in glob: column \"{name}\" was read from the original file \"{first_file}\", but could not be found in file \"{file}\".\nCandidate names: {}\nIf you are trying to read files with different schemas, try setting union_by_name=True",
        ByteString::join(&candidates, b", ")
    ))
}

/// The cast of a file column to the type the scan produces (an expression of the
/// `MultiFileColumnMapper`); casts that do not exist fail when they would run.
#[derive(Debug)]
pub struct ColumnCast {
    cast: Result<roastedduck_function::cast::BoundCastInfo>,
    remap: Option<ColumnRemap>,
    /// The column's name and type in the file.
    local_name: ByteString,
    local_type: LogicalType,
}

/// C++'s non-trivial nested mapping uses `remap_struct`, not a whole-STRUCT cast.
#[derive(Debug)]
struct ColumnRemap {
    function: ScalarFunction,
    bind_data: Option<Arc<dyn FunctionData>>,
    constants: [Value; 3],
}

/// `MapColumnStruct/List/Map`: constants describe only requested fields. Missing
/// members and unrequested siblings become typed NULL defaults. A nested mapping
/// is an unnamed `(local_name, child_mapping)` row for `remap_struct`.
fn nested_mapping(
    local: &LogicalType,
    local_columns: &[FileColumn],
    target: &LogicalType,
    definitions: &[SchemaColumn],
    requested: &[ChildProjection],
) -> Result<(Value, Value)> {
    if local.id() != target.id() {
        return Err(Error::binder(format!(
            "Failed to map file-column of type '{local}' to result-column of type '{target}'"
        )));
    }
    // Parquet stores a map as a repeated key/value struct, while the
    // schema option describes the two fields directly.
    let local_columns = match (local.id(), local_columns) {
        (LogicalTypeId::Map, [entries]) => entries.children.as_slice(),
        _ => local_columns,
    };
    let local_fields = mapping_fields(local);
    let mut mapping = Vec::new();
    let mut defaults = Vec::new();
    for (index, (name, ty)) in mapping_fields(target).into_iter().enumerate() {
        let selected = requested.iter().find(|child| child.index == index);
        if !requested.is_empty() && selected.is_none() {
            defaults.push((name, Value::null(ty)));
            continue;
        }
        let definition = definitions.get(index);
        let source_index = if local.id() != LogicalTypeId::Struct {
            Some(index)
        } else if let Some(column) = definition {
            column_index(local_columns, &column.identifier)
        } else {
            local_fields
                .iter()
                .position(|(field, _)| field.eq_ignore_ascii_case(&name))
        };
        let Some((source_index, (local_name, local_type))) =
            source_index.and_then(|i| local_fields.get(i).map(|field| (i, field)))
        else {
            let value = definition.map_or_else(|| Value::null(ty), |column| column.default_value.clone());
            defaults.push((name, value));
            continue;
        };
        if local_type.id() == LogicalTypeId::SqlNull {
            // An explicit NULL stands for the entire target value. Recursing
            // into a struct would manufacture a valid parent with NULL fields.
            defaults.push((name, Value::null(ty)));
        } else if remappable(&ty) && definition.is_none_or(|column| !column.children.is_empty()) {
            // Without child definitions a list or map member must be
            // castable as a whole. A struct at the root can instead be
            // reconstructed from defaults and its own validity.
            if definition.is_none()
                && matches!(local.id(), LogicalTypeId::Map | LogicalTypeId::List)
                && let (Some(source), Some(target)) = (local_type.struct_children(), ty.struct_children())
                && !target
                    .iter()
                    .any(|(field, _)| source.iter().any(|(other, _)| other.eq_ignore_ascii_case(field)))
            {
                return Err(Error::binder(format!(
                    "STRUCT to STRUCT cast must have at least one matching member, inputs are ({local_type}) and ({ty})"
                )));
            }
            let (child_mapping, child_defaults) = nested_mapping(
                local_type,
                local_columns
                    .get(source_index)
                    .map_or(&[], |column| column.children.as_slice()),
                &ty,
                definition.map_or(&[], |column| column.children.as_slice()),
                selected.map_or(&[], |child| child.children.as_slice()),
            )?;
            // A struct with no surviving fields still supplies the
            // parent validity. Keep its empty mapping in the tuple.
            if !child_mapping.is_null() || local_type.id() == LogicalTypeId::Struct {
                let child_mapping = if child_mapping.is_null() {
                    Value::struct_value(Vec::new())
                } else {
                    child_mapping
                };
                mapping.push((
                    name.clone(),
                    Value::struct_value(vec![
                        ("".into(), Value::try_varchar(local_name)?),
                        ("".into(), child_mapping),
                    ]),
                ));
            }
            if !child_defaults.is_null() {
                defaults.push((name, child_defaults));
            }
        } else {
            mapping.push((name, Value::try_varchar(local_name)?));
        }
    }
    Ok((
        if mapping.is_empty() {
            Value::default()
        } else {
            Value::struct_value(mapping)
        },
        if defaults.is_empty() {
            Value::default()
        } else {
            Value::struct_value(defaults)
        },
    ))
}

impl ColumnRemap {
    fn bind(
        client: &Arc<FunctionClient>,
        source: &FileColumn,
        target: &LogicalType,
        definitions: &[SchemaColumn],
        requested: &[ChildProjection],
    ) -> Result<Self> {
        let local = &source.logical_type;
        let (mapping, defaults) = nested_mapping(local, &source.children, target, definitions, requested)?;
        let constants = [Value::null(target.clone()), mapping, defaults];
        let argument_types = [
            local.clone(),
            target.clone(),
            constants[1].logical_type().clone(),
            constants[2].logical_type().clone(),
        ];
        let values = [
            None,
            Some(constants[0].clone()),
            Some(constants[1].clone()),
            Some(constants[2].clone()),
        ];
        let mut function = roastedduck_functions::scalar::structs::remap_struct::remap_struct_functions()
            .functions
            .into_iter()
            .next()
            .ok_or_else(|| Error::internal("missing builtin remap_struct"))?;
        let bind = function
            .bind
            .clone()
            .ok_or_else(|| Error::internal("remap_struct without bind"))?;
        let bind_data = bind(
            &mut function,
            &BindInput {
                argument_types: &argument_types,
                constants: &values,
                expression_types: &[],
                constant_errors: &[],
                locations: &[],
                aliases: &[],
                names: &[],
                client,
                binder: None,
                arguments: None,
                aggregates: None,
                lambda: None,
            },
        )?;
        Ok(Self {
            function,
            bind_data,
            constants,
        })
    }

    fn execute(&self, input: Vector, count: usize) -> Result<Vector> {
        let mut columns = vec![input];
        for value in &self.constants {
            columns.push(Vector::constant(value)?);
        }
        let arguments = DataChunk::new(columns, count);
        let mut state = FunctionState {
            bind_data: self.bind_data.clone(),
            ..FunctionState::default()
        };
        let mut result = Vector::flat(self.function.return_type.clone(), count);
        (self.function.kernel)(&arguments, &mut state, &mut result)?;
        Ok(result)
    }
}

impl ColumnCast {
    /// Casts a chunk of the column (`MultiFileReader::FinalizeChunk`), explaining a
    /// failure like `GetExtendedMultiFileError`.
    pub fn execute(
        &self,
        reader: &ReaderKind<'_>,
        file_name: &[u8],
        position: usize,
        vector: &Vector,
        target: &LogicalType,
        count: usize,
    ) -> Result<Vector> {
        // File text is already UTF-8. A VARCHAR-to-BLOB SQL cast would
        // instead parse backslash escapes and reject non-ASCII text.
        if self.local_type.id() == LogicalTypeId::Varchar && target.id() == LogicalTypeId::Blob {
            return vector.reinterpret(target.clone());
        }
        // Binding a cast can itself fail (for example, disjoint STRUCT members).
        // C++ preserves that error; only failures while converting values receive
        // the extended multi-file Conversion error.
        let cast = self.cast.as_ref().map_err(Clone::clone)?;
        let result: Result<Vector> = (|| {
            let cast_target = self
                .remap
                .as_ref()
                .map_or(target, |remap| &remap.function.arguments[0]);
            let mut result = Vector::flat(cast_target.clone(), count);
            cast.execute(vector, &mut result, count, &mut CastParameters::new())?;
            match &self.remap {
                Some(remap) => remap.execute(result, count),
                None => Ok(result),
            }
        })();
        result.map_err(|error| {
            if error.kind() == roastedduck_common::ErrorKind::Internal {
                return error;
            }
            let (local_name, local_type) = (&self.local_name, &self.local_type);
            let kind = reader.name;
            let function = kind.to_ascii_lowercase();
            let extended = if reader.table_columns.is_empty() {
                roastedduck_common::byte_format!(
                    "In file \"{file_name}\" the column \"{local_name}\" has type {local_type}, but we are trying to read it as type {target}.\nThis can happen when reading multiple {kind} files. The schema information is taken from the first {kind} file by default. Possible solutions:\n* Enable the union_by_name=True option to combine the schema of all {kind} files (https://duckdb.org/docs/current/data/multiple_files/combining_schemas)\n* Use a COPY statement to automatically derive types from an existing table."
                )
            } else {
                let target_column = reader
                    .table_columns
                    .get(position)
                    .map(|name| roastedduck_common::byte_format!("\"{name}\" "))
                    .unwrap_or_default();
                roastedduck_common::byte_format!(
                    "In file \"{file_name}\" the column \"{local_name}\" has type {local_type}, but we are trying to load it into column {target_column}with type {target}.\nThis means the {kind} schema does not match the schema of the table.\nPossible solutions:\n* Insert by name instead of by position using \"INSERT INTO tbl BY NAME SELECT * FROM read_{function}(...)\"\n* Manually specify which columns to insert using \"INSERT INTO tbl SELECT ... FROM read_{function}(...)\""
                )
            };
            Error::conversion(roastedduck_common::byte_format!(
                "Error while reading file \"{file_name}\": failed to cast column \"{local_name}\" from type {local_type} to {target}: : {}\n\n{extended}",
                error.raw_message_bytes()
            ))
        })
    }
}

/// The column of a file with a field id (an INTEGER `identifier`) or a name (a VARCHAR one).
pub fn column_index(columns: &[FileColumn], identifier: &Value) -> Option<usize> {
    if identifier.logical_type().id() == LogicalTypeId::Integer {
        columns
            .iter()
            .position(|local| local.identifier.as_ref() == Some(identifier))
    } else {
        let name = identifier.as_bytes()?;
        columns
            .iter()
            .position(|local| local.name.eq_ignore_ascii_case(name))
    }
}
