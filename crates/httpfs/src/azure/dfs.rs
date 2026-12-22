//! ADLS Gen2 path operations and hierarchical glob traversal.
use std::io::Read;
use std::sync::Arc;

use roastedduck_common::{ByteString, Error, Result};
use roastedduck_function::logging::FileSystemLogger;
use roastedduck_function::registered_files::{FileHandle, FileSystem};

use super::client::Client;
use super::url::encode;
use super::{AzureBlobFileSystem, Listed, as_directory, components, io_error};

#[derive(Debug)]
pub struct AzureDfsFileSystem;

fn text(path: &[u8]) -> Result<&str> {
    std::str::from_utf8(path).map_err(io_error)
}

fn client(path: &[u8]) -> Result<Client> {
    Client::new(text(path)?)
}

/// `ListPaths`. A missing directory is empty.
fn paths(client: &Client, directory: &str, recursive: bool) -> Result<Vec<Listed>> {
    let mut result = Vec::new();
    let mut marker = String::new();
    loop {
        let mut query = format!(
            "resource=filesystem&recursive={recursive}&continuation={}",
            encode(&marker, false)
        );
        if !directory.is_empty() {
            query.push_str("&directory=");
            query.push_str(&encode(directory, false));
        }
        let mut response = client.request("GET", None, &query, Vec::new(), &[])?;
        if response
            .headers()
            .get("x-ms-error-code")
            .is_some_and(|code| code == "PathNotFound")
        {
            return Ok(result);
        }
        client.check(&response, "ListPaths")?;
        let next = response
            .headers()
            .get("x-ms-continuation")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_owned();
        let mut body = Vec::new();
        response
            .body_mut()
            .as_reader()
            .read_to_end(&mut body)
            .map_err(io_error)?;
        let value: serde_json::Value = serde_json::from_slice(&body).map_err(io_error)?;
        if let Some(entries) = value.get("paths").and_then(serde_json::Value::as_array) {
            for entry in entries {
                let field = |name: &str| match entry.get(name) {
                    Some(serde_json::Value::String(text)) => Some(text.clone()),
                    Some(serde_json::Value::Null) | None => None,
                    Some(value) => Some(value.to_string()),
                };
                result.push(Listed {
                    name: field("name").ok_or_else(|| io_error("ADLS path has no name"))?,
                    directory: field("isDirectory").as_deref() == Some("true"),
                    metadata: Listed::metadata(
                        field("contentLength").as_deref(),
                        field("lastModified").as_deref(),
                        field("etag").as_deref(),
                    ),
                });
            }
        }
        if next.is_empty() {
            return Ok(result);
        }
        if next == marker {
            return Err(io_error("ADLS listing repeated its continuation marker"));
        }
        marker = next;
    }
}

/// `Walk`: adds the files below `directory` that match the pattern, whose component `index`
/// is the first one to match below it.
fn walk(
    client: &Client,
    directory: &str,
    pattern: &[&str],
    index: usize,
    result: &mut Vec<Listed>,
) -> Result<()> {
    let recursive = pattern[index] == "**";
    for entry in paths(client, directory, recursive)? {
        if entry.directory {
            let name = entry.name.rsplit('/').next().unwrap_or_default();
            if !recursive
                && index + 1 < pattern.len()
                && roastedduck_common::glob::glob(name.as_bytes(), pattern[index].as_bytes())
            {
                walk(client, &entry.name, pattern, index + 1, result)?;
            }
        } else if crate::s3::path_matches(&components(&entry.name), pattern, true) {
            result.push(entry);
        }
    }
    Ok(())
}

fn directory_header(response: &ureq::http::Response<crate::body::Body>) -> bool {
    response
        .headers()
        .get("x-ms-resource-type")
        .is_some_and(|v| v == "directory")
        || response
            .headers()
            .get("x-ms-meta-hdi_isfolder")
            .is_some_and(|v| v == "true")
}

impl FileSystem for AzureDfsFileSystem {
    fn name(&self) -> &'static str {
        "AzureDfsStorageFileSystem"
    }
    fn is_remote(&self) -> bool {
        true
    }
    fn handles(&self, path: &[u8]) -> bool {
        path.starts_with(b"abfs://") || path.starts_with(b"abfss://")
    }
    fn open(&self, path: &[u8], write: bool) -> Result<Arc<dyn FileHandle>> {
        AzureBlobFileSystem.open(path, write)
    }
    fn open_read_direct(&self, path: &[u8]) -> Result<Arc<dyn FileHandle>> {
        AzureBlobFileSystem.open_read_direct(path)
    }
    fn glob(&self, path: &[u8]) -> Result<Vec<ByteString>> {
        let client = client(path)?;
        let wildcard = ['*', '[', '\\'];
        if !client.parsed.path.contains(wildcard) {
            return if self.is_file(path)? {
                Ok(vec![path.into()])
            } else {
                Ok(Vec::new())
            };
        }
        let pattern = components(&client.parsed.path);
        let index = pattern
            .iter()
            .position(|part| part.contains(wildcard))
            .unwrap_or_default();
        let mut result = Vec::new();
        walk(&client, &pattern[..index].join("/"), &pattern, index, &mut result)?;
        // The matches keep the form of the pattern, `<container>@<account>.<endpoint>/` or
        // `<account>.<endpoint>/<container>/`.
        let prefix = text(&path[..path.len() - client.parsed.path.len()])?;
        Ok(result.into_iter().map(|file| file.matched(prefix)).collect())
    }
    fn is_file(&self, path: &[u8]) -> Result<bool> {
        let client = client(path)?;
        let response = client.properties(client.parsed.path.trim_end_matches('/'))?;
        if response.status().as_u16() == 404 {
            return Ok(false);
        }
        client.check(&response, "open file")?;
        let _ = FileSystemLogger::open(path);
        Ok(!path.ends_with(b"/") && !directory_header(&response))
    }
    fn is_dir(&self, path: &[u8]) -> Result<bool> {
        let client = Client::for_directory(text(path)?)?;
        let response = client.properties(client.parsed.path.trim_end_matches('/'))?;
        if response.status().as_u16() == 404 {
            return Ok(false);
        }
        client.check(&response, "open file")?;
        let _ = FileSystemLogger::open(path);
        Ok(path.ends_with(b"/") || directory_header(&response))
    }
    fn mkdir(&self, path: &[u8]) -> Result<()> {
        let client = Client::for_directory(text(path)?)?;
        let response = client.request(
            "PUT",
            Some(&client.parsed.path),
            "resource=directory",
            Vec::new(),
            &[],
        )?;
        client.check(&response, "CreateDirectory")
    }
    fn remove(&self, path: &[u8]) -> Result<()> {
        let client = client(path)?;
        let response = client.request("DELETE", Some(&client.parsed.path), "", Vec::new(), &[])?;
        client.check(&response, "Delete of")
    }
    fn list_files_recursive(&self, path: &[u8]) -> Result<Vec<ByteString>> {
        self.glob(format!("{}**", as_directory(text(path)?)).as_bytes())
    }
    fn rename(&self, _source: &[u8], _target: &[u8]) -> Result<()> {
        // The pinned extension inherits FileSystem's unsupported MoveFile.
        Err(Error::not_implemented(
            "AzureDfsStorageFileSystem does not support moving files",
        ))
    }
}
