//! The file input shared by `read_parquet` and `read_single_parquet_file`.
//! Each expanded path keeps its own metadata, including repeated paths
//! with different hints.
use std::sync::Arc;

use roastedduck_common::{ByteString, Result};
use roastedduck_csv::multi_file::{FileEntry, FileList, create_file_list_with, file_entries};
use roastedduck_function::external_file_cache::CacheValidationMode;
use roastedduck_types::{LogicalType, Value};

use super::{ParquetOptions, ParquetReader};

#[derive(Clone, Debug, Default)]
pub(super) struct FileHints {
    pub size: Option<u64>,
    footer_size: Option<u64>,
    validate_cache: Option<bool>,
    encryption: Option<crate::crypto::FooterKey>,
}

impl FileHints {
    pub(super) fn open(&self, path: &[u8], mut options: ParquetOptions) -> Result<ParquetReader> {
        if let Some(key) = &self.encryption {
            options.encryption = Some(key.clone());
        }
        if let Some(validate) = self.validate_cache {
            options.cache_validation = if validate {
                CacheValidationMode::ValidateAll
            } else {
                CacheValidationMode::NoValidation
            };
        }
        ParquetReader::open_with_footer(path, options, self.footer_size)
    }

    fn from_entry(entry: &FileEntry) -> Result<Self> {
        Ok(Self {
            size: entry.option("file_size", &LogicalType::UBIGINT)?.and_then(|value| value.as_u64()),
            footer_size: entry.option("footer_size", &LogicalType::UBIGINT)?.and_then(|value| value.as_u64()),
            validate_cache: entry.option("validate_external_file_cache", &LogicalType::BOOLEAN)?.and_then(|value| value.as_bool()),
            encryption: entry.option("encryption_key", &LogicalType::VARCHAR)?.map(|key| {
                crate::crypto::FooterKey(Arc::from(key.as_bytes().unwrap_or_default()))
            }),
        })
    }
}

pub(super) struct Inputs {
    pub paths: Vec<ByteString>,
    pub files: FileList,
    pub hints: Vec<FileHints>,
}

pub(super) fn expand(name: &str, input: &Value, single: bool, allow_empty: bool) -> Result<Inputs> {
    if single {
        let entry = FileEntry::single(name, input)?;
        let hints = FileHints::from_entry(&entry)?;
        return Ok(Inputs {
            paths: vec![entry.path.clone()],
            files: FileList { files: vec![entry.path] },
            hints: vec![hints],
        });
    }
    let entries = file_entries(name, input)?;
    let mut paths = Vec::new();
    let mut files = Vec::new();
    let mut hints = Vec::new();
    for entry in entries {
        let options = FileHints::from_entry(&entry)?;
        let expanded = entry.expand(Some("parquet"), allow_empty)?;
        let path = entry.path;
        for file in expanded {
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
