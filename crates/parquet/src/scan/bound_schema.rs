//! Map the scan's declared names and types directly to each file.
//! Generated columns occupy their declared positions, even if a file
//! also contains a physical column with that name.
use super::ParquetOptions;
use roastedduck_common::{ByteString, Error, Result};
use roastedduck_csv::multi_file::{FileList, MultiFileBindData, MultiFileOptions, bind_options, hive_parse};
use roastedduck_planner::ClientContext;
use roastedduck_types::{LogicalType, LogicalTypeId, Value};

pub(super) fn parse(value: &Value, client: &ClientContext) -> Result<Vec<(ByteString, LogicalType)>> {
    if value.is_null() || value.logical_type().id() != LogicalTypeId::Struct {
        return Err(Error::binder(
            "'bound_schema' expects a non-NULL STRUCT of column names to type strings",
        ));
    }
    let fields = value.logical_type().struct_children().unwrap_or_default();
    if fields.is_empty() {
        return Err(Error::binder("'bound_schema' cannot be empty"));
    }
    fields
        .iter()
        .zip(value.children().unwrap_or_default())
        .map(|((name, _), ty)| {
            let Some(bytes) = ty
                .as_bytes()
                .filter(|_| ty.logical_type().id() == LogicalTypeId::Varchar)
            else {
                return Err(Error::binder(
                    "'bound_schema' types must be non-NULL VARCHAR values",
                ));
            };
            let ty = roastedduck_csv::read_csv::transform_bytes_to_logical_type(client, bytes)?;
            Ok((name.clone(), ty))
        })
        .collect()
}

pub(super) fn validate(options: &ParquetOptions, file: &MultiFileOptions) -> Result<()> {
    let schema = &options.bound_schema;
    if schema.is_empty() {
        return Ok(());
    }
    if !options.schema.is_empty() {
        return Err(Error::binder("'bound_schema' cannot be combined with 'schema'"));
    }
    if file.union_by_name {
        return Err(Error::binder(
            "'bound_schema' does not support union_by_name or multi-file schema sampling",
        ));
    }
    if file.auto_detect_hive_partitioning {
        return Err(Error::binder(
            "'bound_schema' requires explicit hive_partitioning=true or false",
        ));
    }
    if file.hive_partitioning && file.hive_types_autocast {
        return Err(Error::binder(
            "'bound_schema' requires hive_types_autocast=false and complete hive_types",
        ));
    }
    if !file.hive_partitioning && !file.hive_types_schema.is_empty() {
        return Err(Error::binder(
            "'bound_schema' cannot combine hive_types with hive_partitioning=false",
        ));
    }
    let mut names = roastedduck_common::CaseInsensitiveMap::<LogicalType, ByteString>::default();
    for (name, ty) in schema {
        if !ty.is_complete() || names.get(name).is_some() {
            return Err(Error::binder(
                "'bound_schema' requires complete types and distinct column names",
            ));
        }
        names.insert(name.clone(), ty.clone());
    }
    let require = |name: &[u8], ty: &LogicalType| -> Result<()> {
        if names
            .get(name)
            .is_some_and(|actual| actual.equals_including_collation(ty))
        {
            Ok(())
        } else {
            Err(Error::binder(roastedduck_common::byte_format!(
                "'bound_schema' must include column \"{name}\" with type {ty}"
            )))
        }
    };
    if file.filename {
        require(&file.filename_column, &LogicalType::VARCHAR)?;
    }
    if options.file_row_number {
        require(b"file_row_number", &LogicalType::BIGINT)?;
        if file.filename && file.filename_column.eq_ignore_ascii_case("file_row_number") {
            return Err(Error::binder(
                "'bound_schema' cannot assign filename and file_row_number to the same column",
            ));
        }
    }
    for (name, ty) in &file.hive_types_schema {
        require(name, ty)?;
        if (file.filename && file.filename_column.eq_ignore_ascii_case(name))
            || (options.file_row_number && name.eq_ignore_ascii_case("file_row_number"))
        {
            return Err(Error::binder(roastedduck_common::byte_format!(
                "'bound_schema' cannot assign generated and Hive roles to column \"{name}\""
            )));
        }
    }
    if file.allow_empty {
        return Err(Error::binder("'bound_schema' does not support allow_empty"));
    }
    Ok(())
}

pub(super) fn bind(
    options: &ParquetOptions,
    file: &MultiFileOptions,
    files: &FileList,
    names: &mut Vec<ByteString>,
    types: &mut Vec<LogicalType>,
) -> Result<(MultiFileBindData, Option<usize>)> {
    (*names, *types) = options.bound_schema.iter().cloned().unzip();
    if file.hive_partitioning
        && files
            .first_file()
            .is_some_and(|path| hive_parse(path).len() != file.hive_types_schema.len())
    {
        return Err(Error::binder(
            "'bound_schema' requires hive_types for every Hive partition column",
        ));
    }
    // Reuse the ordinary partition consistency checks. The filename
    // and row-number columns already have slots in this schema.
    let mut physical = file.clone();
    physical.filename = false;
    let mut bind = bind_options(&physical, files, types, names)?;
    if names.len() != options.bound_schema.len() {
        return Err(Error::binder(
            "'bound_schema' requires hive_types for every Hive partition column",
        ));
    }
    if file.filename {
        bind.filename_idx = names
            .iter()
            .position(|name| name.eq_ignore_ascii_case(&file.filename_column));
    }
    let number = if options.file_row_number {
        names
            .iter()
            .position(|name| name.eq_ignore_ascii_case("file_row_number"))
    } else {
        None
    };
    Ok((bind, number))
}
