//! Removing objects from S3, many at a time where the same request may name them.
use std::collections::HashMap;

use roastedduck_common::{ByteString, Result};
use roastedduck_function::file_system::verify_can_write;

use super::auth::{Auth, Reading};
use super::provider::Provider;
use super::request::{Call, Operation, Requester, parameters_of};
use super::url::ObjectUrl;
use super::{SECRET_RESOLVER_KEY, SecretResolver, flag, xml};
use crate::io_error;
use crate::parameters::Parameters;

pub(super) fn remove(path: &str) -> Result<()> {
    verify_can_write(path)?;
    let requester = Requester::new(path, Auth::resolve(path, Reading::current())?)?;
    let answer = requester
        .run(&Call::new(Operation::Delete, path), None)?
        .or_error()?;
    match answer.response.status {
        200 | 204 => Ok(()),
        _ => Err(answer.error()),
    }
}

/// What the requests for a path are made as: the secrets that cover it, and the directory whose
/// paths find the same ones when they are refreshed.
struct Identity {
    secrets: Vec<Vec<u8>>,
    directory: String,
}

impl Identity {
    fn of(path: &str) -> Result<Self> {
        let resolver = roastedduck_function::file_system::opener()
            .and_then(|client| client.object_cache())
            .and_then(|cache| cache.get::<SecretResolver>(SECRET_RESOLVER_KEY));
        let mut identity = Self {
            secrets: Vec::new(),
            directory: String::new(),
        };
        let Some(resolver) = resolver else {
            return Ok(identity);
        };
        identity.secrets = resolver.0.batch_identity(path)?;
        if flag("httpfs_enable_credential_refresh", true) && resolver.0.refreshes(path)? {
            let end = path.rfind('/').map_or(path.len(), |slash| slash + 1);
            path[..end].clone_into(&mut identity.directory);
        }
        Ok(identity)
    }
}

/// Objects that one request can remove.
struct Batch {
    auth: Auth,
    parameters: Parameters,
    /// The path that stands for all in requests, and the keys.
    path: String,
    keys: Vec<String>,
}

/// The bucket and the identity of a request.
type Target = (String, String, Vec<Vec<u8>>);

pub(super) fn remove_files(paths: &[ByteString]) -> Result<()> {
    let reading = Reading::current();
    let mut batches: Vec<Batch> = Vec::new();
    let mut targets: HashMap<Target, Vec<usize>> = HashMap::new();
    for path in paths {
        verify_can_write(path)?;
        let path = std::str::from_utf8(path.as_bytes()).map_err(io_error)?;
        let auth = Auth::resolve(path, reading)?;
        let url = ObjectUrl::parse(path, &auth)?;
        if let Some(version) = &url.version {
            return Err(Provider::refuse_version(version));
        }
        let parameters = parameters_of(path)?;
        let Identity { secrets, directory } = Identity::of(path)?;
        let bucket = url.prefix.clone() + &url.http_url(&url.bucket_path, "");
        let candidates = targets.entry((bucket, directory, secrets)).or_default();
        let batch = candidates.iter().copied().find(|index| {
            let batch = &batches[*index];
            batch.auth == auth && batch.parameters.identifies_like(&parameters)
        });
        if let Some(index) = batch {
            batches[index].keys.push(url.key);
        } else {
            candidates.push(batches.len());
            batches.push(Batch {
                auth,
                parameters,
                path: path.to_owned(),
                keys: vec![url.key],
            });
        }
    }
    batches.into_iter().try_for_each(Batch::remove)
}

impl Batch {
    fn remove(self) -> Result<()> {
        let most = self.auth.provider.most_deletes();
        let requester = Requester::new(&self.path, self.auth)?;
        for keys in self.keys.chunks(most) {
            let body = xml::delete_request(keys.iter().map(String::as_str));
            let mut call = Call::new(Operation::BulkDelete, &self.path);
            call.query.push(("delete", String::new()));
            call.body = body.as_bytes();
            call.keys = keys.len();
            let answer = requester.run(&call, None)?;
            let url = &answer.display_url;
            if let Some(reason) = answer.response.connection_failure() {
                return Err(io_error(format!(
                    "S3 bulk delete request for \"{url}\" could not be completed: {reason}"
                )));
            }
            if answer.response.status != 200 {
                return Err(answer.error());
            }
            let Some(failures) = xml::parse_deletion(&answer.response.body) else {
                return Err(io_error(format!(
                    "Malformed S3 bulk delete response for \"{url}\""
                )));
            };
            if !failures.is_empty() {
                let failures = failures.iter().map(|failure| {
                    let mut text = format!("\"{}\": {}", failure.key, failure.code);
                    if !failure.message.is_empty() {
                        text.push_str(": ");
                        text.push_str(&failure.message);
                    }
                    text
                });
                let failures = failures.collect::<Vec<_>>().join("; ");
                return Err(io_error(format!(
                    "S3 bulk delete for \"{url}\" failed: {failures}"
                )));
            }
        }
        Ok(())
    }
}
