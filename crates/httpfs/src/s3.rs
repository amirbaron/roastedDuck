//! S3 and the services that speak its protocol: `s3://`, `gcs://`, `r2://` and the schemes of
//! `s3_url_scheme_aliases` (`S3FileSystem`).
use std::collections::BTreeMap;
use std::sync::Arc;

use roastedduck_buffer::BufferManager;
use roastedduck_common::{ByteString, Error, Result};
use roastedduck_function::registered_files::{FileHandle, FileSystem, GlobResult, OpenFlags};
use roastedduck_types::Value;
use ureq::http::{HeaderMap, Method};

use crate::file::{self, Condition, ObjectRequest, ReadConfig, Service, Version};
use crate::parameters::Parameters;
use crate::request::{Receiver, Response, Session};
use crate::{io_error, logging};

mod auth;
mod delete;
mod endpoint;
mod list;
mod provider;
mod request;
mod settings;
mod upload;
mod url;
mod xml;

use auth::{Auth, Reading};
use request::{Call, Operation, Requester};
use url::ObjectUrl;

pub(crate) use request::is_request_timeout;
pub use auth::{is_path_style, verify_customer_key};
pub use settings::{ENVIRONMENT, Shared, options};

pub const SECRET_RESOLVER_KEY: &str = "roastedduck.s3_secret_resolver";

/// Finds the S3 secrets of the database. Debug output must not show their values.
pub trait ResolveS3Secret: std::fmt::Debug + Send + Sync {
    /// The values of the secret that covers `path`.
    fn resolve(&self, path: &str) -> Result<Option<BTreeMap<String, Value>>>;
    /// Creates the secret again, and tells whether that was possible.
    fn refresh(&self, _path: &str) -> Result<bool> {
        Ok(false)
    }
    /// Whether the secret can be refreshed.
    fn refreshes(&self, _path: &str) -> Result<bool> {
        Ok(false)
    }
    /// What tells the secrets for `path` from those for others, even if their values agree.
    fn batch_identity(&self, _path: &str) -> Result<Vec<Vec<u8>>> {
        Ok(Vec::new())
    }
}

#[derive(Debug)]
pub struct SecretResolver(pub Arc<dyn ResolveS3Secret>);

fn setting(name: &str) -> Option<Value> {
    roastedduck_function::file_system::opener()?
        .settings()?
        .current_setting(name)
        .ok()
        .filter(|value| !value.is_null())
}

fn flag(name: &str, default: bool) -> bool {
    setting(name).and_then(|value| value.as_bool()).unwrap_or(default)
}

/// Whether the components of a path match those of a pattern, of which `**` stands for any
/// number. Unless the path is `completed`, it can also be the start of one that matches.
pub(crate) fn path_matches(key: &[&str], pattern: &[&str], completed: bool) -> bool {
    if key.is_empty() && !completed {
        return true;
    }
    let (mut k, mut p) = (0, 0);
    while k < key.len() && p < pattern.len() {
        if pattern[p] == "**" {
            if p + 1 == pattern.len() {
                return true;
            }
            return (k..key.len()).any(|start| path_matches(&key[start..], &pattern[p + 1..], completed))
                || !completed;
        }
        if !roastedduck_common::glob::glob(key[k].as_bytes(), pattern[p].as_bytes()) {
            return false;
        }
        k += 1;
        p += 1;
    }
    if p != pattern.len() && !completed {
        return true;
    }
    k == key.len() && p == pattern.len()
}

/// The text of the first element `name`, if it is complete.
pub(crate) fn optional_tag<'a>(xml: &'a str, name: &str) -> Option<&'a str> {
    let opening = format!("<{name}>");
    let start = xml.find(&opening)? + opening.len();
    let end = xml[start..].find(&format!("</{name}>"))? + start;
    Some(&xml[start..end])
}

/// An object that is open for reading.
#[derive(Debug)]
struct Object {
    requester: Requester,
    /// The version that the URL asks for.
    requested: Option<Version>,
    /// `s3_version_id_pinning`.
    pins: bool,
}

impl Object {
    fn open(path: &str) -> Result<Self> {
        let auth = Auth::resolve(path, Reading::current())?;
        Ok(Self {
            requested: ObjectUrl::parse(path, &auth)?.version,
            requester: Requester::new(path, auth)?,
            pins: flag("s3_version_id_pinning", false),
        })
    }
}

fn operation(method: &Method) -> Operation {
    if *method == Method::HEAD { Operation::Check } else { Operation::Read }
}

impl Service for Object {
    fn session(&self) -> &Session {
        &self.requester.session
    }

    fn parameters(&self) -> Arc<Parameters> {
        Arc::clone(&self.requester.snapshot().parameters)
    }

    fn request(&self, request: &ObjectRequest<'_>, receiver: Option<&mut Receiver<'_>>) -> Result<Response> {
        let mut call = Call::new(operation(&request.method), self.requester.path());
        call.range = request.range;
        call.version = request.config.and_then(|config| config.version.as_ref());
        call.condition = request.config.and_then(|config| config.condition.as_ref());
        call.notice = Some("Read S3 file");
        Ok(self.requester.run(&call, receiver)?.or_error()?.response)
    }

