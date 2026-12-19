//! The file input shared by `read_parquet` and `read_single_parquet_file`.
//! Each expanded path keeps its own metadata, including repeated paths
//! with different hints.
use std::sync::Arc;

use roastedduck_common::{ByteString, Error, Result};
use roastedduck_csv::multi_file::{FileList, create_file_list_with};
use roastedduck_function::cast::ValueCast;
use roastedduck_types::{LogicalType, LogicalTypeId, Value};

use super::{ParquetOptions, ParquetReader};

#[derive(Clone, Debug, Default)]
pub(super) struct FileHints {
    pub size: Option<u64>,
    footer_size: Option<u64>,
    encryption: Option<crate::crypto::FooterKey>,
}

impl FileHints {
    pub(super) fn open(&self, path: &[u8], mut options: ParquetOptions) -> Result<ParquetReader> {
        if let Some(key) = &self.encryption {
            options.encryption = Some(key.clone());
        }
        ParquetReader::open_with_footer(path, options, self.footer_size)
    }
}

fn size_option(value: &Value) -> Result<u64> {
    value
        .default_cast_as(&LogicalType::UBIGINT)?
        .as_u64()
        .ok_or_else(|| Error::invalid_input("Expected an unsigned file size"))
}

fn file_input(name: &str, input: &Value) -> Result<(ByteString, FileHints)> {
    if input.is_null() {
        return Err(Error::parser(format!(
            "{name} reader cannot take NULL input as parameter"
        )));
    }
    let mut hints = FileHints::default();
    match input.logical_type().id() {
        LogicalTypeId::Varchar => Ok((input.as_bytes().unwrap_or_default().into(), hints)),
        LogicalTypeId::Variant => {
            let unpacked = roastedduck_types::variant::VariantData::from_value(input)?
                .ok_or_else(|| Error::parser(format!("{name} reader cannot take NULL input as parameter")))?
                .to_sql_value(0)?;
            file_input(name, &unpacked)
        }
        LogicalTypeId::Struct => {
            let mut path = None;
            let fields = input.logical_type().struct_children().unwrap_or_default();
            for ((field, _), value) in fields.iter().zip(input.children().unwrap_or_default()) {
                match field.to_ascii_lowercase().as_bytes() {
                    b"filename" => {
                        if value.is_null() || value.logical_type().id() != LogicalTypeId::Varchar {
                            return Err(Error::parser(format!(
                                "{name} reader requires the \"filename\" field of a file struct to be a non-NULL VARCHAR"
                            )));
                        }
                        path = Some(ByteString::from(value.as_bytes().unwrap_or_default()));
                    }
                    _ if value.is_null() => {}
                    b"footer_size" => hints.footer_size = Some(size_option(value)?),
                    b"file_size" => hints.size = Some(size_option(value)?),
                    b"encryption_key" => {
                        hints.encryption = Some(crate::crypto::FooterKey(Arc::from(
                            value.to_varchar_bytes()?.as_bytes(),
                        )));
                    }
                    _ => {}
                }
            }
            let path=path.ok_or_else(||Error::parser(format!("{name} reader requires a file struct to have a \"filename\" field holding the path of the file")))?;
            Ok((path, hints))
        }
        _ => Err(Error::parser(format!(
            "{name} reader can only take a list of strings, structs or variants as a parameter"
        ))),
    }
}

pub(super) struct Inputs {
    pub paths: Vec<ByteString>,
    pub files: FileList,
    pub hints: Vec<FileHints>,
}

pub(super) fn expand(name: &str, input: &Value, single: bool, allow_empty: bool) -> Result<Inputs> {
    if single {
        if input.is_null() {
            return Err(Error::binder(format!("{name} requires a non-NULL file name")));
        }
        if !matches!(
            input.logical_type().id(),
            LogicalTypeId::Varchar | LogicalTypeId::Struct | LogicalTypeId::Variant
        ) {
            return Err(Error::binder(format!(
                "{name} reads a single file - given as a VARCHAR path or as a file struct, not as {}",
                input.logical_type()
            )));
        }
        let (path, hints) = file_input(name, input)?;
        return Ok(Inputs {
            paths: vec![path.clone()],
            files: FileList { files: vec![path] },
            hints: vec![hints],
        });
    }
    if input.is_null() {
        return Err(Error::parser(format!(
            "\"{name}\" cannot take NULL list as parameter"
        )));
    }
    let entries = if input.logical_type().id() == LogicalTypeId::List {
        input.children().unwrap_or_default()
    } else {
        std::slice::from_ref(input)
    };
    let mut paths = Vec::new();
    let mut files = Vec::new();
    let mut hints = Vec::new();
    for entry in entries {
        let (path, options) = file_input(name, entry)?;
        let expanded = create_file_list_with(name, std::slice::from_ref(&path), "parquet", allow_empty)?;
        for file in expanded.files {
            let mut hint = options.clone();
            if hint.size.is_none()
                && file != path
                && !roastedduck_function::file_system::is_remote_file(&file)
            {
                use roastedduck_function::file_system::{
                    native_path, strip_file_url, verify_access_settings,
                };
                verify_access_settings(&file, false)?;
                hint.size = std::fs::metadata(native_path(strip_file_url(&file))?)
                    .ok()
                    .map(|metadata| metadata.len());
            }
            hints.push(hint);
            files.push(file);
        }
        paths.push(path);
    }
    if paths.is_empty() && !allow_empty {
        create_file_list_with(name, &paths, "parquet", false)?;
    }
    Ok(Inputs {
        paths,
        files: FileList { files },
        hints,
    })
}