    fn status_error(&self, method: &Method, response: &Response) -> Error {
        self.requester.read_error(operation(method), response)
    }

    fn version_of(&self, headers: &HeaderMap) -> Result<Option<Version>> {
        let version = self.requester.snapshot().auth.provider.version_of(headers)?;
        Ok(version.filter(|version| self.pins || !matches!(version, Version::S3(_))))
    }

    fn adjust(&self, config: &mut ReadConfig, version: Option<&Version>) {
        if self.requested.is_some() {
            config.version.clone_from(&self.requested);
        } else if let Some(Version::Generation(generation)) = version {
            if config.validate_etag {
                config.condition = Some(Condition::Generation(generation.clone()));
                config.validate_etag = false;
            }
        } else if self.pins {
            config.version = version.cloned();
        }
        if let Some(version) = &config.version {
            config.condition = None;
            config.validate_etag &= !matches!(version, Version::Generation(_));
        }
    }

    fn version_tag(&self, version: Option<&Version>, etag: &str) -> String {
        match version {
            Some(Version::Generation(generation)) => format!("gcs-generation:{generation}"),
            _ => etag.to_owned(),
        }
    }

    fn redirected_region(&self) -> Option<String> {
        self.requester.redirected_region()
    }

    fn use_region(&self, region: &str) -> Result<()> {
        self.requester.use_region(region).map(drop)
    }

    fn falls_back(&self) -> bool {
        false
    }
}

const NAME: &str = "S3FileSystem";

fn text_of(path: &[u8]) -> Result<&str> {
    std::str::from_utf8(path).map_err(io_error)
}

fn open_object(path: &[u8], buffered: bool) -> Result<Arc<dyn FileHandle>> {
    let path = text_of(path)?;
    file::open(NAME, path, Arc::new(Object::open(path)?), buffered)
}

#[derive(Debug)]
pub struct S3FileSystem {
    manager: BufferManager,
    shared: Arc<Shared>,
}

impl S3FileSystem {
    pub fn new(manager: BufferManager, shared: Arc<Shared>) -> Self {
        Self { manager, shared }
    }
}

impl FileSystem for S3FileSystem {
    fn name(&self) -> &'static str {
        NAME
    }
    fn is_remote(&self) -> bool {
        true
    }
    fn handles(&self, path: &[u8]) -> bool {
        provider::is_known(path) || self.shared.is_alias(path)
    }
    fn open(&self, path: &[u8], write: bool) -> Result<Arc<dyn FileHandle>> {
        if !write {
            return open_object(path, true);
        }
        let upload = upload::Upload::open(text_of(path)?, self.manager.clone())?;
        Ok(logging::logged_file(Arc::new(upload), NAME, path))
    }
    fn open_read_direct(&self, path: &[u8]) -> Result<Arc<dyn FileHandle>> {
        open_object(path, false)
    }
    fn open_with_flags(&self, path: &[u8], flags: OpenFlags) -> Result<Arc<dyn FileHandle>> {
        crate::open_with_flags(self, path, flags)
    }
    fn open_if_exists(&self, path: &[u8], flags: OpenFlags) -> Result<Option<Arc<dyn FileHandle>>> {
        crate::unless_missing(self.open_with_flags(path, flags))
    }
    fn glob(&self, path: &[u8]) -> Result<Vec<ByteString>> {
        let Some(mut glob) = self.glob_lazy(path)? else {
            return Ok(vec![path.into()]);
        };
        let mut files = Vec::new();
        while let Some(page) = glob.expand_next()? {
            files.extend(page);
        }
        Ok(files)
    }
    fn glob_lazy(&self, path: &[u8]) -> Result<Option<Box<dyn GlobResult>>> {
        let glob = list::S3Glob::new(text_of(path)?, Reading::current())?;
        Ok(glob.map(|glob| Box::new(glob) as Box<dyn GlobResult>))
    }
    fn is_file(&self, path: &[u8]) -> Result<bool> {
        Ok(open_object(path, false).is_ok())
    }
    fn is_dir(&self, _: &[u8]) -> Result<bool> {
        Ok(true)
    }
    fn mkdir(&self, _: &[u8]) -> Result<()> {
        Err(Error::not_implemented("S3 directories are not supported"))
    }
    fn remove(&self, path: &[u8]) -> Result<()> {
        delete::remove(text_of(path)?)
    }
    fn remove_files(&self, paths: &[ByteString]) -> Result<()> {
        delete::remove_files(paths)
    }
    fn list_files_recursive(&self, path: &[u8]) -> Result<Vec<ByteString>> {
        list::files_below(text_of(path)?)
    }
    fn rename(&self, _: &[u8], _: &[u8]) -> Result<()> {
        Err(Error::not_implemented("Moving S3 files is not supported"))
    }
}
